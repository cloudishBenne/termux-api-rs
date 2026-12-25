//! Pure-Rust fast-path IPC transport for Android `TermuxRS` (`dev.cloudish.termuxrs`) and
//! legacy `Termux:API`.
//!
//! Uses a fail-closed hierarchy:
//! 1. Direct `/dev/binder` AIDL fast paths (`IClipboard`, `IPowerManager`, `IAudioService`,
//!    `IVibratorManagerService`, `IDisplayManager`).
//! 2. Freezer-resistant private `0600` Unix socket bridge (`$PREFIX/var/run/termuxrs-bridge.sock`,
//!    `SO_PEERCRED`, 4-byte-LE versioned framing, `SCM_RIGHTS`, `ppoll(2)` + `IActivityManager`
//!    wake-up for `dev.cloudish.termuxrs`).
//! 3. Legacy `Termux:API` abstract Unix socket + `/dev/binder` / `/system/bin/cmd` fallback when
//!    explicitly running in the legacy `com.termux` profile.

pub mod bridge;

use std::env;
use std::error::Error;
use std::fmt;
use std::time::Duration;

pub use bridge::{
    BRIDGE_HEADER_LEN, BRIDGE_MAGIC, BRIDGE_PROTO_VERSION, BRIDGE_SOCKET_REL_PATH, BridgeEndpoint,
    BridgeExtraValue, BridgeFrame, BridgeFrameKind, BridgeRequest, BridgeResponse,
    DEFAULT_BRIDGE_TIMEOUT, FLAG_HAS_FD, MAX_BRIDGE_FRAME_BYTES, MAX_UNIX_SOCKET_PATH_BYTES,
    PeerPolicy, SHIZUKU_SHELL_UID, TERMUXRS_BRIDGE_WAKE_ACTION, TERMUXRS_PACKAGE, TERMUXRS_SERVICE,
    build_bridge_wake_args, resolve_bridge_endpoint, resolve_process_bridge_endpoint,
};

pub const ANDROID_CMD_BIN: &str = "/system/bin/cmd";
pub const TERMUX_API_RECEIVER: &str = "com.termux.api/.TermuxApiReceiver";
pub const TERMUX_SERVICE: &str = "com.termux/com.termux.app.TermuxService";
pub const DEFAULT_TIMEOUT: Duration = DEFAULT_BRIDGE_TIMEOUT;
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// Active runtime profile controlling bridge vs legacy `com.termux.api` routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeProfile {
    /// `TermuxRS` single-APK profile (`dev.cloudish.termuxrs`) using `termuxrs-bridge.sock`.
    TermuxRs,
    /// Legacy upstream `com.termux` + `com.termux.api` split-APK profile.
    LegacyTermux,
}

/// Resolves the active [`RuntimeProfile`] from explicit package/prefix/bridge environment markers.
///
/// Defaults to [`RuntimeProfile::TermuxRs`] unless legacy `com.termux` is explicitly configured
/// without `TERMUXRS_BRIDGE_SOCK`.
#[must_use]
pub fn resolve_runtime_profile() -> RuntimeProfile {
    if env::var("TERMUXRS_BRIDGE_SOCK").is_ok_and(|v| !v.is_empty()) {
        return RuntimeProfile::TermuxRs;
    }
    for var in ["TERMUX_API_RS_PACKAGE", "TERMUX_APP__PACKAGE_NAME"] {
        if let Ok(pkg) = env::var(var)
            && !pkg.is_empty()
        {
            return if pkg == "com.termux" || pkg == "com.termux.api" {
                RuntimeProfile::LegacyTermux
            } else {
                RuntimeProfile::TermuxRs
            };
        }
    }
    if let Ok(prefix) = env::var("PREFIX") {
        if prefix.contains(TERMUXRS_PACKAGE) {
            return RuntimeProfile::TermuxRs;
        }
        if prefix.contains("/com.termux/") {
            return RuntimeProfile::LegacyTermux;
        }
    }
    RuntimeProfile::TermuxRs
}

#[derive(Debug)]
pub enum IpcError {
    Io(std::io::Error),
    Timeout(&'static str),
    PayloadTooLarge { size: usize, limit: usize },
    Unavailable(String),
    CommandFailed(String),
    InvalidInput(String),
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Timeout(msg) => write!(f, "timeout: {msg}"),
            Self::PayloadTooLarge { size, limit } => {
                write!(f, "output exceeded limit ({size} > {limit} bytes)")
            }
            Self::Unavailable(msg) => write!(f, "transport unavailable: {msg}"),
            Self::CommandFailed(msg) => write!(f, "command failed: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
        }
    }
}

impl Error for IpcError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for IpcError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

/// Request descriptor for a `TermuxRS` bridge or legacy `Termux:API` invocation.
#[derive(Debug, Clone)]
pub struct ApiRequest {
    pub method: String,
    pub action: Option<String>,
    pub extras: Vec<String>,
    pub typed_extras: Vec<(String, BridgeExtraValue)>,
    pub stdin_payload: Option<Vec<u8>>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub user_id: String,
    pub wait_for_cmd_exit: bool,
}

