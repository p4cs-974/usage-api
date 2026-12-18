// Optional /v1/history: streams local logs on demand (never on the hot path). Successful
// responses are kept in a small bounded short-TTL in-memory cache (`fresh=1` bypasses it);
// per-scan dedupe state is bounded (64-bit hashes in capped sets, plus a capped Claude record map).

use crate::{
    model::now,
    providers::{Provider, open_sqlite_readonly},
};
use chrono::{DateTime, Days, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    fs::File,
    hash::{Hash, Hasher},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
    time::{Duration, Instant, SystemTime},
};

#[derive(Default)]
struct Totals {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    reasoning: u64,
}

impl Totals {
    fn total(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.reasoning)
    }
}

type Map = BTreeMap<(String, &'static str, String), Totals>;

struct Paths {
    claude_projects: PathBuf,
    codex_sessions: Vec<PathBuf>,
    opencode_db: PathBuf,
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

impl Paths {
    fn from_env() -> Self {
        let home = || env_path("HOME").unwrap_or_default();
        let claude_projects = env_path("CLAUDE_PROJECTS_DIR").unwrap_or_else(|| {
            env_path("CLAUDE_CONFIG_DIR")
                .unwrap_or_else(|| home().join(".claude"))
                .join("projects")
        });
        let codex_sessions = if let Some(dir) = env_path("CODEX_SESSIONS_DIR") {
            vec![dir]
        } else {
            let base = env_path("CODEX_HOME").unwrap_or_else(|| home().join(".codex"));
            vec![base.join("sessions"), base.join("archived_sessions")]
        };
        let opencode_db = env_path("OPENCODE_DB").unwrap_or_else(|| {
            env_path("XDG_DATA_HOME")
                .unwrap_or_else(|| home().join(".local/share"))
                .join("opencode/opencode.db")
        });
        Self {
            claude_projects,
            codex_sessions,
            opencode_db,
        }
    }
}

fn u64_of(j: &Value, key: &str) -> u64 {
    match &j[key] {
        Value::Number(n) => n
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64)
            .unwrap_or(0),
        Value::String(s) => s
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64)
            .unwrap_or(0),
        _ => 0,
    }
}

fn query_param<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    for kv in query.split('&') {
        if let Some((k, v)) = kv.split_once('=')
            && k == name
            && !v.is_empty()
        {
            return Some(v);
        }
    }
    None
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    if s.len() != 10 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i32 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    NaiveDate::from_ymd_opt(year, month, day)
}

fn add(map: &mut Map, day: &str, provider: &'static str, model: &str, t: Totals) {
    let key = (day.to_string(), provider, model.to_string());
    let entry = map.entry(key).or_default();
    entry.input = entry.input.saturating_add(t.input);
    entry.output = entry.output.saturating_add(t.output);
    entry.cache_read = entry.cache_read.saturating_add(t.cache_read);
    entry.cache_write = entry.cache_write.saturating_add(t.cache_write);
    entry.reasoning = entry.reasoning.saturating_add(t.reasoning);
}

/// Take the day from the record's top-level `timestamp` field only.
fn json_day(j: &Value, since: &str, until: &str) -> Option<String> {
    let raw = j["timestamp"].as_str()?;
    let date = raw.get(..10)?;
    parse_date(date)?;
    in_range(date, since, until).then(|| date.to_string())
}

fn in_range(day: &str, since: &str, until: &str) -> bool {
    day >= since && day <= until
}

fn walk_files(root: &Path, out: &mut Vec<PathBuf>) {
    let mut stack = vec![root.to_path_buf()];
    let mut guard = 0u32;
    while let Some(p) = stack.pop() {
        guard += 1;
        if guard > 100_000 {
            break;
        }
        let md = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let kind = md.file_type();
        if kind.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                for e in rd.flatten() {
                    stack.push(e.path());
                }
            }
        } else if kind.is_file() && p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(p);
        }
    }
}

/// Filesystem mtime strictly older than `since` minus this safety margin are skipped.
/// A day covers timezone/clock skew while avoiding reads of months-old logs for recent queries.
fn mtime_cutoff(since: &str) -> Option<SystemTime> {
    let date = parse_date(since)?.checked_sub_days(Days::new(1))?;
    let midnight = date.and_hms_opt(0, 0, 0)?.and_utc();
    Some(midnight.into())
}

fn file_too_old(path: &Path, cutoff: Option<SystemTime>) -> bool {
    let Some(cutoff) = cutoff else {
        return false;
    };
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|mtime| mtime < cutoff)
}

// Cap per-line buffering: Claude logs contain multi-MB api-request-blob lines that never carry
// usage; skipping them keeps a history scan's memory bounded to MAX_LINE.
const MAX_LINE: usize = 1024 * 1024;

fn read_lines(path: &Path, mut f: impl FnMut(&str)) {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut over = false;
    while let Ok(chunk) = reader.fill_buf() {
        let total = chunk.len();
        if total == 0 {
            break;
        }
        let mut start = 0usize;
        while start < total {
            if let Some(rel) = chunk[start..].iter().position(|&b| b == b'\n') {
                let end = start + rel;
                if !over {
                    let piece = &chunk[start..end];
                    if buf.len() + piece.len() <= MAX_LINE {
                        buf.extend_from_slice(piece);
                    } else {
                        over = true;
                        buf.clear();
                    }
                }
                if !over && let Ok(s) = std::str::from_utf8(&buf) {
                    f(s);
                }
                buf.clear();
                over = false;
                start = end + 1;
            } else {
                if !over {
                    let piece = &chunk[start..];
                    if buf.len() + piece.len() <= MAX_LINE {
                        buf.extend_from_slice(piece);
                    } else {
                        over = true;
                        buf.clear();
                    }
                }
                start = total;
            }
        }
        reader.consume(total);
    }
    if !over
        && !buf.is_empty()
        && let Ok(s) = std::str::from_utf8(&buf)
    {
        f(s);
    }
}

fn hash2(a: &str, b: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    a.hash(&mut h);
    0xffu8.hash(&mut h);
    b.hash(&mut h);
    h.finish()
}

const MAX_ENTRIES: usize = 524_288;

struct BoundedSet {
    keys: HashSet<u64>,
    limit: usize,
    truncated: bool,
}

