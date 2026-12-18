use crate::{
    model::{Kind, Limits, Problem, Status, now},
    providers::{Fetch, Provider},
};
use serde::Serialize;
use std::{
    array,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};

#[derive(Default)]
struct Job {
    completed: u64,
    pending: bool,
    running: bool,
    retry: Option<(Instant, Duration)>,
}

impl Job {
    fn retry_in(&self) -> Duration {
        self.retry.map_or(Duration::ZERO, |(since, delay)| {
            delay.saturating_sub(since.elapsed())
        })
    }
}

pub struct Store {
    state: Mutex<State>,
    updated: Condvar,
}

struct State {
    jobs: [Job; 4],
    limits: [Limits; 4],
    snapshot: Arc<Snapshot>,
}

pub struct Snapshot {
    pub all: Vec<u8>,
    pub one: [Vec<u8>; 4],
    pub t3: Vec<u8>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AllLimits<'a> {
    version: u8,
    generated_at: String,
    providers: &'a [Limits],
}

#[derive(Serialize)]
struct T3Quota<'a> {
    version: u8,
    accounts: Vec<T3Account<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct T3Account<'a> {
    id: &'a str,
    label: &'a str,
    windows: Vec<T3Window<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct T3Window<'a> {
    id: &'a str,
    kind: Kind,
    label: &'a str,
    used_percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    resets_at: Option<&'a str>,
}

impl Snapshot {
    fn new(limits: &[Limits; 4]) -> Arc<Self> {
        let accounts = Provider::ALL
            .into_iter()
            .zip(limits)
            .filter(|(_, limit)| !limit.windows.is_empty())
            .map(|(provider, limit)| T3Account {
                id: limit.provider,
                label: provider.label(),
                windows: limit
                    .windows
                    .iter()
                    .map(|w| T3Window {
                        id: &w.id,
                        kind: w.kind,
                        label: &w.label,
                        used_percent: w.used_percent,
                        resets_at: w.resets_at.as_deref(),
                    })
                    .collect(),
            })
            .collect();
        Arc::new(Self {
            all: serde_json::to_vec(&AllLimits {
                version: 1,
                generated_at: now(),
                providers: limits,
            })
            .unwrap(),
            one: array::from_fn(|i| serde_json::to_vec(&limits[i]).unwrap()),
            t3: serde_json::to_vec(&T3Quota {
                version: 1,
                accounts,
            })
            .unwrap(),
        })
    }
}

