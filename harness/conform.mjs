#!/usr/bin/env node
// Conformance checker for CONTRACT.md v1. Zero dependencies.
//   node conform.mjs <base-url> [--expect-mock] [--expect-status provider=status ...]
// USAGE_API_TOKEN (if set) is sent as bearer and the unauthenticated case must be 401.
// Exits 1 if any check FAILs; WARN and SKIP never fail the run.

const args = process.argv.slice(2);
const base = args.find((a) => !a.startsWith("--") && !/^[\w-]+=/.test(a))?.replace(/\/$/, "");
if (!base) {
  console.error("usage: node conform.mjs <base-url> [--expect-mock] [--expect-status provider=status ...]");
  process.exit(2);
}
const expectMock = args.includes("--expect-mock");
const expectStatus = Object.fromEntries(
  args.flatMap((a, i) => (args[i - 1] === "--expect-status" ? [a.split("=")] : [])),
);

const PROVIDERS = ["claude", "codex", "gemini", "opencode-go"];
const STATUSES = ["ok", "stale", "auth_expired", "unavailable", "error"];
const SOURCE_KINDS = ["live", "local-cache", "cli", "mock"];
const KINDS = ["session", "weekly", "monthly", "other"];
const WINDOW_IDS = {
  claude: /^(five_hour|seven_day(:.+)?)$/,
  codex: /^(primary|secondary)$/,
  gemini: /^(gemini|3p)-(5h|weekly)$/,
  "opencode-go": /^(rolling|weekly|monthly)$/,
};
const ISO = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})$/;
const EPS = 1e-6;

// Patterns that look like credentials. Long opaque runs catch base64 tokens; ISO dates and UUIDs never match.
const SECRET_PATTERNS = [
  ["JWT", /eyJ[\w-]{8,}\.[\w-]{8,}\.[\w-]*/],
  ["sk- key", /\bsk-[\w-]{16,}/],
  ["OpenCode key", /\boc_sk_\w+/],
  ["Google OAuth token", /\bya29\.[\w-]+/],
  ["Google refresh token", /\b1\/\/[\w-]{20,}/],
  ["long opaque string", /[A-Za-z0-9+/_-]{40,}={0,2}/],
];
const secretValues = ["USAGE_API_TOKEN", "CLAUDE_TOKEN", "CODEX_TOKEN", "GEMINI_TOKEN", "OPENCODE_TOKEN"]
  .map((k) => process.env[k])
  .filter((v) => v && v.length >= 8 && !/^mock-/.test(v));

const counts = { PASS: 0, FAIL: 0, WARN: 0, SKIP: 0 };
function report(level, name, detail = "") {
  counts[level]++;
  console.log(`${level.padEnd(4)} ${name}${detail ? ` — ${detail}` : ""}`);
}
function check(name, ok, detail, level = "FAIL") {
  report(ok ? "PASS" : level, name, ok ? "" : detail);
  return ok;
}

const authHeader = process.env.USAGE_API_TOKEN ? { authorization: `Bearer ${process.env.USAGE_API_TOKEN}` } : {};
const bodies = [];
async function get(path, { auth = true } = {}) {
  const res = await fetch(base + path, { headers: { accept: "application/json", ...(auth ? authHeader : {}) } });
  const text = await res.text();
  bodies.push([path, text]);
  let json;
  try { json = JSON.parse(text); } catch { json = undefined; }
  check(`${path} no 5xx`, res.status < 500, `HTTP ${res.status}`);
  return { status: res.status, json, type: res.headers.get("content-type") ?? "" };
}

const isIso = (v) => typeof v === "string" && ISO.test(v) && !Number.isNaN(Date.parse(v));
const isNum = (v) => typeof v === "number" && Number.isFinite(v);

