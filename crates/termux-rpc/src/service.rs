//! RPC dispatcher and Android `/dev/binder` service backend (`unsafe_code = "forbid"`).

use std::env;
use std::fs;
use std::time::Instant;

use termux_binder::parcel::{CLIPBOARD_IFACE, CLIPBOARD_SET_PRIMARY_CLIP_TX, ParcelBuf};
use termux_binder::{BinderClient, BinderError, ServiceHandle};

use crate::framing::{Frame, FrameKind, MAX_PAYLOAD_BYTES, OpCode, StatusCode};
use crate::lease::{
    BinderWakeLockBackend, LeaseCommand, LeaseConfig, WakeLeaseManager, WakeLockBackend,
};

/// Maximum direct Binder clipboard text payload (512 KiB).
pub const MAX_DIRECT_CLIP_BYTES: usize = 512 * 1024;

/// Action returned alongside each response frame to control the server loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchControl {
    Continue,
    Shutdown,
}

/// Abstract service operations executed by [`RpcDispatcher`].
pub trait RpcBackend {
    /// Returns a JSON diagnostic report (`doctor`).
    ///
    /// # Errors
    /// Returns `(StatusCode, message)` if diagnostics fail.
    fn doctor(&mut self, lease_held: bool) -> Result<String, (StatusCode, String)>;

    /// Reads the primary clipboard bytes (`clipboard-get`).
    ///
    /// # Errors
    /// Returns `(StatusCode, message)` on unavailable transport or error.
    fn clipboard_get(&mut self) -> Result<Vec<u8>, (StatusCode, String)>;

    /// Writes the primary clipboard bytes (`clipboard-set`).
    ///
    /// # Errors
    /// Returns `(StatusCode, message)` on invalid payload or transport error.
    fn clipboard_set(&mut self, payload: &[u8]) -> Result<(), (StatusCode, String)>;
}

/// Resolves the Android calling package for direct `/dev/binder` calls:
/// 1. Explicit `override_pkg` or `TERMUX_RPC_PACKAGE` env var.
/// 2. `com.android.shell` when running as Android `adb shell` (`uid == 2000`).
/// 3. `com.termux` otherwise.
#[must_use]
pub fn detect_android_package(override_pkg: Option<&str>) -> String {
    if let Some(pkg) = override_pkg.map(str::trim).filter(|s| !s.is_empty()) {
        return pkg.to_owned();
    }
    if let Ok(pkg) = env::var("TERMUX_RPC_PACKAGE") {
        let trimmed = pkg.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if read_effective_uid() == Some(2000) {
        return "com.android.shell".to_owned();
    }
    "com.termux".to_owned()
}

fn read_effective_uid() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            // Fields: real, effective, saved-set, filesystem
            let mut cols = rest.split_whitespace();
            let _real = cols.next()?;
            let eff = cols.next()?;
            return eff.parse::<u32>().ok();
        }
    }
    None
}

/// Builds an AOSP Android 17 `IClipboard::setPrimaryClip` parcel (5 trailing null fields,
/// omitting Samsung One UI's `mCallingUserId`/`mCallingPackageName` extension fields).
///
/// # Errors
/// Returns an error if `text` or `package` exceeds Binder parcel string limits.
pub fn build_aosp_set_primary_clip_parcel(
    text: &str,
    package: &str,
    user_id: i32,
) -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(CLIPBOARD_IFACE)?;
    p.write_i32(1); // ClipData non-null
    // ClipDescription
    p.write_i32(1); // CharSequence kind = String8
    p.write_string8("text")?;
    p.write_i32(1); // mMimeTypes.length = 1
    p.write_string16("text/plain")?;
    p.write_i32(-1); // mExtras = null PersistableBundle
    p.write_i64(0); // mTimeStamp
    p.write_i32(0); // mIsStyledText = false
    p.write_i32(1); // mClassificationStatus = CLASSIFICATION_NOT_COMPLETE
    p.write_i32(0); // mEntityConfidence = empty Bundle
    // ClipData
    p.write_i32(0); // mIcon = null Bitmap
    p.write_i32(1); // mItems.size() = 1
    // ClipData.Item[0] (AOSP layout: 5 null fields, no Samsung One UI tail)
    p.write_i32(1); // mText CharSequence kind = String8
    p.write_string8(text)?;
    p.write_null_string(); // mHtmlText = null
    p.write_i32(0); // mIntent = null
    p.write_i32(0); // mIntentSender = null
    p.write_i32(0); // mUri = null
    p.write_i32(0); // mActivityInfo = null
    p.write_i32(0); // mTextLinks = null
    // Trailing IClipboard::setPrimaryClip parameters
    p.write_string16(package)?;
    p.write_null_string(); // attributionTag = null
    p.write_i32(user_id);
    p.write_i32(0); // deviceId = DEVICE_ID_DEFAULT
    Ok(p)
}

