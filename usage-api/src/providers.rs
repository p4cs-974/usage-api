mod gemini;
mod windows;

use crate::model::{Problem, Source, SourceKind, Status, Window, iso, now};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::Value;
use std::{
    env,
    fs::File,
    io::{BufReader, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const MAX_JSON: u64 = 1024 * 1024;
const CLAUDE: Source = Source::new(SourceKind::Live, "GET /api/oauth/usage");
const CLAUDE_CACHE: Source = Source::new(
    SourceKind::LocalCache,
    "~/.claude.json cachedUsageUtilization",
);
const CODEX: Source = Source::new(SourceKind::Live, "GET /backend-api/wham/usage");
const OPENCODE: Source = Source::new(SourceKind::Live, "GET /console/api/go/status");
const OPENCODE_FALLBACK: Source = Source::new(SourceKind::Live, "GET /inference/go/v1/usage");
const OPENCODE_ZEN: Source = Source::new(SourceKind::Live, "GET /zen/go/v1/usage");

#[derive(Clone, Copy)]
pub enum Provider {
    Claude,
    Codex,
    Gemini,
    OpenCode,
}

impl Provider {
    pub const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::Gemini, Self::OpenCode];

    pub fn id(self) -> &'static str {
        ["claude", "codex", "gemini", "opencode-go"][self as usize]
    }

    pub fn label(self) -> &'static str {
        ["Claude", "Codex", "Gemini", "OpenCode Go"][self as usize]
    }

    pub fn source(self) -> Source {
        match self {
            Self::Claude => CLAUDE,
            Self::Codex => CODEX,
            Self::Gemini => gemini::CACHE,
            Self::OpenCode => OPENCODE,
        }
    }

    pub fn fetch(
        self,
        agent: &ureq::Agent,
        fresh: bool,
        previous_cli: Option<SystemTime>,
    ) -> Option<Fetch> {
        match self {
            Self::Claude => Some(claude(agent)),
            Self::Codex => Some(codex(agent)),
            Self::Gemini => gemini::fetch(agent, fresh, previous_cli),
            Self::OpenCode => Some(opencode(agent)),
        }
    }
}

pub type Fetch = Result<Data, Failure>;

pub struct Data {
    pub source: Source,
    pub checked_at: String,
    pub plan: Option<String>,
    pub windows: Vec<Window>,
    pub ran_cli: bool,
}

impl Data {
    fn new(source: Source, plan: Option<String>, windows: Vec<Window>) -> Fetch {
        if windows.is_empty() {
            return Err(Failure::invalid(source));
        }
        Ok(Self {
            source,
            checked_at: now(),
            plan,
            windows,
            ran_cli: false,
        })
    }
}

pub struct Failure {
    pub source: Source,
    pub status: Status,
    pub problem: Problem,
    pub retry: Option<Duration>,
    pub fallback: Option<Box<Data>>,
    http_status: Option<u16>,
}

impl Failure {
    pub(crate) fn new(
        source: Source,
        status: Status,
        code: &'static str,
        message: &'static str,
    ) -> Self {
        Self {
            source,
            status,
            problem: Problem { code, message },
            retry: None,
            fallback: None,
            http_status: None,
        }
    }

    pub(crate) fn invalid(source: Source) -> Self {
        Self::new(
            source,
            Status::Error,
            "invalid_response",
            invalid_message(source),
        )
    }

    pub(crate) fn expired(source: Source) -> Self {
        Self::new(
            source,
            Status::AuthExpired,
            "auth_expired",
            expired_message(source),
        )
    }

    fn missing(source: Source) -> Self {
        Self::new(
            source,
            Status::Unavailable,
            "missing_credentials",
            "No readable provider credential.",
        )
    }

    fn rate_limited(source: Source, retry: Option<Duration>) -> Self {
        let mut failure = Self::new(
            source,
            Status::Error,
            "rate_limited",
            "The provider rate-limited the quota request.",
        );
        failure.retry = retry.or(Some(Duration::from_secs(300)));
        failure
    }
}

const CLAUDE_EXPIRED_MESSAGE: &str = "Claude OAuth token expired; run `claude` once to refresh.";
const CODEX_EXPIRED_MESSAGE: &str = "Codex session token expired; run `codex login` to refresh.";
const GEMINI_EXPIRED_MESSAGE: &str = "Gemini token expired; run `agy` once to sign in again.";
const OPENCODE_EXPIRED_MESSAGE: &str =
    "OpenCode Go token expired; run `opencode auth login` to refresh.";