// Returns a list of problems for one ProviderLimits object; empty means valid.
function providerProblems(p) {
  const bad = [];
  if (!PROVIDERS.includes(p.provider)) bad.push(`provider ${JSON.stringify(p.provider)}`);
  if (!STATUSES.includes(p.status)) bad.push(`status ${JSON.stringify(p.status)}`);
  if (!(p.plan === null || typeof p.plan === "string")) bad.push("plan not string|null");
  if (!(p.checkedAt === null || isIso(p.checkedAt))) bad.push(`checkedAt ${JSON.stringify(p.checkedAt)}`);
  if (!p.source || !SOURCE_KINDS.includes(p.source.kind) || typeof p.source.detail !== "string") bad.push("source {kind,detail}");
  if (typeof p.simulated !== "boolean") bad.push("simulated not boolean");
  else if (p.source && p.simulated !== (p.source.kind === "mock")) bad.push("simulated != (source.kind == mock)");
  if (p.error !== undefined && (typeof p.error?.code !== "string" || typeof p.error?.message !== "string")) bad.push("error {code,message}");
  if ((p.status === "auth_expired" || p.status === "error") && p.error === undefined) bad.push(`status ${p.status} without error`);
  if (!Array.isArray(p.windows)) return [...bad, "windows not array"];
  const ids = new Set();
  for (const w of p.windows) {
    const at = `window ${JSON.stringify(w?.id)}`;
    if (typeof w.id !== "string" || !w.id) bad.push(`${at}: id`);
    if (ids.has(w.id)) bad.push(`${at}: duplicate id`);
    ids.add(w.id);
    if (!KINDS.includes(w.kind)) bad.push(`${at}: kind ${JSON.stringify(w.kind)}`);
    if (typeof w.label !== "string" || !w.label) bad.push(`${at}: label`);
    if (!isNum(w.usedPercent) || w.usedPercent < 0 || w.usedPercent > 100) bad.push(`${at}: usedPercent ${w.usedPercent}`);
    if (!isNum(w.remainingPercent) || Math.abs(w.remainingPercent - (100 - w.usedPercent)) > EPS) bad.push(`${at}: remainingPercent ${w.remainingPercent} != 100 - ${w.usedPercent}`);
    if (!(w.resetsAt === null || isIso(w.resetsAt))) bad.push(`${at}: resetsAt ${JSON.stringify(w.resetsAt)}`);
    if (!(w.windowMinutes === null || (Number.isInteger(w.windowMinutes) && w.windowMinutes > 0))) bad.push(`${at}: windowMinutes ${w.windowMinutes}`);
    if (w.models !== undefined && !(Array.isArray(w.models) && w.models.every((m) => typeof m === "string"))) bad.push(`${at}: models`);
    for (const k of ["usedUsd", "limitUsd"]) if (w[k] !== undefined && !isNum(w[k])) bad.push(`${at}: ${k}`);
  }
  return bad;
}

function windowIdWarnings(p) {
  const re = WINDOW_IDS[p.provider];
  const odd = re ? (p.windows ?? []).map((w) => w.id).filter((id) => !re.test(id)) : [];
  check(`${p.provider} window ids match contract examples`, odd.length === 0, `unexpected ids ${odd.join(", ")}`, "WARN");
}

