# p4cs-usage daemon (`usage-api`)

`usage-api` is the production daemon of **p4cs-usage**: one lightweight Linux service that serves one user's live quota snapshots for Claude, Codex/ChatGPT, Gemini (Antigravity), and OpenCode Go, plus local token history. It exposes the v1 contract routes (`/v1/limits`, `/v1/limits/{provider}`, `/v1/t3/quota`, `/v1/history`, `/healthz`) as a plain HTTP JSON API. Responses use the [v1.1 contract](../docs/CONTRACT.md) (machine-readable: [openapi.yaml](../docs/openapi.yaml)); see the [product README](../README.md) for the overview and [docs/OPERATIONS.md](../docs/OPERATIONS.md) for day-2 operations. The daemon has no UI, never writes vendor files, and never refreshes OAuth tokens.

## Build and test

Use a recent Rust toolchain (verified with Rust 1.98.1) and a C compiler for bundled SQLite and Ring. Run from the repository root.

```sh
PATH="$HOME/.cargo/bin:$PATH" cargo build --manifest-path usage-api/Cargo.toml --locked --release -j8
PATH="$HOME/.cargo/bin:$PATH" cargo test --manifest-path usage-api/Cargo.toml -j8
```

The release binary is `usage-api/target/release/usage-api`. Unit tests cover history parsing/deduping/bounds, the Claude local-cache fallback, origin-guard rules, Gemini selection/cache/process-group handling and child environment, concurrency gates, SQLite identity checks, and non-loopback auth refusal.

## Run with the harness mock

Start the mock on port 4201 in one terminal (from the repository root):

```sh
MOCK_PORT=4201 MOCK_QUIET=1 node harness/mock/server.mjs
```

Start the API in a second terminal with all four providers pointed at the mock and history pointed at the synthetic fixtures:

```sh
mock=http://127.0.0.1:4201
USAGE_API_ADDR=127.0.0.1:8801 USAGE_API_TOKEN=test-token \
CLAUDE_BASE_URL="$mock" CODEX_BASE_URL="$mock" GEMINI_BASE_URL="$mock" OPENCODE_BASE_URL="$mock" \
CLAUDE_TOKEN=mock-ok CODEX_TOKEN=mock-ok GEMINI_TOKEN=mock-ok OPENCODE_TOKEN=mock-ok \
GEMINI_AGY_BIN="$PWD/harness/mock/agy" \
CLAUDE_PROJECTS_DIR="$PWD/usage-api/testdata/claude/projects" \
CODEX_SESSIONS_DIR="$PWD/usage-api/testdata/codex/sessions" \
OPENCODE_DB="$PWD/usage-api/testdata/opencode/opencode.db" \
usage-api/target/release/usage-api
```

Wait until every provider has a non-null `checkedAt` on `GET /v1/limits` (or retry briefly), then run conformance with the bearer token:

```sh
USAGE_API_TOKEN=test-token node harness/conform.mjs http://127.0.0.1:8801 --expect-mock
```

Failure-mode run (restart the API with these tokens and the same mock env):

```sh
CLAUDE_TOKEN=mock-expired CODEX_TOKEN=mock-rate-limited OPENCODE_TOKEN=mock-error ... # plus mock-ok for Gemini and the mock env above
USAGE_API_TOKEN=test-token node harness/conform.mjs http://127.0.0.1:8801 \
  --expect-status claude=auth_expired --expect-status codex=error --expect-status opencode-go=error
```

## Run on Tailscale (real accounts)

Run as the same Linux user as the provider clients (Claude Code / Codex / T3 / OpenCode). Build the release binary, then create `~/.config/p4cs-usage/env` from [deploy/env.example](deploy/env.example) with mode `600` and fill in a long random bearer:

```sh
mkdir -p ~/.config/p4cs-usage
cp usage-api/deploy/env.example ~/.config/p4cs-usage/env
chmod 600 ~/.config/p4cs-usage/env
$EDITOR ~/.config/p4cs-usage/env   # USAGE_API_ADDR=100.64.0.1:8787, USAGE_API_TOKEN=<secret>
```