fn expired_message(source: Source) -> &'static str {
    match source.detail {
        d if d == CLAUDE.detail => CLAUDE_EXPIRED_MESSAGE,
        d if d == CODEX.detail => CODEX_EXPIRED_MESSAGE,
        d if d == OPENCODE.detail || d == OPENCODE_FALLBACK.detail || d == OPENCODE_ZEN.detail => {
            OPENCODE_EXPIRED_MESSAGE
        }
        d if d == gemini::HTTP.detail || d == gemini::CLI.detail => GEMINI_EXPIRED_MESSAGE,
        _ => "Sign in again with the provider client.",
    }
}

fn invalid_message(source: Source) -> &'static str {
    match source.detail {
        d if d == CLAUDE.detail => {
            "Claude usage endpoint returned an unexpected response shape (no usable quota windows)."
        }
        d if d == CLAUDE_CACHE.detail => {
            "Claude local cache returned an unexpected response shape (no usable quota windows)."
        }
        d if d == CODEX.detail => {
            "Codex usage endpoint returned an unexpected response shape (no usable quota windows)."
        }
        d if d == OPENCODE.detail || d == OPENCODE_FALLBACK.detail || d == OPENCODE_ZEN.detail => {
            "OpenCode Go usage endpoint returned an unexpected response shape (no usable quota windows)."
        }
        d if d == gemini::HTTP.detail => {
            "Gemini quota endpoint returned an unexpected response shape (no usable quota windows)."
        }
        d if d == gemini::CLI.detail => {
            "Gemini CLI returned an unexpected response shape (no usable quota windows)."
        }
        d if d == gemini::CACHE.detail => {
            "Gemini local cache returned an unexpected response shape (no usable quota windows)."
        }
        _ => "The provider returned an unexpected or unusable response shape.",
    }
}

fn validate_object(source: Source, value: Value) -> Result<Value, Failure> {
    if value.is_object() {
        Ok(value)
    } else {
        Err(Failure::invalid(source))
    }
}

fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn read_json(path: &Path) -> Option<Value> {
    let mut reader = BufReader::new(File::open(path).ok()?).take(MAX_JSON + 1);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_JSON {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn string(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn expired_ms(value: &Value) -> bool {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    value
        .as_u64()
        .is_some_and(|ms| u128::from(ms) <= now.as_millis())
}

struct Credential {
    token: String,
    extra_header: Option<(&'static str, String)>,
    plan: Option<String>,
}

impl Credential {
    fn new(token: String) -> Self {
        Self {
            token,
            extra_header: None,
            plan: None,
        }
    }
}

fn credential_override(name: &str, source: Source) -> Option<Result<Credential, Failure>> {
    env::var_os(name).map(|token| {
        token
            .into_string()
            .ok()
            .filter(|s| !s.is_empty())
            .map(Credential::new)
            .ok_or_else(|| Failure::missing(source))
    })
}

fn claude_credential() -> Result<Credential, Failure> {
    if let Some(value) = credential_override("CLAUDE_TOKEN", CLAUDE) {
        return value;
    }
    let dir = env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".claude"));
    claude_credential_from(&dir)
}

fn claude_credential_from(dir: &Path) -> Result<Credential, Failure> {
    let value =
        read_json(&dir.join(".credentials.json")).ok_or_else(|| Failure::missing(CLAUDE))?;
    let oauth = &value["claudeAiOauth"];
    let mut auth =
        Credential::new(string(&oauth["accessToken"]).ok_or_else(|| Failure::missing(CLAUDE))?);
    if expired_ms(&oauth["expiresAt"]) {
        return Err(Failure::expired(CLAUDE));
    }
    auth.plan = string(&oauth["subscriptionType"]);
    Ok(auth)
}

fn codex_credential() -> Result<Credential, Failure> {
    if let Some(value) = credential_override("CODEX_TOKEN", CODEX) {
        return value;
    }
    let dir = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".codex"));
    let value = read_json(&dir.join("auth.json")).ok_or_else(|| Failure::missing(CODEX))?;
    let tokens = &value["tokens"];
    let mut auth =
        Credential::new(string(&tokens["access_token"]).ok_or_else(|| Failure::missing(CODEX))?);
    auth.extra_header = string(&tokens["account_id"]).map(|id| ("ChatGPT-Account-Id", id));
    Ok(auth)
}

