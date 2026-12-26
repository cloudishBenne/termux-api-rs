use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use termux_ipc::{
    ApiRequest, BridgeExtraValue, BrightnessTarget, brightness_set, invoke_api, parse_audio_stream,
    vibrate, volume_list, volume_set,
};

use crate::{AppletError, GetoptsResult, fallback_stock, parse_getopts_h};

const TOAST_STDIN_TIMEOUT: Duration = Duration::from_secs(3);
const NOTIFICATION_STDIN_TIMEOUT: Duration = Duration::from_secs(3);
const TTS_SPEAK_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const MAX_STDIN_BYTES: usize = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum ToastParse {
    Help,
    Run {
        background: Option<String>,
        text_color: Option<String>,
        gravity: Option<String>,
        short: bool,
        positional: Vec<String>,
    },
}

#[derive(Debug, PartialEq)]
pub enum TtsSpeakParse {
    Help,
    Run {
        engine: Option<String>,
        language: Option<String>,
        region: Option<String>,
        variant: Option<String>,
        pitch: Option<f64>,
        rate: Option<f64>,
        stream: Option<String>,
        positional: Vec<String>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum VibrateParse {
    Help,
    Run { duration_ms: i32, force: bool },
}

#[derive(Debug, PartialEq, Eq)]
pub enum VolumeParse {
    Help,
    List,
    Set { stream: String, volume: i32 },
}

#[derive(Debug, PartialEq, Eq)]
pub enum BrightnessParse {
    Help,
    Set(BrightnessTarget),
}

#[derive(Debug, PartialEq)]
pub enum NotificationParse {
    Help,
    HelpActions,
    Run {
        req: ApiRequestSpec,
        has_content: bool,
    },
}

#[derive(Debug, Default, PartialEq)]
pub struct ApiRequestSpec {
    pub extras: Vec<String>,
    pub typed_extras: Vec<(String, BridgeExtraValue)>,
}

impl ApiRequestSpec {
    fn push_str(&mut self, key: &str, value: &str) {
        self.extras.push("--es".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(value.to_owned());
        self.typed_extras
            .push((key.to_owned(), BridgeExtraValue::String(value.to_owned())));
    }

    fn push_bool(&mut self, key: &str, value: bool) {
        self.extras.push("--ez".to_owned());
        self.extras.push(key.to_owned());
        self.extras
            .push(if value { "true" } else { "false" }.to_owned());
        self.typed_extras
            .push((key.to_owned(), BridgeExtraValue::Bool(value)));
    }

    fn push_int(&mut self, key: &str, value: i64) {
        self.extras.push("--ei".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(value.to_string());
        let typed =
            i32::try_from(value).map_or(BridgeExtraValue::Int64(value), BridgeExtraValue::Int32);
        self.typed_extras.push((key.to_owned(), typed));
    }

    fn push_long_array(&mut self, key: &str, values: &[i64]) {
        let csv: Vec<String> = values.iter().map(i64::to_string).collect();
        self.extras.push("--ela".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(csv.join(","));
        self.typed_extras.push((
            key.to_owned(),
            BridgeExtraValue::Int64Array(values.to_vec()),
        ));
    }
}

pub(crate) fn next_short_opt_value(
    applet: &str,
    opt: char,
    rest: &str,
    args: &[String],
    idx: &mut usize,
) -> Result<String, String> {
    if !rest.is_empty() {
        return Ok(rest.to_owned());
    }
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("{applet}: option -{opt} requires an argument"))
}

pub(crate) fn next_long_opt_value(
    applet: &str,
    flag: &str,
    inline: Option<&str>,
    args: &[String],
    idx: &mut usize,
) -> Result<String, String> {
    if let Some(val) = inline {
        return Ok(val.to_owned());
    }
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("{applet}: option {flag} requires an argument"))
}

/// Parses `termux-toast` POSIX `getopts :hb:c:g:s` flags.
///
/// # Errors
/// Returns an error string on unknown options or missing option arguments.
pub fn parse_toast_args(args: &[String]) -> Result<ToastParse, String> {
    let mut background = None;
    let mut text_color = None;
    let mut gravity = None;
    let mut short = false;
    let mut idx = 0;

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
                'h' => return Ok(ToastParse::Help),
                's' => short = true,
                'b' => {
                    background = Some(next_short_opt_value(
                        "termux-toast",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                    break;
                }
                'c' => {
                    text_color = Some(next_short_opt_value(
                        "termux-toast",
                        ch,
                        rest,
                        args,
                        &mut idx,
                    )?);
                    break;
                }
                'g' => {
                    let g = next_short_opt_value("termux-toast", ch, rest, args, &mut idx)?;
                    if !matches!(g.as_str(), "top" | "middle" | "bottom") {
                        return Err(format!(
                            "termux-toast: invalid gravity {g:?} (expected top, middle, or bottom)"
                        ));
                    }
                    gravity = Some(g);
                    break;
                }
                other => return Err(format!("termux-toast: illegal option -{other}")),
            }
        }
        idx += 1;
    }

    Ok(ToastParse::Run {
        background,
        text_color,
        gravity,
        short,
        positional: args[idx..].to_vec(),
    })
}

/// Trims trailing `\r` and `\n` bytes from toast input identically to upstream `termux-toast`.
#[must_use]
pub fn trim_trailing_newlines(mut bytes: Vec<u8>) -> Vec<u8> {
    while matches!(bytes.last(), Some(b'\n' | b'\r')) {
        bytes.pop();
    }
    bytes
}

#[cfg(unix)]
fn read_stdin_with_timeout(timeout: Duration) -> Result<Vec<u8>, String> {
    use std::os::fd::AsFd;
    use termux_binder::PollEvents;

    let stdin = io::stdin();
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    let mut chunk = [0_u8; 4096];

    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        match termux_binder::poll_fds(Some((stdin.as_fd(), PollEvents::IN)), None, rem) {
            Ok((ev, _)) => {
                if !ev.is_readable() {
                    break;
                }
                let mut handle = stdin.lock();
                match handle.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let allowed = MAX_STDIN_BYTES.saturating_sub(out.len());
                        out.extend_from_slice(&chunk[..n.min(allowed)]);
                        if out.len() >= MAX_STDIN_BYTES {
                            break;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => return Err(format!("stdin read failed: {err}")),
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                let mut buf = Vec::new();
                stdin
                    .lock()
                    .take(MAX_STDIN_BYTES as u64)
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("stdin read failed: {e}"))?;
                return Ok(buf);
            }
            Err(err) => return Err(format!("stdin poll failed: {err}")),
        }
    }
    Ok(out)
}

#[cfg(not(unix))]
fn read_stdin_with_timeout(_timeout: Duration) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    io::stdin()
        .take(MAX_STDIN_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|err| format!("stdin read failed: {err}"))?;
    Ok(buf)
}

