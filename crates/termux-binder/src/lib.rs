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

/// Kernel-verified Unix domain socket peer credentials (`SO_PEERCRED`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

/// Kernel-scoped remote `IBinder` handle returned by `IServiceManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServiceHandle(pub u32);

/// Copied reply bytes and acquired remote handles from a `BR_REPLY` transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParcelReply {
    pub data: Vec<u8>,
    pub handles: Vec<ServiceHandle>,
}

/// Read-only `android.media.IAudioService` liveness & wire-compatibility snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioProbe {
    pub interface: String,
    pub music_volume: i32,
    pub music_max: i32,
    pub ringer_mode: i32,
}

/// Read-only `android.hardware.display.IDisplayManager` liveness & wire-compatibility snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayProbe {
    pub interface: String,
    pub display_ids: Vec<i32>,
    pub stable_size: Option<(i32, i32)>,
    pub brightness: Option<f32>,
    pub oem_drift: Vec<String>,
}

/// Raw reply snapshot from a strictly read-only Binder transaction probe (`--dump-parcel`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawProbeReply {
    pub service: String,
    pub interface: String,
    pub tx_code: u32,
    pub exception_code: Option<i32>,
    pub data: Vec<u8>,
    pub handle_count: usize,
}

/// Read-only `android.os.IVibratorManagerService` liveness & wire-compatibility snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VibratorProbe {
    pub interface: String,
    pub vibrator_ids: Vec<i32>,
    pub capabilities: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinderError {
    Unsupported,
    Unavailable(String),
    Protocol(&'static str),
    OemDrift {
        service: &'static str,
        method: &'static str,
        detail: String,
    },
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
            Self::OemDrift {
                service,
                method,
                detail,
            } => write!(f, "OEM wire drift on {service}::{method}: {detail}"),
            Self::RemoteException(code) => write!(f, "binder remote exception code {code}"),
            Self::CommandFailed(msg) => write!(f, "binder shell command failed: {msg}"),
        }
    }
}

impl Error for BinderError {}

