//! Encapsulated `aarch64` / `x86_64` Linux/Android raw syscalls and `/dev/binder` client.

#![allow(unsafe_code)]

use std::arch::asm;
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::parcel::{
    AUDIO_GET_RINGER_MODE_EXTERNAL_TX, AUDIO_GET_STREAM_MAX_VOLUME_TX,
    AUDIO_GET_STREAM_MIN_VOLUME_TX, AUDIO_GET_STREAM_VOLUME_TX, AUDIO_IS_STREAM_MUTE_TX,
    AUDIO_SET_STREAM_VOLUME_TX, CLIPBOARD_GET_PRIMARY_CLIP_TX, CLIPBOARD_SET_PRIMARY_CLIP_TX,
    DISPLAY_GET_BRIGHTNESS_TX, DISPLAY_GET_DISPLAY_IDS_TX, DISPLAY_GET_STABLE_DISPLAY_SIZE_TX,
    DISPLAY_SET_BRIGHTNESS_TX, INTERFACE_TX, PING_TX, POWER_ACQUIRE_WAKE_LOCK_TX,
    POWER_RELEASE_WAKE_LOCK_TX, ParcelBuf, SHELL_COMMAND_TX, SM_CHECK_SERVICE_TX, TF_ACCEPT_FDS,
    VIBRATOR_CANCEL_VIBRATE_TX, VIBRATOR_GET_CAPABILITIES_TX, VIBRATOR_GET_IDS_TX,
    VIBRATOR_IS_VIBRATING_TX, VIBRATOR_VIBRATE_TX, build_acquire_wake_lock_parcel,
    build_audio_empty_parcel, build_audio_set_stream_volume_parcel,
    build_audio_stream_query_parcel, build_display_get_ids_parcel,
    build_display_get_stable_size_parcel, build_display_id_parcel,
    build_display_set_brightness_parcel, build_get_primary_clip_parcel,
    build_release_wake_lock_parcel, build_set_primary_clip_parcel,
    build_set_primary_clip_parcel_aosp, build_vibrator_cancel_parcel, build_vibrator_empty_parcel,
    build_vibrator_is_vibrating_parcel, build_vibrator_vibrate_oneshot_parcel,
    classify_shell_output, decode_bool_reply, decode_clip_data_text, decode_f32_reply,
    decode_i32_array_reply, decode_i32_reply, decode_point_reply, decode_string16, extract_handles,
};
use crate::{BinderError, ParcelReply, PeerCred, PollEvents, ServiceHandle};

#[cfg(target_arch = "aarch64")]
mod nr {
    pub const SYS_FCNTL: usize = 25;
    pub const SYS_IOCTL: usize = 29;
    pub const SYS_OPENAT: usize = 56;
    pub const SYS_CLOSE: usize = 57;
    pub const SYS_PIPE2: usize = 59;
    pub const SYS_READ: usize = 63;
    pub const SYS_PPOLL: usize = 73;
    pub const SYS_GETPID: usize = 172;
    pub const SYS_GETUID: usize = 174;
    pub const SYS_GETSOCKOPT: usize = 209;
    pub const SYS_SENDMSG: usize = 211;
    pub const SYS_RECVMSG: usize = 212;
    pub const SYS_MUNMAP: usize = 215;
    pub const SYS_MMAP: usize = 222;
    pub const SYS_GETRANDOM: usize = 278;
}

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const SYS_READ: usize = 0;
    pub const SYS_CLOSE: usize = 3;
    pub const SYS_MMAP: usize = 9;
    pub const SYS_MUNMAP: usize = 11;
    pub const SYS_IOCTL: usize = 16;
    pub const SYS_GETPID: usize = 39;
    pub const SYS_SENDMSG: usize = 46;
    pub const SYS_RECVMSG: usize = 47;
    pub const SYS_GETSOCKOPT: usize = 55;
    pub const SYS_FCNTL: usize = 72;
    pub const SYS_GETUID: usize = 102;
    pub const SYS_OPENAT: usize = 257;
    pub const SYS_PPOLL: usize = 271;
    pub const SYS_PIPE2: usize = 293;
    pub const SYS_GETRANDOM: usize = 318;
}

use nr::{
    SYS_CLOSE, SYS_FCNTL, SYS_GETPID, SYS_GETRANDOM, SYS_GETSOCKOPT, SYS_GETUID, SYS_IOCTL,
    SYS_MMAP, SYS_MUNMAP, SYS_OPENAT, SYS_PIPE2, SYS_PPOLL, SYS_READ, SYS_RECVMSG, SYS_SENDMSG,
};

const SOL_SOCKET: usize = 1;
const SO_PEERCRED: usize = 17;
const SCM_RIGHTS: i32 = 1;
const MSG_NOSIGNAL: usize = 0x4000;
const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;
const F_GETFD: usize = 1;
const F_SETFD: usize = 2;
const FD_CLOEXEC: usize = 1;

const AT_FDCWD: usize = usize::MAX - 99;
const O_RDWR: usize = 2;
const O_NONBLOCK: usize = 0o4000;
const O_CLOEXEC: usize = 0o200_0000;
const PROT_READ: usize = 1;
const MAP_PRIVATE: usize = 2;
const EINTR: i32 = 4;

// Matches AOSP ProcessState BINDER_VM_SIZE ((1 * 1024 * 1024) - 8192) for large clipboard replies.
const BINDER_MAP_SIZE: usize = (1024 * 1024) - 8192;
const BINDER_PROTOCOL_VERSION: i32 = 8;

const BINDER_VERSION: usize = 0xC004_6209;
const BINDER_WRITE_READ: usize = 0xC030_6201;
const BINDER_SET_MAX_THREADS: usize = 0x4004_6205;

const BC_TRANSACTION: u32 = 0x4040_6300;
const BC_FREE_BUFFER: u32 = 0x4008_6303;
const BC_INCREFS: u32 = 0x4004_6304;
const BC_ACQUIRE: u32 = 0x4004_6305;
const BC_RELEASE: u32 = 0x4004_6306;
const BC_DECREFS: u32 = 0x4004_6307;

const BR_ERROR: u32 = 0x8004_7200;
const BR_OK: u32 = 0x0000_7201;
const BR_TRANSACTION: u32 = 0x8040_7202;
const BR_REPLY: u32 = 0x8040_7203;
const BR_DEAD_REPLY: u32 = 0x0000_7205;
const BR_TRANSACTION_COMPLETE: u32 = 0x0000_7206;
const BR_INCREFS: u32 = 0x8010_7207;
const BR_ACQUIRE: u32 = 0x8010_7208;
const BR_RELEASE: u32 = 0x8010_7209;
const BR_DECREFS: u32 = 0x8010_720A;
const BR_NOOP: u32 = 0x0000_720C;
const BR_SPAWN_LOOPER: u32 = 0x0000_720D;
const BR_FINISHED: u32 = 0x0000_720E;
const BR_FAILED_REPLY: u32 = 0x0000_7211;
const BR_FROZEN_REPLY: u32 = 0x0000_7212;
const BR_ONEWAY_SPAM_SUSPECT: u32 = 0x0000_7213;
const BR_TRANSACTION_PENDING_FROZEN: u32 = 0x0000_7214;

static WAKE_LOCK_TOKEN_ANCHOR: u8 = 0xA5;
static VIBRATOR_TOKEN_ANCHOR: u8 = 0x5A;

