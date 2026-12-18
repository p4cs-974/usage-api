// Loads a fixture and resolves its relative-time placeholders against `now`:
//   "$iso(+2h47m)"   -> ISO-8601 UTC, seconds precision ("2026-12-17T06:00:00Z")
//   "$isoms(+4d3h)"  -> ISO-8601 UTC with millis ("2026-12-17T06:00:00.000Z")
//   "$epoch(+8100s)" -> unix seconds (number)
// Offsets: sign, then any of <n>d <n>h <n>m <n>s.
import { readFileSync } from "node:fs";

const DIR = new URL("./fixtures/", import.meta.url);
const cache = new Map();
const PLACEHOLDER = /^\$(iso|isoms|epoch)\(([+-])((?:\d+[dhms])+)\)$/;
const UNIT_MS = { d: 86_400_000, h: 3_600_000, m: 60_000, s: 1000 };

export function loadFixture(name, now) {
  if (!cache.has(name)) cache.set(name, JSON.parse(readFileSync(new URL(`${name}.json`, DIR), "utf8")));
  return resolve(cache.get(name), now);
}

function resolve(value, now) {
  if (Array.isArray(value)) return value.map((v) => resolve(v, now));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, resolve(v, now)]));
  }
  if (typeof value !== "string") return value;
  const m = PLACEHOLDER.exec(value);
  if (!m) return value;
  const [, fmt, sign, spec] = m;
  let offset = 0;
  for (const [, n, u] of spec.matchAll(/(\d+)([dhms])/g)) offset += Number(n) * UNIT_MS[u];
  const t = new Date(now.getTime() + (sign === "-" ? -offset : offset));
  if (fmt === "epoch") return Math.floor(t.getTime() / 1000);
  const iso = t.toISOString();
  return fmt === "isoms" ? iso : iso.replace(/\.\d{3}Z$/, "Z");
}

// `at` (ISO string) pins the clock; MOCK_NOW does the same process-wide.
export function clock(at) {
  const pinned = at ?? process.env.MOCK_NOW;
  if (pinned) {
    const d = new Date(pinned);
    if (!Number.isNaN(d.getTime())) return d;
  }
  return new Date();
}