fn opencode_credential() -> Result<Credential, Failure> {
    if let Some(value) = credential_override("OPENCODE_TOKEN", OPENCODE) {
        return value;
    }
    let missing = || Failure::missing(OPENCODE);
    let path = env::var_os("OPENCODE_DB")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home().join(".local/share"))
                .join("opencode/opencode.db")
        });
    let path = path.canonicalize().map_err(|_| missing())?;
    let path_with_suffix = |suffix: &str| {
        let mut sidecar = path.clone().into_os_string();
        sidecar.push(suffix);
        PathBuf::from(sidecar)
    };
    let wal = path_with_suffix("-wal");
    let journal = path_with_suffix("-journal");
    let without_journal =
        || matches!(wal.try_exists(), Ok(false)) && matches!(journal.try_exists(), Ok(false));
    let before = path.metadata().map_err(|_| missing())?;
    let idle = without_journal();
    let db = open_opencode_db(&path, idle)?;
    let credential = query_opencode_db(&db);
    if idle {
        let after = path.metadata().map_err(|_| missing())?;
        if !without_journal() || file_identity(&before) != file_identity(&after) {
            return Err(missing());
        }
    }
    credential
}

fn open_opencode_db(path: &Path, idle: bool) -> Result<Connection, Failure> {
    // An idle WAL database would otherwise get new sidecars on a read-only open.
    const PATH_ESCAPE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'/');
    let encoded = percent_encode(path.as_os_str().as_encoded_bytes(), PATH_ESCAPE);
    let immutable = u8::from(idle);
    let uri = format!("file:{encoded}?mode=ro&readonly_shm=1&immutable={immutable}");
    Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|_| Failure::missing(OPENCODE))
}

fn file_identity(m: &std::fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}

pub(crate) struct SqliteIdentityCheck {
    path: PathBuf,
    before: std::fs::Metadata,
    idle: bool,
}

impl SqliteIdentityCheck {
    /// Re-check that the database is still the same untouched idle file.
    pub(crate) fn unchanged(&self) -> bool {
        if !self.idle {
            return true;
        }
        let path_with_suffix = |suffix: &str| {
            let mut sidecar = self.path.clone().into_os_string();
            sidecar.push(suffix);
            PathBuf::from(sidecar)
        };
        let wal = path_with_suffix("-wal");
        let journal = path_with_suffix("-journal");
        let without_journal =
            || matches!(wal.try_exists(), Ok(false)) && matches!(journal.try_exists(), Ok(false));
        let Ok(after) = self.path.metadata() else {
            return false;
        };
        without_journal() && file_identity(&self.before) == file_identity(&after)
    }
}

/// Read-only SQLite open with the same no-sidecar safeguard as credential discovery.
/// Call `check.unchanged()` after the last query.
pub(crate) fn open_sqlite_readonly(path: &Path) -> Option<(Connection, SqliteIdentityCheck)> {
    let path = path.canonicalize().ok()?;
    let path_with_suffix = |suffix: &str| {
        let mut sidecar = path.clone().into_os_string();
        sidecar.push(suffix);
        PathBuf::from(sidecar)
    };
    let wal = path_with_suffix("-wal");
    let journal = path_with_suffix("-journal");
    let without_journal =
        || matches!(wal.try_exists(), Ok(false)) && matches!(journal.try_exists(), Ok(false));
    let before = path.metadata().ok()?;
    let idle = without_journal();
    let db = open_opencode_db(&path, idle).ok()?;
    let check = SqliteIdentityCheck { path, before, idle };
    if !check.unchanged() {
        return None;
    }
    Some((db, check))
}

fn query_opencode_db(db: &Connection) -> Result<Credential, Failure> {
    let missing = || Failure::missing(OPENCODE);
    db.busy_timeout(Duration::from_secs(1))
        .map_err(|_| missing())?;
    let mut stmt = db
        .prepare(
            "SELECT integration_id, value FROM credential
         WHERE integration_id IN ('opencode', 'opencode-go') AND active = 1
         ORDER BY integration_id, time_updated DESC",
        )
        .map_err(|_| missing())?;
    let mut rows = stmt.query([]).map_err(|_| missing())?;
    let mut saw_expired = false;
    while let Some(row) = rows.next().map_err(|_| missing())? {
        let id = row.get_ref(0).ok().and_then(|v| v.as_str().ok());
        let Some(value) = row
            .get_ref(1)
            .ok()
            .and_then(|v| v.as_bytes().ok())
            .filter(|b| b.len() as u64 <= MAX_JSON)
            .and_then(|b| serde_json::from_slice::<Value>(b).ok())
        else {
            continue;
        };
        if id == Some("opencode-go") {
            if let Some(key) = string(&value["key"]) {
                return Ok(Credential::new(key));
            }
        } else if let Some(token) = string(&value["access"]) {
            if expired_ms(&value["expires"]) {
                saw_expired = true;
                continue;
            }
            let mut auth = Credential::new(token);
            auth.extra_header = string(&value["metadata"]["orgID"]).map(|org| ("x-org-id", org));
            return Ok(auth);
        }
    }
    Err(if saw_expired {
        Failure::expired(OPENCODE)
    } else {
        missing()
    })
}