impl BoundedSet {
    fn new() -> Self {
        Self::with_limit(MAX_ENTRIES)
    }

    fn with_limit(limit: usize) -> Self {
        Self {
            keys: HashSet::new(),
            limit,
            truncated: false,
        }
    }

    /// Returns true when the key is new (or the cap was reached); stops inserting at the cap.
    fn insert(&mut self, key: u64) -> bool {
        if self.keys.contains(&key) {
            return false;
        }
        if self.keys.len() >= self.limit {
            self.truncated = true;
            return true;
        }
        self.keys.insert(key);
        true
    }
}

struct ClaudeRecord {
    day: String,
    model: String,
    totals: Totals,
    output: u64,
}

fn scan_claude(paths: &Paths, since: &str, until: &str, map: &mut Map) -> bool {
    if !paths.claude_projects.exists() {
        return false;
    }
    let mut files = Vec::new();
    walk_files(&paths.claude_projects, &mut files);
    let cutoff = mtime_cutoff(since);
    let mut records: HashMap<u64, ClaudeRecord> = HashMap::new();
    let mut truncated = false;
    for path in files {
        if file_too_old(&path, cutoff) {
            continue;
        }
        read_lines(&path, |line| {
            if line.len() < 40 || !line.contains("assistant") || !line.contains("\"usage\"") {
                return;
            }
            if !(line.contains("\"type\":\"assistant\"")
                || line.contains("\"type\": \"assistant\""))
            {
                return;
            }
            let j = match serde_json::from_str::<Value>(line) {
                Ok(j) => j,
                Err(_) => return,
            };
            if j["type"] != "assistant" {
                return;
            }
            let Some(day) = json_day(&j, since, until) else {
                return;
            };
            let msg = &j["message"];
            let model = match msg["model"].as_str() {
                Some(m) if !m.is_empty() && m != "<synthetic>" => m,
                _ => return,
            };
            let usage = &msg["usage"];
            if !usage.is_object() {
                return;
            }
            // Claude `input_tokens` already excludes cache reads/writes.
            let t = Totals {
                input: u64_of(usage, "input_tokens"),
                output: u64_of(usage, "output_tokens"),
                cache_read: u64_of(usage, "cache_read_input_tokens"),
                cache_write: u64_of(usage, "cache_creation_input_tokens"),
                reasoning: usage
                    .get("output_tokens_details")
                    .map(|d| u64_of(d, "thinking_tokens"))
                    .unwrap_or(0),
            };
            if t.total() == 0 {
                return;
            }
            let output = t.output;
            if let Some(mid) = msg["id"].as_str().filter(|id| !id.is_empty()) {
                let req = j["requestId"].as_str().unwrap_or("");
                let key = hash2(mid, req);
                let full = records.len() >= MAX_ENTRIES;
                match records.get_mut(&key) {
                    Some(existing) => {
                        if output > existing.output {
                            existing.day = day;
                            existing.model = model.to_owned();
                            existing.totals = t;
                            existing.output = output;
                        }
                    }
                    None if full => {
                        // Cap reached: keep totals without growing the map. Multi-chunk records
                        // after the cap are counted per chunk instead of deduped.
                        truncated = true;
                        add(map, &day, "claude", model, t);
                    }
                    None => {
                        records.insert(
                            key,
                            ClaudeRecord {
                                day,
                                model: model.to_owned(),
                                totals: t,
                                output,
                            },
                        );
                    }
                }
            } else {
                add(map, &day, "claude", model, t);
            }
        });
    }
    for record in records.into_values() {
        add(map, &record.day, "claude", &record.model, record.totals);
    }
    truncated
}

fn file_contains(path: &Path, needle: &[u8]) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 8192];
    let mut tail: Vec<u8> = Vec::new();
    loop {
        let Ok(n) = file.read(&mut buf) else {
            return false;
        };
        if n == 0 {
            return false;
        }
        tail.extend_from_slice(&buf[..n]);
        if tail.windows(needle.len()).any(|window| window == needle) {
            return true;
        }
        let keep = needle.len().saturating_sub(1);
        if tail.len() > keep {
            tail.drain(..tail.len() - keep);
        }
    }
}

fn scan_codex(paths: &Paths, since: &str, until: &str, map: &mut Map) -> bool {
    let mut files = Vec::new();
    for root in &paths.codex_sessions {
        if root.exists() {
            walk_files(root, &mut files);
        }
    }
    let cutoff = mtime_cutoff(since);
    let mut seen = BoundedSet::new();
    let mut legacy_seen = BoundedSet::new();
    for path in files {
        if file_too_old(&path, cutoff) {
            continue;
        }
        if file_contains(&path, b"token_usage_record") {
            scan_codex_records(&path, since, until, &mut seen, map);
        } else {
            scan_codex_token_counts(&path, since, until, &mut legacy_seen, map);
        }
    }
    seen.truncated || legacy_seen.truncated
}

