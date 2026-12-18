use super::string;
use crate::model::{Kind, Window, iso};
use chrono::{DateTime, Utc};
use serde_json::Value;

pub(super) fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}

pub(super) fn iso_value(value: &Value) -> Option<String> {
    let time = DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
    Some(iso(time.to_utc()))
}

fn epoch(value: &Value) -> Option<String> {
    let seconds = value.as_i64()?;
    (seconds > 0).then_some(())?;
    Some(iso(DateTime::from_timestamp(seconds, 0)?))
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c9dc5;
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x01000193);
    }
    hash
}

fn slug(name: &str) -> String {
    let ascii = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    if name.is_ascii() {
        return ascii;
    }
    // Non-ASCII names can strip down to the same ASCII slug (or nothing); a deterministic
    // FNV-1a suffix keeps distinct model names distinct without touching pure-ASCII slugs.
    let hash = fnv1a_32(name.as_bytes());
    if ascii.is_empty() {
        format!("u-{hash:08x}")
    } else {
        format!("{ascii}-{hash:08x}")
    }
}

fn claude_meter(
    id: String,
    label: String,
    kind: Kind,
    minutes: u64,
    row: &Value,
    scoped: bool,
) -> Option<Window> {
    let (precise, rounded) = if scoped {
        ("percent_precise", "percent")
    } else {
        ("utilization_precise", "utilization")
    };
    let used = number(&row[precise]).or_else(|| number(&row[rounded]))?;
    Some(Window::new(
        id,
        kind,
        label,
        used,
        iso_value(&row["resets_at"]),
        Some(minutes),
    ))
}

pub(super) fn claude(body: &Value) -> Vec<Window> {
    let mut windows = Vec::new();
    let limits = body["limits"].as_array().into_iter().flatten();
    for (id, key, kind, minutes) in [
        ("five_hour", "session", Kind::Session, 300),
        ("seven_day", "weekly_all", Kind::Weekly, 10080),
    ] {
        let parse =
            |row, scoped| claude_meter(id.into(), kind.label().into(), kind, minutes, row, scoped);
        let window = limits
            .clone()
            .filter(|row| row["kind"] == key)
            .find_map(|row| parse(row, true))
            .or_else(|| parse(&body[id], false));
        windows.extend(window);
    }

    for row in limits.filter(|row| row["kind"] == "weekly_scoped") {
        let model = &row["scope"]["model"];
        let Some(name) = model["display_name"].as_str() else {
            continue;
        };
        let id = format!("seven_day:{}", slug(name));
        if windows.iter().any(|w| w.id == id) {
            continue;
        }
        if let Some(mut window) = claude_meter(
            id,
            format!("Weekly ({name})"),
            Kind::Weekly,
            10080,
            row,
            true,
        ) {
            window.models.push(name.to_owned());
            windows.push(window);
        }
    }
    for (key, name) in [
        ("seven_day_sonnet", "Sonnet"),
        ("seven_day_opus", "Opus"),
        ("seven_day_haiku", "Haiku"),
        ("seven_day_fable", "Fable"),
    ] {
        let id = format!("seven_day:{}", slug(name));
        if windows.iter().any(|w| w.id == id) {
            continue;
        }
        if let Some(mut window) = claude_meter(
            id,
            format!("Weekly ({name})"),
            Kind::Weekly,
            10080,
            &body[key],
            false,
        ) {
            window.models.push(name.to_owned());
            windows.push(window);
        }
    }
    let extra = &body["extra_usage"];
    let spend = &body["spend"];
    if let Some(percent) = (spend["enabled"] == true)
        .then(|| number(&spend["percent"]))
        .flatten()
        .or_else(|| {
            (extra["is_enabled"] == true)
                .then(|| number(&extra["utilization"]))
                .flatten()
        })
    {
        windows.push(Window::new(
            "monthly_spend",
            Kind::Monthly,
            "Monthly spend",
            percent,
            None,
            Some(43200),
        ));
    }
    windows
}

fn relative_reset(row: &Value, checked_at: DateTime<Utc>) -> Option<String> {
    let seconds = number(&row["reset_after_seconds"]).filter(|seconds| *seconds >= 0.0)?;
    let target = checked_at.timestamp().checked_add(seconds as i64)?;
    DateTime::from_timestamp(target, 0).map(iso)
}

fn codex_reset(row: &Value, checked_at: DateTime<Utc>) -> Option<String> {
    epoch(&row["reset_at"]).or_else(|| relative_reset(row, checked_at))
}

fn codex_windows(
    rate: &Value,
    scope: Option<&str>,
    checked_at: DateTime<Utc>,
    windows: &mut Vec<Window>,
) {
    for (key, id) in [
        ("primary_window", "primary"),
        ("secondary_window", "secondary"),
    ] {
        let row = &rate[key];
        let Some(used) = number(&row["used_percent"]) else {
            continue;
        };
        let minutes = row["limit_window_seconds"]
            .as_u64()
            .filter(|s| *s > 0)
            .map(|s| s.div_ceil(60));
        let kind = Kind::for_minutes(minutes);
        let (id, label) = scope.map_or_else(
            || (id.to_owned(), kind.label().to_owned()),
            |scope| {
                (
                    format!("{}:{id}", slug(scope)),
                    format!("{} ({scope})", kind.label()),
                )
            },
        );
        if windows.iter().all(|w| w.id != id) {
            windows.push(Window::new(
                id,
                kind,
                label,
                used,
                codex_reset(row, checked_at),
                minutes,
            ));
        }
    }
}

