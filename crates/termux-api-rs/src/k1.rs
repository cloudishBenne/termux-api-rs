//! Pure-Rust CLI parity for the 25 additional K1 `TermuxRS` API commands
//! (together with `toast`, `notification`, `tts-engines`, and `tts-speak` in `applets.rs`,
//! completing all 29 K1 APIs).

use std::env;
use std::fs;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use termux_ipc::{ApiRequest, invoke_api};

use crate::applets::{MAX_STDIN_BYTES, next_long_opt_value, next_short_opt_value};
use crate::{AppletError, GetoptsResult, fallback_stock, parse_getopts_h};

/// Supported `termux-dialog` widget names (all 10 upstream widgets).
pub const DIALOG_WIDGETS: &[&str] = &[
    "confirm", "checkbox", "counter", "date", "radio", "sheet", "spinner", "speech", "text", "time",
];

fn dispatch_stdout(
    applet: &str,
    req: &ApiRequest,
    args: &[String],
    stdin_bytes: Option<&[u8]>,
) -> Result<(), AppletError> {
    match invoke_api(req) {
        Ok(bytes) => io::stdout()
            .write_all(&bytes)
            .map_err(|err| AppletError::fail(format!("{applet}: stdout write failed: {err}"))),
        Err(err) => fallback_stock(applet, args, stdin_bytes, &err),
    }
}

fn resolve_abs_path(raw: &str) -> String {
    let pb = PathBuf::from(raw);
    if let Ok(canon) = fs::canonicalize(&pb) {
        return canon.to_string_lossy().into_owned();
    }
    if pb.is_absolute() {
        return raw.to_owned();
    }
    env::current_dir().map_or_else(
        |_| raw.to_owned(),
        |cwd| cwd.join(pb).to_string_lossy().into_owned(),
    )
}

fn read_all_stdin_bounded() -> Result<Vec<u8>, AppletError> {
    let mut buf = Vec::new();
    io::stdin()
        .take(MAX_STDIN_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|err| AppletError::fail(format!("stdin read failed: {err}")))?;
    Ok(buf)
}

fn parse_no_arg_applet(applet: &str, args: &[String]) -> Result<bool, AppletError> {
    match parse_getopts_h(applet, args).map_err(AppletError::fail)? {
        GetoptsResult::Help => Ok(true),
        GetoptsResult::Positional([]) => Ok(false),
        GetoptsResult::Positional(_) => {
            Err(AppletError::fail(format!("{applet}: too many arguments")))
        }
    }
}

/// Runs `termux-audio-info`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags or transport failure.
pub fn run_audio_info(args: &[String]) -> Result<(), AppletError> {
    if parse_no_arg_applet("termux-audio-info", args)? {
        println!("Usage: termux-audio-info\nGet information about audio capabilities.");
        return Ok(());
    }
    let req = ApiRequest::new("AudioInfo");
    dispatch_stdout("termux-audio-info", &req, args, None)
}

/// Runs `termux-battery-status`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags or transport failure.
pub fn run_battery_status(args: &[String]) -> Result<(), AppletError> {
    if parse_no_arg_applet("termux-battery-status", args)? {
        println!("Usage: termux-battery-status\nGet the status of the device battery.");
        return Ok(());
    }
    let req = ApiRequest::new("BatteryStatus");
    dispatch_stdout("termux-battery-status", &req, args, None)
}

/// Runs `termux-wifi-connectioninfo`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags or transport failure.
pub fn run_wifi_connectioninfo(args: &[String]) -> Result<(), AppletError> {
    if parse_no_arg_applet("termux-wifi-connectioninfo", args)? {
        println!(
            "Usage: termux-wifi-connectioninfo\nGet information about the current wifi connection."
        );
        return Ok(());
    }
    let req = ApiRequest::new("WifiConnectionInfo");
    dispatch_stdout("termux-wifi-connectioninfo", &req, args, None)
}

/// Parsed `termux-dialog` invocation covering all 10 widgets.
#[derive(Debug, PartialEq, Eq)]
pub enum DialogParse {
    Help,
    ListWidgets,
    Run {
        widget: String,
        title: Option<String>,
        hint: Option<String>,
        multiple_lines: bool,
        password: bool,
        numeric: bool,
        range: Option<[i32; 3]>,
        values: Option<String>,
        date_format: Option<String>,
    },
}

