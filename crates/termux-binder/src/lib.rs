//! Zero-dependency pure-Rust Android `/dev/binder` client and Linux syscall primitives.
//!
//! On `aarch64` and `x86_64` Linux/Android targets (including static `musl` binaries
//! with zero `linker64` / `LD_PRELOAD` overhead), talks directly to `/dev/binder` via inline
//! syscalls (`svc #0` on `aarch64`, `syscall` on `x86_64`; `0` external crates, `0` `libc`,
//! `0` `libbinder_ndk.so`, `0` Termux deps).

#[forbid(unsafe_code)]
pub mod parcel;

#[cfg(all(
    any(target_arch = "aarch64", target_arch = "x86_64"),
    any(target_os = "android", target_os = "linux")
))]
mod sys;

use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::time::Duration;

/// Kernel-scoped remote `IBinder` handle returned by `IServiceManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServiceHandle(pub u32);

/// Copied reply bytes and acquired remote handles from a `BR_REPLY` transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParcelReply {
    pub data: Vec<u8>,
    pub handles: Vec<ServiceHandle>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinderError {
    Unsupported,
    Unavailable(String),
    Protocol(&'static str),
    RemoteException(i32),
    CommandFailed(String),
}

impl fmt::Display for BinderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => {
                write!(
                    f,
                    "direct /dev/binder requires aarch64 or x86_64 Linux/Android"
                )
            }
            Self::Unavailable(msg) => write!(f, "binder unavailable: {msg}"),
            Self::Protocol(msg) => write!(f, "binder wire protocol error: {msg}"),
            Self::RemoteException(code) => write!(f, "binder remote exception code {code}"),
            Self::CommandFailed(msg) => write!(f, "binder shell command failed: {msg}"),
        }
    }
}

impl Error for BinderError {}

/// Standalone `/dev/binder` session capable of talking to any Android system service.
pub struct BinderClient {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    inner: sys::RawBinderClient,
}

impl fmt::Debug for BinderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BinderClient").finish_non_exhaustive()
    }
}

#[cfg_attr(
    not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )),
    allow(clippy::unused_self)
)]
impl BinderClient {
    /// Opens `/dev/binder`, verifies protocol v8, and maps the read-only reply arena.
    ///
    /// # Errors
    /// Returns [`BinderError`] if unsupported on this target or `/dev/binder` fails to initialize.
    pub fn open() -> Result<Self, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            Ok(Self {
                inner: sys::RawBinderClient::open()?,
            })
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            Err(BinderError::Unsupported)
        }
    }

    /// Resolves an Android service handle by name via `IServiceManager::checkService` (handle `0`).
    ///
    /// # Errors
    /// Returns [`BinderError`] if the transaction fails or the service is not registered.
    pub fn check_service(&self, name: &str) -> Result<ServiceHandle, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.check_service(name)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = name;
            Err(BinderError::Unsupported)
        }
    }

    /// Sends a 0-byte `IBinder::PING_TRANSACTION` (`0x5f504e47`) to verify liveness and measure raw IPC RTT.
    ///
    /// # Errors
    /// Returns [`BinderError`] if the remote binder is dead or unreachable.
    pub fn ping(&self, handle: ServiceHandle) -> Result<(), BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.ping(handle)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = handle;
            Err(BinderError::Unsupported)
        }
    }

    /// Queries the canonical AIDL interface descriptor via `IBinder::INTERFACE_TRANSACTION` (`0x5f4e5446`).
    ///
    /// # Errors
    /// Returns [`BinderError`] if the transaction fails or the returned `String16` is malformed.
    pub fn interface_descriptor(&self, handle: ServiceHandle) -> Result<String, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.interface_descriptor(handle)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = handle;
            Err(BinderError::Unsupported)
        }
    }

    /// Executes a raw synchronous `BC_TRANSACTION` -> `BR_REPLY` call against `handle`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on driver error, dead target, or wire protocol violation.
    pub fn transact(
        &self,
        handle: ServiceHandle,
        code: u32,
        flags: u32,
        parcel: &parcel::ParcelBuf,
    ) -> Result<ParcelReply, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.transact(handle, code, flags, parcel)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (handle, code, flags, parcel);
            Err(BinderError::Unsupported)
        }
    }

    /// Invokes `IBinder::SHELL_COMMAND_TRANSACTION` (`0x5f434d44`) against `handle` with fail-closed pipe diagnostics.
    ///
    /// # Errors
    /// Returns [`BinderError`] on Binder failure, remote exception, or error output diagnostic.
    pub fn shell_command(&self, handle: ServiceHandle, args: &[String]) -> Result<(), BinderError> {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.shell_command_strs(handle, &refs)
    }

    /// Zero-allocation `&str` variant of [`Self::shell_command`].
    ///
    /// # Errors
    /// Returns [`BinderError`] on Binder failure, remote exception, or error output diagnostic.
    pub fn shell_command_strs(
        &self,
        handle: ServiceHandle,
        args: &[&str],
    ) -> Result<(), BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.shell_command_strs(handle, args)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (handle, args);
            Err(BinderError::Unsupported)
        }
    }

    /// Reads the primary clipboard text directly from `android.content.IClipboard`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on Binder error, remote exception, or non-plain-text clip.
    pub fn get_primary_clip_text(
        &self,
        clipboard: ServiceHandle,
        package: &str,
        user_id: i32,
    ) -> Result<Option<String>, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner
                .get_primary_clip_text(clipboard, package, user_id)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (clipboard, package, user_id);
            Err(BinderError::Unsupported)
        }
    }

    /// Sets the primary clipboard text directly via `android.content.IClipboard::setPrimaryClip`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on Binder error or remote exception.
    pub fn set_primary_clip_text(
        &self,
        clipboard: ServiceHandle,
        text: &str,
        package: &str,
        user_id: i32,
    ) -> Result<(), BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner
                .set_primary_clip_text(clipboard, text, package, user_id)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (clipboard, text, package, user_id);
            Err(BinderError::Unsupported)
        }
    }

    /// Releases a previously acquired [`ServiceHandle`] (`BC_RELEASE` + `BC_DECREFS`).
    pub fn release_handle(&self, handle: ServiceHandle) {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.release_handle(handle);
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = handle;
        }
    }
}