#[repr(C)]
#[derive(Default)]
struct BinderWriteRead {
    write_size: u64,
    write_consumed: u64,
    write_buffer: u64,
    read_size: u64,
    read_consumed: u64,
    read_buffer: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BinderTransactionData {
    target_handle: u64,
    cookie: u64,
    code: u32,
    flags: u32,
    sender_pid: i32,
    sender_euid: u32,
    data_size: u64,
    offsets_size: u64,
    data_buffer: u64,
    data_offsets: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KernelPollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct KernelTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KernelUcred {
    pid: i32,
    uid: u32,
    gid: u32,
}

#[repr(C)]
struct KernelIoVec {
    iov_base: *mut u8,
    iov_len: usize,
}

#[repr(C)]
struct KernelMsgHdr {
    msg_name: *mut u8,
    msg_namelen: u32,
    _pad0: u32,
    msg_iov: *mut KernelIoVec,
    msg_iovlen: usize,
    msg_control: *mut u8,
    msg_controllen: usize,
    msg_flags: i32,
    _pad1: i32,
}

#[repr(C)]
struct KernelCmsgHdr {
    len: usize,
    level: i32,
    ty: i32,
}

#[repr(C, align(8))]
struct CmsgBuf<const N: usize>([u8; N]);

const fn cmsg_align(len: usize) -> usize {
    const ALIGN: usize = size_of::<usize>();
    (len + ALIGN - 1) & !(ALIGN - 1)
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn syscall6(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    let ret: isize;
    // SAFETY: Caller upholds the Linux AArch64 kernel ABI contract for syscall `nr`.
    unsafe {
        asm!(
            "svc #0",
            in("x8") nr,
            inout("x0") a0 => ret,
            in("x1") a1,
            in("x2") a2,
            in("x3") a3,
            in("x4") a4,
            in("x5") a5,
            options(nostack),
        );
    }
    ret
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn syscall6(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    let ret: isize;
    // SAFETY: Caller upholds the Linux x86_64 kernel ABI contract for syscall `nr`.
    // The x86_64 `syscall` instruction clobbers `rcx` and `r11`.
    unsafe {
        asm!(
            "syscall",
            inout("rax") nr => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") a3,
            in("r8") a4,
            in("r9") a5,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    ret
}

fn errno_from_ret(ret: isize) -> i32 {
    i32::try_from(-ret).unwrap_or(i32::MAX)
}

fn fd_to_arg(fd: i32) -> Result<usize, i32> {
    usize::try_from(fd).map_err(|_| 9)
}

fn sys_openat(nul_terminated_path: &[u8], flags: usize) -> Result<i32, i32> {
    // SAFETY: `nul_terminated_path` is a valid NUL-terminated byte slice live across `svc #0`.
    let ret = unsafe {
        syscall6(
            SYS_OPENAT,
            AT_FDCWD,
            nul_terminated_path.as_ptr().addr(),
            flags,
            0,
            0,
            0,
        )
    };
    if ret < 0 {
        Err(errno_from_ret(ret))
    } else {
        i32::try_from(ret).map_err(|_| 22)
    }
}

fn sys_getpid() -> i32 {
    // SAFETY: `SYS_GETPID` (172 on aarch64, 39 on x86_64) takes no arguments and always returns the current PID.
    let ret = unsafe { syscall6(SYS_GETPID, 0, 0, 0, 0, 0, 0) };
    i32::try_from(ret).unwrap_or(-1)
}

fn sys_getuid() -> i32 {
    // SAFETY: `SYS_GETUID` (174 on aarch64, 102 on x86_64) takes no arguments and always returns the current UID.
    let ret = unsafe { syscall6(SYS_GETUID, 0, 0, 0, 0, 0, 0) };
    i32::try_from(ret).unwrap_or(-1)
}

fn sys_close(fd: i32) {
    if let Ok(fd_arg) = fd_to_arg(fd) {
        // SAFETY: Closing an owned kernel file descriptor has no memory aliasing preconditions.
        let _ = unsafe { syscall6(SYS_CLOSE, fd_arg, 0, 0, 0, 0, 0) };
    }
}

fn sys_ioctl(fd: i32, request: usize, arg_ptr: usize) -> Result<isize, i32> {
    let fd_arg = fd_to_arg(fd)?;
    // SAFETY: Caller passes a valid `arg_ptr` matching `request` on an open Binder fd.
    let ret = unsafe { syscall6(SYS_IOCTL, fd_arg, request, arg_ptr, 0, 0, 0) };
    if ret < 0 {
        Err(errno_from_ret(ret))
    } else {
        Ok(ret)
    }
}

fn sys_mmap_ro(len: usize, fd: i32) -> Result<usize, i32> {
    let fd_arg = fd_to_arg(fd)?;
    // SAFETY: Requests a kernel-chosen (`addr = 0`) read-only private Binder buffer mapping.
    let ret = unsafe { syscall6(SYS_MMAP, 0, len, PROT_READ, MAP_PRIVATE, fd_arg, 0) };
    if (-4095..0).contains(&ret) {
        Err(errno_from_ret(ret))
    } else if ret == 0 {
        Err(12)
    } else {
        Ok(usize::from_ne_bytes(ret.to_ne_bytes()))
    }
}

fn sys_munmap(addr: usize, len: usize) {
    // SAFETY: Unmaps the exact `[addr .. addr + len]` mapping created by `sys_mmap_ro`.
    let _ = unsafe { syscall6(SYS_MUNMAP, addr, len, 0, 0, 0, 0) };
}

fn sys_pipe2(flags: usize) -> Result<[i32; 2], i32> {
    let mut fds = [-1_i32; 2];
    // SAFETY: `fds` points to a valid writable `[i32; 2]` stack array.
    let ret = unsafe { syscall6(SYS_PIPE2, fds.as_mut_ptr().addr(), flags, 0, 0, 0, 0) };
    if ret < 0 {
        Err(errno_from_ret(ret))
    } else {
        Ok(fds)
    }
}

fn sys_read(fd: i32, buf: &mut [u8]) -> Result<usize, i32> {
    let fd_arg = fd_to_arg(fd)?;
    // SAFETY: `buf` is a valid mutable byte slice of length `buf.len()`.
    let ret = unsafe {
        syscall6(
            SYS_READ,
            fd_arg,
            buf.as_mut_ptr().addr(),
            buf.len(),
            0,
            0,
            0,
        )
    };
    if ret < 0 {
        Err(errno_from_ret(ret))
    } else {
        usize::try_from(ret).map_err(|_| 22)
    }
}

pub fn fill_random_native(buf: &mut [u8]) -> Result<(), BinderError> {
    let mut filled = 0;
    while filled < buf.len() {
        let tail = &mut buf[filled..];
        // SAFETY: `tail` is a valid mutable slice for `SYS_GETRANDOM` (`flags = 0`).
        let ret = unsafe {
            syscall6(
                SYS_GETRANDOM,
                tail.as_mut_ptr().addr(),
                tail.len(),
                0,
                0,
                0,
                0,
            )
        };
        if ret < 0 {
            let err = errno_from_ret(ret);
            if err == EINTR {
                continue;
            }
            return Err(BinderError::Unavailable(format!(
                "getrandom syscall failed (errno {err})"
            )));
        }
        let n = usize::try_from(ret).unwrap_or(0);
        if n == 0 {
            return Err(BinderError::Unavailable(
                "getrandom returned 0 bytes".to_owned(),
            ));
        }
        filled += n;
    }
    Ok(())
}

pub fn poll_fds_native(
    fd0: Option<(BorrowedFd<'_>, PollEvents)>,
    fd1: Option<(BorrowedFd<'_>, PollEvents)>,
    timeout: Duration,
) -> io::Result<(PollEvents, PollEvents)> {
    let deadline = Instant::now() + timeout;
    let mut pfds = [
        KernelPollFd {
            fd: fd0.map_or(-1, |(f, _)| f.as_raw_fd()),
            events: fd0.map_or(0, |(_, e)| e.bits()),
            revents: 0,
        },
        KernelPollFd {
            fd: fd1.map_or(-1, |(f, _)| f.as_raw_fd()),
            events: fd1.map_or(0, |(_, e)| e.bits()),
            revents: 0,
        },
    ];

    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        let ts = KernelTimespec {
            tv_sec: i64::try_from(rem.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(rem.subsec_nanos()),
        };
        pfds[0].revents = 0;
        pfds[1].revents = 0;
        // SAFETY: `pfds` (2 elements) and `ts` live on the stack; `BorrowedFd` guarantees live FDs.
        let ret = unsafe {
            syscall6(
                SYS_PPOLL,
                pfds.as_mut_ptr().addr(),
                pfds.len(),
                (&raw const ts).addr(),
                0,
                8,
                0,
            )
        };
        if ret < 0 {
            let err = errno_from_ret(ret);
            if err == EINTR {
                continue;
            }
            return Err(io::Error::from_raw_os_error(err));
        }
        return Ok((PollEvents(pfds[0].revents), PollEvents(pfds[1].revents)));
    }
}

pub fn current_uid_native() -> u32 {
    u32::try_from(sys_getuid()).unwrap_or(u32::MAX)
}

pub fn peer_cred_native(fd: BorrowedFd<'_>) -> io::Result<PeerCred> {
    let fd_arg = fd_to_arg(fd.as_raw_fd()).map_err(io::Error::from_raw_os_error)?;
    let mut cred = KernelUcred {
        pid: -1,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut optlen = u32::try_from(size_of::<KernelUcred>()).unwrap_or(12);
    // SAFETY: `cred` and `optlen` are valid stack-allocated writable objects for `SO_PEERCRED`.
    let ret = unsafe {
        syscall6(
            SYS_GETSOCKOPT,
            fd_arg,
            SOL_SOCKET,
            SO_PEERCRED,
            (&raw mut cred).addr(),
            (&raw mut optlen).addr(),
            0,
        )
    };
    if ret < 0 {
        return Err(io::Error::from_raw_os_error(errno_from_ret(ret)));
    }
    if usize::try_from(optlen).unwrap_or(0) != size_of::<KernelUcred>()
        || cred.uid == u32::MAX
        || cred.gid == u32::MAX
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SO_PEERCRED returned incomplete or uninitialized credentials",
        ));
    }
    Ok(PeerCred {
        pid: cred.pid,
        uid: cred.uid,
        gid: cred.gid,
    })
}

pub fn send_with_fd_native(
    sock: BorrowedFd<'_>,
    data: &[u8],
    fd_to_send: BorrowedFd<'_>,
) -> io::Result<usize> {
    if data.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "SCM_RIGHTS sendmsg requires at least 1 payload byte",
        ));
    }
    let sock_arg = fd_to_arg(sock.as_raw_fd()).map_err(io::Error::from_raw_os_error)?;
    let raw_fd = fd_to_send.as_raw_fd();
    let hdr_len = cmsg_align(size_of::<KernelCmsgHdr>());
    let cmsg_len = hdr_len + size_of::<i32>();
    let cmsg_space = cmsg_align(cmsg_len);
    let mut cmsg_buf = CmsgBuf([0_u8; 64]);
    if cmsg_space > size_of_val(&cmsg_buf) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cmsg control buffer too small",
        ));
    }

