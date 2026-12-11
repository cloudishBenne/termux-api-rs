#!/usr/bin/env bash
# Reproducible zero-external-dep CLI & zero-fork Bash builtin latency benchmark
# for termux-api-rs (computes min, median, p95, max, mean in microseconds).

set -euo pipefail

RUNS=25
WARMUP=3
SUITE="cli"
BINARY="${HOME:-}/.local/bin/termux-api-rs"
BUILTIN_SO="${HOME:-}/.local/lib/libtermux_api_bash.so"
ALLOW_MUTATE=0
COMPARE_STOCK=0
STOCK_DIR="/data/data/com.termux/files/usr/bin"

usage() {
    cat <<'EOF'
Usage: bench.sh [OPTIONS]

Zero-dependency latency benchmark harness for termux-api-rs CLI & Bash builtins.

Options:
  --suite cli|builtin|all   Benchmark suite to run (default: cli)
  --runs N                  Measured iterations per benchmark (default: 25)
  --warmup N                Warmup iterations per benchmark (default: 3)
  --binary PATH             Path to termux-api-rs binary (default: ~/.local/bin/termux-api-rs)
  --builtin PATH            Path to libtermux_api_bash.so (default: ~/.local/lib/libtermux_api_bash.so)
  --allow-mutate            Also benchmark mutating ops (clipboard-set, wake-lock/unlock)
  --compare-stock           Also measure stock /data/data/com.termux/files/usr/bin/termux-*
  -h, --help                Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --suite)
            SUITE="$2"; shift 2 ;;
        --runs)
            RUNS="$2"; shift 2 ;;
        --warmup)
            WARMUP="$2"; shift 2 ;;
        --binary)
            BINARY="$2"; shift 2 ;;
        --builtin)
            BUILTIN_SO="$2"; shift 2 ;;
        --allow-mutate)
            ALLOW_MUTATE=1; shift ;;
        --compare-stock)
            COMPARE_STOCK=1; shift ;;
        -h|--help)
            usage; exit 0 ;;
        *)
            printf 'bench.sh: unknown option: %s\n' "$1" >&2
            usage >&2
            exit 2 ;;
    esac
done

summarize_us() {
    local label="$1"
    local mode="$2"
    LC_ALL=C awk -v label="$label" -v mode="$mode" '
        function fmt(us) {
            if (us < 1000) return sprintf("%d us", us)
            return sprintf("%.2f ms", us / 1000.0)
        }
        { a[++n] = $1 + 0; sum += $1 + 0 }
        END {
            if (n == 0) {
                printf "%-28s %-7s %4d %10s %10s %10s %10s\n", label, mode, 0, "-", "-", "-", "-"
                exit 0
            }
            for (i = 1; i <= n; i++) {
                for (j = i + 1; j <= n; j++) {
                    if (a[j] < a[i]) { t = a[i]; a[i] = a[j]; a[j] = t }
                }
            }
            min_v = a[1]
            max_v = a[n]
            if (n % 2 == 1) med_v = a[int(n / 2) + 1]
            else med_v = int((a[n / 2] + a[n / 2 + 1]) / 2)
            p95_i = int((n * 95 + 99) / 100)
            if (p95_i < 1) p95_i = 1
            if (p95_i > n) p95_i = n
            p95_v = a[p95_i]
            printf "%-28s %-7s %4d %10s %10s %10s %10s\n", \
                label, mode, n, fmt(min_v), fmt(med_v), fmt(p95_v), fmt(max_v)
        }
    '
}

now_us() {
    if [ -n "${EPOCHREALTIME:-}" ]; then
        LC_ALL=C awk -v t="$EPOCHREALTIME" 'BEGIN {
            gsub(/,/, ".", t)
            split(t, p, ".")
            printf "%.0f\n", (p[1] * 1000000) + (substr(p[2] "000000", 1, 6) + 0)
        }'
    else
        date +%s%N | awk '{ printf "%.0f\n", $1 / 1000 }'
    fi
}

bench_cli_cmd() {
    local label="$1"
    shift
    local i t0 t1
    for ((i = 0; i < WARMUP; i++)); do
        "$@" >/dev/null 2>&1 || return 1
    done
    {
        for ((i = 0; i < RUNS; i++)); do
            t0="$(now_us)"
            "$@" >/dev/null 2>&1
            t1="$(now_us)"
            printf '%d\n' "$((t1 - t0))"
        done
    } | summarize_us "$label" "cli"
}

bench_builtin_cmd() {
    local label="$1"
    local expr="$2"
    local i t0 t1
    for ((i = 0; i < WARMUP; i++)); do
        eval "$expr" >/dev/null 2>&1 || return 1
    done
    {
        for ((i = 0; i < RUNS; i++)); do
            t0="$(now_us)"
            eval "$expr" >/dev/null 2>&1
            t1="$(now_us)"
            printf '%d\n' "$((t1 - t0))"
        done
    } | summarize_us "$label" "builtin"
}

printf '%-28s %-7s %4s %10s %10s %10s %10s\n' "benchmark" "mode" "n" "min" "median" "p95" "max"

if [ "$SUITE" = "cli" ] || [ "$SUITE" = "all" ]; then
    [ -x "$BINARY" ] || { printf 'bench.sh: binary not executable: %s\n' "$BINARY" >&2; exit 1; }
    bench_cli_cmd "termux-api-rs --version" "$BINARY" --version
    bench_cli_cmd "termux-api-rs --list" "$BINARY" --list
    if [ -e /dev/binder ]; then
        bench_cli_cmd "doctor --status" "$BINARY" doctor --status --no-color || true
        bench_cli_cmd "termux-clipboard-get" "$BINARY" termux-clipboard-get || true
        if [ "$ALLOW_MUTATE" -eq 1 ]; then
            bench_cli_cmd "termux-clipboard-set" "$BINARY" termux-clipboard-set "bench-sample" || true
            bench_cli_cmd "termux-wake-lock" "$BINARY" termux-wake-lock || true
            bench_cli_cmd "termux-wake-unlock" "$BINARY" termux-wake-unlock || true
        fi
    fi
    if [ "$COMPARE_STOCK" -eq 1 ] && [ -x "${STOCK_DIR}/termux-clipboard-get" ]; then
        bench_cli_cmd "stock clipboard-get" "${STOCK_DIR}/termux-clipboard-get" || true
    fi
fi

if [ "$SUITE" = "builtin" ] || [ "$SUITE" = "all" ]; then
    [ -f "$BUILTIN_SO" ] || { printf 'bench.sh: builtin .so not found: %s\n' "$BUILTIN_SO" >&2; exit 1; }
    enable -f "$BUILTIN_SO" termux-clipboard-get termux-clipboard-set termux-wake-lock termux-wake-unlock
    bench_builtin_cmd "termux-clipboard-get" "termux-clipboard-get" || true
    if [ "$ALLOW_MUTATE" -eq 1 ]; then
        bench_builtin_cmd "termux-clipboard-set" "termux-clipboard-set bench-sample" || true
        bench_builtin_cmd "wake-lock + wake-unlock" "termux-wake-lock && termux-wake-unlock" || true
    fi
fi
