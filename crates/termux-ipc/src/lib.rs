//! Pure-Rust fast-path IPC transport for Android Termux and `Termux:API`.
//!
//! Bypasses the slow `$PREFIX/bin/am` ART JVM cold start (~350 ms) by talking
//! directly to `/system/bin/cmd` and abstract Unix sockets with zero-polling
//! kernel blocking (`accept(2)` / `waitpid(2)`).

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
    pub wait_for_cmd_exit: bool,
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
            wait_for_cmd_exit: true,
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

    /// Controls whether `invoke_api` waits for `/system/bin/cmd` teardown after
    /// the abstract output socket has already reached EOF.
    ///
    /// Long-lived library callers should keep `true` (default) to reap children
    /// deterministically. Short-lived oneshot CLIs may set `false` to save the
    /// ~1-2 ms post-EOF `cmd` process teardown latency.
    #[must_use]
    pub fn wait_for_cmd_exit(mut self, wait: bool) -> Self {
        self.wait_for_cmd_exit = wait;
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
        build_service_args_with_subcommand, build_view_args, resolve_user_id,
    };
    use std::env;
    use std::fmt::Write as _;
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::android::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    struct InvokeTimings {
        bind: u128,
        spawn: u128,
        out_accept: u128,
        out_eof: u128,
        reap: u128,
        total: u128,
        in_times: Option<(u128, u128)>,
    }

    fn profiling_enabled() -> bool {
        env::var_os("TERMUX_API_RS_PROFILE").is_some()
    }

    fn emit_invoke_profile(method: &str, t: &InvokeTimings) {
        let dt_spawn = t.spawn.saturating_sub(t.bind);
        let dt_accept = t.out_accept.saturating_sub(t.spawn);
        let dt_eof = t.out_eof.saturating_sub(t.out_accept);
        let dt_reap = t.reap.saturating_sub(t.out_eof);
        let dt_tail = t.total.saturating_sub(t.reap);
        if let Some((in_acc, in_wr)) = t.in_times {
            eprintln!(
                "[profile] method={method} total={}us | bind={} spawn={} out_accept={} out_eof={} reap={} tail={} | in_accept@{} in_write@{}",
                t.total, t.bind, dt_spawn, dt_accept, dt_eof, dt_reap, dt_tail, in_acc, in_wr
            );
        } else {
            eprintln!(
                "[profile] method={method} total={}us | bind={} spawn={} out_accept={} out_eof={} reap={} tail={}",
                t.total, t.bind, dt_spawn, dt_accept, dt_eof, dt_reap, dt_tail
            );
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

    fn bind_abstract(name: &str) -> Result<(SocketAddr, UnixListener), IpcError> {
        let addr = SocketAddr::from_abstract_name(name.as_bytes())
            .map_err(|err| IpcError::Unavailable(format!("abstract socket name error: {err}")))?;
        let listener = UnixListener::bind_addr(&addr)
            .map_err(|err| IpcError::Unavailable(format!("abstract socket bind failed: {err}")))?;
        Ok((addr, listener))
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

    pub fn invoke_api(req: &ApiRequest) -> Result<Vec<u8>, IpcError> {
        let profile = profiling_enabled();
        let t0 = Instant::now();
        let deadline = t0 + req.timeout;
        let in_name = random_socket_name("tapi_in_")?;
        let out_name = random_socket_name("tapi_out_")?;
        let (in_addr, in_listener) = bind_abstract(&in_name)?;
        let (out_addr, out_listener) = bind_abstract(&out_name)?;
        let t_bind = t0.elapsed().as_micros();

        // Spawn /system/bin/cmd immediately while both abstract listeners sit in kernel backlog.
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

        // Main thread blocks directly in kernel accept(2) — zero channel hops.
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
                    bind: t_bind,
                    spawn: t_spawn,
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

    pub fn run_cmd_only(args: &[String], timeout: Duration) -> Result<(), IpcError> {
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

        // Main thread blocks directly in waitpid(2); lightweight condvar timer handles deadline.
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
            eprintln!("[profile] cmd={sub} total={t_total}us | spawn={t_spawn} wait={dt_wait}");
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

    pub fn start_service(action: &str, timeout: Duration) -> Result<(), IpcError> {
        let uid = resolve_user_id();
        let args = build_service_args(action, &uid);
        match run_cmd_only(&args, timeout) {
            Ok(()) => Ok(()),
            Err(IpcError::CommandFailed(_)) => {
                // Android 16/17 background restriction fallback before stock `am`.
                let fg_args =
                    build_service_args_with_subcommand("start-foreground-service", action, &uid);
                run_cmd_only(&fg_args, timeout)
            }
            Err(err) => Err(err),
        }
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
        ApiRequest, build_broadcast_args, build_service_args, build_service_args_with_subcommand,
        build_view_args, sanitize_user_id,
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

        let view = build_view_args("https://example.invalid", None, "0");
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
}