    let cmsg_hdr = KernelCmsgHdr {
        len: cmsg_len,
        level: i32::try_from(SOL_SOCKET).unwrap_or(1),
        ty: SCM_RIGHTS,
    };
    // SAFETY: `cmsg_buf` is 8-byte aligned and large enough for `KernelCmsgHdr` + `i32`.
    unsafe {
        ptr::write_unaligned(cmsg_buf.0.as_mut_ptr().cast::<KernelCmsgHdr>(), cmsg_hdr);
        ptr::copy_nonoverlapping(
            (&raw const raw_fd).cast::<u8>(),
            cmsg_buf.0.as_mut_ptr().add(hdr_len),
            size_of::<i32>(),
        );
    }

    let mut iov = KernelIoVec {
        iov_base: data.as_ptr().cast_mut(),
        iov_len: data.len(),
    };
    let msg = KernelMsgHdr {
        msg_name: ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &raw mut iov,
        msg_iovlen: 1,
        msg_control: cmsg_buf.0.as_mut_ptr(),
        msg_controllen: cmsg_space,
        msg_flags: 0,
        _pad1: 0,
    };

    loop {
        // SAFETY: `msg`, `iov`, `data`, and `cmsg_buf` stay valid for the duration of `sendmsg`.
        let ret = unsafe {
            syscall6(
                SYS_SENDMSG,
                sock_arg,
                (&raw const msg).addr(),
                MSG_NOSIGNAL,
                0,
                0,
                0,
            )
        };
        if ret < 0 {
            let err = errno_from_ret(ret);
            if err == EINTR {
                continue;
            }
            return Err(io::Error::from_raw_os_error(err));
        }
        return usize::try_from(ret).map_err(|_| io::Error::from_raw_os_error(22));
    }
}

pub fn recv_with_fd_native(
    sock: BorrowedFd<'_>,
    buf: &mut [u8],
) -> io::Result<(usize, Option<OwnedFd>)> {
    let sock_arg = fd_to_arg(sock.as_raw_fd()).map_err(io::Error::from_raw_os_error)?;
    let mut cmsg_buf = CmsgBuf([0_u8; 256]);
    let mut iov = KernelIoVec {
        iov_base: buf.as_mut_ptr(),
        iov_len: buf.len(),
    };
    let mut msg = KernelMsgHdr {
        msg_name: ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &raw mut iov,
        msg_iovlen: 1,
        msg_control: cmsg_buf.0.as_mut_ptr(),
        msg_controllen: size_of_val(&cmsg_buf),
        msg_flags: 0,
        _pad1: 0,
    };

    let n = loop {
        // SAFETY: `msg`, `iov`, `buf`, and `cmsg_buf` are valid writable buffers for `recvmsg`.
        let ret = unsafe {
            syscall6(
                SYS_RECVMSG,
                sock_arg,
                (&raw mut msg).addr(),
                MSG_CMSG_CLOEXEC,
                0,
                0,
                0,
            )
        };
        if ret < 0 {
            let err = errno_from_ret(ret);
            if err == EINTR {
                continue;
            }
            return Err(io::Error::from_raw_os_error(err));
        }
        break usize::try_from(ret).map_err(|_| io::Error::from_raw_os_error(22))?;
    };

    let ctrl_len = msg.msg_controllen.min(size_of_val(&cmsg_buf));
    let hdr_size = size_of::<KernelCmsgHdr>();
    let hdr_aligned = cmsg_align(hdr_size);
    let mut offset = 0_usize;
    let mut received_fd: Option<OwnedFd> = None;

    while offset + hdr_size <= ctrl_len {
        // SAFETY: `offset + hdr_size <= ctrl_len <= 256` and `offset` is 8-byte aligned.
        let hdr =
            unsafe { ptr::read_unaligned(cmsg_buf.0.as_ptr().add(offset).cast::<KernelCmsgHdr>()) };
        if hdr.len < hdr_size || offset.saturating_add(hdr.len) > ctrl_len {
            break;
        }
        if hdr.level == i32::try_from(SOL_SOCKET).unwrap_or(1) && hdr.ty == SCM_RIGHTS {
            let data_start = offset + hdr_aligned;
            let data_end = offset + hdr.len;
            let mut pos = data_start;
            while pos + size_of::<i32>() <= data_end {
                let mut raw_fd = -1_i32;
                // SAFETY: `pos + 4 <= data_end <= ctrl_len <= 256`.
                unsafe {
                    ptr::copy_nonoverlapping(
                        cmsg_buf.0.as_ptr().add(pos),
                        (&raw mut raw_fd).cast::<u8>(),
                        size_of::<i32>(),
                    );
                }
                if raw_fd >= 0 {
                    if received_fd.is_none() {
                        // SAFETY: Kernel transferred ownership of this fresh FD via `SCM_RIGHTS`.
                        received_fd = Some(unsafe { OwnedFd::from_raw_fd(raw_fd) });
                    } else {
                        sys_close(raw_fd);
                    }
                }
                pos += size_of::<i32>();
            }
        }
        let step = cmsg_align(hdr.len);
        if step == 0 {
            break;
        }
        offset = offset.saturating_add(step);
    }

    Ok((n, received_fd))
}

pub fn clear_cloexec_native(fd: BorrowedFd<'_>) -> io::Result<()> {
    let fd_arg = fd_to_arg(fd.as_raw_fd()).map_err(io::Error::from_raw_os_error)?;
    // SAFETY: `F_GETFD` queries descriptor flags on a live `BorrowedFd`.
    let flags = unsafe { syscall6(SYS_FCNTL, fd_arg, F_GETFD, 0, 0, 0, 0) };
    if flags < 0 {
        return Err(io::Error::from_raw_os_error(errno_from_ret(flags)));
    }
    let updated = usize::try_from(flags).unwrap_or(0) & !FD_CLOEXEC;
    // SAFETY: `F_SETFD` updates descriptor flags on a live `BorrowedFd`.
    let ret = unsafe { syscall6(SYS_FCNTL, fd_arg, F_SETFD, updated, 0, 0, 0) };
    if ret < 0 {
        return Err(io::Error::from_raw_os_error(errno_from_ret(ret)));
    }
    Ok(())
}