/// Parses `termux-dialog [widget] [options]` with complete 10-widget flag-matrix validation.
///
/// # Errors
/// Returns an error message on unknown widget, invalid flag combination, or malformed range.
#[allow(clippy::too_many_lines)]
pub fn parse_dialog_args(args: &[String]) -> Result<DialogParse, String> {
    let mut idx = 0_usize;
    let widget = match args.first().map(String::as_str) {
        None => "text".to_owned(),
        Some("-h") => return Ok(DialogParse::Help),
        Some("-l") => return Ok(DialogParse::ListWidgets),
        Some(first) if DIALOG_WIDGETS.contains(&first) => {
            idx = 1;
            first.to_owned()
        }
        Some(first) if first.starts_with('-') && first.len() >= 2 => "text".to_owned(),
        Some(other) => {
            return Err(format!("termux-dialog: illegal argument {other:?}"));
        }
    };

    let mut title = None;
    let mut hint = None;
    let mut multiple_lines = false;
    let mut password = false;
    let mut numeric = false;
    let mut range: Option<[i32; 3]> = None;
    let mut values = None;
    let mut date_format = None;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            if idx + 1 < args.len() {
                return Err("termux-dialog: unexpected positional arguments".to_owned());
            }
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            return Err(format!("termux-dialog: unexpected argument {arg:?}"));
        }
        let mut chars = arg[1..].chars();
        while let Some(ch) = chars.next() {
            let rest = chars.as_str();
            match ch {
                'h' => return Ok(DialogParse::Help),
                'l' => return Ok(DialogParse::ListWidgets),
                't' => {
                    title = Some(next_short_opt_value(
                        "termux-dialog",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                    break;
                }
                'i' => {
                    hint = Some(next_short_opt_value(
                        "termux-dialog",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                    break;
                }
                'm' => multiple_lines = true,
                'p' => password = true,
                'n' => numeric = true,
                'r' => {
                    let raw = next_short_opt_value("termux-dialog", ch, rest, args, &mut idx)?;
                    let parts: Vec<&str> = raw.split(',').collect();
                    if parts.len() != 3 {
                        return Err(
                            "termux-dialog: -r requires exactly 3 comma-separated integers (min,max,start)"
                                .to_owned(),
                        );
                    }
                    let a = parts[0].trim().parse::<i32>().map_err(|_| {
                        format!("termux-dialog: invalid range integer {:?}", parts[0])
                    })?;
                    let b = parts[1].trim().parse::<i32>().map_err(|_| {
                        format!("termux-dialog: invalid range integer {:?}", parts[1])
                    })?;
                    let s = parts[2].trim().parse::<i32>().map_err(|_| {
                        format!("termux-dialog: invalid range integer {:?}", parts[2])
                    })?;
                    range = Some([a, b, s]);
                    break;
                }
                'v' => {
                    values = Some(next_short_opt_value(
                        "termux-dialog",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                    break;
                }
                'd' => {
                    date_format = Some(next_short_opt_value(
                        "termux-dialog",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                    break;
                }
                other => return Err(format!("termux-dialog: illegal option -{other}")),
            }
        }
        idx += 1;
    }

    validate_dialog_matrix(
        &widget,
        DialogFlagBits {
            hint: hint.is_some(),
            multi_line: multiple_lines,
            password,
            numeric,
            range: range.is_some(),
            values: values.is_some(),
            date_fmt: date_format.is_some(),
        },
    )?;

    Ok(DialogParse::Run {
        widget,
        title,
        hint,
        multiple_lines,
        password,
        numeric,
        range,
        values,
        date_format,
    })
}

#[derive(Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
struct DialogFlagBits {
    hint: bool,
    multi_line: bool,
    password: bool,
    numeric: bool,
    range: bool,
    values: bool,
    date_fmt: bool,
}

fn validate_dialog_matrix(widget: &str, f: DialogFlagBits) -> Result<(), String> {
    if f.multi_line && f.numeric {
        return Err("termux-dialog: -m and -n cannot be combined".to_owned());
    }
    let allowed: &[&str] = match widget {
        "text" => &["-i", "-m", "-p", "-n"],
        "confirm" | "speech" => &["-i"],
        "counter" => &["-i", "-r"],
        "date" => &["-d"],
        "time" => &[],
        "checkbox" | "radio" | "sheet" | "spinner" => {
            if !f.values {
                return Err(format!(
                    "termux-dialog: widget '{widget}' requires -v <values>"
                ));
            }
            &["-v"]
        }
        _ => return Err(format!("termux-dialog: unknown widget '{widget}'")),
    };
    let present = [
        ("-i", f.hint),
        ("-m", f.multi_line),
        ("-p", f.password),
        ("-n", f.numeric),
        ("-r", f.range),
        ("-v", f.values),
        ("-d", f.date_fmt),
    ];
    for (flag, is_set) in present {
        if is_set && !allowed.contains(&flag) {
            return Err(format!(
                "termux-dialog: {flag} is not valid for widget '{widget}'"
            ));
        }
    }
    Ok(())
}

/// Builds an [`ApiRequest`] from a parsed [`DialogParse::Run`].
#[must_use]
pub fn build_dialog_request(parsed: &DialogParse) -> Option<ApiRequest> {
    let DialogParse::Run {
        widget,
        title,
        hint,
        multiple_lines,
        password,
        numeric,
        range,
        values,
        date_format,
    } = parsed
    else {
        return None;
    };
    let mut req = ApiRequest::new("Dialog")
        .extra_str("input_method", widget)
        .timeout(Duration::from_secs(300));
    if let Some(t) = title {
        req = req.extra_str("input_title", t);
    }
    if let Some(h) = hint {
        req = req.extra_str("input_hint", h);
    }
    if *multiple_lines {
        req = req.extra_bool("multiple_lines", true);
    }
    if *password {
        req = req.extra_bool("password", true);
    }
    if *numeric {
        req = req.extra_bool("numeric", true);
    }
    if let Some(r) = range {
        req = req.extra_int_array("input_range", r);
    }
    if let Some(v) = values {
        req = req.extra_str("input_values", v);
    }
    if let Some(d) = date_format {
        req = req.extra_str("date_format", d);
    }
    Some(req)
}

/// Runs `termux-dialog`.
///
/// # Errors
/// Returns [`AppletError`] on invalid widget/flags or transport failure.
pub fn run_dialog(args: &[String]) -> Result<(), AppletError> {
    let parsed = parse_dialog_args(args).map_err(AppletError::fail)?;
    match &parsed {
        DialogParse::Help => {
            println!(
                "Usage: termux-dialog [widget] [options]\nShow a user input dialog.\n  -h  show help\n  -l  list widgets\nWidgets: confirm, checkbox, counter, date, radio, sheet, spinner, speech, text, time"
            );
            Ok(())
        }
        DialogParse::ListWidgets => {
            for w in DIALOG_WIDGETS {
                println!("{w}");
            }
            Ok(())
        }
        DialogParse::Run { .. } => {
            let req = build_dialog_request(&parsed)
                .ok_or_else(|| AppletError::fail("termux-dialog: internal request build error"))?;
            dispatch_stdout("termux-dialog", &req, args, None)
        }
    }
}

/// Parsed `termux-fingerprint` arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum FingerprintParse {
    Help,
    Run {
        title: Option<String>,
        description: Option<String>,
        subtitle: Option<String>,
        cancel: Option<String>,
    },
}

/// Parses `termux-fingerprint [-h] [-t title] [-d description] [-s subtitle] [-c cancel]`.
///
/// # Errors
/// Returns an error string on unknown options or missing values.
pub fn parse_fingerprint_args(args: &[String]) -> Result<FingerprintParse, String> {
    let mut title = None;
    let mut description = None;
    let mut subtitle = None;
    let mut cancel = None;
    let mut idx = 0_usize;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let mut chars = arg[1..].chars();
        if let Some(ch) = chars.next() {
            let rest = chars.as_str();
            match ch {
                'h' => return Ok(FingerprintParse::Help),
                't' => {
                    title = Some(next_short_opt_value(
                        "termux-fingerprint",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                }
                'd' => {
                    description = Some(next_short_opt_value(
                        "termux-fingerprint",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                }
                's' => {
                    subtitle = Some(next_short_opt_value(
                        "termux-fingerprint",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                }
                'c' => {
                    cancel = Some(next_short_opt_value(
                        "termux-fingerprint",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                }
                other => return Err(format!("termux-fingerprint: illegal option -{other}")),
            }
        }
        idx += 1;
    }

    Ok(FingerprintParse::Run {
        title,
        description,
        subtitle,
        cancel,
    })
}

/// Runs `termux-fingerprint`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags or transport failure.
pub fn run_fingerprint(args: &[String]) -> Result<(), AppletError> {
    let (title, description, subtitle, cancel) = match parse_fingerprint_args(args)
        .map_err(AppletError::fail)?
    {
        FingerprintParse::Help => {
            println!(
                "Usage: termux-fingerprint [-t title] [-d description] [-s subtitle] [-c cancel]\nUse fingerprint / biometric sensor to authenticate."
            );
            return Ok(());
        }
        FingerprintParse::Run {
            title,
            description,
            subtitle,
            cancel,
        } => (title, description, subtitle, cancel),
    };
    let mut req = ApiRequest::new("Fingerprint").timeout(Duration::from_secs(30));
    if let Some(v) = title {
        req = req.extra_str("title", &v);
    }
    if let Some(v) = description {
        req = req.extra_str("description", &v);
    }
    if let Some(v) = subtitle {
        req = req.extra_str("subtitle", &v);
    }
    if let Some(v) = cancel {
        req = req.extra_str("cancel", &v);
    }
    dispatch_stdout("termux-fingerprint", &req, args, None)
}

fn parse_bool_arg(applet: &str, flag: &str, val: &str) -> Result<bool, String> {
    match val.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(format!(
            "{applet}: {flag} expects true or false, got {val:?}"
        )),
    }
}

/// Parsed `termux-job-scheduler` arguments.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct JobSchedulerSpec {
    pub pending: bool,
    pub cancel_all: bool,
    pub cancel: bool,
    pub script: Option<String>,
    pub job_id: Option<i32>,
    pub period_ms: Option<i64>,
    pub network: Option<String>,
    pub battery_not_low: Option<bool>,
    pub storage_not_low: Option<bool>,
    pub charging: Option<bool>,
    pub persisted: Option<bool>,
    pub idle: Option<bool>,
    pub trigger_content_uri: Option<String>,
    pub trigger_content_flag: Option<i32>,
}

/// Result of parsing `termux-job-scheduler`.
#[derive(Debug, PartialEq, Eq)]
pub enum JobSchedulerParse {
    Help,
    Run(JobSchedulerSpec),
}

/// Parses `termux-job-scheduler` options including `--idle` and typed `--trigger-content-flag`.
///
/// # Errors
/// Returns an error string on unknown options, invalid values, or extra positional arguments.
#[allow(clippy::too_many_lines)]
pub fn parse_job_scheduler_args(args: &[String]) -> Result<JobSchedulerParse, String> {
    let mut spec = JobSchedulerSpec::default();
    let mut idx = 0_usize;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            if idx + 1 < args.len() {
                return Err("termux-job-scheduler: unexpected positional arguments".to_owned());
            }
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = long
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            let full = if inline.is_some() {
                format!("--{name}")
            } else {
                arg.clone()
            };
            match full.as_str() {
                "--help" => return Ok(JobSchedulerParse::Help),
                "--pending" => spec.pending = true,
                "--cancel-all" => spec.cancel_all = true,
                "--cancel" => spec.cancel = true,
                "--script" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    spec.script = Some(resolve_abs_path(&v));
                }
                "--job-id" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    spec.job_id =
                        Some(v.parse::<i32>().map_err(|_| {
                            format!("termux-job-scheduler: invalid --job-id {v:?}")
                        })?);
                }
                "--period-ms" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    let ms = v
                        .parse::<i64>()
                        .map_err(|_| format!("termux-job-scheduler: invalid --period-ms {v:?}"))?;
                    if ms < 0 {
                        return Err("termux-job-scheduler: --period-ms must be >= 0".to_owned());
                    }
                    spec.period_ms = Some(ms);
                }
                "--network" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    if !matches!(
                        v.as_str(),
                        "any" | "unmetered" | "cellular" | "not_roaming" | "none"
                    ) {
                        return Err(format!(
                            "termux-job-scheduler: invalid --network {v:?} (expected any, unmetered, cellular, not_roaming, or none)"
                        ));
                    }
                    spec.network = Some(v);
                }
                "--battery-not-low" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    spec.battery_not_low = Some(parse_bool_arg("termux-job-scheduler", &full, &v)?);
                }
                "--storage-not-low" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    spec.storage_not_low = Some(parse_bool_arg("termux-job-scheduler", &full, &v)?);
                }
                "--charging" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    spec.charging = Some(parse_bool_arg("termux-job-scheduler", &full, &v)?);
                }
                "--persisted" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    spec.persisted = Some(parse_bool_arg("termux-job-scheduler", &full, &v)?);
                }
                "--idle" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    spec.idle = Some(parse_bool_arg("termux-job-scheduler", &full, &v)?);
                }
                "--trigger-content-uri" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    spec.trigger_content_uri = Some(v);
                }
                "--trigger-content-flag" => {
                    let v =
                        next_long_opt_value("termux-job-scheduler", &full, inline, args, &mut idx)?;
                    spec.trigger_content_flag = Some(v.parse::<i32>().map_err(|_| {
                        format!("termux-job-scheduler: invalid --trigger-content-flag {v:?}")
                    })?);
                }
                other => return Err(format!("termux-job-scheduler: unrecognized option {other}")),
            }
            idx += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let mut chars = arg[1..].chars();
            while let Some(ch) = chars.next() {
                let rest = chars.as_str();
                match ch {
                    'h' => return Ok(JobSchedulerParse::Help),
                    'p' => spec.pending = true,
                    's' => {
                        let v =
                            next_short_opt_value("termux-job-scheduler", ch, rest, args, &mut idx)?;
                        spec.script = Some(resolve_abs_path(&v));
                        break;
                    }
                    other => return Err(format!("termux-job-scheduler: invalid option -{other}")),
                }
            }
            idx += 1;
            continue;
        }
        return Err(format!(
            "termux-job-scheduler: unexpected positional argument {arg:?}"
        ));
    }

    Ok(JobSchedulerParse::Run(spec))
}

/// Runs `termux-job-scheduler`.
///
/// # Errors
/// Returns [`AppletError`] on invalid options or transport failure.
pub fn run_job_scheduler(args: &[String]) -> Result<(), AppletError> {
    let spec = match parse_job_scheduler_args(args).map_err(AppletError::fail)? {
        JobSchedulerParse::Help => {
            println!(
                "Usage: termux-job-scheduler [options]\nSchedule a Termux script to run later.\n  -p/--pending               list pending jobs\n  --cancel-all               cancel all pending jobs\n  --cancel                   cancel job given by --job-id\n  -s/--script path           script path\n  --job-id int               job id\n  --period-ms int            periodic interval in ms\n  --network type             any|unmetered|cellular|not_roaming|none\n  --battery-not-low bool     require battery not low (default true)\n  --storage-not-low bool     require storage not low\n  --charging bool            require charging\n  --persisted bool           persist across reboots\n  --idle bool                require device idle\n  --trigger-content-uri uri  content URI trigger\n  --trigger-content-flag int content trigger flags"
            );
            return Ok(());
        }
        JobSchedulerParse::Run(s) => s,
    };

    let mut req = ApiRequest::new("JobScheduler");
    if spec.pending {
        req = req.extra_bool("pending", true);
    }
    if spec.cancel_all {
        req = req.extra_bool("cancel_all", true);
    }
    if spec.cancel {
        req = req.extra_bool("cancel", true);
    }
    if let Some(ref s) = spec.script {
        req = req.extra_str("script", s);
    }
    if let Some(id) = spec.job_id {
        req = req.extra_int("job_id", i64::from(id));
    }
    if let Some(ms) = spec.period_ms {
        req = req.extra_int("period_ms", ms);
    }
    if let Some(ref n) = spec.network {
        req = req.extra_str("network", n);
    }
    if let Some(b) = spec.battery_not_low {
        req = req.extra_bool("battery_not_low", b);
    }
    if let Some(b) = spec.storage_not_low {
        req = req.extra_bool("storage_not_low", b);
    }
    if let Some(b) = spec.charging {
        req = req.extra_bool("charging", b);
    }
    if let Some(b) = spec.persisted {
        req = req.extra_bool("persisted", b);
    }
    if let Some(b) = spec.idle {
        req = req.extra_bool("idle", b);
    }
    if let Some(ref u) = spec.trigger_content_uri {
        req = req.extra_str("trigger_content_uri", u);
    }
    if let Some(f) = spec.trigger_content_flag {
        req = req.extra_int("trigger_content_flag", i64::from(f));
    }
    dispatch_stdout("termux-job-scheduler", &req, args, None)
}

/// Parsed `termux-keystore` subcommand.
#[derive(Debug, PartialEq, Eq)]
pub enum KeystoreParse {
    Help,
    List {
        detailed: bool,
    },
    Delete {
        alias: String,
    },
    Generate {
        alias: String,
        algorithm: String,
        size: i32,
        curve: Option<String>,
        validity: i32,
    },
    Sign {
        alias: String,
        algorithm: String,
    },
    Verify {
        alias: String,
        algorithm: String,
        signature_path: String,
    },
}

