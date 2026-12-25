//! Freezer-resistant private Unix socket bridge for `dev.cloudish.termuxrs`.
//!
//! Wire framing (little-endian, strictly bounded before allocation):
//! - `0..4`: `u32` body length (`BRIDGE_HEADER_LEN..=max_frame_bytes`)
//! - `4..8`: `[u8; 4]` magic (`b"TRSB"`)
//! - `8`: `u8` protocol version (`BRIDGE_PROTO_VERSION = 1`)
//! - `9`: `u8` frame kind (`1=Request`, `2=ResponseOk`, `3=ResponseErr`, `4=FdHandoff`)
//! - `10..12`: `u16` flags (`FLAG_HAS_FD = 0x0001`)
//! - `12..16`: `u32` correlation request ID
//! - `16..`: payload bytes (`body_len - 12`)

use std::env;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
#[cfg(target_os = "android")]
use std::os::android::net::SocketAddrExt;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use termux_binder::{PeerCred, PollEvents};

use crate::{IpcError, resolve_user_id};

/// Default `TermuxRS` Android application package name.
pub const TERMUXRS_PACKAGE: &str = "dev.cloudish.termuxrs";

/// `TermuxRS` foreground service component woken against the Android 14-17 app freezer.
pub const TERMUXRS_SERVICE: &str = "dev.cloudish.termuxrs/.service.TermuxRsService";

/// Explicit action used to wake the `TermuxRS` bridge service via `IActivityManager`.
pub const TERMUXRS_BRIDGE_WAKE_ACTION: &str = "dev.cloudish.termuxrs.action.BRIDGE_WAKE";

/// Relative socket path under `$PREFIX`.
pub const BRIDGE_SOCKET_REL_PATH: &str = "var/run/termuxrs-bridge.sock";

/// Maximum filesystem Unix socket path byte length before falling back to abstract namespace.
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

/// Default bounded `ppoll(2)` timeout for bridge operations (`10 s`).
pub const DEFAULT_BRIDGE_TIMEOUT: Duration = Duration::from_secs(10);

/// Hard frame body ceiling (`4 MiB`).
pub const MAX_BRIDGE_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Versioned header magic bytes (`TermuxRS Bridge`).
pub const BRIDGE_MAGIC: [u8; 4] = *b"TRSB";

/// Wire protocol version.
pub const BRIDGE_PROTO_VERSION: u8 = 1;

/// Fixed inner header length inside the 4-byte-LE length-prefixed body.
pub const BRIDGE_HEADER_LEN: usize = 12;

/// Frame flag indicating an `SCM_RIGHTS` descriptor handoff follows on the same stream.
pub const FLAG_HAS_FD: u16 = 0x0001;

/// Android `shell` UID used by Shizuku workers.
pub const SHIZUKU_SHELL_UID: u32 = 2000;

/// Single-byte sentinel transmitted alongside `SCM_RIGHTS` ancillary data.
pub const FD_HANDOFF_SENTINEL: u8 = b'@';

/// Environment variable name carrying literal direct-reply text (never shell-interpolated).
pub const NOTIFICATION_REPLY_ENV: &str = "TERMUX_NOTIFICATION_REPLY";

/// Builds the safe environment vector for executing a notification direct-reply action.
///
/// The raw user reply text is never interpolated into the command string; it is placed literally
/// into `TERMUX_NOTIFICATION_REPLY` so shell metacharacters like `$(touch /tmp/pwned)` cannot execute.
#[must_use]
pub fn build_safe_notification_reply_env(
    action_cmd: &str,
    reply_text: &str,
) -> (String, Vec<(&'static str, String)>) {
    (
        action_cmd.to_owned(),
        vec![(NOTIFICATION_REPLY_ENV, reply_text.to_owned())],
    )
}

/// Resolved transport endpoint for `termuxrs-bridge.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeEndpoint {
    Filesystem(PathBuf),
    Abstract(String),
}

impl BridgeEndpoint {
    /// Returns the human-readable address (`@name` for abstract sockets).
    #[must_use]
    pub fn display_address(&self) -> String {
        match self {
            Self::Filesystem(path) => path.display().to_string(),
            Self::Abstract(name) => format!("@{name}"),
        }
    }
}

/// Resolves the private bridge socket endpoint from `prefix` and `uid`.
///
/// Uses `<prefix>/var/run/termuxrs-bridge.sock` whenever its encoded byte length is `<= 100`
/// bytes; otherwise falls back deterministically to the abstract address
/// `@termuxrs-<uid>-bridge`.
#[must_use]
pub fn resolve_bridge_endpoint(prefix: Option<&Path>, uid: u32) -> BridgeEndpoint {
    if let Some(p) = prefix {
        let candidate = p.join(BRIDGE_SOCKET_REL_PATH);
        let byte_len = candidate.as_os_str().as_encoded_bytes().len();
        if byte_len <= MAX_UNIX_SOCKET_PATH_BYTES {
            return BridgeEndpoint::Filesystem(candidate);
        }
    }
    BridgeEndpoint::Abstract(format!("termuxrs-{uid}-bridge"))
}

/// Resolves the active bridge endpoint from process environment (`TERMUXRS_BRIDGE_SOCK` or
/// `PREFIX`).
#[must_use]
pub fn resolve_process_bridge_endpoint() -> BridgeEndpoint {
    let uid = termux_binder::current_uid();
    if let Ok(raw) = env::var("TERMUXRS_BRIDGE_SOCK")
        && !raw.is_empty()
    {
        if let Some(abs) = raw.strip_prefix('@')
            && !abs.is_empty()
        {
            return BridgeEndpoint::Abstract(abs.to_owned());
        }
        let pb = PathBuf::from(&raw);
        if pb.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return BridgeEndpoint::Filesystem(pb);
        }
        return BridgeEndpoint::Abstract(format!("termuxrs-{uid}-bridge"));
    }
    let prefix = env::var_os("PREFIX")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    resolve_bridge_endpoint(prefix.as_deref(), uid)
}

/// Fail-closed `SO_PEERCRED` peer authorization policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerPolicy {
    pub app_uid: u32,
    pub allow_shizuku_uid: bool,
}

impl PeerPolicy {
    /// Creates a policy allowing `app_uid` and optionally Shizuku `UID 2000`.
    #[must_use]
    pub const fn new(app_uid: u32, allow_shizuku_uid: bool) -> Self {
        Self {
            app_uid,
            allow_shizuku_uid,
        }
    }

    /// Creates a policy scoped to the current process UID plus Shizuku `UID 2000`.
    #[must_use]
    pub fn for_current_process() -> Self {
        Self::new(termux_binder::current_uid(), true)
    }