impl ApiRequest {
    #[must_use]
    pub fn new(method: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            action: None,
            extras: Vec::new(),
            typed_extras: Vec::new(),
            stdin_payload: None,
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            user_id: resolve_user_id(),
            wait_for_cmd_exit: true,
        }
    }

    #[must_use]
    pub fn action(mut self, action: &str) -> Self {
        self.action = Some(action.to_owned());
        self.extras.push("-a".to_owned());
        self.extras.push(action.to_owned());
        self
    }

    #[must_use]
    pub fn extra_str(mut self, key: &str, value: &str) -> Self {
        self.extras.push("--es".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(value.to_owned());
        self.typed_extras
            .push((key.to_owned(), BridgeExtraValue::String(value.to_owned())));
        self
    }

    #[must_use]
    pub fn extra_bool(mut self, key: &str, value: bool) -> Self {
        self.extras.push("--ez".to_owned());
        self.extras.push(key.to_owned());
        self.extras
            .push(if value { "true" } else { "false" }.to_owned());
        self.typed_extras
            .push((key.to_owned(), BridgeExtraValue::Bool(value)));
        self
    }

    #[must_use]
    pub fn extra_int(mut self, key: &str, value: i64) -> Self {
        self.extras.push("--ei".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(value.to_string());
        let typed =
            i32::try_from(value).map_or(BridgeExtraValue::Int64(value), BridgeExtraValue::Int32);
        self.typed_extras.push((key.to_owned(), typed));
        self
    }

    #[must_use]
    pub fn extra_long(mut self, key: &str, value: i64) -> Self {
        self.extras.push("--el".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(value.to_string());
        self.typed_extras
            .push((key.to_owned(), BridgeExtraValue::Int64(value)));
        self
    }

    #[must_use]
    pub fn extra_float(mut self, key: &str, value: f64) -> Self {
        self.extras.push("--ef".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(value.to_string());
        #[allow(clippy::cast_possible_truncation)]
        self.typed_extras
            .push((key.to_owned(), BridgeExtraValue::Float32(value as f32)));
        self
    }

    #[must_use]
    pub fn extra_str_array(mut self, key: &str, values: &[String]) -> Self {
        let escaped: Vec<String> = values.iter().map(|s| s.replace(',', "\\,")).collect();
        self.extras.push("--esa".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(escaped.join(","));
        self.typed_extras.push((
            key.to_owned(),
            BridgeExtraValue::StringArray(values.to_vec()),
        ));
        self
    }

    #[must_use]
    pub fn extra_int_array(mut self, key: &str, values: &[i32]) -> Self {
        let csv: Vec<String> = values.iter().map(i32::to_string).collect();
        self.extras.push("--eia".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(csv.join(","));
        self.typed_extras.push((
            key.to_owned(),
            BridgeExtraValue::Int32Array(values.to_vec()),
        ));
        self
    }

    #[must_use]
    pub fn extra_long_array(mut self, key: &str, values: &[i64]) -> Self {
        let mut csv = String::with_capacity(values.len().saturating_mul(6));
        for (idx, val) in values.iter().enumerate() {
            if idx > 0 {
                csv.push(',');
            }
            csv.push_str(&val.to_string());
        }
        self.extras.push("--ela".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(csv);
        self.typed_extras.push((
            key.to_owned(),
            BridgeExtraValue::Int64Array(values.to_vec()),
        ));
        self
    }

    /// Converts this [`ApiRequest`] into a typed binary [`BridgeRequest`].
    #[must_use]
    pub fn to_bridge_request(&self) -> BridgeRequest {
        BridgeRequest {
            method: self.method.clone(),
            action: self.action.clone(),
            extras: self.typed_extras.clone(),
            stdin_payload: self.stdin_payload.clone().unwrap_or_default(),
        }
    }

    #[must_use]
    pub fn stdin_payload(mut self, bytes: Vec<u8>) -> Self {
        self.stdin_payload = Some(bytes);
        self
    }

    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Controls whether the `/system/bin/cmd` fallback waits for child teardown after EOF.
    #[must_use]
    pub fn wait_for_cmd_exit(mut self, wait: bool) -> Self {
        self.wait_for_cmd_exit = wait;
        self
    }
}

/// Result of classifying a direct `IClipboard::getPrimaryClip` `/dev/binder` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectClipboardDecision {
    /// Non-null `ClipData` decoded (including an explicit empty string `""`).
    /// Android's `ClipboardService` only returns a non-null `ClipData` parcel when
    /// clipboard read access was granted, so the fast path is provably safe.
    Allowed(Vec<u8>),
    /// `getPrimaryClip` returned `NoException` with a null `ClipData` (`Ok(None)`).
    /// On Android 10-17 this reply (`00 00 00 00 00 00 00 00`) is wire-identical
    /// between a genuinely cleared clipboard and a silent background access denial
    /// (`ClipboardService: Denying clipboard access ... not in focus`).
    /// Fail closed to `TermuxApiReceiver` so background reads never silently drop data.
    AmbiguousNullFallback,
    /// Direct `/dev/binder` returned an error (unsupported target, remote exception,
    /// rich non-plain clip, etc.); fail closed to `TermuxApiReceiver`.
    ErrorFallback,
}

/// Applies the fail-closed Background-`IClipboard`-Guard to a direct Binder clipboard read.
#[must_use]
pub fn classify_direct_clipboard_get<E>(res: Result<Option<String>, E>) -> DirectClipboardDecision {
    match res {
        Ok(Some(text)) => DirectClipboardDecision::Allowed(text.into_bytes()),
        Ok(None) => DirectClipboardDecision::AmbiguousNullFallback,
        Err(_) => DirectClipboardDecision::ErrorFallback,
    }
}

/// Extracts the effective UID (`euid`, second field on the `Uid:` line) from `/proc/self/status`.
#[must_use]
pub fn parse_euid_from_proc_status(status: &str) -> Option<u32> {
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    let euid_str = line.split_whitespace().nth(2)?;
    euid_str.parse::<u32>().ok()
}

/// Resolves the Android calling package matching the current UID and runtime profile:
/// `"com.android.shell"` when running under `adb shell` / Shizuku (`euid == 2000`),
/// `"dev.cloudish.termuxrs"` under the `TermuxRS` profile, or `"com.termux"` in legacy mode.
#[must_use]
pub fn resolve_calling_package() -> &'static str {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && parse_euid_from_proc_status(&status) == Some(SHIZUKU_SHELL_UID)
    {
        return "com.android.shell";
    }
    match resolve_runtime_profile() {
        RuntimeProfile::TermuxRs => TERMUXRS_PACKAGE,
        RuntimeProfile::LegacyTermux => "com.termux",
    }
}

/// Validates `TERMUX__USER_ID` identically to upstream Termux shell scripts.
#[must_use]
pub fn sanitize_user_id(raw: Option<&str>) -> String {
    match raw {
        Some(val)
            if !val.is_empty()
                && val.bytes().all(|b| b.is_ascii_digit())
                && !(val.len() > 1 && val.starts_with('0')) =>
        {
            val.to_owned()
        }
        _ => "0".to_owned(),
    }
}

/// Resolves the active Android user ID from `TERMUX__USER_ID` (defaults to `"0"`).
#[must_use]
pub fn resolve_user_id() -> String {
    sanitize_user_id(env::var("TERMUX__USER_ID").ok().as_deref())
}

/// Builds `/system/bin/cmd` argv for a `TermuxApiReceiver` broadcast.
#[must_use]
pub fn build_broadcast_args(req: &ApiRequest, in_sock: &str, out_sock: &str) -> Vec<String> {
    let mut args = vec![
        "activity".to_owned(),
        "broadcast".to_owned(),
        "--user".to_owned(),
        req.user_id.clone(),
        "-n".to_owned(),
        TERMUX_API_RECEIVER.to_owned(),
        "--es".to_owned(),
        "api_method".to_owned(),
        req.method.clone(),
        "--es".to_owned(),
        "socket_input".to_owned(),
        in_sock.to_owned(),
        "--es".to_owned(),
        "socket_output".to_owned(),
        out_sock.to_owned(),
    ];
    args.extend(req.extras.iter().cloned());
    args
}

/// Builds `/system/bin/cmd` argv for starting the profile-appropriate foreground/background
/// service (`dev.cloudish.termuxrs/.service.TermuxRsService` in `TermuxRS` profile, or legacy
/// `com.termux/com.termux.app.TermuxService`).
#[must_use]
pub fn build_service_args_for_profile(
    profile: RuntimeProfile,
    subcommand: &str,
    action: &str,
    user_id: &str,
) -> Vec<String> {
    let service = match profile {
        RuntimeProfile::TermuxRs => TERMUXRS_SERVICE,
        RuntimeProfile::LegacyTermux => TERMUX_SERVICE,
    };
    vec![
        "activity".to_owned(),
        subcommand.to_owned(),
        "--user".to_owned(),
        user_id.to_owned(),
        "-a".to_owned(),
        action.to_owned(),
        service.to_owned(),
    ]
}

/// Builds `/system/bin/cmd` argv for starting `TermuxService` with an action.
#[must_use]
pub fn build_service_args(action: &str, user_id: &str) -> Vec<String> {
    build_service_args_with_subcommand("start-service", action, user_id)
}

/// Builds `/system/bin/cmd` argv for starting `TermuxService` via an explicit
/// `activity` subcommand (`start-service` or `start-foreground-service`).
#[must_use]
pub fn build_service_args_with_subcommand(
    subcommand: &str,
    action: &str,
    user_id: &str,
) -> Vec<String> {
    vec![
        "activity".to_owned(),
        subcommand.to_owned(),
        "--user".to_owned(),
        user_id.to_owned(),
        "-a".to_owned(),
        action.to_owned(),
        TERMUX_SERVICE.to_owned(),
    ]
}

/// Validates an optional Android package name or `package/class` component name
/// for `android.intent.action.VIEW` intents.
///
/// Rejects empty strings, leading `-` option flags, whitespace, NUL, control
/// characters, and any characters outside `[A-Za-z0-9._$/]`, with at most one `/`.
///
/// # Errors
/// Returns [`IpcError::InvalidInput`] if `component` is not a valid Android package
/// or `package/class` identifier.
pub fn validate_view_component(component: &str) -> Result<&str, IpcError> {
    if component.is_empty() {
        return Err(IpcError::InvalidInput(
            "component must not be empty".to_owned(),
        ));
    }
    if component.starts_with('-') {
        return Err(IpcError::InvalidInput(
            "component must not start with '-'".to_owned(),
        ));
    }
    if !component
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'$' | b'/'))
    {
        return Err(IpcError::InvalidInput(
            "component contains invalid characters".to_owned(),
        ));
    }
    if let Some((pkg, cls)) = component.split_once('/') {
        if pkg.is_empty()
            || cls.is_empty()
            || cls.contains('/')
            || pkg.starts_with('.')
            || pkg.ends_with('.')
            || pkg.contains("..")
            || cls.ends_with('.')
            || cls.contains("..")
        {
            return Err(IpcError::InvalidInput(
                "component must be a valid Android package/class name".to_owned(),
            ));
        }
    } else if component.starts_with('.') || component.ends_with('.') || component.contains("..") {
        return Err(IpcError::InvalidInput(
            "component must be a valid Android package name".to_owned(),
        ));
    }
    Ok(component)
}

fn view_component_flag(component: &str) -> &'static str {
    if component.contains('/') { "-n" } else { "-p" }
}

/// Builds `/system/bin/cmd` argv for `android.intent.action.VIEW` URL opening.
///
/// # Errors
/// Returns [`IpcError::InvalidInput`] if `component` is not a valid Android package
/// or `package/class` identifier.
pub fn build_view_args(
    url: &str,
    component: Option<&str>,
    user_id: &str,
) -> Result<Vec<String>, IpcError> {
    let validated_component = component.map(validate_view_component).transpose()?;
    let mut args = vec![
        "activity".to_owned(),
        "start".to_owned(),
        "--user".to_owned(),
        user_id.to_owned(),
        "-a".to_owned(),
        "android.intent.action.VIEW".to_owned(),
        "-d".to_owned(),
        url.to_owned(),
    ];
    if let Some(comp) = validated_component {
        args.push(view_component_flag(comp).to_owned());
        args.push(comp.to_owned());
    }
    Ok(args)
}

/// Target brightness value for `termux-brightness`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrightnessTarget {
    Level(u8),
    Auto,
}