/// Real Android Binder + `termux-ipc` backend with process-cached `/dev/binder` session.
pub struct AndroidRpcBackend {
    package: String,
    user_id: i32,
    binder: Option<BinderClient>,
    clipboard_handle: Option<ServiceHandle>,
    prefer_aosp_clip: bool,
}

impl AndroidRpcBackend {
    #[must_use]
    pub fn new(package: impl Into<String>) -> Self {
        let user_id = termux_ipc::resolve_user_id().parse::<i32>().unwrap_or(0);
        Self {
            package: package.into(),
            user_id,
            binder: None,
            clipboard_handle: None,
            prefer_aosp_clip: false,
        }
    }

    #[must_use]
    pub fn package(&self) -> &str {
        &self.package
    }

    fn ensure_clipboard_handle(&mut self) -> Result<(&BinderClient, ServiceHandle), BinderError> {
        if self.binder.is_none() {
            self.binder = Some(BinderClient::open()?);
        }
        let client = self.binder.as_ref().ok_or(BinderError::Unavailable(
            "binder session missing".to_owned(),
        ))?;
        if let Some(h) = self.clipboard_handle {
            return Ok((client, h));
        }
        let handle = client.check_service("clipboard")?;
        self.clipboard_handle = Some(handle);
        Ok((client, handle))
    }

    fn set_clip_aosp(&mut self, text: &str) -> Result<(), BinderError> {
        let pkg = self.package.clone();
        let uid = self.user_id;
        let parcel =
            build_aosp_set_primary_clip_parcel(text, &pkg, uid).map_err(BinderError::Protocol)?;
        let (client, handle) = self.ensure_clipboard_handle()?;
        let reply = client.transact(handle, CLIPBOARD_SET_PRIMARY_CLIP_TX, 0, &parcel)?;
        let Some(exc_bytes) = reply.data.get(0..4) else {
            return Err(BinderError::Protocol("short setPrimaryClip reply"));
        };
        let exc = i32::from_le_bytes([exc_bytes[0], exc_bytes[1], exc_bytes[2], exc_bytes[3]]);
        if exc == 0 {
            Ok(())
        } else {
            Err(BinderError::RemoteException(exc))
        }
    }
}

impl Drop for AndroidRpcBackend {
    fn drop(&mut self) {
        if let (Some(client), Some(handle)) = (&self.binder, self.clipboard_handle.take()) {
            client.release_handle(handle);
        }
    }
}