    /// Returns `true` iff kernel-verified credentials satisfy this fail-closed policy.
    #[must_use]
    pub const fn is_peer_allowed(&self, cred: PeerCred) -> bool {
        if cred.pid <= 0 || cred.uid == u32::MAX || cred.gid == u32::MAX {
            return false;
        }
        if cred.uid == self.app_uid {
            return true;
        }
        self.allow_shizuku_uid && cred.uid == SHIZUKU_SHELL_UID
    }
}

/// Discriminant for versioned bridge frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BridgeFrameKind {
    Request = 1,
    ResponseOk = 2,
    ResponseErr = 3,
    FdHandoff = 4,
}

impl BridgeFrameKind {
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Request),
            2 => Some(Self::ResponseOk),
            3 => Some(Self::ResponseErr),
            4 => Some(Self::FdHandoff),
            _ => None,
        }
    }
}

/// Raw versioned wire frame carried over `termuxrs-bridge.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeFrame {
    pub kind: BridgeFrameKind,
    pub flags: u16,
    pub req_id: u32,
    pub payload: Vec<u8>,
}

impl BridgeFrame {
    /// Encodes this frame with its 4-byte-LE body length prefix and 12-byte versioned header.
    ///
    /// # Errors
    /// Returns [`IpcError::PayloadTooLarge`] if `12 + payload.len() > max_frame_bytes`.
    pub fn encode(&self, max_frame_bytes: usize) -> Result<Vec<u8>, IpcError> {
        let body_len =
            BRIDGE_HEADER_LEN
                .checked_add(self.payload.len())
                .ok_or(IpcError::PayloadTooLarge {
                    size: usize::MAX,
                    limit: max_frame_bytes,
                })?;
        if body_len > max_frame_bytes {
            return Err(IpcError::PayloadTooLarge {
                size: body_len,
                limit: max_frame_bytes,
            });
        }
        let body_len_u32 = u32::try_from(body_len).map_err(|_| IpcError::PayloadTooLarge {
            size: body_len,
            limit: max_frame_bytes,
        })?;
        let mut out = Vec::with_capacity(4 + body_len);
        out.extend_from_slice(&body_len_u32.to_le_bytes());
        out.extend_from_slice(&BRIDGE_MAGIC);
        out.push(BRIDGE_PROTO_VERSION);
        out.push(self.kind as u8);
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.req_id.to_le_bytes());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    /// Decodes a complete length-prefixed frame from a byte slice.
    ///
    /// # Errors
    /// Returns [`IpcError`] on truncation, oversize length, bad magic, version, or kind.
    pub fn decode_slice(raw: &[u8], max_frame_bytes: usize) -> Result<Self, IpcError> {
        if raw.len() < 4 {
            return Err(IpcError::CommandFailed(
                "truncated bridge frame length prefix".to_owned(),
            ));
        }
        let body_len = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
        if body_len < BRIDGE_HEADER_LEN {
            return Err(IpcError::CommandFailed(format!(
                "bridge frame body shorter than header ({body_len} < {BRIDGE_HEADER_LEN})"
            )));
        }
        if body_len > max_frame_bytes {
            return Err(IpcError::PayloadTooLarge {
                size: body_len,
                limit: max_frame_bytes,
            });
        }
        let Some(body) = raw.get(4..4 + body_len) else {
            return Err(IpcError::CommandFailed(
                "truncated bridge frame body".to_owned(),
            ));
        };
        Self::decode_body(body)
    }

    fn decode_body(body: &[u8]) -> Result<Self, IpcError> {
        if body.len() < BRIDGE_HEADER_LEN {
            return Err(IpcError::CommandFailed(
                "bridge frame header truncated".to_owned(),
            ));
        }
        if body[0..4] != BRIDGE_MAGIC {
            return Err(IpcError::CommandFailed(
                "invalid bridge frame magic".to_owned(),
            ));
        }
        if body[4] != BRIDGE_PROTO_VERSION {
            return Err(IpcError::CommandFailed(format!(
                "unsupported bridge protocol version {}",
                body[4]
            )));
        }
        let kind = BridgeFrameKind::from_u8(body[5]).ok_or_else(|| {
            IpcError::CommandFailed(format!("unknown bridge frame kind {}", body[5]))
        })?;
        let flags = u16::from_le_bytes([body[6], body[7]]);
        let req_id = u32::from_le_bytes([body[8], body[9], body[10], body[11]]);
        Ok(Self {
            kind,
            flags,
            req_id,
            payload: body[BRIDGE_HEADER_LEN..].to_vec(),
        })
    }
}

/// Typed extra value serialized in binary TLV frames (zero shell/regex escaping).
#[derive(Debug, Clone, PartialEq)]
pub enum BridgeExtraValue {
    String(String),
    Bool(bool),
    Int32(i32),
    Int64(i64),
    Float32(f32),
    StringArray(Vec<String>),
    Int32Array(Vec<i32>),
    Int64Array(Vec<i64>),
}

/// Structured K1/K2 request delivered over `termuxrs-bridge.sock`.
#[derive(Debug, Clone, PartialEq)]
pub struct BridgeRequest {
    pub method: String,
    pub action: Option<String>,
    pub extras: Vec<(String, BridgeExtraValue)>,
    pub stdin_payload: Vec<u8>,
}