impl Store {
    pub fn new() -> Self {
        let limits = Provider::ALL.map(|provider| Limits {
            provider: provider.id(),
            status: Status::Unavailable,
            plan: None,
            checked_at: None,
            source: provider.source(),
            simulated: false,
            windows: Vec::new(),
            error: Some(Problem {
                code: "starting",
                message: "Waiting for the first quota refresh.",
            }),
        });
        Self {
            state: Mutex::new(State {
                jobs: array::from_fn(|_| Job::default()),
                snapshot: Snapshot::new(&limits),
                limits,
            }),
            updated: Condvar::new(),
        }
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.state.lock().unwrap().snapshot)
    }

    pub fn refresh(&self, providers: &[Provider]) -> Arc<Snapshot> {
        let mut state = self.state.lock().unwrap();
        let mut targets = [0; 4];
        for provider in providers {
            let i = *provider as usize;
            let job = &mut state.jobs[i];
            if job.retry_in().is_zero() {
                targets[i] = job.completed + 1;
                if !job.running {
                    job.pending = true;
                }
            }
        }
        self.updated.notify_all();
        while state
            .jobs
            .iter()
            .zip(targets)
            .any(|(job, target)| job.completed < target)
        {
            state = self.updated.wait(state).unwrap();
        }
        Arc::clone(&state.snapshot)
    }

    pub fn start_workers(
        self: &Arc<Self>,
        agent: ureq::Agent,
        interval: Duration,
    ) -> std::io::Result<()> {
        for provider in Provider::ALL {
            let store = Arc::clone(self);
            let agent = agent.clone();
            thread::Builder::new()
                .name(provider.id().into())
                .stack_size(512 * 1024)
                .spawn(move || store.worker(provider, &agent, interval))?;
        }
        Ok(())
    }

    fn worker(&self, provider: Provider, agent: &ureq::Agent, interval: Duration) {
        let i = provider as usize;
        let mut previous_cli = None;
        let mut scheduled = Instant::now();
        let clock_seed = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let mut jitter =
            clock_seed.as_nanos() as u64 ^ (i as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15);
        loop {
            let mut state = self.state.lock().unwrap();
            let fresh = loop {
                let job = &mut state.jobs[i];
                let retry = job.retry_in();
                let due = scheduled.saturating_duration_since(Instant::now());
                if retry.is_zero() && (job.pending || due.is_zero()) {
                    job.running = true;
                    break std::mem::take(&mut job.pending);
                }
                state = self
                    .updated
                    .wait_timeout(state, retry.max(due).min(interval))
                    .unwrap()
                    .0;
            };
            drop(state);

            let result = provider.fetch(agent, fresh, previous_cli);
            let finished = Instant::now();
            jitter ^= jitter << 13;
            jitter ^= jitter >> 7;
            jitter ^= jitter << 17;
            let tenths = interval.as_millis() as u64 / 10;
            scheduled = finished + interval - Duration::from_millis(tenths)
                + Duration::from_millis(jitter % (2 * tenths + 1));

            let mut state = self.state.lock().unwrap();
            let job = &mut state.jobs[i];
            job.running = false;
            job.completed += 1;
            if let Some(result) = result {
                if result.as_ref().is_ok_and(|data| data.ran_cli) {
                    previous_cli = Some(SystemTime::now());
                }
                job.retry = result
                    .as_ref()
                    .err()
                    .and_then(|failure| failure.retry)
                    .map(|delay| (finished, delay));
                update_limits(&mut state.limits[i], result);
                state.snapshot = Snapshot::new(&state.limits);
            }
            self.updated.notify_all();
        }
    }
}

fn update_limits(limit: &mut Limits, result: Fetch) {
    let previous_status = limit.status;
    let previous_code = limit.error.map(|problem| problem.code);
    match result {
        Ok(data) => {
            limit.status = Status::Ok;
            limit.plan = data.plan;
            limit.checked_at = Some(data.checked_at);
            limit.source = data.source;
            limit.simulated = data.source.simulated();
            limit.windows = data.windows;
            limit.error = None;
        }
        Err(failure) => {
            let has_windows = !limit.windows.is_empty();
            let fallback = if has_windows { None } else { failure.fallback };
            if let Some(data) = fallback {
                let data = *data;
                // Cold-start fallback: serve local cached windows with the original failure status.
                limit.status = if failure.status == Status::AuthExpired {
                    Status::AuthExpired
                } else {
                    Status::Stale
                };
                limit.plan = data.plan.or_else(|| limit.plan.take());
                limit.checked_at = Some(data.checked_at);
                limit.source = data.source;
                limit.simulated = data.source.simulated();
                limit.windows = data.windows;
                limit.error = Some(failure.problem);
            } else {
                limit.status = if !has_windows || failure.status == Status::AuthExpired {
                    failure.status
                } else {
                    Status::Stale
                };
                if !has_windows {
                    limit.checked_at = Some(now());
                    // Nothing was ever fetched, so the failure's provenance is all we have.
                    limit.source = failure.source;
                    limit.simulated = failure.source.simulated();
                }
                limit.error = Some(failure.problem);
            }
        }
    }
    if let Some(line) = transition_log(limit, previous_status, previous_code) {
        eprintln!("{line}");
    }
}