async function main() {
  console.log(`conform ${base}${expectMock ? " (expect mock)" : ""}`);

  const h = await get("/healthz");
  check("GET /healthz 200 {ok:true}", h.status === 200 && h.json?.ok === true, `HTTP ${h.status} ${JSON.stringify(h.json)}`);

  if (process.env.USAGE_API_TOKEN) {
    const u = await get("/v1/limits", { auth: false });
    check("GET /v1/limits without bearer -> 401", u.status === 401, `HTTP ${u.status}`);
  } else {
    report("SKIP", "bearer auth", "USAGE_API_TOKEN not set");
  }

  const all = await get("/v1/limits");
  const L = all.json;
  check("GET /v1/limits 200 JSON", all.status === 200 && L && all.type.includes("application/json"), `HTTP ${all.status} ${all.type}`);
  check("LimitsResponse.version == 1", L?.version === 1, JSON.stringify(L?.version));
  check("LimitsResponse.generatedAt ISO", isIso(L?.generatedAt), JSON.stringify(L?.generatedAt));
  const list = Array.isArray(L?.providers) ? L.providers : [];
  const got = list.map((p) => p.provider).sort();
  check("providers = claude, codex, gemini, opencode-go (once each)", JSON.stringify(got) === JSON.stringify([...PROVIDERS].sort()), got.join(","));

  for (const p of list) {
    const bad = providerProblems(p);
    check(`${p.provider} ProviderLimits shape + invariants`, bad.length === 0, bad.join("; "));
    windowIdWarnings(p);
    check(`${p.provider} checkedAt set (first refresh done)`, p.checkedAt !== null, "null", "WARN");
    if (expectMock) check(`${p.provider} simulated (pointed at mock)`, p.simulated === true && p.source?.kind === "mock", `simulated=${p.simulated} source=${p.source?.kind}`);
    if (expectStatus[p.provider]) check(`${p.provider} status == ${expectStatus[p.provider]}`, p.status === expectStatus[p.provider], p.status);
    if (p.status === "ok") check(`${p.provider} ok has windows`, p.windows?.length > 0, "status ok but no windows", "WARN");
  }

  for (const id of PROVIDERS) {
    const one = await get(`/v1/limits/${id}`);
    const bad = one.json ? providerProblems(one.json) : ["not JSON"];
    check(`GET /v1/limits/${id} 200 valid`, one.status === 200 && one.json?.provider === id && bad.length === 0, `HTTP ${one.status} ${bad.join("; ")}`);
    const before = list.find((p) => p.provider === id)?.checkedAt;
    const fresh = await get(`/v1/limits/${id}?fresh=1`);
    const after = fresh.json?.checkedAt;
    check(`GET /v1/limits/${id}?fresh=1 refreshes`, fresh.status === 200 && isIso(after) && (!before || Date.parse(after) >= Date.parse(before)), `HTTP ${fresh.status} checkedAt ${before} -> ${after}`);
  }

  const nf = await get("/v1/limits/not-a-provider");
  check("GET /v1/limits/not-a-provider -> 404", nf.status === 404, `HTTP ${nf.status}`);

  const fa = await get("/v1/limits?fresh=1");
  check("GET /v1/limits?fresh=1 200 valid", fa.status === 200 && fa.json?.version === 1 && (fa.json.providers ?? []).every((p) => providerProblems(p).length === 0), `HTTP ${fa.status}`);

  const t = await get("/v1/t3/quota");
  const T = t.json;
  const t3bad = [];
  if (t.status !== 200 || !T) t3bad.push(`HTTP ${t.status}`);
  if (T?.version !== 1) t3bad.push("version != 1");
  if (!Array.isArray(T?.accounts)) t3bad.push("accounts not array");
  for (const a of T?.accounts ?? []) {
    if (typeof a.id !== "string" || typeof a.label !== "string") t3bad.push(`account ${a.id}: id/label`);
    if (a.providerInstanceId !== undefined && typeof a.providerInstanceId !== "string") t3bad.push(`account ${a.id}: providerInstanceId`);
    if (!Array.isArray(a.windows)) { t3bad.push(`account ${a.id}: windows`); continue; }
    for (const w of a.windows) {
      if (typeof w.id !== "string" || typeof w.label !== "string" || !KINDS.includes(w.kind)) t3bad.push(`${a.id}/${w.id}: id/label/kind`);
      if (!isNum(w.usedPercent) || w.usedPercent < 0 || w.usedPercent > 100) t3bad.push(`${a.id}/${w.id}: usedPercent`);
      if (w.resetsAt !== undefined && !isIso(w.resetsAt)) t3bad.push(`${a.id}/${w.id}: resetsAt must be ISO or absent (not null)`);
    }
  }
  check("GET /v1/t3/quota HttpQuotaResponse v1", t3bad.length === 0, t3bad.join("; "));
  const limitWindows = new Map((fa.json?.providers ?? list).flatMap((p) => p.windows.map((w) => [w.id, w.usedPercent])));
  const unmatched = (T?.accounts ?? []).flatMap((a) => a.windows ?? []).filter((w) => !limitWindows.has(w.id));
  check("T3 windows correspond to /v1/limits windows", unmatched.length === 0, `no limits window for ${unmatched.map((w) => w.id).join(", ")}`, "WARN");

  const today = new Date().toISOString().slice(0, 10);
  const hist = await get(`/v1/history?since=${today}&until=${today}`);
  if (hist.status === 404 || hist.status === 501) {
    report("SKIP", "GET /v1/history", `optional route missing (HTTP ${hist.status})`);
  } else {
    const H = hist.json;
    const hbad = [];
    if (hist.status !== 200 || H?.version !== 1 || !isIso(H?.generatedAt) || !Array.isArray(H?.buckets)) hbad.push(`HTTP ${hist.status} envelope`);
    for (const b of H?.buckets ?? []) {
      if (!/^\d{4}-\d{2}-\d{2}$/.test(b.day) || typeof b.provider !== "string" || typeof b.model !== "string") hbad.push("bucket day/provider/model");
      for (const k of ["inputTokens", "outputTokens", "cacheReadTokens", "cacheWriteTokens", "reasoningTokens"]) if (!Number.isInteger(b[k]) || b[k] < 0) hbad.push(`bucket ${k}`);
      if (!(b.costUsd === null || isNum(b.costUsd))) hbad.push("bucket costUsd");
      if (!["provider", "priced", "none"].includes(b.costSource)) hbad.push("bucket costSource");
    }
    check("GET /v1/history shape", hbad.length === 0, [...new Set(hbad)].join("; "));
  }

  for (const [path, text] of bodies) {
    const hits = SECRET_PATTERNS.filter(([, re]) => re.test(text)).map(([name]) => name);
    if (secretValues.some((v) => text.includes(v))) hits.push("configured token value");
    check(`${path} contains nothing token-like`, hits.length === 0, hits.join(", "));
  }

  console.log(`\n${counts.PASS} pass, ${counts.FAIL} fail, ${counts.WARN} warn, ${counts.SKIP} skip`);
  process.exit(counts.FAIL ? 1 : 0);
}

main().catch((e) => {
  console.log(`FAIL conform crashed — ${e.message}`);
  process.exit(1);
});