`usage-api/deploy/p4cs-usage.service` is a **systemd user unit, provided but not installed**. It assumes the repository is at `~/p4cs-usage`; adjust `ExecStart` if it lives elsewhere. To install it (from the repository root):

```sh
mkdir -p ~/.config/systemd/user
ln -sf "$PWD/usage-api/deploy/p4cs-usage.service" ~/.config/systemd/user/p4cs-usage.service
systemctl --user daemon-reload
systemctl --user enable --now p4cs-usage.service
systemctl --user status p4cs-usage.service
(set -a; . ~/.config/p4cs-usage/env; set +a; \
 curl -fsS -H "Authorization: Bearer $USAGE_API_TOKEN" http://100.64.0.1:8787/v1/limits)
```

See [docs/OPERATIONS.md](../docs/OPERATIONS.md) for token rotation, logs, upgrades, memory checks, uninstalling, and the per-provider error playbook.

The daemon binds `127.0.0.1:8787` by default. If `USAGE_API_ADDR` resolves to a non-loopback address and `USAGE_API_TOKEN` is unset, it refuses to start unless `USAGE_API_ALLOW_NOAUTH=1`. The listener is plain HTTP; put it only on the Tailscale interface. The T3 route is `/v1/t3/quota`. `MemoryMax=400M` is set in the unit. The cgroup also holds the short-lived `agy` child, whose spawn peaks at about 273 MB of tree RSS (measured), so a tighter cap would OOM-kill Gemini refreshes. `ProtectSystem=full` (not `strict`) leaves `$HOME` writable for `agy`; verified with `systemd-run --user -p ProtectSystem=full -p MemoryMax=400M agy usage --json`.

### Environment variables

| Variable | Default | Meaning |
| --- | --- | --- |
| `USAGE_API_ADDR` | `127.0.0.1:8787` | Bind address (`host:port`). Non-loopback requires a token unless `USAGE_API_ALLOW_NOAUTH=1`. |
| `USAGE_API_TOKEN` | unset | Optional bearer token required on every route except `/healthz`. Empty is treated as unset. |
| `USAGE_API_ALLOW_NOAUTH` | unset | Set to `1` to allow a non-loopback bind without a token (not recommended). |
| `USAGE_REFRESH_SECONDS` | `300` | Background refresh interval, 1–86400 s, ±10% jitter per worker. Invalid values fall back to 300. |
| `CLAUDE_TOKEN` | unset | Supplied bearer instead of `~/.claude/.credentials.json` discovery. Also skips the local fallback unless `CLAUDE_JSON` is set. |
| `CLAUDE_BASE_URL` | `https://api.anthropic.com` | Origin for `GET /api/oauth/usage` (appended verbatim). Non-default requires `CLAUDE_TOKEN`. |
| `CLAUDE_CONFIG_DIR` | `~/.claude` | Credential directory and default history projects root. |
| `CLAUDE_PROJECTS_DIR` | `$CLAUDE_CONFIG_DIR/projects` | Claude JSONL history root. |
| `CLAUDE_JSON` | `~/.claude.json` | Cold-start fallback cache path (also enables fallback when `CLAUDE_TOKEN` is set). |
| `CODEX_TOKEN` | unset | Supplied bearer instead of `~/.codex/auth.json` discovery. |
| `CODEX_BASE_URL` | `https://chatgpt.com` | Origin for `GET /backend-api/wham/usage`. Non-default requires `CODEX_TOKEN`. |
| `CODEX_HOME` | `~/.codex` | Credential directory and default sessions root. |
| `CODEX_SESSIONS_DIR` | `$CODEX_HOME/sessions` (+ `archived_sessions`) | Codex JSONL history root. |
| `GEMINI_AGY_BIN` | `agy` on `PATH` | `agy` binary to run; when set, selects the CLI path first (recent result reused ≤15 min; `?fresh=1` spawns). |
| `GEMINI_TOKEN` | unset | Enables the opt-in Gemini HTTP summary adapter; alone it uses the default host. |
| `GEMINI_BASE_URL` | `https://daily-cloudcode-pa.googleapis.com` | Origin for `POST /v1internal:retrieveUserQuotaSummary` when HTTP is selected by `GEMINI_TOKEN`. Non-default requires `GEMINI_TOKEN`. |
| `T3CODE_HOME` | `~/.t3` | T3 Code home; Gemini local cache is `$T3CODE_HOME/caches/antigravity.json`. |
| `OPENCODE_TOKEN` | unset | Supplied bearer instead of `~/.local/share/opencode/opencode.db` credential discovery. |
| `OPENCODE_BASE_URL` | `https://opencode.ai` | Origin for Console status and the two usage fallbacks. Non-default requires `OPENCODE_TOKEN`. |
| `OPENCODE_DB` | `$XDG_DATA_HOME/opencode/opencode.db` (or `~/.local/share/opencode/opencode.db`) | OpenCode SQLite database, opened read-only (also used for history). |
| `XDG_DATA_HOME` | `~/.local/share` | Default parent for the OpenCode database. |
| `HOME` | inherited | Base for default credential/cache/history paths; passed to `agy`. |