const CLAUDE_DEFAULT_ORIGIN: &str = "https://api.anthropic.com";
const CODEX_DEFAULT_ORIGIN: &str = "https://chatgpt.com";
const OPENCODE_DEFAULT_ORIGIN: &str = "https://opencode.ai";

fn validate_origin(origin: &str) -> Result<(), &'static str> {
    let (scheme, rest) = origin
        .split_once("://")
        .ok_or("Base URL must start with http:// or https://.")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("Base URL must use http or https.");
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err("Base URL is missing a host.");
    }
    if authority.contains('@') {
        return Err("Base URL must not contain userinfo.");
    }
    if authority
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("Base URL contains invalid characters.");
    }
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let end = after_open
            .find(']')
            .ok_or("Base URL has an invalid IPv6 host.")?;
        let after = &after_open[end + 1..];
        if !after.is_empty() {
            let port = after
                .strip_prefix(':')
                .ok_or("Base URL has an invalid port.")?;
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return Err("Base URL has an invalid port.");
            }
        }
        &after_open[..end]
    } else if authority.contains(':') {
        let (host, port) = authority
            .split_once(':')
            .ok_or("Base URL has an invalid host or port.")?;
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return Err("Base URL has an invalid host or port.");
        }
        host
    } else {
        authority
    };
    if host.is_empty() {
        return Err("Base URL is missing a host.");
    }
    if scheme == "http" {
        let host = host.to_ascii_lowercase();
        if !matches!(host.as_str(), "127.0.0.1" | "::1" | "localhost") {
            return Err("Plain http base URLs are only allowed for loopback hosts.");
        }
    }
    Ok(())
}

fn guarded_origin_value(
    base: Option<&str>,
    default: &str,
    has_token: bool,
) -> Result<String, &'static str> {
    let base = base.filter(|value| !value.is_empty()).unwrap_or(default);
    let custom = base.trim_end_matches('/') != default.trim_end_matches('/');
    if custom && !has_token {
        return Err("Custom base URL requires the matching token override.");
    }
    validate_origin(base)?;
    Ok(base.to_owned())
}

fn guarded_origin(
    source: Source,
    base_var: &str,
    default: &str,
    token_var: &str,
) -> Result<String, Failure> {
    let base = match env::var(base_var) {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => {
            return Err(Failure::new(
                source,
                Status::Error,
                "config_error",
                "Base URL is not valid UTF-8.",
            ));
        }
    };
    let has_token = env::var_os(token_var).is_some_and(|value| !value.is_empty());
    guarded_origin_value(base.as_deref(), default, has_token)
        .map_err(|message| Failure::new(source, Status::Error, "config_error", message))
}

fn url(origin: &str, path: &str) -> String {
    format!("{}{path}", origin.trim_end_matches('/'))
}

fn retry_after(headers: &ureq::http::HeaderMap) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let until = httpdate::parse_http_date(value).ok()?;
    Some(until.duration_since(SystemTime::now()).unwrap_or_default())
}

fn receive(
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    source: Source,
) -> Result<(Source, Value), Failure> {
    let mut response = response.map_err(|_| {
        Failure::new(
            source,
            Status::Error,
            "upstream_error",
            "Could not reach the provider.",
        )
    })?;
    let source = source.marked(
        response
            .headers()
            .get("x-simulated")
            .is_some_and(|marker| marker == "1"),
    );
    let status = response.status().as_u16();
    let retry = retry_after(response.headers());
    if response.status().is_success() {
        let value = response
            .body_mut()
            .with_config()
            .limit(MAX_JSON)
            .read_json()
            .map_err(|_| Failure::invalid(source))?;
        return validate_object(source, value).map(|value| (source, value));
    }

    let body = if status == 403 {
        response
            .body_mut()
            .with_config()
            .limit(MAX_JSON)
            .read_to_string()
            .unwrap_or_default()
    } else {
        String::new()
    };
    Err(status_failure(source, status, retry, &body))
}

