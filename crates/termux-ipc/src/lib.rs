//! Pure-Rust fast-path IPC transport for Android Termux and `Termux:API`.
//!
//! Bypasses the slow `$PREFIX/bin/am` ART JVM cold start (~350 ms) by talking
//! directly to `/system/bin/cmd` and abstract Unix sockets.

use std::env;
use std::error::Error;
use std::fmt;
use std::time::Duration;

pub const ANDROID_CMD_BIN: &str = "/system/bin/cmd";
pub const TERMUX_API_RECEIVER: &str = "com.termux.api/.TermuxApiReceiver";
pub const TERMUX_SERVICE: &str = "com.termux/com.termux.app.TermuxService";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug)]
pub enum IpcError {
    Io(std::io::Error),
    Timeout(&'static str),
    PayloadTooLarge { size: usize, limit: usize },
    Unavailable(String),
    CommandFailed(String),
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

/// Request descriptor for a `com.termux.api/.TermuxApiReceiver` broadcast.
#[derive(Debug, Clone)]
pub struct ApiRequest {
    pub method: String,
    pub extras: Vec<String>,
    pub stdin_payload: Option<Vec<u8>>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub user_id: String,
}

impl ApiRequest {
    #[must_use]
    pub fn new(method: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            extras: Vec::new(),
            stdin_payload: None,
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            user_id: resolve_user_id(),
        }
    }

    #[must_use]
    pub fn extra_str(mut self, key: &str, value: &str) -> Self {
        self.extras.push("--es".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(value.to_owned());
        self
    }

    #[must_use]
    pub fn extra_bool(mut self, key: &str, value: bool) -> Self {
        self.extras.push("--ez".to_owned());
        self.extras.push(key.to_owned());
        self.extras
            .push(if value { "true" } else { "false" }.to_owned());
        self
    }

    #[must_use]
    pub fn extra_int(mut self, key: &str, value: i64) -> Self {
        self.extras.push("--ei".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(value.to_string());
        self
    }

    #[must_use]
    pub fn extra_float(mut self, key: &str, value: f64) -> Self {
        self.extras.push("--ef".to_owned());
        self.extras.push(key.to_owned());
        self.extras.push(value.to_string());
        self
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

/// Builds `/system/bin/cmd` argv for starting `TermuxService` with an action.
#[must_use]
pub fn build_service_args(action: &str, user_id: &str) -> Vec<String> {
    vec![
        "activity".to_owned(),
        "start-service".to_owned(),
        "--user".to_owned(),
        user_id.to_owned(),
        "-a".to_owned(),
        action.to_owned(),
        TERMUX_SERVICE.to_owned(),
    ]
}

/// Builds `/system/bin/cmd` argv for `android.intent.action.VIEW` URL opening.
#[must_use]
pub fn build_view_args(url: &str, component: Option<&str>, user_id: &str) -> Vec<String> {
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
    if let Some(comp) = component {
        args.push(comp.to_owned());
    }
    args
}

#[cfg(target_os = "android")]
mod android {
    use super::{
        ANDROID_CMD_BIN, ApiRequest, IpcError, build_broadcast_args, build_service_args,
        build_view_args, resolve_user_id,
    };
    use std::fmt::Write as _;
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::android::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    struct ChildReapGuard {
        child: Option<Child>,
    }

    impl ChildReapGuard {
        fn new(child: Child) -> Self {
            Self { child: Some(child) }
        }

        fn kill_and_reap(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }

        fn wait_within(&mut self, deadline: Instant) -> Result<std::process::ExitStatus, IpcError> {
            let Some(mut child) = self.child.take() else {
                return Err(IpcError::Unavailable("child already reaped".to_owned()));
            };
            let mut sleep_ms = 1_u64;
            loop {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(IpcError::Timeout("cmd subprocess timed out"));
                }
                thread::sleep(rem.min(Duration::from_millis(sleep_ms)));
                sleep_ms = (sleep_ms * 2).min(8);
            }
        }
    }

    impl Drop for ChildReapGuard {
        fn drop(&mut self) {
            self.kill_and_reap();
        }
    }

    fn random_socket_name(prefix: &str) -> Result<String, IpcError> {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes)
            .map_err(|err| IpcError::Unavailable(format!("CSPRNG failed: {err}")))?;
        let mut name = String::with_capacity(prefix.len() + 16);
        name.push_str(prefix);
        for b in bytes {
            let _ = write!(name, "{b:02x}");
        }
        Ok(name)
    }

    fn bind_abstract(name: &str) -> Result<UnixListener, IpcError> {
        let addr = SocketAddr::from_abstract_name(name.as_bytes())
            .map_err(|err| IpcError::Unavailable(format!("abstract socket name error: {err}")))?;
        UnixListener::bind_addr(&addr)
            .map_err(|err| IpcError::Unavailable(format!("abstract socket bind failed: {err}")))
    }

    fn accept_within(listener: &UnixListener, deadline: Instant) -> Result<UnixStream, IpcError> {
        listener.set_nonblocking(true)?;
        let mut sleep_ms = 1_u64;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    return Ok(stream);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(IpcError::Timeout(
                            "termux-api abstract socket accept timed out",
                        ));
                    }
                    thread::sleep(rem.min(Duration::from_millis(sleep_ms)));
                    sleep_ms = (sleep_ms * 2).min(8);
                }
                Err(err) => return Err(IpcError::Io(err)),
            }
        }
    }

    pub fn invoke_api(req: &ApiRequest) -> Result<Vec<u8>, IpcError> {
        let deadline = Instant::now() + req.timeout;
        let in_name = random_socket_name("tapi_in_")?;
        let out_name = random_socket_name("tapi_out_")?;
        let in_listener = bind_abstract(&in_name)?;
        let out_listener = bind_abstract(&out_name)?;

        let feeder = req.stdin_payload.clone().map(|payload| {
            thread::spawn(move || -> Result<(), IpcError> {
                let mut stream = accept_within(&in_listener, deadline)?;
                let rem = deadline.saturating_duration_since(Instant::now());
                let _ = stream.set_write_timeout(Some(rem.max(Duration::from_millis(1))));
                stream.write_all(&payload)?;
                let _ = stream.shutdown(Shutdown::Write);
                Ok(())
            })
        });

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
        let mut guard = ChildReapGuard::new(child);

        let stream = match accept_within(&out_listener, deadline) {
            Ok(s) => s,
            Err(err) => {
                guard.kill_and_reap();
                return Err(err);
            }
        };

        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            guard.kill_and_reap();
            return Err(IpcError::Timeout("termux-api output read timed out"));
        }
        let _ = stream.set_read_timeout(Some(rem));
        let mut buf = Vec::new();
        let cap = u64::try_from(req.max_output_bytes.saturating_add(1)).unwrap_or(u64::MAX);
        if let Err(err) = stream.take(cap).read_to_end(&mut buf) {
            guard.kill_and_reap();
            return Err(IpcError::Io(err));
        }
        if buf.len() > req.max_output_bytes {
            guard.kill_and_reap();
            return Err(IpcError::PayloadTooLarge {
                size: buf.len(),
                limit: req.max_output_bytes,
            });
        }

        let status = guard.wait_within(deadline)?;
        if !status.success() {
            return Err(IpcError::CommandFailed(format!(
                "{ANDROID_CMD_BIN} exited with {status}"
            )));
        }

        if let Some(handle) = feeder {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    return Err(IpcError::Unavailable(
                        "stdin feeder thread panicked".to_owned(),
                    ));
                }
            }
        }

        Ok(buf)
    }

    pub fn run_cmd_only(args: &[String], timeout: Duration) -> Result<(), IpcError> {
        let deadline = Instant::now() + timeout;
        let child = Command::new(ANDROID_CMD_BIN)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                IpcError::Unavailable(format!("failed to spawn {ANDROID_CMD_BIN}: {err}"))
            })?;
        let mut guard = ChildReapGuard::new(child);
        let status = guard.wait_within(deadline)?;
        if status.success() {
            Ok(())
        } else {
            Err(IpcError::CommandFailed(format!(
                "{ANDROID_CMD_BIN} exited with {status}"
            )))
        }
    }

    pub fn start_service(action: &str, timeout: Duration) -> Result<(), IpcError> {
        let args = build_service_args(action, &resolve_user_id());
        run_cmd_only(&args, timeout)
    }

    pub fn start_view(
        url: &str,
        component: Option<&str>,
        timeout: Duration,
    ) -> Result<(), IpcError> {
        let args = build_view_args(url, component, &resolve_user_id());
        run_cmd_only(&args, timeout)
    }
}

