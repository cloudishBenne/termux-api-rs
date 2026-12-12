use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Instant;

use termux_binder::{
    AudioProbe, BinderClient, BinderError, DisplayProbe, RawProbeReply, ServiceHandle,
    VibratorProbe, parcel,
};

const DOCTOR_WAKE_TAG: &str = "termux-api-rs:doctor";
const DEFAULT_PORTRAIT_WIDTH: usize = 44;
const MIN_WRAP_WIDTH: usize = 24;
const MAX_SCAN_DISPLAY_COUNT: u32 = 64;
const MAX_SAFE_TX_CODE: u32 = 512;
/// Known Samsung One UI 9 reply sentinel observed in `IDisplayManager` parcel drift.
pub const ONEUI9_SENTINEL_WORD: u32 = 0x7362_2a85;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpParcelArgs {
    pub service: String,
    pub code: Option<u32>,
    pub words: Vec<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanDisplayRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoctorMode {
    Full,
    Status,
    Json,
    DumpParcel(DumpParcelArgs),
    ScanDisplay(ScanDisplayRange),
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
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
    OemDrift,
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
pub struct ProbeSummary<'a> {
    pub core_ok: bool,
    pub all_ok: bool,
    pub core_failed: Vec<&'a ProbeResult>,
    pub ext_failed: Vec<&'a ProbeResult>,
    pub oem_drift: Vec<&'a ProbeResult>,
}

#[must_use]
pub fn is_core_probe(name: &str) -> bool {
    matches!(
        name,
        "binder_open"
            | "service_activity"
            | "service_clipboard"
            | "service_power"
            | "iclipboard_read"
            | "ipower_wakelock"
    )
}

#[must_use]
pub fn summarize_probes(probes: &[ProbeResult]) -> ProbeSummary<'_> {
    let mut core_count = 0_usize;
    let mut core_failed = Vec::new();
    let mut ext_failed = Vec::new();
    let mut oem_drift = Vec::new();
    for p in probes {
        if is_core_probe(p.name) {
            core_count += 1;
            if p.state != ProbeState::Ok {
                core_failed.push(p);
            }
        } else {
            match p.state {
                ProbeState::Ok => {}
                ProbeState::OemDrift => oem_drift.push(p),
                ProbeState::Drift => ext_failed.push(p),
            }
        }
    }
    let core_ok = core_count > 0 && core_failed.is_empty();
    let all_ok = core_ok && ext_failed.is_empty() && oem_drift.is_empty();
    ProbeSummary {
        core_ok,
        all_ok,
        core_failed,
        ext_failed,
        oem_drift,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StampStatus {
    Initial,
    Unchanged,
    Updated { previous: String },
    Unavailable,
}

fn parse_tx_code(raw: &str) -> Result<u32, String> {
    let parsed = if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16)
    } else {
        raw.parse::<u32>()
    }
    .map_err(|_| format!("doctor: invalid --code value {raw:?}"))?;
    if !(1..=MAX_SAFE_TX_CODE).contains(&parsed) {
        return Err(format!(
            "doctor: --code {parsed} out of safe AIDL probe range (1..={MAX_SAFE_TX_CODE})"
        ));
    }
    Ok(parsed)
}

/// Parses a bounded `<start>..<end>` (or `<start>..=<end>`) inclusive transaction-code range
/// for read-only `IDisplayManager` scanning (max 64 codes, within `1..=512`).
pub fn parse_scan_display_range(raw: &str) -> Result<ScanDisplayRange, String> {
    let (lhs, rhs) = raw
        .split_once("..=")
        .or_else(|| raw.split_once(".."))
        .ok_or_else(|| {
            format!("doctor: --scan-display expects <start>..<end> (e.g. 1..10), got {raw:?}")
        })?;
    let start = lhs
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("doctor: invalid --scan-display start {lhs:?}"))?;
    let end = rhs
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("doctor: invalid --scan-display end {rhs:?}"))?;
    if start == 0 || end > MAX_SAFE_TX_CODE || start > end {
        return Err(format!(
            "doctor: --scan-display range {start}..{end} invalid (must satisfy 1 <= start <= end <= {MAX_SAFE_TX_CODE})"
        ));
    }
    let count = end - start + 1;
    if count > MAX_SCAN_DISPLAY_COUNT {
        return Err(format!(
            "doctor: --scan-display range {start}..{end} spans {count} codes (max {MAX_SCAN_DISPLAY_COUNT})"
        ));
    }
    Ok(ScanDisplayRange { start, end })
}