impl BridgeRequest {
    #[must_use]
    pub fn new(method: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            action: None,
            extras: Vec::new(),
            stdin_payload: Vec::new(),
        }
    }

    #[must_use]
    pub fn action(mut self, action: impl Into<String>) -> Self {
        self.action = Some(action.into());
        self
    }

    #[must_use]
    pub fn extra(mut self, key: impl Into<String>, val: BridgeExtraValue) -> Self {
        self.extras.push((key.into(), val));
        self
    }

    #[must_use]
    pub fn stdin(mut self, bytes: Vec<u8>) -> Self {
        self.stdin_payload = bytes;
        self
    }

    /// Encodes the request payload into binary TLV format.
    ///
    /// # Errors
    /// Returns [`IpcError::InvalidInput`] if any string or array exceeds protocol length limits.
    pub fn encode_payload(&self) -> Result<Vec<u8>, IpcError> {
        let mut buf = Vec::with_capacity(64 + self.stdin_payload.len());
        write_u16_str(&mut buf, &self.method)?;
        write_u16_str(&mut buf, self.action.as_deref().unwrap_or(""))?;
        let count = u16::try_from(self.extras.len())
            .map_err(|_| IpcError::InvalidInput("too many bridge extras".to_owned()))?;
        buf.extend_from_slice(&count.to_le_bytes());
        for (key, val) in &self.extras {
            write_u16_str(&mut buf, key)?;
            match val {
                BridgeExtraValue::String(s) => {
                    buf.push(1);
                    write_u32_bytes(&mut buf, s.as_bytes())?;
                }
                BridgeExtraValue::Bool(b) => {
                    buf.push(2);
                    buf.push(u8::from(*b));
                }
                BridgeExtraValue::Int32(n) => {
                    buf.push(3);
                    buf.extend_from_slice(&n.to_le_bytes());
                }
                BridgeExtraValue::Int64(n) => {
                    buf.push(4);
                    buf.extend_from_slice(&n.to_le_bytes());
                }
                BridgeExtraValue::Float32(f) => {
                    buf.push(5);
                    buf.extend_from_slice(&f.to_le_bytes());
                }
                BridgeExtraValue::StringArray(items) => {
                    buf.push(6);
                    let len = u16::try_from(items.len()).map_err(|_| {
                        IpcError::InvalidInput("string array extra too long".to_owned())
                    })?;
                    buf.extend_from_slice(&len.to_le_bytes());
                    for item in items {
                        write_u32_bytes(&mut buf, item.as_bytes())?;
                    }
                }
                BridgeExtraValue::Int32Array(items) => {
                    buf.push(7);
                    let len = u16::try_from(items.len()).map_err(|_| {
                        IpcError::InvalidInput("int32 array extra too long".to_owned())
                    })?;
                    buf.extend_from_slice(&len.to_le_bytes());
                    for n in items {
                        buf.extend_from_slice(&n.to_le_bytes());
                    }
                }
                BridgeExtraValue::Int64Array(items) => {
                    buf.push(8);
                    let len = u16::try_from(items.len()).map_err(|_| {
                        IpcError::InvalidInput("int64 array extra too long".to_owned())
                    })?;
                    buf.extend_from_slice(&len.to_le_bytes());
                    for n in items {
                        buf.extend_from_slice(&n.to_le_bytes());
                    }
                }
            }
        }
        write_u32_bytes(&mut buf, &self.stdin_payload)?;
        Ok(buf)
    }

    /// Decodes a binary TLV request payload.
    ///
    /// # Errors
    /// Returns [`IpcError::CommandFailed`] if the payload is truncated or malformed.
    pub fn decode_payload(raw: &[u8]) -> Result<Self, IpcError> {
        let mut cursor = raw;
        let method = read_u16_str(&mut cursor)?;
        let action_raw = read_u16_str(&mut cursor)?;
        let action = if action_raw.is_empty() {
            None
        } else {
            Some(action_raw)
        };
        let extra_count = usize::from(read_u16(&mut cursor)?);
        let mut extras = Vec::with_capacity(extra_count.min(64));
        for _ in 0..extra_count {
            let key = read_u16_str(&mut cursor)?;
            let tag = read_u8(&mut cursor)?;
            let val = match tag {
                1 => BridgeExtraValue::String(read_u32_str(&mut cursor)?),
                2 => BridgeExtraValue::Bool(read_u8(&mut cursor)? != 0),
                3 => BridgeExtraValue::Int32(read_i32(&mut cursor)?),
                4 => BridgeExtraValue::Int64(read_i64(&mut cursor)?),
                5 => BridgeExtraValue::Float32(f32::from_le_bytes(read_arr4(&mut cursor)?)),
                6 => {
                    let count = usize::from(read_u16(&mut cursor)?);
                    let mut items = Vec::with_capacity(count.min(64));
                    for _ in 0..count {
                        items.push(read_u32_str(&mut cursor)?);
                    }
                    BridgeExtraValue::StringArray(items)
                }
                7 => {
                    let count = usize::from(read_u16(&mut cursor)?);
                    let mut items = Vec::with_capacity(count.min(64));
                    for _ in 0..count {
                        items.push(read_i32(&mut cursor)?);
                    }
                    BridgeExtraValue::Int32Array(items)
                }
                8 => {
                    let count = usize::from(read_u16(&mut cursor)?);
                    let mut items = Vec::with_capacity(count.min(64));
                    for _ in 0..count {
                        items.push(read_i64(&mut cursor)?);
                    }
                    BridgeExtraValue::Int64Array(items)
                }
                other => {
                    return Err(IpcError::CommandFailed(format!(
                        "unknown bridge extra tag {other}"
                    )));
                }
            };
            extras.push((key, val));
        }
        let stdin_payload = read_u32_bytes(&mut cursor)?;
        if !cursor.is_empty() {
            return Err(IpcError::CommandFailed(
                "trailing bytes after bridge request payload".to_owned(),
            ));
        }
        Ok(Self {
            method,
            action,
            extras,
            stdin_payload,
        })
    }
}

/// Decoded bridge response including exit code, raw stdout bytes, and optional `SCM_RIGHTS` FD.
#[derive(Debug)]
pub struct BridgeResponse {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub error: Option<String>,
    #[cfg(unix)]
    pub received_fd: Option<OwnedFd>,
}

impl BridgeResponse {
    /// Encodes a response frame payload (`exit_code: i32 LE` + bytes).
    #[must_use]
    pub fn encode_ok_payload(exit_code: i32, stdout: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + stdout.len());
        out.extend_from_slice(&exit_code.to_le_bytes());
        out.extend_from_slice(stdout);
        out
    }

    /// Encodes an error response frame payload (`exit_code: i32 LE` + UTF-8 error message).
    #[must_use]
    pub fn encode_err_payload(exit_code: i32, message: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + message.len());
        out.extend_from_slice(&exit_code.to_le_bytes());
        out.extend_from_slice(message.as_bytes());
        out
    }

    /// Decodes a response frame payload.
    ///
    /// # Errors
    /// Returns [`IpcError::CommandFailed`] if the payload is shorter than 4 bytes or has wrong kind.
    pub fn from_frame(frame: &BridgeFrame) -> Result<Self, IpcError> {
        if frame.payload.len() < 4 {
            return Err(IpcError::CommandFailed(
                "bridge response payload missing exit code".to_owned(),
            ));
        }
        let exit_code = i32::from_le_bytes([
            frame.payload[0],
            frame.payload[1],
            frame.payload[2],
            frame.payload[3],
        ]);
        let rest = &frame.payload[4..];
        match frame.kind {
            BridgeFrameKind::ResponseOk => Ok(Self {
                exit_code,
                stdout: rest.to_vec(),
                error: None,
                #[cfg(unix)]
                received_fd: None,
            }),
            BridgeFrameKind::ResponseErr => Ok(Self {
                exit_code,
                stdout: Vec::new(),
                error: Some(String::from_utf8_lossy(rest).into_owned()),
                #[cfg(unix)]
                received_fd: None,
            }),
            BridgeFrameKind::Request | BridgeFrameKind::FdHandoff => Err(IpcError::CommandFailed(
                "unexpected bridge frame kind in response".to_owned(),
            )),
        }
    }
}