fn parse_keystore_generate(rest: &[String]) -> Result<KeystoreParse, String> {
    let Some(alias) = rest.first() else {
        return Err(
            "termux-keystore generate: expected <alias> [-a RSA|EC] [-s size] [-u validity]"
                .to_owned(),
        );
    };
    let mut algorithm = "RSA".to_owned();
    let mut size_opt: Option<i32> = None;
    let mut validity = 0_i32;
    let mut idx = 1_usize;
    while idx < rest.len() {
        let arg = &rest[idx];
        if !arg.starts_with('-') || arg == "-" {
            return Err(format!("termux-keystore generate: unexpected arg {arg:?}"));
        }
        let mut chars = arg[1..].chars();
        if let Some(ch) = chars.next() {
            let tail = chars.as_str();
            match ch {
                'a' => {
                    let val = next_short_opt_value("termux-keystore", ch, tail, rest, &mut idx)?;
                    if !matches!(val.as_str(), "RSA" | "EC") {
                        return Err(format!(
                            "termux-keystore generate: algorithm must be RSA or EC, got {val:?}"
                        ));
                    }
                    algorithm = val;
                }
                's' => {
                    let raw = next_short_opt_value("termux-keystore", ch, tail, rest, &mut idx)?;
                    size_opt =
                        Some(raw.parse::<i32>().map_err(|_| {
                            format!("termux-keystore generate: invalid size {raw:?}")
                        })?);
                }
                'u' => {
                    let raw = next_short_opt_value("termux-keystore", ch, tail, rest, &mut idx)?;
                    validity = raw.parse::<i32>().ok().filter(|&v| v >= 0).ok_or_else(|| {
                        format!("termux-keystore generate: invalid validity {raw:?}")
                    })?;
                }
                other => {
                    return Err(format!("termux-keystore generate: illegal option -{other}"));
                }
            }
        }
        idx += 1;
    }
    let (size, curve) = if algorithm == "RSA" {
        let s = size_opt.unwrap_or(2048);
        if !matches!(s, 2048 | 3072 | 4096) {
            return Err(format!(
                "termux-keystore generate: RSA size must be 2048, 3072, or 4096, got {s}"
            ));
        }
        (s, None)
    } else {
        let s = size_opt.unwrap_or(256);
        let c = match s {
            256 => "secp256r1",
            384 => "secp384r1",
            521 => "secp521r1",
            _ => {
                return Err(format!(
                    "termux-keystore generate: EC size must be 256, 384, or 521, got {s}"
                ));
            }
        };
        (s, Some(c.to_owned()))
    };
    Ok(KeystoreParse::Generate {
        alias: alias.clone(),
        algorithm,
        size,
        curve,
        validity,
    })
}

/// Parses `termux-keystore <list|delete|generate|sign|verify> ...`.
///
/// # Errors
/// Returns an error string on invalid subcommand arguments or unsupported algorithm/key size.
pub fn parse_keystore_args(args: &[String]) -> Result<KeystoreParse, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Ok(KeystoreParse::Help);
    };
    let rest = &args[1..];
    match sub {
        "list" => {
            let mut detailed = false;
            for arg in rest {
                match arg.as_str() {
                    "-d" => detailed = true,
                    "-h" => return Ok(KeystoreParse::Help),
                    other => return Err(format!("termux-keystore list: invalid option {other:?}")),
                }
            }
            Ok(KeystoreParse::List { detailed })
        }
        "delete" => {
            let [alias] = rest else {
                return Err("termux-keystore delete: expected <alias>".to_owned());
            };
            Ok(KeystoreParse::Delete {
                alias: alias.clone(),
            })
        }
        "generate" => parse_keystore_generate(rest),
        "sign" => {
            let [alias, algorithm] = rest else {
                return Err("termux-keystore sign: expected <alias> <algorithm>".to_owned());
            };
            Ok(KeystoreParse::Sign {
                alias: alias.clone(),
                algorithm: algorithm.clone(),
            })
        }
        "verify" => {
            let [alias, algorithm, sig] = rest else {
                return Err(
                    "termux-keystore verify: expected <alias> <algorithm> <signature-file>"
                        .to_owned(),
                );
            };
            Ok(KeystoreParse::Verify {
                alias: alias.clone(),
                algorithm: algorithm.clone(),
                signature_path: resolve_abs_path(sig),
            })
        }
        _ => Ok(KeystoreParse::Help),
    }
}

/// Runs `termux-keystore`.
///
/// # Errors
/// Returns [`AppletError`] on invalid subcommand arguments or transport failure.
pub fn run_keystore(args: &[String]) -> Result<(), AppletError> {
    match parse_keystore_args(args).map_err(AppletError::fail)? {
        KeystoreParse::Help => {
            println!(
                "Usage: termux-keystore <list|delete|generate|sign|verify> ...\nManage keys in the Android Keystore."
            );
            Ok(())
        }
        KeystoreParse::List { detailed } => {
            let mut req = ApiRequest::new("Keystore").extra_str("command", "list");
            if detailed {
                req = req.extra_bool("detailed", true);
            }
            dispatch_stdout("termux-keystore", &req, args, None)
        }
        KeystoreParse::Delete { alias } => {
            let req = ApiRequest::new("Keystore")
                .extra_str("command", "delete")
                .extra_str("alias", &alias);
            dispatch_stdout("termux-keystore", &req, args, None)
        }
        KeystoreParse::Generate {
            alias,
            algorithm,
            size,
            curve,
            validity,
        } => {
            let digests = vec![
                "NONE".to_owned(),
                "SHA-1".to_owned(),
                "SHA-256".to_owned(),
                "SHA-384".to_owned(),
                "SHA-512".to_owned(),
            ];
            let mut req = ApiRequest::new("Keystore")
                .extra_str("command", "generate")
                .extra_str("alias", &alias)
                .extra_str("algorithm", &algorithm)
                .extra_int("purposes", 12)
                .extra_str_array("digests", &digests)
                .extra_int("size", i64::from(size))
                .extra_int("validity", i64::from(validity));
            if let Some(c) = curve {
                req = req.extra_str("curve", &c);
            }
            dispatch_stdout("termux-keystore", &req, args, None)
        }
        KeystoreParse::Sign { alias, algorithm } => {
            let payload = read_all_stdin_bounded()?;
            let req = ApiRequest::new("Keystore")
                .extra_str("command", "sign")
                .extra_str("alias", &alias)
                .extra_str("algorithm", &algorithm)
                .stdin_payload(payload.clone());
            dispatch_stdout("termux-keystore", &req, args, Some(&payload))
        }
        KeystoreParse::Verify {
            alias,
            algorithm,
            signature_path,
        } => {
            let payload = read_all_stdin_bounded()?;
            let req = ApiRequest::new("Keystore")
                .extra_str("command", "verify")
                .extra_str("alias", &alias)
                .extra_str("algorithm", &algorithm)
                .extra_str("signature", &signature_path)
                .stdin_payload(payload.clone());
            dispatch_stdout("termux-keystore", &req, args, Some(&payload))
        }
    }
}

/// Parsed `termux-location` arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum LocationParse {
    Help,
    Run { provider: String, request: String },
}

/// Parses `termux-location [-h] [-p gps|network|passive|fused] [-r once|last|updates]`.
///
/// # Errors
/// Returns an error string on unsupported provider/request or unexpected positional arguments.
pub fn parse_location_args(args: &[String]) -> Result<LocationParse, String> {
    let mut provider = "gps".to_owned();
    let mut request = "once".to_owned();
    let mut idx = 0_usize;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            idx += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let mut chars = arg[1..].chars();
        if let Some(ch) = chars.next() {
            let rest = chars.as_str();
            match ch {
                'h' => return Ok(LocationParse::Help),
                'p' => {
                    let v = next_short_opt_value("termux-location", ch, rest, args, &mut idx)?;
                    if !matches!(v.as_str(), "gps" | "network" | "passive" | "fused") {
                        return Err(format!("termux-location: Unsupported provider: '{v}'"));
                    }
                    provider = v;
                }
                'r' => {
                    let v = next_short_opt_value("termux-location", ch, rest, args, &mut idx)?;
                    if !matches!(v.as_str(), "once" | "last" | "updates") {
                        return Err(format!("termux-location: Unsupported request: '{v}'"));
                    }
                    request = v;
                }
                other => return Err(format!("termux-location: illegal option -{other}")),
            }
        }
        idx += 1;
    }

    if idx < args.len() {
        return Err("termux-location: too many arguments".to_owned());
    }
    Ok(LocationParse::Run { provider, request })
}

/// Runs `termux-location`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags or transport failure.
pub fn run_location(args: &[String]) -> Result<(), AppletError> {
    let (provider, request) = match parse_location_args(args).map_err(AppletError::fail)? {
        LocationParse::Help => {
            println!(
                "Usage: termux-location [-p provider] [-r request]\nGet the device location.\n  -p provider  location provider [gps/network/passive/fused] (default: gps)\n  -r request   kind of request to make [once/last/updates] (default: once)"
            );
            return Ok(());
        }
        LocationParse::Run { provider, request } => (provider, request),
    };
    let req = ApiRequest::new("Location")
        .extra_str("provider", &provider)
        .extra_str("request", &request)
        .timeout(Duration::from_secs(35));
    dispatch_stdout("termux-location", &req, args, None)
}

/// Parsed `termux-media-scan` arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum MediaScanParse {
    Help,
    Run {
        recursive: bool,
        verbose: bool,
        paths: Vec<String>,
    },
}

/// Parses `termux-media-scan [-h] [-r] [-v] <file>...`.
///
/// # Errors
/// Returns an error string on unknown flags or missing file paths.
pub fn parse_media_scan_args(args: &[String]) -> Result<MediaScanParse, String> {
    let mut recursive = false;
    let mut verbose = false;
    let mut idx = 0_usize;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            idx += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        for ch in arg[1..].chars() {
            match ch {
                'h' => return Ok(MediaScanParse::Help),
                'r' => recursive = true,
                'v' => verbose = true,
                other => return Err(format!("termux-media-scan: illegal option -{other}")),
            }
        }
        idx += 1;
    }

    if idx >= args.len() {
        return Err("termux-media-scan: no files specified".to_owned());
    }
    let paths = args[idx..].iter().map(|p| resolve_abs_path(p)).collect();
    Ok(MediaScanParse::Run {
        recursive,
        verbose,
        paths,
    })
}

/// Runs `termux-media-scan`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags or transport failure.
pub fn run_media_scan(args: &[String]) -> Result<(), AppletError> {
    let (recursive, verbose, paths) = match parse_media_scan_args(args)
        .map_err(AppletError::fail)?
    {
        MediaScanParse::Help => {
            println!(
                "Usage: termux-media-scan [-r] [-v] <file>...\nMakes system media scanner aware of file changes."
            );
            return Ok(());
        }
        MediaScanParse::Run {
            recursive,
            verbose,
            paths,
        } => (recursive, verbose, paths),
    };
    let mut req = ApiRequest::new("MediaScanner").extra_str_array("paths", &paths);
    if recursive {
        req = req.extra_bool("recursive", true);
    }
    if verbose {
        req = req.extra_bool("verbose", true);
    }
    dispatch_stdout("termux-media-scan", &req, args, None)
}

/// Parsed `termux-notification-channel` arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum NotificationChannelParse {
    Help,
    Create { id: String, name: String },
    Delete { id: String },
}

