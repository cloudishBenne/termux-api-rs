# termux-api-rs

A zero-bloat, pure-Rust multi-call drop-in replacement and zero-fork shell builtin suite for
Android **Termux:API** tools.

Stock `termux-*` commands shell out through `$PREFIX/bin/am`, booting an ART JVM on every single
invocation (~330–355 ms per call). `termux-api-rs` speaks directly to Android's `/dev/binder`
kernel driver via inline `aarch64` `svc #0` syscalls (`IClipboard`, `IPowerManager`,
`IActivityManager`) with automatic fail-closed fallback to `/system/bin/cmd` and stock Termux
scripts:

- **Zero-fork Bash 5 loadable builtins (`libtermux_api_bash.so`):** **116 us** `clipboard-get`
  (**2,826x** vs. stock), **423 us** `wake-lock` + `wake-unlock` pair (**1,672x**), **734 us**
  `clipboard-set` (**464x**).
- **Cold static `musl` CLI (`termux-api-rs`, `0 PT_INTERP`):** **1.50 ms** median `wake-unlock`
  (**236.8x** vs. stock), **3.84 ms** `wake-lock` (**91.7x**), **7.94 ms** `clipboard-get`
  (**41.3x**).
- **Read-only OS-update drift guard:** `termux-api-rs doctor [--status | --json]` probes Binder,
  `IClipboard`, and `IPowerManager` in ~1.7 ms of Binder traffic (**7.61 ms** cold CLI median) and
  tracks `ro.build.fingerprint` across Android/One UI updates.

See [`docs/PERFORMANCE.md`](docs/PERFORMANCE.md) for the full on-device benchmark suite.

## Architecture

- **`crates/termux-binder`:** Zero-dependency pure-Rust `/dev/binder` client (`aarch64` `svc #0`,
  1-`ioctl` deferred `BC_FREE_BUFFER`, 512-byte stack `ParcelBuf`, direct `IClipboard` +
  `IPowerManager` AIDL parcels, fork-safe `SYS_GETPID` session guard against `VM_DONTCOPY`).
- **`crates/termux-ipc`:** Pure-Rust 3-tier fail-closed IPC layer (`#![forbid(unsafe_code)]`,
  direct `/dev/binder` -> `/system/bin/cmd` -> stock scripts, CSPRNG abstract Unix sockets,
  `ppoll(2)` deadlines).
- **`crates/termux-api-rs`:** Single static `musl` multi-call binary (`argv[0]` symlink or
  subcommand dispatch plus `doctor [--status | --json]`).
- **`crates/termux-bash-builtin`:** Native `aarch64-linux-android` `cdylib` (`libtermux_api_bash.so`,
  16 KiB aligned) exporting zero-fork Bash 5 builtins (`enable -f`).
- **`xtask`:** Compiled local gates (`check`, `android-clippy`, `android-build`,
  `android-bash-builtin`, atomic SHA256 `deploy` / `deploy-bash`, `deps-check`).

## Quick development loop

```bash
cargo xtask check
cargo xtask android-clippy
cargo xtask android-build
cargo xtask android-bash-builtin
cargo xtask deploy --ssh <termux-host> --target android
cargo xtask deploy-bash --ssh <termux-host>
```

Load the zero-fork builtins inside Termux Bash:

```bash
enable -f ~/.local/lib/libtermux_api_bash.so \
  termux-clipboard-get termux-clipboard-set termux-wake-lock termux-wake-unlock
```

See [`AGENTS.md`](AGENTS.md) for verified upstream Termux intent specifications and the
parity/latency hillclimbing workflow.
