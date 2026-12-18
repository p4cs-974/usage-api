# p4cs-usage Operator Runbook

Day-2 operations for the single-user quota API on your host:

- Address: `http://100.64.0.1:8787` (example Tailscale address; plain HTTP)
- Systemd user unit: `p4cs-usage.service`
- Environment file: `~/.config/p4cs-usage/env` (mode `600`)
- Repo checkout: `~/p4cs-usage` (the unit's `ExecStart` assumes this path; adjust it if your checkout lives elsewhere)

The listener is plain HTTP and belongs only on the Tailscale interface. Do not expose it to the public internet. Commands below assume the service runs as the same Linux user as Claude Code, Codex, T3 Code, and OpenCode, because the daemon reads their local credential/cache/log files.

## Service layout and boot behavior

| Item | Path / value |
| --- | --- |
| Release binary | `~/p4cs-usage/usage-api/target/release/usage-api` |
| Unit template | `~/p4cs-usage/usage-api/deploy/p4cs-usage.service` |
| Installed unit | `~/.config/systemd/user/p4cs-usage.service` (symlink to the template) |
| Environment file | `~/.config/p4cs-usage/env` (mode `600`) |
| Env template | `~/p4cs-usage/usage-api/deploy/env.example` |
| Journal | `journalctl --user -u p4cs-usage.service` |

The unit runs `Type=simple` with `EnvironmentFile=%h/.config/p4cs-usage/env`, `ExecStart=%h/p4cs-usage/usage-api/target/release/usage-api`, `Restart=on-failure`, `RestartSec=5`, `MemoryMax=400M`, `ProtectSystem=full`, and `WantedBy=default.target`. The `MemoryMax=400M` cgroup cap is intentional: the short-lived `agy` child peaks around 273 MB tree RSS during Gemini refreshes, while the daemon itself idles around 5–10 MB.

User services normally start when the user logs in. To start at boot without an interactive login, enable **linger**:

```sh
loginctl show-user "$USER" -p Linger
```

- `Linger=yes` — the user manager (and `p4cs-usage.service`) starts at boot without login.
- `Linger=no` — enable it once:

```sh
sudo loginctl enable-linger "$USER"
```

Check enablement and current state:

```sh
systemctl --user is-enabled p4cs-usage.service
systemctl --user status p4cs-usage.service --no-pager
```

If `systemctl --user` says it cannot connect to the bus (for example over a bare SSH session), make sure `XDG_RUNTIME_DIR="/run/user/$(id -u)"` is set and a user session exists for that UID.

## Reading the token safely

Never paste `USAGE_API_TOKEN` into chat, logs, tickets, commit history, or shell one-liners that get recorded. Source the env file in a subshell only when a command needs the bearer; the token never prints:

```sh
(set -a; . ~/.config/p4cs-usage/env; set +a
 curl -fsS -H "Authorization: Bearer $USAGE_API_TOKEN" \
   http://100.64.0.1:8787/v1/limits \
 | jq '.providers[] | {provider, status, checkedAt, error}')
```

Inspect non-secret settings with `grep`:

```sh
grep -E '^(USAGE_API_ADDR|USAGE_REFRESH_SECONDS|USAGE_API_ALLOW_NOAUTH)=' ~/.config/p4cs-usage/env
```

If you truly need to check that the token line exists, you can run `grep -c '^USAGE_API_TOKEN=.' ~/.config/p4cs-usage/env` (prints only a count). Avoid printing the value itself on shared screens or in recorded terminals; if you need the value for a client configuration, copy it directly without echoing it into chat or a log. Confirm the file permissions:

```sh
stat -c '%a %n' ~/.config/p4cs-usage/env
# expected: 600 /home/<user>/.config/p4cs-usage/env
```

## Rotating the token

1. Keep the old token only in a shell variable for the verification step (do not export it or write it to a file):

```sh
old_token=$(sed -n 's/^USAGE_API_TOKEN=//p' ~/.config/p4cs-usage/env)
```

2. Generate a new token directly into the env file. The new value is never printed:

```sh
umask 077
tmp=$(mktemp)
grep -v '^USAGE_API_TOKEN=' ~/.config/p4cs-usage/env > "$tmp" || true
printf 'USAGE_API_TOKEN=%s\n' "$(openssl rand -hex 32)" >> "$tmp"
install -m 600 "$tmp" ~/.config/p4cs-usage/env
rm -f "$tmp"
```

3. Restart the service and verify that the old token gets `401` and the new token gets `200`:

```sh
systemctl --user restart p4cs-usage.service
systemctl --user is-active p4cs-usage.service

curl -sS -o /dev/null -w 'old token: %{http_code}\n' \
  -H "Authorization: Bearer $old_token" \
  http://100.64.0.1:8787/v1/limits

(set -a; . ~/.config/p4cs-usage/env; set +a
 curl -sS -o /dev/null -w 'new token: %{http_code}\n' \
   -H "Authorization: Bearer $USAGE_API_TOKEN" \
   http://100.64.0.1:8787/v1/limits)

unset old_token
```

Expected output is `old token: 401` and `new token: 200`. If the old token still returns `200`, restart did not pick up the new env file: check `systemctl --user status p4cs-usage.service --no-pager` and re-check the env file. (`/healthz` never requires auth, so use `/v1/limits` for this check.)

4. Update every client that uses the bearer — T3 Code quota configuration, dashboards/widgets, scripts — then reload or restart that client and confirm it still gets `200`.

## Updating and rebuilding

```sh
cd ~/p4cs-usage
git pull --ff-only
cargo build --release --manifest-path usage-api/Cargo.toml
systemctl --user restart p4cs-usage.service
systemctl --user status p4cs-usage.service --no-pager
```

Verify the new process is healthy and refreshing:

```sh
(set -a; . ~/.config/p4cs-usage/env; set +a
 curl -fsS http://100.64.0.1:8787/healthz; echo
 curl -fsS -H "Authorization: Bearer $USAGE_API_TOKEN" \
   http://100.64.0.1:8787/v1/limits \
 | jq '.providers[] | {provider, status, checkedAt, error}')
```

Give the first refresh a few seconds. If a provider is waiting on backoff or you want to force a refresh now:

```sh
(set -a; . ~/.config/p4cs-usage/env; set +a
 curl -fsS -H "Authorization: Bearer $USAGE_API_TOKEN" \
   'http://100.64.0.1:8787/v1/limits?fresh=1' \
 | jq '.providers[] | {provider, status, checkedAt, error}')
```

Optional pre-restart checks (the same gates CI runs):

```sh
cargo fmt --manifest-path usage-api/Cargo.toml --check
cargo clippy --manifest-path usage-api/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path usage-api/Cargo.toml
```

## Viewing logs and diagnosing drift

```sh
journalctl --user -u p4cs-usage.service -f
journalctl --user -u p4cs-usage.service --since "1 hour ago" --no-pager
journalctl --user -u p4cs-usage.service -b --no-pager
```

At startup expect a line like `Listening on 100.64.0.1:8787`. Provider failures are always represented in the API as per-provider `status` and `error` (and are logged as status-transition warnings when the daemon emits them). What the common warnings/codes mean:

| Code / transition | Meaning | What to check |
| --- | --- | --- |
| `auth_expired` | Credential is expired or the provider rejected it with `401` (or a `403` whose body clearly indicates an expired/invalid token). Claude's cold-start `~/.claude.json` cache may instead be served as `source.kind: local-cache` with status `auth_expired`. | Refresh/sign in with the provider client (see playbook below); the daemon never refreshes OAuth tokens itself. |
| `forbidden` | The provider returned `403` without an expired/invalid-token body; the request is not authorized for another reason. Cold start reports `status: "error"`; warm keeps last-good windows as `stale`. | Check the provider's account/plan/permissions and service status; sign in again only if the token is stale. |
| `invalid_response` | The provider answered `2xx`, but the body could not be parsed into usable quota windows (or exceeded the 1 MiB response cap `MAX_JSON`). This is the usual sign of **endpoint-shape drift** or a changed `agy` output shape. | Compare with `harness/mock/fixtures/` and the parser tests in `usage-api/src/providers*.rs`; server logs/API keep last-good windows as `stale` if a prior fetch succeeded. |
| `rate_limited` | The provider returned `429`. The daemon honors `Retry-After` (falling back to 300 s) and does not hammer the endpoint. First failure is `error`; after a good fetch the provider becomes `stale` with last-good windows. | Wait for the backoff/reset; avoid repeated `?fresh=1`; check provider status. |

Inspect current provider state directly:

```sh
(set -a; . ~/.config/p4cs-usage/env; set +a
 curl -fsS -H "Authorization: Bearer $USAGE_API_TOKEN" \
   http://100.64.0.1:8787/v1/limits \
 | jq '.providers[] | {provider, status, plan, checkedAt, source, simulated, error, windows: (.windows | length)}')
```

If one provider flips to `invalid_response` while the others stay `ok`, check whether that vendor changed its undocumented endpoint shape (or whether `agy` changed its JSON output), then update the parser/fixtures in `usage-api/` and let CI's normal + failure conformance runs verify it. Do not dump live provider responses containing credentials or account data into logs or chat; use the synthetic fixtures under `harness/mock/fixtures/`.

## Checking memory and health

```sh
systemctl --user status p4cs-usage.service --no-pager
ps -o pid,rss,vsz,nlwp,etime,cmd -p "$(systemctl --user show -p MainPID --value p4cs-usage.service)"
```

For cgroup memory and restart counters:

```sh
systemctl --user show p4cs-usage.service \
  -p MainPID -p MemoryCurrent -p MemoryPeak -p MemoryMax \
  -p ActiveState -p SubState -p NRestarts
```

Health check:

```sh
curl -fsS http://100.64.0.1:8787/healthz; echo
```

Expected baseline: the daemon idle RSS is roughly 5 MB against the mock and roughly 9 MB with real TLS sessions, with about 5 threads at idle (main + four provider workers) plus short-lived connection threads (capped at 64). A brief tree-RSS spike to ~270 MB during a Gemini `agy` refresh is normal and lasts about 2.5 seconds; it is why `MemoryMax=400M` is set in the unit. If the unit restarts or is OOM-killed, inspect:

```sh
journalctl --user -u p4cs-usage.service --since "1 hour ago" --no-pager \
  | grep -Ei 'oom|killed|panic|error' || true
systemctl --user show p4cs-usage.service -p NRestarts -p ExecMainStatus
```

Do not lower `MemoryMax` below the `agy` peak without first verifying Gemini refreshes still succeed.

## Uninstalling

```sh
systemctl --user disable --now p4cs-usage.service
rm -f ~/.config/systemd/user/p4cs-usage.service
systemctl --user daemon-reload
rm -f ~/.config/p4cs-usage/env
rmdir ~/.config/p4cs-usage 2>/dev/null || true
```

Confirm the listener is gone:

```sh
ss -ltnp 2>/dev/null | grep ':8787' || true
```

The built binary and repository checkout are left in place in case you want to reinstall; remove `~/p4cs-usage` yourself only if you intentionally want to delete the checkout.

## Per-provider error playbook

Status semantics shared by all providers:

- A first failure (no last-good windows) reports the failure status: `error`, `auth_expired`, or `unavailable`.
- A failure after a good fetch keeps the last-good windows and reports `stale` (`auth_expired` stays `auth_expired`), with `checkedAt` at the last good fetch and the cause in `error.code`.
- `config_error` is reported before any network request when a `*_BASE_URL` override fails the origin guard; it also skips Claude's cold-start fallback.
- For any env change, edit `~/.config/p4cs-usage/env`, then `systemctl --user restart p4cs-usage.service`.

| Provider | Status / `error.code` | Meaning | Action |
| --- | --- | --- | --- |
| `claude` | `auth_expired` | `~/.claude/.credentials.json` `expiresAt` has passed, or Anthropic returned `401` (or a `403` whose body clearly indicates an expired/invalid token). Cold-start may serve `~/.claude.json` `cachedUsageUtilization` as `local-cache`. | Run Claude Code / T3 once to refresh `~/.claude/.credentials.json`; then `?fresh=1`. If still expired, sign in again with Claude Code. The daemon never refreshes tokens. |
| `claude` | `forbidden` | Anthropic returned `403` without an expired/invalid-token body. | Check the Anthropic account/plan/status; if the token is stale, run Claude Code / T3 once to refresh, then `?fresh=1`. |
| `claude` | `rate_limited` | Anthropic returned `429`; `Retry-After` is honored (default 300 s). | Wait for the backoff/reset; avoid looping `?fresh=1`. |
| `claude` | `stale` | Last-good windows retained after a failed refresh (`429`, `5xx`, network, parse); `error.code` gives the cause. | Fix the cause named in `error.code`; usually transient. Use `?fresh=1` once after refreshing credentials. |
| `claude` | `missing_credentials` (status `unavailable`) | `~/.claude/.credentials.json` is missing/unreadable/invalid, has no `claudeAiOauth.accessToken`, or `CLAUDE_TOKEN` is set but empty. | Sign in with Claude Code; confirm the service user matches the client user; check `CLAUDE_CONFIG_DIR` if overridden. |
| `claude` | `invalid_response` | Live `200` body failed to parse or contained no usable windows (possible `/api/oauth/usage` shape drift, or response over 1 MiB `MAX_JSON`). | Compare against `harness/mock/fixtures/anthropic-usage.json`; patch parser/fixtures if the vendor changed shape. Last-good/local cache covers the gap. |
| `claude` | `config_error` | Non-default `CLAUDE_BASE_URL` without `CLAUDE_TOKEN`, or URL rejected by the origin guard (userinfo, or plain `http://` to a non-loopback host). | For real use, unset `CLAUDE_BASE_URL`/`CLAUDE_TOKEN`/`CLAUDE_JSON`; for mock/test, pair a loopback URL with its token. Restart. |
| `codex` | `auth_expired` | `401` from `chatgpt.com/backend-api/wham/usage`, or a `403` whose body clearly indicates an expired/invalid token; usually the ~10-day access token reaching expiry. | Run `codex` once and re-authenticate with ChatGPT so `~/.codex/auth.json` is refreshed; then `?fresh=1`. |
| `codex` | `forbidden` | Codex returned `403` without an expired/invalid-token body. | Check the ChatGPT account/plan/status; if the token is stale, run `codex` to re-authenticate, then `?fresh=1`. |
| `codex` | `rate_limited` | Codex returned `429`; `Retry-After` is honored (default 300 s). | Wait for the backoff/reset; avoid repeated forced refreshes. |
| `codex` | `stale` | Last-good windows retained after a failed refresh; `error.code` carries the cause. | Fix the cause in `error.code`; `?fresh=1` after refreshing credentials. |
| `codex` | `missing_credentials` (status `unavailable`) | `~/.codex/auth.json` missing/unreadable/invalid, no `tokens.access_token`, or empty `CODEX_TOKEN`. | Sign in to Codex with ChatGPT; confirm the service user matches; check `CODEX_HOME` if overridden. |
| `codex` | `invalid_response` | `/backend-api/wham/usage` response shape changed (missing/unusable `primary`/`secondary` windows, or body over 1 MiB `MAX_JSON`). | Compare with `harness/mock/fixtures/chatgpt-wham-usage.json`; update parser/fixtures. |
| `codex` | `config_error` | Non-default `CODEX_BASE_URL` without `CODEX_TOKEN`, or URL rejected by the origin guard. | Unset overrides for real use, or pair loopback URL + token for mock/test; restart. |
| `gemini` | `auth_expired` | `agy` exited non-zero with a sign-in/`401` message in stderr (or the opt-in HTTP summary got `401`, or a `403` whose body clearly indicates an expired/invalid token). | Run `agy` and sign in; ensure `agy >= 1.5.22`; keep T3 Code running so the `antigravity.json` cache stays fresh. For real use leave `GEMINI_TOKEN`/`GEMINI_BASE_URL` unset. |
| `gemini` | `forbidden` | The opt-in HTTP summary returned `403` without an expired/invalid-token body. | Check the Google account/plan/status; for real use leave `GEMINI_TOKEN`/`GEMINI_BASE_URL` unset. |
| `gemini` | `rate_limited` | `agy` reported `429` (or HTTP summary returned `429`); daemon backs off ~300 s. | Wait for the backoff/reset; avoid repeated `?fresh=1` (each forced refresh can spawn `agy`). |
| `gemini` | `stale` | A previous good Gemini refresh exists, but the latest refresh failed; last-good windows are retained. (A fresh T3 cache served normally is `status: "ok"` with `source.kind: "local-cache"`, not stale.) | Fix the cause in `error.code`; check `agy` and T3 cache freshness. |
| `gemini` | `missing_credentials` / `missing_cli` (status `unavailable`) | `agy` binary not found (`GEMINI_AGY_BIN` points nowhere or `agy` is not on the service `PATH`), or an empty `GEMINI_TOKEN` on the HTTP path. | Install `agy >= 1.5.22` and sign in, or keep T3 Code running for the cache. Verify `GEMINI_AGY_BIN` is executable; unset an empty `GEMINI_TOKEN`. |
| `gemini` | `invalid_response` | `agy usage --json` output failed JSON parsing, exceeded 1 MiB `MAX_JSON` (stdout cap), or produced no usable windows (or HTTP summary shape drift). | Check `agy --version`; run `agy --log-file /dev/null usage --json` locally to confirm shape without sharing tokens; update parser/fixtures. |
| `gemini` | `config_error` | Invalid/non-default `GEMINI_BASE_URL` (userinfo, non-loopback plain HTTP, or custom URL without `GEMINI_TOKEN`). The origin guard runs even when `GEMINI_AGY_BIN` selects the CLI. | Unset `GEMINI_BASE_URL`/`GEMINI_TOKEN` for real use; for mock/test, pair loopback URL + token. Restart. |
| `opencode-go` | `auth_expired` | The OAuth `access` token in `opencode.db` has passed its `expires` timestamp, or the Console/usage endpoint returned `401` (or a `403` whose body clearly indicates an expired/invalid token). | Run `opencode` and sign in with OpenCode Go so `opencode.db` is refreshed; then `?fresh=1`. If using `OPENCODE_TOKEN`, replace the revoked/expired value or unset it. |
| `opencode-go` | `forbidden` | The Console/usage endpoint returned `403` without an expired/invalid-token body. | Check the OpenCode Go account/plan/status; if the token is stale, run `opencode` and sign in, then `?fresh=1`. |
| `opencode-go` | `rate_limited` | `429` from `/console/api/go/status` (or a fallback usage route); `Retry-After` is honored (default 300 s). | Wait for the backoff/reset; avoid repeated forced refreshes. |
| `opencode-go` | `stale` | Last-good windows retained after a failed refresh (Console route failure not covered by fallback, auth, network, or parse); `error.code` carries the cause. | Fix the cause in `error.code`; `?fresh=1` after signing in. |
| `opencode-go` | `missing_credentials` (status `unavailable`) | `opencode.db` missing/unreadable, no active `opencode`/`opencode-go` credential row, or empty `OPENCODE_TOKEN`. | Sign in to OpenCode Go; check `OPENCODE_DB`/`XDG_DATA_HOME` and that the service user can read the DB. Active `opencode.db-wal` is supported read-only. |
| `opencode-go` | `invalid_response` | `/console/api/go/status` and the `/inference`, `/zen` fallbacks all returned `200` without usable windows (shape drift or body over 1 MiB `MAX_JSON`). | Compare with `harness/mock/fixtures/opencode-console-go-status.json` and `opencode-go-usage.json`; update parser/fixtures. |
| `opencode-go` | `config_error` | Non-default `OPENCODE_BASE_URL` without `OPENCODE_TOKEN`, or URL rejected by the origin guard. | Unset overrides for real use, or pair loopback URL + token for mock/test; restart. |

Other shared codes you may see: `upstream_error` (provider unreachable, timeout, or `5xx`), `cli_error` (generic `agy` failure without a more specific match), and `starting` (transient before the first refresh completes after startup). For any of these, inspect `status`/`error` in `/v1/limits`, check the journal, and use the matching provider action above. After a credential refresh in a provider client, the next background refresh (≤5 min) or a single `?fresh=1` updates the snapshot.