/// Parses `termux-notification-channel [-d <id> | <id> <name>]`.
///
/// # Errors
/// Returns an error string on missing/extra arguments or illegal options.
pub fn parse_notification_channel_args(
    args: &[String],
) -> Result<NotificationChannelParse, String> {
    let mut delete_id: Option<String> = None;
    let mut idx = 0_usize;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            idx += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let mut chars = arg[1..].chars();
        if let Some(ch) = chars.next() {
            let rest = chars.as_str();
            match ch {
                'h' => return Ok(NotificationChannelParse::Help),
                'd' => {
                    delete_id = Some(next_short_opt_value(
                        "termux-notification-channel",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                }
                other => {
                    return Err(format!(
                        "termux-notification-channel: illegal option -{other}"
                    ));
                }
            }
        }
        idx += 1;
    }

    let pos = &args[idx..];
    if let Some(id) = delete_id {
        if !pos.is_empty() {
            return Err("termux-notification-channel: too many arguments for -d".to_owned());
        }
        return Ok(NotificationChannelParse::Delete { id });
    }
    match pos {
        [id, name] => Ok(NotificationChannelParse::Create {
            id: id.clone(),
            name: name.clone(),
        }),
        _ => Err(
            "Usage: termux-notification-channel [-d <channel-id>] | <channel-id> <channel-name>"
                .to_owned(),
        ),
    }
}

/// Runs `termux-notification-channel`.
///
/// # Errors
/// Returns [`AppletError`] on invalid arguments or transport failure.
pub fn run_notification_channel(args: &[String]) -> Result<(), AppletError> {
    match parse_notification_channel_args(args).map_err(AppletError::fail)? {
        NotificationChannelParse::Help => {
            println!(
                "Usage: termux-notification-channel <channel-id> <channel-name>\n       termux-notification-channel -d <channel-id>\nCreate or delete a notification channel."
            );
            Ok(())
        }
        NotificationChannelParse::Create { id, name } => {
            let req = ApiRequest::new("NotificationChannel")
                .extra_str("id", &id)
                .extra_str("name", &name);
            dispatch_stdout("termux-notification-channel", &req, args, None)
        }
        NotificationChannelParse::Delete { id } => {
            let req = ApiRequest::new("NotificationChannel")
                .extra_bool("delete", true)
                .extra_str("id", &id);
            dispatch_stdout("termux-notification-channel", &req, args, None)
        }
    }
}

/// Runs `termux-notification-remove`.
///
/// # Errors
/// Returns [`AppletError`] on wrong argument count or transport failure.
pub fn run_notification_remove(args: &[String]) -> Result<(), AppletError> {
    let pos = match parse_getopts_h("termux-notification-remove", args)
        .map_err(AppletError::fail)?
    {
        GetoptsResult::Help => {
            println!(
                "Usage: termux-notification-remove <notification-id>\nRemove a notification previously shown with termux-notification --id."
            );
            return Ok(());
        }
        GetoptsResult::Positional(p) => p,
    };
    let [id] = pos else {
        return Err(AppletError::fail(
            "termux-notification-remove: expected exactly 1 notification id",
        ));
    };
    let req = ApiRequest::new("NotificationRemove").extra_str("id", id);
    dispatch_stdout("termux-notification-remove", &req, args, None)
}

/// Default MIME type used by `termux-saf-create` when `-t` is omitted or empty.
pub const DEFAULT_SAF_MIME: &str = "application/octet-stream";

/// Directory MIME type used by `termux-saf-mkdir`.
pub const SAF_DIRECTORY_MIME: &str = "vnd.android.document/directory";

/// Parsed `termux-saf-create` arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum SafCreateParse {
    Help,
    Run {
        tree_uri: String,
        filename: String,
        mime_type: String,
    },
}

/// Parses `termux-saf-create [-h] [-t mime-type] <folder-uri> <filename>`.
///
/// Fixes upstream's `""`-MIME defect by defaulting empty/omitted `-t` to
/// `"application/octet-stream"`.
///
/// # Errors
/// Returns an error string on unknown flags or wrong positional count.
pub fn parse_saf_create_args(args: &[String]) -> Result<SafCreateParse, String> {
    let mut mime = DEFAULT_SAF_MIME.to_owned();
    let mut idx = 0_usize;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            idx += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let mut chars = arg[1..].chars();
        if let Some(ch) = chars.next() {
            let rest = chars.as_str();
            match ch {
                'h' => return Ok(SafCreateParse::Help),
                't' => {
                    let val = next_short_opt_value("termux-saf-create", ch, rest, args, &mut idx)?;
                    mime = if val.is_empty() {
                        DEFAULT_SAF_MIME.to_owned()
                    } else {
                        val
                    };
                }
                other => return Err(format!("termux-saf-create: illegal option -{other}")),
            }
        }
        idx += 1;
    }

    let [tree_uri, filename] = &args[idx..] else {
        return Err("termux-saf-create: expected <folder-uri> <filename>".to_owned());
    };
    Ok(SafCreateParse::Run {
        tree_uri: tree_uri.clone(),
        filename: filename.clone(),
        mime_type: mime,
    })
}

/// Runs `termux-saf-managedir`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags or transport failure.
pub fn run_saf_managedir(args: &[String]) -> Result<(), AppletError> {
    if parse_no_arg_applet("termux-saf-managedir", args)? {
        println!("Usage: termux-saf-managedir\nSelect a folder to manage via SAF.");
        return Ok(());
    }
    let req = ApiRequest::new("SAF")
        .extra_str("safmethod", "manageDocumentTree")
        .timeout(Duration::from_secs(300));
    dispatch_stdout("termux-saf-managedir", &req, args, None)
}

/// Runs `termux-saf-dirs`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags or transport failure.
pub fn run_saf_dirs(args: &[String]) -> Result<(), AppletError> {
    if parse_no_arg_applet("termux-saf-dirs", args)? {
        println!("Usage: termux-saf-dirs\nList SAF-managed folder URIs as JSON.");
        return Ok(());
    }
    let req = ApiRequest::new("SAF").extra_str("safmethod", "getManagedDocumentTrees");
    dispatch_stdout("termux-saf-dirs", &req, args, None)
}

/// Runs `termux-saf-ls`.
///
/// # Errors
/// Returns [`AppletError`] on wrong argument count or transport failure.
pub fn run_saf_ls(args: &[String]) -> Result<(), AppletError> {
    let pos = match parse_getopts_h("termux-saf-ls", args).map_err(AppletError::fail)? {
        GetoptsResult::Help => {
            println!("Usage: termux-saf-ls <folder-uri>\nList files in a SAF folder.");
            return Ok(());
        }
        GetoptsResult::Positional(p) => p,
    };
    let [tree_uri] = pos else {
        return Err(AppletError::fail("termux-saf-ls: expected <folder-uri>"));
    };
    let req = ApiRequest::new("SAF")
        .extra_str("safmethod", "listDirectory")
        .extra_str("treeuri", tree_uri);
    dispatch_stdout("termux-saf-ls", &req, args, None)
}

/// Runs `termux-saf-stat`.
///
/// # Errors
/// Returns [`AppletError`] on wrong argument count or transport failure.
pub fn run_saf_stat(args: &[String]) -> Result<(), AppletError> {
    let pos = match parse_getopts_h("termux-saf-stat", args).map_err(AppletError::fail)? {
        GetoptsResult::Help => {
            println!("Usage: termux-saf-stat <uri>\nReturn SAF metadata JSON for a URI.");
            return Ok(());
        }
        GetoptsResult::Positional(p) => p,
    };
    let [uri] = pos else {
        return Err(AppletError::fail("termux-saf-stat: expected <uri>"));
    };
    let req = ApiRequest::new("SAF")
        .extra_str("safmethod", "statURI")
        .extra_str("uri", uri);
    dispatch_stdout("termux-saf-stat", &req, args, None)
}

/// Runs `termux-saf-create`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags or transport failure.
pub fn run_saf_create(args: &[String]) -> Result<(), AppletError> {
    let (tree_uri, filename, mime_type) = match parse_saf_create_args(args)
        .map_err(AppletError::fail)?
    {
        SafCreateParse::Help => {
            println!(
                "Usage: termux-saf-create [-t mime-type] <folder-uri> <filename>\nCreate a file via SAF."
            );
            return Ok(());
        }
        SafCreateParse::Run {
            tree_uri,
            filename,
            mime_type,
        } => (tree_uri, filename, mime_type),
    };
    let req = ApiRequest::new("SAF")
        .extra_str("safmethod", "createDocument")
        .extra_str("treeuri", &tree_uri)
        .extra_str("filename", &filename)
        .extra_str("mimetype", &mime_type);
    dispatch_stdout("termux-saf-create", &req, args, None)
}

/// Runs `termux-saf-mkdir`.
///
/// # Errors
/// Returns [`AppletError`] on wrong argument count or transport failure.
pub fn run_saf_mkdir(args: &[String]) -> Result<(), AppletError> {
    let pos = match parse_getopts_h("termux-saf-mkdir", args).map_err(AppletError::fail)? {
        GetoptsResult::Help => {
            println!("Usage: termux-saf-mkdir <parent-uri> <dirname>\nCreate a directory via SAF.");
            return Ok(());
        }
        GetoptsResult::Positional(p) => p,
    };
    let [tree_uri, dirname] = pos else {
        return Err(AppletError::fail(
            "termux-saf-mkdir: expected <parent-uri> <dirname>",
        ));
    };
    let req = ApiRequest::new("SAF")
        .extra_str("safmethod", "createDocument")
        .extra_str("treeuri", tree_uri)
        .extra_str("filename", dirname)
        .extra_str("mimetype", SAF_DIRECTORY_MIME);
    dispatch_stdout("termux-saf-mkdir", &req, args, None)
}

/// Runs `termux-saf-read`.
///
/// # Errors
/// Returns [`AppletError`] on wrong argument count or transport failure.
pub fn run_saf_read(args: &[String]) -> Result<(), AppletError> {
    let pos = match parse_getopts_h("termux-saf-read", args).map_err(AppletError::fail)? {
        GetoptsResult::Help => {
            println!("Usage: termux-saf-read <uri>\nRead raw bytes of a SAF document to stdout.");
            return Ok(());
        }
        GetoptsResult::Positional(p) => p,
    };
    let [uri] = pos else {
        return Err(AppletError::fail("termux-saf-read: expected <uri>"));
    };
    let req = ApiRequest::new("SAF")
        .extra_str("safmethod", "readDocument")
        .extra_str("uri", uri);
    dispatch_stdout("termux-saf-read", &req, args, None)
}

/// Runs `termux-saf-write`.
///
/// # Errors
/// Returns [`AppletError`] on wrong argument count, stdin failure, or transport failure.
pub fn run_saf_write(args: &[String]) -> Result<(), AppletError> {
    let pos = match parse_getopts_h("termux-saf-write", args).map_err(AppletError::fail)? {
        GetoptsResult::Help => {
            println!("Usage: termux-saf-write <uri>\nWrite raw stdin bytes to a SAF document.");
            return Ok(());
        }
        GetoptsResult::Positional(p) => p,
    };
    let [uri] = pos else {
        return Err(AppletError::fail("termux-saf-write: expected <uri>"));
    };
    let payload = read_all_stdin_bounded()?;
    let req = ApiRequest::new("SAF")
        .extra_str("safmethod", "writeDocument")
        .extra_str("uri", uri)
        .stdin_payload(payload.clone());
    dispatch_stdout("termux-saf-write", &req, args, Some(&payload))
}