/// Bitmask wrapper for Linux `pollfd` event flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PollEvents(pub i16);

impl PollEvents {
    pub const EMPTY: Self = Self(0);
    pub const IN: Self = Self(0x0001);
    pub const OUT: Self = Self(0x0004);
    pub const ERR: Self = Self(0x0008);
    pub const HUP: Self = Self(0x0010);
    pub const NVAL: Self = Self(0x0020);

    #[must_use]
    pub const fn bits(self) -> i16 {
        self.0
    }

    #[must_use]
    pub const fn is_readable(self) -> bool {
        (self.0 & (Self::IN.0 | Self::HUP.0 | Self::ERR.0)) != 0
    }

    #[must_use]
    pub const fn is_writable(self) -> bool {
        (self.0 & (Self::OUT.0 | Self::HUP.0 | Self::ERR.0)) != 0
    }

    #[must_use]
    pub const fn has_error(self) -> bool {
        (self.0 & (Self::ERR.0 | Self::NVAL.0)) != 0
    }
}

/// Returns `true` when the current target supports direct `/dev/binder` syscalls (`aarch64` or `x86_64` Linux/Android).
#[must_use]
pub const fn is_supported() -> bool {
    cfg!(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))
}

/// Fills `buf` with OS-grade cryptographic randomness (`SYS_GETRANDOM` on `aarch64`/`x86_64` Linux/Android,
/// falling back to `/dev/urandom`).
///
/// # Errors
/// Returns [`BinderError::Unavailable`] if neither kernel CSPRNG source succeeds.
pub fn fill_random(buf: &mut [u8]) -> Result<(), BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        if sys::fill_random_native(buf).is_ok() {
            return Ok(());
        }
    }
    let mut file = File::open("/dev/urandom")
        .map_err(|err| BinderError::Unavailable(format!("open /dev/urandom failed: {err}")))?;
    file.read_exact(buf)
        .map_err(|err| BinderError::Unavailable(format!("read /dev/urandom failed: {err}")))
}

/// Executes an `IActivityManager` `SHELL_COMMAND_TRANSACTION` (`0x5f434d44`) using the process-cached
/// `/dev/binder` session without spawning `/system/bin/cmd`.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, `/dev/binder` cannot be reached, or `system_server`
/// reports an exception or error diagnostic.
pub fn shell_activity(args: &[String]) -> Result<(), BinderError> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    shell_activity_strs(&refs)
}

/// Zero-allocation `&str` variant of [`shell_activity`].
///
/// # Errors
/// Returns [`BinderError`] if unsupported, `/dev/binder` cannot be reached, or `system_server`
/// reports an exception or error diagnostic.
pub fn shell_activity_strs(args: &[&str]) -> Result<(), BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::shell_activity_native(args)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = args;
        Err(BinderError::Unsupported)
    }
}