pub struct RawBinderClient {
    owner_pid: i32,
    fd: i32,
    devnull_fd: i32,
    diag_pipe: [i32; 2],
    map_addr: usize,
    map_len: usize,
    pending_free: AtomicU64,
}

enum RawReplyAction {
    Continue,
    Replied(BinderTransactionData),
}

impl RawBinderClient {
    pub fn open() -> Result<Self, BinderError> {
        let fd = sys_openat(b"/dev/binder\0", O_RDWR | O_CLOEXEC)
            .map_err(|e| BinderError::Unavailable(format!("open /dev/binder errno {e}")))?;
        let devnull_fd = match sys_openat(b"/dev/null\0", O_RDWR | O_CLOEXEC) {
            Ok(d) => d,
            Err(e) => {
                sys_close(fd);
                return Err(BinderError::Unavailable(format!(
                    "open /dev/null errno {e}"
                )));
            }
        };

        let mut version: i32 = 0;
        if let Err(e) = sys_ioctl(fd, BINDER_VERSION, (&raw mut version).addr()) {
            sys_close(devnull_fd);
            sys_close(fd);
            return Err(BinderError::Unavailable(format!(
                "BINDER_VERSION ioctl errno {e}"
            )));
        }
        if version != BINDER_PROTOCOL_VERSION {
            sys_close(devnull_fd);
            sys_close(fd);
            return Err(BinderError::Unavailable(format!(
                "unsupported binder protocol version {version}"
            )));
        }

        let mut max_threads: u32 = 0;
        let _ = sys_ioctl(fd, BINDER_SET_MAX_THREADS, (&raw mut max_threads).addr());

        let map_addr = match sys_mmap_ro(BINDER_MAP_SIZE, fd) {
            Ok(addr) => addr,
            Err(e) => {
                sys_close(devnull_fd);
                sys_close(fd);
                return Err(BinderError::Unavailable(format!("binder mmap errno {e}")));
            }
        };

        let diag_pipe = match sys_pipe2(O_CLOEXEC | O_NONBLOCK) {
            Ok(fds) => fds,
            Err(e) => {
                sys_munmap(map_addr, BINDER_MAP_SIZE);
                sys_close(devnull_fd);
                sys_close(fd);
                return Err(BinderError::Unavailable(format!("pipe2 errno {e}")));
            }
        };

        Ok(Self {
            owner_pid: sys_getpid(),
            fd,
            devnull_fd,
            diag_pipe,
            map_addr,
            map_len: BINDER_MAP_SIZE,
            pending_free: AtomicU64::new(0),
        })
    }

    fn is_current_process(&self) -> bool {
        self.owner_pid == sys_getpid()
    }

    fn mmap_slice(&self, addr: u64, len: u64) -> Result<&[u8], BinderError> {
        if len == 0 {
            return Ok(&[]);
        }
        let base = u64::try_from(self.map_addr).map_err(|_| BinderError::Protocol("mmap base"))?;
        let map_len = u64::try_from(self.map_len).map_err(|_| BinderError::Protocol("mmap len"))?;
        let end = base
            .checked_add(map_len)
            .ok_or(BinderError::Protocol("mmap range overflow"))?;
        let slice_end = addr
            .checked_add(len)
            .ok_or(BinderError::Protocol("reply slice overflow"))?;
        if addr < base || slice_end > end {
            return Err(BinderError::Protocol("reply buffer outside binder mmap"));
        }
        let offset =
            usize::try_from(addr - base).map_err(|_| BinderError::Protocol("offset overflow"))?;
        let size = usize::try_from(len).map_err(|_| BinderError::Protocol("size overflow"))?;
        let ptr = std::ptr::with_exposed_provenance::<u8>(self.map_addr.saturating_add(offset));
        // SAFETY: Bounds-checked within `[self.map_addr .. self.map_addr + self.map_len]`
        // and read before `BC_FREE_BUFFER` releases the kernel buffer.
        let slice = unsafe { std::slice::from_raw_parts(ptr, size) };
        Ok(slice)
    }

    fn write_commands(&self, cmds: &[u8]) {
        if cmds.is_empty() {
            return;
        }
        let mut pos = 0_usize;
        while pos < cmds.len() {
            let rem = &cmds[pos..];
            let Ok(write_size) = u64::try_from(rem.len()) else {
                return;
            };
            let Ok(write_buffer) = u64::try_from(rem.as_ptr().addr()) else {
                return;
            };
            let mut bwr = BinderWriteRead {
                write_size,
                write_buffer,
                ..Default::default()
            };
            match sys_ioctl(self.fd, BINDER_WRITE_READ, (&raw mut bwr).addr()) {
                Ok(_) => {
                    let consumed = usize::try_from(bwr.write_consumed).unwrap_or(0);
                    if consumed == 0 {
                        return;
                    }
                    pos = pos.saturating_add(consumed);
                }
                Err(EINTR) => {
                    pos = pos.saturating_add(usize::try_from(bwr.write_consumed).unwrap_or(0));
                }
                Err(_) => return,
            }
        }
    }

    fn defer_or_free_buffer(&self, buffer_addr: u64) {
        if buffer_addr == 0 {
            return;
        }
        let prev = self.pending_free.swap(buffer_addr, Ordering::AcqRel);
        if prev != 0 {
            let mut cmds = [0_u8; 12];
            cmds[0..4].copy_from_slice(&BC_FREE_BUFFER.to_le_bytes());
            cmds[4..12].copy_from_slice(&prev.to_le_bytes());
            self.write_commands(&cmds);
        }
    }

    fn acquire_handles_and_free(&self, handles: &[u32], buffer_addr: u64) {
        if handles.is_empty() {
            self.defer_or_free_buffer(buffer_addr);
            return;
        }
        let mut cmds = Vec::with_capacity(handles.len() * 16 + 12);
        for &handle in handles {
            cmds.extend_from_slice(&BC_INCREFS.to_le_bytes());
            cmds.extend_from_slice(&handle.to_le_bytes());
            cmds.extend_from_slice(&BC_ACQUIRE.to_le_bytes());
            cmds.extend_from_slice(&handle.to_le_bytes());
        }
        if buffer_addr != 0 {
            cmds.extend_from_slice(&BC_FREE_BUFFER.to_le_bytes());
            cmds.extend_from_slice(&buffer_addr.to_le_bytes());
        }
        self.write_commands(&cmds);
    }

    pub fn release_handle(&self, handle: ServiceHandle) {
        if handle.0 == 0 {
            return;
        }
        let mut cmds = [0_u8; 16];
        cmds[0..4].copy_from_slice(&BC_RELEASE.to_le_bytes());
        cmds[4..8].copy_from_slice(&handle.0.to_le_bytes());
        cmds[8..12].copy_from_slice(&BC_DECREFS.to_le_bytes());
        cmds[12..16].copy_from_slice(&handle.0.to_le_bytes());
        self.write_commands(&cmds);
    }