/// Maps `termux-saf-rm` server stdout (`"0"`, `"1"`, `"2"`) or bridge exit code to a CLI exit code.
#[must_use]
pub fn parse_saf_rm_exit_code(stdout: &[u8], bridge_exit_code: i32) -> u8 {
    if let Ok(text) = std::str::from_utf8(stdout)
        && let Ok(code) = text.trim().parse::<u8>()
    {
        return code;
    }
    u8::try_from(bridge_exit_code).unwrap_or(2)
}

/// Runs `termux-saf-rm`.
///
/// # Errors
/// Returns [`AppletError`] with exit code `1` (not deletable) or `2` (error / not found).
pub fn run_saf_rm(args: &[String]) -> Result<(), AppletError> {
    let pos = match parse_getopts_h("termux-saf-rm", args).map_err(AppletError::fail)? {
        GetoptsResult::Help => {
            println!("Usage: termux-saf-rm <uri>\nRemove a SAF document or directory.");
            return Ok(());
        }
        GetoptsResult::Positional(p) => p,
    };
    let [uri] = pos else {
        return Err(AppletError::fail("termux-saf-rm: expected <uri>"));
    };
    let req = ApiRequest::new("SAF")
        .extra_str("safmethod", "removeDocument")
        .extra_str("uri", uri);
    #[cfg(unix)]
    if termux_ipc::resolve_runtime_profile() == termux_ipc::RuntimeProfile::TermuxRs {
        let resp = termux_ipc::invoke_api_response(&req)
            .map_err(|err| AppletError::with_code(2, format!("termux-saf-rm: {err}")))?;
        let code = parse_saf_rm_exit_code(&resp.stdout, resp.exit_code);
        return if code == 0 {
            Ok(())
        } else {
            let msg = resp
                .error
                .unwrap_or_else(|| format!("termux-saf-rm failed (code {code})"));
            Err(AppletError::with_code(code, msg))
        };
    }
    match invoke_api(&req) {
        Ok(bytes) => {
            let code = parse_saf_rm_exit_code(&bytes, 0);
            if code == 0 {
                Ok(())
            } else {
                Err(AppletError::with_code(
                    code,
                    format!("termux-saf-rm failed (code {code})"),
                ))
            }
        }
        Err(err) => fallback_stock("termux-saf-rm", args, None, &err),
    }
}

/// Parsed `termux-sensor` invocation.
#[derive(Debug, PartialEq, Eq)]
pub enum SensorParse {
    Help,
    List,
    Cleanup,
    Read {
        all: bool,
        sensors: Option<String>,
        delay_ms: Option<i32>,
        limit: Option<i32>,
    },
}

/// Parses `termux-sensor [-h] [-l] [-c] [-a] [-s csv] [-d ms] [-n limit]`.
///
/// # Errors
/// Returns an error string on conflicting flags, missing action, or non-numeric delay/limit.
pub fn parse_sensor_args(args: &[String]) -> Result<SensorParse, String> {
    if args.is_empty() {
        return Err("termux-sensor: no options specified (use -l, -c, -a, or -s)".to_owned());
    }
    let mut list = false;
    let mut cleanup = false;
    let mut all = false;
    let mut sensors: Option<String> = None;
    let mut delay_ms: Option<i32> = None;
    let mut limit: Option<i32> = None;
    let mut idx = 0_usize;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            idx += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            return Err(format!("termux-sensor: unexpected argument {arg:?}"));
        }
        let mut chars = arg[1..].chars();
        while let Some(ch) = chars.next() {
            let rest = chars.as_str();
            match ch {
                'h' => return Ok(SensorParse::Help),
                'l' => list = true,
                'c' => cleanup = true,
                'a' => all = true,
                's' => {
                    sensors = Some(next_short_opt_value(
                        "termux-sensor",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                    break;
                }
                'd' => {
                    let raw = next_short_opt_value("termux-sensor", ch, rest, args, &mut idx)?;
                    let v = raw.parse::<i32>().ok().filter(|&n| n >= 0).ok_or_else(|| {
                        format!("termux-sensor: -d expects a non-negative integer, got {raw:?}")
                    })?;
                    delay_ms = Some(v);
                    break;
                }
                'n' => {
                    let raw = next_short_opt_value("termux-sensor", ch, rest, args, &mut idx)?;
                    let v = raw.parse::<i32>().ok().filter(|&n| n >= 1).ok_or_else(|| {
                        format!("termux-sensor: -n expects an integer >= 1, got {raw:?}")
                    })?;
                    limit = Some(v);
                    break;
                }
                other => return Err(format!("termux-sensor: illegal option -{other}")),
            }
        }
        idx += 1;
    }

    if idx < args.len() {
        return Err("termux-sensor: unexpected positional arguments".to_owned());
    }
    if list {
        if cleanup || all || sensors.is_some() || delay_ms.is_some() || limit.is_some() {
            return Err("termux-sensor: -l cannot be combined with other options".to_owned());
        }
        return Ok(SensorParse::List);
    }
    if cleanup {
        if all || sensors.is_some() || delay_ms.is_some() || limit.is_some() {
            return Err("termux-sensor: -c cannot be combined with other options".to_owned());
        }
        return Ok(SensorParse::Cleanup);
    }
    if all && sensors.is_some() {
        return Err("termux-sensor: -a and -s cannot be combined".to_owned());
    }
    if !all && sensors.is_none() {
        return Err("termux-sensor: -a or -s is required with -d/-n".to_owned());
    }
    Ok(SensorParse::Read {
        all,
        sensors,
        delay_ms,
        limit,
    })
}

/// Runs `termux-sensor`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags or transport failure.
pub fn run_sensor(args: &[String]) -> Result<(), AppletError> {
    let req = match parse_sensor_args(args).map_err(AppletError::fail)? {
        SensorParse::Help => {
            println!(
                "Usage: termux-sensor [-l | -c | (-a | -s sensors) [-d ms] [-n num]]\nGet information about hardware sensors and live data."
            );
            return Ok(());
        }
        SensorParse::List => ApiRequest::new("Sensor").action("list"),
        SensorParse::Cleanup => ApiRequest::new("Sensor").action("cleanup"),
        SensorParse::Read {
            all,
            sensors,
            delay_ms,
            limit,
        } => {
            let mut r = ApiRequest::new("Sensor")
                .action("sensors")
                .timeout(Duration::from_secs(300));
            if all {
                r = r.extra_bool("all", true);
            }
            if let Some(s) = sensors {
                r = r.extra_str("sensors", &s);
            }
            if let Some(d) = delay_ms {
                r = r.extra_int("delay", i64::from(d));
            }
            if let Some(n) = limit {
                r = r.extra_int("limit", i64::from(n));
            }
            r
        }
    };
    dispatch_stdout("termux-sensor", &req, args, None)
}

/// Parsed `termux-share` arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum ShareParse {
    Help,
    Run {
        action: String,
        content_type: Option<String>,
        default_receiver: bool,
        title: Option<String>,
        file: Option<String>,
    },
}

/// Parses `termux-share [-h] [-a edit|send|view] [-c mime] [-d] [-t title] [file]`.
///
/// # Errors
/// Returns an error string on invalid action, illegal option, or more than 1 file argument.
pub fn parse_share_args(args: &[String]) -> Result<ShareParse, String> {
    let mut action = "view".to_owned();
    let mut content_type = None;
    let mut default_receiver = false;
    let mut title = None;
    let mut idx = 0_usize;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            idx += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let mut chars = arg[1..].chars();
        while let Some(ch) = chars.next() {
            let rest = chars.as_str();
            match ch {
                'h' => return Ok(ShareParse::Help),
                'd' => default_receiver = true,
                'a' => {
                    let v = next_short_opt_value("termux-share", ch, rest, args, &mut idx)?;
                    if !matches!(v.as_str(), "edit" | "send" | "view") {
                        return Err(format!(
                            "termux-share: invalid action {v:?} (expected edit, send, or view)"
                        ));
                    }
                    action = v;
                    break;
                }
                'c' => {
                    content_type = Some(next_short_opt_value(
                        "termux-share",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                    break;
                }
                't' => {
                    title = Some(next_short_opt_value(
                        "termux-share",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                    break;
                }
                other => return Err(format!("termux-share: illegal option -{other}")),
            }
        }
        idx += 1;
    }

    let pos = &args[idx..];
    if pos.len() > 1 {
        return Err("termux-share: at most 1 file argument is allowed".to_owned());
    }
    let file = pos.first().map(|p| resolve_abs_path(p));
    Ok(ShareParse::Run {
        action,
        content_type,
        default_receiver,
        title,
        file,
    })
}

/// Runs `termux-share`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags, unreadable file, or transport failure.
pub fn run_share(args: &[String]) -> Result<(), AppletError> {
    let (action, content_type, default_receiver, title, file) = match parse_share_args(args)
        .map_err(AppletError::fail)?
    {
        ShareParse::Help => {
            println!(
                "Usage: termux-share [-a action] [-c content-type] [-d] [-t title] [file]\nShare a file specified as argument or text received on stdin."
            );
            return Ok(());
        }
        ShareParse::Run {
            action,
            content_type,
            default_receiver,
            title,
            file,
        } => (action, content_type, default_receiver, title, file),
    };

    let mut req = ApiRequest::new("Share").extra_str("action", &action);
    if let Some(c) = content_type {
        req = req.extra_str("content-type", &c);
    }
    if default_receiver {
        req = req.extra_bool("default-receiver", true);
    }
    if let Some(t) = title {
        req = req.extra_str("title", &t);
    }

    let stdin_bytes = if let Some(path) = file {
        if !Path::new(&path).is_file() {
            return Err(AppletError::fail(format!(
                "termux-share: not a regular file: {path}"
            )));
        }
        req = req.extra_str("file", &path);
        None
    } else {
        let data = read_all_stdin_bounded()?;
        req = req.stdin_payload(data.clone());
        Some(data)
    };

    dispatch_stdout("termux-share", &req, args, stdin_bytes.as_deref())
}

/// Runs `termux-storage-get`.
///
/// # Errors
/// Returns [`AppletError`] on wrong argument count or transport failure.
pub fn run_storage_get(args: &[String]) -> Result<(), AppletError> {
    let pos = match parse_getopts_h("termux-storage-get", args).map_err(AppletError::fail)? {
        GetoptsResult::Help => {
            println!(
                "Usage: termux-storage-get <output-file>\nRequest a file from the system and output it to the specified file."
            );
            return Ok(());
        }
        GetoptsResult::Positional(p) => p,
    };
    let [target] = pos else {
        return Err(AppletError::fail(
            "termux-storage-get: expected exactly 1 output file path",
        ));
    };
    let abs = resolve_abs_path(target);
    let req = ApiRequest::new("StorageGet")
        .extra_str("file", &abs)
        .timeout(Duration::from_secs(300));
    dispatch_stdout("termux-storage-get", &req, args, None)
}

/// Parsed `termux-torch` arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum TorchParse {
    Help,
    Set(bool),
}

/// Parses `termux-torch [-h] <on|off>`.
///
/// Returns `AppletError` with exit code **`2`** for invalid arguments (e.g. `torch invalid`).
///
/// # Errors
/// Returns [`AppletError`] with exit code `2` on invalid or missing arguments.
pub fn parse_torch_args(args: &[String]) -> Result<TorchParse, AppletError> {
    match args {
        [flag] if flag == "-h" || flag == "--help" => Ok(TorchParse::Help),
        [state] if state == "on" => Ok(TorchParse::Set(true)),
        [state] if state == "off" => Ok(TorchParse::Set(false)),
        _ => Err(AppletError::usage(
            "Usage: termux-torch [on | off]\nToggle LED Torch on device.",
        )),
    }
}

/// Runs `termux-torch`.
///
/// # Errors
/// Returns [`AppletError`] (exit code `2` on invalid args, `1` on transport failure).
pub fn run_torch(args: &[String]) -> Result<(), AppletError> {
    let enabled = match parse_torch_args(args)? {
        TorchParse::Help => {
            println!("Usage: termux-torch [on | off]\nToggle LED Torch on device.");
            return Ok(());
        }
        TorchParse::Set(v) => v,
    };
    let req = ApiRequest::new("Torch").extra_bool("enabled", enabled);
    dispatch_stdout("termux-torch", &req, args, None)
}

/// Target selector for `termux-usb` (either a usbfs device path or `<vid> <pid>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbTarget {
    DevicePath(String),
    VidPid { vendor_id: u16, product_id: u16 },
}

/// Parsed `termux-usb` invocation.
#[derive(Debug, PartialEq, Eq)]
pub enum UsbParse {
    Help,
    List,
    Permission {
        request: bool,
        target: UsbTarget,
    },
    Open {
        request: bool,
        command: String,
        export_fd: bool,
        target: UsbTarget,
    },
}

/// Parses a USB vendor/product ID in decimal or `0x`-prefixed hexadecimal.
///
/// # Errors
/// Returns an error string if `raw` is not a valid 16-bit unsigned integer.
pub fn parse_usb_id(label: &str, raw: &str) -> Result<u16, String> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16).map_err(|_| format!("termux-usb: invalid hex {label} {raw:?}"))
    } else {
        raw.parse::<u16>()
            .map_err(|_| format!("termux-usb: invalid {label} {raw:?}"))
    }
}