/// Builds `/system/bin/cmd` / `IActivityManager` shell args to wake the `TermuxRS` bridge service
/// against Android 14-17 App Freezer (uses `dev.cloudish.termuxrs`, never `com.termux.api`).
#[must_use]
pub fn build_bridge_wake_args(user_id: &str) -> Vec<String> {
    vec![
        "activity".to_owned(),
        "start-foreground-service".to_owned(),
        "--user".to_owned(),
        user_id.to_owned(),
        "-a".to_owned(),
        TERMUXRS_BRIDGE_WAKE_ACTION.to_owned(),
        TERMUXRS_SERVICE.to_owned(),
    ]
}

/// Attempts to wake `dev.cloudish.termuxrs/.service.TermuxRsService` through `IActivityManager`
/// (direct `/dev/binder` first, falling back to `/system/bin/cmd`).
///
/// # Errors
/// Returns [`IpcError`] if neither `/dev/binder` nor `/system/bin/cmd` can wake the service.
pub fn wake_termuxrs_bridge(timeout: Duration) -> Result<(), IpcError> {
    let uid = resolve_user_id();
    let args = build_bridge_wake_args(&uid);
    let shell_refs: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    if termux_binder::is_supported() && termux_binder::shell_activity_strs(&shell_refs).is_ok() {
        return Ok(());
    }
    let _ = timeout;
    let status = std::process::Command::new(crate::ANDROID_CMD_BIN)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|err| {
            IpcError::Unavailable(format!("failed to wake TermuxRS bridge service: {err}"))
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(IpcError::CommandFailed(format!(
            "TermuxRS bridge wake exited with {status}"
        )))
    }
}

/// Binds a private `0600` filesystem socket or Linux abstract socket for the `TermuxRS` bridge.
///
/// # Errors
/// Returns an [`io::Error`] if a non-socket file exists, another live server owns the socket,
/// or bind/chmod fails.
#[cfg(unix)]
pub fn bind_bridge_listener(endpoint: &BridgeEndpoint) -> io::Result<UnixListener> {
    match endpoint {
        BridgeEndpoint::Abstract(name) => {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
                let listener = UnixListener::bind_addr(&addr)?;
                listener.set_nonblocking(true)?;
                Ok(listener)
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            {
                let _ = name;
                Err(io::Error::new(
                    ErrorKind::Unsupported,
                    "abstract Unix sockets require Linux or Android",
                ))
            }
        }
        BridgeEndpoint::Filesystem(path) => {
            if path.as_os_str().as_encoded_bytes().len() > MAX_UNIX_SOCKET_PATH_BYTES {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "socket path exceeds {MAX_UNIX_SOCKET_PATH_BYTES} bytes: {}",
                        path.display()
                    ),
                ));
            }
            if let Ok(meta) = fs::symlink_metadata(path) {
                if !meta.file_type().is_socket() {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!("refusing to overwrite non-socket {}", path.display()),
                    ));
                }
                match UnixStream::connect(path) {
                    Ok(_) => {
                        return Err(io::Error::new(
                            ErrorKind::AddrInUse,
                            format!("bridge socket already active: {}", path.display()),
                        ));
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            ErrorKind::ConnectionRefused | ErrorKind::NotFound
                        ) =>
                    {
                        fs::remove_file(path)?;
                    }
                    Err(err) => return Err(err),
                }
            }
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && !parent.is_dir()
            {
                fs::create_dir_all(parent)?;
            }
            let listener = UnixListener::bind(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;
            Ok(listener)
        }
    }
}

/// Connects to `endpoint` and enforces `SO_PEERCRED` immediately (fail-closed).
///
/// # Errors
/// Returns [`IpcError`] on connect failure or peer credential mismatch.
#[cfg(unix)]
pub fn connect_verified(
    endpoint: &BridgeEndpoint,
    policy: PeerPolicy,
) -> Result<UnixStream, IpcError> {
    let stream = match endpoint {
        BridgeEndpoint::Filesystem(path) => UnixStream::connect(path)?,
        BridgeEndpoint::Abstract(name) => {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
                UnixStream::connect_addr(&addr)?
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            {
                let _ = name;
                return Err(IpcError::Unavailable(
                    "abstract Unix sockets require Linux or Android".to_owned(),
                ));
            }
        }
    };
    verify_stream_peer(&stream, policy)?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

/// Verifies `SO_PEERCRED` on an already-connected `UnixStream` against `policy`.
///
/// # Errors
/// Returns [`IpcError::CommandFailed`] if credentials cannot be read or fail policy check.
#[cfg(unix)]
pub fn verify_stream_peer(stream: &UnixStream, policy: PeerPolicy) -> Result<PeerCred, IpcError> {
    let cred = termux_binder::peer_cred(stream.as_fd()).map_err(|err| {
        IpcError::CommandFailed(format!("SO_PEERCRED verification failed: {err}"))
    })?;
    if !policy.is_peer_allowed(cred) {
        return Err(IpcError::CommandFailed(format!(
            "rejected unauthorized bridge peer uid={} pid={}",
            cred.uid, cred.pid
        )));
    }
    Ok(cred)
}

/// Accepts one connection on `listener` bounded by `deadline`, enforcing `SO_PEERCRED` before
/// reading any byte. Unauthorized peers are immediately dropped (closed) with `0` bytes read.
///
/// # Errors
/// Returns [`IpcError`] on timeout, `SO_PEERCRED` rejection, or socket error.
#[cfg(unix)]
pub fn accept_verified(
    listener: &UnixListener,
    policy: PeerPolicy,
    deadline: Instant,
) -> Result<(UnixStream, PeerCred), IpcError> {
    listener.set_nonblocking(true)?;
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(IpcError::Timeout("bridge accept timed out"));
                }
                let _ =
                    termux_binder::poll_fds(Some((listener.as_fd(), PollEvents::IN)), None, rem)?;
            }
            Err(err) => return Err(IpcError::Io(err)),
        }
    };
    let cred = match verify_stream_peer(&stream, policy) {
        Ok(cred) => cred,
        Err(err) => {
            drop(stream);
            return Err(err);
        }
    };
    stream.set_nonblocking(true)?;
    Ok((stream, cred))
}