pub(super) fn codex(body: &Value, checked_at: DateTime<Utc>) -> Vec<Window> {
    let mut windows = Vec::new();
    codex_windows(&body["rate_limit"], None, checked_at, &mut windows);
    codex_windows(
        &body["code_review_rate_limit"],
        Some("Code review"),
        checked_at,
        &mut windows,
    );
    for row in body["additional_rate_limits"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(scope) = row["limit_name"]
            .as_str()
            .or_else(|| row["metered_feature"].as_str())
        {
            codex_windows(&row["rate_limit"], Some(scope), checked_at, &mut windows);
        }
    }
    for limit in [
        &body["individual_limit"],
        &body["rate_limit"]["individual_limit"],
        &body["spend_control"]["individual_limit"],
    ] {
        if let Some(remaining) = number(&limit["remaining_percent"]) {
            windows.push(Window::new(
                "individual",
                Kind::Monthly,
                "Monthly credit limit",
                100.0 - remaining,
                epoch(&limit["resets_at"])
                    .or_else(|| iso_value(&limit["resets_at"]))
                    .or_else(|| relative_reset(limit, checked_at)),
                Some(43200),
            ));
            break;
        }
    }
    windows
}

const GO_METERS: [(&str, &str, Kind, u64); 3] = [
    ("fiveHour", "rolling", Kind::Session, 300),
    ("week", "weekly", Kind::Weekly, 10080),
    ("month", "monthly", Kind::Monthly, 43200),
];

pub(super) fn opencode_console(body: &Value) -> Vec<Window> {
    GO_METERS
        .into_iter()
        .filter_map(|(key, id, kind, minutes)| {
            let meter = &body["access"]["meters"][key];
            let limit = number(&meter["limitMicroCents"]).filter(|n| *n > 0.0)?;
            let used = number(&meter["usedMicroCents"])?;
            let mut w = Window::new(
                id,
                kind,
                kind.label(),
                100.0 * used / limit,
                iso_value(&meter["resetsAt"]),
                Some(minutes),
            );
            w.used_usd = Some(used / 100_000_000.0);
            w.limit_usd = Some(limit / 100_000_000.0);
            Some(w)
        })
        .collect()
}

pub(super) fn opencode_usage(body: &Value) -> Vec<Window> {
    GO_METERS
        .into_iter()
        .filter_map(|(_, id, kind, minutes)| {
            let meter = body.get("usage").unwrap_or(body).get(id)?;
            Some(Window::new(
                id,
                kind,
                kind.label(),
                number(&meter["percent"])?,
                iso_value(&meter["resetsAt"]),
                Some(minutes),
            ))
        })
        .collect()
}

pub(super) fn gemini_groups(groups: &Value, _cli: bool) -> Vec<Window> {
    groups
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|group| group["buckets"].as_array().into_iter().flatten())
        .filter_map(|bucket| {
            if bucket["disabled"].as_bool() == Some(true) {
                return None;
            }
            let id = string(&bucket["id"]).or_else(|| string(&bucket["bucketId"]))?;
            let window = bucket["window"].as_str().unwrap_or("");
            let (kind, minutes) = if window == "5h" || id.ends_with("-5h") {
                (Kind::Session, Some(300))
            } else if window == "weekly" || window == "week" || id.ends_with("-weekly") {
                (Kind::Weekly, Some(10080))
            } else {
                (Kind::Other, None)
            };
            let default_label = string(&bucket["name"])
                .or_else(|| string(&bucket["displayName"]))
                .unwrap_or_else(|| kind.label().to_owned());
            let label = if id.starts_with("3p-") {
                format!("Claude and GPT {}", kind.label())
            } else if id.starts_with("gemini-") {
                format!("Gemini {}", kind.label())
            } else {
                default_label
            };
            let fraction = number(&bucket["remaining_fraction"])
                .or_else(|| number(&bucket["remainingFraction"]))?;
            let reset = bucket["reset_time"]
                .as_str()
                .or_else(|| bucket["resetTime"].as_str())
                .or_else(|| bucket["resetsAt"].as_str())
                .unwrap_or("");
            let resets_at = DateTime::parse_from_rfc3339(reset)
                .ok()
                .filter(|time| time.timestamp() > 0)
                .map(|time| iso(time.to_utc()));
            Some(Window::new(
                id,
                kind,
                label,
                (1.0 - fraction) * 100.0,
                resets_at,
                minutes,
            ))
        })
        .collect()
}

