//! Bounded length-prefixed binary/text RPC framing (`0` external crates, `0` unbounded allocations).
//!
//! Wire layout (little-endian):
//! - `0..4`: `u32` body length (`8..=max_frame_bytes`)
//! - `4`: `u8` protocol version (`PROTO_VERSION = 1`)
//! - `5`: `u8` frame kind (`1` = `Request`, `2` = `ResponseOk`, `3` = `ResponseErr`)
//! - `6..10`: `u32` request correlation ID
//! - `10..12`: `u16` op code (requests) or status code (responses)
//! - `12..`: raw payload bytes (`0..=(max_frame_bytes - 8)`)

use std::error::Error;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};

/// Wire protocol version.
pub const PROTO_VERSION: u8 = 1;

/// Fixed inner header size inside the length-prefixed frame body (`ver + kind + req_id + code`).
pub const INNER_HEADER_LEN: usize = 8;

/// Hard maximum frame body size (512 KiB, matching Android Binder clipboard safe ceiling).
pub const MAX_FRAME_BYTES: usize = 512 * 1024;

/// Maximum payload size carried inside a single frame (`MAX_FRAME_BYTES - INNER_HEADER_LEN`).
pub const MAX_PAYLOAD_BYTES: usize = MAX_FRAME_BYTES - INNER_HEADER_LEN;

/// Frame direction/result discriminant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Request = 1,
    ResponseOk = 2,
    ResponseErr = 3,
}

impl FrameKind {
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Request),
            2 => Some(Self::ResponseOk),
            3 => Some(Self::ResponseErr),
            _ => None,
        }
    }
}

/// RPC operation codes (extensible for Phase-2 direct-AIDL operations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum OpCode {
    Ping = 1,
    Doctor = 2,
    ClipboardGet = 3,
    ClipboardSet = 4,
    WakeLease = 5,
    Shutdown = 6,
}

impl OpCode {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Ping),
            2 => Some(Self::Doctor),
            3 => Some(Self::ClipboardGet),
            4 => Some(Self::ClipboardSet),
            5 => Some(Self::WakeLease),
            6 => Some(Self::Shutdown),
            _ => None,
        }
    }

    #[must_use]
    pub fn parse_name(name: &str) -> Option<Self> {
        match name {
            "ping" => Some(Self::Ping),
            "doctor" => Some(Self::Doctor),
            "clipboard-get" => Some(Self::ClipboardGet),
            "clipboard-set" => Some(Self::ClipboardSet),
            "wake-lease" => Some(Self::WakeLease),
            "stop" | "shutdown" => Some(Self::Shutdown),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ping => "ping",
            Self::Doctor => "doctor",
            Self::ClipboardGet => "clipboard-get",
            Self::ClipboardSet => "clipboard-set",
            Self::WakeLease => "wake-lease",
            Self::Shutdown => "shutdown",
        }
    }
}

/// Deterministic response status codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum StatusCode {
    Ok = 0,
    BadRequest = 1,
    UnsupportedOp = 2,
    FrameTooLarge = 3,
    BackendUnavailable = 4,
    BackendError = 5,
    ProtocolError = 6,
}

impl StatusCode {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            0 => Some(Self::Ok),
            1 => Some(Self::BadRequest),
            2 => Some(Self::UnsupportedOp),
            3 => Some(Self::FrameTooLarge),
            4 => Some(Self::BackendUnavailable),
            5 => Some(Self::BackendError),
            6 => Some(Self::ProtocolError),
            _ => None,
        }
    }
}

/// Decoded RPC frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub req_id: u32,
    pub code: u16,
    pub payload: Vec<u8>,
}

impl Frame {
    #[must_use]
    pub fn request(req_id: u32, op: OpCode, payload: Vec<u8>) -> Self {
        Self {
            kind: FrameKind::Request,
            req_id,
            code: op as u16,
            payload,
        }
    }

    #[must_use]
    pub fn ok(req_id: u32, payload: Vec<u8>) -> Self {
        Self {
            kind: FrameKind::ResponseOk,
            req_id,
            code: StatusCode::Ok as u16,
            payload,
        }
    }

    #[must_use]
    pub fn err(req_id: u32, status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            kind: FrameKind::ResponseErr,
            req_id,
            code: status as u16,
            payload: message.into().into_bytes(),
        }
    }
}