/// Invokes a `Termux:API` receiver method over abstract Unix sockets + `/system/bin/cmd`.
///
/// # Errors
/// Returns an [`IpcError`] on non-Android platforms, spawn failure, timeout, or oversize output.
pub fn invoke_api(req: &ApiRequest) -> Result<Vec<u8>, IpcError> {
    #[cfg(target_os = "android")]
    {
        android::invoke_api(req)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = req;
        Err(IpcError::Unavailable(
            "native Termux:API IPC requires target_os = \"android\"".to_owned(),
        ))
    }
}

/// Starts `TermuxService` directly via `/system/bin/cmd activity start-service`.
///
/// # Errors
/// Returns an [`IpcError`] on non-Android platforms, spawn failure, or non-zero exit status.
pub fn start_service(action: &str, timeout: Duration) -> Result<(), IpcError> {
    #[cfg(target_os = "android")]
    {
        android::start_service(action, timeout)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (action, timeout);
        Err(IpcError::Unavailable(
            "native TermuxService IPC requires target_os = \"android\"".to_owned(),
        ))
    }
}

/// Opens a URL via `/system/bin/cmd activity start -a android.intent.action.VIEW`.
///
/// # Errors
/// Returns an [`IpcError`] on non-Android platforms, spawn failure, or non-zero exit status.
pub fn start_view(url: &str, component: Option<&str>, timeout: Duration) -> Result<(), IpcError> {
    #[cfg(target_os = "android")]
    {
        android::start_view(url, component, timeout)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (url, component, timeout);
        Err(IpcError::Unavailable(
            "native Android VIEW intent requires target_os = \"android\"".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ApiRequest, build_broadcast_args, build_service_args, build_view_args, sanitize_user_id,
    };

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
            .extra_bool("set", true);
        req.user_id = "0".to_owned();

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

        let view = build_view_args("https://example.com", None, "0");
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
                "https://example.com",
            ]
        );
    }
}