/// Canonical Termux audio stream names and their Android `AudioManager.STREAM_*` IDs.
pub const AUDIO_STREAMS: &[(&str, i32)] = &[
    ("alarm", 4),
    ("call", 0),
    ("notification", 5),
    ("ring", 2),
    ("system", 1),
    ("music", 3),
];

/// Resolves a Termux `termux-volume` stream name to its Android `AudioManager.STREAM_*` ID.
#[must_use]
pub fn parse_audio_stream(name: &str) -> Option<i32> {
    match name.to_ascii_lowercase().as_str() {
        "call" => Some(0),
        "system" => Some(1),
        "ring" => Some(2),
        "music" => Some(3),
        "alarm" => Some(4),
        "notification" => Some(5),
        _ => None,
    }
}

/// Formats audio stream volume snapshots matching upstream `termux-volume` JSON output.
#[must_use]
pub fn format_volume_json(entries: &[(&str, i32, i32)]) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut out = String::from("[\n");
    for (idx, &(stream, volume, max_volume)) in entries.iter().enumerate() {
        let comma = if idx + 1 < entries.len() { "," } else { "" };
        let _ = writeln!(
            out,
            "  {{\n    \"stream\": \"{stream}\",\n    \"volume\": {volume},\n    \"max_volume\": {max_volume}\n  }}{comma}"
        );
    }
    out.push_str("]\n");
    out.into_bytes()
}

#[cfg(any(
    target_os = "android",
    all(target_os = "linux", target_arch = "aarch64")
))]
mod android {
    use super::{
        ANDROID_CMD_BIN, AUDIO_STREAMS, ApiRequest, BrightnessTarget, DirectClipboardDecision,
        IpcError, RuntimeProfile, build_broadcast_args, build_view_args,
        classify_direct_clipboard_get, format_volume_json, parse_audio_stream,
        resolve_calling_package, resolve_runtime_profile, resolve_user_id, validate_view_component,
        view_component_flag,
    };
    use std::env;
    use std::fmt::Write as _;
    use std::io::{self, ErrorKind, Read, Write};
    use std::net::Shutdown;
    #[cfg(target_os = "android")]
    use std::os::android::net::SocketAddrExt;
    use std::os::fd::AsFd;
    #[cfg(not(target_os = "android"))]
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use termux_binder::{BinderError, PollEvents};

    struct InvokeTimings {
        transport: &'static str,
        bind: u128,
        dispatch: u128,
        out_accept: u128,
        out_eof: u128,
        reap: u128,
        total: u128,
        in_times: Option<(u128, u128)>,
    }

    fn profiling_enabled() -> bool {
        env::var_os("TERMUX_API_RS_PROFILE").is_some()
    }

    fn binder_enabled() -> bool {
        termux_binder::is_supported() && env::var_os("TERMUX_API_RS_DISABLE_BINDER").is_none()
    }

    fn emit_invoke_profile(method: &str, t: &InvokeTimings) {
        let dt_dispatch = t.dispatch.saturating_sub(t.bind);
        let dt_accept = t.out_accept.saturating_sub(t.dispatch);
        let dt_eof = t.out_eof.saturating_sub(t.out_accept);
        let dt_reap = t.reap.saturating_sub(t.out_eof);
        let dt_tail = t.total.saturating_sub(t.reap);
        if let Some((in_acc, in_wr)) = t.in_times {
            eprintln!(
                "[profile] transport={} method={method} total={}us | bind={} tx={} out_accept={} out_eof={} reap={} tail={} | in_accept@{} in_write@{}",
                t.transport,
                t.total,
                t.bind,
                dt_dispatch,
                dt_accept,
                dt_eof,
                dt_reap,
                dt_tail,
                in_acc,
                in_wr
            );
        } else {
            eprintln!(
                "[profile] transport={} method={method} total={}us | bind={} tx={} out_accept={} out_eof={} reap={} tail={}",
                t.transport, t.total, t.bind, dt_dispatch, dt_accept, dt_eof, dt_reap, dt_tail
            );
        }
    }

    fn random_socket_name(prefix: &str) -> Result<String, IpcError> {
        let mut bytes = [0_u8; 8];
        termux_binder::fill_random(&mut bytes)
            .map_err(|err| IpcError::Unavailable(format!("CSPRNG failed: {err}")))?;
        let mut name = String::with_capacity(prefix.len() + 16);
        name.push_str(prefix);
        for b in bytes {
            let _ = write!(name, "{b:02x}");
        }
        Ok(name)
    }

    fn bind_abstract(name: &str) -> Result<(SocketAddr, UnixListener), IpcError> {
        let addr = SocketAddr::from_abstract_name(name.as_bytes())
            .map_err(|err| IpcError::Unavailable(format!("abstract socket name error: {err}")))?;
        let listener = UnixListener::bind_addr(&addr)
            .map_err(|err| IpcError::Unavailable(format!("abstract socket bind failed: {err}")))?;
        Ok((addr, listener))
    }

    struct BinderOutRead {
        bytes: Vec<u8>,
        accept_us: u128,
        eof_us: u128,
    }

    struct SocketPair {
        in_addr: SocketAddr,
        in_listener: UnixListener,
        out_listener: UnixListener,
    }

    struct BinderRunOutcome {
        tx_us: u128,
        out_read: BinderOutRead,
        in_times: Option<(u128, u128)>,
    }

    enum BinderAttempt<T> {
        Done(Result<T, IpcError>),
        FallbackToCmd,
    }

    fn classify_binder_err<T>(err: BinderError) -> BinderAttempt<T> {
        match err {
            BinderError::Unsupported
            | BinderError::Unavailable(_)
            | BinderError::Protocol(_)
            | BinderError::OemDrift { .. } => BinderAttempt::FallbackToCmd,
            BinderError::CommandFailed(msg) => {
                BinderAttempt::Done(Err(IpcError::CommandFailed(msg)))
            }
            BinderError::RemoteException(code) => BinderAttempt::Done(Err(
                IpcError::CommandFailed(format!("binder remote exception {code}")),
            )),
        }
    }