**Origin guard:** if any provider's `*_BASE_URL` is set to a non-default origin, the matching `*_TOKEN` env is required and local credential files are never read for that request. URLs containing userinfo (`user@host`) are rejected, and plain `http://` is allowed only for loopback hosts (`127.0.0.1`, `::1`, `localhost`); all other non-default origins require `https://`. A violation makes that provider report `status: "error"` with `error.code: "config_error"` and send zero network requests. `GEMINI_AGY_BIN` still selects the CLI path, but an invalid Gemini origin config is reported before any HTTP request.

`agy` is spawned in its own process group with a cleared environment: only `PATH`, `HOME`, `LANG`, `TMPDIR`, `XDG_*`, and `AGY_*` are passed through; no `*_TOKEN` or `USAGE_API_TOKEN`. On timeout the whole process group is killed and the child is reaped.

### Providers: real source, mock source, switching

| Provider | Real source | Mock source | What the user must do to switch to real |
| --- | --- | --- | --- |
| Claude | `GET https://api.anthropic.com/api/oauth/usage` with token and subscription type from `~/.claude/.credentials.json` (`claudeAiOauth`). On live failure with no last-good windows in this process, serves `~/.claude.json` → `cachedUsageUtilization` as `local-cache` with status `auth_expired` (auth) or `stale` (429/5xx). | Kit `GET /api/oauth/usage` with `CLAUDE_BASE_URL` + `CLAUDE_TOKEN=mock-ok`. | Unset `CLAUDE_BASE_URL`, `CLAUDE_TOKEN`, and `CLAUDE_JSON`; sign in to Claude Code. Keep `~/.claude/.credentials.json` fresh by running Claude Code / T3 (the daemon never refreshes tokens). |
| Codex | `GET https://chatgpt.com/backend-api/wham/usage` with `Authorization` and `ChatGPT-Account-Id` from `~/.codex/auth.json` (`tokens.access_token`, `tokens.account_id`). | Kit `GET /backend-api/wham/usage` with `CODEX_BASE_URL` + `CODEX_TOKEN=mock-ok`. | Unset `CODEX_BASE_URL` and `CODEX_TOKEN`; sign in to Codex with ChatGPT so `~/.codex/auth.json` exists and is valid. |
| Gemini | Default: recent `$T3CODE_HOME/caches/antigravity.json` (fallback `~/.t3/caches/antigravity.json`; `usageLimits`, ≤15 min) else `agy usage --json` (`agy` ≥ 1.5.22). Optional undocumented HTTP `POST /v1internal:retrieveUserQuotaSummary` only when `GEMINI_TOKEN` is set. | Kit `mock/agy` via `GEMINI_AGY_BIN`; or, with `GEMINI_AGY_BIN` unset, kit `POST /v1internal:retrieveUserQuotaSummary` with `GEMINI_BASE_URL` + `GEMINI_TOKEN=mock-ok`. | Unset `GEMINI_AGY_BIN`, `GEMINI_BASE_URL`, `GEMINI_TOKEN`; keep T3 running with Antigravity so the cache stays fresh, or install and sign in to `agy` ≥ 1.5.22. Leave the direct HTTP path mock-only unless you accept its undocumented/expired-token behavior. |
| OpenCode Go | `GET https://opencode.ai/console/api/go/status` (spend, plan, exact percentages) with the OAuth token/org from `opencode.db`, falling back to `/inference/go/v1/usage` then `/zen/go/v1/usage`. | Kit serves `/console/api/go/status` and both fallback paths with `OPENCODE_BASE_URL` + `OPENCODE_TOKEN=mock-ok`. | Unset `OPENCODE_BASE_URL` and `OPENCODE_TOKEN`; sign in to OpenCode with Go. The daemon opens `opencode.db` read-only and never refreshes tokens. |