impl RpcBackend for AndroidRpcBackend {
    fn doctor(&mut self, lease_held: bool) -> Result<String, (StatusCode, String)> {
        let t0 = Instant::now();
        let supported = termux_binder::is_supported();
        let mut all_ok = false;
        let mut probes = Vec::new();

        if supported {
            match BinderClient::open() {
                Ok(client) => {
                    probes.push(format!(
                        "{{\"name\":\"binder_open\",\"ok\":true,\"elapsed_us\":{}}}",
                        t0.elapsed().as_micros()
                    ));
                    let mut services_ok = true;
                    for &(svc, expected) in &[
                        ("activity", "android.app.IActivityManager"),
                        ("clipboard", "android.content.IClipboard"),
                        ("power", "android.os.IPowerManager"),
                    ] {
                        let ts = Instant::now();
                        let ok = match client.check_service(svc) {
                            Ok(h) => {
                                let res = client.ping(h).is_ok()
                                    && client
                                        .interface_descriptor(h)
                                        .is_ok_and(|iface| iface == expected);
                                client.release_handle(h);
                                res
                            }
                            Err(_) => false,
                        };
                        if !ok {
                            services_ok = false;
                        }
                        probes.push(format!(
                            "{{\"name\":\"service_{svc}\",\"ok\":{ok},\"elapsed_us\":{}}}",
                            ts.elapsed().as_micros()
                        ));
                    }
                    all_ok = services_ok;
                }
                Err(err) => {
                    probes.push(format!(
                        "{{\"name\":\"binder_open\",\"ok\":false,\"detail\":\"{}\"}}",
                        json_escape(&err.to_string())
                    ));
                }
            }
        } else {
            probes.push(
                "{\"name\":\"binder_open\",\"ok\":false,\"detail\":\"unsupported target\"}"
                    .to_owned(),
            );
        }

        let total_us = t0.elapsed().as_micros();
        Ok(format!(
            "{{\"ok\":{all_ok},\"binder_supported\":{supported},\"package\":\"{}\",\"user_id\":{},\"wake_lease_held\":{lease_held},\"total_us\":{total_us},\"probes\":[{}]}}",
            json_escape(&self.package),
            self.user_id,
            probes.join(","),
        ))
    }

    fn clipboard_get(&mut self) -> Result<Vec<u8>, (StatusCode, String)> {
        if termux_binder::is_supported() {
            match termux_binder::clipboard_get(&self.package, self.user_id) {
                Ok(Some(text)) => return Ok(text.into_bytes()),
                Ok(None) if self.package == "com.android.shell" => return Ok(Vec::new()),
                // Fail-closed Background-IClipboard-Guard for unprivileged packages (e.g. com.termux):
                // `Ok(None)` is indistinguishable from Android background denial, so fall back to TermuxApiReceiver.
                Ok(None) | Err(_) => {}
            }
        }
        let req = termux_ipc::ApiRequest::new("Clipboard").wait_for_cmd_exit(false);
        termux_ipc::invoke_api(&req).map_err(map_ipc_error)
    }

    fn clipboard_set(&mut self, payload: &[u8]) -> Result<(), (StatusCode, String)> {
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Err((
                StatusCode::FrameTooLarge,
                format!(
                    "clipboard payload {} exceeds limit {MAX_PAYLOAD_BYTES}",
                    payload.len()
                ),
            ));
        }
        if termux_binder::is_supported()
            && payload.len() <= MAX_DIRECT_CLIP_BYTES
            && let Ok(text) = std::str::from_utf8(payload)
        {
            if self.prefer_aosp_clip {
                if self.set_clip_aosp(text).is_ok() {
                    return Ok(());
                }
                self.prefer_aosp_clip = false;
            }
            match termux_binder::clipboard_set(text, &self.package, self.user_id) {
                Ok(()) => return Ok(()),
                Err(BinderError::RemoteException(-2)) => {
                    // AOSP Android 17 rejects Samsung One UI's trailing fields with -2 (bad parcel).
                    if self.set_clip_aosp(text).is_ok() {
                        self.prefer_aosp_clip = true;
                        return Ok(());
                    }
                }
                Err(_) => {}
            }
        }
        let req = termux_ipc::ApiRequest::new("Clipboard")
            .extra_str("api_version", "2")
            .extra_bool("set", true)
            .stdin_payload(payload.to_vec())
            .wait_for_cmd_exit(false);
        termux_ipc::invoke_api(&req)
            .map(|_| ())
            .map_err(map_ipc_error)
    }
}

fn map_ipc_error(err: termux_ipc::IpcError) -> (StatusCode, String) {
    match err {
        termux_ipc::IpcError::Unavailable(msg) => (StatusCode::BackendUnavailable, msg),
        termux_ipc::IpcError::PayloadTooLarge { size, limit } => (
            StatusCode::FrameTooLarge,
            format!("payload {size} exceeds limit {limit}"),
        ),
        other => (StatusCode::BackendError, other.to_string()),
    }
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 4);
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
}

/// Stateful in-process RPC dispatcher combining [`RpcBackend`] and [`WakeLeaseManager`].
pub struct RpcDispatcher<R: RpcBackend, W: WakeLockBackend> {
    backend: R,
    lease: WakeLeaseManager<W>,
}