    fn feed_input_scoped(
        listener: &UnixListener,
        payload: &[u8],
        accepted: &AtomicBool,
        cancel: &AtomicBool,
        t0: Instant,
        deadline: Instant,
    ) -> Result<(u128, u128), IpcError> {
        listener.set_nonblocking(true)?;
        let mut stream = loop {
            if cancel.load(Ordering::Acquire) {
                return Err(IpcError::Timeout("stdin feeder cancelled"));
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    accepted.store(true, Ordering::Release);
                    if cancel.load(Ordering::Acquire) {
                        return Err(IpcError::Timeout("stdin feeder cancelled"));
                    }
                    break stream;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(IpcError::Timeout(
                            "termux-api stdin socket accept timed out",
                        ));
                    }
                    let _ = termux_binder::poll_fds(
                        Some((listener.as_fd(), PollEvents::IN)),
                        None,
                        rem,
                    )?;
                }
                Err(err) => return Err(IpcError::Io(err)),
            }
        };
        let t_in_accept = t0.elapsed().as_micros();
        stream.set_nonblocking(true)?;
        let mut written = 0_usize;
        while written < payload.len() {
            if cancel.load(Ordering::Acquire) {
                return Err(IpcError::Timeout("stdin feeder cancelled"));
            }
            match stream.write(&payload[written..]) {
                Ok(0) => break,
                Ok(n) => written += n,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if err.kind() == ErrorKind::BrokenPipe => break,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(IpcError::Timeout("termux-api stdin socket write timed out"));
                    }
                    let _ = termux_binder::poll_fds(
                        Some((stream.as_fd(), PollEvents::OUT)),
                        None,
                        rem,
                    )?;
                }
                Err(err) => return Err(IpcError::Io(err)),
            }
        }
        let _ = stream.shutdown(Shutdown::Write);
        let t_in_write = t0.elapsed().as_micros();
        Ok((t_in_accept, t_in_write))
    }

    fn accept_and_read_out(
        listener: &UnixListener,
        max_bytes: usize,
        t0: Instant,
        deadline: Instant,
    ) -> Result<BinderOutRead, IpcError> {
        listener.set_nonblocking(true)?;
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(IpcError::Timeout(
                            "termux-api abstract socket accept timed out",
                        ));
                    }
                    let _ = termux_binder::poll_fds(
                        Some((listener.as_fd(), PollEvents::IN)),
                        None,
                        rem,
                    )?;
                }
                Err(err) => return Err(IpcError::Io(err)),
            }
        };
        let accept_us = t0.elapsed().as_micros();
        stream.set_nonblocking(true)?;
        let mut bytes = Vec::with_capacity(256);
        let mut chunk = [0_u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let new_len = bytes.len() + n;
                    if new_len > max_bytes {
                        return Err(IpcError::PayloadTooLarge {
                            size: new_len,
                            limit: max_bytes,
                        });
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(IpcError::Timeout("termux-api output read timed out"));
                    }
                    let _ =
                        termux_binder::poll_fds(Some((stream.as_fd(), PollEvents::IN)), None, rem)?;
                }
                Err(err) => return Err(IpcError::Io(err)),
            }
        }
        let eof_us = t0.elapsed().as_micros();
        Ok(BinderOutRead {
            bytes,
            accept_us,
            eof_us,
        })
    }

    fn run_binder_with_input(
        shell_args: &[String],
        sockets: &SocketPair,
        payload: &[u8],
        max_bytes: usize,
        t0: Instant,
        deadline: Instant,
    ) -> BinderAttempt<BinderRunOutcome> {
        let accepted = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            let feeder = scope.spawn(|| {
                feed_input_scoped(
                    &sockets.in_listener,
                    payload,
                    &accepted,
                    &cancel,
                    t0,
                    deadline,
                )
            });
            if let Err(err) = termux_binder::shell_activity(shell_args) {
                if !accepted.load(Ordering::Acquire) {
                    wake_listener(&sockets.in_addr, &cancel);
                }
                let _ = feeder.join();
                return classify_binder_err(err);
            }
            let tx_us = t0.elapsed().as_micros();
            let out_read_res = accept_and_read_out(&sockets.out_listener, max_bytes, t0, deadline);
            if !accepted.load(Ordering::Acquire) {
                wake_listener(&sockets.in_addr, &cancel);
            }
            let feeder_res = match feeder.join() {
                Ok(res) => res,
                Err(_) => Err(IpcError::Unavailable(
                    "stdin feeder thread panicked".to_owned(),
                )),
            };
            match (out_read_res, feeder_res) {
                (Ok(out_read), Ok(in_timings)) => BinderAttempt::Done(Ok(BinderRunOutcome {
                    tx_us,
                    out_read,
                    in_times: Some(in_timings),
                })),
                (Err(err), _) | (_, Err(err)) => BinderAttempt::Done(Err(err)),
            }
        })
    }

    fn try_invoke_api_binder(req: &ApiRequest) -> BinderAttempt<Vec<u8>> {
        let profile = profiling_enabled();
        let t0 = Instant::now();
        let deadline = t0 + req.timeout;

        let out_name = match random_socket_name("tapi_out_") {
            Ok(o) => o,
            Err(e) => return BinderAttempt::Done(Err(e)),
        };
        let (_, out_listener) = match bind_abstract(&out_name) {
            Ok(o) => o,
            Err(e) => return BinderAttempt::Done(Err(e)),
        };

        let (t_bind, outcome) = if let Some(payload) = req.stdin_payload.as_deref() {
            let in_name = match random_socket_name("tapi_in_") {
                Ok(i) => i,
                Err(e) => return BinderAttempt::Done(Err(e)),
            };
            let (in_addr, in_listener) = match bind_abstract(&in_name) {
                Ok(i) => i,
                Err(e) => return BinderAttempt::Done(Err(e)),
            };
            let t_bind = t0.elapsed().as_micros();
            let sockets = SocketPair {
                in_addr,
                in_listener,
                out_listener,
            };
            let full_args = build_broadcast_args(req, &in_name, &out_name);
            let outcome = match run_binder_with_input(
                &full_args[1..],
                &sockets,
                payload,
                req.max_output_bytes,
                t0,
                deadline,
            ) {
                BinderAttempt::Done(Ok(res)) => res,
                BinderAttempt::Done(Err(err)) => return BinderAttempt::Done(Err(err)),
                BinderAttempt::FallbackToCmd => return BinderAttempt::FallbackToCmd,
            };
            drop(sockets);
            (t_bind, outcome)
        } else {
            let t_bind = t0.elapsed().as_micros();
            let mut shell_args: Vec<&str> = Vec::with_capacity(11 + req.extras.len());
            shell_args.extend_from_slice(&[
                "broadcast",
                "--user",
                &req.user_id,
                "-n",
                super::TERMUX_API_RECEIVER,
                "--es",
                "api_method",
                &req.method,
                "--es",
                "socket_output",
                &out_name,
            ]);
            for extra in &req.extras {
                shell_args.push(extra.as_str());
            }
            if let Err(err) = termux_binder::shell_activity_strs(&shell_args) {
                return classify_binder_err(err);
            }
            let tx_us = t0.elapsed().as_micros();
            let out_read =
                match accept_and_read_out(&out_listener, req.max_output_bytes, t0, deadline) {
                    Ok(r) => r,
                    Err(err) => return BinderAttempt::Done(Err(err)),
                };
            drop(out_listener);
            (
                t_bind,
                BinderRunOutcome {
                    tx_us,
                    out_read,
                    in_times: None,
                },
            )
        };

        if profile {
            emit_invoke_profile(
                &req.method,
                &InvokeTimings {
                    transport: "binder",
                    bind: t_bind,
                    dispatch: outcome.tx_us,
                    out_accept: outcome.out_read.accept_us,
                    out_eof: outcome.out_read.eof_us,
                    reap: outcome.out_read.eof_us,
                    total: t0.elapsed().as_micros(),
                    in_times: outcome.in_times,
                },
            );
        }
        BinderAttempt::Done(Ok(outcome.out_read.bytes))
    }

    fn wake_listener(addr: &SocketAddr, flag: &AtomicBool) {
        flag.store(true, Ordering::Release);
        let _ = UnixStream::connect_addr(addr);
    }

    fn kill_pid(pid: u32) {
        let pid_str = pid.to_string();
        if Command::new("/system/bin/kill")
            .args(["-9", &pid_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            let _ = Command::new("kill")
                .args(["-9", &pid_str])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    struct WatchState {
        done: bool,
        cmd_exited: bool,
        cmd_error: Option<String>,
        timed_out: bool,
    }

    struct ApiWatchdog {
        state: Arc<(Mutex<WatchState>, Condvar)>,
        in_addr: SocketAddr,
        in_cancel: Arc<AtomicBool>,
        child_pid: u32,
        cmd_thread: Option<JoinHandle<io::Result<ExitStatus>>>,
        timer_thread: Option<JoinHandle<()>>,
        feeder: Option<JoinHandle<Result<(u128, u128), IpcError>>>,
        reap_child_on_exit: bool,
    }

    impl ApiWatchdog {
        fn mark_done(&self) {
            let (lock, cvar) = &*self.state;
            if let Ok(mut st) = lock.lock() {
                st.done = true;
                cvar.notify_all();
            }
        }

        fn join_timer(&mut self) {
            self.mark_done();
            if let Some(h) = self.timer_thread.take() {
                let _ = h.join();
            }
        }

        fn join_cmd(&mut self) -> Result<ExitStatus, IpcError> {
            let Some(h) = self.cmd_thread.take() else {
                return Err(IpcError::Unavailable("cmd watcher missing".to_owned()));
            };
            match h.join() {
                Ok(Ok(status)) => Ok(status),
                Ok(Err(err)) => Err(IpcError::Io(err)),
                Err(_) => Err(IpcError::Unavailable("cmd watcher panicked".to_owned())),
            }
        }

        fn join_feeder(&mut self) -> Result<Option<(u128, u128)>, IpcError> {
            match self.feeder.take() {
                Some(h) => match h.join() {
                    Ok(Ok(times)) => Ok(Some(times)),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(IpcError::Unavailable(
                        "stdin feeder thread panicked".to_owned(),
                    )),
                },
                None => Ok(None),
            }
        }

        fn classify_cancel(&self) -> IpcError {
            let (lock, _) = &*self.state;
            if let Ok(st) = lock.lock() {
                if let Some(msg) = &st.cmd_error {
                    return IpcError::CommandFailed(msg.clone());
                }
                if st.timed_out {
                    return IpcError::Timeout("termux-api abstract socket accept timed out");
                }
            }
            IpcError::Timeout("termux-api abstract socket accept cancelled")
        }
    }

    impl Drop for ApiWatchdog {
        fn drop(&mut self) {
            self.mark_done();
            if let Some(h) = self.timer_thread.take() {
                let _ = h.join();
            }
            if self.feeder.is_some() {
                wake_listener(&self.in_addr, &self.in_cancel);
                if let Some(h) = self.feeder.take() {
                    let _ = h.join();
                }
            }
            if self.reap_child_on_exit
                && let Some(h) = self.cmd_thread.take()
            {
                let exited = self.state.0.lock().is_ok_and(|st| st.cmd_exited);
                if !exited {
                    kill_pid(self.child_pid);
                }
                let _ = h.join();
            }
        }
    }

    fn spawn_feeder(
        listener: UnixListener,
        payload: Vec<u8>,
        cancel: Arc<AtomicBool>,
        t0: Instant,
        deadline: Instant,
    ) -> JoinHandle<Result<(u128, u128), IpcError>> {
        thread::spawn(move || -> Result<(u128, u128), IpcError> {
            let (mut stream, _) = listener.accept()?;
            if cancel.load(Ordering::Acquire) {
                return Err(IpcError::Timeout("stdin feeder cancelled"));
            }
            let t_in_accept = t0.elapsed().as_micros();
            let rem = deadline.saturating_duration_since(Instant::now());
            let _ = stream.set_write_timeout(Some(rem.max(Duration::from_millis(1))));
            stream.write_all(&payload)?;
            let _ = stream.shutdown(Shutdown::Write);
            let t_in_write = t0.elapsed().as_micros();
            Ok((t_in_accept, t_in_write))
        })
    }

    fn spawn_cmd_watcher(
        mut child: Child,
        state: Arc<(Mutex<WatchState>, Condvar)>,
        out_addr: SocketAddr,
        out_cancel: Arc<AtomicBool>,
    ) -> JoinHandle<io::Result<ExitStatus>> {
        thread::spawn(move || {
            let res = child.wait();
            let failed_msg = match &res {
                Ok(status) if !status.success() => {
                    Some(format!("{ANDROID_CMD_BIN} exited with {status}"))
                }
                Err(err) => Some(format!("{ANDROID_CMD_BIN} wait failed: {err}")),
                Ok(_) => None,
            };
            let (lock, cvar) = &*state;
            if let Ok(mut st) = lock.lock() {
                st.cmd_exited = true;
                if let Some(msg) = failed_msg {
                    st.cmd_error = Some(msg);
                    if !st.done {
                        wake_listener(&out_addr, &out_cancel);
                    }
                }
                cvar.notify_all();
            }
            res
        })
    }

    fn spawn_deadline_timer(
        deadline: Instant,
        state: Arc<(Mutex<WatchState>, Condvar)>,
        out_addr: SocketAddr,
        out_cancel: Arc<AtomicBool>,
        child_pid: u32,
    ) -> JoinHandle<()> {
        thread::spawn(move || {
            let (lock, cvar) = &*state;
            let Ok(mut st) = lock.lock() else {
                return;
            };
            while !st.done {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    st.timed_out = true;
                    let exited = st.cmd_exited;
                    drop(st);
                    wake_listener(&out_addr, &out_cancel);
                    if !exited {
                        kill_pid(child_pid);
                    }
                    return;
                }
                let Ok((guard, _)) = cvar.wait_timeout(st, rem) else {
                    return;
                };
                st = guard;
            }
        })
    }

    fn read_bounded_output(
        stream: UnixStream,
        deadline: Instant,
        max_bytes: usize,
    ) -> Result<Vec<u8>, IpcError> {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(IpcError::Timeout("termux-api output read timed out"));
        }
        let _ = stream.set_read_timeout(Some(rem));
        let mut buf = Vec::new();
        let cap = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
        stream.take(cap).read_to_end(&mut buf)?;
        if buf.len() > max_bytes {
            return Err(IpcError::PayloadTooLarge {
                size: buf.len(),
                limit: max_bytes,
            });
        }
        Ok(buf)
    }

    fn invoke_api_cmd(req: &ApiRequest) -> Result<Vec<u8>, IpcError> {
        let profile = profiling_enabled();
        let t0 = Instant::now();
        let deadline = t0 + req.timeout;
        let in_name = random_socket_name("tapi_in_")?;
        let out_name = random_socket_name("tapi_out_")?;
        let (in_addr, in_listener) = bind_abstract(&in_name)?;
        let (out_addr, out_listener) = bind_abstract(&out_name)?;
        let t_bind = t0.elapsed().as_micros();

        let args = build_broadcast_args(req, &in_name, &out_name);
        let child = Command::new(ANDROID_CMD_BIN)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                IpcError::Unavailable(format!("failed to spawn {ANDROID_CMD_BIN}: {err}"))
            })?;
        let child_pid = child.id();
        let t_spawn = t0.elapsed().as_micros();

        let in_cancel = Arc::new(AtomicBool::new(false));
        let out_cancel = Arc::new(AtomicBool::new(false));
        let state = Arc::new((
            Mutex::new(WatchState {
                done: false,
                cmd_exited: false,
                cmd_error: None,
                timed_out: false,
            }),
            Condvar::new(),
        ));

        let feeder = req.stdin_payload.clone().map(|payload| {
            spawn_feeder(in_listener, payload, Arc::clone(&in_cancel), t0, deadline)
        });
        let cmd_thread = spawn_cmd_watcher(
            child,
            Arc::clone(&state),
            out_addr.clone(),
            Arc::clone(&out_cancel),
        );
        let timer_thread = spawn_deadline_timer(
            deadline,
            Arc::clone(&state),
            out_addr,
            Arc::clone(&out_cancel),
            child_pid,
        );

        let mut watchdog = ApiWatchdog {
            state,
            in_addr,
            in_cancel,
            child_pid,
            cmd_thread: Some(cmd_thread),
            timer_thread: Some(timer_thread),
            feeder,
            reap_child_on_exit: true,
        };

        let (stream, _) = out_listener.accept()?;
        if out_cancel.load(Ordering::Acquire) {
            return Err(watchdog.classify_cancel());
        }
        let t_out_accept = t0.elapsed().as_micros();

        let buf = read_bounded_output(stream, deadline, req.max_output_bytes)?;
        let t_out_eof = t0.elapsed().as_micros();

        let in_times = watchdog.join_feeder()?;
        watchdog.join_timer();

        if req.wait_for_cmd_exit {
            let status = watchdog.join_cmd()?;
            if !status.success() {
                return Err(IpcError::CommandFailed(format!(
                    "{ANDROID_CMD_BIN} exited with {status}"
                )));
            }
        } else {
            watchdog.reap_child_on_exit = false;
            let _ = watchdog.cmd_thread.take();
        }
        let t_reap = t0.elapsed().as_micros();

        if profile {
            emit_invoke_profile(
                &req.method,
                &InvokeTimings {
                    transport: "cmd",
                    bind: t_bind,
                    dispatch: t_spawn,
                    out_accept: t_out_accept,
                    out_eof: t_out_eof,
                    reap: t_reap,
                    total: t0.elapsed().as_micros(),
                    in_times,
                },
            );
        }
        Ok(buf)
    }

    pub fn invoke_api(req: &ApiRequest) -> Result<Vec<u8>, IpcError> {
        if resolve_runtime_profile() == RuntimeProfile::TermuxRs {
            let bridge_req = req.to_bridge_request();
            let resp = crate::bridge::invoke_bridge(&bridge_req, req.timeout)?;
            if let Some(err) = resp.error {
                return Err(IpcError::CommandFailed(err));
            }
            return Ok(resp.stdout);
        }
        if binder_enabled()
            && let BinderAttempt::Done(res) = try_invoke_api_binder(req)
        {
            return res;
        }
        invoke_api_cmd(req)
    }

    fn run_cmd_only(args: &[String], timeout: Duration) -> Result<(), IpcError> {
        let profile = profiling_enabled();
        let t0 = Instant::now();
        let mut child = Command::new(ANDROID_CMD_BIN)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                IpcError::Unavailable(format!("failed to spawn {ANDROID_CMD_BIN}: {err}"))
            })?;
        let child_pid = child.id();
        let t_spawn = t0.elapsed().as_micros();

        let done = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let done_bg = Arc::clone(&done);
        let timer = thread::spawn(move || {
            let (lock, cvar) = &*done_bg;
            let Ok(guard) = lock.lock() else {
                return;
            };
            if guard.0 {
                return;
            }
            let Ok((mut st, wait_res)) = cvar.wait_timeout(guard, timeout) else {
                return;
            };
            if !st.0 && wait_res.timed_out() {
                st.1 = true;
                drop(st);
                kill_pid(child_pid);
            }
        });

        let status = child.wait()?;
        let timed_out = {
            let (lock, cvar) = &*done;
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.0 = true;
            let to = st.1;
            cvar.notify_one();
            to
        };
        let _ = timer.join();

        let t_total = t0.elapsed().as_micros();
        if profile {
            let sub = args.get(1).map_or("cmd", String::as_str);
            let dt_wait = t_total.saturating_sub(t_spawn);
            eprintln!(
                "[profile] transport=cmd cmd={sub} total={t_total}us | spawn={t_spawn} wait={dt_wait}"
            );
        }
        if timed_out {
            return Err(IpcError::Timeout("cmd subprocess timed out"));
        }
        if status.success() {
            Ok(())
        } else {
            Err(IpcError::CommandFailed(format!(
                "{ANDROID_CMD_BIN} exited with {status}"
            )))
        }
    }

    fn try_binder_activity_strs(shell_args: &[&str]) -> BinderAttempt<()> {
        let profile = profiling_enabled();
        let t0 = Instant::now();
        match termux_binder::shell_activity_strs(shell_args) {
            Ok(()) => {
                if profile {
                    let sub = shell_args.first().copied().unwrap_or("activity");
                    let dt = t0.elapsed().as_micros();
                    eprintln!("[profile] transport=binder cmd={sub} total={dt}us");
                }
                BinderAttempt::Done(Ok(()))
            }
            Err(
                BinderError::Unsupported
                | BinderError::Unavailable(_)
                | BinderError::Protocol(_)
                | BinderError::OemDrift { .. },
            ) => BinderAttempt::FallbackToCmd,
            Err(BinderError::CommandFailed(msg)) => {
                BinderAttempt::Done(Err(IpcError::CommandFailed(msg)))
            }
            Err(BinderError::RemoteException(code)) => BinderAttempt::Done(Err(
                IpcError::CommandFailed(format!("binder remote exception {code}")),
            )),
        }
    }

    pub fn start_service(action: &str, timeout: Duration) -> Result<(), IpcError> {
        let uid = resolve_user_id();
        let profile = resolve_runtime_profile();
        let service = match profile {
            RuntimeProfile::TermuxRs => super::TERMUXRS_SERVICE,
            RuntimeProfile::LegacyTermux => super::TERMUX_SERVICE,
        };

        if binder_enabled() {
            let shell_args = [
                "start-service",
                "--user",
                uid.as_str(),
                "-a",
                action,
                service,
            ];
            match try_binder_activity_strs(&shell_args) {
                BinderAttempt::Done(Ok(())) => return Ok(()),
                BinderAttempt::Done(Err(IpcError::CommandFailed(_))) => {
                    let fg_shell_args = [
                        "start-foreground-service",
                        "--user",
                        uid.as_str(),
                        "-a",
                        action,
                        service,
                    ];
                    if let BinderAttempt::Done(res) = try_binder_activity_strs(&fg_shell_args) {
                        return res;
                    }
                }
                BinderAttempt::Done(Err(err)) => return Err(err),
                BinderAttempt::FallbackToCmd => {}
            }
        }

        let args = super::build_service_args_for_profile(profile, "start-service", action, &uid);
        match run_cmd_only(&args, timeout) {
            Ok(()) => Ok(()),
            Err(IpcError::CommandFailed(_)) => {
                let fg_args = super::build_service_args_for_profile(
                    profile,
                    "start-foreground-service",
                    action,
                    &uid,
                );
                run_cmd_only(&fg_args, timeout)
            }
            Err(err) => Err(err),
        }
    }

    const MAX_DIRECT_BINDER_CLIP_BYTES: usize = 512 * 1024;

    fn direct_clipboard_enabled() -> bool {
        binder_enabled() && env::var_os("TERMUX_API_RS_DISABLE_DIRECT_CLIPBOARD").is_none()
    }

    pub fn clipboard_get() -> Result<Vec<u8>, IpcError> {
        if direct_clipboard_enabled() {
            let profile = profiling_enabled();
            let t0 = Instant::now();
            let uid = resolve_user_id().parse::<i32>().unwrap_or(0);
            let pkg = calling_package();
            match classify_direct_clipboard_get(termux_binder::clipboard_get(&pkg, uid)) {
                DirectClipboardDecision::Allowed(bytes) => {
                    if profile {
                        eprintln!(
                            "[profile] transport=iclipboard method=getPrimaryClip total={}us bytes={}",
                            t0.elapsed().as_micros(),
                            bytes.len()
                        );
                    }
                    return Ok(bytes);
                }
                DirectClipboardDecision::AmbiguousNullFallback => {
                    if profile {
                        eprintln!(
                            "[profile] transport=iclipboard method=getPrimaryClip guard=ambiguous_null_fallback total={}us",
                            t0.elapsed().as_micros()
                        );
                    }
                }
                DirectClipboardDecision::ErrorFallback => {
                    if profile {
                        eprintln!(
                            "[profile] transport=iclipboard method=getPrimaryClip guard=error_fallback total={}us",
                            t0.elapsed().as_micros()
                        );
                    }
                }
            }
        }
        let req = ApiRequest::new("Clipboard").wait_for_cmd_exit(false);
        invoke_api(&req)
    }

    pub fn clipboard_set(payload: &[u8]) -> Result<(), IpcError> {
        if direct_clipboard_enabled()
            && payload.len() <= MAX_DIRECT_BINDER_CLIP_BYTES
            && let Ok(text) = std::str::from_utf8(payload)
        {
            let profile = profiling_enabled();
            let t0 = Instant::now();
            let uid = resolve_user_id().parse::<i32>().unwrap_or(0);
            let pkg = calling_package();
            if termux_binder::clipboard_set(text, &pkg, uid).is_ok() {
                if profile {
                    eprintln!(
                        "[profile] transport=iclipboard method=setPrimaryClip total={}us bytes={}",
                        t0.elapsed().as_micros(),
                        payload.len()
                    );
                }
                return Ok(());
            }
        }
        let req = ApiRequest::new("Clipboard")
            .extra_str("api_version", "2")
            .extra_bool("set", true)
            .stdin_payload(payload.to_vec())
            .wait_for_cmd_exit(false);
        invoke_api(&req).map(|_| ())
    }

    pub fn start_view(
        url: &str,
        component: Option<&str>,
        timeout: Duration,
    ) -> Result<(), IpcError> {
        let validated_component = component.map(validate_view_component).transpose()?;
        let uid = resolve_user_id();
        if binder_enabled() {
            let mut shell_args = [
                "start",
                "--user",
                uid.as_str(),
                "-a",
                "android.intent.action.VIEW",
                "-d",
                url,
                "",
                "",
            ];
            let slice = if let Some(comp) = validated_component {
                shell_args[7] = view_component_flag(comp);
                shell_args[8] = comp;
                &shell_args[..]
            } else {
                &shell_args[..7]
            };
            if let BinderAttempt::Done(res) = try_binder_activity_strs(slice) {
                return res;
            }
        }
        let args = build_view_args(url, validated_component, &uid)?;
        run_cmd_only(&args, timeout)
    }

    fn direct_aidl_enabled() -> bool {
        binder_enabled() && env::var_os("TERMUX_API_RS_DISABLE_DIRECT_AIDL").is_none()
    }

    fn calling_package() -> String {
        if let Ok(pkg) = env::var("TERMUX_API_RS_PACKAGE")
            && !pkg.is_empty()
        {
            return pkg;
        }
        resolve_calling_package().to_owned()
    }

    pub fn vibrate(duration_ms: i32, force: bool) -> Result<(), IpcError> {
        if direct_aidl_enabled() {
            let pkg = calling_package();
            let t0 = Instant::now();
            if termux_binder::vibrator_vibrate_oneshot(duration_ms, None, force, &pkg).is_ok() {
                if profiling_enabled() {
                    eprintln!(
                        "[profile] transport=ivibrator method=vibrate total={}us duration_ms={duration_ms} force={force}",
                        t0.elapsed().as_micros()
                    );
                }
                return Ok(());
            }
        }
        let mut req = ApiRequest::new("Vibrate").extra_int("duration", i64::from(duration_ms));
        if force {
            req = req.extra_bool("force", true);
        }
        invoke_api(&req).map(|_| ())
    }

    pub fn volume_list() -> Result<Vec<u8>, IpcError> {
        if direct_aidl_enabled() {
            let t0 = Instant::now();
            let mut entries = Vec::with_capacity(AUDIO_STREAMS.len());
            let mut all_ok = true;
            for &(name, stream_id) in AUDIO_STREAMS {
                if let (Ok(vol), Ok(max_vol)) = (
                    termux_binder::audio_get_stream_volume(stream_id),
                    termux_binder::audio_get_stream_max_volume(stream_id),
                ) {
                    entries.push((name, vol, max_vol));
                } else {
                    all_ok = false;
                    break;
                }
            }
            if all_ok {
                let json = format_volume_json(&entries);
                if profiling_enabled() {
                    eprintln!(
                        "[profile] transport=iaudio method=list total={}us streams={}",
                        t0.elapsed().as_micros(),
                        entries.len()
                    );
                }
                return Ok(json);
            }
        }
        let req = ApiRequest::new("Volume");
        invoke_api(&req)
    }

    pub fn volume_set(stream: &str, volume: i32) -> Result<(), IpcError> {
        if direct_aidl_enabled()
            && let Some(stream_id) = parse_audio_stream(stream)
        {
            let pkg = calling_package();
            let t0 = Instant::now();
            if termux_binder::audio_set_stream_volume(stream_id, volume, 0, &pkg).is_ok() {
                if profiling_enabled() {
                    eprintln!(
                        "[profile] transport=iaudio method=setStreamVolume total={}us stream={stream} volume={volume}",
                        t0.elapsed().as_micros()
                    );
                }
                return Ok(());
            }
        }
        let req = ApiRequest::new("Volume")
            .extra_str("stream", stream)
            .extra_int("volume", i64::from(volume));
        invoke_api(&req).map(|_| ())
    }

    pub fn brightness_set(target: BrightnessTarget) -> Result<(), IpcError> {
        match target {
            BrightnessTarget::Level(level) => {
                if direct_aidl_enabled() {
                    let t0 = Instant::now();
                    let norm = f32::from(level) / 255.0_f32;
                    if termux_binder::display_set_brightness(0, norm).is_ok() {
                        if profiling_enabled() {
                            eprintln!(
                                "[profile] transport=idisplay method=setBrightness total={}us level={level}",
                                t0.elapsed().as_micros()
                            );
                        }
                        return Ok(());
                    }
                }
                let req = ApiRequest::new("Brightness").extra_int("brightness", i64::from(level));
                invoke_api(&req).map(|_| ())
            }
            BrightnessTarget::Auto => {
                let req = ApiRequest::new("Brightness").extra_bool("auto", true);
                invoke_api(&req).map(|_| ())
            }
        }
    }
}