fn body_indicates_expired_token(body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    [
        "invalid token",
        "invalid_token",
        "invalid bearer",
        "invalid authentication",
        "invalid credentials",
        "invalid_grant",
        "expired token",
        "token expired",
        "token has expired",
        "token_expired",
        "expired_token",
        "authentication token",
        "sign in again",
        "re-authenticate",
        "reauthenticate",
        "unauthorized",
    ]
    .iter()
    .any(|phrase| body.contains(phrase))
}

fn status_failure(source: Source, status: u16, retry: Option<Duration>, body: &str) -> Failure {
    let mut failure = match status {
        401 => Failure::expired(source),
        403 if body_indicates_expired_token(body) => Failure::expired(source),
        403 => Failure::new(
            source,
            Status::Error,
            "forbidden",
            "The provider forbade the quota request (403 Forbidden).",
        ),
        429 => Failure::rate_limited(source, retry),
        _ => Failure::new(
            source,
            Status::Error,
            "upstream_error",
            "The provider rejected the quota request.",
        ),
    };
    failure.http_status = Some(status);
    failure.retry = failure.retry.or(retry);
    failure
}

fn get(
    agent: &ureq::Agent,
    origin: &str,
    path: &str,
    source: Source,
    auth: &Credential,
    user_agent: &str,
    extra: Option<(&str, &str)>,
) -> Result<(Source, Value), Failure> {
    let mut request = agent
        .get(url(origin, path))
        .header("Authorization", format!("Bearer {}", auth.token))
        .header("User-Agent", user_agent)
        .header("Accept", "application/json");
    if let Some((key, value)) = &auth.extra_header {
        request = request.header(*key, value);
    }
    if let Some((key, value)) = extra {
        request = request.header(key, value);
    }
    receive(request.call(), source)
}

fn claude(agent: &ureq::Agent) -> Fetch {
    claude_live(agent).map_err(|mut failure| {
        if failure.problem.code != "config_error"
            && let Some(data) = claude_fallback()
        {
            failure.fallback = Some(Box::new(data));
        }
        failure
    })
}

fn claude_live(agent: &ureq::Agent) -> Fetch {
    let origin = guarded_origin(
        CLAUDE,
        "CLAUDE_BASE_URL",
        CLAUDE_DEFAULT_ORIGIN,
        "CLAUDE_TOKEN",
    )?;
    let auth = claude_credential()?;
    let (source, body) = get(
        agent,
        &origin,
        "/api/oauth/usage",
        CLAUDE,
        &auth,
        "claude-code/2.1.0",
        Some(("anthropic-beta", "oauth-2025-04-20")),
    )?;
    Data::new(source, auth.plan, windows::claude(&body))
}

#[derive(Deserialize)]
struct ClaudeJsonCache {
    #[serde(rename = "cachedUsageUtilization")]
    cached_usage_utilization: Option<CachedUsageUtilization>,
}

#[derive(Deserialize)]
struct CachedUsageUtilization {
    #[serde(rename = "fetchedAtMs")]
    fetched_at_ms: Option<Value>,
    utilization: Option<Value>,
}

fn fallback_path(has_token: bool, claude_json: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    if let Some(path) = claude_json.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(path));
    }
    if has_token {
        return None;
    }
    Some(home().join(".claude.json"))
}

fn claude_fallback() -> Option<Data> {
    let path = fallback_path(
        env::var_os("CLAUDE_TOKEN").is_some(),
        env::var_os("CLAUDE_JSON").as_deref(),
    )?;
    claude_fallback_from(&path)
}

fn claude_fallback_from(path: &Path) -> Option<Data> {
    // Stream-skip every key except cachedUsageUtilization; never retain or print them.
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file.take(64 * 1024 * 1024));
    let mut de = serde_json::Deserializer::from_reader(reader);
    let root = ClaudeJsonCache::deserialize(&mut de).ok()?;
    let cached = root.cached_usage_utilization?;
    let fetched_ms = cached
        .fetched_at_ms
        .as_ref()
        .and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|v| v as i64)))?;
    let fetched = chrono::DateTime::from_timestamp_millis(fetched_ms)?;
    let windows = windows::claude(cached.utilization.as_ref()?);
    if windows.is_empty() {
        return None;
    }
    Some(Data {
        source: CLAUDE_CACHE,
        checked_at: iso(fetched),
        plan: None,
        windows,
        ran_cli: false,
    })
}