/// Writes `bytes` completely to a non-blocking `UnixStream` bounded by `ppoll(2)` + `deadline`.
///
/// # Errors
/// Returns [`IpcError::Timeout`] if `deadline` elapses, or [`IpcError::Io`] on socket failure.
#[cfg(unix)]
pub fn write_all_ppoll(
    stream: &mut UnixStream,
    bytes: &[u8],
    deadline: Instant,
) -> Result<(), IpcError> {
    let mut written = 0_usize;
    while written < bytes.len() {
        match stream.write(&bytes[written..]) {
            Ok(0) => {
                return Err(IpcError::Io(io::Error::new(
                    ErrorKind::WriteZero,
                    "bridge socket closed during write",
                )));
            }
            Ok(n) => written += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(IpcError::Timeout("bridge socket write timed out"));
                }
                let (ev, _) =
                    termux_binder::poll_fds(Some((stream.as_fd(), PollEvents::OUT)), None, rem)?;
                if !ev.is_writable() && !ev.has_error() {
                    return Err(IpcError::Timeout("bridge socket write timed out"));
                }
            }
            Err(err) => return Err(IpcError::Io(err)),
        }
    }
    Ok(())
}

/// Reads exactly `buf.len()` bytes from a non-blocking `UnixStream` bounded by `ppoll(2)`.
///
/// # Errors
/// Returns [`IpcError::Timeout`] on deadline expiry or [`IpcError::CommandFailed`] on EOF.
#[cfg(unix)]
pub fn read_exact_ppoll(
    stream: &mut UnixStream,
    buf: &mut [u8],
    deadline: Instant,
) -> Result<(), IpcError> {
    let mut read_so_far = 0_usize;
    while read_so_far < buf.len() {
        match stream.read(&mut buf[read_so_far..]) {
            Ok(0) => {
                return Err(IpcError::CommandFailed(
                    "unexpected EOF while reading bridge frame".to_owned(),
                ));
            }
            Ok(n) => read_so_far += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(IpcError::Timeout("bridge socket read timed out"));
                }
                let (ev, _) =
                    termux_binder::poll_fds(Some((stream.as_fd(), PollEvents::IN)), None, rem)?;
                if !ev.is_readable() && !ev.has_error() {
                    return Err(IpcError::Timeout("bridge socket read timed out"));
                }
            }
            Err(err) => return Err(IpcError::Io(err)),
        }
    }
    Ok(())
}

/// Writes a length-prefixed versioned [`BridgeFrame`] bounded by `ppoll(2)` and `deadline`.
///
/// # Errors
/// Returns [`IpcError`] on oversize frame, timeout, or I/O failure.
#[cfg(unix)]
pub fn write_frame_ppoll(
    stream: &mut UnixStream,
    frame: &BridgeFrame,
    max_frame_bytes: usize,
    deadline: Instant,
) -> Result<(), IpcError> {
    let wire = frame.encode(max_frame_bytes)?;
    write_all_ppoll(stream, &wire, deadline)
}

/// Reads a bounded length-prefixed versioned [`BridgeFrame`] using `ppoll(2)` with zero
/// allocation before length verification.
///
/// # Errors
/// Returns [`IpcError`] on timeout, oversize length, malformed header, truncation, or I/O error.
#[cfg(unix)]
pub fn read_frame_ppoll(
    stream: &mut UnixStream,
    max_frame_bytes: usize,
    deadline: Instant,
) -> Result<BridgeFrame, IpcError> {
    let mut len_buf = [0_u8; 4];
    read_exact_ppoll(stream, &mut len_buf, deadline)?;
    let body_len = u32::from_le_bytes(len_buf) as usize;
    if body_len < BRIDGE_HEADER_LEN {
        return Err(IpcError::CommandFailed(format!(
            "bridge frame body shorter than header ({body_len} < {BRIDGE_HEADER_LEN})"
        )));
    }
    if body_len > max_frame_bytes {
        return Err(IpcError::PayloadTooLarge {
            size: body_len,
            limit: max_frame_bytes,
        });
    }
    let mut body = vec![0_u8; body_len];
    read_exact_ppoll(stream, &mut body, deadline)?;
    BridgeFrame::decode_body(&body)
}

/// Sends a single `SCM_RIGHTS` file descriptor alongside the `'@'` sentinel byte bounded by
/// `ppoll(2)`.
///
/// # Errors
/// Returns [`IpcError`] on timeout or `sendmsg` failure.
#[cfg(unix)]
pub fn send_fd_handoff(
    stream: &UnixStream,
    fd: BorrowedFd<'_>,
    deadline: Instant,
) -> Result<(), IpcError> {
    let sentinel = [FD_HANDOFF_SENTINEL];
    loop {
        match termux_binder::send_with_fd(stream.as_fd(), &sentinel, fd) {
            Ok(n) if n > 0 => return Ok(()),
            Ok(_) => {
                return Err(IpcError::Io(io::Error::new(
                    ErrorKind::WriteZero,
                    "SCM_RIGHTS send returned 0 bytes",
                )));
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(IpcError::Timeout("SCM_RIGHTS fd send timed out"));
                }
                let _ =
                    termux_binder::poll_fds(Some((stream.as_fd(), PollEvents::OUT)), None, rem)?;
            }
            Err(err) => return Err(IpcError::Io(err)),
        }
    }
}

/// Receives a single `SCM_RIGHTS` file descriptor (opened `FD_CLOEXEC`) bounded by `ppoll(2)`.
///
/// # Errors
/// Returns [`IpcError`] on timeout, EOF, missing FD, or `recvmsg` failure.
#[cfg(unix)]
pub fn recv_fd_handoff(stream: &UnixStream, deadline: Instant) -> Result<OwnedFd, IpcError> {
    let mut sentinel = [0_u8; 1];
    loop {
        match termux_binder::recv_with_fd(stream.as_fd(), &mut sentinel) {
            Ok((0, _)) => {
                return Err(IpcError::CommandFailed(
                    "unexpected EOF during SCM_RIGHTS fd handoff".to_owned(),
                ));
            }
            Ok((_, Some(fd))) => return Ok(fd),
            Ok((_, None)) => {
                return Err(IpcError::CommandFailed(
                    "bridge response promised SCM_RIGHTS fd but none arrived".to_owned(),
                ));
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(IpcError::Timeout("SCM_RIGHTS fd receive timed out"));
                }
                let (ev, _) =
                    termux_binder::poll_fds(Some((stream.as_fd(), PollEvents::IN)), None, rem)?;
                if !ev.is_readable() && !ev.has_error() {
                    return Err(IpcError::Timeout("SCM_RIGHTS fd receive timed out"));
                }
            }
            Err(err) => return Err(IpcError::Io(err)),
        }
    }
}