/// Invokes a `TermuxRS` bridge or legacy `Termux:API` request.
///
/// Under [`RuntimeProfile::TermuxRs`] (the default when `TERMUXRS_BRIDGE_SOCK` or the
/// `dev.cloudish.termuxrs` prefix is active), routes directly over the Freezer-resistant
/// `termuxrs-bridge.sock` on all Unix platforms without touching `com.termux.api`.
///
/// # Errors
/// Returns an [`IpcError`] on transport failure, timeout, peer rejection, or oversize output.
pub fn invoke_api(req: &ApiRequest) -> Result<Vec<u8>, IpcError> {
    #[cfg(unix)]
    if resolve_runtime_profile() == RuntimeProfile::TermuxRs {
        let bridge_req = req.to_bridge_request();
        let resp = bridge::invoke_bridge(&bridge_req, req.timeout)?;
        if let Some(err) = resp.error {
            return Err(IpcError::CommandFailed(err));
        }
        return Ok(resp.stdout);
    }

    #[cfg(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    ))]
    {
        android::invoke_api(req)
    }
    #[cfg(not(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    )))]
    {
        let _ = req;
        Err(IpcError::Unavailable(
            "native Termux:API IPC requires TermuxRS bridge or target_os = \"android\"".to_owned(),
        ))
    }
}