/// Parses `termux-usb [-h] [-l] [-r] [-e cmd] [-E] [<device> | <vendorId> <productId>]`.
///
/// # Errors
/// Returns an error string on conflicting flags, missing targets, or invalid VID/PID.
pub fn parse_usb_args(args: &[String]) -> Result<UsbParse, String> {
    let mut list = false;
    let mut request = false;
    let mut command: Option<String> = None;
    let mut export_fd = false;
    let mut idx = 0_usize;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            idx += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let mut chars = arg[1..].chars();
        while let Some(ch) = chars.next() {
            let rest = chars.as_str();
            match ch {
                'h' => return Ok(UsbParse::Help),
                'l' => list = true,
                'r' => request = true,
                'E' => export_fd = true,
                'e' => {
                    command = Some(next_short_opt_value(
                        "termux-usb",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                    break;
                }
                other => return Err(format!("termux-usb: illegal option -{other}")),
            }
        }
        idx += 1;
    }

    let pos = &args[idx..];
    if list {
        if request || command.is_some() || export_fd || !pos.is_empty() {
            return Err(
                "termux-usb: -l cannot be combined with other options or targets".to_owned(),
            );
        }
        return Ok(UsbParse::List);
    }

    let target = match pos {
        [dev] => UsbTarget::DevicePath(dev.clone()),
        [vid_str, pid_str] => UsbTarget::VidPid {
            vendor_id: parse_usb_id("vendorId", vid_str)?,
            product_id: parse_usb_id("productId", pid_str)?,
        },
        _ => {
            return Err(
                "termux-usb: expected <device> or <vendorId> <productId> (or -l)".to_owned(),
            );
        }
    };

    if let Some(cmd) = command {
        Ok(UsbParse::Open {
            request,
            command: cmd,
            export_fd,
            target,
        })
    } else {
        Ok(UsbParse::Permission { request, target })
    }
}

/// Builds an [`ApiRequest`] for a parsed [`UsbParse`] action.
#[must_use]
pub fn build_usb_request(parsed: &UsbParse) -> Option<ApiRequest> {
    match parsed {
        UsbParse::Help => None,
        UsbParse::List => Some(ApiRequest::new("Usb").action("list")),
        UsbParse::Permission { request, target } => {
            let mut req = ApiRequest::new("Usb")
                .action("permission")
                .timeout(Duration::from_secs(35));
            if *request {
                req = req.extra_bool("request", true);
            }
            Some(attach_usb_target(req, target))
        }
        UsbParse::Open {
            request, target, ..
        } => {
            let mut req = ApiRequest::new("Usb")
                .action("open")
                .timeout(Duration::from_secs(35));
            if *request {
                req = req.extra_bool("request", true);
            }
            Some(attach_usb_target(req, target))
        }
    }
}

fn attach_usb_target(req: ApiRequest, target: &UsbTarget) -> ApiRequest {
    match target {
        UsbTarget::DevicePath(dev) => req.extra_str("device", dev),
        UsbTarget::VidPid {
            vendor_id,
            product_id,
        } => req
            .extra_str("vendorId", &vendor_id.to_string())
            .extra_str("productId", &product_id.to_string()),
    }
}

/// Runs `termux-usb`.
///
/// # Errors
/// Returns [`AppletError`] on invalid flags, denied permission, missing device, or callback failure.
pub fn run_usb(args: &[String]) -> Result<(), AppletError> {
    let parsed = parse_usb_args(args).map_err(AppletError::fail)?;
    match &parsed {
        UsbParse::Help => {
            println!(
                "Usage: termux-usb [-l | [-r] [-E] [-e command] (<device> | <vendorId> <productId>)]\nList or access USB devices."
            );
            Ok(())
        }
        UsbParse::List => {
            let req = build_usb_request(&parsed)
                .ok_or_else(|| AppletError::fail("termux-usb: internal request build error"))?;
            dispatch_stdout("termux-usb", &req, args, None)
        }
        UsbParse::Permission { .. } => {
            let req = build_usb_request(&parsed)
                .ok_or_else(|| AppletError::fail("termux-usb: internal request build error"))?;
            match invoke_api(&req) {
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(&bytes);
                    let trimmed = text.trim();
                    if trimmed == "yes" || trimmed == "Permission granted." {
                        println!("Permission granted.");
                        Ok(())
                    } else {
                        let msg = if trimmed == "no" || trimmed.is_empty() {
                            "Permission denied."
                        } else {
                            trimmed
                        };
                        Err(AppletError::fail(msg))
                    }
                }
                Err(err) => fallback_stock("termux-usb", args, None, &err),
            }
        }
        UsbParse::Open {
            command, export_fd, ..
        } => {
            let req = build_usb_request(&parsed)
                .ok_or_else(|| AppletError::fail("termux-usb: internal request build error"))?;
            run_usb_open(&req, command, *export_fd, args)
        }
    }
}

