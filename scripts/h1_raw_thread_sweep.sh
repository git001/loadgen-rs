#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage:
  scripts/h1_raw_thread_sweep.sh --url <URL> [options] [-- <extra loadgen args>]

Runs HTTP/1.1 raw benchmark across thread counts.

Defaults:
  --image loadgen-rs
  --duration 30s
  --clients 512
  --threads-list 8,16
  --method GET
  --metrics-sample 1
  --repeats 3
  --network host
  --insecure (enabled)
EOF
}

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "Missing required command: $1" >&2
    exit 1
  fi
}

IMAGE="loadgen-rs"
URL=""
DURATION="30s"
CLIENTS=512
THREADS_LIST="8,16"
METHOD="GET"
METRICS_SAMPLE=1
REPEATS=3
NETWORK="host"
INSECURE=1
EXTRA_ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --url) URL="$2"; shift 2 ;;
    --image) IMAGE="$2"; shift 2 ;;
    --duration) DURATION="$2"; shift 2 ;;
    -c|--clients) CLIENTS="$2"; shift 2 ;;
    --threads-list) THREADS_LIST="$2"; shift 2 ;;
    --method) METHOD="$2"; shift 2 ;;
    --metrics-sample) METRICS_SAMPLE="$2"; shift 2 ;;
    --repeats) REPEATS="$2"; shift 2 ;;
    --network) NETWORK="$2"; shift 2 ;;
    --insecure) INSECURE=1; shift ;;
    --no-insecure) INSECURE=0; shift ;;
    --help|-h) usage; exit 0 ;;
    --) shift; EXTRA_ARGS=("$@"); break ;;
    *) echo "Unknown argument: $1" >&2; usage; exit 1 ;;
  esac
done

if [[ -z "$URL" ]]; then
  echo "--url is required" >&2
  usage
  exit 1
fi

require_cmd podman
require_cmd jq

tmp_json="$(mktemp)"
trap 'rm -f "$tmp_json"' EXIT

IFS=',' read -r -a THREADS_VALUES <<<"$THREADS_LIST"

for threads in "${THREADS_VALUES[@]}"; do
  threads="$(echo "$threads" | xargs)"
  for ((i = 1; i <= REPEATS; i++)); do
    echo
    echo "=== raw threads=${threads} run ${i}/${REPEATS} ==="
    out_file="$(mktemp)"
    cmd=(
      podman run --rm --network "$NETWORK"
      "$IMAGE"
      --no-human
      --h1
      --duration "$DURATION"
      --method "$METHOD"
      -c "$CLIENTS"
      -t "$threads"
      --metrics-sample "$METRICS_SAMPLE"
    )
    if [[ "$INSECURE" -eq 1 ]]; then
      cmd+=(--insecure)
    fi
    if [[ ${#EXTRA_ARGS[@]} -gt 0 ]]; then
      cmd+=("${EXTRA_ARGS[@]}")
    fi
    cmd+=("$URL")
    "${cmd[@]}" 2>&1 | tee "$out_file"
    json_line="$(grep -E '^\{.*\}$' "$out_file" | tail -n1 || true)"
    rm -f "$out_file"
    if [[ -z "$json_line" ]]; then
      echo "Could not find JSON result line (threads=${threads}, round=${i})" >&2
      exit 1
    fi
    jq -c --argjson threads "$threads" --argjson round "$i" \
      '. + {threads_actual: $threads, round: $round}' <<<"$json_line" >>"$tmp_json"
  done
done

echo
echo "=== Per-run summary ==="
jq -rs '
  ["threads","round","rps","mbps_in","latency_p50_us","latency_p90_us","latency_p99_us","ttfb_p50_us","elapsed_s","err_total","retried","clamped"],
  (.[] | [
    (.threads_actual|tostring),
    (.round|tostring),
    (.rps|tostring),
    (.mbps_in|tostring),
    (.latency_p50_us|tostring),
    (.latency_p90_us|tostring),
    (.latency_p99_us|tostring),
    (.ttfb_p50_us|tostring),
    (.elapsed_s|tostring),
    (.err_total|tostring),
    ((.refused_retries // 0)|tostring),
    ((.hist_clamped // 0)|tostring)
  ]) | @tsv
' "$tmp_json" | column -t -s $'\t'

echo
echo "=== Thread averages ==="
jq -rs '
  group_by(.threads_actual)
  | map({
      threads: .[0].threads_actual,
      runs: length,
      rps_avg: (map(.rps) | add / length),
      rps_min: (map(.rps) | min),
      rps_max: (map(.rps) | max),
      mbps_in_avg: (map(.mbps_in) | add / length),
      latency_p50_avg: (map(.latency_p50_us) | add / length),
      latency_p90_avg: (map(.latency_p90_us) | add / length),
      latency_p99_avg: (map(.latency_p99_us) | add / length),
      ttfb_p50_avg: (map(.ttfb_p50_us) | add / length),
      elapsed_avg: (map(.elapsed_s) | add / length),
      err_sum: (map(.err_total) | add),
      retried_sum: (map(.refused_retries // 0) | add),
      clamped_sum: (map(.hist_clamped // 0) | add)
    })
  | sort_by(.threads)
  | (["threads","runs","rps_avg","rps_min","rps_max","mbps_in_avg","lat_p50_avg_us","lat_p90_avg_us","lat_p99_avg_us","ttfb_p50_avg_us","elapsed_avg_s","err_sum","retried_sum","clamped_sum"]),
    (.[] | [
      (.threads|tostring),
      (.runs|tostring),
      (.rps_avg|tostring),
      (.rps_min|tostring),
      (.rps_max|tostring),
      (.mbps_in_avg|tostring),
      (.latency_p50_avg|tostring),
      (.latency_p90_avg|tostring),
      (.latency_p99_avg|tostring),
      (.ttfb_p50_avg|tostring),
      (.elapsed_avg|tostring),
      (.err_sum|tostring),
      (.retried_sum|tostring),
      (.clamped_sum|tostring)
    ]) | @tsv
' "$tmp_json" | column -t -s $'\t'
