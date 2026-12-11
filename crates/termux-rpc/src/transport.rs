//! Dual transport (`--stdio` + `--unix`) and built-in RPC client (`unsafe_code = "forbid"`).
//!
//! Uses `termux_binder::poll_fds` (`ppoll(2)`, never `io_uring`) to multiplex socket/pipe
//! readiness with the sliding-window wake-lease expiration deadline in a single thread.

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
#[cfg(target_os = "android")]
use std::os::android::net::SocketAddrExt;
use std::os::fd::AsFd;
#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use termux_binder::PollEvents;

use crate::framing::{
    Frame, FrameError, FrameKind, MAX_FRAME_BYTES, OpCode, StatusCode, read_frame_bounded,
    write_frame_bounded,
};
use crate::lease::WakeLockBackend;
use crate::service::{DispatchControl, RpcBackend, RpcDispatcher};

const IDLE_POLL_SLICE: Duration = Duration::from_millis(250);
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Serves bounded framed RPCs over any `Read + AsFd` / `Write` pair (`stdin`/`stdout` in `--stdio` mode).
///
/// Automatically expires the sliding-window wake lease during idle intervals via `ppoll(2)`
/// (`termux_binder::poll_fds`) without spawning extra threads.
///
/// # Errors
/// Returns an [`io::Error`] if writing a response frame fails fatally.
pub fn serve_stdio<R, W, B, L>(
    reader: &mut R,
    writer: &mut W,
    dispatcher: &mut RpcDispatcher<B, L>,
    max_frame_bytes: usize,
) -> io::Result<()>
where
    R: Read + AsFd,
    W: Write,
    B: RpcBackend,
    L: WakeLockBackend,
{
    loop {
        let now = Instant::now();
        let _ = dispatcher.lease_mut().expire_if_due(now);

        // If a wake lease is active, wait using ppoll(2) up to its exact expiry so idle leases
        // auto-release promptly even while no RPC frames are arriving on stdin.
        if let Some(wait_dur) = dispatcher.lease().next_timeout(now) {
            if wait_dur.is_zero() {
                let _ = dispatcher.lease_mut().expire_if_due(Instant::now());
                continue;
            }
            match termux_binder::poll_fds(Some((reader.as_fd(), PollEvents::IN)), None, wait_dur) {
                Ok((ev, _)) if !ev.is_readable() => {
                    let _ = dispatcher.lease_mut().expire_if_due(Instant::now());
                    continue;
                }
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::Unsupported => {
                    // Non-Linux host fallback: proceed to blocking read below.
                }
                Err(err) => return Err(err),
            }
        }

        match read_frame_bounded(reader, max_frame_bytes) {
            Ok(Some(frame)) => {
                let (reply, control) = dispatcher.dispatch(&frame, Instant::now());
                write_frame_bounded(writer, &reply, max_frame_bytes).map_err(frame_to_io)?;
                if control == DispatchControl::Shutdown {
                    return Ok(());
                }
            }
            Err(FrameError::TooLarge { len, max }) => {
                let reply = Frame::err(
                    0,
                    StatusCode::FrameTooLarge,
                    format!("frame length {len} exceeds hard limit {max}"),
                );
                let _ = write_frame_bounded(writer, &reply, max_frame_bytes);
                let _ = dispatcher.lease_mut().release(Instant::now());
                return Ok(());
            }
            Err(FrameError::Malformed(msg)) => {
                let reply = Frame::err(0, StatusCode::ProtocolError, msg);
                let _ = write_frame_bounded(writer, &reply, max_frame_bytes);
                let _ = dispatcher.lease_mut().release(Instant::now());
                return Ok(());
            }
            Ok(None) | Err(FrameError::UnexpectedEof) => {
                let _ = dispatcher.lease_mut().release(Instant::now());
                return Ok(());
            }
            Err(FrameError::Io(err)) => {
                let _ = dispatcher.lease_mut().release(Instant::now());
                return Err(err);
            }
        }
    }
}

/// RAII guard that removes a bound filesystem Unix domain socket path on clean server shutdown.
struct UnixSocketGuard {
    path: Option<PathBuf>,
}

impl Drop for UnixSocketGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = fs::remove_file(path);
        }
    }
}