fn codex(agent: &ureq::Agent) -> Fetch {
    let origin = guarded_origin(CODEX, "CODEX_BASE_URL", CODEX_DEFAULT_ORIGIN, "CODEX_TOKEN")?;
    let auth = codex_credential()?;
    let (source, body) = get(
        agent,
        &origin,
        "/backend-api/wham/usage",
        CODEX,
        &auth,
        "codex-cli/0.142.0",
        None,
    )?;
    let checked_at: chrono::DateTime<chrono::Utc> = SystemTime::now().into();
    let mut data = Data::new(
        source,
        string(&body["plan_type"]),
        windows::codex(&body, checked_at),
    )?;
    data.checked_at = iso(checked_at);
    Ok(data)
}

fn opencode(agent: &ureq::Agent) -> Fetch {
    let origin = guarded_origin(
        OPENCODE,
        "OPENCODE_BASE_URL",
        OPENCODE_DEFAULT_ORIGIN,
        "OPENCODE_TOKEN",
    )?;
    let auth = opencode_credential()?;
    let primary = get(
        agent,
        &origin,
        "/console/api/go/status",
        OPENCODE,
        &auth,
        "opencode",
        None,
    )
    .and_then(|(source, body)| {
        Data::new(
            source,
            string(&body["product"]),
            windows::opencode_console(&body),
        )
    });
    match primary {
        Ok(data) => return Ok(data),
        Err(failure) if failure.retry.is_some() => return Err(failure),
        Err(_) => {}
    }

    let fallback = get(
        agent,
        &origin,
        "/inference/go/v1/usage",
        OPENCODE_FALLBACK,
        &auth,
        "opencode",
        None,
    );
    let (source, body) = match fallback {
        Err(failure) if failure.http_status == Some(404) && failure.retry.is_none() => get(
            agent,
            &origin,
            "/zen/go/v1/usage",
            OPENCODE_ZEN,
            &auth,
            "opencode",
            None,
        )?,
        result => result?,
    };
    Data::new(source, None, windows::opencode_usage(&body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Kind, Window};
    use serde_json::json;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name)
    }

    #[test]
    fn claude_credential_expired_reports_actionable_auth_expired() {
        let dir =
            std::env::temp_dir().join(format!("usage-api-claude-cred-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            claude_credential_from(&dir).err().unwrap().problem.code,
            "missing_credentials"
        );
        let expired = json!({
            "claudeAiOauth": {"accessToken": "mock-token", "expiresAt": 1}
        });
        std::fs::write(
            dir.join(".credentials.json"),
            serde_json::to_vec(&expired).unwrap(),
        )
        .unwrap();
        let failure = claude_credential_from(&dir)
            .err()
            .expect("expired credential");
        assert!(matches!(failure.status, Status::AuthExpired));
        assert_eq!(failure.problem.code, "auth_expired");
        assert_eq!(
            failure.problem.message,
            "Claude OAuth token expired; run `claude` once to refresh."
        );

        let fresh = json!({
            "claudeAiOauth": {
                "accessToken": "mock-token",
                "expiresAt": 4_000_000_000_000u64,
                "subscriptionType": "max_20x"
            }
        });
        std::fs::write(
            dir.join(".credentials.json"),
            serde_json::to_vec(&fresh).unwrap(),
        )
        .unwrap();
        let auth = claude_credential_from(&dir).ok().expect("fresh credential");
        assert_eq!(auth.token, "mock-token");
        assert_eq!(auth.plan.as_deref(), Some("max_20x"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_messages_are_provider_specific_and_clear() {
        let cases = [
            (
                CLAUDE,
                "Claude OAuth token expired; run `claude` once to refresh.",
            ),
            (
                CODEX,
                "Codex session token expired; run `codex login` to refresh.",
            ),
            (
                gemini::HTTP,
                "Gemini token expired; run `agy` once to sign in again.",
            ),
            (
                gemini::CLI,
                "Gemini token expired; run `agy` once to sign in again.",
            ),
            (
                OPENCODE,
                "OpenCode Go token expired; run `opencode auth login` to refresh.",
            ),
            (
                OPENCODE_FALLBACK,
                "OpenCode Go token expired; run `opencode auth login` to refresh.",
            ),
            (
                OPENCODE_ZEN,
                "OpenCode Go token expired; run `opencode auth login` to refresh.",
            ),
        ];
        for (source, message) in cases {
            let failure = Failure::expired(source);
            assert!(matches!(failure.status, Status::AuthExpired));
            assert_eq!(failure.problem.code, "auth_expired");
            assert_eq!(failure.problem.message, message);
            // The x-simulated marker rewrites only source.kind, not the message lookup.
            assert_eq!(
                Failure::expired(source.marked(true)).problem.message,
                message
            );
        }
    }

    #[test]
    fn shape_drift_returns_provider_specific_invalid_response() {
        let checked_at: chrono::DateTime<chrono::Utc> = SystemTime::now().into();
        let invalid = |source: Source, windows: Vec<Window>, provider: &str| {
            let failure = Data::new(source, None, windows)
                .err()
                .expect("empty windows must fail");
            assert!(matches!(failure.status, Status::Error));
            assert_eq!(failure.problem.code, "invalid_response");
            assert!(
                failure.problem.message.contains(provider),
                "{}",
                failure.problem.message
            );
            assert!(
                failure
                    .problem
                    .message
                    .contains("unexpected response shape"),
                "{}",
                failure.problem.message
            );
        };
        for body in [json!({}), json!({"unexpected": 1})] {
            invalid(CLAUDE, windows::claude(&body), "Claude");
            invalid(CODEX, windows::codex(&body, checked_at), "Codex");
            invalid(OPENCODE, windows::opencode_console(&body), "OpenCode Go");
            invalid(
                OPENCODE_FALLBACK,
                windows::opencode_usage(&body),
                "OpenCode Go",
            );
            invalid(
                gemini::HTTP,
                windows::gemini_groups(&body["groups"], false),
                "Gemini quota endpoint",
            );
            invalid(
                gemini::CLI,
                windows::gemini_groups(&body["command"]["data"]["groups"], true),
                "Gemini CLI",
            );
        }
        // A non-object root is rejected by the shared response validator too.
        let failure = validate_object(CLAUDE, json!([])).err().unwrap();
        assert_eq!(failure.problem.code, "invalid_response");
        assert!(failure.problem.message.contains("Claude"));
        assert!(validate_object(CLAUDE, json!({})).is_ok());
        assert_eq!(MAX_JSON, 1024 * 1024);
    }

    #[test]
    fn claude_fallback_reads_cached_utilization() {
        let data = claude_fallback_from(&fixture("claude.json")).expect("fallback data");
        assert!(matches!(data.source.kind, SourceKind::LocalCache));
        assert_eq!(data.source.detail, "~/.claude.json cachedUsageUtilization");
        assert_eq!(data.checked_at, "2026-12-17T00:00:00Z");
        assert_eq!(data.windows.len(), 3);
        let five = data.windows.iter().find(|w| w.id == "five_hour").unwrap();
        assert!(matches!(five.kind, Kind::Session));
        assert_eq!(five.used_percent, 25.0);
        assert_eq!(five.window_minutes, Some(300));
        assert_eq!(five.resets_at.as_deref(), Some("2026-12-17T05:00:00Z"));
        let weekly = data.windows.iter().find(|w| w.id == "seven_day").unwrap();
        assert_eq!(weekly.used_percent, 40.0);
        let sonnet = data
            .windows
            .iter()
            .find(|w| w.id == "seven_day:sonnet")
            .unwrap();
        assert_eq!(sonnet.used_percent, 12.0);
        assert_eq!(sonnet.models, vec!["Sonnet".to_owned()]);
    }

    #[test]
    fn claude_fallback_skipped_with_token_unless_json_override() {
        assert!(fallback_path(true, None).is_none());
        assert_eq!(
            fallback_path(true, Some(std::ffi::OsStr::new("/tmp/claude.json"))),
            Some(PathBuf::from("/tmp/claude.json"))
        );
        assert_eq!(
            fallback_path(false, Some(std::ffi::OsStr::new("/tmp/claude.json"))),
            Some(PathBuf::from("/tmp/claude.json"))
        );
        assert!(
            fallback_path(false, None)
                .unwrap()
                .ends_with(".claude.json")
        );
    }

    #[test]
    fn origin_guard_rejects_userinfo_and_remote_http() {
        assert!(validate_origin("https://api.anthropic.com").is_ok());
        assert!(validate_origin("https://chatgpt.com/").is_ok());
        assert!(validate_origin("http://127.0.0.1:4201").is_ok());
        assert!(validate_origin("http://[::1]:4201").is_ok());
        assert!(validate_origin("http://localhost:4201").is_ok());
        for bad in [
            "http://localhost:x@evil.example",
            "http://evil.example@127.0.0.1:4201",
            "https://user:pass@api.anthropic.com",
            "http://evil.example",
            "http://10.0.0.1:4201",
            "ftp://127.0.0.1",
            "127.0.0.1:4201",
            "http:///missing-host",
        ] {
            assert!(validate_origin(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn status_mapping_treats_plain_403_as_forbidden() {
        let unauthorized = status_failure(CLAUDE, 401, None, "Forbidden");
        assert!(matches!(unauthorized.status, Status::AuthExpired));
        assert_eq!(unauthorized.problem.code, "auth_expired");
        for body in [
            "Forbidden",
            r#"{"error":"forbidden","message":"Access denied"}"#,
            "<html><head><title>403 Forbidden</title></head></html>",
        ] {
            let failure = status_failure(CLAUDE, 403, None, body);
            assert!(matches!(failure.status, Status::Error), "{body}");
            assert_eq!(failure.problem.code, "forbidden", "{body}");
            assert_eq!(failure.http_status, Some(403));
        }
        for body in [
            r#"{"error":{"message":"Invalid bearer token"}}"#,
            r#"{"error":"invalid_token","error_description":"Token expired"}"#,
            r#"{"detail":"Could not parse your authentication token. Please try signing in again."}"#,
            r#"{"error":{"status":"UNAUTHENTICATED","message":"Invalid credentials"}}"#,
        ] {
            let failure = status_failure(CODEX, 403, None, body);
            assert!(matches!(failure.status, Status::AuthExpired), "{body}");
            assert_eq!(failure.problem.code, "auth_expired", "{body}");
            assert_eq!(failure.http_status, Some(403));
        }
        let limited = status_failure(OPENCODE, 429, Some(Duration::from_secs(120)), "");
        assert!(matches!(limited.status, Status::Error));
        assert_eq!(limited.problem.code, "rate_limited");
        assert_eq!(limited.retry, Some(Duration::from_secs(120)));
    }

    #[test]
    fn receive_reads_403_body_to_distinguish_forbidden() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for body in [
                r#"{"error":"forbidden"}"#,
                r#"{"error":{"message":"Invalid bearer token"}}"#,
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                write!(
                    stream,
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .new_agent();
        let url = format!("http://{addr}/usage");
        let plain = match receive(agent.get(&url).call(), CLAUDE) {
            Err(failure) => failure,
            Ok(_) => panic!("expected a failure"),
        };
        assert!(matches!(plain.status, Status::Error));
        assert_eq!(plain.problem.code, "forbidden");
        let token = match receive(agent.get(&url).call(), CLAUDE) {
            Err(failure) => failure,
            Ok(_) => panic!("expected a failure"),
        };
        assert!(matches!(token.status, Status::AuthExpired));
        assert_eq!(token.problem.code, "auth_expired");
        handle.join().unwrap();
    }

    #[test]
    fn custom_base_url_requires_explicit_token() {
        let default = CLAUDE_DEFAULT_ORIGIN;
        assert_eq!(guarded_origin_value(None, default, false).unwrap(), default);
        assert_eq!(
            guarded_origin_value(Some(default), default, false).unwrap(),
            default
        );
        assert_eq!(
            guarded_origin_value(Some("https://api.anthropic.com/"), default, false).unwrap(),
            "https://api.anthropic.com/"
        );
        // A non-default base URL without a token override is a config error.
        assert!(guarded_origin_value(Some("http://127.0.0.1:4201"), default, false).is_err());
        assert!(guarded_origin_value(Some("https://evil.example"), default, false).is_err());
        // With an explicit token the loopback http origin is allowed.
        assert_eq!(
            guarded_origin_value(Some("http://127.0.0.1:4201"), default, true).unwrap(),
            "http://127.0.0.1:4201"
        );
        // Remote https is allowed only with an explicit token.
        assert_eq!(
            guarded_origin_value(Some("https://evil.example"), default, true).unwrap(),
            "https://evil.example"
        );
        // Userinfo is rejected even when a token is set.
        assert!(
            guarded_origin_value(Some("http://localhost:x@evil.example"), default, true).is_err()
        );
        assert!(guarded_origin_value(Some("http://evil.example"), default, true).is_err());
    }
}