impl RpcDispatcher<AndroidRpcBackend, BinderWakeLockBackend> {
    #[must_use]
    pub fn android_default(config: LeaseConfig) -> Self {
        let backend = AndroidRpcBackend::new(config.package.clone());
        let lease = WakeLeaseManager::new(BinderWakeLockBackend, config);
        Self { backend, lease }
    }
}

impl<R: RpcBackend, W: WakeLockBackend> RpcDispatcher<R, W> {
    #[must_use]
    pub fn new(backend: R, lease: WakeLeaseManager<W>) -> Self {
        Self { backend, lease }
    }

    pub fn lease_mut(&mut self) -> &mut WakeLeaseManager<W> {
        &mut self.lease
    }

    #[must_use]
    pub fn lease(&self) -> &WakeLeaseManager<W> {
        &self.lease
    }

    fn handle_wake_lease(&mut self, req_id: u32, payload: &[u8], now: Instant) -> Frame {
        let Ok(raw) = std::str::from_utf8(payload) else {
            return Frame::err(
                req_id,
                StatusCode::BadRequest,
                "wake-lease command must be valid UTF-8",
            );
        };
        let cmd = match LeaseCommand::parse(raw) {
            Ok(c) => c,
            Err(msg) => return Frame::err(req_id, StatusCode::BadRequest, msg),
        };
        match self.lease.handle_command(now, cmd) {
            Ok(status) => Frame::ok(req_id, status.to_json().into_bytes()),
            Err(msg) => Frame::err(req_id, StatusCode::BackendError, msg),
        }
    }