/// Runs `termux-toast`.
///
/// # Errors
/// Returns an error string on invalid flags, I/O error, or transport + fallback failure.
pub fn run_toast(args: &[String]) -> Result<(), AppletError> {
    let (background, text_color, gravity, short, positional) = match parse_toast_args(args)
        .map_err(AppletError::fail)?
    {
        ToastParse::Help => {
            println!(
                "Usage: termux-toast [-b color] [-c color] [-g pos] [-s] [text]\nShow text in a Toast (a transient popup).\nThe text to show is either supplied as arguments or read from stdin if no arguments are given.\n -h  show this help\n -b  set background color (default: gray)\n -c  set text color (default: white)\n -g  set position of toast: [top, middle, or bottom] (default: middle)\n -s  only show the toast for a short while"
            );
            return Ok(());
        }
        ToastParse::Run {
            background,
            text_color,
            gravity,
            short,
            positional,
        } => (background, text_color, gravity, short, positional),
    };

    let (raw_text, from_stdin) = if positional.is_empty() {
        (
            read_stdin_with_timeout(TOAST_STDIN_TIMEOUT).map_err(AppletError::fail)?,
            true,
        )
    } else {
        (positional.join(" ").into_bytes(), false)
    };
    let payload = trim_trailing_newlines(raw_text);

    let mut req = ApiRequest::new("Toast").stdin_payload(payload.clone());
    if let Some(bg) = background {
        req = req.extra_str("background", &bg);
    }
    if let Some(fg) = text_color {
        req = req.extra_str("text_color", &fg);
    }
    if let Some(g) = gravity {
        req = req.extra_str("gravity", &g);
    }
    if short {
        req = req.extra_bool("short", true);
    }

    match invoke_api(&req) {
        Ok(_) => Ok(()),
        Err(err) => fallback_stock(
            "termux-toast",
            args,
            from_stdin.then_some(payload.as_slice()),
            &err,
        ),
    }
}

fn validate_hex_color(val: &str) -> Result<(), String> {
    if val.len() == 6 && val.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!(
            "termux-notification: --led-color must be 6 hex digits (RRGGBB), got {val:?}"
        ))
    }
}

fn parse_positive_int(flag: &str, val: &str) -> Result<i64, String> {
    let parsed = val
        .parse::<i64>()
        .map_err(|_| format!("termux-notification: {flag} requires a positive integer"))?;
    if parsed <= 0 {
        return Err(format!(
            "termux-notification: {flag} requires a positive integer"
        ));
    }
    Ok(parsed)
}