pub(super) fn gemini_cache(rows: &Value) -> Vec<Window> {
    rows.as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let kind = match row["kind"].as_str() {
                Some("session") => Kind::Session,
                Some("weekly") => Kind::Weekly,
                Some("monthly") => Kind::Monthly,
                _ => Kind::Other,
            };
            let mut w = Window::new(
                string(&row["id"])?,
                kind,
                string(&row["label"]).unwrap_or_else(|| kind.label().to_owned()),
                number(&row["usedPercent"])?,
                iso_value(&row["resetsAt"]),
                row["windowDurationMins"].as_u64().filter(|n| *n > 0),
            );
            w.models = row["modelIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(string)
                .collect();
            Some(w)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slug_keeps_pure_ascii_models_unchanged() {
        assert_eq!(slug("Opus"), "opus");
        assert_eq!(slug("GPT-5.3-Codex-Spark"), "gpt-5-3-codex-spark");
        assert_eq!(slug("Sonnet"), "sonnet");
    }

    #[test]
    fn slug_disambiguates_non_ascii_model_names() {
        for name in ["模型甲", "模型乙"] {
            let id = slug(name);
            assert!(id.starts_with("u-"), "{id}");
            let hash = id.strip_prefix("u-").unwrap();
            assert_eq!(hash.len(), 8);
            assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        }
        assert_ne!(slug("模型甲"), slug("模型乙"));
        // Mixed ASCII + non-ASCII keeps the ASCII part and still gets a deterministic suffix.
        let mixed = slug("Claude-模型");
        assert!(mixed.starts_with("claude-"), "{mixed}");
        assert_eq!(mixed.len(), "claude-".len() + 8);
        assert_eq!(mixed, slug("Claude-模型"));

        let body = json!({
            "limits": [
                {
                    "kind": "weekly_scoped",
                    "scope": {"model": {"display_name": "模型甲"}},
                    "percent": 10.0
                },
                {
                    "kind": "weekly_scoped",
                    "scope": {"model": {"display_name": "模型乙"}},
                    "percent": 20.0
                }
            ]
        });
        let windows = claude(&body);
        assert_eq!(windows.len(), 2);
        assert_ne!(windows[0].id, windows[1].id);
        assert!(windows.iter().all(|w| w.id.starts_with("seven_day:u-")));
    }

    #[test]
    fn codex_relative_reset_uses_checked_at() {
        let checked_at: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-12-17T00:00:00Z")
            .unwrap()
            .to_utc();
        let body = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 6,
                    "limit_window_seconds": 18000,
                    "reset_after_seconds": 3600
                },
                "secondary_window": {
                    "used_percent": 24,
                    "limit_window_seconds": 604800,
                    "reset_at": 1766000000i64,
                    "reset_after_seconds": 10
                }
            }
        });
        let windows = codex(&body, checked_at);
        let primary = windows.iter().find(|w| w.id == "primary").unwrap();
        assert_eq!(primary.resets_at.as_deref(), Some("2026-12-17T01:00:00Z"));
        assert_eq!(primary.window_minutes, Some(300));
        let secondary = windows.iter().find(|w| w.id == "secondary").unwrap();
        assert_eq!(
            secondary.resets_at.as_deref(),
            Some(iso(DateTime::from_timestamp(1766000000, 0).unwrap())).as_deref()
        );
    }

    #[test]
    fn gemini_groups_skip_disabled_and_accept_alternatives() {
        let groups = json!([
            {"buckets": [
                {
                    "id": "gemini-disabled",
                    "remaining_fraction": 0.1,
                    "window": "5h",
                    "disabled": true,
                    "reset_time": "2026-12-17T05:00:00Z"
                },
                {
                    "id": "gemini-5h",
                    "name": "Five Hour",
                    "remaining_fraction": 0.75,
                    "reset_time": "2026-12-17T05:00:00Z"
                },
                {
                    "bucketId": "3p-weekly",
                    "remainingFraction": 0.5
                },
                {
                    "id": "misc-bucket",
                    "remainingFraction": 0.9,
                    "window": "weekly"
                }
            ]}
        ]);
        let windows = gemini_groups(&groups, false);
        assert_eq!(windows.len(), 3);
        assert!(windows.iter().all(|w| w.id != "gemini-disabled"));
        let five = windows.iter().find(|w| w.id == "gemini-5h").unwrap();
        assert!(matches!(five.kind, Kind::Session));
        assert_eq!(five.window_minutes, Some(300));
        assert_eq!(five.used_percent, 25.0);
        assert_eq!(five.resets_at.as_deref(), Some("2026-12-17T05:00:00Z"));
        let weekly = windows.iter().find(|w| w.id == "3p-weekly").unwrap();
        assert!(matches!(weekly.kind, Kind::Weekly));
        assert_eq!(weekly.window_minutes, Some(10080));
        assert_eq!(weekly.used_percent, 50.0);
        let misc = windows.iter().find(|w| w.id == "misc-bucket").unwrap();
        assert!(matches!(misc.kind, Kind::Weekly));
        assert_eq!(misc.window_minutes, Some(10080));
    }
}