/// Decodes a raw AIDL reply buffer, classifying `NoException` wire-layout mismatches as
/// [`BinderError::OemDrift`] rather than panicking or conflating them with transport failures.
///
/// # Errors
/// Returns [`BinderError::Protocol`] if the reply is shorter than 4 bytes,
/// [`BinderError::RemoteException`] for non-zero Binder status codes, or
/// [`BinderError::OemDrift`] when `exception == 0` yet `decode` rejects the payload.
pub fn decode_aidl_reply<T, F>(
    slice: &[u8],
    service: &'static str,
    method: &'static str,
    decode: F,
) -> Result<T, BinderError>
where
    F: FnOnce(&[u8]) -> Result<T, &'static str>,
{
    let Some(code_bytes) = slice.get(0..4) else {
        return Err(BinderError::Protocol("short Binder reply"));
    };
    let exc = i32::from_le_bytes([code_bytes[0], code_bytes[1], code_bytes[2], code_bytes[3]]);
    if exc != 0 {
        return Err(BinderError::RemoteException(exc));
    }
    decode(slice).map_err(|msg| BinderError::OemDrift {
        service,
        method,
        detail: format!(
            "{msg} (reply={}B head={})",
            slice.len(),
            parcel::hex_preview(slice, 16)
        ),
    })
}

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

    /// Reads the current volume index of `stream` via `IAudioService::getStreamVolume`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn audio_get_stream_volume(
        &self,
        audio: ServiceHandle,
        stream: i32,
    ) -> Result<i32, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.audio_get_stream_volume(audio, stream)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (audio, stream);
            Err(BinderError::Unsupported)
        }
    }

    /// Reads the minimum volume index of `stream` via `IAudioService::getStreamMinVolume`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn audio_get_stream_min_volume(
        &self,
        audio: ServiceHandle,
        stream: i32,
    ) -> Result<i32, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.audio_get_stream_min_volume(audio, stream)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (audio, stream);
            Err(BinderError::Unsupported)
        }
    }

    /// Reads the maximum volume index of `stream` via `IAudioService::getStreamMaxVolume`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn audio_get_stream_max_volume(
        &self,
        audio: ServiceHandle,
        stream: i32,
    ) -> Result<i32, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.audio_get_stream_max_volume(audio, stream)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (audio, stream);
            Err(BinderError::Unsupported)
        }
    }

    /// Checks whether `stream` is muted via `IAudioService::isStreamMute`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn audio_is_stream_mute(
        &self,
        audio: ServiceHandle,
        stream: i32,
    ) -> Result<bool, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.audio_is_stream_mute(audio, stream)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (audio, stream);
            Err(BinderError::Unsupported)
        }
    }

    /// Reads the external ringer mode via `IAudioService::getRingerModeExternal`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn audio_get_ringer_mode(&self, audio: ServiceHandle) -> Result<i32, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.audio_get_ringer_mode(audio)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = audio;
            Err(BinderError::Unsupported)
        }
    }

    /// Sets volume for `stream` via `IAudioService::setStreamVolume`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure or remote exception.
    pub fn audio_set_stream_volume(
        &self,
        audio: ServiceHandle,
        stream: i32,
        index: i32,
        flags: i32,
        package: &str,
    ) -> Result<(), BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner
                .audio_set_stream_volume(audio, stream, index, flags, package)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (audio, stream, index, flags, package);
            Err(BinderError::Unsupported)
        }
    }

    /// Lists display IDs via `IDisplayManager::getDisplayIds`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn display_get_ids(
        &self,
        display: ServiceHandle,
        include_disabled: bool,
    ) -> Result<Vec<i32>, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.display_get_ids(display, include_disabled)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (display, include_disabled);
            Err(BinderError::Unsupported)
        }
    }

    /// Reads the stable display dimensions `(width, height)` via `IDisplayManager::getStableDisplaySize`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn display_get_stable_size(
        &self,
        display: ServiceHandle,
    ) -> Result<Option<(i32, i32)>, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.display_get_stable_size(display)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = display;
            Err(BinderError::Unsupported)
        }
    }

    /// Reads the current brightness (`0.0..=1.0`) for `display_id` via `IDisplayManager::getBrightness`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn display_get_brightness(
        &self,
        display: ServiceHandle,
        display_id: i32,
    ) -> Result<f32, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.display_get_brightness(display, display_id)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (display, display_id);
            Err(BinderError::Unsupported)
        }
    }

    /// Sets the brightness (`0.0..=1.0`) for `display_id` via `IDisplayManager::setBrightness`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on invalid brightness, transport failure, or remote exception.
    pub fn display_set_brightness(
        &self,
        display: ServiceHandle,
        display_id: i32,
        brightness: f32,
    ) -> Result<(), BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner
                .display_set_brightness(display, display_id, brightness)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (display, display_id, brightness);
            Err(BinderError::Unsupported)
        }
    }

    /// Lists vibrator IDs via `IVibratorManagerService::getVibratorIds`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn vibrator_get_ids(&self, vibrator: ServiceHandle) -> Result<Vec<i32>, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.vibrator_get_ids(vibrator)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = vibrator;
            Err(BinderError::Unsupported)
        }
    }

    /// Reads vibrator manager capabilities bitmask via `IVibratorManagerService::getCapabilities`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn vibrator_get_capabilities(&self, vibrator: ServiceHandle) -> Result<i32, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.vibrator_get_capabilities(vibrator)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = vibrator;
            Err(BinderError::Unsupported)
        }
    }

    /// Checks whether a vibrator is active via `IVibratorManagerService::isVibrating`.
    ///
    /// # Errors
    /// Returns [`BinderError`] on transport failure, remote exception, or wire error.
    pub fn vibrator_is_vibrating(
        &self,
        vibrator: ServiceHandle,
        vibrator_id: i32,
    ) -> Result<bool, BinderError> {
        #[cfg(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        ))]
        {
            self.inner.vibrator_is_vibrating(vibrator, vibrator_id)
        }
        #[cfg(not(all(
            any(target_arch = "aarch64", target_arch = "x86_64"),
            any(target_os = "android", target_os = "linux")
        )))]
        {
            let _ = (vibrator, vibrator_id);
            Err(BinderError::Unsupported)
        }
    }

    /// Runs a strictly read-only probe of `audio` (`android.media.IAudioService`).
    ///
    /// # Errors
    /// Returns [`BinderError`] if the service is missing, descriptor mismatches, or wire reads fail.
    pub fn probe_audio_service(&self) -> Result<AudioProbe, BinderError> {
        let handle = self.check_service("audio")?;
        let res = (|| {
            self.ping(handle)?;
            let interface = self.interface_descriptor(handle)?;
            if interface != parcel::AUDIO_IFACE {
                return Err(BinderError::Protocol("IAudioService interface mismatch"));
            }
            let music_volume = self.audio_get_stream_volume(handle, parcel::AUDIO_STREAM_MUSIC)?;
            let music_max = self.audio_get_stream_max_volume(handle, parcel::AUDIO_STREAM_MUSIC)?;
            let ringer_mode = self.audio_get_ringer_mode(handle)?;
            Ok(AudioProbe {
                interface,
                music_volume,
                music_max,
                ringer_mode,
            })
        })();
        self.release_handle(handle);
        res
    }

    /// Runs a strictly read-only probe of `display` (`android.hardware.display.IDisplayManager`).
    ///
    /// Resilient against OEM transaction-code drift (e.g., Samsung One UI 9 shifting
    /// `getDisplayIds`): records per-method drift notes in [`DisplayProbe::oem_drift`] while still
    /// probing `getStableDisplaySize` and `getBrightness` safely.
    ///
    /// # Errors
    /// Returns [`BinderError`] if the service is missing, unreachable, or its descriptor mismatches.
    pub fn probe_display_manager(&self) -> Result<DisplayProbe, BinderError> {
        let handle = self.check_service("display")?;
        let res = (|| {
            self.ping(handle)?;
            let interface = self.interface_descriptor(handle)?;
            if interface != parcel::DISPLAY_IFACE {
                return Err(BinderError::Protocol("IDisplayManager interface mismatch"));
            }
            let mut oem_drift = Vec::new();
            let display_ids = match self.display_get_ids(handle, false) {
                Ok(ids) => ids,
                Err(BinderError::OemDrift { method, detail, .. }) => {
                    oem_drift.push(format!(
                        "{method}(tx={}): {detail}",
                        parcel::DISPLAY_GET_DISPLAY_IDS_TX
                    ));
                    Vec::new()
                }
                Err(BinderError::Protocol(msg)) => {
                    oem_drift.push(format!(
                        "getDisplayIds(tx={}): {msg}",
                        parcel::DISPLAY_GET_DISPLAY_IDS_TX
                    ));
                    Vec::new()
                }
                Err(BinderError::RemoteException(code)) => {
                    oem_drift.push(format!(
                        "getDisplayIds(tx={}): remote exception {code}",
                        parcel::DISPLAY_GET_DISPLAY_IDS_TX
                    ));
                    Vec::new()
                }
                Err(err) => return Err(err),
            };
            let stable_size = match self.display_get_stable_size(handle) {
                Ok(sz) => sz,
                Err(BinderError::OemDrift { method, detail, .. }) => {
                    oem_drift.push(format!(
                        "{method}(tx={}): {detail}",
                        parcel::DISPLAY_GET_STABLE_DISPLAY_SIZE_TX
                    ));
                    None
                }
                Err(BinderError::Protocol(msg)) => {
                    oem_drift.push(format!(
                        "getStableDisplaySize(tx={}): {msg}",
                        parcel::DISPLAY_GET_STABLE_DISPLAY_SIZE_TX
                    ));
                    None
                }
                Err(BinderError::RemoteException(code)) => {
                    oem_drift.push(format!(
                        "getStableDisplaySize(tx={}): remote exception {code}",
                        parcel::DISPLAY_GET_STABLE_DISPLAY_SIZE_TX
                    ));
                    None
                }
                Err(err) => return Err(err),
            };
            let default_display = display_ids.first().copied().unwrap_or(0);
            let brightness = match self.display_get_brightness(handle, default_display) {
                Ok(v) if v.is_finite() => Some(v),
                Ok(_) => {
                    oem_drift.push(format!(
                        "getBrightness(tx={}): non-finite float",
                        parcel::DISPLAY_GET_BRIGHTNESS_TX
                    ));
                    None
                }
                Err(BinderError::RemoteException(_)) => None,
                Err(BinderError::OemDrift { method, detail, .. }) => {
                    oem_drift.push(format!(
                        "{method}(tx={}): {detail}",
                        parcel::DISPLAY_GET_BRIGHTNESS_TX
                    ));
                    None
                }
                Err(BinderError::Protocol(msg)) => {
                    oem_drift.push(format!(
                        "getBrightness(tx={}): {msg}",
                        parcel::DISPLAY_GET_BRIGHTNESS_TX
                    ));
                    None
                }
                Err(err) => return Err(err),
            };
            Ok(DisplayProbe {
                interface,
                display_ids,
                stable_size,
                brightness,
                oem_drift,
            })
        })();
        self.release_handle(handle);
        res
    }

    /// Executes a strictly read-only raw Binder transaction probe against `service` and returns
    /// the raw reply parcel bytes without attempting AIDL-specific decoding.
    ///
    /// If `iface` is empty, queries the live service via `INTERFACE_TRANSACTION` first.
    /// Any Binder handles returned in the reply are released immediately to avoid refcount leaks.
    ///
    /// # Errors
    /// Returns [`BinderError`] if the service cannot be resolved or the transaction fails.
    pub fn raw_probe_reply(
        &self,
        service: &str,
        iface: &str,
        tx_code: u32,
        req_words: &[i32],
    ) -> Result<RawProbeReply, BinderError> {
        let handle = self.check_service(service)?;
        let res = (|| {
            let resolved_iface = if iface.is_empty() {
                self.interface_descriptor(handle)?
            } else {
                iface.to_owned()
            };
            let mut parcel = parcel::ParcelBuf::new();
            if tx_code != parcel::PING_TX && tx_code != parcel::INTERFACE_TX {
                parcel
                    .write_interface_token(&resolved_iface)
                    .map_err(BinderError::Protocol)?;
                for &word in req_words {
                    parcel.write_i32(word);
                }
            }
            let reply = self.transact(handle, tx_code, 0, &parcel)?;
            let handle_count = reply.handles.len();
            for h in reply.handles {
                self.release_handle(h);
            }
            let exception_code = reply
                .data
                .get(0..4)
                .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            Ok(RawProbeReply {
                service: service.to_owned(),
                interface: resolved_iface,
                tx_code,
                exception_code,
                data: reply.data,
                handle_count,
            })
        })();
        self.release_handle(handle);
        res
    }

    /// Runs a strictly read-only probe of `vibrator_manager` (`android.os.IVibratorManagerService`).
    ///
    /// # Errors
    /// Returns [`BinderError`] if the service is missing, descriptor mismatches, or wire reads fail.
    pub fn probe_vibrator_manager(&self) -> Result<VibratorProbe, BinderError> {
        let handle = self.check_service("vibrator_manager")?;
        let res = (|| {
            self.ping(handle)?;
            let interface = self.interface_descriptor(handle)?;
            if interface != parcel::VIBRATOR_IFACE {
                return Err(BinderError::Protocol(
                    "IVibratorManagerService interface mismatch",
                ));
            }
            let vibrator_ids = self.vibrator_get_ids(handle)?;
            let capabilities = self.vibrator_get_capabilities(handle)?;
            Ok(VibratorProbe {
                interface,
                vibrator_ids,
                capabilities,
            })
        })();
        self.release_handle(handle);
        res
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

/// Reads the current volume index of `stream` via the process-cached `IAudioService` handle.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn audio_get_stream_volume(stream: i32) -> Result<i32, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::audio_get_stream_volume_native(stream)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = stream;
        Err(BinderError::Unsupported)
    }
}

