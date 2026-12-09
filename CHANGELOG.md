# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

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