    fn parse_read_buffer(rbuf: &[u8]) -> Result<RawReplyAction, BinderError> {
        let txn_size = std::mem::size_of::<BinderTransactionData>();
        let mut pos = 0_usize;
        while let Some(cmd_bytes) = rbuf.get(pos..pos + 4) {
            let cmd = u32::from_le_bytes([cmd_bytes[0], cmd_bytes[1], cmd_bytes[2], cmd_bytes[3]]);
            pos += 4;
            match cmd {
                BR_NOOP
                | BR_OK
                | BR_TRANSACTION_COMPLETE
                | BR_SPAWN_LOOPER
                | BR_FINISHED
                | BR_ONEWAY_SPAM_SUSPECT
                | BR_TRANSACTION_PENDING_FROZEN => {}
                BR_INCREFS | BR_ACQUIRE | BR_RELEASE | BR_DECREFS => {
                    pos = pos
                        .checked_add(16)
                        .ok_or(BinderError::Protocol("ref cmd overflow"))?;
                }
                BR_TRANSACTION => {
                    pos = pos
                        .checked_add(txn_size)
                        .ok_or(BinderError::Protocol("tx cmd overflow"))?;
                }
                BR_ERROR => {
                    let eb = rbuf
                        .get(pos..pos + 4)
                        .ok_or(BinderError::Protocol("truncated BR_ERROR"))?;
                    let code = i32::from_le_bytes([eb[0], eb[1], eb[2], eb[3]]);
                    return Err(BinderError::Unavailable(format!("BR_ERROR({code})")));
                }
                BR_DEAD_REPLY => {
                    return Err(BinderError::Unavailable("BR_DEAD_REPLY".to_owned()));
                }
                BR_FROZEN_REPLY => {
                    return Err(BinderError::Unavailable("BR_FROZEN_REPLY".to_owned()));
                }
                BR_FAILED_REPLY => {
                    return Err(BinderError::CommandFailed("BR_FAILED_REPLY".to_owned()));
                }
                BR_REPLY => {
                    let raw_reply = rbuf
                        .get(pos..pos + txn_size)
                        .ok_or(BinderError::Protocol("truncated BR_REPLY"))?;
                    let mut reply = BinderTransactionData::default();
                    // SAFETY: `raw_reply.len() == size_of::<BinderTransactionData>()` and `reply` is POD.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            raw_reply.as_ptr(),
                            (&raw mut reply).cast::<u8>(),
                            txn_size,
                        );
                    }
                    return Ok(RawReplyAction::Replied(reply));
                }
                _ => return Err(BinderError::Protocol("unhandled binder driver return code")),
            }
        }
        Ok(RawReplyAction::Continue)
    }

    fn transact_raw(
        &self,
        handle: ServiceHandle,
        code: u32,
        flags: u32,
        parcel: &ParcelBuf,
    ) -> Result<BinderTransactionData, BinderError> {
        let data_size = u64::try_from(parcel.data().len())
            .map_err(|_| BinderError::Protocol("parcel data size overflow"))?;
        let offsets_size = u64::try_from(parcel.offsets().len().saturating_mul(8))
            .map_err(|_| BinderError::Protocol("parcel offsets size overflow"))?;
        let data_buffer = u64::try_from(parcel.data().as_ptr().addr())
            .map_err(|_| BinderError::Protocol("parcel data ptr overflow"))?;
        let data_offsets = u64::try_from(parcel.offsets().as_ptr().addr())
            .map_err(|_| BinderError::Protocol("parcel offsets ptr overflow"))?;

        let txn = BinderTransactionData {
            target_handle: u64::from(handle.0),
            cookie: 0,
            code,
            flags,
            sender_pid: 0,
            sender_euid: 0,
            data_size,
            offsets_size,
            data_buffer,
            data_offsets,
        };

        let mut wbuf = [0_u8; 12 + 4 + std::mem::size_of::<BinderTransactionData>()];
        let mut wlen = 0_usize;
        let pending = self.pending_free.swap(0, Ordering::AcqRel);
        if pending != 0 {
            wbuf[0..4].copy_from_slice(&BC_FREE_BUFFER.to_le_bytes());
            wbuf[4..12].copy_from_slice(&pending.to_le_bytes());
            wlen = 12;
        }
        wbuf[wlen..wlen + 4].copy_from_slice(&BC_TRANSACTION.to_le_bytes());
        wlen += 4;
        // SAFETY: `wbuf[wlen..]` has exact capacity `size_of::<BinderTransactionData>()`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&raw const txn).cast::<u8>(),
                wbuf.as_mut_ptr().add(wlen),
                std::mem::size_of::<BinderTransactionData>(),
            );
        }
        wlen += std::mem::size_of::<BinderTransactionData>();

        let mut rbuf = [0_u8; 256];
        let rbuf_len = u64::try_from(rbuf.len()).map_err(|_| BinderError::Protocol("rbuf len"))?;
        let rbuf_addr = u64::try_from(rbuf.as_mut_ptr().addr())
            .map_err(|_| BinderError::Protocol("rbuf ptr"))?;

        let mut write_pos = 0_usize;
        loop {
            let rem_w = wlen.saturating_sub(write_pos);
            let write_size = u64::try_from(rem_w).map_err(|_| BinderError::Protocol("wbuf len"))?;
            let write_buffer = if rem_w > 0 {
                u64::try_from(wbuf[write_pos..].as_ptr().addr())
                    .map_err(|_| BinderError::Protocol("wbuf ptr"))?
            } else {
                0
            };
            let mut bwr = BinderWriteRead {
                write_size,
                write_buffer,
                read_size: rbuf_len,
                read_buffer: rbuf_addr,
                ..Default::default()
            };
            match sys_ioctl(self.fd, BINDER_WRITE_READ, (&raw mut bwr).addr()) {
                Ok(_) => {
                    write_pos = write_pos
                        .saturating_add(usize::try_from(bwr.write_consumed).unwrap_or(0))
                        .min(wlen);
                }
                Err(EINTR) => {
                    write_pos = write_pos
                        .saturating_add(usize::try_from(bwr.write_consumed).unwrap_or(0))
                        .min(wlen);
                    continue;
                }
                Err(e) => {
                    return Err(BinderError::Unavailable(format!(
                        "BINDER_WRITE_READ ioctl errno {e}"
                    )));
                }
            }
            let consumed = usize::try_from(bwr.read_consumed)
                .map_err(|_| BinderError::Protocol("read_consumed overflow"))?
                .min(rbuf.len());
            if let RawReplyAction::Replied(reply) = Self::parse_read_buffer(&rbuf[..consumed])? {
                return Ok(reply);
            }
        }
    }

    pub fn transact(
        &self,
        handle: ServiceHandle,
        code: u32,
        flags: u32,
        parcel: &ParcelBuf,
    ) -> Result<ParcelReply, BinderError> {
        let reply = self.transact_raw(handle, code, flags, parcel)?;
        let data = self
            .mmap_slice(reply.data_buffer, reply.data_size)?
            .to_vec();
        let offs = self.mmap_slice(reply.data_offsets, reply.offsets_size)?;
        let raw_handles = extract_handles(&data, offs).map_err(BinderError::Protocol)?;
        self.acquire_handles_and_free(&raw_handles, reply.data_buffer);
        let handles = raw_handles.into_iter().map(ServiceHandle).collect();
        Ok(ParcelReply { data, handles })
    }

    pub fn check_service(&self, name: &str) -> Result<ServiceHandle, BinderError> {
        let mut parcel = ParcelBuf::new();
        parcel
            .write_interface_token("android.os.IServiceManager")
            .map_err(BinderError::Protocol)?;
        parcel.write_string16(name).map_err(BinderError::Protocol)?;
        let reply = self.transact(
            ServiceHandle(0),
            SM_CHECK_SERVICE_TX,
            TF_ACCEPT_FDS,
            &parcel,
        )?;
        let status_bytes = reply
            .data
            .get(0..4)
            .ok_or(BinderError::Protocol("short checkService reply"))?;
        let status = i32::from_le_bytes([
            status_bytes[0],
            status_bytes[1],
            status_bytes[2],
            status_bytes[3],
        ]);
        if status != 0 {
            return Err(BinderError::RemoteException(status));
        }
        reply.handles.first().copied().ok_or_else(|| {
            BinderError::Unavailable(format!("service {name:?} returned null binder handle"))
        })
    }

    pub fn ping(&self, handle: ServiceHandle) -> Result<(), BinderError> {
        let empty = ParcelBuf::new();
        let reply = self.transact_raw(handle, PING_TX, 0, &empty)?;
        self.defer_or_free_buffer(reply.data_buffer);
        Ok(())
    }

    pub fn interface_descriptor(&self, handle: ServiceHandle) -> Result<String, BinderError> {
        let empty = ParcelBuf::new();
        let reply = self.transact_raw(handle, INTERFACE_TX, 0, &empty)?;
        let res = self
            .mmap_slice(reply.data_buffer, reply.data_size)
            .and_then(|slice| decode_string16(slice).map_err(BinderError::Protocol));
        self.defer_or_free_buffer(reply.data_buffer);
        res
    }

    pub fn get_primary_clip_text(
        &self,
        clipboard: ServiceHandle,
        package: &str,
        user_id: i32,
    ) -> Result<Option<String>, BinderError> {
        let parcel =
            build_get_primary_clip_parcel(package, user_id).map_err(BinderError::Protocol)?;
        let reply = self.transact_raw(
            clipboard,
            CLIPBOARD_GET_PRIMARY_CLIP_TX,
            TF_ACCEPT_FDS,
            &parcel,
        )?;
        let res = self
            .mmap_slice(reply.data_buffer, reply.data_size)
            .and_then(|slice| {
                if let Some(code_bytes) = slice.get(0..4) {
                    let exc = i32::from_le_bytes([
                        code_bytes[0],
                        code_bytes[1],
                        code_bytes[2],
                        code_bytes[3],
                    ]);
                    if exc != 0 {
                        return Err(BinderError::RemoteException(exc));
                    }
                }
                decode_clip_data_text(slice).map_err(BinderError::Protocol)
            });
        self.defer_or_free_buffer(reply.data_buffer);
        res
    }

    pub fn set_primary_clip_text(
        &self,
        clipboard: ServiceHandle,
        text: &str,
        package: &str,
        user_id: i32,
    ) -> Result<(), BinderError> {
        let parcel =
            build_set_primary_clip_parcel(text, package, user_id).map_err(BinderError::Protocol)?;
        let reply = self.transact_raw(
            clipboard,
            CLIPBOARD_SET_PRIMARY_CLIP_TX,
            TF_ACCEPT_FDS,
            &parcel,
        )?;
        let res = self.check_no_exception(&reply);
        self.defer_or_free_buffer(reply.data_buffer);
        // AOSP Android 17 rejects One UI's two trailing caller metadata fields with
        // RemoteException(-2) ("Parcel data not fully consumed"); auto-fallback to AOSP layout.
        if matches!(res, Err(BinderError::RemoteException(-2))) {
            let aosp_parcel = build_set_primary_clip_parcel_aosp(text, package, user_id)
                .map_err(BinderError::Protocol)?;
            let aosp_reply = self.transact_raw(
                clipboard,
                CLIPBOARD_SET_PRIMARY_CLIP_TX,
                TF_ACCEPT_FDS,
                &aosp_parcel,
            )?;
            let aosp_res = self.check_no_exception(&aosp_reply);
            self.defer_or_free_buffer(aosp_reply.data_buffer);
            return aosp_res;
        }
        res
    }

    fn transact_decode<T, F>(
        &self,
        handle: ServiceHandle,
        service: &'static str,
        method: &'static str,
        code: u32,
        parcel: &ParcelBuf,
        decode: F,
    ) -> Result<T, BinderError>
    where
        F: FnOnce(&[u8]) -> Result<T, &'static str>,
    {
        let reply = self.transact_raw(handle, code, 0, parcel)?;
        let res = self
            .mmap_slice(reply.data_buffer, reply.data_size)
            .and_then(|slice| crate::decode_aidl_reply(slice, service, method, decode));
        self.defer_or_free_buffer(reply.data_buffer);
        res
    }

    pub fn audio_get_stream_volume(
        &self,
        audio: ServiceHandle,
        stream: i32,
    ) -> Result<i32, BinderError> {
        let parcel = build_audio_stream_query_parcel(stream).map_err(BinderError::Protocol)?;
        self.transact_decode(
            audio,
            "audio",
            "getStreamVolume",
            AUDIO_GET_STREAM_VOLUME_TX,
            &parcel,
            decode_i32_reply,
        )
    }

    pub fn audio_get_stream_min_volume(
        &self,
        audio: ServiceHandle,
        stream: i32,
    ) -> Result<i32, BinderError> {
        let parcel = build_audio_stream_query_parcel(stream).map_err(BinderError::Protocol)?;
        self.transact_decode(
            audio,
            "audio",
            "getStreamMinVolume",
            AUDIO_GET_STREAM_MIN_VOLUME_TX,
            &parcel,
            decode_i32_reply,
        )
    }

    pub fn audio_get_stream_max_volume(
        &self,
        audio: ServiceHandle,
        stream: i32,
    ) -> Result<i32, BinderError> {
        let parcel = build_audio_stream_query_parcel(stream).map_err(BinderError::Protocol)?;
        self.transact_decode(
            audio,
            "audio",
            "getStreamMaxVolume",
            AUDIO_GET_STREAM_MAX_VOLUME_TX,
            &parcel,
            decode_i32_reply,
        )
    }

    pub fn audio_is_stream_mute(
        &self,
        audio: ServiceHandle,
        stream: i32,
    ) -> Result<bool, BinderError> {
        let parcel = build_audio_stream_query_parcel(stream).map_err(BinderError::Protocol)?;
        self.transact_decode(
            audio,
            "audio",
            "isStreamMute",
            AUDIO_IS_STREAM_MUTE_TX,
            &parcel,
            decode_bool_reply,
        )
    }

    pub fn audio_get_ringer_mode(&self, audio: ServiceHandle) -> Result<i32, BinderError> {
        let parcel = build_audio_empty_parcel().map_err(BinderError::Protocol)?;
        self.transact_decode(
            audio,
            "audio",
            "getRingerModeExternal",
            AUDIO_GET_RINGER_MODE_EXTERNAL_TX,
            &parcel,
            decode_i32_reply,
        )
    }

    pub fn audio_set_stream_volume(
        &self,
        audio: ServiceHandle,
        stream: i32,
        index: i32,
        flags: i32,
        package: &str,
    ) -> Result<(), BinderError> {
        let parcel = build_audio_set_stream_volume_parcel(stream, index, flags, package)
            .map_err(BinderError::Protocol)?;
        let reply = self.transact_raw(audio, AUDIO_SET_STREAM_VOLUME_TX, 0, &parcel)?;
        let res = self.check_no_exception(&reply);
        self.defer_or_free_buffer(reply.data_buffer);
        res
    }

    pub fn display_get_ids(
        &self,
        display: ServiceHandle,
        include_disabled: bool,
    ) -> Result<Vec<i32>, BinderError> {
        let parcel =
            build_display_get_ids_parcel(include_disabled).map_err(BinderError::Protocol)?;
        self.transact_decode(
            display,
            "display",
            "getDisplayIds",
            DISPLAY_GET_DISPLAY_IDS_TX,
            &parcel,
            decode_i32_array_reply,
        )
    }

    pub fn display_get_stable_size(
        &self,
        display: ServiceHandle,
    ) -> Result<Option<(i32, i32)>, BinderError> {
        let parcel = build_display_get_stable_size_parcel().map_err(BinderError::Protocol)?;
        self.transact_decode(
            display,
            "display",
            "getStableDisplaySize",
            DISPLAY_GET_STABLE_DISPLAY_SIZE_TX,
            &parcel,
            decode_point_reply,
        )
    }

    pub fn display_get_brightness(
        &self,
        display: ServiceHandle,
        display_id: i32,
    ) -> Result<f32, BinderError> {
        let parcel = build_display_id_parcel(display_id).map_err(BinderError::Protocol)?;
        self.transact_decode(
            display,
            "display",
            "getBrightness",
            DISPLAY_GET_BRIGHTNESS_TX,
            &parcel,
            decode_f32_reply,
        )
    }

    pub fn display_set_brightness(
        &self,
        display: ServiceHandle,
        display_id: i32,
        brightness: f32,
    ) -> Result<(), BinderError> {
        let parcel = build_display_set_brightness_parcel(display_id, brightness)
            .map_err(BinderError::Protocol)?;
        let reply = self.transact_raw(display, DISPLAY_SET_BRIGHTNESS_TX, 0, &parcel)?;
        let res = self.check_no_exception(&reply);
        self.defer_or_free_buffer(reply.data_buffer);
        res
    }

    pub fn vibrator_get_ids(&self, vibrator: ServiceHandle) -> Result<Vec<i32>, BinderError> {
        let parcel = build_vibrator_empty_parcel().map_err(BinderError::Protocol)?;
        self.transact_decode(
            vibrator,
            "vibrator_manager",
            "getVibratorIds",
            VIBRATOR_GET_IDS_TX,
            &parcel,
            decode_i32_array_reply,
        )
    }

    pub fn vibrator_get_capabilities(&self, vibrator: ServiceHandle) -> Result<i32, BinderError> {
        let parcel = build_vibrator_empty_parcel().map_err(BinderError::Protocol)?;
        self.transact_decode(
            vibrator,
            "vibrator_manager",
            "getCapabilities",
            VIBRATOR_GET_CAPABILITIES_TX,
            &parcel,
            decode_i32_reply,
        )
    }

    pub fn vibrator_is_vibrating(
        &self,
        vibrator: ServiceHandle,
        vibrator_id: i32,
    ) -> Result<bool, BinderError> {
        let parcel =
            build_vibrator_is_vibrating_parcel(vibrator_id).map_err(BinderError::Protocol)?;
        self.transact_decode(
            vibrator,
            "vibrator_manager",
            "isVibrating",
            VIBRATOR_IS_VIBRATING_TX,
            &parcel,
            decode_bool_reply,
        )
    }

    pub fn vibrator_vibrate_oneshot(
        &self,
        vibrator: ServiceHandle,
        duration_ms: i32,
        amplitude: Option<u8>,
        force: bool,
        package: &str,
        token: u64,
    ) -> Result<(), BinderError> {
        let uid = sys_getuid();
        let parcel = build_vibrator_vibrate_oneshot_parcel(
            uid,
            0,
            package,
            duration_ms,
            amplitude,
            force,
            "termux-vibrate",
            token,
        )
        .map_err(BinderError::Protocol)?;
        let reply = self.transact_raw(vibrator, VIBRATOR_VIBRATE_TX, TF_ACCEPT_FDS, &parcel)?;
        let res = self.check_no_exception(&reply);
        self.defer_or_free_buffer(reply.data_buffer);
        res
    }

    pub fn vibrator_cancel(
        &self,
        vibrator: ServiceHandle,
        usage_filter: i32,
        token: u64,
    ) -> Result<(), BinderError> {
        let parcel =
            build_vibrator_cancel_parcel(usage_filter, token).map_err(BinderError::Protocol)?;
        let reply =
            self.transact_raw(vibrator, VIBRATOR_CANCEL_VIBRATE_TX, TF_ACCEPT_FDS, &parcel)?;
        let res = self.check_no_exception(&reply);
        self.defer_or_free_buffer(reply.data_buffer);
        res
    }

    pub fn acquire_wake_lock(
        &self,
        power: ServiceHandle,
        token: u64,
        tag: &str,
        package: &str,
    ) -> Result<(), BinderError> {
        let parcel =
            build_acquire_wake_lock_parcel(token, tag, package).map_err(BinderError::Protocol)?;
        let reply = self.transact_raw(power, POWER_ACQUIRE_WAKE_LOCK_TX, TF_ACCEPT_FDS, &parcel)?;
        let res = self.check_no_exception(&reply);
        self.defer_or_free_buffer(reply.data_buffer);
        res
    }

    pub fn release_wake_lock(&self, power: ServiceHandle, token: u64) -> Result<(), BinderError> {
        let parcel = build_release_wake_lock_parcel(token).map_err(BinderError::Protocol)?;
        let reply = self.transact_raw(power, POWER_RELEASE_WAKE_LOCK_TX, TF_ACCEPT_FDS, &parcel)?;
        let res = self.check_no_exception(&reply);
        self.defer_or_free_buffer(reply.data_buffer);
        res
    }

    fn check_no_exception(&self, reply: &BinderTransactionData) -> Result<(), BinderError> {
        let slice = self.mmap_slice(reply.data_buffer, reply.data_size)?;
        let status_bytes = slice
            .get(0..4)
            .ok_or(BinderError::Protocol("short Binder reply"))?;
        let exc = i32::from_le_bytes([
            status_bytes[0],
            status_bytes[1],
            status_bytes[2],
            status_bytes[3],
        ]);
        if exc != 0 {
            return Err(BinderError::RemoteException(exc));
        }
        Ok(())
    }

    fn drain_diag_pipe(&self, out: &mut [u8]) -> usize {
        let mut total = 0_usize;
        while total < out.len() {
            match sys_read(self.diag_pipe[0], &mut out[total..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => total += n,
            }
        }
        if total == out.len() {
            let mut scratch = [0_u8; 256];
            while matches!(sys_read(self.diag_pipe[0], &mut scratch), Ok(n) if n > 0) {}
        }
        total
    }

    pub fn shell_command_strs(
        &self,
        handle: ServiceHandle,
        args: &[&str],
    ) -> Result<(), BinderError> {
        let mut stale = [0_u8; 128];
        let _ = self.drain_diag_pipe(&mut stale);

        let mut parcel = ParcelBuf::new();
        parcel
            .write_fd(self.devnull_fd)
            .map_err(BinderError::Protocol)?;
        parcel
            .write_fd(self.diag_pipe[1])
            .map_err(BinderError::Protocol)?;
        parcel
            .write_fd(self.diag_pipe[1])
            .map_err(BinderError::Protocol)?;
        let arg_count = i32::try_from(args.len())
            .map_err(|_| BinderError::Protocol("too many shell command args"))?;
        parcel.write_i32(arg_count);
        for &arg in args {
            parcel.write_string16(arg).map_err(BinderError::Protocol)?;
        }
        parcel.write_null_binder();
        parcel.write_null_binder();

        let reply = self.transact_raw(handle, SHELL_COMMAND_TX, TF_ACCEPT_FDS, &parcel)?;
        let status_res = self.check_no_exception(&reply);
        self.defer_or_free_buffer(reply.data_buffer);

        let mut diag_buf = [0_u8; 512];
        let diag_len = self.drain_diag_pipe(&mut diag_buf);

        status_res?;
        classify_shell_output(&diag_buf[..diag_len]).map_err(BinderError::CommandFailed)
    }
}

