# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Zero-NDK static `aarch64-unknown-linux-musl` Android build pipeline in `xtask` via `rust-lld` (`0 PT_INTERP`, `16 KiB` ELF page alignment, fail-closed static header check), bypassing `/system/bin/linker64` and Termux `LD_PRELOAD` to cut cold CLI `termux-wake-unlock` to **1.50 ms** median (**236.8x** vs. stock) and `termux-clipboard-get` to **7.94 ms**.
- 1-`ioctl` deferred `BC_FREE_BUFFER` piggybacking, 512-byte inline stack `ParcelBuf` with ASCII single-pass `String16` encoding, reusable non-blocking diagnostic pipe, zero-alloc `shell_activity_strs`, and read-applet `socket_input` skip.

- `crates/termux-binder`: Zero-dependency pure-Rust Android `/dev/binder` client and Linux `aarch64` `svc #0` syscall layer (`0` external crates in `Cargo.lock`, `0` `libc` crate, `0` `libbinder_ndk.so`), achieving 12-29 us native Android system-service `PING_TRANSACTION` RTT, sub-millisecond warm `shell_activity` execution, and fail-closed non-blocking pipe error classification.
- 3-tier fail-closed IPC transport in `termux-ipc` (`/dev/binder` + `ppoll(2)` abstract sockets -> `/system/bin/cmd` -> stock Termux scripts, with `TERMUX_API_RS_DISABLE_BINDER=1` override and zero-clone scoped concurrent `stdin` socket feeding).
- Standalone `binder_microbench` example benchmarking `activity`, `power`, `clipboard`, `audio`, `display`, and `SurfaceFlinger` directly over `/dev/binder`.

- Initial pure-Rust workspace (`termux-ipc`, `termux-api-rs` multi-call CLI, `xtask` Android NDK
  build/clippy/deploy/deps-check automation).
- Phase 1 baseline applets: `termux-clipboard-get`, `termux-clipboard-set`, `termux-wake-lock`,
  `termux-wake-unlock`, `termux-open-url`.
- Zero-polling kernel-blocking IPC in `termux-ipc` (main-thread `accept(2)` / `waitpid(2)` with condvar deadline watchdog and optional post-EOF early exit for oneshot CLIs).
- Opt-in sub-millisecond in-process phase profiler via `TERMUX_API_RS_PROFILE=1`.
- Android 16/17 `start-service` -> `start-foreground-service` resilience fallback in `termux-ipc::start_service`.
- Tuned release profile (`opt-level = "z"`, fat LTO, `codegen-units = 1`, `panic = "abort"`, `strip = true`), shrinking the AArch64 binary from 635 KB to 356 KB.
- Fail-closed `xtask check` guard blocking copy-paste Markdown-link artifacts in `.toml`, `.rs`, and `.svg` files.
- Verified on-device benchmarks and phase profiles in `docs/PERFORMANCE.md` (12.6-16.0 ms median, 21-28x faster than stock).

### Fixed

- Exact POSIX `getopts :h` parity in `termux-clipboard-get` and `termux-clipboard-set` (handles `--`, `-h`, and illegal options identically to upstream scripts).
- Preserved buffered `stdin` when `termux-clipboard-set` falls back to the stock Termux script.
- Repaired corrupted `repository` URL in root `Cargo.toml`.