pub fn parse_doctor_args(args: &[String]) -> Result<DoctorOptions, String> {
    let mut mode = DoctorMode::Full;
    let mut no_color = false;
    let mut dump_service: Option<String> = None;
    let mut dump_code: Option<u32> = None;
    let mut dump_words: Vec<i32> = Vec::new();
    let mut scan_display: Option<ScanDisplayRange> = None;
    let mut i = 0_usize;
    while i < args.len() {
        match args[i].as_str() {
            "--status" => mode = DoctorMode::Status,
            "--json" => mode = DoctorMode::Json,
            "--no-color" => no_color = true,
            "--dump-parcel" => {
                let svc = args
                    .get(i + 1)
                    .filter(|s| !s.is_empty() && !s.starts_with('-'))
                    .ok_or_else(|| {
                        "doctor: --dump-parcel requires a service name (e.g. display)".to_owned()
                    })?;
                dump_service = Some(svc.clone());
                i += 1;
            }
            "--scan-display" => {
                let raw = args
                    .get(i + 1)
                    .filter(|s| !s.is_empty() && !s.starts_with('-'))
                    .ok_or_else(|| {
                        "doctor: --scan-display requires a range <start>..<end> (e.g. 1..10)"
                            .to_owned()
                    })?;
                scan_display = Some(parse_scan_display_range(raw)?);
                i += 1;
            }
            "--code" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "doctor: --code requires a transaction number".to_owned())?;
                dump_code = Some(parse_tx_code(raw)?);
                i += 1;
            }
            "--arg" => {
                if dump_words.len() >= 4 {
                    return Err("doctor: at most 4 --arg words allowed".to_owned());
                }
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "doctor: --arg requires an i32 value".to_owned())?;
                let val = raw
                    .parse::<i32>()
                    .map_err(|_| format!("doctor: invalid --arg integer {raw:?}"))?;
                dump_words.push(val);
                i += 1;
            }
            "-h" | "--help" => {
                return Ok(DoctorOptions {
                    mode: DoctorMode::Help,
                    no_color,
                });
            }
            other => return Err(format!("doctor: unknown option {other}")),
        }
        i += 1;
    }
    if dump_service.is_some() && scan_display.is_some() {
        return Err("doctor: --scan-display cannot be combined with --dump-parcel".to_owned());
    }
    if let Some(range) = scan_display {
        if mode != DoctorMode::Full {
            return Err(
                "doctor: --scan-display cannot be combined with --status/--json".to_owned(),
            );
        }
        if dump_code.is_some() || !dump_words.is_empty() {
            return Err("doctor: --code/--arg cannot be combined with --scan-display".to_owned());
        }
        mode = DoctorMode::ScanDisplay(range);
    } else if let Some(service) = dump_service {
        if mode != DoctorMode::Full {
            return Err("doctor: --dump-parcel cannot be combined with --status/--json".to_owned());
        }
        mode = DoctorMode::DumpParcel(DumpParcelArgs {
            service,
            code: dump_code,
            words: dump_words,
        });
    } else if dump_code.is_some() || !dump_words.is_empty() {
        return Err("doctor: --code/--arg require --dump-parcel <service>".to_owned());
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
/// The primary healthy line is at most 39 characters:
/// - `✓ termux-api-rs: binder ok (Clip+Power)` (39 chars) when all probes pass
/// - `✓ termux-api-rs: core ok (OEM drift)` (36 chars) when core is healthy and optional AIDL drifted
///
/// Any continuation or drift detail lines use a 2-space hanging indent.
#[must_use]
pub fn format_status_lines(
    core_ok: bool,
    failed: &[&ProbeResult],
    oem_drift: &[&ProbeResult],
    stamp: &StampStatus,
    caps: TermCaps,
) -> Vec<String> {
    let status_width = caps.width.min(DEFAULT_PORTRAIT_WIDTH);
    let mut lines = Vec::new();

    if core_ok {
        let icon = if caps.ascii { "+" } else { "✓" };
        let plain = if oem_drift.is_empty() {
            format!("{icon} termux-api-rs: binder ok (Clip+Power)")
        } else {
            format!("{icon} termux-api-rs: core ok (OEM drift)")
        };
        let color_code = if oem_drift.is_empty() { "32" } else { "33" };
        if caps.color {
            lines.push(format!("\x1b[{color_code}m{plain}\x1b[0m"));
        } else {
            lines.push(plain);
        }
        if !oem_drift.is_empty() {
            let names: Vec<&str> = oem_drift.iter().map(|p| p.name).collect();
            let text = format!("oem_drift: {}", names.join(", "));
            lines.extend(wrap_hanging("  ", "  ", &text, status_width));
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
    let summary = summarize_probes(probes);
    let core_label = if summary.core_ok && summary.oem_drift.is_empty() {
        "ok".to_owned()
    } else if summary.core_ok {
        let drift_names: Vec<&str> = summary.oem_drift.iter().map(|p| p.name).collect();
        format!("ok (oem_drift: {})", drift_names.join(", "))
    } else {
        "drift".to_owned()
    };

    lines.push(format!(
        "termux-api-rs {} doctor ({total_us} us)",
        env!("CARGO_PKG_VERSION")
    ));
    lines.extend(format_kv_field("core.status", &core_label, caps.width));
    lines.extend(format_kv_field("os.fingerprint", fp, caps.width));
    lines.extend(format_kv_field("security.patch", patch, caps.width));
    lines.extend(format_kv_field("build.stamp", &stamp_label, caps.width));
    lines.extend(format_kv_field("bash.builtin", builtin_label, caps.width));
    lines.push("  probes:".to_owned());

    for p in probes {
        let (prefix, color_code) = match (p.state, caps.ascii) {
            (ProbeState::Ok, false) => ("✓", "32"),
            (ProbeState::Ok, true) => ("+", "32"),
            (ProbeState::OemDrift, false) => ("⚠ [DRIFT]", "33"),
            (ProbeState::OemDrift, true) => ("! [DRIFT]", "33"),
            (ProbeState::Drift, false) => ("✗", "31"),
            (ProbeState::Drift, true) => ("x", "31"),
        };
        let header_plain = format!("{prefix} {} ({} us)", p.name, p.elapsed_us);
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
    if probe.oem_drift.is_empty() {
        format!(
            "{} (ids={:?} {size} {bright})",
            probe.interface, probe.display_ids
        )
    } else {
        format!(
            "{} (ids={:?} {size} {bright} oem_drift=[{}])",
            probe.interface,
            probe.display_ids,
            probe.oem_drift.join("; ")
        )
    }
}

#[must_use]
pub fn format_vibrator_probe_detail(probe: &VibratorProbe) -> String {
    format!(
        "{} (ids={:?} caps=0x{:x})",
        probe.interface, probe.vibrator_ids, probe.capabilities
    )
}

#[must_use]
pub fn classify_optional_probe_error(err: &BinderError) -> (ProbeState, String) {
    match err {
        BinderError::OemDrift { .. } | BinderError::Protocol(_) => {
            (ProbeState::OemDrift, format!("oem_drift: {err}"))
        }
        other => (ProbeState::Drift, format!("probe failed: {other}")),
    }
}

#[must_use]
pub fn classify_display_probe_result(
    res: &Result<DisplayProbe, BinderError>,
) -> (ProbeState, String) {
    match res {
        Ok(p) if p.oem_drift.is_empty() => (ProbeState::Ok, format_display_probe_detail(p)),
        Ok(p) => (ProbeState::OemDrift, format_display_probe_detail(p)),
        Err(err) => classify_optional_probe_error(err),
    }
}

fn probe_audio(client: &BinderClient) -> ProbeResult {
    let t = Instant::now();
    let (state, detail) = match client.probe_audio_service() {
        Ok(p) => (ProbeState::Ok, format_audio_probe_detail(&p)),
        Err(err) => classify_optional_probe_error(&err),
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
    let (state, detail) = classify_display_probe_result(&client.probe_display_manager());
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
        Err(err) => classify_optional_probe_error(&err),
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

fn print_status(summary: &ProbeSummary<'_>, stamp: &StampStatus, caps: TermCaps) {
    for line in format_status_lines(
        summary.core_ok,
        &summary.core_failed,
        &summary.oem_drift,
        stamp,
        caps,
    ) {
        println!("{line}");
    }
}

/// Formats `doctor --json` output including `core_ok` and `oem_drift` summary fields.
#[must_use]
pub fn format_json(
    total_us: u64,
    fingerprint: Option<&str>,
    stamp: &StampStatus,
    builtin_installed: bool,
    probes: &[ProbeResult],
) -> String {
    let summary = summarize_probes(probes);
    let fp_json =
        fingerprint.map_or_else(|| "null".to_owned(), |s| format!("\"{}\"", json_escape(s)));
    let stamp_str = match stamp {
        StampStatus::Initial => "initial",
        StampStatus::Unchanged => "unchanged",
        StampStatus::Updated { .. } => "updated",
        StampStatus::Unavailable => "unavailable",
    };
    let drift_items: Vec<String> = summary
        .oem_drift
        .iter()
        .map(|p| format!("\"{}\"", json_escape(p.name)))
        .collect();
    let mut items = Vec::with_capacity(probes.len());
    for p in probes {
        let st = match p.state {
            ProbeState::Ok => "ok",
            ProbeState::OemDrift => "oem_drift",
            ProbeState::Drift => "drift",
        };
        items.push(format!(
            "{{\"name\":\"{}\",\"status\":\"{st}\",\"elapsed_us\":{},\"detail\":\"{}\"}}",
            p.name,
            p.elapsed_us,
            json_escape(&p.detail)
        ));
    }
    format!(
        "{{\"ok\":{},\"core_ok\":{},\"oem_drift\":[{}],\"total_us\":{total_us},\"fingerprint\":{fp_json},\"stamp\":\"{stamp_str}\",\"bash_builtin\":{builtin_installed},\"probes\":[{}]}}",
        summary.all_ok,
        summary.core_ok,
        drift_items.join(","),
        items.join(",")
    )
}

fn print_json(
    total_us: u64,
    fingerprint: Option<&str>,
    stamp: &StampStatus,
    probes: &[ProbeResult],
) {
    println!(
        "{}",
        format_json(
            total_us,
            fingerprint,
            stamp,
            bash_builtin_installed(),
            probes,
        )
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

/// Resolves a `--dump-parcel` service alias into `(service_name, iface, tx_code, req_words)`.
#[must_use]
pub fn resolve_dump_target(args: &DumpParcelArgs) -> (&str, &str, u32, Vec<i32>) {
    let (service, iface, default_code, default_words): (&str, &str, u32, &[i32]) =
        match args.service.as_str() {
            "display" => (
                "display",
                parcel::DISPLAY_IFACE,
                parcel::DISPLAY_GET_DISPLAY_IDS_TX,
                &[0],
            ),
            "audio" => (
                "audio",
                parcel::AUDIO_IFACE,
                parcel::AUDIO_GET_STREAM_VOLUME_TX,
                &[parcel::AUDIO_STREAM_MUSIC],
            ),
            "vibrator" | "vibrator_manager" => (
                "vibrator_manager",
                parcel::VIBRATOR_IFACE,
                parcel::VIBRATOR_GET_IDS_TX,
                &[],
            ),
            "clipboard" => (
                "clipboard",
                parcel::CLIPBOARD_IFACE,
                parcel::INTERFACE_TX,
                &[],
            ),
            "power" => ("power", parcel::POWER_IFACE, parcel::INTERFACE_TX, &[]),
            other => (other, "", parcel::INTERFACE_TX, &[]),
        };
    let tx_code = args.code.unwrap_or(default_code);
    let words = if !args.words.is_empty() {
        args.words.clone()
    } else if args.code.is_none()
        || (service == "display" && tx_code == parcel::DISPLAY_GET_DISPLAY_IDS_TX)
    {
        default_words.to_vec()
    } else {
        Vec::new()
    };
    (service, iface, tx_code, words)
}

fn extract_utf16_preview(data: &[u8]) -> Option<String> {
    let mut best = String::new();
    let mut cur = String::new();
    for pair in data.chunks_exact(2) {
        let u = u16::from_le_bytes([pair[0], pair[1]]);
        if (0x20..=0x7E).contains(&u) {
            if let Some(ch) = char::from_u32(u32::from(u)) {
                cur.push(ch);
            }
        } else {
            if cur.len() > best.len() {
                best.clone_from(&cur);
            }
            cur.clear();
        }
    }
    if cur.len() > best.len() {
        best = cur;
    }
    if best.len() >= 4 {
        if best.len() > 80 {
            best.truncate(80);
            best.push_str("...");
        }
        Some(best)
    } else {
        None
    }
}

/// Formats a read-only [`RawProbeReply`] as status + canonical hex/ASCII + i32 words + UTF-16 preview.
#[must_use]
pub fn format_parcel_dump(reply: &RawProbeReply) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "parcel dump: service={} tx={} (0x{:x})",
        reply.service, reply.tx_code, reply.tx_code
    ));
    lines.push(format!("  interface: {}", reply.interface));
    let exc_label = match reply.exception_code {
        Some(0) => "0 (NoException)".to_owned(),
        Some(code) => format!("{code} (RemoteException)"),
        None => "none (short/empty)".to_owned(),
    };
    lines.push(format!(
        "  status: exception={exc_label} bytes={} handles={}",
        reply.data.len(),
        reply.handle_count
    ));
    lines.push("  hex:".to_owned());
    let limit = reply.data.len().min(256);
    if limit == 0 {
        lines.push("    (empty)".to_owned());
    } else {
        for (row_idx, chunk) in reply.data[..limit].chunks(16).enumerate() {
            let mut hex_part = String::with_capacity(50);
            let mut ascii_part = String::with_capacity(16);
            for (i, &b) in chunk.iter().enumerate() {
                if i == 8 {
                    hex_part.push(' ');
                }
                let _ = write!(hex_part, "{b:02x} ");
                ascii_part.push(if b.is_ascii_graphic() || b == b' ' {
                    char::from(b)
                } else {
                    '.'
                });
            }
            lines.push(format!(
                "    {:04x}: {:<49} |{ascii_part}|",
                row_idx * 16,
                hex_part.trim_end()
            ));
        }
        if reply.data.len() > limit {
            lines.push(format!(
                "    ... ({} more bytes omitted)",
                reply.data.len() - limit
            ));
        }
    }

    let words: Vec<i32> = reply
        .data
        .chunks_exact(4)
        .take(16)
        .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    lines.push(format!("  words (i32 LE): {words:?}"));
    match extract_utf16_preview(&reply.data) {
        Some(preview) => lines.push(format!("  utf16 preview: {preview:?}")),
        None => lines.push("  utf16 preview: (none)".to_owned()),
    }
    lines
}

fn run_dump_parcel(args: &DumpParcelArgs) -> ExitCode {
    let (service, iface, tx_code, words) = resolve_dump_target(args);
    match termux_binder::raw_probe_reply(service, iface, tx_code, &words) {
        Ok(reply) => {
            for line in format_parcel_dump(&reply) {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("doctor --dump-parcel {service} (tx={tx_code}) failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Classification of a read-only zero-argument `IDisplayManager` transaction reply.
#[derive(Debug, Clone, PartialEq)]
pub enum DisplayScanClass {
    /// Reply matches AIDL `int[]` layout `[0, len, id0, ...]` (`0 <= len <= 32`).
    IntArrayCandidate(Vec<i32>),
    /// Reply matches `android.graphics.Point` layout `[0, 1, w, h]` (`240..=8192`).
    PointCandidate { width: i32, height: i32 },
    /// Reply matches a finite `float` return `[0, f32_bits]` (e.g. brightness / refresh rate).
    FloatCandidate(f32),
    /// Reply contains the Samsung One UI 9 sentinel word `0x73622a85`.
    OneUi9Sentinel { words: Vec<i32> },
    /// Binder `SecurityException` (`-1`).
    SecurityException { preview: Option<String> },
    /// Non-zero Binder exception code (`-2`, `-3`, etc.).
    RemoteException { code: i32, preview: Option<String> },
    /// Clean `NoException` scalar `i32`/`bool` reply (`[0, val]`).
    ScalarI32(i32),
    /// Clean `NoException` empty/void reply (`[0]`).
    VoidOk,
    /// Empty or truncated reply (`< 4` bytes).
    Empty(usize),
    /// Other `NoException` parcel payload.
    OtherOk {
        bytes: usize,
        words: Vec<i32>,
        preview: Option<String>,
    },
}

/// Classifies a raw zero-argument `IDisplayManager` reply parcel for `--scan-display`.
#[must_use]
pub fn classify_display_scan_reply(reply: &RawProbeReply) -> DisplayScanClass {
    let data = &reply.data;
    if data.len() < 4 {
        return DisplayScanClass::Empty(data.len());
    }
    let words: Vec<i32> = data
        .chunks_exact(4)
        .take(16)
        .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();

    if words
        .iter()
        .take(4)
        .any(|w| u32::from_ne_bytes(w.to_ne_bytes()) == ONEUI9_SENTINEL_WORD)
    {
        return DisplayScanClass::OneUi9Sentinel { words };
    }

    let exc = words[0];
    if exc == -1 {
        return DisplayScanClass::SecurityException {
            preview: extract_utf16_preview(data),
        };
    }
    if exc != 0 {
        return DisplayScanClass::RemoteException {
            code: exc,
            preview: extract_utf16_preview(data),
        };
    }

    if data.len() == 4 {
        return DisplayScanClass::VoidOk;
    }

    // `android.graphics.Point`: [0, 1, w, h] (16 bytes).
    if data.len() == 16
        && words.len() == 4
        && words[1] == 1
        && (240..=8192).contains(&words[2])
        && (240..=8192).contains(&words[3])
    {
        return DisplayScanClass::PointCandidate {
            width: words[2],
            height: words[3],
        };
    }

    // AIDL `int[]`: [0, len, el_0, ..., el_{len-1}] with exact byte length (2 + len) * 4.
    if words.len() >= 2 && (0..=32).contains(&words[1]) {
        let len = usize::try_from(words[1]).unwrap_or(usize::MAX);
        let expected_bytes = (2 + len).saturating_mul(4);
        if data.len() == expected_bytes {
            let mut elems = Vec::with_capacity(len);
            let mut plausible = true;
            for chunk in data[8..].chunks_exact(4) {
                let val = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if !(0..=65_535).contains(&val) {
                    plausible = false;
                    break;
                }
                elems.push(val);
            }
            // Disambiguate `[0, 0]` (len=0 int[] vs scalar 0) — keep len >= 1 as int[] candidate;
            // `[0, 0]` is classified below as ScalarI32(0) to avoid false positives on bool/int 0!
            if plausible && len >= 1 {
                return DisplayScanClass::IntArrayCandidate(elems);
            }
        }
    }

    // 8-byte reply `[0, word1]`: distinguish IEEE-754 float (e.g. brightness/Hz) from small integer.
    if data.len() == 8 && words.len() == 2 {
        let raw_bits = u32::from_ne_bytes(words[1].to_ne_bytes());
        let f = f32::from_bits(raw_bits);
        // Exponent bits 0x7f80_0000: normal non-zero floats have exponent in 1..=254,
        // whereas small integers (0..=65535) have exponent == 0 (subnormal).
        let exp = (raw_bits >> 23) & 0xFF;
        if (0x38..=0x90).contains(&exp) && f.is_finite() && (-1.0..=1000.0).contains(&f) {
            return DisplayScanClass::FloatCandidate(f);
        }
        return DisplayScanClass::ScalarI32(words[1]);
    }

    DisplayScanClass::OtherOk {
        bytes: data.len(),
        words: words.into_iter().take(6).collect(),
        preview: extract_utf16_preview(data),
    }
}

/// Formats one `--scan-display` entry line.
#[must_use]
pub fn format_display_scan_entry(tx_code: u32, class: &DisplayScanClass) -> String {
    match class {
        DisplayScanClass::IntArrayCandidate(ids) => {
            format!("  tx={tx_code:>3}  [int[] candidate] ids={ids:?}")
        }
        DisplayScanClass::PointCandidate { width, height } => {
            format!("  tx={tx_code:>3}  [Point candidate] {width}x{height}")
        }
        DisplayScanClass::FloatCandidate(val) => {
            format!("  tx={tx_code:>3}  [float candidate] {val:.3}")
        }
        DisplayScanClass::OneUi9Sentinel { words } => {
            format!(
                "  tx={tx_code:>3}  [ONEUI9_SENTINEL 0x{ONEUI9_SENTINEL_WORD:08x}] words={words:?}"
            )
        }
        DisplayScanClass::SecurityException { preview } => match preview {
            Some(msg) => format!("  tx={tx_code:>3}  [SecurityException] {msg:?}"),
            None => format!("  tx={tx_code:>3}  [SecurityException]"),
        },
        DisplayScanClass::RemoteException { code, preview } => match preview {
            Some(msg) => format!("  tx={tx_code:>3}  [RemoteException({code})] {msg:?}"),
            None => format!("  tx={tx_code:>3}  [RemoteException({code})]"),
        },
        DisplayScanClass::ScalarI32(val) => {
            format!("  tx={tx_code:>3}  ok (i32={val})")
        }
        DisplayScanClass::VoidOk => format!("  tx={tx_code:>3}  ok (void/4B)"),
        DisplayScanClass::Empty(n) => format!("  tx={tx_code:>3}  empty ({n}B)"),
        DisplayScanClass::OtherOk {
            bytes,
            words,
            preview,
        } => match preview {
            Some(msg) => {
                format!("  tx={tx_code:>3}  ok ({bytes}B, words={words:?}, utf16={msg:?})")
            }
            None => format!("  tx={tx_code:>3}  ok ({bytes}B, words={words:?})"),
        },
    }
}

/// Formats the full `--scan-display` report lines for a slice of `(tx_code, Result<class, err>)`.
#[must_use]
pub fn format_display_scan_report(
    range: ScanDisplayRange,
    entries: &[(u32, Result<DisplayScanClass, String>)],
    elapsed_us: u64,
) -> Vec<String> {
    let count = range.end - range.start + 1;
    let mut lines = Vec::with_capacity(entries.len() + 2);
    lines.push(format!(
        "scan-display: {} tx={}..={} ({count} codes, 0 extra args, read-only)",
        parcel::DISPLAY_IFACE,
        range.start,
        range.end
    ));

    let mut int_arrays = Vec::new();
    let mut points = Vec::new();
    let mut floats = Vec::new();
    let mut sentinels = Vec::new();

    for (code, outcome) in entries {
        match outcome {
            Ok(class) => {
                lines.push(format_display_scan_entry(*code, class));
                match class {
                    DisplayScanClass::IntArrayCandidate(ids) => {
                        int_arrays.push(format!("tx={code}:{ids:?}"));
                    }
                    DisplayScanClass::PointCandidate { width, height } => {
                        points.push(format!("tx={code}:{width}x{height}"));
                    }
                    DisplayScanClass::FloatCandidate(v) => {
                        floats.push(format!("tx={code}:{v:.3}"));
                    }
                    DisplayScanClass::OneUi9Sentinel { .. } => {
                        sentinels.push(format!("tx={code}"));
                    }
                    _ => {}
                }
            }
            Err(err) => lines.push(format!("  tx={code:>3}  [error] {err}")),
        }
    }

    let ms_whole = elapsed_us / 1000;
    let ms_frac = (elapsed_us % 1000) / 10;
    lines.push(format!(
        "summary: int[]=[{}] point=[{}] float=[{}] sentinel=[{}] ({ms_whole}.{ms_frac:02} ms)",
        int_arrays.join(", "),
        points.join(", "),
        floats.join(", "),
        sentinels.join(", ")
    ));
    lines
}

fn run_scan_display(range: ScanDisplayRange) -> ExitCode {
    let t0 = Instant::now();
    let client = match BinderClient::open() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("doctor --scan-display failed to open /dev/binder: {err}");
            return ExitCode::FAILURE;
        }
    };
    let count = usize::try_from(range.end - range.start + 1).unwrap_or(0);
    let mut entries = Vec::with_capacity(count);
    for code in range.start..=range.end {
        let outcome = client
            .raw_probe_reply("display", parcel::DISPLAY_IFACE, code, &[])
            .map(|reply| classify_display_scan_reply(&reply))
            .map_err(|err| err.to_string());
        entries.push((code, outcome));
    }
    let lines = format_display_scan_report(range, &entries, elapsed_us(t0));
    for line in lines {
        println!("{line}");
    }
    ExitCode::SUCCESS
}

pub fn run_doctor(args: &[String]) -> ExitCode {
    let opts = match parse_doctor_args(args) {
        Ok(o) => o,
        Err(err) => {
            eprintln!(
                "{err}\nUsage: termux-api-rs doctor [--status | --json | --dump-parcel <svc> [--code <N>] [--arg <i32>] | --scan-display <start>..<end>] [--no-color]"
            );
            return ExitCode::from(2);
        }
    };

    if opts.mode == DoctorMode::Help {
        println!(
            "Usage: termux-api-rs doctor [--status | --json | --dump-parcel <svc> [--code <N>] [--arg <i32>] | --scan-display <start>..<end>] [--no-color]\nVerify Android /dev/binder AIDL compatibility and detect OS update drift."
        );
        return ExitCode::SUCCESS;
    }

    if let DoctorMode::DumpParcel(dump_args) = &opts.mode {
        return run_dump_parcel(dump_args);
    }

    if let DoctorMode::ScanDisplay(range) = opts.mode {
        return run_scan_display(range);
    }

    let caps = detect_term_caps(opts.no_color);
    let total_start = Instant::now();
    let include_extended = opts.mode != DoctorMode::Status;
    let probes = run_probes(include_extended);
    let summary = summarize_probes(&probes);
    let healthy_for_stamp = summary.core_ok && summary.ext_failed.is_empty();
    let fingerprint = read_os_fingerprint();
    let stamp = update_stamp_if_healthy(healthy_for_stamp, fingerprint.as_deref());
    let total_us = elapsed_us(total_start);

    match opts.mode {
        DoctorMode::Help | DoctorMode::DumpParcel(_) | DoctorMode::ScanDisplay(_) => unreachable!(),
        DoctorMode::Status => print_status(&summary, &stamp, caps),
        DoctorMode::Json => print_json(total_us, fingerprint.as_deref(), &stamp, &probes),
        DoctorMode::Full => print_full(total_us, fingerprint.as_deref(), &stamp, &probes, caps),
    }

    if healthy_for_stamp {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DisplayScanClass, DoctorMode, DoctorOptions, DumpParcelArgs, ONEUI9_SENTINEL_WORD,
        ProbeResult, ProbeState, ScanDisplayRange, StampStatus, TermCaps,
        classify_clipboard_probe_error, classify_display_probe_result, classify_display_scan_reply,
        detect_term_caps_from, evaluate_build_stamp, format_audio_probe_detail,
        format_display_probe_detail, format_display_scan_report, format_full_lines, format_json,
        format_parcel_dump, format_status_lines, format_vibrator_probe_detail, json_escape,
        parse_doctor_args, parse_scan_display_range, resolve_dump_target, summarize_probes,
        wrap_hanging,
    };
    use termux_binder::{
        AudioProbe, BinderError, DisplayProbe, RawProbeReply, VibratorProbe, parcel,
    };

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
            oem_drift: Vec::new(),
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
    fn doctor_arg_parser_handles_modes_no_color_dump_parcel_and_rejects_unknown_flags() {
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
            parse_doctor_args(&s(&["--dump-parcel", "display", "--code", "2"])).ok(),
            Some(DoctorOptions {
                mode: DoctorMode::DumpParcel(DumpParcelArgs {
                    service: "display".to_owned(),
                    code: Some(2),
                    words: Vec::new(),
                }),
                no_color: false,
            })
        );
        assert_eq!(
            parse_doctor_args(&s(&[
                "--dump-parcel",
                "display",
                "--code",
                "0x2",
                "--arg",
                "0"
            ]))
            .ok(),
            Some(DoctorOptions {
                mode: DoctorMode::DumpParcel(DumpParcelArgs {
                    service: "display".to_owned(),
                    code: Some(2),
                    words: vec![0],
                }),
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
        assert!(parse_doctor_args(&s(&["--dump-parcel"])).is_err());
        assert!(parse_doctor_args(&s(&["--code", "2"])).is_err());
        assert!(parse_doctor_args(&s(&["--dump-parcel", "display", "--code", "0"])).is_err());
        assert!(parse_doctor_args(&s(&["--dump-parcel", "display", "--json"])).is_err());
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
        let lines = format_status_lines(true, &[], &[], &StampStatus::Unchanged, caps);
        assert_eq!(lines, vec!["✓ termux-api-rs: binder ok (Clip+Power)"]);
        assert_eq!(lines[0].chars().count(), 39);

        let dumb = TermCaps {
            color: false,
            ascii: true,
            width: 44,
        };
        let dumb_lines = format_status_lines(true, &[], &[], &StampStatus::Unchanged, dumb);
        assert_eq!(dumb_lines, vec!["+ termux-api-rs: binder ok (Clip+Power)"]);
        assert_eq!(dumb_lines[0].chars().count(), 39);

        let updated = format_status_lines(
            true,
            &[],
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

    fn sample_oneui9_probes(disp_state: ProbeState, disp_detail: String) -> Vec<ProbeResult> {
        let ok = |name: &'static str, us: u64, detail: &str| ProbeResult {
            name,
            state: ProbeState::Ok,
            elapsed_us: us,
            detail: detail.to_owned(),
        };
        vec![
            ok("binder_open", 72, "/dev/binder v8 mmap ready"),
            ok("service_activity", 60, "android.app.IActivityManager"),
            ok("service_clipboard", 55, "android.content.IClipboard"),
            ok("service_power", 67, "android.os.IPowerManager"),
            ok("iclipboard_read", 120, "null clip"),
            ok(
                "ipower_wakelock",
                190,
                "acquireWakeLock + releaseWakeLock verified",
            ),
            ok(
                "iaudio_service",
                532,
                "android.media.IAudioService (music=5/15 ringer=2)",
            ),
            ProbeResult {
                name: "idisplay_manager",
                state: disp_state,
                elapsed_us: 110,
                detail: disp_detail,
            },
            ok(
                "ivibrator_manager",
                159,
                "android.os.IVibratorManagerService (ids=[0] caps=0x1)",
            ),
        ]
    }

    #[test]
    fn oneui9_display_oem_drift_preserves_core_ok_across_status_full_and_json() {
        let mut raw = parcel::ParcelBuf::new();
        raw.write_i32(0);
        raw.write_i32(0x0042_0001);
        let drift_err = termux_binder::decode_aidl_reply(
            raw.data(),
            "display",
            "getDisplayIds",
            parcel::decode_i32_array_reply,
        )
        .unwrap_err();
        let (st, detail) = classify_display_probe_result(&Err(drift_err));
        assert_eq!(st, ProbeState::OemDrift);
        assert!(detail.contains("oem_drift"));
        assert!(detail.contains("invalid int[] length in parcel"));

        let partial_probe = DisplayProbe {
            interface: parcel::DISPLAY_IFACE.to_owned(),
            display_ids: Vec::new(),
            stable_size: Some((1440, 3120)),
            brightness: Some(0.45),
            oem_drift: vec!["getDisplayIds(tx=2): invalid int[] length in parcel".to_owned()],
        };
        let (disp_state, disp_detail) = classify_display_probe_result(&Ok(partial_probe));
        assert_eq!(disp_state, ProbeState::OemDrift);
        assert!(disp_detail.contains("1440x3120"));
        assert!(disp_detail.contains("oem_drift=[getDisplayIds(tx=2)"));

        let probes = sample_oneui9_probes(disp_state, disp_detail);
        let summary = summarize_probes(&probes);
        assert!(summary.core_ok);
        assert!(!summary.all_ok);
        assert_eq!(summary.core_failed.len(), 0);
        assert_eq!(summary.ext_failed.len(), 0);
        assert_eq!(summary.oem_drift.len(), 1);
        assert_eq!(summary.oem_drift[0].name, "idisplay_manager");

        let caps = TermCaps {
            color: false,
            ascii: false,
            width: 44,
        };
        let status_lines = format_status_lines(
            summary.core_ok,
            &summary.core_failed,
            &summary.oem_drift,
            &StampStatus::Unchanged,
            caps,
        );
        assert_eq!(status_lines[0], "✓ termux-api-rs: core ok (OEM drift)");
        assert!(status_lines[0].chars().count() <= 39);
        assert!(status_lines[1].contains("oem_drift: idisplay_manager"));

        let full_lines = format_full_lines(
            7280,
            Some("samsung/s25u:17/ONEUI9"),
            Some("2026-12-05"),
            &StampStatus::Unchanged,
            false,
            &probes,
            caps,
        );
        assert!(
            full_lines
                .iter()
                .any(|l| l.contains("[DRIFT] idisplay_manager"))
        );
        assert!(
            full_lines
                .iter()
                .any(|l| l.contains("oem_drift: idisplay_manager"))
        );

        let json = format_json(
            7280,
            Some("samsung/s25u:17/ONEUI9"),
            &StampStatus::Unchanged,
            false,
            &probes,
        );
        assert!(json.contains("\"ok\":false"));
        assert!(json.contains("\"core_ok\":true"));
        assert!(json.contains("\"oem_drift\":[\"idisplay_manager\"]"));
        assert!(json.contains("\"name\":\"idisplay_manager\",\"status\":\"oem_drift\""));
    }

    #[test]
    fn dump_parcel_target_resolution_and_formatter_cover_hex_words_and_utf16() {
        let dump_args = DumpParcelArgs {
            service: "display".to_owned(),
            code: None,
            words: Vec::new(),
        };
        let (svc, iface, code, words) = resolve_dump_target(&dump_args);
        assert_eq!(svc, "display");
        assert_eq!(iface, parcel::DISPLAY_IFACE);
        assert_eq!(code, parcel::DISPLAY_GET_DISPLAY_IDS_TX);
        assert_eq!(words, vec![0]);

        let mut payload = parcel::ParcelBuf::new();
        payload.write_i32(0); // NoException
        payload.write_string16("OneUI9Test").expect("s16");
        let reply = RawProbeReply {
            service: "display".to_owned(),
            interface: parcel::DISPLAY_IFACE.to_owned(),
            tx_code: 2,
            exception_code: Some(0),
            data: payload.data().to_vec(),
            handle_count: 0,
        };
        let lines = format_parcel_dump(&reply);
        assert!(lines[0].contains("service=display tx=2"));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("exception=0 (NoException)"))
        );
        assert!(lines.iter().any(|l| l.contains("0000: 00 00 00 00")));
        assert!(lines.iter().any(|l| l.contains("words (i32 LE): [0, 10")));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("utf16 preview: \"OneUI9Test\""))
        );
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
            &[],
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

    fn make_raw_reply(tx_code: u32, words: &[i32]) -> RawProbeReply {
        let mut data = Vec::with_capacity(words.len() * 4);
        for &w in words {
            data.extend_from_slice(&w.to_le_bytes());
        }
        RawProbeReply {
            service: "display".to_owned(),
            interface: parcel::DISPLAY_IFACE.to_owned(),
            tx_code,
            exception_code: words.first().copied(),
            data,
            handle_count: 0,
        }
    }

    #[test]
    fn scan_display_range_parser_enforces_bounds() {
        assert_eq!(
            parse_scan_display_range("1..10"),
            Ok(ScanDisplayRange { start: 1, end: 10 })
        );
        assert_eq!(
            parse_scan_display_range("1..=64"),
            Ok(ScanDisplayRange { start: 1, end: 64 })
        );
        // Reject > 64 codes, zero start, reversed range, or > 512.
        assert!(parse_scan_display_range("1..65").is_err());
        assert!(parse_scan_display_range("0..5").is_err());
        assert!(parse_scan_display_range("10..5").is_err());
        assert!(parse_scan_display_range("500..520").is_err());
        assert!(parse_scan_display_range("not-a-range").is_err());

        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
        assert_eq!(
            parse_doctor_args(&s(&["--scan-display", "1..10"])),
            Ok(DoctorOptions {
                mode: DoctorMode::ScanDisplay(ScanDisplayRange { start: 1, end: 10 }),
                no_color: false,
            })
        );
        assert!(parse_doctor_args(&s(&["--scan-display", "1..10", "--json"])).is_err());
        assert!(parse_doctor_args(&s(&["--scan-display", "1..10", "--code", "2"])).is_err());
    }

    #[test]
    fn classify_display_scan_reply_identifies_all_signatures() {
        assert_eq!(
            classify_display_scan_reply(&make_raw_reply(2, &[0, 1, 0])),
            DisplayScanClass::IntArrayCandidate(vec![0])
        );
        assert_eq!(
            classify_display_scan_reply(&make_raw_reply(2, &[0, 2, 0, 2])),
            DisplayScanClass::IntArrayCandidate(vec![0, 2])
        );
        assert_eq!(
            classify_display_scan_reply(&make_raw_reply(25, &[0, 1, 1080, 2400])),
            DisplayScanClass::PointCandidate {
                width: 1080,
                height: 2400
            }
        );
        let bright_bits = i32::from_ne_bytes(0.5_f32.to_bits().to_ne_bytes());
        assert_eq!(
            classify_display_scan_reply(&make_raw_reply(40, &[0, bright_bits])),
            DisplayScanClass::FloatCandidate(0.5)
        );
        let sentinel = i32::from_ne_bytes(ONEUI9_SENTINEL_WORD.to_ne_bytes());
        assert!(matches!(
            classify_display_scan_reply(&make_raw_reply(2, &[0, sentinel])),
            DisplayScanClass::OneUi9Sentinel { .. }
        ));
        assert!(matches!(
            classify_display_scan_reply(&make_raw_reply(3, &[-1, 0])),
            DisplayScanClass::SecurityException { .. }
        ));
        assert!(matches!(
            classify_display_scan_reply(&make_raw_reply(4, &[-3, 0])),
            DisplayScanClass::RemoteException { code: -3, .. }
        ));
        assert_eq!(
            classify_display_scan_reply(&make_raw_reply(5, &[0, 0])),
            DisplayScanClass::ScalarI32(0)
        );
        assert_eq!(
            classify_display_scan_reply(&make_raw_reply(6, &[0])),
            DisplayScanClass::VoidOk
        );

        let report = format_display_scan_report(
            ScanDisplayRange { start: 1, end: 2 },
            &[
                (1, Ok(DisplayScanClass::VoidOk)),
                (2, Ok(DisplayScanClass::IntArrayCandidate(vec![0]))),
            ],
            1230,
        );
        assert!(report[0].contains("tx=1..=2 (2 codes, 0 extra args, read-only)"));
        assert!(report[2].contains("[int[] candidate] ids=[0]"));
        assert!(report[3].contains("int[]=[tx=2:[0]]"));
    }
}