fn transition_log(
    limit: &Limits,
    previous_status: Status,
    previous_code: Option<&'static str>,
) -> Option<String> {
    let current_code = limit.error.map(|problem| problem.code);
    let changed = previous_status != limit.status || previous_code != current_code;
    let recovered = previous_status != Status::Ok && limit.status == Status::Ok;
    if !changed || (limit.status == Status::Ok && !recovered) {
        return None;
    }
    let code = current_code.unwrap_or("none");
    let detail = limit.error.map_or_else(
        || {
            if previous_code == Some("starting") {
                "ready"
            } else {
                "recovered"
            }
        },
        |problem| problem.message,
    );
    Some(format!(
        "[p4cs-usage] provider={} status={} code={} detail=\"{}\"",
        limit.provider,
        limit.status.as_str(),
        code,
        detail
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Problem, Source, SourceKind, Window};
    use crate::providers::{Data, Failure};

    fn empty_limit() -> Limits {
        Limits {
            provider: "claude",
            status: Status::Unavailable,
            plan: None,
            checked_at: None,
            source: Source::new(SourceKind::Live, "GET /api/oauth/usage"),
            simulated: false,
            windows: Vec::new(),
            error: Some(Problem {
                code: "starting",
                message: "Waiting for the first quota refresh.",
            }),
        }
    }

    #[test]
    fn stale_windows_keep_last_good_provenance() {
        let mut limit = empty_limit();
        let good = Ok(Data {
            source: Source::new(SourceKind::Mock, "GET /api/oauth/usage"),
            checked_at: "2026-12-17T00:00:00Z".into(),
            plan: Some("pro".into()),
            windows: vec![Window::new(
                "five_hour",
                Kind::Session,
                "Session",
                25.0,
                None,
                Some(300),
            )],
            ran_cli: false,
        });
        update_limits(&mut limit, good);
        assert!(matches!(limit.status, Status::Ok));
        assert!(limit.simulated);
        assert!(matches!(limit.source.kind, SourceKind::Mock));

        // A later failure without the x-simulated marker must not rewrite the
        // provenance of the windows that are still being served.
        let failure = Err(Failure::new(
            Source::new(SourceKind::Live, "GET /api/oauth/usage"),
            Status::Error,
            "upstream_error",
            "The provider rejected the quota request.",
        ));
        update_limits(&mut limit, failure);
        assert!(matches!(limit.status, Status::Stale));
        assert!(limit.simulated);
        assert!(matches!(limit.source.kind, SourceKind::Mock));
        assert_eq!(limit.source.detail, "GET /api/oauth/usage");
        assert_eq!(limit.windows.len(), 1);
        assert_eq!(limit.error.unwrap().code, "upstream_error");
    }

    fn fallback_data(used: f64) -> Data {
        Data {
            source: Source::new(
                SourceKind::LocalCache,
                "~/.claude.json cachedUsageUtilization",
            ),
            checked_at: "2026-12-17T00:00:00Z".into(),
            plan: None,
            windows: vec![Window::new(
                "five_hour",
                Kind::Session,
                "Session",
                used,
                None,
                Some(300),
            )],
            ran_cli: false,
        }
    }

    #[test]
    fn claude_fallback_used_on_cold_start_stale() {
        let mut limit = empty_limit();
        let mut failure = Failure::new(
            Source::new(SourceKind::Live, "GET /api/oauth/usage"),
            Status::Error,
            "rate_limited",
            "The provider rate-limited the quota request.",
        );
        failure.fallback = Some(Box::new(fallback_data(25.0)));
        update_limits(&mut limit, Err(failure));
        assert!(matches!(limit.status, Status::Stale));
        assert!(matches!(limit.source.kind, SourceKind::LocalCache));
        assert_eq!(limit.source.detail, "~/.claude.json cachedUsageUtilization");
        assert_eq!(limit.checked_at.as_deref(), Some("2026-12-17T00:00:00Z"));
        assert_eq!(limit.windows.len(), 1);
        assert_eq!(limit.windows[0].used_percent, 25.0);
        assert!(!limit.simulated);
        assert_eq!(limit.error.as_ref().unwrap().code, "rate_limited");
    }

    #[test]
    fn claude_fallback_used_on_cold_start_auth_expired() {
        let mut limit = empty_limit();
        let mut failure = Failure::expired(Source::new(SourceKind::Live, "GET /api/oauth/usage"));
        failure.fallback = Some(Box::new(fallback_data(30.0)));
        update_limits(&mut limit, Err(failure));
        assert!(matches!(limit.status, Status::AuthExpired));
        assert!(matches!(limit.source.kind, SourceKind::LocalCache));
        assert_eq!(limit.windows.len(), 1);
        let error = limit.error.unwrap();
        assert_eq!(error.code, "auth_expired");
        assert_eq!(
            error.message,
            "Claude OAuth token expired; run `claude` once to refresh."
        );
    }

    fn good_data(used: f64) -> Data {
        Data {
            source: Source::new(SourceKind::Live, "GET /api/oauth/usage"),
            checked_at: "2026-12-17T00:00:00Z".into(),
            plan: Some("pro".into()),
            windows: vec![Window::new(
                "five_hour",
                Kind::Session,
                "Session",
                used,
                None,
                Some(300),
            )],
            ran_cli: false,
        }
    }

    #[test]
    fn claude_auth_expired_cold_start_without_fallback_is_clear() {
        let mut limit = empty_limit();
        update_limits(
            &mut limit,
            Err(Failure::expired(Source::new(
                SourceKind::Live,
                "GET /api/oauth/usage",
            ))),
        );
        assert!(matches!(limit.status, Status::AuthExpired));
        assert!(limit.windows.is_empty());
        let error = limit.error.unwrap();
        assert_eq!(error.code, "auth_expired");
        assert_eq!(
            error.message,
            "Claude OAuth token expired; run `claude` once to refresh."
        );
    }

    #[test]
    fn claude_auth_expired_warm_preserves_last_good_windows() {
        let mut limit = empty_limit();
        update_limits(&mut limit, Ok(good_data(10.0)));
        assert!(matches!(limit.status, Status::Ok));
        update_limits(
            &mut limit,
            Err(Failure::expired(Source::new(
                SourceKind::Live,
                "GET /api/oauth/usage",
            ))),
        );
        assert!(matches!(limit.status, Status::AuthExpired));
        assert_eq!(limit.windows.len(), 1);
        assert_eq!(limit.windows[0].used_percent, 10.0);
        let error = limit.error.unwrap();
        assert_eq!(error.code, "auth_expired");
        assert_eq!(
            error.message,
            "Claude OAuth token expired; run `claude` once to refresh."
        );
    }

    fn empty_limit_for(provider: &'static str, detail: &'static str) -> Limits {
        let mut limit = empty_limit();
        limit.provider = provider;
        limit.source = Source::new(SourceKind::Live, detail);
        limit
    }

    #[test]
    fn shape_drift_on_one_provider_leaves_the_others_ok() {
        let mut limits = [
            empty_limit_for("claude", "GET /api/oauth/usage"),
            empty_limit_for("codex", "GET /backend-api/wham/usage"),
            empty_limit_for("gemini", "~/.t3/caches/antigravity.json"),
            empty_limit_for("opencode-go", "GET /console/api/go/status"),
        ];
        update_limits(&mut limits[1], Ok(good_data(11.0)));
        update_limits(&mut limits[2], Ok(good_data(22.0)));
        update_limits(&mut limits[3], Ok(good_data(33.0)));
        // Cold-start shape drift: empty response body yields invalid_response.
        update_limits(
            &mut limits[0],
            Err(Failure::invalid(Source::new(
                SourceKind::Live,
                "GET /api/oauth/usage",
            ))),
        );
        assert!(matches!(limits[0].status, Status::Error));
        let error = limits[0].error.as_ref().unwrap();
        assert_eq!(error.code, "invalid_response");
        assert!(error.message.contains("Claude"), "{}", error.message);
        assert!(
            error.message.contains("unexpected response shape"),
            "{}",
            error.message
        );
        for limit in &limits[1..] {
            assert!(matches!(limit.status, Status::Ok), "{}", limit.provider);
            assert_eq!(limit.windows.len(), 1);
            assert!(limit.error.is_none());
        }

        // Warm shape drift: last-good windows are kept and status becomes stale.
        let mut warm = empty_limit_for("claude", "GET /api/oauth/usage");
        update_limits(&mut warm, Ok(good_data(12.0)));
        update_limits(
            &mut warm,
            Err(Failure::invalid(Source::new(
                SourceKind::Live,
                "GET /api/oauth/usage",
            ))),
        );
        assert!(matches!(warm.status, Status::Stale));
        assert_eq!(warm.windows.len(), 1);
        assert_eq!(warm.windows[0].used_percent, 12.0);
        assert_eq!(warm.error.as_ref().unwrap().code, "invalid_response");
    }

    #[test]
    fn transition_log_does_not_spam_identical_errors_and_logs_recovery() {
        let mut limit = empty_limit_for("claude", "GET /api/oauth/usage");
        let source = limit.source;
        update_limits(
            &mut limit,
            Err(Failure::new(
                source,
                Status::Error,
                "upstream_error",
                "The provider rejected the quota request.",
            )),
        );
        let line = transition_log(&limit, Status::Unavailable, Some("starting")).unwrap();
        assert!(line.starts_with("[p4cs-usage] provider=claude status=error code=upstream_error"));
        assert!(line.contains("detail=\"The provider rejected the quota request.\""));
        // The same error on the next poll logs nothing.
        assert!(transition_log(&limit, Status::Error, Some("upstream_error")).is_none());

        update_limits(
            &mut limit,
            Err(Failure::expired(Source::new(
                SourceKind::Live,
                "GET /api/oauth/usage",
            ))),
        );
        let line = transition_log(&limit, Status::Error, Some("upstream_error")).unwrap();
        assert!(line.contains("status=auth_expired code=auth_expired"));
        assert!(line.contains("Claude OAuth token expired"));

        update_limits(&mut limit, Ok(good_data(5.0)));
        let line = transition_log(&limit, Status::AuthExpired, Some("auth_expired")).unwrap();
        assert!(line.contains("provider=claude status=ok code=none detail=\"recovered\""));
        assert!(transition_log(&limit, Status::Ok, None).is_none());
    }

    #[test]
    fn claude_fallback_ignored_when_last_good_windows_exist() {
        let mut limit = empty_limit();
        let good = Ok(Data {
            source: Source::new(SourceKind::Live, "GET /api/oauth/usage"),
            checked_at: "2026-12-17T00:00:00Z".into(),
            plan: Some("pro".into()),
            windows: vec![Window::new(
                "five_hour",
                Kind::Session,
                "Session",
                10.0,
                None,
                Some(300),
            )],
            ran_cli: false,
        });
        update_limits(&mut limit, good);
        let mut failure = Failure::new(
            Source::new(SourceKind::Live, "GET /api/oauth/usage"),
            Status::Error,
            "upstream_error",
            "The provider rejected the quota request.",
        );
        failure.fallback = Some(Box::new(fallback_data(99.0)));
        update_limits(&mut limit, Err(failure));
        assert!(matches!(limit.status, Status::Stale));
        assert!(matches!(limit.source.kind, SourceKind::Live));
        assert_eq!(limit.windows.len(), 1);
        assert_eq!(limit.windows[0].used_percent, 10.0);
    }

    #[test]
    fn first_failure_uses_failure_provenance() {
        let mut limit = empty_limit();
        let failure = Err(Failure::new(
            Source::new(SourceKind::Mock, "GET /api/oauth/usage"),
            Status::Error,
            "rate_limited",
            "The provider rate-limited the quota request.",
        ));
        update_limits(&mut limit, failure);
        assert!(matches!(limit.status, Status::Error));
        assert!(limit.simulated);
        assert!(matches!(limit.source.kind, SourceKind::Mock));
        assert!(limit.checked_at.is_some());
    }
}