fn abstract_name(path: &Path) -> Option<&[u8]> {
    let raw = path.to_str()?;
    raw.strip_prefix('@')
        .filter(|name| !name.is_empty())
        .map(str::as_bytes)
}

/// Prepares a Unix socket endpoint safely:
/// - For `@<name>` on Linux/Android: binds an abstract namespace Unix stream socket.
/// - For filesystem paths: refuses to overwrite a live listening daemon (`connect` succeeds) or
///   any non-socket file, removes confirmed stale sockets (`ConnectionRefused`), binds, and
///   enforces `0600` permissions.
///
/// # Errors
/// Returns an [`io::Error`] if the path is actively in use, is not a socket, or bind/chmod fails.
pub fn bind_unix_socket_0600(path: &Path) -> io::Result<UnixListener> {
    if let Some(name) = abstract_name(path) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let addr = SocketAddr::from_abstract_name(name)?;
            let listener = UnixListener::bind_addr(&addr)?;
            listener.set_nonblocking(true)?;
            return Ok(listener);
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = name;
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "abstract unix sockets require Linux or Android",
            ));
        }
    }

    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!("refusing to overwrite non-socket path {}", path.display()),
            ));
        }
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    ErrorKind::AddrInUse,
                    format!(
                        "another termux-rpc daemon is already listening on {}",
                        path.display()
                    ),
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

    let listener = UnixListener::bind(path).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("bind unix socket {} failed: {err}", path.display()),
        )
    })?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("chmod 0600 {} failed: {err}", path.display()),
        )
    })?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Serves bounded framed RPCs over a `0600` Unix domain socket until `Shutdown` RPC or `stop_flag`.
///
/// Supports persistent multi-RPC client connections (zero reconnect overhead per RPC) while
/// auto-expiring idle sliding-window wake leases via `ppoll(2)`.
///
/// # Errors
/// Returns an [`io::Error`] on bind/permission failure or fatal accept error.
pub fn serve_unix<B, L>(
    path: &Path,
    dispatcher: &mut RpcDispatcher<B, L>,
    stop_flag: Option<&Arc<AtomicBool>>,
    max_frame_bytes: usize,
) -> io::Result<()>
where
    B: RpcBackend,
    L: WakeLockBackend,
{
    let listener = bind_unix_socket_0600(path)?;
    serve_unix_listener(&listener, path, dispatcher, stop_flag, max_frame_bytes)
}