/// Invokes a `TermuxRS` bridge request and returns the full [`BridgeResponse`] including exit code
/// and optional `SCM_RIGHTS` file descriptor.
///
/// # Errors
/// Returns an [`IpcError`] on transport failure, timeout, peer rejection, or protocol error.
#[cfg(unix)]
pub fn invoke_api_response(req: &ApiRequest) -> Result<BridgeResponse, IpcError> {
    let bridge_req = req.to_bridge_request();
    bridge::invoke_bridge(&bridge_req, req.timeout)
}

/// Reads clipboard text via direct `android.content.IClipboard` `/dev/binder` IPC
/// (zero Java, zero sockets), falling back transparently to `TermuxApiReceiver` / `/system/bin/cmd`.
///
/// # Errors
/// Returns an [`IpcError`] on non-Android platforms or if all transport tiers fail.
pub fn clipboard_get() -> Result<Vec<u8>, IpcError> {
    #[cfg(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    ))]
    {
        android::clipboard_get()
    }
    #[cfg(not(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    )))]
    {
        Err(IpcError::Unavailable(
            "native Android clipboard IPC requires Android/aarch64".to_owned(),
        ))
    }
}

/// Writes clipboard text via direct `android.content.IClipboard` `/dev/binder` IPC
/// (zero Java, zero sockets), falling back transparently to `TermuxApiReceiver` / `/system/bin/cmd`.
///
/// # Errors
/// Returns an [`IpcError`] on non-Android platforms or if all transport tiers fail.
pub fn clipboard_set(payload: &[u8]) -> Result<(), IpcError> {
    #[cfg(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    ))]
    {
        android::clipboard_set(payload)
    }
    #[cfg(not(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    )))]
    {
        let _ = payload;
        Err(IpcError::Unavailable(
            "native Android clipboard IPC requires Android/aarch64".to_owned(),
        ))
    }
}