fn scan_codex_records(path: &Path, since: &str, until: &str, seen: &mut BoundedSet, map: &mut Map) {
    read_lines(path, |line| {
        if line.len() < 40 || !line.contains("token_usage_record") {
            return;
        }
        let j = match serde_json::from_str::<Value>(line) {
            Ok(j) => j,
            Err(_) => return,
        };
        if j["type"] != "token_usage_record" {
            return;
        }
        let Some(day) = json_day(&j, since, until) else {
            return;
        };
        let payload = &j["payload"];
        let model = payload["model"]
            .as_str()
            .filter(|m| !m.is_empty())
            .unwrap_or("unknown");
        // Only dedupe records that carry a stable id. Records without one are summed.
        if let Some(rid) = payload["response_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| payload["turn_id"].as_str().filter(|s| !s.is_empty()))
            && !seen.insert(hash2(rid, model))
        {
            return;
        }
        let usage = &payload["usage"];
        if !usage.is_object() {
            return;
        }
        // Codex/OpenAI `input_tokens` includes cached input and `output_tokens` includes
        // `reasoning_output_tokens`; subtract both so non-cached input and non-reasoning output
        // match the other providers and costs never double-count.
        let cache_read = u64_of(usage, "cached_input_tokens");
        let reasoning = u64_of(usage, "reasoning_output_tokens");
        let t = Totals {
            input: u64_of(usage, "input_tokens").saturating_sub(cache_read),
            output: u64_of(usage, "output_tokens").saturating_sub(reasoning),
            cache_read,
            cache_write: u64_of(usage, "cache_write_input_tokens"),
            reasoning,
        };
        if t.total() == 0 {
            return;
        }
        add(map, &day, "codex", model, t);
    });
}

/// Older session files only carry `event_msg`/`token_count` events with the turn's
/// `last_token_usage` delta. Count those only when the file has no token_usage_record.
/// Copied sessions are deduped on `(session_id, timestamp)`.
fn scan_codex_token_counts(
    path: &Path,
    since: &str,
    until: &str,
    seen: &mut BoundedSet,
    map: &mut Map,
) {
    let mut model = String::from("unknown");
    let mut session_id: Option<String> = None;
    read_lines(path, |line| {
        if !line.contains("token_count")
            && !line.contains("turn_context")
            && !line.contains("session_meta")
        {
            return;
        }
        let j = match serde_json::from_str::<Value>(line) {
            Ok(j) => j,
            Err(_) => return,
        };
        match j["type"].as_str() {
            Some("session_meta") => {
                let payload = &j["payload"];
                if let Some(id) = payload["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .or_else(|| payload["session_id"].as_str().filter(|id| !id.is_empty()))
                    .or_else(|| j["session_id"].as_str().filter(|id| !id.is_empty()))
                {
                    session_id = Some(id.to_owned());
                }
                if let Some(m) = payload["model"].as_str().filter(|m| !m.is_empty()) {
                    model = m.to_owned();
                }
            }
            Some("turn_context") => {
                if let Some(m) = j["payload"]["model"].as_str().filter(|m| !m.is_empty()) {
                    model = m.to_owned();
                }
            }
            Some("event_msg") => {
                let payload = &j["payload"];
                if payload["type"].as_str() != Some("token_count") {
                    return;
                }
                let Some(day) = json_day(&j, since, until) else {
                    return;
                };
                let usage = &payload["info"]["last_token_usage"];
                if !usage.is_object() {
                    return;
                }
                if let Some(id) = &session_id {
                    let timestamp = j["timestamp"].as_str().unwrap_or("");
                    if !seen.insert(hash2(id, timestamp)) {
                        return;
                    }
                }
                let cache_read = u64_of(usage, "cached_input_tokens");
                let reasoning = u64_of(usage, "reasoning_output_tokens");
                let t = Totals {
                    input: u64_of(usage, "input_tokens").saturating_sub(cache_read),
                    output: u64_of(usage, "output_tokens").saturating_sub(reasoning),
                    cache_read,
                    cache_write: u64_of(usage, "cache_write_input_tokens"),
                    reasoning,
                };
                if t.total() == 0 {
                    return;
                }
                add(map, &day, "codex", &model, t);
            }
            _ => {}
        }
    });
}

fn scan_opencode(paths: &Paths, since: &str, until: &str, map: &mut Map) -> bool {
    if !paths.opencode_db.exists() {
        return false;
    }
    let Some((conn, check)) = open_sqlite_readonly(&paths.opencode_db) else {
        return true;
    };
    let _ = conn.busy_timeout(Duration::from_millis(250));
    let _ = conn.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-256;");
    let Ok(mut stmt) = conn.prepare("SELECT data FROM session_message WHERE type = 'assistant'")
    else {
        return true;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return true;
    };
    let mut local: Map = BTreeMap::new();
    let mut skipped = false;
    for data in rows {
        let data = match data {
            Ok(data) => data,
            Err(_) => {
                skipped = true;
                continue;
            }
        };
        let j = match serde_json::from_str::<Value>(&data) {
            Ok(j) => j,
            Err(_) => continue,
        };
        let model = &j["model"];
        if model["providerID"].as_str() != Some("opencode-go") {
            continue;
        }
        let mid = match model["id"].as_str().filter(|m| !m.is_empty()) {
            Some(m) => m,
            None => continue,
        };
        let created_ms = match j["time"]["created"].as_i64() {
            Some(v) => v,
            None => continue,
        };
        let Some(created) = DateTime::from_timestamp_millis(created_ms) else {
            continue;
        };
        let day = created.format("%Y-%m-%d").to_string();
        if !in_range(&day, since, until) {
            continue;
        }
        let tokens = &j["tokens"];
        let cache = &tokens["cache"];
        // OpenCode `tokens.input` already excludes `cache.read`/`cache.write`, matching the
        // contract's non-cached `inputTokens` semantics.
        let t = Totals {
            input: u64_of(tokens, "input"),
            output: u64_of(tokens, "output"),
            cache_read: u64_of(cache, "read"),
            cache_write: u64_of(cache, "write"),
            reasoning: u64_of(tokens, "reasoning"),
        };
        if t.total() == 0 {
            continue;
        }
        add(&mut local, &day, "opencode-go", mid, t);
    }
    // Re-check the file identity after the query, like credential discovery does.
    if !check.unchanged() {
        return true;
    }
    for ((day, provider, model), t) in local {
        add(map, &day, provider, &model, t);
    }
    skipped
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoryResponse {
    version: u8,
    generated_at: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
    buckets: Vec<Bucket>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Bucket {
    day: String,
    provider: &'static str,
    model: String,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    reasoning_tokens: u64,
    cost_usd: Option<f64>,
    cost_source: &'static str,
}

struct GateState {
    running: bool,
    queued: usize,
}

struct ScanGate {
    state: Mutex<GateState>,
    ready: Condvar,
}

impl ScanGate {
    const fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                running: false,
                queued: 0,
            }),
            ready: Condvar::new(),
        }
    }

    /// One scan may run and at most two may wait. A third waiter is rejected.
    fn enter(&self) -> Option<ScanPermit<'_>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !state.running && state.queued == 0 {
            state.running = true;
            return Some(ScanPermit { gate: self });
        }
        if state.queued >= 2 {
            return None;
        }
        state.queued += 1;
        loop {
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
            if !state.running {
                state.queued -= 1;
                state.running = true;
                return Some(ScanPermit { gate: self });
            }
        }
    }
}

struct ScanPermit<'a> {
    gate: &'a ScanGate,
}

impl Drop for ScanPermit<'_> {
    fn drop(&mut self) {
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.running = false;
        self.gate.ready.notify_all();
    }
}

