# Usage API contract v1 (all prototypes implement this)

> v1.1 (2026-12-17): CONTRACT_NOTES §1–5 folded in below. Additive only.
> v1.2 (2026-12-17): `/v1/history` `inputTokens` clarified as non-cached input tokens for every provider; documented `fresh=1` cache bypass, `invalid_response` shape drift, and actionable `auth_expired` messages. Additive/clarifying only.
> v1.3 (2026-12-17): `/v1/history` `outputTokens` excludes `reasoningTokens` for every provider; documented optional `truncated`, plain-403 `forbidden`, and incomplete-result cache rules. Additive/clarifying only.

Machine-readable: `openapi.yaml` next to this file. Window shape follows T3 Code's `ServerProviderUsageWindow` (MIT) so T3 maps 1:1.

## Data shape

```ts
type ProviderId = "claude" | "codex" | "gemini" | "opencode-go";   // more later, additive only

interface Window {
  id: string;                 // stable per provider, e.g. claude: "five_hour" | "seven_day" | "seven_day:<model>"
                              // codex: "primary" | "secondary" ; gemini: "gemini-5h" | "gemini-weekly" | "3p-5h" | "3p-weekly"
                              // opencode-go: "rolling" | "weekly" | "monthly"
  kind: "session" | "weekly" | "monthly" | "other";
  label: string;              // human label, e.g. "Session (5h)"
  usedPercent: number;        // 0..100, clamped, may be fractional
  remainingPercent: number;   // 100 - usedPercent
  resetsAt: string | null;    // ISO-8601 UTC
  windowMinutes: number | null; // 300, 10080, 43200 ...
  models?: string[];          // window applies only to these models
  usedUsd?: number; limitUsd?: number; // when the provider meters in dollars (opencode-go)
}

interface ProviderLimits {
  provider: ProviderId;
  status: "ok" | "stale" | "auth_expired" | "unavailable" | "error";
  plan: string | null;        // "max_20x", "plus", "go", ... null if unknown
  checkedAt: string | null;   // ISO; when the data was fetched from its source
  source: { kind: "live" | "local-cache" | "cli" | "mock"; detail: string };  // detail e.g. "GET api.anthropic.com/api/oauth/usage"
  simulated: boolean;         // true iff source.kind == "mock"
  windows: Window[];          // last good windows are kept on error (status "stale")
  error?: { code: string; message: string };   // never contains secrets
}

interface LimitsResponse { version: 1; generatedAt: string; providers: ProviderLimits[] }
```

## Routes

| Route | Returns |
|---|---|
| `GET /v1/limits` | `LimitsResponse`, all providers. Served from in-memory cache, never blocks on the network unless `?fresh=1`. |
| `GET /v1/limits/{provider}` | `ProviderLimits`. 404 for unknown provider. |
| `?fresh=1` on either | Refresh now (single-flight per provider, still honoring provider Retry-After/backoff), then return. |
| `GET /v1/t3/quota` | T3 Code `HttpQuotaResponse` v1: `{version:1, accounts:[{id,label,providerInstanceId?,windows:[{id,kind,label,usedPercent,resetsAt?}]}]}`. |
| `GET /v1/history?since=YYYY-MM-DD&until=YYYY-MM-DD&provider=` | `{version:1, generatedAt, truncated?: boolean, buckets:[{day, provider, model, inputTokens, outputTokens, cacheReadTokens, cacheWriteTokens, reasoningTokens, costUsd: number|null, costSource: "provider"|"priced"|"none"}]}` (optional for prototypes; say if missing). `inputTokens` is non-cached input tokens: it excludes `cacheReadTokens` (and `cacheWriteTokens` where reported; Codex has no cache-write field), so cost calculations never double-count; `outputTokens` excludes `reasoningTokens` for every provider. `truncated: true` is emitted only when a dedupe/index cap was reached and results may be incomplete. Responses are cached in memory briefly (60 s, bounded); `fresh=1` bypasses and refreshes the cache, and truncated or skipped-source results are not cached. |
| `GET /healthz` | `{ok:true}` |

## History bucket token semantics
`inputTokens` in `/v1/history` buckets is **non-cached input tokens** across all providers: it excludes `cacheReadTokens` (and `cacheWriteTokens` where the provider reports them), so cost calculations never double-count. Claude `input_tokens` and OpenCode `tokens.input` are already non-cached; Codex/OpenAI `input_tokens` includes `cached_input_tokens`, so that cached portion is subtracted from `inputTokens` (and reported in `cacheReadTokens`). Codex has no cache-write field, so `cacheWriteTokens` is 0 for Codex.

`outputTokens` excludes `reasoningTokens` for every provider. Codex/OpenAI `output_tokens` already includes `reasoning_output_tokens`, so that portion is subtracted from `outputTokens` with saturating subtraction (and reported in `reasoningTokens`); OpenCode reports `tokens.reasoning` separately from `tokens.output`, and Claude's thinking-token detail is reported only in `reasoningTokens`. `reasoningTokens` is always reported separately and never folded into `outputTokens`.

## Behavior rules
- Provider failures never produce HTTP 5xx on `/v1/limits`; they show as per-provider `status` + `error`.
- Background refresh: default every 300 s per provider (configurable), jittered; Anthropic 429 `Retry-After` honored.
- Never refresh/rotate OAuth tokens; never write vendor files. Expired token -> `status: "auth_expired"`, `error.code: "auth_expired"`, with an actionable provider-specific `error.message` (e.g. Claude: `Claude OAuth token expired; run \`claude\` once to refresh.`); last good windows are kept when warm, and the `~/.claude.json` fallback may supply windows on cold start.
- Unexpected endpoint JSON (non-object root or no usable windows) is reported per provider as `error.code: "invalid_response"` with a provider-specific message; cold start gives `status: "error"`, warm keeps last-good windows with `status: "stale"`. Other providers are unaffected, and response bodies/secrets are never logged.
- Optional bearer auth via env `USAGE_API_TOKEN`; bind address via env `USAGE_API_ADDR` (default `127.0.0.1:8787`; to expose it, bind your Tailscale IP).
- Per-provider base URL override via env: `CLAUDE_BASE_URL`, `CODEX_BASE_URL`, `GEMINI_BASE_URL`, `OPENCODE_BASE_URL` (origins only; append the real path verbatim).
- Per-provider token override via env: `CLAUDE_TOKEN`, `CODEX_TOKEN`, `GEMINI_TOKEN`, `OPENCODE_TOKEN`. When set, it replaces local credential discovery for that provider.
- `GEMINI_AGY_BIN`: path of the `agy` binary (default `agy` on PATH), used first when set.
- `simulated`/`source.kind="mock"` are set only from a response header `x-simulated: 1` or a top-level `"simulated": true` in agy JSON. Never from the URL.
- A 429 or 5xx before any good fetch gives `status: "error"` with `error.code` `rate_limited` or `upstream_error`. `Retry-After` is honored for every provider. HTTP `401` gives `status: "auth_expired"` with `error.code: "auth_expired"`; HTTP `403` gives `status: "error"` with `error.code: "forbidden"` unless the response body clearly indicates an expired/invalid token, in which case it is `auth_expired`.
- `/v1/history` returns `truncated: true` (optional field) when a dedupe/index cap was reached; incomplete results (`truncated` or any skipped source) are not cached.
- T3 route: omit `resetsAt` when unknown (never `null`); providers with no windows are left out of `accounts`.
- `/v1/history` not built → 404.
- Secrets never appear in responses, logs, or errors.