fn parse_vibrate_pattern(val: &str) -> Result<Vec<i64>, String> {
    if val.is_empty() {
        return Err("termux-notification: --vibrate requires a comma-separated pattern".to_owned());
    }
    let mut out = Vec::new();
    for part in val.split(',') {
        let ms = part
            .parse::<i64>()
            .map_err(|_| format!("termux-notification: invalid --vibrate duration {part:?}"))?;
        if ms < 0 {
            return Err(format!(
                "termux-notification: --vibrate durations must be non-negative, got {ms}"
            ));
        }
        out.push(ms);
    }
    Ok(out)
}

fn resolve_abs_image_path(path: &str) -> String {
    let pb = PathBuf::from(path);
    if let Ok(canon) = fs::canonicalize(&pb) {
        return canon.to_string_lossy().into_owned();
    }
    if pb.is_absolute() {
        return path.to_owned();
    }
    env::current_dir().map_or_else(
        |_| path.to_owned(),
        |cwd| cwd.join(pb).to_string_lossy().into_owned(),
    )
}

#[derive(Default)]
struct NotificationParseState {
    spec: ApiRequestSpec,
    has_content: bool,
    has_id: bool,
    has_ongoing: bool,
}

enum LongFlagOutcome {
    Continue,
    Help,
    HelpActions,
}

fn apply_notification_long_flag(
    flag: &str,
    inline: Option<&str>,
    args: &[String],
    idx: &mut usize,
    state: &mut NotificationParseState,
) -> Result<LongFlagOutcome, String> {
    if let Some(key) = match flag {
        "--action" => Some("action"),
        "--button1" => Some("button_text_1"),
        "--button1-action" => Some("button_action_1"),
        "--button2" => Some("button_text_2"),
        "--button2-action" => Some("button_action_2"),
        "--button3" => Some("button_text_3"),
        "--button3-action" => Some("button_action_3"),
        "--channel" => Some("channel"),
        "--group" => Some("group"),
        "--id" => Some("id"),
        "--icon" => Some("icon"),
        "--media-next" => Some("media_next"),
        "--media-pause" => Some("media_pause"),
        "--media-play" => Some("media_play"),
        "--media-previous" => Some("media_previous"),
        "--on-delete" => Some("on_delete_action"),
        "--title" => Some("title"),
        _ => None,
    } {
        let val = next_long_opt_value("termux-notification", flag, inline, args, idx)?;
        if key == "id" {
            state.has_id = true;
        }
        state.spec.push_str(key, &val);
        return Ok(LongFlagOutcome::Continue);
    }

    match flag {
        "--help" => return Ok(LongFlagOutcome::Help),
        "--help-actions" => return Ok(LongFlagOutcome::HelpActions),
        "--alert-once" => state.spec.push_bool("alert-once", true),
        "--ongoing" => {
            state.has_ongoing = true;
            state.spec.push_bool("ongoing", true);
        }
        "--sound" => state.spec.push_bool("sound", true),
        "--content" => {
            let val = next_long_opt_value("termux-notification", flag, inline, args, idx)?;
            state.spec.push_str("content", &val);
            state.has_content = true;
        }
        "--image-path" => {
            let raw = next_long_opt_value("termux-notification", flag, inline, args, idx)?;
            state
                .spec
                .push_str("image-path", &resolve_abs_image_path(&raw));
        }
        "--led-color" => {
            let c = next_long_opt_value("termux-notification", flag, inline, args, idx)?;
            validate_hex_color(&c)?;
            state.spec.push_str("led-color", &c);
        }
        "--led-off" => {
            let raw = next_long_opt_value("termux-notification", flag, inline, args, idx)?;
            state
                .spec
                .push_int("led-off", parse_positive_int(flag, &raw)?);
        }
        "--led-on" => {
            let raw = next_long_opt_value("termux-notification", flag, inline, args, idx)?;
            state
                .spec
                .push_int("led-on", parse_positive_int(flag, &raw)?);
        }
        "--priority" => {
            let prio = next_long_opt_value("termux-notification", flag, inline, args, idx)?;
            if !matches!(prio.as_str(), "high" | "low" | "max" | "min" | "default") {
                return Err(format!(
                    "termux-notification: invalid --priority {prio:?} (expected high, low, max, min, or default)"
                ));
            }
            state.spec.push_str("priority", &prio);
        }
        "--type" => {
            let kind = next_long_opt_value("termux-notification", flag, inline, args, idx)?;
            if !matches!(kind.as_str(), "default" | "media") {
                return Err(format!(
                    "termux-notification: invalid --type {kind:?} (expected default or media)"
                ));
            }
            state.spec.push_str("type", &kind);
        }
        "--vibrate" => {
            let raw = next_long_opt_value("termux-notification", flag, inline, args, idx)?;
            let pat = parse_vibrate_pattern(&raw)?;
            state.spec.push_long_array("vibrate", &pat);
        }
        other => return Err(format!("termux-notification: unrecognized option {other}")),
    }
    Ok(LongFlagOutcome::Continue)
}

