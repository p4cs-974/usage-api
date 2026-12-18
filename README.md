# p4cs-usage

A self-hosted, single-user Rust HTTP API for live quota snapshots and local token history across **Claude**, **Codex/ChatGPT**, **Gemini (Antigravity)**, and **OpenCode Go**. It runs on Linux, typically bound to a Tailscale address (examples use `100.64.0.1:8787`; substitute your own), and is consumed by T3 Code and other local clients.

The daemon is a read-only observer: it never writes vendor files, never refreshes or rotates OAuth tokens, and never prints secrets. Provider failures become per-provider `status` / `error` fields instead of HTTP 5xx responses, and any provider served from the test mock is explicitly marked `simulated: true`.

## Layout

| Path | Contents |
| --- | --- |
| `usage-api/` | The Rust daemon (`src/`), synthetic test fixtures (`testdata/`), systemd user unit and env template (`deploy/`), `Cargo.toml`, and detailed implementation/env reference in `usage-api/README.md`. |
| `harness/` | Zero-dependency provider mock and fake `agy` (`mock/`), conformance checker (`conform.mjs`), and benchmark driver (`bench.sh`). No real credentials are needed. |
| `docs/` | The HTTP contract (`CONTRACT.md`), machine-readable schema (`openapi.yaml`), and day-2 operator runbook (`OPERATIONS.md`). |

## Providers and routes

Real sources: Claude uses `GET /api/oauth/usage` with `~/.claude/.credentials.json` (plus a cold-start `~/.claude.json` cache fallback); Codex uses `GET /backend-api/wham/usage` with `~/.codex/auth.json`; Gemini uses the recent T3 `antigravity.json` cache, else `agy usage --json`; OpenCode Go uses `GET /console/api/go/status` via a read-only `opencode.db` credential lookup, with `/inference` and `/zen` usage fallbacks.

The full response schema and behavior rules are in [docs/CONTRACT.md](docs/CONTRACT.md) and [docs/openapi.yaml](docs/openapi.yaml).

| Route | Returns |
| --- | --- |
| `GET /v1/limits` | `LimitsResponse` (`version: 1`) with all four providers, served from the in-memory snapshot. Add `?fresh=1` to refresh now (single-flight per provider, honoring provider `Retry-After`/backoff). |
| `GET /v1/limits/{provider}` | One `ProviderLimits` for `claude`, `codex`, `gemini`, or `opencode-go`; `404` for an unknown provider. Supports `?fresh=1`. |
| `GET /v1/t3/quota` | T3 Code `HttpQuotaResponse` v1 (`{version, accounts: [{id, label, windows}]}`), omitting `resetsAt` when unknown. |
| `GET /v1/history?since=YYYY-MM-DD&until=YYYY-MM-DD&provider=` | Token-usage buckets scanned on demand from local logs (`costUsd: null`, no Gemini history). `400` on invalid range; `503` with `Retry-After: 5` when the history gate is busy. |
| `GET /healthz` | `{"ok":true}`; always unauthenticated. |

All routes except `/healthz` require `Authorization: Bearer $USAGE_API_TOKEN` when a token is configured. A non-loopback bind without `USAGE_API_TOKEN` is refused unless `USAGE_API_ALLOW_NOAUTH=1` is set.

## Measured performance

Serial mock benchmark after promoting `usage-api/` and closing all Round-2 gaps ([prod-usage-api.json](harness/bench-results/prod-usage-api.json), median of 3 trials, 5,000 requests on `/v1/limits` + 2,000 on `/v1/t3/quota` at concurrency 10):

- **Idle RSS:** **4.87 MB** against the mock (peak 5.12 MB under load); ~9.2 MB with real TLS connections.
- **Latency:** `/v1/limits` p50 **0.017 ms**, p99 **0.061 ms** (~388k req/s); `/v1/t3/quota` p50 **0.016 ms**, p99 **0.061 ms** (~403k req/s).
- **Cold start / first refresh:** **7 ms** / **136 ms** on the mock.
- **`agy` spike:** each Gemini `agy usage --json` spawn peaks at ~273 MB tree RSS for about 2.5 s (short-lived child, at most every 15 min unless forced with `?fresh=1`). The systemd unit sets `MemoryMax=400M` in the cgroup to accommodate it.
- **History scan (real logs):** skips JSONL files older than `since - 1d` and caches up to 8 recent queries for 60 s (bypassed with `?fresh=1`), returning memory via `malloc_trim`.

## Quickstart

Prerequisites: a recent stable Rust toolchain (verified with 1.98.1) and a C compiler for bundled SQLite and Ring. Node.js 22 is only needed for local mock conformance/benchmarks. The systemd unit assumes the repository is at `~/usage-api` and that you bind your Tailscale IP (examples use `100.64.0.1`).

