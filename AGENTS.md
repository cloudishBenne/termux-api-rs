# AGENTS.md — termux-api-rs Engineering & Hillclimbing Guide

## Hard Invariants

- **Encapsulated Safety Boundary:** `termux-ipc`, `termux-api-rs`, and `xtask` enforce `unsafe_code = "forbid"` (Edition 2024, `clippy::pedantic -D warnings`). Low-level `aarch64-linux-android` `svc #0` syscalls and `/dev/binder` ioctls are strictly isolated inside `crates/termux-binder` (`unsafe_code = "deny"`, `undocumented_unsafe_blocks = "deny"`, `0` external crates, `0` C/NDK library dependencies).
- **Minimal Dependencies:** Avoid unnecessary crates; check `cargo xtask deps-check` after any change.
- **Public Repo Boundary:** Never commit private hostnames, IPs, tokens, or personal paths.
- **No Shell Interpolation:** Always pass arguments to `/system/bin/cmd` and fallback binaries via `argv`.
- **Fail-Closed Fallbacks:** Every native fast-path must fall back cleanly to `/data/data/com.termux/files/usr/bin/termux-*` (never `~/.local/bin`, to avoid recursive self-exec or bypassing user wrappers).
- **Mandatory Gates Before Every PR Merge:**
  1. `cargo xtask check`
  2. `cargo xtask android-clippy`
  3. `cargo xtask android-build` (verifies `ELF64 EM_AARCH64`)
  4. On-device parity + latency check via `cargo xtask deploy --ssh <host> --target android`
- **GitHub CLI Safety:** Always pass Markdown bodies with `--body-file - <<'EOF'` (single-quoted) so backticks never execute in Bash.

## Verified Upstream Termux Intent Reference (Live Android 16/17 Audit)

| Applet | Upstream Mechanism | Exact Intent / Extras | CLI / Stdin Notes |
| --- | --- | --- | --- |
| `termux-clipboard-get` | `TermuxApiReceiver` | `--es api_method Clipboard` | No args (`-h` usage); writes raw clipboard bytes to stdout. |
| `termux-clipboard-set` | `TermuxApiReceiver` | `--es api_method Clipboard --es api_version 2 --ez set true` | Text from args (`echo -n "$@"` -> space-joined, no trailing `
`) or raw `stdin` if 0 args. |
| `termux-wake-lock` | `TermuxService` | `cmd activity start-service --user <uid> -a com.termux.service_wake_lock com.termux/com.termux.app.TermuxService` | 0 args; exit 1 on extra args. |
| `termux-wake-unlock` | `TermuxService` | `cmd activity start-service --user <uid> -a com.termux.service_wake_unlock com.termux/com.termux.app.TermuxService` | 0 args; exit 1 on extra args. |
| `termux-open-url` | `VIEW` intent | `cmd activity start --user <uid> -a android.intent.action.VIEW -d <url> [component]` | 1 or 2 args; exit 1 otherwise. |
| `termux-tts-engines` | `TermuxApiReceiver` | `--es api_method TextToSpeech --es engine LIST_AVAILABLE` | 0 args; prints JSON array of engines to stdout. |
| `termux-tts-speak` | `TermuxApiReceiver` | `--es api_method TextToSpeech` + `-e` (`--es engine`), `-l` (`--es language`), `-n` (`--es region`), `-v` (`--es variant`), `-p` (`--ef pitch`), `-r` (`--ef rate`), `-s` (`--es stream`) | Args or `stdin` if 0 args. **Note:** Do not overwrite custom user wrappers in `~/.local/bin/termux-tts-speak` without explicit opt-in. |
| `termux-toast` | `TermuxApiReceiver` | `--es api_method Toast` + `-s` (`--ez short true`), `-c` (`--es text_color`), `-b` (`--es background`), `-g` (`--es gravity`) | Args take precedence over `stdin`; `stdin` has a 3s read timeout when no args; trims trailing newlines. |
| `termux-notification` | `TermuxApiReceiver` | `--es api_method Notification` (full GNU `getopt` flag set: `-c/--content`, `-t/--title`, `-i/--id`, `--group`, `--channel`, `--priority`, `--ongoing`, `--alert-once`, `--sound`, `--vibrate`, `--icon`, `--image-path`, `--led-*`, `--action`, `--on-delete`, `--button1..3*`, `--type`, `--media-*`) | Read full `/data/data/com.termux/files/usr/bin/termux-notification` before implementing to guarantee 100% extra-type parity (`--es`/`--ez`/`--ei`/`--ela`). |

## Hillclimbing Loop

For each applet or batch:
1. Measure stock `/data/data/com.termux/files/usr/bin/<applet>` median/p95 latency on-device.
2. Implement exact CLI flag parity + unit tests + native `/system/bin/cmd` IPC + stock fallback.
3. Run `cargo xtask check && cargo xtask android-clippy && cargo xtask deploy --ssh <host> --target android`.
4. Verify exact output/exit-code parity and benchmark native vs. stock on-device.
5. Update `docs/PERFORMANCE.md` and `CHANGELOG.md`, open PR, wait for green CI, squash-merge.

## Offene PRs zuerst (Pflicht-Einstieg vor neuer Arbeit)
- Vor neuen Änderungen immer zuerst offene Pull Requests prüfen (`gh pr list --state open`), relevante PRs lokal auschecken/pullen und gegen die Repo-Build-/Test-Gates sowie die Arbeitsregeln bewerten (inkl. Stitch-Loop-PRs).
- Gute PRs gezielt übernehmen bzw. Konflikte/Duplikate sauber auflösen, statt parallel gegen offene PRs zu entwickeln.
- Bei sicherheitsrelevanten oder heiklen PRs (Auth, Krypto, IPC, `unsafe`/FFI, Parser, Systemgrenzen) bei Bedarf unabhängig über `daybreak-sub` (bzw. `codex exec --cyber-access-program daybreak_blue -m gpt-6-sol`) reviewen lassen.