/// Parses the complete upstream GNU `getopt` flag set of `termux-notification`.
///
/// # Errors
/// Returns an error string on unknown options, missing values, invalid formats, or extra args.
pub fn parse_notification_args(args: &[String]) -> Result<NotificationParse, String> {
    let mut state = NotificationParseState::default();
    let mut idx = 0;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            if idx + 1 < args.len() {
                return Err("termux-notification: unexpected positional arguments".to_owned());
            }
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = long
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            let full_flag = if inline.is_some() {
                format!("--{name}")
            } else {
                arg.clone()
            };
            match apply_notification_long_flag(&full_flag, inline, args, &mut idx, &mut state)? {
                LongFlagOutcome::Help => return Ok(NotificationParse::Help),
                LongFlagOutcome::HelpActions => return Ok(NotificationParse::HelpActions),
                LongFlagOutcome::Continue => {}
            }
            idx += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let mut chars = arg[1..].chars();
            if let Some(ch) = chars.next() {
                let rest = chars.as_str();
                match ch {
                    'h' => return Ok(NotificationParse::Help),
                    'c' => {
                        let v =
                            next_short_opt_value("termux-notification", ch, rest, args, &mut idx)?;
                        state.spec.push_str("content", &v);
                        state.has_content = true;
                    }
                    'i' => {
                        let v =
                            next_short_opt_value("termux-notification", ch, rest, args, &mut idx)?;
                        state.has_id = true;
                        state.spec.push_str("id", &v);
                    }
                    't' => {
                        let v =
                            next_short_opt_value("termux-notification", ch, rest, args, &mut idx)?;
                        state.spec.push_str("title", &v);
                    }
                    other => {
                        return Err(format!("termux-notification: invalid option -{other}"));
                    }
                }
            }
            idx += 1;
            continue;
        }
        return Err(format!(
            "termux-notification: unexpected positional argument {arg:?}"
        ));
    }

    if state.has_ongoing && !state.has_id {
        return Err("termux-notification: --ongoing requires -i/--id".to_owned());
    }

    Ok(NotificationParse::Run {
        req: state.spec,
        has_content: state.has_content,
    })
}

/// Runs `termux-notification`.
///
/// # Errors
/// Returns an error string on invalid flags, stdin read failure, or transport + fallback failure.
pub fn run_notification(args: &[String]) -> Result<(), AppletError> {
    let (spec, has_content) = match parse_notification_args(args).map_err(AppletError::fail)? {
        NotificationParse::Help => {
            println!(
                "Usage: termux-notification [options]\nDisplay a system notification. Content text is specified using -c/--content or read from stdin.\n  --action action          action to execute when pressing the notification\n  --alert-once             do not alert when the notification is edited\n  --button1 text           text to show on the first notification button\n  --button1-action action  action to execute on the first notification button\n  --button2 text           text to show on the second notification button\n  --button2-action action  action to execute on the second notification button\n  --button3 text           text to show on the third notification button\n  --button3-action action  action to execute on the third notification button\n  -c/--content content     content to show in the notification\n  --channel id             notification channel id\n  --group group            notification group\n  -h/--help                show this help\n  --help-actions           show help on notification actions and TERMUX_NOTIFICATION_REPLY\n  -i/--id id               notification id\n  --icon icon-name         set the icon that shows up in the status bar\n  --image-path path        path to an image to display in the notification\n  --led-color rrggbb       color of the blinking led as RRGGBB\n  --led-off milliseconds   number of milliseconds for the LED to be off\n  --led-on milliseconds    number of milliseconds for the LED to be on\n  --media-next action      action to execute on the media-next button\n  --media-pause action     action to execute on the media-pause button\n  --media-play action      action to execute on the media-play button\n  --media-previous action  action to execute on the media-previous button\n  --on-delete action       action to execute when the notification is cleared\n  --ongoing                pin the notification (requires --id)\n  --priority prio          high/low/max/min/default\n  --sound                  play a sound with the notification\n  -t/--title title         notification title to show\n  --type type              notification style (default/media)\n  --vibrate pattern        vibrate pattern, comma separated as in 500,1000,200"
            );
            return Ok(());
        }
        NotificationParse::HelpActions => {
            println!(
                "Notification actions run via the TermuxRS shell.\nDirect-reply button actions receive user text literally in the TERMUX_NOTIFICATION_REPLY environment variable (never shell-interpolated)."
            );
            return Ok(());
        }
        NotificationParse::Run { req, has_content } => (req, has_content),
    };

    let stdin_bytes = if has_content {
        None
    } else {
        let raw = read_stdin_with_timeout(NOTIFICATION_STDIN_TIMEOUT).map_err(AppletError::fail)?;
        Some(trim_trailing_newlines(raw))
    };

    let mut req = ApiRequest::new("Notification");
    req.extras.extend(spec.extras);
    req.typed_extras.extend(spec.typed_extras);
    if let Some(ref bytes) = stdin_bytes {
        req = req.stdin_payload(bytes.clone());
    }

    match invoke_api(&req) {
        Ok(_) => Ok(()),
        Err(err) => fallback_stock("termux-notification", args, stdin_bytes.as_deref(), &err),
    }
}