/// Reads the minimum volume index of `stream` via the process-cached `IAudioService` handle.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn audio_get_stream_min_volume(stream: i32) -> Result<i32, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::audio_get_stream_min_volume_native(stream)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = stream;
        Err(BinderError::Unsupported)
    }
}

/// Reads the maximum volume index of `stream` via the process-cached `IAudioService` handle.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn audio_get_stream_max_volume(stream: i32) -> Result<i32, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::audio_get_stream_max_volume_native(stream)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = stream;
        Err(BinderError::Unsupported)
    }
}

/// Checks whether `stream` is muted via the process-cached `IAudioService` handle.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn audio_is_stream_mute(stream: i32) -> Result<bool, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::audio_is_stream_mute_native(stream)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = stream;
        Err(BinderError::Unsupported)
    }
}

/// Reads the external ringer mode via the process-cached `IAudioService` handle.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn audio_get_ringer_mode() -> Result<i32, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::audio_get_ringer_mode_native()
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        Err(BinderError::Unsupported)
    }
}

/// Sets the volume index for `stream` via the process-cached `IAudioService` handle.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, permission is denied, or Binder fails.
pub fn audio_set_stream_volume(
    stream: i32,
    index: i32,
    flags: i32,
    package: &str,
) -> Result<(), BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::audio_set_stream_volume_native(stream, index, flags, package)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = (stream, index, flags, package);
        Err(BinderError::Unsupported)
    }
}

