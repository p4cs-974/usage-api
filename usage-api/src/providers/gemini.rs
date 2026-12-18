use super::{
    Credential, Data, Failure, Fetch, MAX_JSON, guarded_origin, home, read_json, receive, string,
    url, windows,
};
use crate::model::{Source, SourceKind, Status, iso};
use chrono::DateTime;
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsStr,
    io::{self, Read},
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};

const SIGKILL: i32 = 9;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

pub(super) const CACHE: Source =
    Source::new(SourceKind::LocalCache, "~/.t3/caches/antigravity.json");
pub(super) const CLI: Source = Source::new(SourceKind::Cli, "agy usage --json");
pub(super) const HTTP: Source = Source::new(
    SourceKind::Live,
    "POST /v1internal:retrieveUserQuotaSummary",
);
const MAX_AGE: Duration = Duration::from_secs(15 * 60);
const DEFAULT_HTTP_HOST: &str = "https://daily-cloudcode-pa.googleapis.com";

pub(super) fn fetch(
    agent: &ureq::Agent,
    fresh: bool,
    previous_cli: Option<SystemTime>,
) -> Option<Fetch> {
    let base = match guarded_origin(HTTP, "GEMINI_BASE_URL", DEFAULT_HTTP_HOST, "GEMINI_TOKEN") {
        Ok(base) => base,
        Err(failure) => return Some(Err(failure)),
    };
    let cli_age = previous_cli.and_then(|time| time.elapsed().ok());
    let recent_cli = cli_age.is_some_and(|age| age <= MAX_AGE);
    if let Some(bin) = env::var_os("GEMINI_AGY_BIN") {
        return (fresh || !recent_cli).then(|| cli(&bin));
    }
    if let Some(token) = env::var_os("GEMINI_TOKEN") {
        let credential = token
            .into_string()
            .ok()
            .filter(|value| !value.is_empty())
            .map(Credential::new)
            .ok_or_else(|| Failure::missing(HTTP));
        return Some(credential.and_then(|auth| {
            let path = "/v1internal:retrieveUserQuotaSummary";
            let response = agent
                .post(url(&base, path))
                .header("Authorization", format!("Bearer {}", auth.token))
                .send_json(json!({}));
            let (source, body) = receive(response, HTTP)?;
            Data::new(source, None, windows::gemini_groups(&body["groups"], false))
        }));
    }

    if !fresh {
        if let Some((age, data)) = local_cache()
            && age <= MAX_AGE
            && cli_age.is_none_or(|cli_age| age <= cli_age)
        {
            return Some(Ok(data));
        }
        if recent_cli {
            return None;
        }
    }

    Some(cli(OsStr::new("agy")))
}

fn inherited_env(key: &OsStr) -> bool {
    let Some(key) = key.to_str() else {
        return false;
    };
    matches!(key, "PATH" | "HOME" | "LANG" | "TMPDIR")
        || key.starts_with("XDG_")
        || key.starts_with("AGY_")
}

fn cache_path(t3code_home: Option<&OsStr>, home: &Path) -> PathBuf {
    t3code_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".t3"))
        .join("caches/antigravity.json")
}

fn local_cache() -> Option<(Duration, Data)> {
    local_cache_from(&cache_path(env::var_os("T3CODE_HOME").as_deref(), &home()))
}

fn local_cache_from(path: &Path) -> Option<(Duration, Data)> {
    let body = read_json(path)?;
    let quota = &body["usageLimits"];
    if quota["unavailable"].is_object() {
        return None;
    }
    let checked_at = DateTime::parse_from_rfc3339(quota["checkedAt"].as_str()?)
        .ok()?
        .to_utc();
    let age = SystemTime::from(checked_at).elapsed().unwrap_or_default();
    let mut data = Data::new(
        CACHE,
        string(&quota["plan"]),
        windows::gemini_cache(&quota["windows"]),
    )
    .ok()?;
    data.checked_at = iso(checked_at);
    Some((age, data))
}

fn cli(bin: &OsStr) -> Fetch {
    let cli_error = || {
        Failure::new(
            CLI,
            Status::Error,
            "cli_error",
            "Could not read quota from agy.",
        )
    };
    let (status, stdout, stderr) = run_cli(bin).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            Failure::new(
                CLI,
                Status::Unavailable,
                "missing_cli",
                "Install and sign in to agy.",
            )
        } else {
            cli_error()
        }
    })?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr).to_ascii_lowercase();
        return Err(if stderr.contains("sign in") || stderr.contains("401") {
            Failure::expired(CLI)
        } else if stderr.contains("429") {
            Failure::rate_limited(CLI, None)
        } else {
            cli_error()
        });
    }
    let body: Value = serde_json::from_slice(&stdout).map_err(|_| Failure::invalid(CLI))?;
    if !body.is_object() {
        return Err(Failure::invalid(CLI));
    }
    let source = CLI.marked(body["simulated"] == true);
    let mut data = Data::new(
        source,
        None,
        windows::gemini_groups(&body["command"]["data"]["groups"], true),
    )?;
    data.ran_cli = true;
    Ok(data)
}

