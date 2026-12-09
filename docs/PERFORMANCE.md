# Performance Benchmarks — `termux-api-rs`

All measurements were collected on-device in Termux on Android 17 (SDK 37, `aarch64`, `u:r:untrusted_app_27`) using a zero-eval Python `subprocess.run` wall-clock harness (`time.perf_counter()`), comparing upstream `/data/data/com.termux/files/usr/bin/termux-*` against the native stripped `termux-api-rs` binary (`356 KB`, `opt-level = "z"`, fat LTO, `codegen-units = 1`, `panic = "abort"`, `#![forbid(unsafe_code)]`).

## End-to-End Subprocess Latency (Wall Clock)

| Command | Stock Median | Stock p95 | Native Median | Native Min | Native p95 | Speedup (Median) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `termux-clipboard-get` | 327.81 ms | 351.05 ms | **14.51 ms** | 11.45 ms | 17.59 ms | **22.6x** |
| `termux-clipboard-set` (args) | 340.43 ms | 347.16 ms | **15.96 ms** | 14.76 ms | 20.68 ms | **21.3x** |
| `termux-clipboard-set` (stdin) | 346.25 ms | 348.25 ms | **15.07 ms** | 13.85 ms | 18.29 ms | **23.0x** |
| `termux-wake-lock` | 352.20 ms | 353.60 ms | **12.67 ms** | 11.31 ms | 16.40 ms | **27.8x** |
| `termux-wake-unlock` | 355.20 ms | 355.20 ms | **12.61 ms** | 10.98 ms | 15.58 ms | **28.2x** |

*Sample sizes: `n = 7` for stock (ART JVM cold start), `n = 25` for native (`0` failures across all runs; `10/10` rapid-fire UTF-8/emoji set/get parity).*

## System Floors & Optimization Trajectory

| Reference / Stage | Binary Size | `clipboard-get` Median | `wake-lock` Median | Key Change |
| --- | ---: | ---: | ---: | --- |
| Floor: `/system/bin/true` | — | 6.49 ms | — | Android Bionic + SELinux process spawn floor |
| Floor: `termux-api-rs --version` | 356 KB | 5.42 ms | — | Minimal Rust binary startup (faster than `/system/bin/true`) |
| Floor: `/system/bin/cmd activity start-service` | — | — | 8.02 ms | Bare Android Binder shell-command floor |
| Baseline (`main`, unoptimized release + backoff polling) | 635 KB | 22.57 ms | 24.20 ms | `1 -> 2 -> 4 -> 8 ms` `thread::sleep` backoff tax (~15.3 ms per wait) |
| Wave 1 (zero-polling kernel blocking + LTO/strip/abort) | 378–407 KB | 19.60–20.76 ms | 16.53 ms | Eliminated sleep backoff via blocking `accept(2)` / `waitpid(2)` |
| **Wave 2 (main-thread accept + post-EOF early exit + `-z`)** | **356 KB** | **14.51 ms** | **12.67 ms** | Removed channel/thread hop and ~1.5 ms post-EOF `cmd` teardown wait |

## Sub-Millisecond In-Process Phase Breakdown (`TERMUX_API_RS_PROFILE=1`)

Measured inside `termux-ipc` (excluding outer process spawn):

- **`termux-clipboard-get` (`10.78–12.71 ms` total in-process):**
  - CSPRNG + 2× abstract Unix socket `bind`: **23–31 µs**
  - `/system/bin/cmd` `spawn`: **1.69–2.15 ms**
  - `out_accept` (Binder → `ActivityManagerService` → `TermuxApiReceiver`): **8.88–10.63 ms**
  - `out_eof` (socket read): **92–231 µs**
  - Timer join / cleanup (`wait_for_cmd_exit = false`): **66–89 µs**
- **`termux-clipboard-set` (`10.98–13.33 ms` total in-process):**
  - `bind`: **22–35 µs**, `spawn`: **1.36–2.31 ms**, `out_accept`: **7.41–10.27 ms**, `out_eof`: **0.86–2.05 ms**, `reap`: **86–135 µs**
- **`termux-wake-lock` / `termux-wake-unlock` (`9.32–11.53 ms` total in-process):**
  - `spawn`: **1.46–2.11 ms**, `wait`: **7.77–9.64 ms**

## Android 17 `start-service` vs. `start-foreground-service` Audit

On Android 17 (SDK 37):
- `/system/bin/cmd activity start-service`: `rc = 0`, median **8.02–9.46 ms**
- `/system/bin/cmd activity start-foreground-service`: `rc = 0`, median **9.17 ms**

`termux-ipc::start_service` calls `start-service` first (matching upstream `am startservice`), retries with `start-foreground-service` if `cmd` exits non-zero (for strict background-execution limits), and falls back to stock `$PREFIX/bin/termux-wake-*` only if both fail.

## Architectural Floor Notes

- `com.termux.api` does not expose a persistent listening Unix socket; every invocation must traverse Android Binder (`TermuxApiReceiver`).
- Within `#![forbid(unsafe_code)]`, `/system/bin/cmd` (~8–10 ms) is the hard OS transport floor. Breaking below ~10 ms would require direct `unsafe` Binder `ioctl`/`mmap` (`IBinder::SHELL_COMMAND_TRANSACTION`) against `/dev/binder` or `libbinder_ndk.so`, which is intentionally outside the pure-safe core.
- Long-lived Rust consumers (such as `skiff`/`clasp`) linking `termux-ipc` directly avoid the ~3–4 ms CLI spawn entirely and run at the ~10.8 ms in-process IPC latency.