/// Runs `termux-tts-engines`.
///
/// # Errors
/// Returns an error string on invalid flags, stdout write error, or transport + fallback failure.
pub fn run_tts_engines(args: &[String]) -> Result<(), AppletError> {
    let positional = match parse_getopts_h("termux-tts-engines", args).map_err(AppletError::fail)? {
        GetoptsResult::Help => {
            println!(
                "Usage: termux-tts-engines\nGet information about the available text-to-speech (TTS) engines.\nThe name of an engine may be given to the termux-tts-speak command using the -e option."
            );
            return Ok(());
        }
        GetoptsResult::Positional(pos) => pos,
    };
    if !positional.is_empty() {
        return Err(AppletError::fail("termux-tts-engines: too many arguments"));
    }
    let req = ApiRequest::new("TextToSpeech").extra_str("engine", "LIST_AVAILABLE");
    match invoke_api(&req) {
        Ok(bytes) => {
            io::stdout()
                .write_all(&bytes)
                .map_err(|err| AppletError::fail(format!("stdout write failed: {err}")))?;
            Ok(())
        }
        Err(err) => fallback_stock("termux-tts-engines", args, None, &err),
    }
}

fn parse_positive_float(label: &str, raw: &str) -> Result<f64, String> {
    raw.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
        .ok_or_else(|| format!("termux-tts-speak: invalid {label} {raw:?}"))
}

/// Parses `termux-tts-speak` POSIX `getopts :he:l:n:v:p:r:s:` flags.
///
/// # Errors
/// Returns an error string on unknown flags, missing arguments, or non-numeric pitch/rate.
pub fn parse_tts_speak_args(args: &[String]) -> Result<TtsSpeakParse, String> {
    let mut engine = None;
    let mut language = None;
    let mut region = None;
    let mut variant = None;
    let mut pitch = None;
    let mut rate = None;
    let mut stream = None;
    let mut idx = 0;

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
            if ch == 'h' {
                return Ok(TtsSpeakParse::Help);
            }
            if !matches!(ch, 'e' | 'l' | 'n' | 'v' | 'p' | 'r' | 's') {
                return Err(format!("termux-tts-speak: illegal option -{ch}"));
            }
            let val = next_short_opt_value("termux-tts-speak", ch, rest, args, &mut idx)?;
            match ch {
                'e' => engine = Some(val),
                'l' => language = Some(val),
                'n' => region = Some(val),
                'v' => variant = Some(val),
                'p' => pitch = Some(parse_positive_float("pitch", &val)?),
                'r' => rate = Some(parse_positive_float("rate", &val)?),
                's' => stream = Some(val),
                _ => unreachable!(),
            }
        }
        idx += 1;
    }

    Ok(TtsSpeakParse::Run {
        engine,
        language,
        region,
        variant,
        pitch,
        rate,
        stream,
        positional: args[idx..].to_vec(),
    })
}