/// Serves RPCs on an already-bound `UnixListener` (handy when callers need the bound socket ready
/// before spawning a client thread).
///
/// # Errors
/// Returns an [`io::Error`] on fatal listener errors.
pub fn serve_unix_listener<B, L>(
    listener: &UnixListener,
    path: &Path,
    dispatcher: &mut RpcDispatcher<B, L>,
    stop_flag: Option<&Arc<AtomicBool>>,
    max_frame_bytes: usize,
) -> io::Result<()>
where
    B: RpcBackend,
    L: WakeLockBackend,
{
    let _guard = UnixSocketGuard {
        path: if abstract_name(path).is_some() {
            None
        } else {
            Some(path.to_path_buf())
        },
    };
    listener.set_nonblocking(true)?;

    loop {
        if stop_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
            let _ = dispatcher.lease_mut().release(Instant::now());
            return Ok(());
        }
        let now = Instant::now();
        let _ = dispatcher.lease_mut().expire_if_due(now);

        match listener.accept() {
            Ok((stream, _)) => {
                let control = serve_unix_client(stream, dispatcher, stop_flag, max_frame_bytes);
                if control == DispatchControl::Shutdown {
                    let _ = dispatcher.lease_mut().release(Instant::now());
                    return Ok(());
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let wait =
                    compute_poll_wait(dispatcher.lease().next_timeout(now), stop_flag.is_some());
                match termux_binder::poll_fds(Some((listener.as_fd(), PollEvents::IN)), None, wait)
                {
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == ErrorKind::Unsupported => {
                        std::thread::sleep(wait.min(Duration::from_millis(10)));
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn serve_unix_client<B, L>(
    mut stream: UnixStream,
    dispatcher: &mut RpcDispatcher<B, L>,
    stop_flag: Option<&Arc<AtomicBool>>,
    max_frame_bytes: usize,
) -> DispatchControl
where
    B: RpcBackend,
    L: WakeLockBackend,
{
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(CLIENT_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_READ_TIMEOUT));

    loop {
        if stop_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
            return DispatchControl::Shutdown;
        }
        let now = Instant::now();
        let _ = dispatcher.lease_mut().expire_if_due(now);

        // Wait on client socket readiness via ppoll(2) so an idle persistent client connection
        // still expires the wake lease on schedule and honors stop_flag.
        let wait = compute_poll_wait(dispatcher.lease().next_timeout(now), stop_flag.is_some());
        match termux_binder::poll_fds(Some((stream.as_fd(), PollEvents::IN)), None, wait) {
            Ok((ev, _)) if !ev.is_readable() => continue,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::Unsupported => {}
            Err(_) => return DispatchControl::Continue,
        }

        match read_frame_bounded(&mut stream, max_frame_bytes) {
            Ok(None) | Err(FrameError::UnexpectedEof | FrameError::Io(_)) => {
                return DispatchControl::Continue;
            }
            Ok(Some(frame)) => {
                let (reply, control) = dispatcher.dispatch(&frame, Instant::now());
                if write_frame_bounded(&mut stream, &reply, max_frame_bytes).is_err() {
                    return control;
                }
                if control == DispatchControl::Shutdown {
                    return DispatchControl::Shutdown;
                }
            }
            Err(FrameError::TooLarge { len, max }) => {
                let reply = Frame::err(
                    0,
                    StatusCode::FrameTooLarge,
                    format!("frame length {len} exceeds hard limit {max}"),
                );
                let _ = write_frame_bounded(&mut stream, &reply, max_frame_bytes);
                return DispatchControl::Continue;
            }
            Err(FrameError::Malformed(msg)) => {
                let reply = Frame::err(0, StatusCode::ProtocolError, msg);
                let _ = write_frame_bounded(&mut stream, &reply, max_frame_bytes);
                return DispatchControl::Continue;
            }
        }
    }
}

fn compute_poll_wait(lease_rem: Option<Duration>, has_stop_flag: bool) -> Duration {
    let base = if has_stop_flag {
        IDLE_POLL_SLICE
    } else {
        Duration::from_secs(60)
    };
    match lease_rem {
        Some(rem) if rem.is_zero() => Duration::from_millis(1),
        Some(rem) => rem.min(base),
        None => base,
    }
}

fn frame_to_io(err: FrameError) -> io::Error {
    match err {
        FrameError::Io(e) => e,
        other => io::Error::new(ErrorKind::InvalidData, other.to_string()),
    }
}

/// Reusable RPC client over any `Read + Write` stream (Unix socket or stdio child pipes).
pub struct RpcClient<R: Read, W: Write> {
    reader: R,
    writer: W,
    next_id: u32,
    max_frame_bytes: usize,
}

impl RpcClient<UnixStream, UnixStream> {
    /// Connects to a listening `termux-rpc --unix <path|@name>` daemon.
    ///
    /// # Errors
    /// Returns an [`io::Error`] if connecting or cloning the socket descriptor fails.
    pub fn connect_unix(path: &Path) -> io::Result<Self> {
        let stream = if let Some(name) = abstract_name(path) {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                let addr = SocketAddr::from_abstract_name(name)?;
                UnixStream::connect_addr(&addr)?
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            {
                let _ = name;
                return Err(io::Error::new(
                    ErrorKind::Unsupported,
                    "abstract unix sockets require Linux or Android",
                ));
            }
        } else {
            UnixStream::connect(path)?
        };
        let _ = stream.set_read_timeout(Some(CLIENT_READ_TIMEOUT));
        let _ = stream.set_write_timeout(Some(CLIENT_READ_TIMEOUT));
        let writer = stream.try_clone()?;
        Ok(Self::from_parts(stream, writer))
    }
}

impl<R: Read, W: Write> RpcClient<R, W> {
    #[must_use]
    pub fn from_parts(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            next_id: 1,
            max_frame_bytes: MAX_FRAME_BYTES,
        }
    }

    #[must_use]
    pub fn with_max_frame_bytes(mut self, max_frame_bytes: usize) -> Self {
        self.max_frame_bytes = max_frame_bytes;
        self
    }

    /// Sends one request frame and waits for its correlated response frame.
    ///
    /// # Errors
    /// Returns [`FrameError`] on transport/framing failure or correlation ID mismatch.
    pub fn call(&mut self, op: OpCode, payload: Vec<u8>) -> Result<Frame, FrameError> {
        let req_id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let req = Frame::request(req_id, op, payload);
        write_frame_bounded(&mut self.writer, &req, self.max_frame_bytes)?;
        let resp = read_frame_bounded(&mut self.reader, self.max_frame_bytes)?
            .ok_or(FrameError::UnexpectedEof)?;
        if resp.kind == FrameKind::Request {
            return Err(FrameError::Malformed("received Request frame from server"));
        }
        if resp.req_id != 0 && resp.req_id != req_id {
            return Err(FrameError::Malformed("response req_id mismatch"));
        }
        Ok(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::{RpcClient, bind_unix_socket_0600, serve_stdio, serve_unix_listener};
    use crate::framing::{FrameKind, MAX_FRAME_BYTES, OpCode, StatusCode, write_frame_bounded};
    use crate::lease::{LeaseConfig, WakeLeaseManager, WakeLockBackend};
    use crate::service::{RpcBackend, RpcDispatcher};
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[derive(Default)]
    struct MemBackend {
        clip: Vec<u8>,
    }

    impl RpcBackend for MemBackend {
        fn doctor(&mut self, lease_held: bool) -> Result<String, (StatusCode, String)> {
            Ok(format!("{{\"ok\":true,\"lease\":{lease_held}}}"))
        }

        fn clipboard_get(&mut self) -> Result<Vec<u8>, (StatusCode, String)> {
            Ok(self.clip.clone())
        }

        fn clipboard_set(&mut self, payload: &[u8]) -> Result<(), (StatusCode, String)> {
            self.clip = payload.to_vec();
            Ok(())
        }
    }

    struct AtomicWake {
        held: Arc<AtomicBool>,
        acquires: Arc<AtomicU32>,
        releases: Arc<AtomicU32>,
    }

    impl WakeLockBackend for AtomicWake {
        fn backend_name(&self) -> &'static str {
            "atomic-mock"
        }

        fn acquire(&mut self, _tag: &str, _package: &str) -> Result<(), String> {
            self.held.store(true, Ordering::Release);
            self.acquires.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        fn release(&mut self) -> Result<(), String> {
            self.held.store(false, Ordering::Release);
            self.releases.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    fn temp_sock_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "termux_rpc_{tag}_{}_{nanos}.sock",
            std::process::id()
        ))
    }

    #[test]
    fn stdio_transport_roundtrip_and_idle_lease_auto_expiry() {
        let held = Arc::new(AtomicBool::new(false));
        let acquires = Arc::new(AtomicU32::new(0));
        let releases = Arc::new(AtomicU32::new(0));

        let mut cfg = LeaseConfig::new("com.termux");
        cfg.default_ttl = Duration::from_millis(60);
        cfg.max_ttl = Duration::from_millis(500);

        let mut disp = RpcDispatcher::new(
            MemBackend::default(),
            WakeLeaseManager::new(
                AtomicWake {
                    held: Arc::clone(&held),
                    acquires: Arc::clone(&acquires),
                    releases: Arc::clone(&releases),
                },
                cfg,
            ),
        );

        let (client_end, mut server_end) = UnixStream::pair().expect("pair");
        let mut server_wr = server_end.try_clone().expect("clone");

        let srv = thread::spawn(move || {
            serve_stdio(&mut server_end, &mut server_wr, &mut disp, MAX_FRAME_BYTES)
                .expect("serve_stdio");
        });

        let client_wr = client_end.try_clone().expect("clone client");
        let mut client = RpcClient::from_parts(client_end, client_wr);

        let ping = client.call(OpCode::Ping, Vec::new()).expect("ping");
        assert_eq!(ping.kind, FrameKind::ResponseOk);
        assert_eq!(ping.payload, b"pong");
        assert!(held.load(Ordering::Acquire));

        let set = client
            .call(OpCode::ClipboardSet, b"stdio-value".to_vec())
            .expect("set");
        assert_eq!(set.kind, FrameKind::ResponseOk);

        let get = client.call(OpCode::ClipboardGet, Vec::new()).expect("get");
        assert_eq!(get.payload, b"stdio-value");

        // Wait past the 60ms sliding TTL while connection stays open; ppoll auto-releases!
        thread::sleep(Duration::from_millis(140));
        assert!(
            !held.load(Ordering::Acquire),
            "lease should auto-expire while idle"
        );
        assert_eq!(acquires.load(Ordering::Acquire), 1);
        assert_eq!(releases.load(Ordering::Acquire), 1);

        // Next RPC re-acquires cleanly on demand!
        let ping2 = client.call(OpCode::Ping, b"hi".to_vec()).expect("ping2");
        assert_eq!(ping2.payload, b"hi");
        assert_eq!(acquires.load(Ordering::Acquire), 2);

        drop(client); // clean EOF ends serve_stdio and releases wake lock
        srv.join().expect("server join");
        assert!(!held.load(Ordering::Acquire));
        assert_eq!(releases.load(Ordering::Acquire), 2);
    }

    #[test]
    fn unix_socket_enforces_0600_stale_cleanup_and_oversized_rejection() {
        let path = temp_sock_path("unix_e2e");
        // Pre-create a stale socket by binding and dropping a listener without unlinking.
        let stale = std::os::unix::net::UnixListener::bind(&path).expect("stale bind");
        drop(stale);
        assert!(path.exists());

        let listener = bind_unix_socket_0600(&path).expect("rebind over stale socket");
        let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Live socket must NOT be overwritten by a second bind attempt.
        assert!(bind_unix_socket_0600(&path).is_err());

        let held = Arc::new(AtomicBool::new(false));
        let acquires = Arc::new(AtomicU32::new(0));
        let releases = Arc::new(AtomicU32::new(0));
        let mut disp = RpcDispatcher::new(
            MemBackend::default(),
            WakeLeaseManager::new(
                AtomicWake {
                    held: Arc::clone(&held),
                    acquires,
                    releases,
                },
                LeaseConfig::new("com.termux"),
            ),
        );

        let srv_path = path.clone();
        let srv = thread::spawn(move || {
            serve_unix_listener(&listener, &srv_path, &mut disp, None, 1024).expect("serve_unix");
        });

        // 1. Oversized frame (>1024 B limit) returns deterministic FrameTooLarge error frame.
        {
            let mut raw_conn = UnixStream::connect(&path).expect("connect raw");
            let big = crate::framing::Frame::request(7, OpCode::ClipboardSet, vec![b'x'; 2048]);
            write_frame_bounded(&mut raw_conn, &big, 4096).expect("write oversized");
            let reply = crate::framing::read_frame_bounded(&mut raw_conn, 1024)
                .expect("read err")
                .expect("frame");
            assert_eq!(reply.kind, FrameKind::ResponseErr);
            assert_eq!(reply.code, StatusCode::FrameTooLarge as u16);
        }

        // 2. Normal client roundtrip + wake-lease + graceful Shutdown removes socket file.
        {
            let mut client = RpcClient::connect_unix(&path).expect("connect client");
            let _ = client
                .call(OpCode::ClipboardSet, b"unix-ok".to_vec())
                .expect("set");
            let got = client.call(OpCode::ClipboardGet, Vec::new()).expect("get");
            assert_eq!(got.payload, b"unix-ok");

            let wl = client
                .call(OpCode::WakeLease, b"release".to_vec())
                .expect("wl release");
            assert!(
                String::from_utf8(wl.payload)
                    .unwrap()
                    .contains("\"held\":false")
            );
            assert!(!held.load(Ordering::Acquire));

            let bye = client.call(OpCode::Shutdown, Vec::new()).expect("shutdown");
            assert_eq!(bye.payload, b"bye");
        }

        srv.join().expect("unix server join");
        assert!(
            !path.exists(),
            "UnixSocketGuard must clean up socket on shutdown"
        );

        // Verify bind refuses to overwrite a regular file.
        let regular = temp_sock_path("regular_file");
        let mut f = fs::File::create(&regular).expect("create regular");
        f.write_all(b"keep").expect("write");
        drop(f);
        assert!(bind_unix_socket_0600(&regular).is_err());
        assert_eq!(fs::read(&regular).expect("still intact"), b"keep");
        let _ = fs::remove_file(&regular);
    }
}