/// Starts `TermuxService` directly via `/dev/binder` (falling back to `/system/bin/cmd`).
///
/// # Errors
/// Returns an [`IpcError`] on non-Android platforms, transport failure, or non-zero exit status.
pub fn start_service(action: &str, timeout: Duration) -> Result<(), IpcError> {
    #[cfg(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    ))]
    {
        android::start_service(action, timeout)
    }
    #[cfg(not(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    )))]
    {
        let _ = (action, timeout);
        Err(IpcError::Unavailable(
            "native TermuxService IPC requires target_os = \"android\"".to_owned(),
        ))
    }
}

/// Opens a URL via `android.intent.action.VIEW` over `/dev/binder` (falling back to `/system/bin/cmd`).
///
/// # Errors
/// Returns [`IpcError::InvalidInput`] if `component` is invalid, or another [`IpcError`]
/// on non-Android platforms, transport failure, or non-zero exit status.
pub fn start_view(url: &str, component: Option<&str>, timeout: Duration) -> Result<(), IpcError> {
    let validated_component = component.map(validate_view_component).transpose()?;
    #[cfg(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    ))]
    {
        android::start_view(url, validated_component, timeout)
    }
    #[cfg(not(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    )))]
    {
        let _ = (url, validated_component, timeout);
        Err(IpcError::Unavailable(
            "native Android VIEW intent requires target_os = \"android\"".to_owned(),
        ))
    }
}

/// Triggers a one-shot device vibration directly via `IVibratorManagerService`, failing closed
/// to `TermuxApiReceiver` (`Vibrate`).
///
/// # Errors
/// Returns an [`IpcError`] if unsupported or all transport tiers fail.
pub fn vibrate(duration_ms: i32, force: bool) -> Result<(), IpcError> {
    #[cfg(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    ))]
    {
        android::vibrate(duration_ms, force)
    }
    #[cfg(not(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    )))]
    {
        let _ = (duration_ms, force);
        Err(IpcError::Unavailable(
            "native Android vibrator IPC requires target_os = \"android\"".to_owned(),
        ))
    }
}

/// Reads all audio stream volumes as JSON directly via `IAudioService`, failing closed
/// to `TermuxApiReceiver` (`Volume`).
///
/// # Errors
/// Returns an [`IpcError`] if unsupported or all transport tiers fail.
pub fn volume_list() -> Result<Vec<u8>, IpcError> {
    #[cfg(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    ))]
    {
        android::volume_list()
    }
    #[cfg(not(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    )))]
    {
        Err(IpcError::Unavailable(
            "native Android audio IPC requires target_os = \"android\"".to_owned(),
        ))
    }
}

/// Sets the volume index for an audio stream directly via `IAudioService`, failing closed
/// to `TermuxApiReceiver` (`Volume`).
///
/// # Errors
/// Returns an [`IpcError`] if unsupported or all transport tiers fail.
pub fn volume_set(stream: &str, volume: i32) -> Result<(), IpcError> {
    #[cfg(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    ))]
    {
        android::volume_set(stream, volume)
    }
    #[cfg(not(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    )))]
    {
        let _ = (stream, volume);
        Err(IpcError::Unavailable(
            "native Android audio IPC requires target_os = \"android\"".to_owned(),
        ))
    }
}