/// Runs `termux-tts-speak`.
///
/// # Errors
/// Returns an error string on invalid flags, stdin read failure, or transport + fallback failure.
pub fn run_tts_speak(args: &[String]) -> Result<(), AppletError> {
    let parsed = match parse_tts_speak_args(args).map_err(AppletError::fail)? {
        TtsSpeakParse::Help => {
            println!(
                "Usage: termux-tts-speak [-e engine] [-l language] [-n region] [-v variant] [-p pitch] [-r rate] [-s stream] [text-to-speak]\nSpeak text with a system text-to-speech (TTS) engine. The text to speak is either supplied as arguments or read from stdin if no arguments are given.\n  -e engine    TTS engine to use (see termux-tts-engines)\n  -l language  language to speak in (may be unsupported by the engine)\n  -n region    region of language to speak in\n  -v variant   variant of the language to speak in\n  -p pitch     pitch to use in speech. 1.0 is the normal pitch\n  -r rate      speech rate to use. 1.0 is the normal speech rate\n  -s stream    audio stream to use (default: NOTIFICATION)"
            );
            return Ok(());
        }
        TtsSpeakParse::Run {
            engine,
            language,
            region,
            variant,
            pitch,
            rate,
            stream,
            positional,
        } => (
            engine, language, region, variant, pitch, rate, stream, positional,
        ),
    };
    let (engine, language, region, variant, pitch, rate, stream, positional) = parsed;

    let (payload, from_stdin) = if positional.is_empty() {
        let mut buf = Vec::new();
        io::stdin()
            .take(MAX_STDIN_BYTES as u64)
            .read_to_end(&mut buf)
            .map_err(|err| AppletError::fail(format!("stdin read failed: {err}")))?;
        (buf, true)
    } else {
        (positional.join(" ").into_bytes(), false)
    };

    let mut req = ApiRequest::new("TextToSpeech")
        .stdin_payload(payload.clone())
        .timeout(TTS_SPEAK_TIMEOUT);
    if let Some(v) = engine {
        req = req.extra_str("engine", &v);
    }
    if let Some(v) = language {
        req = req.extra_str("language", &v);
    }
    if let Some(v) = region {
        req = req.extra_str("region", &v);
    }
    if let Some(v) = variant {
        req = req.extra_str("variant", &v);
    }
    if let Some(v) = pitch {
        req = req.extra_float("pitch", v);
    }
    if let Some(v) = rate {
        req = req.extra_float("rate", v);
    }
    if let Some(v) = stream {
        req = req.extra_str("stream", &v);
    }

    match invoke_api(&req) {
        Ok(_) => Ok(()),
        Err(err) => fallback_stock(
            "termux-tts-speak",
            args,
            from_stdin.then_some(payload.as_slice()),
            &err,
        ),
    }
}

/// Parses `termux-vibrate` POSIX `getopts :hd:f` flags.
///
/// # Errors
/// Returns an error string on invalid flags, non-positive duration, or extra positional arguments.
pub fn parse_vibrate_args(args: &[String]) -> Result<VibrateParse, String> {
    let mut duration_ms = 1000_i32;
    let mut force = false;
    let mut idx = 0;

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
                'h' => return Ok(VibrateParse::Help),
                'f' => force = true,
                'd' => {
                    let raw = next_short_opt_value("termux-vibrate", ch, rest, args, &mut idx)?;
                    let val = raw.parse::<i32>().ok().filter(|&v| v > 0).ok_or_else(|| {
                        format!("termux-vibrate: duration must be a positive integer, got {raw:?}")
                    })?;
                    duration_ms = val;
                    break;
                }
                other => return Err(format!("termux-vibrate: illegal option -{other}")),
            }
        }
        idx += 1;
    }

    if idx < args.len() {
        return Err("termux-vibrate: too many arguments".to_owned());
    }
    Ok(VibrateParse::Run { duration_ms, force })
}

/// Runs `termux-vibrate` via Direct-AIDL `IVibratorManagerService` with fail-closed fallback.
///
/// # Errors
/// Returns an error string on invalid flags or transport + fallback failure.
pub fn run_vibrate(args: &[String]) -> Result<(), AppletError> {
    let (duration_ms, force) = match parse_vibrate_args(args).map_err(AppletError::fail)? {
        VibrateParse::Help => {
            println!(
                "Usage: termux-vibrate [-d duration] [-f]\nVibrate the device.\n  -d duration  the duration to vibrate in ms (default: 1000)\n  -f           force vibration even in silent mode"
            );
            return Ok(());
        }
        VibrateParse::Run { duration_ms, force } => (duration_ms, force),
    };
    match vibrate(duration_ms, force) {
        Ok(()) => Ok(()),
        Err(err) => fallback_stock("termux-vibrate", args, None, &err),
    }
}