/// Framing decode/encode errors.
#[derive(Debug)]
pub enum FrameError {
    TooLarge { len: usize, max: usize },
    UnexpectedEof,
    Malformed(&'static str),
    Io(io::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { len, max } => {
                write!(f, "frame length {len} exceeds hard limit {max}")
            }
            Self::UnexpectedEof => write!(f, "unexpected EOF while reading frame"),
            Self::Malformed(msg) => write!(f, "malformed frame: {msg}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl Error for FrameError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for FrameError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Writes a bounded frame to `writer` and flushes.
///
/// # Errors
/// Returns [`FrameError::TooLarge`] if the encoded body exceeds `max_frame_bytes`, or an I/O error.
pub fn write_frame_bounded<W: Write>(
    writer: &mut W,
    frame: &Frame,
    max_frame_bytes: usize,
) -> Result<(), FrameError> {
    let body_len =
        INNER_HEADER_LEN
            .checked_add(frame.payload.len())
            .ok_or(FrameError::TooLarge {
                len: usize::MAX,
                max: max_frame_bytes,
            })?;
    if body_len > max_frame_bytes {
        return Err(FrameError::TooLarge {
            len: body_len,
            max: max_frame_bytes,
        });
    }
    let len_u32 = u32::try_from(body_len).map_err(|_| FrameError::TooLarge {
        len: body_len,
        max: max_frame_bytes,
    })?;

    let mut header = [0_u8; 4 + INNER_HEADER_LEN];
    header[0..4].copy_from_slice(&len_u32.to_le_bytes());
    header[4] = PROTO_VERSION;
    header[5] = frame.kind as u8;
    header[6..10].copy_from_slice(&frame.req_id.to_le_bytes());
    header[10..12].copy_from_slice(&frame.code.to_le_bytes());

    write_all_retry(writer, &header)?;
    if !frame.payload.is_empty() {
        write_all_retry(writer, &frame.payload)?;
    }
    writer.flush()?;
    Ok(())
}

/// Writes a frame using the default hard limit [`MAX_FRAME_BYTES`].
///
/// # Errors
/// Returns [`FrameError`] on oversize payload or I/O failure.
pub fn write_frame<W: Write>(writer: &mut W, frame: &Frame) -> Result<(), FrameError> {
    write_frame_bounded(writer, frame, MAX_FRAME_BYTES)
}

/// Reads a single bounded frame from `reader`.
///
/// Returns `Ok(None)` ONLY on a clean EOF at the exact start of a frame boundary.
/// Any truncated header/body, unsupported version, invalid kind, or length outside
/// `INNER_HEADER_LEN..=max_frame_bytes` returns `Err(...)` BEFORE allocating payload memory.
///
/// # Errors
/// Returns [`FrameError`] on malformed header, oversized frame, truncated EOF, or I/O error.
pub fn read_frame_bounded<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<Option<Frame>, FrameError> {
    let mut len_buf = [0_u8; 4];
    let mut read_so_far = 0_usize;
    while read_so_far < 4 {
        match reader.read(&mut len_buf[read_so_far..]) {
            Ok(0) => {
                if read_so_far == 0 {
                    return Ok(None);
                }
                return Err(FrameError::UnexpectedEof);
            }
            Ok(n) => read_so_far += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(FrameError::Io(err)),
        }
    }

    let body_len = u32::from_le_bytes(len_buf) as usize;
    if body_len < INNER_HEADER_LEN {
        return Err(FrameError::Malformed("frame shorter than 8-byte header"));
    }
    if body_len > max_frame_bytes {
        return Err(FrameError::TooLarge {
            len: body_len,
            max: max_frame_bytes,
        });
    }

    let mut inner_hdr = [0_u8; INNER_HEADER_LEN];
    read_exact_retry(reader, &mut inner_hdr)?;

    let version = inner_hdr[0];
    if version != PROTO_VERSION {
        return Err(FrameError::Malformed("unsupported protocol version"));
    }
    let kind = FrameKind::from_u8(inner_hdr[1])
        .ok_or(FrameError::Malformed("unknown frame kind discriminant"))?;
    let req_id = u32::from_le_bytes([inner_hdr[2], inner_hdr[3], inner_hdr[4], inner_hdr[5]]);
    let code = u16::from_le_bytes([inner_hdr[6], inner_hdr[7]]);

    let payload_len = body_len - INNER_HEADER_LEN;
    let mut payload = vec![0_u8; payload_len];
    if payload_len > 0 {
        read_exact_retry(reader, &mut payload)?;
    }

    Ok(Some(Frame {
        kind,
        req_id,
        code,
        payload,
    }))
}

/// Reads a single frame using the default hard limit [`MAX_FRAME_BYTES`].
///
/// # Errors
/// Returns [`FrameError`] on malformed header, oversized frame, truncated EOF, or I/O error.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Option<Frame>, FrameError> {
    read_frame_bounded(reader, MAX_FRAME_BYTES)
}

fn read_exact_retry<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> Result<(), FrameError> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => return Err(FrameError::UnexpectedEof),
            Ok(n) => {
                let tmp = buf;
                buf = &mut tmp[n..];
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(FrameError::Io(err)),
        }
    }
    Ok(())
}

fn write_all_retry<W: Write>(writer: &mut W, mut buf: &[u8]) -> Result<(), FrameError> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => {
                return Err(FrameError::Io(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write whole frame",
                )));
            }
            Ok(n) => buf = &buf[n..],
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(FrameError::Io(err)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Frame, FrameError, FrameKind, MAX_FRAME_BYTES, OpCode, PROTO_VERSION, StatusCode,
        read_frame, read_frame_bounded, write_frame, write_frame_bounded,
    };
    use std::io::Cursor;

    #[test]
    fn roundtrip_request_and_response_frames() {
        let mut wire = Vec::new();
        let req = Frame::request(42, OpCode::ClipboardSet, b"hello \xF0\x9F\xA6\x80".to_vec());
        let resp = Frame::ok(42, b"ok".to_vec());
        let err = Frame::err(99, StatusCode::BadRequest, "invalid arg");

        write_frame(&mut wire, &req).expect("write req");
        write_frame(&mut wire, &resp).expect("write resp");
        write_frame(&mut wire, &err).expect("write err");

        let mut cur = Cursor::new(wire);
        assert_eq!(read_frame(&mut cur).expect("read req"), Some(req));
        assert_eq!(read_frame(&mut cur).expect("read resp"), Some(resp));
        assert_eq!(read_frame(&mut cur).expect("read err"), Some(err));
        assert_eq!(read_frame(&mut cur).expect("clean eof"), None);
    }

    #[test]
    fn rejects_oversized_frame_before_allocating() {
        // Advertise a 2 GiB frame header without any body bytes: must fail immediately with TooLarge.
        let mut raw = Vec::new();
        raw.extend_from_slice(&(2_000_000_000_u32).to_le_bytes());
        let mut cur = Cursor::new(raw);
        let err = read_frame(&mut cur).expect_err("must reject 2 GiB frame");
        assert!(matches!(
            err,
            FrameError::TooLarge {
                len: 2_000_000_000,
                max: MAX_FRAME_BYTES
            }
        ));

        // Write side also enforces bound.
        let big = Frame::request(1, OpCode::ClipboardSet, vec![b'a'; 64]);
        let mut sink = Vec::new();
        assert!(matches!(
            write_frame_bounded(&mut sink, &big, 32),
            Err(FrameError::TooLarge { len: 72, max: 32 })
        ));
    }

    #[test]
    fn rejects_truncated_header_and_body_and_bad_discriminants() {
        // 2-byte partial length prefix -> UnexpectedEof (not clean None).
        let mut cur = Cursor::new(vec![0x08, 0x00]);
        assert!(matches!(
            read_frame(&mut cur),
            Err(FrameError::UnexpectedEof)
        ));

        // Length < INNER_HEADER_LEN -> Malformed.
        let mut cur = Cursor::new((4_u32).to_le_bytes().to_vec());
        assert!(matches!(
            read_frame(&mut cur),
            Err(FrameError::Malformed(_))
        ));

        // Bad protocol version -> Malformed.
        let mut bad_ver = Vec::new();
        bad_ver.extend_from_slice(&8_u32.to_le_bytes());
        bad_ver.extend_from_slice(&[99, FrameKind::Request as u8, 1, 0, 0, 0, 1, 0]);
        assert!(matches!(
            read_frame(&mut Cursor::new(bad_ver)),
            Err(FrameError::Malformed(_))
        ));

        // Bad frame kind -> Malformed.
        let mut bad_kind = Vec::new();
        bad_kind.extend_from_slice(&8_u32.to_le_bytes());
        bad_kind.extend_from_slice(&[PROTO_VERSION, 0x7F, 1, 0, 0, 0, 1, 0]);
        assert!(matches!(
            read_frame(&mut Cursor::new(bad_kind)),
            Err(FrameError::Malformed(_))
        ));

        // Valid header advertising 16 bytes payload, but only 5 bytes follow -> UnexpectedEof.
        let mut trunc = Vec::new();
        trunc.extend_from_slice(&24_u32.to_le_bytes());
        trunc.extend_from_slice(&[PROTO_VERSION, FrameKind::Request as u8, 1, 0, 0, 0, 1, 0]);
        trunc.extend_from_slice(b"short");
        assert!(matches!(
            read_frame_bounded(&mut Cursor::new(trunc), 128),
            Err(FrameError::UnexpectedEof)
        ));
    }
}