impl Drop for RawBinderClient {
    fn drop(&mut self) {
        let same_proc = self.is_current_process();
        let pending = self.pending_free.swap(0, Ordering::AcqRel);
        if same_proc && pending != 0 {
            let mut cmds = [0_u8; 12];
            cmds[0..4].copy_from_slice(&BC_FREE_BUFFER.to_le_bytes());
            cmds[4..12].copy_from_slice(&pending.to_le_bytes());
            self.write_commands(&cmds);
        }
        sys_close(self.diag_pipe[0]);
        sys_close(self.diag_pipe[1]);
        if same_proc {
            // Binder mmap sets VM_DONTCOPY; only unmap in the process that created the mapping.
            sys_munmap(self.map_addr, self.map_len);
        }
        sys_close(self.devnull_fd);
        sys_close(self.fd);
    }
}

struct CachedSession {
    client: RawBinderClient,
    activity: Option<ServiceHandle>,
    clipboard: Option<ServiceHandle>,
    power: Option<ServiceHandle>,
    audio: Option<ServiceHandle>,
    display: Option<ServiceHandle>,
    vibrator_manager: Option<ServiceHandle>,
}

impl CachedSession {
    fn open() -> Result<Self, BinderError> {
        Ok(Self {
            client: RawBinderClient::open()?,
            activity: None,
            clipboard: None,
            power: None,
            audio: None,
            display: None,
            vibrator_manager: None,
        })
    }