/// Parses `termux-volume` arguments (`[stream volume]`).
///
/// # Errors
/// Returns an error string on invalid flags, unknown stream, or invalid volume integer.
pub fn parse_volume_args(args: &[String]) -> Result<VolumeParse, String> {
    let positional = match parse_getopts_h("termux-volume", args)? {
        GetoptsResult::Help => return Ok(VolumeParse::Help),
        GetoptsResult::Positional(pos) => pos,
    };
    match positional {
        [] => Ok(VolumeParse::List),
        [stream, vol_str] => {
            if parse_audio_stream(stream).is_none() {
                return Err(format!(
                    "termux-volume: invalid stream {stream:?} (expected alarm, call, music, notification, ring, or system)"
                ));
            }
            let volume = vol_str
                .parse::<i32>()
                .ok()
                .filter(|&v| v >= 0)
                .ok_or_else(|| format!("termux-volume: invalid volume {vol_str:?}"))?;
            Ok(VolumeParse::Set {
                stream: stream.to_ascii_lowercase(),
                volume,
            })
        }
        _ => Err(
            "Usage: termux-volume [stream volume]\nChange volume of audio stream.\nValid audio streams are: alarm, call, music, notification, ring, system"
                .to_owned(),
        ),
    }
}

/// Runs `termux-volume` via Direct-AIDL `IAudioService` with fail-closed fallback.
///
/// # Errors
/// Returns an error string on invalid arguments, stdout failure, or transport + fallback failure.
pub fn run_volume(args: &[String]) -> Result<(), AppletError> {
    match parse_volume_args(args).map_err(AppletError::fail)? {
        VolumeParse::Help => {
            println!(
                "Usage: termux-volume [stream volume]\nChange volume of audio stream.\nValid audio streams are: alarm, call, music, notification, ring, system.\nCalled without arguments, shows information about each audio stream."
            );
            Ok(())
        }
        VolumeParse::List => match volume_list() {
            Ok(bytes) => io::stdout()
                .write_all(&bytes)
                .map_err(|err| AppletError::fail(format!("stdout write failed: {err}"))),
            Err(err) => fallback_stock("termux-volume", args, None, &err),
        },
        VolumeParse::Set { stream, volume } => match volume_set(&stream, volume) {
            Ok(()) => Ok(()),
            Err(err) => fallback_stock("termux-volume", args, None, &err),
        },
    }
}

/// Parses `termux-brightness` arguments (`<0..255 | auto>`).
///
/// # Errors
/// Returns an error string on missing/extra arguments or out-of-range brightness value.
pub fn parse_brightness_args(args: &[String]) -> Result<BrightnessParse, String> {
    let positional = match parse_getopts_h("termux-brightness", args)? {
        GetoptsResult::Help => return Ok(BrightnessParse::Help),
        GetoptsResult::Positional(pos) => pos,
    };
    let [raw] = positional else {
        return Err(
            "Usage: termux-brightness brightness\nSet the screen brightness between 0 and 255 or auto"
                .to_owned(),
        );
    };
    if raw == "auto" {
        return Ok(BrightnessParse::Set(BrightnessTarget::Auto));
    }
    let level = raw.parse::<u8>().map_err(|_| {
        format!("termux-brightness: brightness must be 0..=255 or 'auto', got {raw:?}")
    })?;
    Ok(BrightnessParse::Set(BrightnessTarget::Level(level)))
}