fn run_usb_open(
    req: &ApiRequest,
    command: &str,
    export_fd: bool,
    raw_args: &[String],
) -> Result<(), AppletError> {
    #[cfg(unix)]
    if termux_ipc::resolve_runtime_profile() == termux_ipc::RuntimeProfile::TermuxRs {
        let resp = termux_ipc::invoke_api_response(req)
            .map_err(|err| AppletError::fail(format!("termux-usb: {err}")))?;
        if let Some(err) = resp.error {
            return Err(AppletError::fail(err));
        }
        if let Some(owned_fd) = resp.received_fd {
            termux_binder::clear_cloexec(owned_fd.as_fd()).map_err(|err| {
                AppletError::fail(format!("termux-usb: clear cloexec failed: {err}"))
            })?;
            let fd_str = owned_fd.as_raw_fd().to_string();
            let mut parts = command.split_whitespace();
            let Some(prog) = parts.next() else {
                return Err(AppletError::fail(
                    "termux-usb: -e command must not be empty",
                ));
            };
            let mut child = Command::new(prog);
            child.args(parts);
            if export_fd {
                child.env("TERMUX_USB_FD", &fd_str);
            } else {
                child.arg(&fd_str);
            }
            let status = child.status().map_err(|err| {
                AppletError::fail(format!("termux-usb: exec {prog} failed: {err}"))
            })?;
            drop(owned_fd);
            return if status.success() {
                Ok(())
            } else {
                Err(AppletError::fail(format!(
                    "termux-usb: callback exited with {status}"
                )))
            };
        }
        let text = String::from_utf8_lossy(&resp.stdout);
        return Err(AppletError::fail(text.trim().to_owned()));
    }
    let _ = (command, export_fd);
    match invoke_api(req) {
        Ok(_) => Ok(()),
        Err(err) => fallback_stock("termux-usb", raw_args, None, &err),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_SAF_MIME, DIALOG_WIDGETS, DialogParse, FingerprintParse, JobSchedulerParse,
        KeystoreParse, LocationParse, MediaScanParse, NotificationChannelParse, SAF_DIRECTORY_MIME,
        SafCreateParse, SensorParse, ShareParse, TorchParse, UsbParse, UsbTarget,
        build_dialog_request, build_usb_request, parse_dialog_args, parse_fingerprint_args,
        parse_job_scheduler_args, parse_keystore_args, parse_location_args, parse_media_scan_args,
        parse_notification_channel_args, parse_saf_create_args, parse_saf_rm_exit_code,
        parse_sensor_args, parse_share_args, parse_torch_args, parse_usb_args, parse_usb_id,
        run_torch,
    };
    use crate::applets::{
        NotificationParse, ToastParse, parse_notification_args, parse_toast_args,
    };
    use std::fs::{self, File};
    use std::io::Read;
    use std::os::fd::AsFd;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use termux_ipc::bridge::{
        BridgeEndpoint, BridgeExtraValue, BridgeFrame, BridgeFrameKind, BridgeRequest,
        BridgeResponse, DEFAULT_BRIDGE_TIMEOUT, FLAG_HAS_FD, MAX_BRIDGE_FRAME_BYTES,
        NOTIFICATION_REPLY_ENV, PeerPolicy, accept_verified, bind_bridge_listener,
        build_safe_notification_reply_env, invoke_bridge_with_wake, read_frame_ppoll,
        send_fd_handoff, write_frame_ppoll,
    };

    const K1_APPLETS: &[&str] = &[
        "termux-audio-info",
        "termux-battery-status",
        "termux-dialog",
        "termux-fingerprint",
        "termux-job-scheduler",
        "termux-keystore",
        "termux-location",
        "termux-media-scan",
        "termux-notification",
        "termux-notification-channel",
        "termux-notification-remove",
        "termux-saf-create",
        "termux-saf-dirs",
        "termux-saf-ls",
        "termux-saf-managedir",
        "termux-saf-mkdir",
        "termux-saf-read",
        "termux-saf-rm",
        "termux-saf-stat",
        "termux-saf-write",
        "termux-sensor",
        "termux-share",
        "termux-storage-get",
        "termux-toast",
        "termux-torch",
        "termux-tts-engines",
        "termux-tts-speak",
        "termux-usb",
        "termux-wifi-connectioninfo",
    ];

    const K1_DEFAULT_TIMEOUT: Duration = DEFAULT_BRIDGE_TIMEOUT;

    fn is_valid_wifi_channel_bandwidth(bw: &str) -> bool {
        matches!(bw, "20" | "40" | "80" | "80+80" | "160" | "320")
    }

    fn extract_json_u64_field(json: &str, key: &str) -> Option<u64> {
        let needle = format!("\"{key}\"");
        let pos = json.find(&needle)?;
        let after_key = &json[pos + needle.len()..];
        let colon = after_key.find(':')?;
        let digits = after_key[colon + 1..].trim_start();
        let end = digits.bytes().take_while(u8::is_ascii_digit).count();
        if end == 0 {
            return None;
        }
        digits[..end].parse::<u64>().ok()
    }

    fn extract_json_str_field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
        let needle = format!("\"{key}\"");
        let pos = json.find(&needle)?;
        let after_key = &json[pos + needle.len()..];
        let colon = after_key.find(':')?;
        let val = after_key[colon + 1..].trim_start();
        let rest = val.strip_prefix('"')?;
        let end = rest.find('"')?;
        Some(&rest[..end])
    }

    fn extract_json_i32_field(json: &str, key: &str) -> Option<i32> {
        let needle = format!("\"{key}\"");
        let pos = json.find(&needle)?;
        let after_key = &json[pos + needle.len()..];
        let colon = after_key.find(':')?;
        let num = after_key[colon + 1..].trim_start();
        let end = num
            .bytes()
            .enumerate()
            .take_while(|&(i, b)| (i == 0 && b == b'-') || b.is_ascii_digit())
            .count();
        if end == 0 {
            return None;
        }
        num[..end].parse::<i32>().ok()
    }

    fn sv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("termux_k1_{tag}_{}_{nanos}", std::process::id()))
    }

    #[test]
    fn at_28_notification_reply_injection_blocked_and_toast_sdk37_safe() {
        // 1. Direct-Reply command injection defense: payload MUST NOT be shell-interpolated!
        let canary = temp_path("at28_pwned_canary");
        let malicious_reply = format!("$(touch {})", canary.display());
        let (cmd_str, env_vars) = build_safe_notification_reply_env(
            "printf '%s' \"$TERMUX_NOTIFICATION_REPLY\"",
            &malicious_reply,
        );
        assert!(
            !cmd_str.contains(&malicious_reply),
            "reply text must never be interpolated into command string"
        );
        assert_eq!(
            env_vars,
            vec![(NOTIFICATION_REPLY_ENV, malicious_reply.clone())]
        );

        let mut sh = Command::new("/bin/sh");
        sh.args(["-c", &cmd_str]);
        for (k, v) in &env_vars {
            sh.env(k, v);
        }
        let output = sh.output().expect("execute safe shell command");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            malicious_reply,
            "payload must arrive literally via TERMUX_NOTIFICATION_REPLY"
        );
        assert!(
            !canary.exists(),
            "command injection canary file must never be created"
        );

        // 2. termux-toast -g top -b black -c white "hi" builds clean typed bridge request.
        let parsed_toast =
            parse_toast_args(&sv(&["-g", "top", "-b", "black", "-c", "white", "hi"]))
                .expect("valid toast flags");
        assert_eq!(
            parsed_toast,
            ToastParse::Run {
                background: Some("black".to_owned()),
                text_color: Some("white".to_owned()),
                gravity: Some("top".to_owned()),
                short: false,
                positional: sv(&["hi"]),
            }
        );

        // Notification --ongoing requires --id; channel create/delete preserve spaces.
        assert!(parse_notification_args(&sv(&["--ongoing", "-c", "hi"])).is_err());
        assert!(matches!(
            parse_notification_args(&sv(&["--ongoing", "-i", "job1", "-c", "hi"])),
            Ok(NotificationParse::Run {
                has_content: true,
                ..
            })
        ));
        assert_eq!(
            parse_notification_channel_args(&sv(&["alerts", "Build Alerts"])),
            Ok(NotificationChannelParse::Create {
                id: "alerts".to_owned(),
                name: "Build Alerts".to_owned(),
            })
        );
        assert_eq!(
            parse_notification_channel_args(&sv(&["-d", "alerts"])),
            Ok(NotificationChannelParse::Delete {
                id: "alerts".to_owned(),
            })
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn at_29_saf_64bit_dialog_isolation_and_usb_vid_pid_fd_hygiene() {
        let uid = termux_binder::current_uid();
        let policy = PeerPolicy::new(uid, true);

        // 1. SAF 64-bit file size (> 2 GiB = 3_000_000_000 bytes) & empty MIME fix.
        let saf_stat_json = "{\n  \"name\": \"model.gguf\",\n  \"type\": \"application/octet-stream\",\n  \"uri\": \"content://tree/doc\",\n  \"last_modified\": 1735094400000,\n  \"length\": 3000000000\n}\n";
        assert_eq!(
            extract_json_u64_field(saf_stat_json, "length"),
            Some(3_000_000_000_u64)
        );
        assert_eq!(
            parse_saf_create_args(&sv(&["content://tree/1", "notes.txt"])),
            Ok(SafCreateParse::Run {
                tree_uri: "content://tree/1".to_owned(),
                filename: "notes.txt".to_owned(),
                mime_type: DEFAULT_SAF_MIME.to_owned(),
            })
        );
        assert_eq!(
            parse_saf_create_args(&sv(&["-t", "", "content://tree/1", "raw.bin"])),
            Ok(SafCreateParse::Run {
                tree_uri: "content://tree/1".to_owned(),
                filename: "raw.bin".to_owned(),
                mime_type: DEFAULT_SAF_MIME.to_owned(),
            })
        );
        assert_eq!(SAF_DIRECTORY_MIME, "vnd.android.document/directory");

        // 2. Concurrent Dialog isolation: 2 parallel dialog calls keep independent index values.
        let sock_path = temp_path("at29_dialog.sock");
        let ep = BridgeEndpoint::Filesystem(sock_path.clone());
        let listener = bind_bridge_listener(&ep).expect("bind dialog mock bridge");
        let handled = Arc::new(AtomicUsize::new(0));
        let handled_srv = Arc::clone(&handled);

        let srv = thread::spawn(move || {
            let mut workers = Vec::new();
            for _ in 0..2 {
                let deadline = Instant::now() + Duration::from_secs(3);
                let (mut conn, _) =
                    accept_verified(&listener, policy, deadline).expect("accept dialog");
                let h = Arc::clone(&handled_srv);
                workers.push(thread::spawn(move || {
                    let frame = read_frame_ppoll(&mut conn, MAX_BRIDGE_FRAME_BYTES, deadline)
                        .expect("read dialog req");
                    let req = BridgeRequest::decode_payload(&frame.payload).expect("decode req");
                    let title = req.extras.iter().find_map(|(k, v)| match (k.as_str(), v) {
                        ("input_title", BridgeExtraValue::String(s)) => Some(s.as_str()),
                        _ => None,
                    });
                    // Intentionally reply in staggered order to prove zero shared static index leak.
                    let json = if title == Some("first") {
                        thread::sleep(Duration::from_millis(30));
                        "{\"code\":-1,\"text\":\"alpha\",\"index\":0}\n"
                    } else {
                        "{\"code\":-1,\"text\":\"gamma\",\"index\":2}\n"
                    };
                    let reply = BridgeFrame {
                        kind: BridgeFrameKind::ResponseOk,
                        flags: 0,
                        req_id: frame.req_id,
                        payload: BridgeResponse::encode_ok_payload(0, json.as_bytes()),
                    };
                    write_frame_ppoll(&mut conn, &reply, MAX_BRIDGE_FRAME_BYTES, deadline)
                        .expect("write dialog reply");
                    h.fetch_add(1, Ordering::AcqRel);
                }));
            }
            for w in workers {
                w.join().expect("dialog worker join");
            }
        });

        let ep1 = ep.clone();
        let ep2 = ep.clone();
        let c1 = thread::spawn(move || {
            let p = parse_dialog_args(&sv(&["radio", "-t", "first", "-v", "alpha,beta,gamma"]))
                .expect("dialog 1");
            let req = build_dialog_request(&p).expect("req 1").to_bridge_request();
            invoke_bridge_with_wake(
                &ep1,
                policy,
                &req,
                Duration::from_secs(2),
                MAX_BRIDGE_FRAME_BYTES,
                |_| Ok(()),
            )
            .expect("call 1")
        });
        let c2 = thread::spawn(move || {
            let p = parse_dialog_args(&sv(&["spinner", "-t", "second", "-v", "alpha,beta,gamma"]))
                .expect("dialog 2");
            let req = build_dialog_request(&p).expect("req 2").to_bridge_request();
            invoke_bridge_with_wake(
                &ep2,
                policy,
                &req,
                Duration::from_secs(2),
                MAX_BRIDGE_FRAME_BYTES,
                |_| Ok(()),
            )
            .expect("call 2")
        });

        let r1 = c1.join().expect("client 1");
        let r2 = c2.join().expect("client 2");
        srv.join().expect("dialog mock server");
        let _ = fs::remove_file(&sock_path);

        assert_eq!(handled.load(Ordering::Acquire), 2);
        let s1 = String::from_utf8(r1.stdout).expect("utf8 r1");
        let s2 = String::from_utf8(r2.stdout).expect("utf8 r2");
        assert_eq!(extract_json_i32_field(&s1, "index"), Some(0));
        assert_eq!(extract_json_str_field(&s1, "text"), Some("alpha"));
        assert_eq!(extract_json_i32_field(&s2, "index"), Some(2));
        assert_eq!(extract_json_str_field(&s2, "text"), Some("gamma"));

        // 3. USB VID/PID parsing, request building, and single-close SCM_RIGHTS handoff.
        assert_eq!(parse_usb_args(&sv(&["-l"])), Ok(UsbParse::List));
        let vid_pid = parse_usb_args(&sv(&["-r", "0x303a", "0x1001"])).expect("usb vid/pid");
        assert_eq!(
            vid_pid,
            UsbParse::Permission {
                request: true,
                target: UsbTarget::VidPid {
                    vendor_id: 0x303a,
                    product_id: 0x1001,
                },
            }
        );
        let usb_req = build_usb_request(&vid_pid)
            .expect("usb req")
            .to_bridge_request();
        assert_eq!(usb_req.action.as_deref(), Some("permission"));
        assert!(usb_req.extras.contains(&(
            "vendorId".to_owned(),
            BridgeExtraValue::String("12346".to_owned())
        )));
        assert!(usb_req.extras.contains(&(
            "productId".to_owned(),
            BridgeExtraValue::String("4097".to_owned())
        )));
        assert_eq!(parse_usb_id("vendorId", "12346"), Ok(0x303a));
        assert!(parse_usb_id("vendorId", "nothex").is_err());

        // Single-close SCM_RIGHTS USB open roundtrip over bridge.
        let usb_sock = temp_path("at29_usb.sock");
        let usb_ep = BridgeEndpoint::Filesystem(usb_sock.clone());
        let usb_listener = bind_bridge_listener(&usb_ep).expect("bind usb mock");
        let usb_srv = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let (mut conn, _) =
                accept_verified(&usb_listener, policy, deadline).expect("accept usb");
            let req_frame = read_frame_ppoll(&mut conn, MAX_BRIDGE_FRAME_BYTES, deadline)
                .expect("read usb req");
            let data_path = temp_path("at29_usb_dev");
            fs::write(&data_path, b"esp32-s3-usb-desc").expect("write usb dev mock");
            let file = File::open(&data_path).expect("open usb dev mock");
            let reply = BridgeFrame {
                kind: BridgeFrameKind::ResponseOk,
                flags: FLAG_HAS_FD,
                req_id: req_frame.req_id,
                payload: BridgeResponse::encode_ok_payload(0, b""),
            };
            write_frame_ppoll(&mut conn, &reply, MAX_BRIDGE_FRAME_BYTES, deadline)
                .expect("write usb reply");
            send_fd_handoff(&conn, file.as_fd(), deadline).expect("send usb fd");
            drop(file); // closed exactly once on server side
            let _ = fs::remove_file(&data_path);
        });

        let open_parsed =
            parse_usb_args(&sv(&["-r", "-E", "-e", "cat", "0x303a", "0x1001"])).expect("usb open");
        let open_req = build_usb_request(&open_parsed)
            .expect("open req")
            .to_bridge_request();
        let usb_resp = invoke_bridge_with_wake(
            &usb_ep,
            policy,
            &open_req,
            Duration::from_secs(2),
            MAX_BRIDGE_FRAME_BYTES,
            |_| Ok(()),
        )
        .expect("usb open call");
        usb_srv.join().expect("usb mock join");
        let _ = fs::remove_file(&usb_sock);

        let received = usb_resp.received_fd.expect("usb fd received");
        let mut dev_file = File::from(received);
        let mut desc = Vec::new();
        dev_file.read_to_end(&mut desc).expect("read usb fd");
        assert_eq!(desc, b"esp32-s3-usb-desc");
        drop(dev_file); // closed exactly once on client side
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn at_30_all_29_k1_clis_flags_stdin_json_schemas_and_exit_codes() {
        // Exactly 29 K1 commands are registered and exported by termux-api-rs.
        assert_eq!(K1_APPLETS.len(), 29);
        assert_eq!(K1_DEFAULT_TIMEOUT, Duration::from_secs(10));
        for &applet in K1_APPLETS {
            assert!(
                crate::APPLETS.contains(&applet),
                "K1 applet missing from multicall table: {applet}"
            );
        }

        // All 10 dialog widgets accepted; invalid combinations rejected.
        assert_eq!(DIALOG_WIDGETS.len(), 10);
        for &w in DIALOG_WIDGETS {
            let args = match w {
                "checkbox" | "radio" | "sheet" | "spinner" => sv(&[w, "-t", "Pick", "-v", "a,b"]),
                "counter" => sv(&[w, "-t", "Num", "-r", "0,10,5"]),
                "date" => sv(&[w, "-t", "Day", "-d", "yyyy-MM-dd"]),
                _ => sv(&[w, "-t", "Prompt"]),
            };
            assert!(
                matches!(parse_dialog_args(&args), Ok(DialogParse::Run { .. })),
                "widget {w} failed to parse"
            );
        }
        assert!(parse_dialog_args(&sv(&["text", "-m", "-n"])).is_err());
        assert!(parse_dialog_args(&sv(&["radio"])).is_err());
        assert!(parse_dialog_args(&sv(&["counter", "-r", "1,2"])).is_err());

        // Fingerprint
        assert_eq!(
            parse_fingerprint_args(&sv(&[
                "-t", "Auth", "-d", "Unlock", "-s", "Sub", "-c", "No"
            ])),
            Ok(FingerprintParse::Run {
                title: Some("Auth".to_owned()),
                description: Some("Unlock".to_owned()),
                subtitle: Some("Sub".to_owned()),
                cancel: Some("No".to_owned()),
            })
        );

        // JobScheduler (including --idle and integer --trigger-content-flag)
        let js = parse_job_scheduler_args(&sv(&[
            "-s",
            "/tmp/job.sh",
            "--job-id",
            "7",
            "--period-ms",
            "900000",
            "--network",
            "unmetered",
            "--battery-not-low",
            "true",
            "--storage-not-low",
            "true",
            "--charging",
            "false",
            "--persisted",
            "true",
            "--idle",
            "true",
            "--trigger-content-uri",
            "content://media/external/images/media",
            "--trigger-content-flag",
            "1",
        ]))
        .expect("job scheduler args");
        let JobSchedulerParse::Run(js_spec) = js else {
            panic!("expected Run");
        };
        assert_eq!(js_spec.job_id, Some(7));
        assert_eq!(js_spec.idle, Some(true));
        assert_eq!(js_spec.trigger_content_flag, Some(1));
        assert!(parse_job_scheduler_args(&sv(&["--network", "bogus"])).is_err());

        // Keystore (list, delete, generate RSA/EC, sign, verify)
        assert_eq!(
            parse_keystore_args(&sv(&["list", "-d"])),
            Ok(KeystoreParse::List { detailed: true })
        );
        assert_eq!(
            parse_keystore_args(&sv(&["delete", "k1"])),
            Ok(KeystoreParse::Delete {
                alias: "k1".to_owned()
            })
        );
        assert_eq!(
            parse_keystore_args(&sv(&[
                "generate", "k2", "-a", "EC", "-s", "384", "-u", "60"
            ])),
            Ok(KeystoreParse::Generate {
                alias: "k2".to_owned(),
                algorithm: "EC".to_owned(),
                size: 384,
                curve: Some("secp384r1".to_owned()),
                validity: 60,
            })
        );
        assert!(parse_keystore_args(&sv(&["generate", "k3", "-a", "RSA", "-s", "1024"])).is_err());
        assert_eq!(
            parse_keystore_args(&sv(&["sign", "k2", "SHA256withECDSA"])),
            Ok(KeystoreParse::Sign {
                alias: "k2".to_owned(),
                algorithm: "SHA256withECDSA".to_owned(),
            })
        );
        assert!(matches!(
            parse_keystore_args(&sv(&["verify", "k2", "SHA256withECDSA", "/tmp/sig.bin"])),
            Ok(KeystoreParse::Verify { .. })
        ));

        // Location
        assert_eq!(
            parse_location_args(&sv(&["-p", "fused", "-r", "last"])),
            Ok(LocationParse::Run {
                provider: "fused".to_owned(),
                request: "last".to_owned(),
            })
        );
        assert!(parse_location_args(&sv(&["-p", "bogus"])).is_err());
        assert!(parse_location_args(&sv(&["-r", "forever"])).is_err());

        // Media scan
        assert!(matches!(
            parse_media_scan_args(&sv(&["-r", "-v", "/tmp/a.jpg", "/tmp/b,c.png"])),
            Ok(MediaScanParse::Run {
                recursive: true,
                verbose: true,
                ref paths,
            }) if paths.len() == 2
        ));
        assert!(parse_media_scan_args(&sv(&["-r"])).is_err());

        // SAF-rm exit-code forwarding (0, 1, 2)
        assert_eq!(parse_saf_rm_exit_code(b"0\n", 0), 0);
        assert_eq!(parse_saf_rm_exit_code(b"1\n", 0), 1);
        assert_eq!(parse_saf_rm_exit_code(b"2\n", 0), 2);
        assert_eq!(parse_saf_rm_exit_code(b"", 2), 2);

        // Sensor exclusivity matrix
        assert_eq!(parse_sensor_args(&sv(&["-l"])), Ok(SensorParse::List));
        assert_eq!(parse_sensor_args(&sv(&["-c"])), Ok(SensorParse::Cleanup));
        assert_eq!(
            parse_sensor_args(&sv(&["-s", "accel", "-d", "200", "-n", "5"])),
            Ok(SensorParse::Read {
                all: false,
                sensors: Some("accel".to_owned()),
                delay_ms: Some(200),
                limit: Some(5),
            })
        );
        assert!(parse_sensor_args(&sv(&["-a", "-s", "accel"])).is_err());
        assert!(parse_sensor_args(&sv(&["-l", "-c"])).is_err());
        assert!(parse_sensor_args(&sv(&["-d", "100"])).is_err());

        // Share
        assert!(matches!(
            parse_share_args(&sv(&["-a", "send", "-c", "text/plain", "-d", "-t", "Note"])),
            Ok(ShareParse::Run {
                action,
                content_type: Some(ct),
                default_receiver: true,
                title: Some(t),
                file: None,
            }) if action == "send" && ct == "text/plain" && t == "Note"
        ));
        assert!(parse_share_args(&sv(&["-a", "delete"])).is_err());

        // Torch: on|off valid, `torch invalid` exits strictly with code 2!
        assert_eq!(parse_torch_args(&sv(&["on"])), Ok(TorchParse::Set(true)));
        assert_eq!(parse_torch_args(&sv(&["off"])), Ok(TorchParse::Set(false)));
        assert_eq!(parse_torch_args(&sv(&["-h"])), Ok(TorchParse::Help));
        let torch_err = run_torch(&sv(&["invalid"])).expect_err("torch invalid must fail");
        assert_eq!(torch_err.code, 2, "torch invalid must return exit code 2");
        let torch_missing = run_torch(&[]).expect_err("torch with 0 args must fail");
        assert_eq!(torch_missing.code, 2);

        // Wi-Fi 7 320 MHz schema validation + core K1 JSON schema checks
        assert!(is_valid_wifi_channel_bandwidth("320"));
        assert!(is_valid_wifi_channel_bandwidth("160"));
        assert!(!is_valid_wifi_channel_bandwidth("???"));
        let wifi_json = "{\n  \"bssid\": \"aa:bb:cc:dd:ee:ff\",\n  \"frequency_mhz\": 6175,\n  \"channel_bandwidth_mhz\": \"320\",\n  \"ip\": \"192.168.1.42\",\n  \"link_speed_mbps\": 5764,\n  \"rssi\": -48,\n  \"ssid\": \"WiFi7Net\",\n  \"ssid_hidden\": false,\n  \"supplicant_state\": \"COMPLETED\"\n}\n";
        assert_eq!(
            extract_json_str_field(wifi_json, "channel_bandwidth_mhz"),
            Some("320")
        );
        assert_eq!(
            extract_json_u64_field(wifi_json, "frequency_mhz"),
            Some(6175)
        );

        let audio_json = "{\n  \"PROPERTY_OUTPUT_SAMPLE_RATE\": \"48000\",\n  \"AUDIOTRACK_SAMPLE_RATE\": 48000\n}\n";
        assert_eq!(
            extract_json_str_field(audio_json, "PROPERTY_OUTPUT_SAMPLE_RATE"),
            Some("48000")
        );
        assert_eq!(
            extract_json_u64_field(audio_json, "AUDIOTRACK_SAMPLE_RATE"),
            Some(48_000)
        );

        let battery_json = "{\n  \"present\": true,\n  \"health\": \"GOOD\",\n  \"voltage\": 4200,\n  \"percentage\": 88\n}\n";
        assert_eq!(extract_json_u64_field(battery_json, "voltage"), Some(4200));
        assert_eq!(extract_json_u64_field(battery_json, "percentage"), Some(88));
    }
}