/// Lists active display IDs via the process-cached `IDisplayManager` handle.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn display_get_ids(include_disabled: bool) -> Result<Vec<i32>, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::display_get_ids_native(include_disabled)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = include_disabled;
        Err(BinderError::Unsupported)
    }
}

/// Reads the stable display dimensions `(width, height)` via the process-cached `IDisplayManager`.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn display_get_stable_size() -> Result<Option<(i32, i32)>, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::display_get_stable_size_native()
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        Err(BinderError::Unsupported)
    }
}

/// Reads the display brightness (`0.0..=1.0`) for `display_id` via the process-cached `IDisplayManager`.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn display_get_brightness(display_id: i32) -> Result<f32, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::display_get_brightness_native(display_id)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = display_id;
        Err(BinderError::Unsupported)
    }
}

/// Sets the display brightness (`0.0..=1.0`) for `display_id` via the process-cached `IDisplayManager`.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, permission is denied, or Binder fails.
pub fn display_set_brightness(display_id: i32, brightness: f32) -> Result<(), BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::display_set_brightness_native(display_id, brightness)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = (display_id, brightness);
        Err(BinderError::Unsupported)
    }
}

/// Lists device vibrator IDs via the process-cached `IVibratorManagerService` handle.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn vibrator_get_ids() -> Result<Vec<i32>, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::vibrator_get_ids_native()
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        Err(BinderError::Unsupported)
    }
}