/// Invokes a [`BridgeRequest`] against `endpoint` with `SO_PEERCRED` verification, bounded
/// `ppoll(2)` timeout, optional `SCM_RIGHTS` FD reception, and an injectable freezer wake hook.
///
/// If initial connect fails with `ConnectionRefused` or `NotFound`, `wake_hook` is triggered once
/// and the client retries with progressive backoff until `timeout` expires.
///
/// # Errors
/// Returns [`IpcError`] on timeout, peer rejection, wake failure, or protocol/I/O error.
#[cfg(unix)]
pub fn invoke_bridge_with_wake<F>(
    endpoint: &BridgeEndpoint,
    policy: PeerPolicy,
    request: &BridgeRequest,
    timeout: Duration,
    max_frame_bytes: usize,
    mut wake_hook: F,
) -> Result<BridgeResponse, IpcError>
where
    F: FnMut(Duration) -> Result<(), IpcError>,
{
    let deadline = Instant::now() + timeout;
    let mut stream = connect_or_wake(endpoint, policy, deadline, &mut wake_hook)?;

    let payload = request.encode_payload()?;
    let frame = BridgeFrame {
        kind: BridgeFrameKind::Request,
        flags: 0,
        req_id: 1,
        payload,
    };
    write_frame_ppoll(&mut stream, &frame, max_frame_bytes, deadline)?;

    let reply_frame = read_frame_ppoll(&mut stream, max_frame_bytes, deadline)?;
    if reply_frame.req_id != frame.req_id {
        return Err(IpcError::CommandFailed(
            "bridge response req_id mismatch".to_owned(),
        ));
    }
    let mut response = BridgeResponse::from_frame(&reply_frame)?;
    if (reply_frame.flags & FLAG_HAS_FD) != 0 {
        let fd = recv_fd_handoff(&stream, deadline)?;
        response.received_fd = Some(fd);
    }
    Ok(response)
}

#[cfg(unix)]
fn connect_or_wake<F>(
    endpoint: &BridgeEndpoint,
    policy: PeerPolicy,
    deadline: Instant,
    wake_hook: &mut F,
) -> Result<UnixStream, IpcError>
where
    F: FnMut(Duration) -> Result<(), IpcError>,
{
    match connect_verified(endpoint, policy) {
        Ok(stream) => return Ok(stream),
        Err(IpcError::Io(err))
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) => {}
        Err(err) => return Err(err),
    }

    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(IpcError::Timeout("bridge connect timed out before wake"));
    }
    wake_hook(rem)?;

    let backoffs_ms = [10_u64, 20, 40, 80, 150, 200];
    let mut attempt = 0_usize;
    loop {
        match connect_verified(endpoint, policy) {
            Ok(stream) => return Ok(stream),
            Err(IpcError::Io(err))
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(IpcError::Timeout(
                        "bridge did not become reachable after wake",
                    ));
                }
                let step = Duration::from_millis(backoffs_ms[attempt.min(backoffs_ms.len() - 1)]);
                attempt += 1;
                thread::sleep(step.min(rem));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Invokes a [`BridgeRequest`] against the active process endpoint with automatic
/// `IActivityManager` wake-up for `dev.cloudish.termuxrs`.
///
/// # Errors
/// Returns [`IpcError`] on transport, timeout, peer verification, or protocol error.
#[cfg(unix)]
pub fn invoke_bridge(
    request: &BridgeRequest,
    timeout: Duration,
) -> Result<BridgeResponse, IpcError> {
    let endpoint = resolve_process_bridge_endpoint();
    let policy = PeerPolicy::for_current_process();
    invoke_bridge_with_wake(
        &endpoint,
        policy,
        request,
        timeout,
        MAX_BRIDGE_FRAME_BYTES,
        wake_termuxrs_bridge,
    )
}

fn write_u16_str(buf: &mut Vec<u8>, s: &str) -> Result<(), IpcError> {
    let len = u16::try_from(s.len())
        .map_err(|_| IpcError::InvalidInput("bridge string field exceeds u16::MAX".to_owned()))?;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

fn write_u32_bytes(buf: &mut Vec<u8>, bytes: &[u8]) -> Result<(), IpcError> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| IpcError::InvalidInput("bridge payload exceeds u32::MAX".to_owned()))?;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(bytes);
    Ok(())
}

fn read_u8(cursor: &mut &[u8]) -> Result<u8, IpcError> {
    let (&first, rest) = cursor
        .split_first()
        .ok_or_else(|| IpcError::CommandFailed("truncated bridge payload (u8)".to_owned()))?;
    *cursor = rest;
    Ok(first)
}

fn read_u16(cursor: &mut &[u8]) -> Result<u16, IpcError> {
    if cursor.len() < 2 {
        return Err(IpcError::CommandFailed(
            "truncated bridge payload (u16)".to_owned(),
        ));
    }
    let (head, rest) = cursor.split_at(2);
    *cursor = rest;
    Ok(u16::from_le_bytes([head[0], head[1]]))
}

fn read_arr4(cursor: &mut &[u8]) -> Result<[u8; 4], IpcError> {
    if cursor.len() < 4 {
        return Err(IpcError::CommandFailed(
            "truncated bridge payload (4 bytes)".to_owned(),
        ));
    }
    let (head, rest) = cursor.split_at(4);
    *cursor = rest;
    Ok([head[0], head[1], head[2], head[3]])
}

fn read_i32(cursor: &mut &[u8]) -> Result<i32, IpcError> {
    Ok(i32::from_le_bytes(read_arr4(cursor)?))
}

fn read_i64(cursor: &mut &[u8]) -> Result<i64, IpcError> {
    if cursor.len() < 8 {
        return Err(IpcError::CommandFailed(
            "truncated bridge payload (i64)".to_owned(),
        ));
    }
    let (head, rest) = cursor.split_at(8);
    *cursor = rest;
    Ok(i64::from_le_bytes([
        head[0], head[1], head[2], head[3], head[4], head[5], head[6], head[7],
    ]))
}

fn read_u16_str(cursor: &mut &[u8]) -> Result<String, IpcError> {
    let len = usize::from(read_u16(cursor)?);
    if cursor.len() < len {
        return Err(IpcError::CommandFailed(
            "truncated bridge string field".to_owned(),
        ));
    }
    let (head, rest) = cursor.split_at(len);
    *cursor = rest;
    String::from_utf8(head.to_vec())
        .map_err(|_| IpcError::CommandFailed("non-UTF-8 bridge string field".to_owned()))
}

fn read_u32_bytes(cursor: &mut &[u8]) -> Result<Vec<u8>, IpcError> {
    let len = u32::from_le_bytes(read_arr4(cursor)?) as usize;
    if cursor.len() < len {
        return Err(IpcError::CommandFailed(
            "truncated bridge byte field".to_owned(),
        ));
    }
    let (head, rest) = cursor.split_at(len);
    *cursor = rest;
    Ok(head.to_vec())
}