```sh
git clone https://github.com/p4cs-974/usage-api ~/usage-api
cd ~/usage-api

# Build the release binary.
cargo build --release --manifest-path usage-api/Cargo.toml

# Configure the bearer token and bind address (mode 600).
mkdir -p ~/.config/p4cs-usage
cp usage-api/deploy/env.example ~/.config/p4cs-usage/env
chmod 600 ~/.config/p4cs-usage/env
$EDITOR ~/.config/p4cs-usage/env
# Set USAGE_API_TOKEN to a long random value, e.g. `openssl rand -hex 32`.
# Keep USAGE_API_ADDR=100.64.0.1:8787 for the Tailscale interface.

# Install and start the systemd user unit.
mkdir -p ~/.config/systemd/user
ln -sf "$PWD/usage-api/deploy/p4cs-usage.service" ~/.config/systemd/user/p4cs-usage.service
systemctl --user daemon-reload
systemctl --user enable --now p4cs-usage.service
systemctl --user status p4cs-usage.service --no-pager

# Verify without echoing the token.
(set -a; . ~/.config/p4cs-usage/env; set +a
 curl -fsS http://100.64.0.1:8787/healthz
 curl -fsS -H "Authorization: Bearer $USAGE_API_TOKEN" \
   http://100.64.0.1:8787/v1/limits | jq '.providers[] | {provider, status, checkedAt, error}')
```

Ensure user lingering is enabled (`loginctl show-user "$USER" -p Linger` → `Linger=yes`) so the service starts at boot without an interactive login. The listener is plain HTTP and should stay on the Tailscale interface. For token rotation, logs, upgrades, memory checks, uninstalling, and per-provider troubleshooting, see [docs/OPERATIONS.md](docs/OPERATIONS.md).

## Tests and benchmarks

Run from the repository root:

```sh
cargo fmt --manifest-path usage-api/Cargo.toml --check
cargo clippy --manifest-path usage-api/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path usage-api/Cargo.toml
```

Conformance against the mock (zero real providers, zero real credentials; see CI for both normal and failure modes):

```sh
export USAGE_API_ADDR=127.0.0.1:8787 USAGE_API_TOKEN=test-token
export CLAUDE_BASE_URL=http://127.0.0.1:4200 CODEX_BASE_URL=http://127.0.0.1:4200 \
       GEMINI_BASE_URL=http://127.0.0.1:4200 OPENCODE_BASE_URL=http://127.0.0.1:4200
export CLAUDE_TOKEN=mock-ok CODEX_TOKEN=mock-ok GEMINI_TOKEN=mock-ok OPENCODE_TOKEN=mock-ok
export GEMINI_AGY_BIN="$PWD/harness/mock/agy"
export CLAUDE_PROJECTS_DIR="$PWD/usage-api/testdata/claude/projects"
export CODEX_SESSIONS_DIR="$PWD/usage-api/testdata/codex/sessions"
export OPENCODE_DB="$PWD/usage-api/testdata/opencode/opencode.db"

MOCK_PORT=4200 MOCK_QUIET=1 node harness/mock/server.mjs &
usage-api/target/release/usage-api &
# Wait until every provider has a non-null checkedAt on GET /v1/limits, then:
USAGE_API_TOKEN=test-token node harness/conform.mjs http://127.0.0.1:8787 --expect-mock
```

`conform.mjs` also accepts `--expect-status provider=status` (for example the failure-mode run in `usage-api/README.md`). The same root also provides `harness/bench.sh` for cold start, RSS, and latency/throughput trials; it needs `oha`, `jq`, `curl`, and `node`:

```sh
harness/bench.sh rust-usage-api './usage-api/target/release/usage-api' \
  http://127.0.0.1:8787 '^./usage-api/target/release/usage-api'
```

## Operations and history

- Day-2 operations (token rotation, upgrades, logs, memory, uninstall, error playbook): [docs/OPERATIONS.md](docs/OPERATIONS.md)
- Detailed daemon reference and environment variables: [usage-api/README.md](usage-api/README.md)
- Contract and OpenAPI schema: [docs/CONTRACT.md](docs/CONTRACT.md), [docs/openapi.yaml](docs/openapi.yaml)

## Disclaimer

This is an unofficial personal tool, not affiliated with Anthropic, OpenAI, Google or OpenCode. It reads credentials that the official CLIs already store on your machine and calls undocumented usage endpoints, which can change or break at any time. Check each provider's terms before you use it.

## License

MIT. See [LICENSE](LICENSE).