/// Reads the vibrator manager capabilities bitmask via the process-cached `IVibratorManagerService`.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn vibrator_get_capabilities() -> Result<i32, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::vibrator_get_capabilities_native()
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        Err(BinderError::Unsupported)
    }
}

/// Checks whether a vibrator is active via the process-cached `IVibratorManagerService`.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn vibrator_is_vibrating(vibrator_id: i32) -> Result<bool, BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::vibrator_is_vibrating_native(vibrator_id)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = vibrator_id;
        Err(BinderError::Unsupported)
    }
}

/// Triggers a one-shot vibration directly via `IVibratorManagerService::vibrate` (API 37 layout).
///
/// # Errors
/// Returns [`BinderError`] if unsupported, parameters are invalid, permission is denied, or Binder fails.
pub fn vibrator_vibrate_oneshot(
    duration_ms: i32,
    amplitude: Option<u8>,
    force: bool,
    package: &str,
) -> Result<(), BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::vibrator_vibrate_oneshot_native(duration_ms, amplitude, force, package)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = (duration_ms, amplitude, force, package);
        Err(BinderError::Unsupported)
    }
}

/// Cancels active vibrations owned by this process via `IVibratorManagerService::cancelVibrate`.
///
/// # Errors
/// Returns [`BinderError`] if unsupported, denied, or Binder fails.
pub fn vibrator_cancel(usage_filter: i32) -> Result<(), BinderError> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::vibrator_cancel_native(usage_filter)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = usage_filter;
        Err(BinderError::Unsupported)
    }
}

/// Standalone strictly read-only probe of `audio` (`android.media.IAudioService`).
///
/// # Errors
/// Returns [`BinderError`] if `/dev/binder` or `IAudioService` cannot be probed cleanly.
pub fn probe_audio_service() -> Result<AudioProbe, BinderError> {
    BinderClient::open()?.probe_audio_service()
}

/// Standalone strictly read-only probe of `display` (`android.hardware.display.IDisplayManager`).
///
/// # Errors
/// Returns [`BinderError`] if `/dev/binder` or `IDisplayManager` cannot be probed cleanly.
pub fn probe_display_manager() -> Result<DisplayProbe, BinderError> {
    BinderClient::open()?.probe_display_manager()
}

/// Standalone strictly read-only probe of `vibrator_manager` (`android.os.IVibratorManagerService`).
///
/// # Errors
/// Returns [`BinderError`] if `/dev/binder` or `IVibratorManagerService` cannot be probed cleanly.
pub fn probe_vibrator_manager() -> Result<VibratorProbe, BinderError> {
    BinderClient::open()?.probe_vibrator_manager()
}

