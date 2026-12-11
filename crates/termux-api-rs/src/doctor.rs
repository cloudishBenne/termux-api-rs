use std::env;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Instant;

use termux_binder::{
    AudioProbe, BinderClient, BinderError, DisplayProbe, ServiceHandle, VibratorProbe,
};

const DOCTOR_WAKE_TAG: &str = "termux-api-rs:doctor";
const DEFAULT_PORTRAIT_WIDTH: usize = 44;
const MIN_WRAP_WIDTH: usize = 24;

#[derive(Debug, Clone, Copy)]
struct ServiceSpec {
    probe_name: &'static str,
    service_name: &'static str,
    expected_iface: &'static str,
}

const CORE_SERVICES: &[ServiceSpec] = &[
    ServiceSpec {
        probe_name: "service_activity",
        service_name: "activity",
        expected_iface: "android.app.IActivityManager",
    },
    ServiceSpec {
        probe_name: "service_clipboard",
        service_name: "clipboard",
        expected_iface: "android.content.IClipboard",
    },
    ServiceSpec {
        probe_name: "service_power",
        service_name: "power",
        expected_iface: "android.os.IPowerManager",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorMode {
    Full,
    Status,
    Json,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DoctorOptions {
    pub mode: DoctorMode,
    pub no_color: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermCaps {
    pub color: bool,
    pub ascii: bool,
    pub width: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeState {
    Ok,
    Drift,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub name: &'static str,
    pub state: ProbeState,
    pub elapsed_us: u64,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StampStatus {
    Initial,
    Unchanged,
    Updated { previous: String },
    Unavailable,
}

pub fn parse_doctor_args(args: &[String]) -> Result<DoctorOptions, String> {
    let mut mode = DoctorMode::Full;
    let mut no_color = false;
    for arg in args {
        match arg.as_str() {
            "--status" => mode = DoctorMode::Status,
            "--json" => mode = DoctorMode::Json,
            "--no-color" => no_color = true,
            "-h" | "--help" => {
                return Ok(DoctorOptions {
                    mode: DoctorMode::Help,
                    no_color,
                });
            }
            other => return Err(format!("doctor: unknown option {other}")),
        }
    }
    Ok(DoctorOptions { mode, no_color })
}

#[must_use]
pub fn detect_term_caps_from(
    no_color_flag: bool,
    is_tty: bool,
    no_color_env: bool,
    term_env: Option<&str>,
    columns_env: Option<&str>,
) -> TermCaps {
    let ascii = matches!(term_env, Some("dumb"));
    let color = !no_color_flag && is_tty && !no_color_env && !ascii;
    let width = columns_env
        .and_then(|raw| raw.parse::<usize>().ok())
        .filter(|&w| w >= MIN_WRAP_WIDTH)
        .unwrap_or(DEFAULT_PORTRAIT_WIDTH);
    TermCaps {
        color,
        ascii,
        width,
    }
}

fn detect_term_caps(no_color_flag: bool) -> TermCaps {
    let term = env::var("TERM").ok();
    let columns = env::var("COLUMNS").ok();
    detect_term_caps_from(
        no_color_flag,
        io::stdout().is_terminal(),
        env::var_os("NO_COLOR").is_some(),
        term.as_deref(),
        columns.as_deref(),
    )
}

/// Wraps `text` into lines fitting `max_width` chars with `first_prefix` on the first line
/// and `cont_prefix` (hanging indent) on every continuation line.
#[must_use]
pub fn wrap_hanging(
    first_prefix: &str,
    cont_prefix: &str,
    text: &str,
    max_width: usize,
) -> Vec<String> {
    let width = max_width.max(MIN_WRAP_WIDTH);
    let mut lines = Vec::new();
    let mut current = first_prefix.to_owned();
    let mut cur_chars = current.chars().count();
    let mut has_content = false;
    let cont_chars = cont_prefix.chars().count();

    for word in text.split_whitespace() {
        let word_chars = word.chars().count();
        let sep_chars = usize::from(has_content);
        if cur_chars + sep_chars + word_chars <= width {
            if has_content {
                current.push(' ');
                cur_chars += 1;
            }
            current.push_str(word);
            cur_chars += word_chars;
            has_content = true;
            continue;
        }

        if has_content {
            lines.push(current);
            current = String::from(cont_prefix);
            cur_chars = cont_chars;
            has_content = false;
        }

        let avail = width.saturating_sub(cur_chars).max(1);
        if word_chars <= avail {
            current.push_str(word);
            cur_chars += word_chars;
            has_content = true;
        } else {
            // Hard-wrap long unbroken tokens (e.g. Android build fingerprints) while preserving
            // the hanging indent on every continuation line.
            let mut rem = word;
            while !rem.is_empty() {
                let cap = width.saturating_sub(cur_chars).max(1);
                let split_byte = rem
                    .char_indices()
                    .nth(cap)
                    .map_or(rem.len(), |(idx, _)| idx);
                let (chunk, tail) = rem.split_at(split_byte);
                current.push_str(chunk);
                cur_chars += chunk.chars().count();
                has_content = true;
                rem = tail;
                if !rem.is_empty() {
                    lines.push(current);
                    current = String::from(cont_prefix);
                    cur_chars = cont_chars;
                    has_content = false;
                }
            }
        }
    }

    if has_content || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// Formats `doctor --status` lines for 44-column mobile portrait terminals.
///
/// The primary healthy line is exactly 39 characters:
/// `✓ termux-api-rs: binder ok (Clip+Power)` (or `+ ...` under `TERM=dumb`).
/// Any continuation or drift detail lines use a 2-space hanging indent.
#[must_use]
pub fn format_status_lines(
    all_ok: bool,
    failed: &[&ProbeResult],
    stamp: &StampStatus,
    caps: TermCaps,
) -> Vec<String> {
    let status_width = caps.width.min(DEFAULT_PORTRAIT_WIDTH);
    let mut lines = Vec::new();

    if all_ok {
        let icon = if caps.ascii { "+" } else { "✓" };
        let plain = format!("{icon} termux-api-rs: binder ok (Clip+Power)");
        if caps.color {
            lines.push(format!("\x1b[32m{plain}\x1b[0m"));
        } else {
            lines.push(plain);
        }
        if matches!(stamp, StampStatus::Updated { .. }) {
            lines.extend(wrap_hanging(
                "  ",
                "  ",
                "OS update verified (stamp updated)",
                status_width,
            ));
        }
        return lines;
    }

    let icon = if caps.ascii { "!" } else { "⚠" };
    let head = format!("{icon} termux-api-rs: binder drift (fallback)");
    if caps.color {
        lines.push(format!("\x1b[33m{head}\x1b[0m"));
    } else {
        lines.push(head);
    }
    if !failed.is_empty() {
        let names: Vec<&str> = failed.iter().map(|p| p.name).collect();
        let text = format!("failed: {}", names.join(", "));
        lines.extend(wrap_hanging("  ", "  ", &text, status_width));
    }
    if matches!(stamp, StampStatus::Updated { .. }) {
        lines.push("  note: OS update detected".to_owned());
    }
    lines.push("  run: termux-api-rs doctor".to_owned());
    lines
}

/// Formats full `doctor` report lines with 2-space hanging indents for narrow screens.
#[must_use]
pub fn format_full_lines(
    total_us: u64,
    fingerprint: Option<&str>,
    security_patch: Option<&str>,
    stamp: &StampStatus,
    builtin_installed: bool,
    probes: &[ProbeResult],
    caps: TermCaps,
) -> Vec<String> {
    let mut lines = Vec::new();
    let patch = security_patch.unwrap_or("unknown");
    let fp = fingerprint.unwrap_or("unknown");
    let stamp_label = match stamp {
        StampStatus::Initial => "initial (baseline saved)".to_owned(),
        StampStatus::Unchanged => "unchanged".to_owned(),
        StampStatus::Updated { previous } => format!("OS UPDATED (was: {previous})"),
        StampStatus::Unavailable => "unavailable".to_owned(),
    };
    let builtin_label = if builtin_installed {
        "installed (~/.local/lib/libtermux_api_bash.so)"
    } else {
        "not installed"
    };

    lines.push(format!(
        "termux-api-rs {} doctor ({total_us} us)",
        env!("CARGO_PKG_VERSION")
    ));
    lines.extend(format_kv_field("os.fingerprint", fp, caps.width));
    lines.extend(format_kv_field("security.patch", patch, caps.width));
    lines.extend(format_kv_field("build.stamp", &stamp_label, caps.width));
    lines.extend(format_kv_field("bash.builtin", builtin_label, caps.width));
    lines.push("  probes:".to_owned());

    for p in probes {
        let (icon, color_code) = match (p.state, caps.ascii) {
            (ProbeState::Ok, false) => ("✓", "32"),
            (ProbeState::Ok, true) => ("+", "32"),
            (ProbeState::Drift, false) => ("✗", "31"),
            (ProbeState::Drift, true) => ("x", "31"),
        };
        let header_plain = format!("{icon} {} ({} us)", p.name, p.elapsed_us);
        if caps.color {
            lines.push(format!("    \x1b[{color_code}m{header_plain}\x1b[0m"));
        } else {
            lines.push(format!("    {header_plain}"));
        }
        lines.extend(wrap_hanging("      ", "      ", &p.detail, caps.width));
    }

    lines
}

fn format_kv_field(key: &str, value: &str, width: usize) -> Vec<String> {
    let inline = format!("  {key}: {value}");
    if inline.chars().count() <= width {
        return vec![inline];
    }
    let mut out = vec![format!("  {key}:")];
    out.extend(wrap_hanging("    ", "    ", value, width));
    out
}

/// Classifies `IClipboard::getPrimaryClip` errors into legitimate non-plain clipboard items
/// (images, styled spans, content URIs) vs. genuine Android/One UI wire-format drift.
#[must_use]
pub fn classify_clipboard_probe_error(err: &BinderError) -> (ProbeState, String) {
    match err {
        BinderError::Protocol(msg)
            if matches!(
                *msg,
                "ClipData contains bitmap icon"
                    | "ClipData item has non-plain or empty mText"
                    | "ClipData item has null mText"
                    | "ClipData has no items"
                    | "ClipDescription has no mime types"
            ) =>
        {
            (
                ProbeState::Ok,
                format!("wire header ok (current clip uses fallback: {msg})"),
            )
        }
        other => (ProbeState::Drift, format!("drift/error: {other}")),
    }
}

#[must_use]
pub fn evaluate_build_stamp(previous: Option<&str>, current: Option<&str>) -> StampStatus {
    let Some(cur) = current.filter(|s| !s.is_empty()) else {
        return StampStatus::Unavailable;
    };
    match previous.filter(|s| !s.is_empty()) {
        None => StampStatus::Initial,
        Some(prev) if prev == cur => StampStatus::Unchanged,
        Some(prev) => StampStatus::Updated {
            previous: prev.to_owned(),
        },
    }
}

fn read_android_prop(prop: &str) -> Option<String> {
    let out = Command::new("/system/bin/getprop")
        .arg(prop)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if val.is_empty() { None } else { Some(val) }
}

fn read_os_fingerprint() -> Option<String> {
    if let Some(fp) = read_android_prop("ro.build.fingerprint") {
        return Some(fp);
    }
    fs::read_to_string("/proc/version")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn stamp_file_path() -> Option<PathBuf> {
    if let Ok(cache) = env::var("XDG_CACHE_HOME")
        && !cache.is_empty()
    {
        return Some(PathBuf::from(cache).join("termux-api-rs/build.stamp"));
    }
    let home = env::var("HOME").ok()?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".cache/termux-api-rs/build.stamp"))
}

fn bash_builtin_installed() -> bool {
    let Ok(home) = env::var("HOME") else {
        return false;
    };
    PathBuf::from(home)
        .join(".local/lib/libtermux_api_bash.so")
        .is_file()
}

fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn probe_service(client: &BinderClient, spec: ServiceSpec) -> (ProbeResult, Option<ServiceHandle>) {
    let ts = Instant::now();
    let handle = match client.check_service(spec.service_name) {
        Ok(h) => h,
        Err(err) => {
            return (
                ProbeResult {
                    name: spec.probe_name,
                    state: ProbeState::Drift,
                    elapsed_us: elapsed_us(ts),
                    detail: format!("checkService failed: {err}"),
                },
                None,
            );
        }
    };

    let ping_res = client.ping(handle);
    let iface_res = client.interface_descriptor(handle);
    let (state, detail) = match (ping_res, iface_res) {
        (Ok(()), Ok(iface)) if iface == spec.expected_iface => (ProbeState::Ok, iface),
        (Ok(()), Ok(iface)) => (
            ProbeState::Drift,
            format!(
                "interface mismatch: got {iface:?}, expected {:?}",
                spec.expected_iface
            ),
        ),
        (Err(err), _) => (ProbeState::Drift, format!("ping failed: {err}")),
        (_, Err(err)) => (ProbeState::Drift, format!("interface query failed: {err}")),
    };
    let keep = if spec.service_name == "clipboard" && state == ProbeState::Ok {
        Some(handle)
    } else {
        client.release_handle(handle);
        None
    };
    (
        ProbeResult {
            name: spec.probe_name,
            state,
            elapsed_us: elapsed_us(ts),
            detail,
        },
        keep,
    )
}

fn probe_clipboard(client: &BinderClient, handle: ServiceHandle, package: &str) -> ProbeResult {
    let tc = Instant::now();
    let uid = termux_ipc::resolve_user_id().parse::<i32>().unwrap_or(0);
    let (state, detail) = match client.get_primary_clip_text(handle, package, uid) {
        Ok(Some(text)) => (
            ProbeState::Ok,
            format!("getPrimaryClip decoded {} bytes", text.len()),
        ),
        Ok(None) => (
            ProbeState::Ok,
            "null clip (empty or bg-denied; fallback guard active)".to_owned(),
        ),
        Err(err) => classify_clipboard_probe_error(&err),
    };
    client.release_handle(handle);
    ProbeResult {
        name: "iclipboard_read",
        state,
        elapsed_us: elapsed_us(tc),
        detail,
    }
}

fn probe_power(package: &str) -> ProbeResult {
    let tp = Instant::now();
    let (state, detail) = match termux_binder::wake_lock_acquire(DOCTOR_WAKE_TAG, package) {
        Ok(()) => match termux_binder::wake_lock_release() {
            Ok(()) => (
                ProbeState::Ok,
                "acquireWakeLock + releaseWakeLock verified".to_owned(),
            ),
            Err(err) => (ProbeState::Drift, format!("releaseWakeLock failed: {err}")),
        },
        Err(err) => (ProbeState::Drift, format!("acquireWakeLock failed: {err}")),
    };
    ProbeResult {
        name: "ipower_wakelock",
        state,
        elapsed_us: elapsed_us(tp),
        detail,
    }
}

#[must_use]
pub fn format_audio_probe_detail(probe: &AudioProbe) -> String {
    format!(
        "{} (music={}/{} ringer={})",
        probe.interface, probe.music_volume, probe.music_max, probe.ringer_mode
    )
}

#[must_use]
pub fn format_display_probe_detail(probe: &DisplayProbe) -> String {
    let size = probe
        .stable_size
        .map_or_else(|| "size=n/a".to_owned(), |(w, h)| format!("{w}x{h}"));
    let bright = probe
        .brightness
        .map_or_else(|| "bright=n/a".to_owned(), |b| format!("bright={b:.2}"));
    format!(
        "{} (ids={:?} {size} {bright})",
        probe.interface, probe.display_ids
    )
}

#[must_use]
pub fn format_vibrator_probe_detail(probe: &VibratorProbe) -> String {
    format!(
        "{} (ids={:?} caps=0x{:x})",
        probe.interface, probe.vibrator_ids, probe.capabilities
    )
}

fn probe_audio(client: &BinderClient) -> ProbeResult {
    let t = Instant::now();
    let (state, detail) = match client.probe_audio_service() {
        Ok(p) => (ProbeState::Ok, format_audio_probe_detail(&p)),
        Err(err) => (ProbeState::Drift, format!("probe failed: {err}")),
    };
    ProbeResult {
        name: "iaudio_service",
        state,
        elapsed_us: elapsed_us(t),
        detail,
    }
}

fn probe_display(client: &BinderClient) -> ProbeResult {
    let t = Instant::now();
    let (state, detail) = match client.probe_display_manager() {
        Ok(p) => (ProbeState::Ok, format_display_probe_detail(&p)),
        Err(err) => (ProbeState::Drift, format!("probe failed: {err}")),
    };
    ProbeResult {
        name: "idisplay_manager",
        state,
        elapsed_us: elapsed_us(t),
        detail,
    }
}

fn probe_vibrator(client: &BinderClient) -> ProbeResult {
    let t = Instant::now();
    let (state, detail) = match client.probe_vibrator_manager() {
        Ok(p) => (ProbeState::Ok, format_vibrator_probe_detail(&p)),
        Err(err) => (ProbeState::Drift, format!("probe failed: {err}")),
    };
    ProbeResult {
        name: "ivibrator_manager",
        state,
        elapsed_us: elapsed_us(t),
        detail,
    }
}

fn run_probes(include_extended: bool) -> Vec<ProbeResult> {
    let cap = CORE_SERVICES.len() + if include_extended { 3 } else { 0 } + 3;
    let mut results = Vec::with_capacity(cap);
    let t0 = Instant::now();
    let client = match BinderClient::open() {
        Ok(c) => {
            results.push(ProbeResult {
                name: "binder_open",
                state: ProbeState::Ok,
                elapsed_us: elapsed_us(t0),
                detail: "/dev/binder v8 mmap ready".to_owned(),
            });
            c
        }
        Err(err) => {
            results.push(ProbeResult {
                name: "binder_open",
                state: ProbeState::Drift,
                elapsed_us: elapsed_us(t0),
                detail: format!("{err}"),
            });
            return results;
        }
    };

    let package = termux_ipc::resolve_calling_package();
    let mut clipboard_handle = None;
    for &spec in CORE_SERVICES {
        let (res, kept) = probe_service(&client, spec);
        if kept.is_some() {
            clipboard_handle = kept;
        }
        results.push(res);
    }
    if let Some(handle) = clipboard_handle {
        results.push(probe_clipboard(&client, handle, package));
    }
    results.push(probe_power(package));
    if include_extended {
        results.push(probe_audio(&client));
        results.push(probe_display(&client));
        results.push(probe_vibrator(&client));
    }
    results
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
}

fn update_stamp_if_healthy(all_ok: bool, fingerprint: Option<&str>) -> StampStatus {
    let stamp_path = stamp_file_path();
    let previous = stamp_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| s.trim().to_owned());
    let status = evaluate_build_stamp(previous.as_deref(), fingerprint);

    if all_ok
        && let (Some(path), Some(cur)) = (stamp_path, fingerprint)
        && matches!(status, StampStatus::Initial | StampStatus::Updated { .. })
        && let Some(parent) = path.parent()
    {
        let _ = fs::create_dir_all(parent);
        let _ = fs::write(path, format!("{cur}\n"));
    }
    status
}

fn print_status(all_ok: bool, failed: &[&ProbeResult], stamp: &StampStatus, caps: TermCaps) {
    for line in format_status_lines(all_ok, failed, stamp, caps) {
        println!("{line}");
    }
}

fn print_json(
    all_ok: bool,
    total_us: u64,
    fingerprint: Option<&str>,
    stamp: &StampStatus,
    probes: &[ProbeResult],
) {
    let fp_json =
        fingerprint.map_or_else(|| "null".to_owned(), |s| format!("\"{}\"", json_escape(s)));
    let stamp_str = match stamp {
        StampStatus::Initial => "initial",
        StampStatus::Unchanged => "unchanged",
        StampStatus::Updated { .. } => "updated",
        StampStatus::Unavailable => "unavailable",
    };
    let mut items = Vec::with_capacity(probes.len());
    for p in probes {
        let st = if p.state == ProbeState::Ok {
            "ok"
        } else {
            "drift"
        };
        items.push(format!(
            "{{\"name\":\"{}\",\"status\":\"{st}\",\"elapsed_us\":{},\"detail\":\"{}\"}}",
            p.name,
            p.elapsed_us,
            json_escape(&p.detail)
        ));
    }
    println!(
        "{{\"ok\":{all_ok},\"total_us\":{total_us},\"fingerprint\":{fp_json},\"stamp\":\"{stamp_str}\",\"bash_builtin\":{},\"probes\":[{}]}}",
        bash_builtin_installed(),
        items.join(",")
    );
}

fn print_full(
    total_us: u64,
    fingerprint: Option<&str>,
    stamp: &StampStatus,
    probes: &[ProbeResult],
    caps: TermCaps,
) {
    let patch = read_android_prop("ro.build.version.security_patch");
    for line in format_full_lines(
        total_us,
        fingerprint,
        patch.as_deref(),
        stamp,
        bash_builtin_installed(),
        probes,
        caps,
    ) {
        println!("{line}");
    }
}

pub fn run_doctor(args: &[String]) -> ExitCode {
    let opts = match parse_doctor_args(args) {
        Ok(o) => o,
        Err(err) => {
            eprintln!("{err}\nUsage: termux-api-rs doctor [--status | --json] [--no-color]");
            return ExitCode::from(2);
        }
    };

    if opts.mode == DoctorMode::Help {
        println!(
            "Usage: termux-api-rs doctor [--status | --json] [--no-color]\nVerify Android /dev/binder AIDL compatibility and detect OS update drift."
        );
        return ExitCode::SUCCESS;
    }

    let caps = detect_term_caps(opts.no_color);
    let total_start = Instant::now();
    let include_extended = opts.mode != DoctorMode::Status;
    let probes = run_probes(include_extended);
    let all_ok = probes.iter().all(|p| p.state == ProbeState::Ok);
    let failed: Vec<&ProbeResult> = probes
        .iter()
        .filter(|p| p.state != ProbeState::Ok)
        .collect();
    let fingerprint = read_os_fingerprint();
    let stamp = update_stamp_if_healthy(all_ok, fingerprint.as_deref());
    let total_us = elapsed_us(total_start);

    match opts.mode {
        DoctorMode::Help => unreachable!(),
        DoctorMode::Status => print_status(all_ok, &failed, &stamp, caps),
        DoctorMode::Json => print_json(all_ok, total_us, fingerprint.as_deref(), &stamp, &probes),
        DoctorMode::Full => print_full(total_us, fingerprint.as_deref(), &stamp, &probes, caps),
    }

    if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DoctorMode, DoctorOptions, ProbeResult, ProbeState, StampStatus, TermCaps,
        classify_clipboard_probe_error, detect_term_caps_from, evaluate_build_stamp,
        format_audio_probe_detail, format_display_probe_detail, format_full_lines,
        format_status_lines, format_vibrator_probe_detail, json_escape, parse_doctor_args,
        wrap_hanging,
    };
    use termux_binder::{AudioProbe, BinderError, DisplayProbe, VibratorProbe};

    #[test]
    fn extended_aidl_probe_formatters_render_compact_details() {
        let audio = AudioProbe {
            interface: "android.media.IAudioService".to_owned(),
            music_volume: 5,
            music_max: 15,
            ringer_mode: 2,
        };
        assert_eq!(
            format_audio_probe_detail(&audio),
            "android.media.IAudioService (music=5/15 ringer=2)"
        );

        let display = DisplayProbe {
            interface: "android.hardware.display.IDisplayManager".to_owned(),
            display_ids: vec![0],
            stable_size: Some((1080, 2400)),
            brightness: None,
        };
        assert_eq!(
            format_display_probe_detail(&display),
            "android.hardware.display.IDisplayManager (ids=[0] 1080x2400 bright=n/a)"
        );

        let vib = VibratorProbe {
            interface: "android.os.IVibratorManagerService".to_owned(),
            vibrator_ids: vec![1],
            capabilities: 0x3ff,
        };
        assert_eq!(
            format_vibrator_probe_detail(&vib),
            "android.os.IVibratorManagerService (ids=[1] caps=0x3ff)"
        );
    }

    #[test]
    fn doctor_arg_parser_handles_modes_no_color_and_rejects_unknown_flags() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
        assert_eq!(
            parse_doctor_args(&s(&[])).ok(),
            Some(DoctorOptions {
                mode: DoctorMode::Full,
                no_color: false,
            })
        );
        assert_eq!(
            parse_doctor_args(&s(&["--status", "--no-color"])).ok(),
            Some(DoctorOptions {
                mode: DoctorMode::Status,
                no_color: true,
            })
        );
        assert_eq!(
            parse_doctor_args(&s(&["--json"])).ok(),
            Some(DoctorOptions {
                mode: DoctorMode::Json,
                no_color: false,
            })
        );
        assert_eq!(
            parse_doctor_args(&s(&["-h"])).ok(),
            Some(DoctorOptions {
                mode: DoctorMode::Help,
                no_color: false,
            })
        );
        assert!(parse_doctor_args(&s(&["--bogus"])).is_err());
    }

    #[test]
    fn term_caps_respect_no_color_tty_term_dumb_and_columns() {
        let tty = detect_term_caps_from(false, true, false, Some("xterm-256color"), None);
        assert!(tty.color);
        assert!(!tty.ascii);
        assert_eq!(tty.width, 44);

        let no_color_flag = detect_term_caps_from(true, true, false, Some("xterm-256color"), None);
        assert!(!no_color_flag.color);
        assert!(!no_color_flag.ascii);

        let no_color_env = detect_term_caps_from(false, true, true, Some("xterm-256color"), None);
        assert!(!no_color_env.color);

        let non_tty = detect_term_caps_from(false, false, false, Some("xterm-256color"), None);
        assert!(!non_tty.color);
        assert!(!non_tty.ascii);

        let dumb = detect_term_caps_from(false, true, false, Some("dumb"), Some("80"));
        assert!(!dumb.color);
        assert!(dumb.ascii);
        assert_eq!(dumb.width, 80);
    }

    #[test]
    fn status_line_is_exact_39_chars_and_fits_44_col_portrait() {
        let caps = TermCaps {
            color: false,
            ascii: false,
            width: 44,
        };
        let lines = format_status_lines(true, &[], &StampStatus::Unchanged, caps);
        assert_eq!(lines, vec!["✓ termux-api-rs: binder ok (Clip+Power)"]);
        assert_eq!(lines[0].chars().count(), 39);

        let dumb = TermCaps {
            color: false,
            ascii: true,
            width: 44,
        };
        let dumb_lines = format_status_lines(true, &[], &StampStatus::Unchanged, dumb);
        assert_eq!(dumb_lines, vec!["+ termux-api-rs: binder ok (Clip+Power)"]);
        assert_eq!(dumb_lines[0].chars().count(), 39);

        let updated = format_status_lines(
            true,
            &[],
            &StampStatus::Updated {
                previous: "old".to_owned(),
            },
            caps,
        );
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[0].chars().count(), 39);
        assert!(updated[1].starts_with("  "));
        assert!(updated[1].chars().count() <= 44);
    }

    #[test]
    fn drift_status_uses_two_space_hanging_indent_within_44_cols() {
        let p1 = ProbeResult {
            name: "service_clipboard",
            state: ProbeState::Drift,
            elapsed_us: 100,
            detail: "mismatch".to_owned(),
        };
        let p2 = ProbeResult {
            name: "ipower_wakelock",
            state: ProbeState::Drift,
            elapsed_us: 200,
            detail: "denied".to_owned(),
        };
        let caps = TermCaps {
            color: false,
            ascii: false,
            width: 44,
        };
        let lines = format_status_lines(
            false,
            &[&p1, &p2],
            &StampStatus::Updated {
                previous: "prev".to_owned(),
            },
            caps,
        );
        assert!(lines.len() >= 4);
        assert!(lines[0].chars().count() <= 44);
        for cont in &lines[1..] {
            assert!(cont.starts_with("  "), "missing 2-space indent: {cont:?}");
            assert!(cont.chars().count() <= 44, "line too wide: {cont:?}");
        }
    }

    #[test]
    fn full_doctor_output_wraps_long_values_with_hanging_indent() {
        let probes = vec![ProbeResult {
            name: "iclipboard_read",
            state: ProbeState::Ok,
            elapsed_us: 512,
            detail: "wire header ok (current clip uses fallback: ClipData contains bitmap icon)"
                .to_owned(),
        }];
        let caps = TermCaps {
            color: false,
            ascii: false,
            width: 44,
        };
        let fp = "google/sdk_gphone64_x86_64/emu64x:17/BP2A.250605.031/12345678:userdebug/dev-keys";
        let lines = format_full_lines(
            1742,
            Some(fp),
            Some("2026-12-01"),
            &StampStatus::Unchanged,
            false,
            &probes,
            caps,
        );
        for line in &lines {
            assert!(
                line.chars().count() <= 44,
                "exceeded 44-col mobile width ({}): {line:?}",
                line.chars().count()
            );
        }
        assert!(lines.iter().any(|l| l.starts_with("      wire header ok")));
    }

    #[test]
    fn wrap_hanging_splits_words_and_long_tokens_cleanly() {
        let wrapped = wrap_hanging("  ", "  ", "alpha beta gamma delta epsilon zeta", 24);
        assert!(wrapped.len() >= 2);
        for line in &wrapped {
            assert!(line.starts_with("  "));
            assert!(line.chars().count() <= 24);
        }
    }

    #[test]
    fn clipboard_probe_distinguishes_rich_items_from_wire_drift() {
        let (st, _) =
            classify_clipboard_probe_error(&BinderError::Protocol("ClipData contains bitmap icon"));
        assert_eq!(st, ProbeState::Ok);

        let (st2, _) = classify_clipboard_probe_error(&BinderError::Protocol(
            "unexpected BaseBundle trailing flag",
        ));
        assert_eq!(st2, ProbeState::Drift);

        let (st3, _) = classify_clipboard_probe_error(&BinderError::RemoteException(-1));
        assert_eq!(st3, ProbeState::Drift);
    }

    #[test]
    fn build_stamp_detects_os_updates() {
        assert_eq!(
            evaluate_build_stamp(None, Some("fp-1")),
            StampStatus::Initial
        );
        assert_eq!(
            evaluate_build_stamp(Some("fp-1"), Some("fp-1")),
            StampStatus::Unchanged
        );
        assert_eq!(
            evaluate_build_stamp(Some("fp-1"), Some("fp-2")),
            StampStatus::Updated {
                previous: "fp-1".to_owned()
            }
        );
        assert_eq!(
            evaluate_build_stamp(Some("fp-1"), None),
            StampStatus::Unavailable
        );
    }

    #[test]
    fn json_escape_handles_quotes_slashes_and_newlines() {
        assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }
}