fn read_u32_str(cursor: &mut &[u8]) -> Result<String, IpcError> {
    let bytes = read_u32_bytes(cursor)?;
    String::from_utf8(bytes)
        .map_err(|_| IpcError::CommandFailed("non-UTF-8 bridge extra string".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::{
        BRIDGE_HEADER_LEN, BRIDGE_MAGIC, BRIDGE_PROTO_VERSION, BridgeEndpoint, BridgeExtraValue,
        BridgeFrame, BridgeFrameKind, BridgeRequest, BridgeResponse, FLAG_HAS_FD,
        MAX_BRIDGE_FRAME_BYTES, MAX_UNIX_SOCKET_PATH_BYTES, PeerPolicy, SHIZUKU_SHELL_UID,
        TERMUXRS_SERVICE, accept_verified, bind_bridge_listener, build_bridge_wake_args,
        invoke_bridge_with_wake, read_frame_ppoll, recv_fd_handoff, resolve_bridge_endpoint,
        send_fd_handoff, write_frame_ppoll,
    };
    use crate::IpcError;
    use std::fs::{self, File};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use termux_binder::PeerCred;

    fn temp_sock(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("trsb_{tag}_{}_{nanos}.sock", std::process::id()))
    }

    #[test]
    fn endpoint_respects_100_byte_limit_and_abstract_fallback() {
        let short_prefix = PathBuf::from("/data/data/dev.cloudish.termuxrs/files/usr");
        let ep = resolve_bridge_endpoint(Some(&short_prefix), 10237);
        assert_eq!(
            ep,
            BridgeEndpoint::Filesystem(short_prefix.join("var/run/termuxrs-bridge.sock"))
        );
        if let BridgeEndpoint::Filesystem(ref p) = ep {
            assert!(p.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES);
        }

        let long_prefix = PathBuf::from("/".to_owned() + &"a".repeat(90));
        let fallback = resolve_bridge_endpoint(Some(&long_prefix), 10237);
        assert_eq!(
            fallback,
            BridgeEndpoint::Abstract("termuxrs-10237-bridge".to_owned())
        );
        assert_eq!(fallback.display_address(), "@termuxrs-10237-bridge");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn at_26_peercred_negative_framing_bounds_and_scm_rights_fd_passing() {
        // 1. Fail-closed SO_PEERCRED policy checks.
        let uid = termux_binder::current_uid();
        let policy = PeerPolicy::new(uid, true);
        assert!(policy.is_peer_allowed(PeerCred {
            pid: 1234,
            uid,
            gid: uid,
        }));
        assert!(policy.is_peer_allowed(PeerCred {
            pid: 1235,
            uid: SHIZUKU_SHELL_UID,
            gid: SHIZUKU_SHELL_UID,
        }));
        assert!(!policy.is_peer_allowed(PeerCred {
            pid: 1236,
            uid: uid.wrapping_add(1),
            gid: uid,
        }));
        assert!(!policy.is_peer_allowed(PeerCred {
            pid: -1,
            uid,
            gid: uid,
        }));
        assert!(!policy.is_peer_allowed(PeerCred {
            pid: 1237,
            uid: u32::MAX,
            gid: u32::MAX,
        }));

        // Real Unix socket listener rejecting foreign UID policy with 0 bytes processed.
        let sock_path = temp_sock("at26_peer");
        let ep = BridgeEndpoint::Filesystem(sock_path.clone());
        let listener = bind_bridge_listener(&ep).expect("bind 0600 bridge socket");
        let mode = fs::metadata(&sock_path)
            .expect("sock meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let bytes_read = Arc::new(AtomicUsize::new(0));
        let bytes_read_srv = Arc::clone(&bytes_read);
        let foreign_policy = PeerPolicy::new(uid.wrapping_add(99), false);
        let srv = thread::spawn(move || {
            let res = accept_verified(
                &listener,
                foreign_policy,
                Instant::now() + Duration::from_secs(2),
            );
            assert!(
                res.is_err(),
                "server must reject peer whose UID does not match policy"
            );
            assert_eq!(bytes_read_srv.load(Ordering::Acquire), 0);
        });

        let mut client = UnixStream::connect(&sock_path).expect("raw connect");
        let _ = client.write_all(b"should-never-be-read");
        srv.join().expect("server thread join");
        assert_eq!(bytes_read.load(Ordering::Acquire), 0);
        let _ = fs::remove_file(&sock_path);

        // 2. 4-byte-LE length-prefixed framing bounds & malformed rejection.
        assert!(matches!(
            BridgeFrame::decode_slice(&[0x04, 0x00], MAX_BRIDGE_FRAME_BYTES),
            Err(IpcError::CommandFailed(_))
        ));
        assert!(matches!(
            BridgeFrame::decode_slice(&(4_u32).to_le_bytes(), MAX_BRIDGE_FRAME_BYTES),
            Err(IpcError::CommandFailed(_))
        ));
        let oversize = (u32::try_from(MAX_BRIDGE_FRAME_BYTES).expect("fits u32") + 1).to_le_bytes();
        assert!(matches!(
            BridgeFrame::decode_slice(&oversize, MAX_BRIDGE_FRAME_BYTES),
            Err(IpcError::PayloadTooLarge { .. })
        ));
        let mut bad_magic = Vec::new();
        bad_magic.extend_from_slice(
            &u32::try_from(BRIDGE_HEADER_LEN)
                .expect("fits u32")
                .to_le_bytes(),
        );
        bad_magic.extend_from_slice(b"NOPE");
        bad_magic.extend_from_slice(&[BRIDGE_PROTO_VERSION, 1, 0, 0, 1, 0, 0, 0]);
        assert!(matches!(
            BridgeFrame::decode_slice(&bad_magic, MAX_BRIDGE_FRAME_BYTES),
            Err(IpcError::CommandFailed(_))
        ));
        let mut truncated = Vec::new();
        truncated.extend_from_slice(
            &u32::try_from(BRIDGE_HEADER_LEN + 20)
                .expect("fits u32")
                .to_le_bytes(),
        );
        truncated.extend_from_slice(&BRIDGE_MAGIC);
        truncated.extend_from_slice(&[BRIDGE_PROTO_VERSION, 1, 0, 0, 1, 0, 0, 0]);
        truncated.extend_from_slice(b"short");
        assert!(matches!(
            BridgeFrame::decode_slice(&truncated, MAX_BRIDGE_FRAME_BYTES),
            Err(IpcError::CommandFailed(_))
        ));

        // Typed binary request roundtrip.
        let req = BridgeRequest::new("Notification")
            .action("show")
            .extra("title", BridgeExtraValue::String("Hi".to_owned()))
            .extra("ongoing", BridgeExtraValue::Bool(true))
            .extra("led-on", BridgeExtraValue::Int32(300))
            .extra("size", BridgeExtraValue::Int64(3_000_000_000))
            .extra("pitch", BridgeExtraValue::Float32(1.25))
            .extra(
                "paths",
                BridgeExtraValue::StringArray(vec!["/a,b".to_owned(), "/c".to_owned()]),
            )
            .extra("range", BridgeExtraValue::Int32Array(vec![1, 10, 5]))
            .extra("vibrate", BridgeExtraValue::Int64Array(vec![500, 1000]))
            .stdin(b"raw\0binary".to_vec());
        let encoded_req = req.encode_payload().expect("encode req");
        let decoded_req = BridgeRequest::decode_payload(&encoded_req).expect("decode req");
        assert_eq!(decoded_req, req);

        // 3. Real SCM_RIGHTS file descriptor passing over UnixStream::pair().
        let (tx, rx) = UnixStream::pair().expect("socketpair");
        tx.set_nonblocking(true).expect("nb tx");
        rx.set_nonblocking(true).expect("nb rx");

        let payload_path = temp_sock("at26_fd_payload");
        let expected_bytes = b"bit-exact-scm-rights-payload-0123456789";
        fs::write(&payload_path, expected_bytes).expect("write test payload");
        let src_file = File::open(&payload_path).expect("open test payload");
        let deadline = Instant::now() + Duration::from_secs(2);

        send_fd_handoff(&tx, src_file.as_fd(), deadline).expect("send SCM_RIGHTS fd");
        let received_fd = recv_fd_handoff(&rx, deadline).expect("recv SCM_RIGHTS fd");
        let mut dst_file = File::from(received_fd);
        dst_file.seek(SeekFrom::Start(0)).expect("seek");
        let mut read_back = Vec::new();
        dst_file.read_to_end(&mut read_back).expect("read back fd");
        assert_eq!(read_back, expected_bytes);
        drop(src_file);
        let _ = fs::remove_file(&payload_path);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn at_27_freezer_ppoll_timeout_and_wake_recovery() {
        let uid = termux_binder::current_uid();
        let policy = PeerPolicy::new(uid, true);

        // 1. Frozen server holds socket open without reading/responding -> deterministic timeout.
        let frozen_path = temp_sock("at27_frozen");
        let frozen_ep = BridgeEndpoint::Filesystem(frozen_path.clone());
        let frozen_listener = bind_bridge_listener(&frozen_ep).expect("bind frozen socket");
        let release_frozen = Arc::new(AtomicBool::new(false));
        let release_srv = Arc::clone(&release_frozen);

        let frozen_srv = thread::spawn(move || {
            let (conn, _cred) = accept_verified(
                &frozen_listener,
                policy,
                Instant::now() + Duration::from_secs(2),
            )
            .expect("accept frozen client");
            while !release_srv.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
            drop(conn);
        });

        let req = BridgeRequest::new("AudioInfo");
        let start = Instant::now();
        let err = invoke_bridge_with_wake(
            &frozen_ep,
            policy,
            &req,
            Duration::from_millis(120),
            MAX_BRIDGE_FRAME_BYTES,
            |_| Ok(()),
        )
        .expect_err("frozen server must hit ppoll timeout");
        let elapsed = start.elapsed();
        release_frozen.store(true, Ordering::Release);
        frozen_srv.join().expect("frozen server join");
        let _ = fs::remove_file(&frozen_path);

        assert!(
            matches!(err, IpcError::Timeout(_)),
            "expected Timeout on frozen server, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "ppoll timeout must return promptly, took {elapsed:?}"
        );

        // 2. Closed/missing socket triggers wake hook (IActivityManager) and completes request.
        let wake_path = temp_sock("at27_wake");
        let wake_ep = BridgeEndpoint::Filesystem(wake_path.clone());
        let wake_calls = Arc::new(AtomicUsize::new(0));
        let wake_calls_cb = Arc::clone(&wake_calls);
        let wake_ep_cb = wake_ep.clone();
        let mut srv_handle: Option<thread::JoinHandle<()>> = None;

        let resp = invoke_bridge_with_wake(
            &wake_ep,
            policy,
            &BridgeRequest::new("Usb").action("open"),
            Duration::from_secs(2),
            MAX_BRIDGE_FRAME_BYTES,
            |_| {
                wake_calls_cb.fetch_add(1, Ordering::AcqRel);
                let listener = bind_bridge_listener(&wake_ep_cb)?;
                let ep_clean = wake_ep_cb.clone();
                srv_handle = Some(thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    let (mut conn, _cred) =
                        accept_verified(&listener, policy, deadline).expect("accept woken client");
                    let req_frame = read_frame_ppoll(&mut conn, MAX_BRIDGE_FRAME_BYTES, deadline)
                        .expect("read req");
                    let parsed =
                        BridgeRequest::decode_payload(&req_frame.payload).expect("decode req");
                    assert_eq!(parsed.method, "Usb");
                    assert_eq!(parsed.action.as_deref(), Some("open"));

                    let fd_file_path = temp_sock("at27_wake_fd");
                    fs::write(&fd_file_path, b"usb-fd-ok").expect("write fd file");
                    let fd_file = File::open(&fd_file_path).expect("open fd file");

                    let reply = BridgeFrame {
                        kind: BridgeFrameKind::ResponseOk,
                        flags: FLAG_HAS_FD,
                        req_id: req_frame.req_id,
                        payload: BridgeResponse::encode_ok_payload(0, b"{\"ok\":true}\n"),
                    };
                    write_frame_ppoll(&mut conn, &reply, MAX_BRIDGE_FRAME_BYTES, deadline)
                        .expect("write reply");
                    send_fd_handoff(&conn, fd_file.as_fd(), deadline).expect("send fd");
                    drop(fd_file);
                    let _ = fs::remove_file(&fd_file_path);
                    if let BridgeEndpoint::Filesystem(p) = ep_clean {
                        let _ = fs::remove_file(p);
                    }
                }));
                Ok(())
            },
        )
        .expect("woken bridge call must succeed");

        if let Some(h) = srv_handle {
            h.join().expect("woken server join");
        }
        assert_eq!(wake_calls.load(Ordering::Acquire), 1);
        assert_eq!(resp.exit_code, 0);
        assert_eq!(resp.stdout, b"{\"ok\":true}\n");
        let fd = resp.received_fd.expect("expected SCM_RIGHTS fd");
        let mut f = File::from(fd);
        let mut content = Vec::new();
        f.read_to_end(&mut content).expect("read fd");
        assert_eq!(content, b"usb-fd-ok");

        // 3. Verify wake intent targets dev.cloudish.termuxrs, never hardcoded com.termux.api.
        let wake_args = build_bridge_wake_args("0");
        assert!(wake_args.iter().any(|a| a == TERMUXRS_SERVICE));
        assert!(!wake_args.iter().any(|a| a.contains("com.termux.api")));
    }
}