Background refresh defaults to 300 seconds per provider with ±10% jitter (four dedicated workers, single-flight per provider). `?fresh=1` refreshes immediately, honoring provider `Retry-After`/backoff. Provider failures never become HTTP 5xx; they appear as per-provider status with last-good windows retained.

## History

`GET /v1/history?since=YYYY-MM-DD&until=YYYY-MM-DD&provider=` streams local logs on demand; nothing is scanned at startup. Successful responses are cached in memory for 60 s (bounded to 8 entries / 256 KiB); `fresh=1` bypasses and refreshes the cache, and incomplete results (`truncated` or a skipped source such as OpenCode's database changing mid-query) are never cached. Empty query values are treated as omitted; defaults are `until` = today and `since` = 29 days earlier. `since > until` returns HTTP `400` with `{"error":"since must not be after until"}`. Sources:

- Claude: `~/.claude/projects/**/*.jsonl` (override `CLAUDE_PROJECTS_DIR`, or `CLAUDE_CONFIG_DIR`). The day comes from the top-level `timestamp` field parsed as JSON (never a nested substring); assistant records are deduped on `(message.id, requestId)` keeping the record with the largest `output_tokens`.
- Codex: `~/.codex/sessions/**` (override `CODEX_SESSIONS_DIR`, or `CODEX_HOME`), plus `archived_sessions` for the default/`CODEX_HOME` layout. Uses `token_usage_record` when present; files without any record (older format) sum `event_msg`/`token_count` `last_token_usage` deltas using the preceding `session_meta`/`turn_context` model, and copied legacy sessions are deduped on `(session_id, timestamp)`.
- OpenCode Go: `~/.local/share/opencode/opencode.db` `session_message` read-only (override `OPENCODE_DB`). SQLite opens with the same no-sidecar/`immutable` safeguards as credential discovery and re-checks file identity after the query; changed files/sidecars yield no buckets.
- Gemini/Antigravity has no local token history source; its buckets are omitted. Costs are not priced (`costUsd: null`, `costSource: "none"`).

JSONL lines are read with a bounded 1 MiB buffer and id-less records are summed rather than deduplicated. Directory walks use `symlink_metadata` and do not follow symlinks. Dedupe state is capped at 524,288 entries per set/map (Claude records fall back to direct summing past the cap); if any cap is hit the response includes `truncated: true` and the daemon logs once. History runs under a separate gate: at most 1 running scan plus 2 queued requests; a fourth concurrent request gets HTTP `503` with `Retry-After: 5` and `{"error":"history_busy"}`. Truncated or skipped-source results are not cached. `malloc_trim(0)` runs after each scan on glibc. Token buckets report `inputTokens` excluding cache reads/writes and `outputTokens` excluding `reasoningTokens` for every provider (Codex reasoning is subtracted from output; Codex has no cache-write field).

## Concurrency, memory, and failure behavior

- Up to 64 concurrent connections; over-cap sockets get a best-effort `503` with `{"error":"too_many_connections"}` and `Retry-After: 1`, then close. Connections are also closed after a `401` or `431` response. Each connection thread uses a 512 KiB stack. Socket read/write deadlines are 5 s, headers are capped at 8 KiB, and no request bodies are accepted.
- One reference-counted pre-serialized snapshot serves all quota routes; cached responses copy a reference and write outside the mutex. Four provider workers each use a 512 KiB stack.
- On error with existing last-good windows, status becomes `stale` (or stays `auth_expired`) and the last-good `source`/`simulated` provenance is kept. The Claude local fallback is used only on cold start (no windows yet).
- Secrets never appear in responses, errors, or logs; the daemon never prints token values and only reads credential fields it needs (the Claude fallback stream-skips every key except `cachedUsageUtilization`).

## Verification and RSS spot check

- [Mock conformance](conform-mock.txt): **69 pass, 0 fail, 0 warn, 0 skip** with `USAGE_API_TOKEN=test-token` (bearer check included) and `--expect-mock`, run against the final binary.
- [Failure conformance](conform-failures.txt): **65 pass, 0 fail, 0 warn, 0 skip** with `CLAUDE_TOKEN=mock-expired CODEX_TOKEN=mock-rate-limited OPENCODE_TOKEN=mock-error` and `--expect-status claude=auth_expired --expect-status codex=error --expect-status opencode-go=error`.
- RSS spot check: release binary with the four mock HTTP providers and mock `agy`, after a 3 s idle wait, `ps -o rss=` reported **6,188 KiB** (6.0 MiB). This excludes any exited `agy` child; the full bench (`harness/bench.sh`) is run by the orchestrator.
- `cargo test`: 54 tests pass. `systemd-analyze verify` on a copy of the unit with resolved paths exits 0; the unit is not installed.

## Known limits

- **`agy` spawn memory:** each `agy usage --json` spawn peaks around **234 MB RSS** (~2.25 s wall, ~355 MB binary on disk). It runs on `?fresh=1` when Gemini is in CLI mode, when the T3 cache is missing/older than 15 minutes, or whenever `GEMINI_AGY_BIN` is set and the recent CLI result is stale/forced. That peak is in the short-lived child, not the daemon's RSS, but it is the system's main memory spike.
- **Claude token freshness:** the daemon never refreshes tokens. `~/.claude/.credentials.json` stays valid only while Claude Code or T3 refreshes it; when it expires or the live call fails, the daemon serves last-good windows or the `~/.claude.json` `cachedUsageUtilization` fallback (status `auth_expired`/`stale`), which is only as fresh as Claude Code's last `/usage`. Run Claude Code / T3 to refresh; the fallback file is capped at 64 MiB.
- **Gemini HTTP path:** the direct Google HTTP summary is undocumented, off by default, and was observed with an expired token; use the T3 cache or `agy`. `agy` provides no plan tier. Gemini history is omitted.
- **Codex/OpenCode tokens:** expired access tokens surface as `auth_expired`/`stale`; neither provider refreshes or rotates credentials. Codex access tokens have a ~10-day TTL; re-login with the official client when expired.
- **History:** token counts only (no cost pricing, no Gemini); depends on local log schemas of Claude Code, Codex/ccusage formats, and OpenCode; large log volumes are I/O bound and scans are serialized. `token_count`-only Codex files sum `last_token_usage` without fork/replay dedupe.
- **Transport:** plain HTTP for the Tailscale network (no TLS termination); 64-connection cap means slow clients can hold slots until the 5 s socket deadlines. Single-user only; no UI.
- **Deploy:** `deploy/p4cs-usage.service` and `deploy/env.example` are templates (install the unit separately; see [docs/OPERATIONS.md](../docs/OPERATIONS.md)); `ExecStart` assumes the repo is at `%h/p4cs-usage` and the env file is at `%h/.config/p4cs-usage/env` (mode 600). `bench.env` points at the release binary and leaves the token to `harness/bench.sh` (loopback needs none).