static GATE: ScanGate = ScanGate::new();

#[cfg(all(target_os = "linux", target_env = "gnu"))]
unsafe extern "C" {
    fn malloc_trim(pad: usize) -> i32;
}

fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        let _ = malloc_trim(0);
    }
}

const CACHE_ENTRIES: usize = 8;
const CACHE_BYTES: usize = 256 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(60);

struct CacheEntry {
    key: String,
    body: Vec<u8>,
    stored: Instant,
}

struct HistoryCache {
    state: Mutex<Vec<CacheEntry>>,
    max_entries: usize,
    max_bytes: usize,
    ttl: Duration,
}

impl HistoryCache {
    const fn new() -> Self {
        Self {
            state: Mutex::new(Vec::new()),
            max_entries: CACHE_ENTRIES,
            max_bytes: CACHE_BYTES,
            ttl: CACHE_TTL,
        }
    }

    #[cfg(test)]
    fn with_limits(max_entries: usize, max_bytes: usize, ttl: Duration) -> Self {
        Self {
            state: Mutex::new(Vec::new()),
            max_entries,
            max_bytes,
            ttl,
        }
    }

    fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.get_at(key, Instant::now())
    }

    fn get_at(&self, key: &str, now: Instant) -> Option<Vec<u8>> {
        let mut entries = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let index = entries.iter().position(|entry| entry.key == key)?;
        if now.saturating_duration_since(entries[index].stored) >= self.ttl {
            entries.remove(index);
            return None;
        }
        // Move the hit to the back so eviction drops the least recently used entry.
        let entry = entries.remove(index);
        let body = entry.body.clone();
        entries.push(entry);
        Some(body)
    }

    fn put(&self, key: &str, body: &[u8]) {
        self.put_at(key, body, Instant::now());
    }

    fn put_at(&self, key: &str, body: &[u8], now: Instant) {
        if self.max_entries == 0 || self.max_bytes == 0 || body.len() > self.max_bytes {
            return;
        }
        let mut entries = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        entries.retain(|entry| {
            entry.key != key && now.saturating_duration_since(entry.stored) < self.ttl
        });
        while entries.len() >= self.max_entries
            || entries.iter().map(|entry| entry.body.len()).sum::<usize>() + body.len()
                > self.max_bytes
        {
            entries.remove(0);
        }
        entries.push(CacheEntry {
            key: key.to_owned(),
            body: body.to_vec(),
            stored: now,
        });
    }
}

static CACHE: HistoryCache = HistoryCache::new();

pub fn history(query: &str) -> (u16, Vec<u8>) {
    history_with_cache(query, &Paths::from_env(), &GATE, &CACHE)
}

#[cfg(test)]
fn history_with_paths(query: &str, paths: &Paths) -> (u16, Vec<u8>) {
    history_with_paths_and_gate(query, paths, &GATE)
}

#[cfg(test)]
fn history_with_paths_and_gate(query: &str, paths: &Paths, gate: &ScanGate) -> (u16, Vec<u8>) {
    history_with_cache(query, paths, gate, &HistoryCache::new())
}

fn history_cache_key(since: &str, until: &str, provider: Option<&str>, paths: &Paths) -> String {
    format!(
        "{since}\n{until}\n{}\n{}\n{}\n{}",
        provider.unwrap_or(""),
        paths.claude_projects.display(),
        paths
            .codex_sessions
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        paths.opencode_db.display(),
    )
}

fn cacheable_history(truncated: bool, skipped: bool) -> bool {
    !truncated && !skipped
}