    fn activity(&mut self) -> Result<ServiceHandle, BinderError> {
        if let Some(h) = self.activity {
            return Ok(h);
        }
        let h = self.client.check_service("activity")?;
        self.activity = Some(h);
        Ok(h)
    }

    fn clipboard(&mut self) -> Result<ServiceHandle, BinderError> {
        if let Some(h) = self.clipboard {
            return Ok(h);
        }
        let h = self.client.check_service("clipboard")?;
        self.clipboard = Some(h);
        Ok(h)
    }

    fn power(&mut self) -> Result<ServiceHandle, BinderError> {
        if let Some(h) = self.power {
            return Ok(h);
        }
        let h = self.client.check_service("power")?;
        self.power = Some(h);
        Ok(h)
    }

    fn audio(&mut self) -> Result<ServiceHandle, BinderError> {
        if let Some(h) = self.audio {
            return Ok(h);
        }
        let h = self.client.check_service("audio")?;
        self.audio = Some(h);
        Ok(h)
    }

    fn display(&mut self) -> Result<ServiceHandle, BinderError> {
        if let Some(h) = self.display {
            return Ok(h);
        }
        let h = self.client.check_service("display")?;
        self.display = Some(h);
        Ok(h)
    }

    fn vibrator_manager(&mut self) -> Result<ServiceHandle, BinderError> {
        if let Some(h) = self.vibrator_manager {
            return Ok(h);
        }
        let h = self.client.check_service("vibrator_manager")?;
        self.vibrator_manager = Some(h);
        Ok(h)
    }
}