/// Reads plain text directly from `android.content.IClipboard::getPrimaryClip` using the
/// process-cached `/dev/binder` session (zero Java, zero `TermuxApiReceiver`, zero sockets).
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or the clip is not plain text.
pub fn clipboard_get(package: &str, user_id: i32) -> Result<Option<String>, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::clipboard_get_native(package, user_id)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = (package, user_id);
        Err(BinderError::Unsupported)
    }
}

/// Writes plain text directly to `android.content.IClipboard::setPrimaryClip` using the
/// process-cached `/dev/binder` session (zero Java, zero `TermuxApiReceiver`, zero sockets).
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder reports a remote exception.
pub fn clipboard_set(text: &str, package: &str, user_id: i32) -> Result<(), BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::clipboard_set_native(text, package, user_id)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = (text, package, user_id);
        Err(BinderError::Unsupported)
    }
}

/// Acquires a process-bound `PARTIAL_WAKE_LOCK` directly via `android.os.IPowerManager`.
///
/// Intended for long-lived processes (such as a Bash loadable builtin, `skiff`, or `clasp`):
/// Android automatically releases the lock if the owning process exits.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, permission is denied, or Binder fails.
pub fn wake_lock_acquire(tag: &str, package: &str) -> Result<(), BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::wake_lock_acquire_native(tag, package)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = (tag, package);
        Err(BinderError::Unsupported)
    }
}

/// Releases the process-bound `PARTIAL_WAKE_LOCK` acquired via [`wake_lock_acquire`].
///
/// # Errors
/// Returns [`BinderError`] if unsupported or Binder fails.
pub fn wake_lock_release() -> Result<(), BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::wake_lock_release_native()
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        Err(BinderError::Unsupported)
    }
}

/// Polls up to two borrowed file descriptors with sub-millisecond precision via `ppoll(2)`.
///
/// # Errors
/// Returns an [`io::Error`] if unsupported on the host architecture or if `ppoll` fails.
#[cfg(unix)]
pub fn poll_fds(
    fd0: Option<(std::os::fd::BorrowedFd<'_>, PollEvents)>,
    fd1: Option<(std::os::fd::BorrowedFd<'_>, PollEvents)>,
    timeout: Duration,
) -> io::Result<(PollEvents, PollEvents)> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::poll_fds_native(fd0, fd1, timeout)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = (fd0, fd1, timeout);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(test)]
mod tests {
    use super::{BinderClient, BinderError, PollEvents, fill_random, is_supported};

    #[test]
    fn fill_random_produces_non_trivial_entropy() {
        let mut a = [0_u8; 16];
        let mut b = [0_u8; 16];
        fill_random(&mut a).expect("rng a");
        fill_random(&mut b).expect("rng b");
        assert_ne!(a, b);
    }

    #[test]
    fn poll_events_flags_classify_read_write_and_error() {
        assert!(PollEvents::IN.is_readable());
        assert!(PollEvents::HUP.is_readable());
        assert!(PollEvents::OUT.is_writable());
        assert!(PollEvents::NVAL.has_error());
        assert!(!PollEvents::EMPTY.is_readable());
    }

    #[test]
    fn open_fails_cleanly_when_binder_absent_or_unsupported() {
        if !is_supported() {
            assert_eq!(BinderClient::open().unwrap_err(), BinderError::Unsupported);
        } else if !std::path::Path::new("/dev/binder").exists() {
            assert!(matches!(
                BinderClient::open(),
                Err(BinderError::Unavailable(_))
            ));
        }
    }

    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    #[test]
    fn poll_fds_detects_timeout_and_readable_socket() {
        use std::io::Write;
        use std::os::fd::AsFd;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let (mut tx, rx) = UnixStream::pair().expect("socket pair");
        let (ev0, ev1) = super::poll_fds(
            Some((rx.as_fd(), PollEvents::IN)),
            None,
            Duration::from_millis(5),
        )
        .expect("ppoll timeout");
        assert_eq!(ev0, PollEvents::EMPTY);
        assert_eq!(ev1, PollEvents::EMPTY);

        tx.write_all(b"ok").expect("write");
        let (ev0, ev1) = super::poll_fds(
            Some((rx.as_fd(), PollEvents::IN)),
            None,
            Duration::from_millis(50),
        )
        .expect("ppoll readable");
        assert!(ev0.is_readable());
        assert_eq!(ev1, PollEvents::EMPTY);
    }
}