fn history_with_cache(
    query: &str,
    paths: &Paths,
    gate: &ScanGate,
    cache: &HistoryCache,
) -> (u16, Vec<u8>) {
    let bad = |message: &str| {
        (
            400,
            format!(
                "{{\"error\":{}}}",
                serde_json::to_string(message).unwrap_or_default()
            )
            .into_bytes(),
        )
    };
    let until_date = match query_param(query, "until") {
        Some(v) => match parse_date(v) {
            Some(date) => date,
            None => return bad("invalid until date"),
        },
        None => {
            let now_utc: DateTime<Utc> = SystemTime::now().into();
            now_utc.date_naive()
        }
    };
    let until = until_date.format("%Y-%m-%d").to_string();
    let since = match query_param(query, "since") {
        Some(v) => match parse_date(v) {
            Some(_) => v.to_string(),
            None => return bad("invalid since date"),
        },
        None => until_date
            .checked_sub_days(Days::new(29))
            .unwrap_or(until_date)
            .format("%Y-%m-%d")
            .to_string(),
    };
    if since > until {
        return bad("since must not be after until");
    }
    let provider = query_param(query, "provider");
    if let Some(p) = provider
        && !Provider::ALL.iter().any(|provider| provider.id() == p)
    {
        return bad("unknown provider");
    }
    let fresh = query_param(query, "fresh") == Some("1");
    let cache_key = history_cache_key(&since, &until, provider, paths);
    if !fresh && let Some(body) = cache.get(&cache_key) {
        return (200, body);
    }

    // One scan at a time, up to two queued, so history cannot occupy all connection slots.
    let Some(_permit) = gate.enter() else {
        return (503, br#"{"error":"history_busy"}"#.to_vec());
    };
    // Another request may have filled the cache while this one waited for the gate.
    if !fresh && let Some(body) = cache.get(&cache_key) {
        return (200, body);
    }
    let mut map: Map = BTreeMap::new();
    let want = |p: &str| provider.is_none_or(|filter| filter == p);
    let mut truncated = false;
    let mut skipped = false;
    if want("claude") {
        truncated |= scan_claude(paths, &since, &until, &mut map);
    }
    if want("codex") {
        truncated |= scan_codex(paths, &since, &until, &mut map);
    }
    if want("opencode-go") {
        skipped = scan_opencode(paths, &since, &until, &mut map);
    }
    if truncated {
        eprintln!(
            "history: dedupe/index cap of {MAX_ENTRIES} entries reached; result marked truncated"
        );
    }
    // Gemini/Antigravity has no local token history source in this cell.

    let buckets = map
        .into_iter()
        .map(|((day, provider, model), t)| Bucket {
            day,
            provider,
            model,
            input_tokens: t.input,
            output_tokens: t.output,
            cache_read_tokens: t.cache_read,
            cache_write_tokens: t.cache_write,
            reasoning_tokens: t.reasoning,
            cost_usd: None,
            cost_source: "none",
        })
        .collect();
    let response = HistoryResponse {
        version: 1,
        generated_at: now(),
        truncated,
        buckets,
    };
    let body = serde_json::to_vec(&response).unwrap_or_default();
    drop(response);
    if cacheable_history(truncated, skipped) {
        cache.put(&cache_key, &body);
    }
    drop(_permit);
    trim_heap();
    (200, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc;
    use std::thread;

    fn test_paths() -> Paths {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
        Paths {
            claude_projects: root.join("claude/projects"),
            codex_sessions: vec![root.join("codex/sessions")],
            opencode_db: root.join("opencode/opencode.db"),
        }
    }

    fn history_json(query: &str) -> Value {
        let gate = ScanGate::new();
        let (status, body) = history_with_paths_and_gate(query, &test_paths(), &gate);
        assert_eq!(status, 200, "body: {}", String::from_utf8_lossy(&body));
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn id_less_codex_records_are_summed() {
        let body = history_json("since=2026-12-17&until=2026-12-17&provider=codex");
        let buckets = body["buckets"].as_array().unwrap();
        let bucket = buckets
            .iter()
            .find(|b| b["provider"] == "codex" && b["model"] == "gpt-test")
            .expect("gpt-test bucket");
        assert_eq!(bucket["inputTokens"], json!(10));
        let deduped = buckets
            .iter()
            .find(|b| b["provider"] == "codex" && b["model"] == "gpt-dedupe")
            .expect("gpt-dedupe bucket");
        // Records with the same response_id are still deduplicated.
        assert_eq!(deduped["inputTokens"], json!(4));
    }

    #[test]
    fn claude_and_opencode_fixtures_aggregate() {
        let body = history_json("since=2026-12-17&until=2026-12-17");
        let buckets = body["buckets"].as_array().unwrap();
        let claude = buckets
            .iter()
            .find(|b| b["provider"] == "claude")
            .expect("claude bucket");
        assert_eq!(claude["inputTokens"], json!(5));
        let opencode = buckets
            .iter()
            .find(|b| b["provider"] == "opencode-go")
            .expect("opencode-go bucket");
        assert_eq!(opencode["inputTokens"], json!(8));
        assert_eq!(opencode["cacheReadTokens"], json!(1));
    }

    #[test]
    fn empty_query_params_are_omitted() {
        let (status, body) =
            history_with_paths("since=2026-12-17&until=2026-12-17&provider=", &test_paths());
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let j: Value = serde_json::from_slice(&body).unwrap();
        let providers: HashSet<&str> = j["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["provider"].as_str())
            .collect();
        assert!(providers.contains("claude"));
        assert!(providers.contains("codex"));
        assert!(providers.contains("opencode-go"));
        let (status, _) = history_with_paths("since=&until=&provider=", &test_paths());
        assert_eq!(status, 200);
    }

    #[test]
    fn claude_history_uses_top_level_timestamp_and_largest_output() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
        let paths = Paths {
            claude_projects: root.join("claude-edge/projects"),
            codex_sessions: Vec::new(),
            opencode_db: root.join("missing-opencode.db"),
        };
        let gate = ScanGate::new();
        let day16 = {
            let (status, body) = history_with_paths_and_gate(
                "since=2026-12-16&until=2026-12-16&provider=claude",
                &paths,
                &gate,
            );
            assert_eq!(status, 200);
            serde_json::from_slice::<Value>(&body).unwrap()
        };
        let buckets = day16["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0]["day"], "2026-12-16");
        assert_eq!(buckets[0]["model"], "claude-edge");
        assert_eq!(buckets[0]["inputTokens"], json!(2));
        assert_eq!(buckets[0]["outputTokens"], json!(3));

        let day17 = {
            let (status, body) = history_with_paths_and_gate(
                "since=2026-12-17&until=2026-12-17&provider=claude",
                &paths,
                &gate,
            );
            assert_eq!(status, 200);
            serde_json::from_slice::<Value>(&body).unwrap()
        };
        let buckets = day17["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0]["day"], "2026-12-17");
        assert_eq!(buckets[0]["model"], "claude-edge");
        assert_eq!(buckets[0]["inputTokens"], json!(5));
        assert_eq!(buckets[0]["outputTokens"], json!(400));
    }

    #[test]
    fn codex_token_count_only_sessions_are_summed() {
        let body = history_json("since=2026-12-17&until=2026-12-17&provider=codex");
        let buckets = body["buckets"].as_array().unwrap();
        let old = buckets
            .iter()
            .find(|b| b["provider"] == "codex" && b["model"] == "gpt-old")
            .expect("gpt-old bucket");
        // input_tokens 10+5 minus cached 2+1 = 12 non-cached input.
        // output_tokens 2+1 minus reasoning 1+0 = 2 non-reasoning output.
        assert_eq!(old["inputTokens"], json!(12));
        assert_eq!(old["outputTokens"], json!(2));
        assert_eq!(old["cacheReadTokens"], json!(3));
        assert_eq!(old["reasoningTokens"], json!(1));
        // A file with token_usage_record ignores its token_count events.
        let mixed = buckets
            .iter()
            .find(|b| b["provider"] == "codex" && b["model"] == "gpt-mixed")
            .expect("gpt-mixed bucket");
        assert_eq!(mixed["inputTokens"], json!(4));
        assert_eq!(mixed["outputTokens"], json!(2));
    }

    #[test]
    fn opencode_db_identity_is_rechecked_after_query() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/opencode/opencode.db");
        let base = std::env::temp_dir();
        let path = base.join(format!("usage-api-identity-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::copy(&source, &path).unwrap();
        let (conn, check) = open_sqlite_readonly(&path).expect("open copy");
        // Query like scan_opencode does, then verify the identity is unchanged.
        let _: i64 = conn
            .query_row("SELECT count(*) FROM session_message", [], |row| row.get(0))
            .unwrap();
        assert!(check.unchanged());
        // Modifying the file after the query invalidates the check.
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(b"x").unwrap();
        }
        assert!(!check.unchanged());
        drop(conn);
        let _ = std::fs::remove_file(&path);

        // A late sidecar also invalidates the check.
        std::fs::copy(&source, &path).unwrap();
        let (conn, check) = open_sqlite_readonly(&path).expect("open copy 2");
        let _: i64 = conn
            .query_row("SELECT count(*) FROM session_message", [], |row| row.get(0))
            .unwrap();
        let wal = PathBuf::from(format!("{}-wal", path.display()));
        std::fs::write(&wal, b"").unwrap();
        assert!(!check.unchanged());
        drop(conn);
        let _ = std::fs::remove_file(&wal);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn invalid_query_is_rejected() {
        let paths = test_paths();
        let (status, _) = history_with_paths("since=nope", &paths);
        assert_eq!(status, 400);
        let (status, _) = history_with_paths("provider=nope", &paths);
        assert_eq!(status, 400);
    }

    #[test]
    fn since_after_until_is_rejected_with_contract_error_body() {
        let paths = test_paths();
        let (status, body) = history_with_paths("since=2026-12-18&until=2026-12-17", &paths);
        assert_eq!(status, 400);
        let j: Value = serde_json::from_slice(&body).unwrap();
        assert!(j["error"].as_str().is_some_and(|error| !error.is_empty()));
        assert!(j.get("buckets").is_none());
    }

    #[test]
    fn bounded_set_stops_growing_at_cap() {
        let mut set = BoundedSet::with_limit(2);
        assert!(set.insert(1));
        assert!(!set.insert(1));
        assert!(set.insert(2));
        assert!(!set.truncated);
        assert!(set.insert(3));
        assert!(set.truncated);
        assert!(set.insert(4));
        assert_eq!(set.keys.len(), 2);
        assert!(!set.insert(2));
    }

    #[test]
    fn walk_files_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("usage-api-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let real_dir = root.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real_file = real_dir.join("real.jsonl");
        std::fs::write(&real_file, b"{}\n").unwrap();
        symlink(&real_file, root.join("link.jsonl")).unwrap();
        symlink(&real_dir, root.join("linkdir")).unwrap();
        let mut out = Vec::new();
        walk_files(&root, &mut out);
        assert_eq!(out, vec![real_file]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copied_legacy_codex_sessions_are_counted_once() {
        let root =
            std::env::temp_dir().join(format!("usage-api-legacy-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sessions = root.join("sessions/2026/12/17");
        let archived = root.join("archived_sessions/2026/12/17");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archived).unwrap();
        let meta = r#"{"timestamp":"2026-12-17T04:00:00.000Z","type":"session_meta","payload":{"id":"legacy-copy-session","model":"gpt-legacy-copy"}}"#;
        let event = r#"{"timestamp":"2026-12-17T04:01:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":50,"output_tokens":0}}}}"#;
        let content = format!("{meta}\n{event}\n");
        std::fs::write(sessions.join("rollout-copy.jsonl"), &content).unwrap();
        std::fs::write(archived.join("rollout-copy.jsonl"), &content).unwrap();
        let paths = Paths {
            claude_projects: root.join("no-claude"),
            codex_sessions: vec![root.join("sessions"), root.join("archived_sessions")],
            opencode_db: root.join("no-opencode.db"),
        };
        let gate = ScanGate::new();
        let (status, body) = history_with_paths_and_gate(
            "since=2026-12-17&until=2026-12-17&provider=codex",
            &paths,
            &gate,
        );
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let j: Value = serde_json::from_slice(&body).unwrap();
        let buckets = j["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        let bucket = buckets
            .iter()
            .find(|b| b["provider"] == "codex" && b["model"] == "gpt-legacy-copy")
            .expect("legacy copy bucket");
        assert_eq!(bucket["inputTokens"], json!(50));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn set_mtime(path: &Path, rfc3339: &str) {
        let seconds = chrono::DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds as u64);
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn codex_input_tokens_exclude_cached_input() {
        let root =
            std::env::temp_dir().join(format!("usage-api-codex-cached-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sessions = root.join("sessions/2026/12/17");
        std::fs::create_dir_all(&sessions).unwrap();
        let records = r#"{"timestamp":"2026-12-17T01:00:00.000Z","type":"token_usage_record","payload":{"response_id":"resp-cached","model":"gpt-cached","usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":10}}}"#;
        std::fs::write(
            sessions.join("rollout-records.jsonl"),
            format!("{records}\n"),
        )
        .unwrap();
        let legacy = concat!(
            r#"{"timestamp":"2026-12-17T02:00:00.000Z","type":"session_meta","payload":{"id":"legacy-cached","model":"gpt-legacy-cached"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-17T02:01:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":10}}}}"#,
            "\n"
        );
        std::fs::write(sessions.join("rollout-legacy.jsonl"), legacy).unwrap();
        let paths = Paths {
            claude_projects: root.join("no-claude"),
            codex_sessions: vec![root.join("sessions")],
            opencode_db: root.join("no-opencode.db"),
        };
        let gate = ScanGate::new();
        let (status, body) = history_with_paths_and_gate(
            "since=2026-12-17&until=2026-12-17&provider=codex",
            &paths,
            &gate,
        );
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let j: Value = serde_json::from_slice(&body).unwrap();
        let buckets = j["buckets"].as_array().unwrap();
        for model in ["gpt-cached", "gpt-legacy-cached"] {
            let bucket = buckets.iter().find(|b| b["model"] == model).expect(model);
            assert_eq!(bucket["inputTokens"], json!(200), "{model}");
            assert_eq!(bucket["cacheReadTokens"], json!(800), "{model}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_skips_jsonl_files_older_than_since_minus_one_day() {
        let root = std::env::temp_dir().join(format!("usage-api-mtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let claude_dir = root.join("claude/projects/p");
        let codex_dir = root.join("codex/sessions/2026/12/17");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::create_dir_all(&codex_dir).unwrap();
        let claude_line = |model: &str| {
            format!(
                "{{\"type\":\"assistant\",\"timestamp\":\"2026-12-17T01:00:00.000Z\",\"message\":{{\"id\":\"msg-{model}\",\"model\":\"{model}\",\"usage\":{{\"input_tokens\":5,\"output_tokens\":2}}}}}}\n"
            )
        };
        let claude_within = claude_dir.join("within.jsonl");
        let claude_old = claude_dir.join("old.jsonl");
        std::fs::write(&claude_within, claude_line("claude-within")).unwrap();
        std::fs::write(&claude_old, claude_line("claude-old")).unwrap();
        // since=2026-12-17 -> cutoff 2026-12-16T00:00:00Z: 12h before since is kept, 2d old skipped.
        set_mtime(&claude_within, "2026-12-16T12:00:00Z");
        set_mtime(&claude_old, "2026-12-15T23:00:00Z");

        let codex_line = |model: &str| {
            format!(
                "{{\"timestamp\":\"2026-12-17T01:00:00.000Z\",\"type\":\"token_usage_record\",\"payload\":{{\"response_id\":\"resp-{model}\",\"model\":\"{model}\",\"usage\":{{\"input_tokens\":5,\"output_tokens\":2}}}}}}\n"
            )
        };
        let codex_within = codex_dir.join("within.jsonl");
        let codex_old = codex_dir.join("old.jsonl");
        std::fs::write(&codex_within, codex_line("codex-within")).unwrap();
        std::fs::write(&codex_old, codex_line("codex-old")).unwrap();
        set_mtime(&codex_within, "2026-12-16T12:00:00Z");
        set_mtime(&codex_old, "2026-12-15T23:00:00Z");

        let paths = Paths {
            claude_projects: root.join("claude/projects"),
            codex_sessions: vec![root.join("codex/sessions")],
            opencode_db: root.join("no-opencode.db"),
        };
        let (status, body) = history_with_paths("since=2026-12-17&until=2026-12-17", &paths);
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let j: Value = serde_json::from_slice(&body).unwrap();
        let models: HashSet<&str> = j["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["model"].as_str())
            .collect();
        assert!(models.contains("claude-within"));
        assert!(models.contains("codex-within"));
        assert!(!models.contains("claude-old"));
        assert!(!models.contains("codex-old"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_cache_hits_and_fresh_bypasses() {
        let root = std::env::temp_dir().join(format!("usage-api-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sessions = root.join("codex/sessions/2026/12/17");
        std::fs::create_dir_all(&sessions).unwrap();
        let file = sessions.join("rollout-cache.jsonl");
        let line = r#"{"timestamp":"2026-12-17T01:00:00.000Z","type":"token_usage_record","payload":{"response_id":"resp-cache","model":"cache-test","usage":{"input_tokens":10,"output_tokens":1}}}"#;
        std::fs::write(&file, format!("{line}\n")).unwrap();
        let paths = Paths {
            claude_projects: root.join("no-claude"),
            codex_sessions: vec![root.join("codex/sessions")],
            opencode_db: root.join("no-opencode.db"),
        };
        let gate = ScanGate::new();
        let cache = HistoryCache::new();
        let query = "since=2026-12-17&until=2026-12-17&provider=codex";
        let (status, first) = history_with_cache(query, &paths, &gate, &cache);
        assert_eq!(status, 200);
        let first: Value = serde_json::from_slice(&first).unwrap();
        assert_eq!(first["buckets"].as_array().unwrap().len(), 1);

        // Remove the source; a cached response is still served without rescanning.
        std::fs::remove_file(&file).unwrap();
        let (status, second) = history_with_cache(query, &paths, &gate, &cache);
        assert_eq!(status, 200);
        let second: Value = serde_json::from_slice(&second).unwrap();
        assert_eq!(second["buckets"].as_array().unwrap().len(), 1);
        assert_eq!(second["buckets"][0]["model"], "cache-test");

        // fresh=1 bypasses and refreshes the same cache entry.
        let fresh_query = format!("{query}&fresh=1");
        let (status, refreshed) = history_with_cache(&fresh_query, &paths, &gate, &cache);
        assert_eq!(status, 200);
        let refreshed: Value = serde_json::from_slice(&refreshed).unwrap();
        assert!(refreshed["buckets"].as_array().unwrap().is_empty());

        let (status, after) = history_with_cache(query, &paths, &gate, &cache);
        assert_eq!(status, 200);
        let after: Value = serde_json::from_slice(&after).unwrap();
        assert!(after["buckets"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_cache_is_bounded_and_expires() {
        let now = Instant::now();
        let cache = HistoryCache::with_limits(2, 8, Duration::from_secs(60));
        cache.put_at("k1", b"1234", now);
        cache.put_at("k2", b"5678", now);
        assert_eq!(cache.get_at("k1", now), Some(b"1234".to_vec()));
        // k1 was just used; inserting k3 evicts k2 (least recently used).
        cache.put_at("k3", b"abcd", now);
        assert_eq!(cache.get_at("k2", now), None);
        assert_eq!(cache.get_at("k1", now), Some(b"1234".to_vec()));
        assert_eq!(cache.get_at("k3", now), Some(b"abcd".to_vec()));

        // Byte bound: 8 bytes total; a 5-byte body evicts entries until it fits.
        cache.put_at("k4", b"hello", now);
        assert_eq!(cache.get_at("k4", now), Some(b"hello".to_vec()));
        assert_eq!(cache.get_at("k1", now), None);
        assert_eq!(cache.get_at("k3", now), None);
        // Oversize bodies are not cached.
        cache.put_at("big", b"123456789", now);
        assert_eq!(cache.get_at("big", now), None);

        // Entries expire after the TTL.
        cache.put_at("ttl", b"1234", now);
        assert_eq!(
            cache.get_at("ttl", now + Duration::from_secs(59)),
            Some(b"1234".to_vec())
        );
        assert_eq!(cache.get_at("ttl", now + Duration::from_secs(60)), None);
        assert_eq!(CACHE_ENTRIES, 8);
        assert_eq!(CACHE_BYTES, 256 * 1024);
        assert_eq!(CACHE_TTL, Duration::from_secs(60));
    }

    #[test]
    fn history_scans_are_serialized() {
        let gate = std::sync::Arc::new(ScanGate::new());
        let permit = gate.enter().unwrap();
        let (tx, rx) = mpsc::channel();
        let gate2 = std::sync::Arc::clone(&gate);
        let handle = thread::spawn(move || {
            let (status, _) = history_with_paths_and_gate(
                "since=2026-12-17&until=2026-12-17&provider=codex",
                &test_paths(),
                &gate2,
            );
            let _ = tx.send(status);
        });
        // While the first scan holds the gate, the second request must wait.
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(permit);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).ok(), Some(200));
        handle.join().unwrap();
    }

    #[test]
    fn codex_output_tokens_exclude_reasoning() {
        let root =
            std::env::temp_dir().join(format!("usage-api-codex-reasoning-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sessions = root.join("sessions/2026/12/17");
        std::fs::create_dir_all(&sessions).unwrap();
        let records = concat!(
            r#"{"timestamp":"2026-12-17T01:00:00.000Z","type":"token_usage_record","payload":{"response_id":"resp-reasoning","model":"gpt-reasoning","usage":{"input_tokens":100,"output_tokens":50,"reasoning_output_tokens":30}}}"#,
            "\n",
            r#"{"timestamp":"2026-12-17T01:01:00.000Z","type":"token_usage_record","payload":{"response_id":"resp-saturate","model":"gpt-saturate","usage":{"input_tokens":1,"output_tokens":2,"reasoning_output_tokens":5}}}"#,
            "\n"
        );
        std::fs::write(sessions.join("rollout-records.jsonl"), records).unwrap();
        let legacy = concat!(
            r#"{"timestamp":"2026-12-17T02:00:00.000Z","type":"session_meta","payload":{"id":"legacy-reasoning","model":"gpt-legacy-reasoning"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-17T02:01:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":10,"output_tokens":10,"reasoning_output_tokens":4}}}}"#,
            "\n"
        );
        std::fs::write(sessions.join("rollout-legacy.jsonl"), legacy).unwrap();
        let paths = Paths {
            claude_projects: root.join("no-claude"),
            codex_sessions: vec![root.join("sessions")],
            opencode_db: root.join("no-opencode.db"),
        };
        let gate = ScanGate::new();
        let (status, body) = history_with_paths_and_gate(
            "since=2026-12-17&until=2026-12-17&provider=codex",
            &paths,
            &gate,
        );
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let j: Value = serde_json::from_slice(&body).unwrap();
        let buckets = j["buckets"].as_array().unwrap();
        let find = |model: &str| {
            buckets
                .iter()
                .find(|b| b["model"] == model)
                .unwrap_or_else(|| panic!("missing bucket {model}"))
        };
        let record = find("gpt-reasoning");
        assert_eq!(record["outputTokens"], json!(20));
        assert_eq!(record["reasoningTokens"], json!(30));
        let saturated = find("gpt-saturate");
        assert_eq!(saturated["outputTokens"], json!(0));
        assert_eq!(saturated["reasoningTokens"], json!(5));
        let legacy = find("gpt-legacy-reasoning");
        assert_eq!(legacy["outputTokens"], json!(6));
        assert_eq!(legacy["reasoningTokens"], json!(4));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn incomplete_history_results_are_not_cached() {
        assert!(cacheable_history(false, false));
        assert!(!cacheable_history(true, false));
        assert!(!cacheable_history(false, true));
        assert!(!cacheable_history(true, true));
    }

    #[test]
    fn skipped_source_is_not_cached() {
        let root =
            std::env::temp_dir().join(format!("usage-api-skip-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("opencode.db");
        std::fs::write(&db, b"not a sqlite database").unwrap();
        let paths = Paths {
            claude_projects: root.join("no-claude"),
            codex_sessions: vec![root.join("no-codex")],
            opencode_db: db.clone(),
        };
        let gate = ScanGate::new();
        let cache = HistoryCache::new();
        let query = "since=2026-12-17&until=2026-12-17&provider=opencode-go";
        let (status, first) = history_with_cache(query, &paths, &gate, &cache);
        assert_eq!(status, 200);
        let first: Value = serde_json::from_slice(&first).unwrap();
        assert!(first["buckets"].as_array().unwrap().is_empty());

        // Replace the skipped source with a valid fixture; the first result must not be cached.
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/opencode/opencode.db");
        std::fs::copy(&source, &db).unwrap();
        let (status, second) = history_with_cache(query, &paths, &gate, &cache);
        assert_eq!(status, 200);
        let second: Value = serde_json::from_slice(&second).unwrap();
        let buckets = second["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0]["provider"], "opencode-go");
        assert_eq!(buckets[0]["inputTokens"], json!(8));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_rechecks_cache_after_waiting_for_gate() {
        let gate = std::sync::Arc::new(ScanGate::new());
        let cache = std::sync::Arc::new(HistoryCache::new());
        let permit = gate.enter().unwrap();
        let key = history_cache_key("2026-12-17", "2026-12-17", Some("codex"), &test_paths());
        let gate2 = std::sync::Arc::clone(&gate);
        let cache2 = std::sync::Arc::clone(&cache);
        let handle = thread::spawn(move || {
            let paths = test_paths();
            history_with_cache(
                "since=2026-12-17&until=2026-12-17&provider=codex",
                &paths,
                &gate2,
                &cache2,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if gate.state.lock().unwrap().queued == 1 {
                break;
            }
            assert!(Instant::now() < deadline, "request never queued on gate");
            thread::sleep(Duration::from_millis(10));
        }
        let sentinel = br#"{"version":1,"buckets":[]}"#;
        cache.put(&key, sentinel);
        drop(permit);
        let (status, body) = handle.join().unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, sentinel.to_vec());
    }

    #[test]
    fn history_gate_allows_one_running_and_two_queued_then_503() {
        let gate = std::sync::Arc::new(ScanGate::new());
        let running = gate.enter().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut handles = Vec::new();
        for _ in 0..2 {
            let gate = std::sync::Arc::clone(&gate);
            let tx = tx.clone();
            handles.push(thread::spawn(move || {
                let _permit = gate.enter().unwrap();
                let _ = tx.send(());
            }));
        }
        // Wait until both waiters are queued.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let queued = gate.state.lock().unwrap().queued;
            if queued == 2 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "waiters never queued");
            thread::sleep(Duration::from_millis(10));
        }
        // A fourth concurrent history request gets 503.
        let (status, body) = history_with_paths_and_gate(
            "since=2026-12-17&until=2026-12-17&provider=codex",
            &test_paths(),
            &gate,
        );
        assert_eq!(status, 503);
        assert_eq!(
            String::from_utf8_lossy(&body),
            r#"{"error":"history_busy"}"#
        );
        drop(running);
        for handle in handles {
            handle.join().unwrap();
        }
        // After the running scan finishes, queued requests complete one at a time.
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