/// Standalone strictly read-only raw Binder transaction probe against `service`.
///
/// # Errors
/// Returns [`BinderError`] if `/dev/binder` or `service` cannot be probed.
pub fn raw_probe_reply(
    service: &str,
    iface: &str,
    tx_code: u32,
    req_words: &[i32],
) -> Result<RawProbeReply, BinderError> {
    BinderClient::open()?.raw_probe_reply(service, iface, tx_code, req_words)
}

/// Returns the effective UID of the current process via `getuid(2)`.
#[must_use]
pub fn current_uid() -> u32 {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::current_uid_native()
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        u32::MAX
    }
}

/// Reads kernel-verified `SO_PEERCRED` credentials from a connected Unix domain socket.
///
/// Fails closed if `getsockopt` fails or returns uninitialized credentials.
///
/// # Errors
/// Returns an [`io::Error`] on unsupported platforms or socket/credential errors.
#[cfg(unix)]
pub fn peer_cred(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<PeerCred> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::peer_cred_native(fd)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = fd;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Sends `data` together with a single file descriptor over a Unix socket using `SCM_RIGHTS`.
///
/// # Errors
/// Returns an [`io::Error`] if `data` is empty, unsupported, or `sendmsg` fails.
#[cfg(unix)]
pub fn send_with_fd(
    sock: std::os::fd::BorrowedFd<'_>,
    data: &[u8],
    fd_to_send: std::os::fd::BorrowedFd<'_>,
) -> io::Result<usize> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::send_with_fd_native(sock, data, fd_to_send)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = (sock, data, fd_to_send);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Receives payload bytes and an optional `SCM_RIGHTS` file descriptor (opened `FD_CLOEXEC`).
///
/// # Errors
/// Returns an [`io::Error`] on unsupported platforms or `recvmsg` failure.
#[cfg(unix)]
pub fn recv_with_fd(
    sock: std::os::fd::BorrowedFd<'_>,
    buf: &mut [u8],
) -> io::Result<(usize, Option<std::os::fd::OwnedFd>)> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::recv_with_fd_native(sock, buf)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = (sock, buf);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Clears `FD_CLOEXEC` on `fd` so an explicitly handed-off descriptor survives `execve`.
///
/// # Errors
/// Returns an [`io::Error`] on unsupported platforms or `fcntl` failure.
#[cfg(unix)]
pub fn clear_cloexec(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<()> {
    #[cfg(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    ))]
    {
        sys::clear_cloexec_native(fd)
    }
    #[cfg(not(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "android", target_os = "linux")
    )))]
    {
        let _ = fd;
        Err(io::Error::from(io::ErrorKind::Unsupported))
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
    use super::{
        BinderClient, BinderError, PollEvents, decode_aidl_reply, fill_random, is_supported, parcel,
    };

    #[test]
    fn decode_aidl_reply_classifies_oneui9_int_array_drift() {
        let mut drift_buf = parcel::ParcelBuf::new();
        drift_buf.write_i32(0); // NoException
        drift_buf.write_i32(0x1234_5678); // bogus int[] length on shifted OEM method
        let err = decode_aidl_reply(
            drift_buf.data(),
            "display",
            "getDisplayIds",
            parcel::decode_i32_array_reply,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            BinderError::OemDrift {
                service: "display",
                method: "getDisplayIds",
                ref detail,
            } if detail.contains("invalid int[] length in parcel")
                && detail.contains("reply=8B")
        ));

        let mut exc_buf = parcel::ParcelBuf::new();
        exc_buf.write_i32(-1);
        assert_eq!(
            decode_aidl_reply(
                exc_buf.data(),
                "display",
                "getDisplayIds",
                parcel::decode_i32_array_reply,
            ),
            Err(BinderError::RemoteException(-1))
        );

        let mut ok_buf = parcel::ParcelBuf::new();
        ok_buf.write_i32(0);
        ok_buf.write_i32(1);
        ok_buf.write_i32(0);
        assert_eq!(
            decode_aidl_reply(
                ok_buf.data(),
                "display",
                "getDisplayIds",
                parcel::decode_i32_array_reply,
            ),
            Ok(vec![0])
        );

        assert_eq!(
            decode_aidl_reply(
                &[0, 0],
                "display",
                "getDisplayIds",
                parcel::decode_i32_array_reply,
            ),
            Err(BinderError::Protocol("short Binder reply"))
        );
    }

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