impl Drop for CachedSession {
    fn drop(&mut self) {
        if !self.client.is_current_process() {
            self.activity = None;
            self.clipboard = None;
            self.power = None;
            self.audio = None;
            self.display = None;
            self.vibrator_manager = None;
            return;
        }
        if let Some(h) = self.activity.take() {
            self.client.release_handle(h);
        }
        if let Some(h) = self.clipboard.take() {
            self.client.release_handle(h);
        }
        if let Some(h) = self.power.take() {
            self.client.release_handle(h);
        }
        if let Some(h) = self.audio.take() {
            self.client.release_handle(h);
        }
        if let Some(h) = self.display.take() {
            self.client.release_handle(h);
        }
        if let Some(h) = self.vibrator_manager.take() {
            self.client.release_handle(h);
        }
    }
}

static GLOBAL_SESSION: OnceLock<Mutex<Option<CachedSession>>> = OnceLock::new();

fn with_session<T, F>(mut op: F) -> Result<T, BinderError>
where
    F: FnMut(&mut CachedSession) -> Result<T, BinderError>,
{
    let mutex = GLOBAL_SESSION.get_or_init(|| Mutex::new(None));
    let mut guard = mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if guard
        .as_ref()
        .is_some_and(|session| !session.client.is_current_process())
    {
        *guard = None;
    }

    if guard.is_none() {
        *guard = Some(CachedSession::open()?);
    }

    let first_try = match guard.as_mut() {
        Some(session) => op(session),
        None => return Err(BinderError::Unavailable("binder cache empty".to_owned())),
    };

    match first_try {
        Ok(val) => Ok(val),
        Err(BinderError::Unavailable(_)) => {
            *guard = None;
            let mut fresh = CachedSession::open()?;
            let retry = op(&mut fresh);
            if retry.is_ok() {
                *guard = Some(fresh);
            }
            retry
        }
        Err(err) => Err(err),
    }
}

fn wake_lock_token() -> u64 {
    u64::try_from((&raw const WAKE_LOCK_TOKEN_ANCHOR).addr()).unwrap_or(1)
}

fn vibrator_token() -> u64 {
    u64::try_from((&raw const VIBRATOR_TOKEN_ANCHOR).addr()).unwrap_or(2)
}

pub fn shell_activity_native(args: &[&str]) -> Result<(), BinderError> {
    with_session(|session| {
        let handle = session.activity()?;
        session.client.shell_command_strs(handle, args)
    })
}

pub fn clipboard_get_native(package: &str, user_id: i32) -> Result<Option<String>, BinderError> {
    with_session(|session| {
        let handle = session.clipboard()?;
        session
            .client
            .get_primary_clip_text(handle, package, user_id)
    })
}

pub fn clipboard_set_native(text: &str, package: &str, user_id: i32) -> Result<(), BinderError> {
    with_session(|session| {
        let handle = session.clipboard()?;
        session
            .client
            .set_primary_clip_text(handle, text, package, user_id)
    })
}

pub fn wake_lock_acquire_native(tag: &str, package: &str) -> Result<(), BinderError> {
    let token = wake_lock_token();
    with_session(|session| {
        let handle = session.power()?;
        session
            .client
            .acquire_wake_lock(handle, token, tag, package)
    })
}

pub fn wake_lock_release_native() -> Result<(), BinderError> {
    let token = wake_lock_token();
    with_session(|session| {
        let handle = session.power()?;
        session.client.release_wake_lock(handle, token)
    })
}

pub fn audio_get_stream_volume_native(stream: i32) -> Result<i32, BinderError> {
    with_session(|session| {
        let handle = session.audio()?;
        session.client.audio_get_stream_volume(handle, stream)
    })
}

pub fn audio_get_stream_min_volume_native(stream: i32) -> Result<i32, BinderError> {
    with_session(|session| {
        let handle = session.audio()?;
        session.client.audio_get_stream_min_volume(handle, stream)
    })
}

pub fn audio_get_stream_max_volume_native(stream: i32) -> Result<i32, BinderError> {
    with_session(|session| {
        let handle = session.audio()?;
        session.client.audio_get_stream_max_volume(handle, stream)
    })
}

pub fn audio_is_stream_mute_native(stream: i32) -> Result<bool, BinderError> {
    with_session(|session| {
        let handle = session.audio()?;
        session.client.audio_is_stream_mute(handle, stream)
    })
}

pub fn audio_get_ringer_mode_native() -> Result<i32, BinderError> {
    with_session(|session| {
        let handle = session.audio()?;
        session.client.audio_get_ringer_mode(handle)
    })
}

pub fn audio_set_stream_volume_native(
    stream: i32,
    index: i32,
    flags: i32,
    package: &str,
) -> Result<(), BinderError> {
    with_session(|session| {
        let handle = session.audio()?;
        session
            .client
            .audio_set_stream_volume(handle, stream, index, flags, package)
    })
}

pub fn display_get_ids_native(include_disabled: bool) -> Result<Vec<i32>, BinderError> {
    with_session(|session| {
        let handle = session.display()?;
        session.client.display_get_ids(handle, include_disabled)
    })
}

pub fn display_get_stable_size_native() -> Result<Option<(i32, i32)>, BinderError> {
    with_session(|session| {
        let handle = session.display()?;
        session.client.display_get_stable_size(handle)
    })
}

pub fn display_get_brightness_native(display_id: i32) -> Result<f32, BinderError> {
    with_session(|session| {
        let handle = session.display()?;
        session.client.display_get_brightness(handle, display_id)
    })
}

pub fn display_set_brightness_native(display_id: i32, brightness: f32) -> Result<(), BinderError> {
    with_session(|session| {
        let handle = session.display()?;
        session
            .client
            .display_set_brightness(handle, display_id, brightness)
    })
}

pub fn vibrator_get_ids_native() -> Result<Vec<i32>, BinderError> {
    with_session(|session| {
        let handle = session.vibrator_manager()?;
        session.client.vibrator_get_ids(handle)
    })
}

pub fn vibrator_get_capabilities_native() -> Result<i32, BinderError> {
    with_session(|session| {
        let handle = session.vibrator_manager()?;
        session.client.vibrator_get_capabilities(handle)
    })
}

pub fn vibrator_is_vibrating_native(vibrator_id: i32) -> Result<bool, BinderError> {
    with_session(|session| {
        let handle = session.vibrator_manager()?;
        session.client.vibrator_is_vibrating(handle, vibrator_id)
    })
}

pub fn vibrator_vibrate_oneshot_native(
    duration_ms: i32,
    amplitude: Option<u8>,
    force: bool,
    package: &str,
) -> Result<(), BinderError> {
    let token = vibrator_token();
    with_session(|session| {
        let handle = session.vibrator_manager()?;
        session.client.vibrator_vibrate_oneshot(
            handle,
            duration_ms,
            amplitude,
            force,
            package,
            token,
        )
    })
}

pub fn vibrator_cancel_native(usage_filter: i32) -> Result<(), BinderError> {
    let token = vibrator_token();
    with_session(|session| {
        let handle = session.vibrator_manager()?;
        session.client.vibrator_cancel(handle, usage_filter, token)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        O_CLOEXEC, O_NONBLOCK, O_RDWR, fill_random_native, sys_close, sys_getpid, sys_getuid,
        sys_openat, sys_pipe2, sys_read,
    };

    #[test]
    fn raw_getpid_and_getuid_return_valid_ids() {
        let expected = i32::try_from(std::process::id()).expect("pid fits i32");
        assert_eq!(sys_getpid(), expected);
        assert!(sys_getuid() >= 0);
    }

    #[test]
    fn raw_openat_pipe2_read_close_syscalls_work() {
        let devnull = sys_openat(b"/dev/null\0", O_RDWR | O_CLOEXEC).expect("open /dev/null");
        assert!(devnull >= 0);
        let mut scratch = [0_u8; 8];
        assert_eq!(sys_read(devnull, &mut scratch), Ok(0));
        sys_close(devnull);

        let fds = sys_pipe2(O_CLOEXEC | O_NONBLOCK).expect("pipe2");
        assert!(fds[0] >= 0 && fds[1] >= 0);
        // Empty non-blocking pipe returns EAGAIN (11).
        assert_eq!(sys_read(fds[0], &mut scratch), Err(11));
        sys_close(fds[0]);
        sys_close(fds[1]);
    }

    #[test]
    fn raw_getrandom_fills_buffer() {
        let mut buf = [0_u8; 32];
        fill_random_native(&mut buf).expect("getrandom");
        assert!(buf.iter().any(|&b| b != 0));
    }
}
