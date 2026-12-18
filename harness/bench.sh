#!/usr/bin/env bash
# bench.sh <name> <start-cmd> <base-url> [pid-pattern]
#
# Per trial: start the server in its own session, cold start (ms to first /healthz 200), wait for the
# first background refresh (every provider has checkedAt, max 15 s), idle RSS after IDLE_SECONDS,
# oha N_LIMITS requests on /v1/limits and N_T3 on /v1/t3/quota at concurrency C, peak RSS (VmHWM)
# and RSS after load, then kill the whole session. RSS = sum over the server and its descendants
# (every process in the session, or those matching [pid-pattern] plus their descendants).
# Writes bench-results/<name>.json (all trials + median) and prints one summary line.
#
# Providers default to the kit mock (started here if not already up on MOCK_PORT) with mock-ok
# tokens and the fake agy. Any *_BASE_URL / *_TOKEN / GEMINI_AGY_BIN already in the env wins.
# Knobs: TRIALS=3 IDLE_SECONDS=10 N_LIMITS=5000 N_T3=2000 C=10 OHA=<path> USAGE_API_TOKEN.
set -euo pipefail

if [[ $# -lt 3 ]]; then
  echo "usage: $0 <name> <start-cmd> <base-url> [pid-pattern]" >&2
  exit 2
fi
NAME=$1 CMD=$2 BASE=${3%/} PATTERN=${4:-}
KIT=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$KIT/.." && pwd)
TRIALS=${TRIALS:-3} IDLE_SECONDS=${IDLE_SECONDS:-10} N_LIMITS=${N_LIMITS:-5000} N_T3=${N_T3:-2000} C=${C:-10}
MOCK_PORT=${MOCK_PORT:-4110}
# Isolate local paths from the runner's real home directories, like CI does.
WORKDIR=$(mktemp -d)
export HOME="$WORKDIR/home"
export T3CODE_HOME="$WORKDIR/t3"
mkdir -p "$HOME" "$T3CODE_HOME"
OUT_DIR=$KIT/bench-results
mkdir -p "$OUT_DIR/logs"

OHA=${OHA:-$(command -v oha || true)}
[[ -z $OHA && -x $ROOT/.scratch/baselines/tools/oha ]] && OHA=$ROOT/.scratch/baselines/tools/oha
[[ -x ${OHA:-} ]] || { echo "oha not found (PATH or .scratch/baselines/tools/oha); set OHA=" >&2; exit 2; }
for tool in curl jq node setsid; do command -v $tool >/dev/null || { echo "$tool missing" >&2; exit 2; }; done

MOCK=http://127.0.0.1:$MOCK_PORT
export CLAUDE_BASE_URL=${CLAUDE_BASE_URL:-$MOCK} CODEX_BASE_URL=${CODEX_BASE_URL:-$MOCK}
export GEMINI_BASE_URL=${GEMINI_BASE_URL:-$MOCK} OPENCODE_BASE_URL=${OPENCODE_BASE_URL:-$MOCK}
export CLAUDE_TOKEN=${CLAUDE_TOKEN:-mock-ok} CODEX_TOKEN=${CODEX_TOKEN:-mock-ok}
export GEMINI_TOKEN=${GEMINI_TOKEN:-mock-ok} OPENCODE_TOKEN=${OPENCODE_TOKEN:-mock-ok}
export GEMINI_AGY_BIN=${GEMINI_AGY_BIN:-$KIT/mock/agy}
hostport=${BASE#*://}; hostport=${hostport%%/*}
export USAGE_API_ADDR=${USAGE_API_ADDR:-$hostport}

AUTH=()
[[ -n ${USAGE_API_TOKEN:-} ]] && AUTH=(-H "Authorization: Bearer $USAGE_API_TOKEN")

MOCK_PID=
SID=
cleanup() {
  [[ -n $SID ]] && kill_session "$SID"
  [[ -n $MOCK_PID ]] && kill "$MOCK_PID" 2>/dev/null && wait "$MOCK_PID" 2>/dev/null
  [[ -n ${WORKDIR:-} ]] && rm -rf "$WORKDIR"
  true
}
trap cleanup EXIT

if ! curl -fsS -o /dev/null --max-time 1 "$MOCK/__mock/health" 2>/dev/null; then
  MOCK_PORT=$MOCK_PORT MOCK_QUIET=1 node "$KIT/mock/server.mjs" >"$OUT_DIR/logs/mock.log" 2>&1 &
  MOCK_PID=$!
  curl -fsS -o /dev/null --retry 30 --retry-delay 0 --retry-connrefused --max-time 1 "$MOCK/__mock/health" 2>/dev/null \
    || { echo "mock failed to start" >&2; exit 1; }
fi

now_ns() { date +%s%N; }
ms_since() { echo $(( ($(now_ns) - $1) / 1000000 )); }

# The processes to measure: the whole session, or [pattern] matches in it plus their descendants.
measured_pids() {
  local sid=$1
  if [[ -z $PATTERN ]]; then
    ps -o pid= -s "$sid" 2>/dev/null || true
    return
  fi
  local queue frontier p
  queue=$(pgrep -s "$sid" -f "$PATTERN" || true)
  frontier=$queue
  while [[ -n $frontier ]]; do
    local next=""
    for p in $frontier; do next+=" $(pgrep -P "$p" || true)"; done
    frontier=$(echo $next)
    queue+=" $frontier"
  done
  echo $queue | tr ' ' '\n' | sort -u
}

# Sum a /proc/<pid>/status field (VmRSS or VmHWM, kB) over the measured processes.
sum_kb() {
  local field=$1 sid=$2 total=0 v p
  for p in $(measured_pids "$sid"); do
    v=$(awk -v f="$field:" '$1==f {print $2}' "/proc/$p/status" 2>/dev/null || true)
    total=$(( total + ${v:-0} ))
  done
  echo $total
}

kill_session() {
  local sid=$1 i
  pkill -TERM -s "$sid" 2>/dev/null || true
  for i in $(seq 30); do pgrep -s "$sid" >/dev/null || break; sleep 0.1; done
  pkill -KILL -s "$sid" 2>/dev/null || true
  SID=
}

run_oha() { # path n -> JSON {p50Ms,p99Ms,rps,non2xx,errors}
  "$OHA" -n "$2" -c "$C" --no-tui --output-format json "${AUTH[@]}" "$BASE$1" | jq -c '{
      p50Ms: (.latencyPercentiles.p50 * 1000), p99Ms: (.latencyPercentiles.p99 * 1000),
      rps: .summary.requestsPerSec,
      non2xx: ([.statusCodeDistribution | to_entries[] | select(.key | startswith("2") | not) | .value] | add // 0),
      errors: ([.errorDistribution[]] | add // 0)}'
}

trial() {
  local n=$1 log="$OUT_DIR/logs/$NAME-$n.log" t0 cold refresh_ms all_checked=false
  if curl -s -o /dev/null --max-time 1 "$BASE/healthz"; then
    echo "something already listens on $BASE; stop it first" >&2
    exit 1
  fi
  t0=$(now_ns)
  setsid bash -c "exec $CMD" >"$log" 2>&1 &
  SID=$!
  until [[ $(curl -s -o /dev/null -w '%{http_code}' --max-time 0.5 "$BASE/healthz" || true) == 200 ]]; do
    kill -0 "$SID" 2>/dev/null || { echo "server exited; see $log" >&2; exit 1; }
    (( $(ms_since "$t0") > 30000 )) && { echo "no /healthz 200 within 30 s; see $log" >&2; exit 1; }
    sleep 0.005
  done
  cold=$(ms_since "$t0")

  while (( $(ms_since "$t0") < 15000 )); do
    if curl -s --max-time 2 "${AUTH[@]}" "$BASE/v1/limits" | jq -e '(.providers | length) > 0 and all(.providers[]; .checkedAt != null)' >/dev/null 2>&1; then
      all_checked=true
      break
    fi
    sleep 0.1
  done
  refresh_ms=$(ms_since "$t0")

  sleep "$IDLE_SECONDS"
  local idle_rss idle_hwm limits t3 after_rss peak_hwm nprocs
  idle_rss=$(sum_kb VmRSS "$SID")
  idle_hwm=$(sum_kb VmHWM "$SID")
  nprocs=$(measured_pids "$SID" | wc -w)
  limits=$(run_oha /v1/limits "$N_LIMITS")
  t3=$(run_oha /v1/t3/quota "$N_T3")
  after_rss=$(sum_kb VmRSS "$SID")
  peak_hwm=$(sum_kb VmHWM "$SID")
  kill_session "$SID"

  jq -nc --argjson cold "$cold" --argjson refresh "$refresh_ms" --argjson checked "$all_checked" \
    --argjson idle "$idle_rss" --argjson idleHwm "$idle_hwm" --argjson after "$after_rss" --argjson peak "$peak_hwm" \
    --argjson procs "$nprocs" --argjson limits "$limits" --argjson t3 "$t3" \
    '{coldStartMs: $cold, firstRefreshMs: $refresh, firstRefreshComplete: $checked, processes: $procs,
      idleRssKb: $idle, idleHwmKb: $idleHwm, peakRssKb: $peak, rssAfterLoadKb: $after, limits: $limits, t3: $t3}' >>"$TRIALS_FILE"
}

# trial runs in this shell (not $(...)) so the EXIT trap can kill a server a failed trial leaves behind.
TRIALS_FILE=$(mktemp)
for n in $(seq "$TRIALS"); do
  trial "$n"
  echo "trial $n/$TRIALS: $(tail -n1 "$TRIALS_FILE" | jq -c '{coldStartMs, idleRssKb, peakRssKb, limitsRps: .limits.rps}')" >&2
done

out="$OUT_DIR/$NAME.json"
jq -s --arg name "$NAME" --arg cmd "$CMD" --arg base "$BASE" --arg pattern "$PATTERN" \
  --argjson nl "$N_LIMITS" --argjson nt "$N_T3" --argjson c "$C" --arg at "$(date -u +%FT%TZ)" '
  def median: sort | if length % 2 == 1 then .[length / 2 | floor] else (.[length / 2 - 1] + .[length / 2]) / 2 end;
  def med(f): [.[] | f] | median;
  {name: $name, startCmd: $cmd, baseUrl: $base, pidPattern: (if $pattern == "" then null else $pattern end), measuredAt: $at,
   config: {limitsRequests: $nl, t3Requests: $nt, concurrency: $c, trials: length},
   median: {
     coldStartMs: med(.coldStartMs), firstRefreshMs: med(.firstRefreshMs), idleRssKb: med(.idleRssKb),
     peakRssKb: med(.peakRssKb), rssAfterLoadKb: med(.rssAfterLoadKb),
     limits: {p50Ms: med(.limits.p50Ms), p99Ms: med(.limits.p99Ms), rps: med(.limits.rps)},
     t3: {p50Ms: med(.t3.p50Ms), p99Ms: med(.t3.p99Ms), rps: med(.t3.rps)}},
   allRefreshed: all(.[]; .firstRefreshComplete), non2xx: ([.[] | .limits.non2xx + .t3.non2xx + .limits.errors + .t3.errors] | add),
   trials: .}' "$TRIALS_FILE" >"$out"
rm -f "$TRIALS_FILE"

jq -r '.median as $m | "\(.name): cold \($m.coldStartMs) ms | idle RSS \($m.idleRssKb / 1024 * 10 | round / 10) MB | peak \($m.peakRssKb / 1024 * 10 | round / 10) MB | after load \($m.rssAfterLoadKb / 1024 * 10 | round / 10) MB | /v1/limits p50 \($m.limits.p50Ms * 1000 | round / 1000) ms p99 \($m.limits.p99Ms * 1000 | round / 1000) ms \($m.limits.rps | round) rps | /v1/t3/quota p50 \($m.t3.p50Ms * 1000 | round / 1000) ms p99 \($m.t3.p99Ms * 1000 | round / 1000) ms \($m.t3.rps | round) rps | non-2xx \(.non2xx)\(if .allRefreshed then "" else " | FIRST REFRESH INCOMPLETE" end) (median of \(.config.trials); \(input_filename))"' "$out"