fn drain(socket: &mut UnixStream, output: &mut Vec<u8>) -> io::Result<()> {
    let mut chunk = [0; 4096];
    loop {
        match socket.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) if output.len() + n <= MAX_JSON as usize => output.extend_from_slice(&chunk[..n]),
            Ok(_) => return Err(io::Error::other("agy output exceeds limit")),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn run_cli(bin: &OsStr) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    run_cli_timeout(bin, Duration::from_secs(15))
}

fn run_cli_timeout(bin: &OsStr, timeout: Duration) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    let (mut out, child_out) = UnixStream::pair()?;
    let (mut err, child_err) = UnixStream::pair()?;
    out.set_nonblocking(true)?;
    err.set_nonblocking(true)?;
    let mut command = Command::new(bin);
    command
        .args(["--log-file", "/dev/null", "usage", "--json"])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(OwnedFd::from(child_out))
        .stderr(OwnedFd::from(child_err))
        .process_group(0);
    // Pass only the environment agy needs; never leak our tokens.
    for (key, value) in env::vars_os() {
        if inherited_env(&key) {
            command.env(key, value);
        }
    }
    let mut child = command.spawn()?;

    let deadline = Instant::now() + timeout;
    let result = (|| {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        loop {
            let status = child.try_wait()?;
            drain(&mut out, &mut stdout)?;
            drain(&mut err, &mut stderr)?;
            if let Some(status) = status {
                return Ok((status, stdout, stderr));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "agy timed out"));
            }
            thread::sleep(Duration::from_millis(20));
        }
    })();
    if result.is_err() {
        kill_group(&mut child);
    }
    result
}

fn kill_group(child: &mut Child) {
    let pid = child.id() as i32;
    if pid > 0 && unsafe { kill(-pid, SIGKILL) } == 0 {
        let _ = child.wait();
        return;
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::guarded_origin_value;

    #[test]
    fn gemini_http_origin_rules() {
        assert_eq!(
            guarded_origin_value(None, DEFAULT_HTTP_HOST, true).unwrap(),
            DEFAULT_HTTP_HOST
        );
        assert_eq!(
            guarded_origin_value(Some("http://127.0.0.1:4201"), DEFAULT_HTTP_HOST, true).unwrap(),
            "http://127.0.0.1:4201"
        );
        // Base URL alone without an explicit token is rejected.
        assert!(
            guarded_origin_value(Some("http://127.0.0.1:4201"), DEFAULT_HTTP_HOST, false).is_err()
        );
        // Userinfo and non-loopback plain http are rejected.
        assert!(
            guarded_origin_value(
                Some("http://localhost:x@evil.example"),
                DEFAULT_HTTP_HOST,
                true
            )
            .is_err()
        );
        assert!(
            guarded_origin_value(Some("http://evil.example"), DEFAULT_HTTP_HOST, true).is_err()
        );
    }

    #[test]
    fn cache_path_honors_t3code_home() {
        let home = Path::new("/tmp/home");
        assert_eq!(
            cache_path(Some(OsStr::new("/tmp/custom-t3")), home),
            PathBuf::from("/tmp/custom-t3/caches/antigravity.json")
        );
        assert_eq!(
            cache_path(None, home),
            home.join(".t3/caches/antigravity.json")
        );
        assert_eq!(
            cache_path(Some(OsStr::new("")), home),
            home.join(".t3/caches/antigravity.json")
        );
    }

    #[test]
    fn local_cache_reads_synthetic_fixture() {
        let dir = std::env::temp_dir().join(format!("usage-api-t3cache-{}", std::process::id()));
        let path = dir.join("antigravity.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let checked = iso(SystemTime::now().into());
        let body = json!({
            "usageLimits": {
                "checkedAt": checked,
                "plan": "pro",
                "windows": [{
                    "id": "gemini-5h",
                    "kind": "session",
                    "label": "Session (5h)",
                    "usedPercent": 25.0,
                    "windowDurationMins": 300
                }]
            }
        });
        std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
        let (age, data) = local_cache_from(&path).expect("cache data");
        assert!(age <= Duration::from_secs(5));
        assert_eq!(data.windows.len(), 1);
        assert_eq!(data.windows[0].used_percent, 25.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn agy_timeout_kills_entire_process_group() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("usage-api-pgid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("grandchild.pid");
        let script = dir.join("fake-agy.sh");
        let body = format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
            pidfile.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = run_cli_timeout(script.as_os_str(), Duration::from_millis(500)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let pid_text = std::fs::read_to_string(&pidfile).unwrap();
        let pid: i32 = pid_text.trim().parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok();
            let dead = match stat {
                None => true,
                Some(text) => text
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().next())
                    .is_some_and(|state| state == "Z"),
            };
            if dead {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "grandchild {pid} survived group kill"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_child_env_whitelist_drops_tokens() {
        for allowed in [
            "PATH",
            "HOME",
            "LANG",
            "TMPDIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        ] {
            assert!(inherited_env(OsStr::new(allowed)), "{allowed}");
        }
        for dropped in [
            "CLAUDE_TOKEN",
            "CODEX_TOKEN",
            "GEMINI_TOKEN",
            "OPENCODE_TOKEN",
            "USAGE_API_TOKEN",
            "OPENAI_API_KEY",
            "SOME_SECRET",
        ] {
            assert!(!inherited_env(OsStr::new(dropped)), "{dropped}");
        }
    }
}