/// Runs `termux-brightness` via Direct-AIDL `IDisplayManager` with fail-closed fallback.
///
/// # Errors
/// Returns an error string on invalid arguments or transport + fallback failure.
pub fn run_brightness(args: &[String]) -> Result<(), AppletError> {
    let target = match parse_brightness_args(args).map_err(AppletError::fail)? {
        BrightnessParse::Help => {
            println!(
                "Usage: termux-brightness brightness\nSet the screen brightness between 0 and 255 or auto"
            );
            return Ok(());
        }
        BrightnessParse::Set(t) => t,
    };
    match brightness_set(target) {
        Ok(()) => Ok(()),
        Err(err) => fallback_stock("termux-brightness", args, None, &err),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BrightnessParse, NotificationParse, ToastParse, TtsSpeakParse, VibrateParse, VolumeParse,
        parse_brightness_args, parse_notification_args, parse_toast_args, parse_tts_speak_args,
        parse_vibrate_args, parse_volume_args, trim_trailing_newlines,
    };
    use termux_ipc::BrightnessTarget;

    fn sv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn toast_parser_matches_upstream_flags_and_trims_newlines() {
        assert_eq!(
            parse_toast_args(&sv(&[
                "-s", "-b", "black", "-c", "white", "-g", "top", "hi", "there"
            ])),
            Ok(ToastParse::Run {
                background: Some("black".to_owned()),
                text_color: Some("white".to_owned()),
                gravity: Some("top".to_owned()),
                short: true,
                positional: sv(&["hi", "there"]),
            })
        );
        assert_eq!(parse_toast_args(&sv(&["-h"])), Ok(ToastParse::Help));
        assert!(parse_toast_args(&sv(&["-g", "left"])).is_err());
        assert_eq!(
            trim_trailing_newlines(b"hello\r\n\n".to_vec()),
            b"hello".to_vec()
        );
    }

    #[test]
    fn notification_parser_preserves_exact_extra_types() {
        let parsed = parse_notification_args(&sv(&[
            "-t",
            "Build Done",
            "--content=All green",
            "-i",
            "42",
            "--group",
            "ci",
            "--channel",
            "alerts",
            "--priority",
            "high",
            "--ongoing",
            "--alert-once",
            "--sound",
            "--vibrate",
            "500,1000,200",
            "--icon",
            "done",
            "--led-color",
            "00FF00",
            "--led-on",
            "300",
            "--led-off",
            "700",
            "--action",
            "termux-toast ok",
            "--on-delete",
            "termux-toast bye",
            "--button1",
            "Open",
            "--button1-action",
            "termux-open-url https://example.invalid",
            "--type",
            "media",
            "--media-next",
            "next",
        ]))
        .expect("valid notification args");

        let NotificationParse::Run { req, has_content } = parsed else {
            panic!("expected Run");
        };
        assert!(has_content);
        let e = &req.extras;
        assert!(e.windows(3).any(|w| w == ["--es", "title", "Build Done"]));
        assert!(e.windows(3).any(|w| w == ["--es", "content", "All green"]));
        assert!(e.windows(3).any(|w| w == ["--es", "id", "42"]));
        assert!(e.windows(3).any(|w| w == ["--ez", "ongoing", "true"]));
        assert!(e.windows(3).any(|w| w == ["--ez", "alert-once", "true"]));
        assert!(e.windows(3).any(|w| w == ["--ez", "sound", "true"]));
        assert!(
            e.windows(3)
                .any(|w| w == ["--ela", "vibrate", "500,1000,200"])
        );
        assert!(e.windows(3).any(|w| w == ["--es", "led-color", "00FF00"]));
        assert!(e.windows(3).any(|w| w == ["--ei", "led-on", "300"]));
        assert!(e.windows(3).any(|w| w == ["--ei", "led-off", "700"]));
        assert!(
            e.windows(3)
                .any(|w| w == ["--es", "on_delete_action", "termux-toast bye"])
        );
        assert!(e.windows(3).any(|w| w == ["--es", "button_text_1", "Open"]));
        assert!(e.windows(3).any(|w| w == ["--es", "media_next", "next"]));

        assert!(parse_notification_args(&sv(&["--led-color", "ZZZZZZ"])).is_err());
        assert!(parse_notification_args(&sv(&["--priority", "urgent"])).is_err());
        assert!(parse_notification_args(&sv(&["--vibrate", "abc"])).is_err());
    }

    #[test]
    fn tts_vibrate_volume_and_brightness_parsers_validate_inputs() {
        assert_eq!(
            parse_tts_speak_args(&sv(&[
                "-e",
                "com.google.tts",
                "-l",
                "de",
                "-n",
                "DE",
                "-v",
                "v1",
                "-p",
                "1.2",
                "-r",
                "0.9",
                "-s",
                "MUSIC",
                "Hallo"
            ])),
            Ok(TtsSpeakParse::Run {
                engine: Some("com.google.tts".to_owned()),
                language: Some("de".to_owned()),
                region: Some("DE".to_owned()),
                variant: Some("v1".to_owned()),
                pitch: Some(1.2),
                rate: Some(0.9),
                stream: Some("MUSIC".to_owned()),
                positional: sv(&["Hallo"]),
            })
        );
        assert!(parse_tts_speak_args(&sv(&["-p", "0"])).is_err());

        assert_eq!(
            parse_vibrate_args(&sv(&["-d", "250", "-f"])),
            Ok(VibrateParse::Run {
                duration_ms: 250,
                force: true,
            })
        );
        assert!(parse_vibrate_args(&sv(&["-d", "0"])).is_err());

        assert_eq!(parse_volume_args(&sv(&[])), Ok(VolumeParse::List));
        assert_eq!(
            parse_volume_args(&sv(&["music", "7"])),
            Ok(VolumeParse::Set {
                stream: "music".to_owned(),
                volume: 7,
            })
        );
        assert!(parse_volume_args(&sv(&["bogus", "3"])).is_err());

        assert_eq!(
            parse_brightness_args(&sv(&["128"])),
            Ok(BrightnessParse::Set(BrightnessTarget::Level(128)))
        );
        assert_eq!(
            parse_brightness_args(&sv(&["auto"])),
            Ok(BrightnessParse::Set(BrightnessTarget::Auto))
        );
        assert!(parse_brightness_args(&sv(&["256"])).is_err());
    }
}