    /// Dispatches a single decoded request [`Frame`] and returns the deterministic response frame
    /// plus whether the server loop should continue or shut down.
    pub fn dispatch(&mut self, frame: &Frame, now: Instant) -> (Frame, DispatchControl) {
        let _ = self.lease.expire_if_due(now);

        if frame.kind != FrameKind::Request {
            return (
                Frame::err(
                    frame.req_id,
                    StatusCode::ProtocolError,
                    "expected Request frame",
                ),
                DispatchControl::Continue,
            );
        }

        let Some(op) = OpCode::from_u16(frame.code) else {
            return (
                Frame::err(
                    frame.req_id,
                    StatusCode::UnsupportedOp,
                    format!("unsupported opcode {}", frame.code),
                ),
                DispatchControl::Continue,
            );
        };

        // Touch sliding wake lease on demand for normal RPCs (not Shutdown or explicit WakeLease).
        if !matches!(op, OpCode::WakeLease | OpCode::Shutdown) {
            let _ = self.lease.touch_on_rpc(now);
        }

        let reply = match op {
            OpCode::Ping => {
                let body = if frame.payload.is_empty() {
                    b"pong".to_vec()
                } else {
                    frame.payload.clone()
                };
                Frame::ok(frame.req_id, body)
            }
            OpCode::Doctor => match self.backend.doctor(self.lease.is_held()) {
                Ok(json) => Frame::ok(frame.req_id, json.into_bytes()),
                Err((status, msg)) => Frame::err(frame.req_id, status, msg),
            },
            OpCode::ClipboardGet => match self.backend.clipboard_get() {
                Ok(bytes) if bytes.len() > MAX_PAYLOAD_BYTES => Frame::err(
                    frame.req_id,
                    StatusCode::FrameTooLarge,
                    format!(
                        "clipboard output {} exceeds frame limit {MAX_PAYLOAD_BYTES}",
                        bytes.len()
                    ),
                ),
                Ok(bytes) => Frame::ok(frame.req_id, bytes),
                Err((status, msg)) => Frame::err(frame.req_id, status, msg),
            },
            OpCode::ClipboardSet => match self.backend.clipboard_set(&frame.payload) {
                Ok(()) => Frame::ok(frame.req_id, Vec::new()),
                Err((status, msg)) => Frame::err(frame.req_id, status, msg),
            },
            OpCode::WakeLease => self.handle_wake_lease(frame.req_id, &frame.payload, now),
            OpCode::Shutdown => {
                let _ = self.lease.release(now);
                return (
                    Frame::ok(frame.req_id, b"bye".to_vec()),
                    DispatchControl::Shutdown,
                );
            }
        };
        (reply, DispatchControl::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::{DispatchControl, RpcBackend, RpcDispatcher, build_aosp_set_primary_clip_parcel};
    use crate::framing::{Frame, FrameKind, OpCode, StatusCode};
    use crate::lease::{LeaseConfig, WakeLeaseManager, WakeLockBackend};
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct FakeBackend {
        clipboard: Vec<u8>,
    }

    impl RpcBackend for FakeBackend {
        fn doctor(&mut self, lease_held: bool) -> Result<String, (StatusCode, String)> {
            Ok(format!("{{\"ok\":true,\"wake_lease_held\":{lease_held}}}"))
        }

        fn clipboard_get(&mut self) -> Result<Vec<u8>, (StatusCode, String)> {
            Ok(self.clipboard.clone())
        }

        fn clipboard_set(&mut self, payload: &[u8]) -> Result<(), (StatusCode, String)> {
            self.clipboard = payload.to_vec();
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeWake {
        held: bool,
    }

    impl WakeLockBackend for FakeWake {
        fn backend_name(&self) -> &'static str {
            "fake"
        }

        fn acquire(&mut self, _tag: &str, _package: &str) -> Result<(), String> {
            self.held = true;
            Ok(())
        }

        fn release(&mut self) -> Result<(), String> {
            self.held = false;
            Ok(())
        }
    }

    #[test]
    fn dispatcher_handles_all_ops_and_slides_wake_lease() {
        let mut cfg = LeaseConfig::new("com.termux");
        cfg.default_ttl = Duration::from_secs(10);
        let mut disp = RpcDispatcher::new(
            FakeBackend::default(),
            WakeLeaseManager::new(FakeWake::default(), cfg),
        );
        let t0 = Instant::now();

        let (resp, ctl) = disp.dispatch(&Frame::request(1, OpCode::Ping, Vec::new()), t0);
        assert_eq!(ctl, DispatchControl::Continue);
        assert_eq!(resp, Frame::ok(1, b"pong".to_vec()));
        assert!(disp.lease().is_held());

        let (resp, _) = disp.dispatch(
            &Frame::request(2, OpCode::ClipboardSet, b"hello rpc".to_vec()),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(resp.kind, FrameKind::ResponseOk);

        let (resp, _) = disp.dispatch(
            &Frame::request(3, OpCode::ClipboardGet, Vec::new()),
            t0 + Duration::from_secs(2),
        );
        assert_eq!(resp, Frame::ok(3, b"hello rpc".to_vec()));

        let (resp, _) = disp.dispatch(
            &Frame::request(4, OpCode::Doctor, Vec::new()),
            t0 + Duration::from_secs(2),
        );
        assert_eq!(
            String::from_utf8(resp.payload).unwrap(),
            "{\"ok\":true,\"wake_lease_held\":true}"
        );

        // Unknown opcode returns deterministic UnsupportedOp error frame.
        let bad = Frame {
            kind: FrameKind::Request,
            req_id: 5,
            code: 0x01FF,
            payload: Vec::new(),
        };
        let (resp, ctl) = disp.dispatch(&bad, t0 + Duration::from_secs(2));
        assert_eq!(ctl, DispatchControl::Continue);
        assert_eq!(resp.kind, FrameKind::ResponseErr);
        assert_eq!(resp.code, StatusCode::UnsupportedOp as u16);

        // Shutdown releases wake lease and signals server exit.
        let (resp, ctl) = disp.dispatch(
            &Frame::request(6, OpCode::Shutdown, Vec::new()),
            t0 + Duration::from_secs(3),
        );
        assert_eq!(ctl, DispatchControl::Shutdown);
        assert_eq!(resp, Frame::ok(6, b"bye".to_vec()));
        assert!(!disp.lease().is_held());
    }

    #[test]
    fn aosp_set_primary_clip_parcel_encodes_cleanly() {
        let p =
            build_aosp_set_primary_clip_parcel("abc", "com.android.shell", 0).expect("aosp parcel");
        assert!(p.data().len() > 64);
        assert_eq!(p.offsets(), []);
    }
}