/// Sets screen brightness directly via `IDisplayManager`, failing closed to `TermuxApiReceiver`
/// (`Brightness`).
///
/// # Errors
/// Returns an [`IpcError`] if unsupported or all transport tiers fail.
pub fn brightness_set(target: BrightnessTarget) -> Result<(), IpcError> {
    #[cfg(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    ))]
    {
        android::brightness_set(target)
    }
    #[cfg(not(any(
        target_os = "android",
        all(target_os = "linux", target_arch = "aarch64")
    )))]
    {
        let _ = target;
        Err(IpcError::Unavailable(
            "native Android display IPC requires target_os = \"android\"".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ApiRequest, DEFAULT_TIMEOUT, DirectClipboardDecision, IpcError, build_broadcast_args,
        build_service_args, build_service_args_with_subcommand, build_view_args,
        classify_direct_clipboard_get, format_volume_json, parse_audio_stream,
        parse_euid_from_proc_status, sanitize_user_id, start_view, validate_view_component,
    };

    #[test]
    fn background_clipboard_guard_fails_closed_on_ambiguous_null_reply() {
        assert_eq!(
            classify_direct_clipboard_get::<&str>(Ok(Some("secret".to_owned()))),
            DirectClipboardDecision::Allowed(b"secret".to_vec())
        );
        // Explicit empty string clip (`present=1, mText=""`) is provably allowed.
        assert_eq!(
            classify_direct_clipboard_get::<&str>(Ok(Some(String::new()))),
            DirectClipboardDecision::Allowed(Vec::new())
        );
        // Null ClipData (`present=0`) is wire-identical to silent background denial -> fallback!
        assert_eq!(
            classify_direct_clipboard_get::<&str>(Ok(None)),
            DirectClipboardDecision::AmbiguousNullFallback
        );
        assert_eq!(
            classify_direct_clipboard_get(Err("remote exception -1")),
            DirectClipboardDecision::ErrorFallback
        );
        assert_eq!(
            classify_direct_clipboard_get(Err("ClipData contains bitmap icon")),
            DirectClipboardDecision::ErrorFallback
        );
    }

    #[test]
    fn proc_status_euid_parser_distinguishes_adb_shell_from_app_uids() {
        let shell = "Name:\tsh\nUid:\t2000\t2000\t2000\t2000\nGid:\t2000\t2000\t2000\t2000\n";
        assert_eq!(parse_euid_from_proc_status(shell), Some(2000));

        let termux = "Name:\tbash\nUid:\t10234\t10234\t10234\t10234\n";
        assert_eq!(parse_euid_from_proc_status(termux), Some(10234));

        assert_eq!(parse_euid_from_proc_status("Name:\tfoo\n"), None);
    }

    #[test]
    fn user_id_sanitization_matches_termux_shell_rules() {
        assert_eq!(sanitize_user_id(None), "0");
        assert_eq!(sanitize_user_id(Some("")), "0");
        assert_eq!(sanitize_user_id(Some("0")), "0");
        assert_eq!(sanitize_user_id(Some("10")), "10");
        assert_eq!(sanitize_user_id(Some("01")), "0");
        assert_eq!(sanitize_user_id(Some("10;rm -rf /")), "0");
    }

    #[test]
    fn broadcast_args_include_method_sockets_and_extras() {
        let mut req = ApiRequest::new("Clipboard")
            .extra_str("api_version", "2")
            .extra_bool("set", true)
            .wait_for_cmd_exit(false);
        req.user_id = "0".to_owned();
        assert!(!req.wait_for_cmd_exit);

        let args = build_broadcast_args(&req, "tapi_in_1", "tapi_out_2");
        assert_eq!(
            args,
            vec![
                "activity",
                "broadcast",
                "--user",
                "0",
                "-n",
                "com.termux.api/.TermuxApiReceiver",
                "--es",
                "api_method",
                "Clipboard",
                "--es",
                "socket_input",
                "tapi_in_1",
                "--es",
                "socket_output",
                "tapi_out_2",
                "--es",
                "api_version",
                "2",
                "--ez",
                "set",
                "true",
            ]
        );
    }

    #[test]
    fn service_and_view_args_match_upstream_intents() {
        let wake = build_service_args("com.termux.service_wake_lock", "0");
        assert_eq!(
            wake,
            vec![
                "activity",
                "start-service",
                "--user",
                "0",
                "-a",
                "com.termux.service_wake_lock",
                "com.termux/com.termux.app.TermuxService",
            ]
        );

        let wake_fg = build_service_args_with_subcommand(
            "start-foreground-service",
            "com.termux.service_wake_lock",
            "0",
        );
        assert_eq!(wake_fg[1], "start-foreground-service");

        let wake_rs = super::build_service_args_for_profile(
            super::RuntimeProfile::TermuxRs,
            "start-foreground-service",
            super::TERMUXRS_BRIDGE_WAKE_ACTION,
            "0",
        );
        assert!(wake_rs.iter().any(|a| a == super::TERMUXRS_SERVICE));
        assert!(!wake_rs.iter().any(|a| a.contains("com.termux")));

        let view = build_view_args("https://example.invalid", None, "0")
            .expect("none component should succeed");
        assert_eq!(
            view,
            vec![
                "activity",
                "start",
                "--user",
                "0",
                "-a",
                "android.intent.action.VIEW",
                "-d",
                "https://example.invalid",
            ]
        );
    }

    #[test]
    fn view_component_validation_accepts_valid_packages_and_components() {
        for valid in [
            "com.android.chrome",
            "com.android.chrome/com.google.android.apps.chrome.Main",
            "com.example/.MainActivity",
            "com.example/.MainActivity$Inner",
            "com.example_app/com.example_app.Main$1",
        ] {
            assert_eq!(validate_view_component(valid).ok(), Some(valid));
        }

        let pkg_args = build_view_args("https://example.invalid", Some("com.android.chrome"), "0")
            .expect("valid package should succeed");
        assert_eq!(
            pkg_args,
            vec![
                "activity",
                "start",
                "--user",
                "0",
                "-a",
                "android.intent.action.VIEW",
                "-d",
                "https://example.invalid",
                "-p",
                "com.android.chrome",
            ]
        );

        let comp_args = build_view_args(
            "https://example.invalid",
            Some("com.example/.MainActivity"),
            "0",
        )
        .expect("valid component should succeed");
        assert_eq!(
            comp_args,
            vec![
                "activity",
                "start",
                "--user",
                "0",
                "-a",
                "android.intent.action.VIEW",
                "-d",
                "https://example.invalid",
                "-n",
                "com.example/.MainActivity",
            ]
        );
    }

    #[test]
    fn view_component_validation_rejects_option_injection_and_malformed_values() {
        for invalid in [
            "",
            "--grant-read-uri-permission",
            "-n",
            "-p",
            "com.example --grant-read-uri-permission",
            "com.example\n--grant",
            "com.example\tfoo",
            "com.example\0",
            "/MainActivity",
            "com.example/",
            "com.example/a/b",
            ".",
            "..",
            ".com.example",
            "com.example.",
            "com.example/.",
            "com.example/..Main",
        ] {
            assert!(
                matches!(
                    validate_view_component(invalid),
                    Err(IpcError::InvalidInput(_))
                ),
                "expected InvalidInput for {invalid:?}"
            );
            assert!(
                matches!(
                    build_view_args("https://example.invalid", Some(invalid), "0"),
                    Err(IpcError::InvalidInput(_))
                ),
                "expected build_view_args InvalidInput for {invalid:?}"
            );
            assert!(
                matches!(
                    start_view("https://example.invalid", Some(invalid), DEFAULT_TIMEOUT),
                    Err(IpcError::InvalidInput(_))
                ),
                "expected start_view InvalidInput for {invalid:?}"
            );
        }
    }

    #[test]
    fn extra_long_array_and_audio_helpers_format_cleanly() {
        let mut req = ApiRequest::new("Notification")
            .extra_str("title", "Alert")
            .extra_bool("alert-once", true)
            .extra_int("led-on", 300)
            .extra_long_array("vibrate", &[500, 1000, 500]);
        req.user_id = "0".to_owned();
        let args = build_broadcast_args(&req, "in", "out");
        assert!(
            args.windows(3)
                .any(|w| w == ["--ela", "vibrate", "500,1000,500"])
        );
        assert!(args.windows(3).any(|w| w == ["--ei", "led-on", "300"]));
        assert!(args.windows(3).any(|w| w == ["--ez", "alert-once", "true"]));

        assert_eq!(parse_audio_stream("music"), Some(3));
        assert_eq!(parse_audio_stream("ALARM"), Some(4));
        assert_eq!(parse_audio_stream("invalid"), None);

        let json = String::from_utf8(format_volume_json(&[("alarm", 5, 7), ("music", 8, 15)]))
            .expect("utf8 json");
        assert!(json.contains("\"stream\": \"alarm\""));
        assert!(json.contains("\"volume\": 5"));
        assert!(json.contains("\"max_volume\": 7"));
        assert!(json.contains("\"stream\": \"music\""));
    }
}
