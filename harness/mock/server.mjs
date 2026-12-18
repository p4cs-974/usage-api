#!/usr/bin/env node
// Zero-dependency mock of the four providers' usage endpoints, on their real paths.
// Simulated data; shapes captured live 2026-12-17 (see research/mocks.md).
// Scenario = bearer token value: contains "expired" (or no token) -> 401, "rate-limited" -> 429,
// "error" -> 503, anything else -> 200 fixture. `?at=<ISO>` or MOCK_NOW pins the clock.
import { createServer } from "node:http";
import { readFileSync } from "node:fs";
import { loadFixture, clock } from "./fixture.mjs";

const PORT = Number(process.env.MOCK_PORT ?? 4110);
const HOST = process.env.MOCK_HOST ?? "127.0.0.1";
const RETRY_AFTER = process.env.MOCK_RETRY_AFTER ?? "120";
const ERRORS = JSON.parse(readFileSync(new URL("./fixtures/errors.json", import.meta.url), "utf8"));

// path -> [method, provider family (error bodies), fixture name, extra 200 headers]
const ROUTES = {
  "/api/oauth/usage": ["GET", "anthropic", "anthropic-usage", { "request-id": "req_simulated" }],
  "/backend-api/wham/usage": ["GET", "chatgpt", "chatgpt-wham-usage", { "cf-ray": "simulated-IAD" }],
  "/v1internal:retrieveUserQuotaSummary": ["POST", "google", "google-retrieveUserQuotaSummary", {}],
  "/v1internal:fetchAvailableModels": ["POST", "google", "google-fetchAvailableModels", {}],
  "/v1internal:retrieveUserQuota": ["POST", "google", "google-retrieveUserQuota", {}],
  "/v1internal:loadCodeAssist": ["POST", "google", "google-loadCodeAssist", {}],
  "/zen/go/v1/usage": ["GET", "opencode", "opencode-go-usage", { "cache-control": "no-store" }],
  "/inference/go/v1/usage": ["GET", "opencode", "opencode-go-usage", { "cache-control": "no-store" }],
  "/console/api/go/status": ["GET", "opencode", "opencode-console-go-status", {}],
};

function scenarioOf(req) {
  const m = /^Bearer\s+(\S+)/i.exec(req.headers.authorization ?? "");
  if (!m) return "expired";
  const token = m[1];
  if (token.includes("expired")) return "expired";
  if (token.includes("rate-limited")) return "rate-limited";
  if (token.includes("error")) return "error";
  return "ok";
}

const STATUS = { expired: 401, "rate-limited": 429, error: 503, ok: 200 };

function send(res, status, body, headers = {}) {
  const isText = typeof body === "string";
  const payload = isText ? body : JSON.stringify(body);
  res.writeHead(status, {
    "content-type": isText ? "text/html; charset=utf-8" : "application/json",
    "content-length": Buffer.byteLength(payload),
    "x-simulated": "1",
    ...headers,
  });
  res.end(payload);
}

const server = createServer((req, res) => {
  const url = new URL(req.url, "http://mock");
  req.resume(); // POST bodies ({} or {"project":...}) are accepted and ignored
  req.on("end", () => {
    let status;
    if (url.pathname === "/__mock/health") {
      send(res, (status = 200), { ok: true });
    } else if (!ROUTES[url.pathname]) {
      send(res, (status = 404), { error: "not_found" });
    } else {
      const [method, family, fixture, okHeaders] = ROUTES[url.pathname];
      if (req.method !== method) {
        send(res, (status = 405), { error: "method_not_allowed" }, { allow: method });
      } else {
        const scenario = scenarioOf(req);
        status = STATUS[scenario];
        if (status === 200) send(res, status, loadFixture(fixture, clock(url.searchParams.get("at") ?? undefined)), okHeaders);
        else send(res, status, ERRORS[family][status], status === 429 ? { "retry-after": RETRY_AFTER } : {});
      }
    }
    if (!process.env.MOCK_QUIET) process.stderr.write(`${req.method} ${url.pathname} -> ${status}\n`);
  });
});

server.listen(PORT, HOST, () => process.stderr.write(`mock listening on http://${HOST}:${PORT}\n`));
for (const sig of ["SIGINT", "SIGTERM"]) process.on(sig, () => server.close(() => process.exit(0)));
