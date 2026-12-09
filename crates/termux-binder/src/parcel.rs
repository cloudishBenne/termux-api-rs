//! Safe Android Binder parcel wire-format encoder, decoder, and shell output classifier.

pub const SM_CHECK_SERVICE_TX: u32 = 3;
pub const PING_TX: u32 = 0x5F50_4E47;
pub const INTERFACE_TX: u32 = 0x5F4E_5446;
pub const SHELL_COMMAND_TX: u32 = 0x5F43_4D44;
pub const SYS_PARCEL_HEADER: u32 = 0x5359_5354;

pub const BINDER_TYPE_BINDER: u32 = 0x7362_2A85;
pub const BINDER_TYPE_HANDLE: u32 = 0x7368_2A85;
pub const BINDER_TYPE_FD: u32 = 0x6664_2A85;

pub const FLAT_BINDER_FLAG_ACCEPTS_FDS: u32 = 0x0100;
pub const TF_ACCEPT_FDS: u32 = 0x0010;

const FLAT_OBJECT_SIZE: usize = 24;
const MAX_INLINE_OFFSETS: usize = 8;

/// Compact Android Binder parcel buffer with inline kernel object offset tracking.
#[derive(Debug, Clone)]
pub struct ParcelBuf {
    data: Vec<u8>,
    offsets: [u64; MAX_INLINE_OFFSETS],
    offsets_len: usize,
}

impl Default for ParcelBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl ParcelBuf {
    #[must_use]
    pub fn new() -> Self {
        Self {
            data: Vec::with_capacity(384),
            offsets: [0_u64; MAX_INLINE_OFFSETS],
            offsets_len: 0,
        }
    }

    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    #[must_use]
    pub fn offsets(&self) -> &[u64] {
        &self.offsets[..self.offsets_len]
    }

    pub fn write_u32(&mut self, value: u32) {
        self.data.extend_from_slice(&value.to_le_bytes());
    }

    pub fn write_i32(&mut self, value: i32) {
        self.data.extend_from_slice(&value.to_le_bytes());
    }

    /// Encodes a NUL-terminated `UTF-16LE` `String16` padded to a 4-byte boundary.
    ///
    /// # Errors
    /// Returns an error if the UTF-16 unit count overflows `i32::MAX`.
    pub fn write_string16(&mut self, value: &str) -> Result<(), &'static str> {
        let unit_count = value.encode_utf16().count();
        let len_i32 = i32::try_from(unit_count).map_err(|_| "UTF-16 string too long")?;
        self.write_i32(len_i32);
        self.data.reserve((unit_count + 1) * 2 + 3);
        for unit in value.encode_utf16() {
            self.data.extend_from_slice(&unit.to_le_bytes());
        }
        self.data.extend_from_slice(&0_u16.to_le_bytes());
        while (self.data.len() & 3) != 0 {
            self.data.push(0);
        }
        Ok(())
    }

    /// Writes the Android `SYST` `Parcel::writeInterfaceToken` header + descriptor.
    ///
    /// # Errors
    /// Returns an error if `interface` exceeds `i32::MAX` UTF-16 code units.
    pub fn write_interface_token(&mut self, interface: &str) -> Result<(), &'static str> {
        self.write_u32(0x8000_0000);
        self.write_i32(-1);
        self.write_u32(SYS_PARCEL_HEADER);
        self.write_string16(interface)
    }

    /// Appends a `binder_fd_object` (`BINDER_TYPE_FD`) and records its parcel offset.
    ///
    /// # Errors
    /// Returns an error if `raw_fd` is negative or the inline offset table is full.
    pub fn write_fd(&mut self, raw_fd: i32) -> Result<(), &'static str> {
        let fd_u32 = u32::try_from(raw_fd).map_err(|_| "negative file descriptor in parcel")?;
        if self.offsets_len >= self.offsets.len() {
            return Err("parcel object offset capacity exceeded");
        }
        let off = u64::try_from(self.data.len()).map_err(|_| "parcel data size overflow")?;
        self.offsets[self.offsets_len] = off;
        self.offsets_len += 1;
        self.write_u32(BINDER_TYPE_FD);
        self.write_u32(0x7F | FLAT_BINDER_FLAG_ACCEPTS_FDS);
        self.data
            .extend_from_slice(&u64::from(fd_u32).to_le_bytes());
        self.data.extend_from_slice(&0_u64.to_le_bytes());
        Ok(())
    }

    /// Appends a null `flat_binder_object` with trailing `UNDECLARED` stability word.
    pub fn write_null_binder(&mut self) {
        self.write_u32(BINDER_TYPE_BINDER);
        self.write_u32(0);
        self.data.extend_from_slice(&0_u64.to_le_bytes());
        self.data.extend_from_slice(&0_u64.to_le_bytes());
        self.write_i32(0);
    }
}

/// Decodes a `UTF-16LE` `String16` from the beginning of a Binder reply parcel.
///
/// # Errors
/// Returns an error if `buf` is truncated or contains a negative length header.
pub fn decode_string16(buf: &[u8]) -> Result<String, &'static str> {
    let len_bytes = buf.get(0..4).ok_or("short String16 header")?;
    let raw_len = i32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]);
    if raw_len < 0 {
        return Err("null String16 in parcel");
    }
    let unit_count = usize::try_from(raw_len).map_err(|_| "negative String16 length")?;
    let byte_len = unit_count
        .checked_mul(2)
        .ok_or("String16 byte length overflow")?;
    let payload = buf
        .get(4..4_usize.saturating_add(byte_len))
        .ok_or("truncated String16 payload")?;
    let mut units = Vec::with_capacity(unit_count);
    for pair in payload.chunks_exact(2) {
        units.push(u16::from_le_bytes([pair[0], pair[1]]));
    }
    Ok(String::from_utf16_lossy(&units))
}

/// Extracts `BINDER_TYPE_HANDLE` descriptors from a Binder reply buffer and offset array.
///
/// # Errors
/// Returns an error if `offsets_bytes` is misaligned or points outside `data`.
pub fn extract_handles(data: &[u8], offsets_bytes: &[u8]) -> Result<Vec<u32>, &'static str> {
    if (offsets_bytes.len() & 7) != 0 {
        return Err("unaligned binder reply offsets buffer");
    }
    let mut handles = Vec::new();
    for chunk in offsets_bytes.chunks_exact(8) {
        let raw_off = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        let off = usize::try_from(raw_off).map_err(|_| "binder object offset overflow")?;
        let obj = data
            .get(off..off.saturating_add(FLAT_OBJECT_SIZE))
            .ok_or("binder object offset out of bounds")?;
        let obj_type = u32::from_le_bytes([obj[0], obj[1], obj[2], obj[3]]);
        if obj_type == BINDER_TYPE_HANDLE {
            let handle = u32::from_le_bytes([obj[8], obj[9], obj[10], obj[11]]);
            handles.push(handle);
        }
    }
    Ok(handles)
}

/// Inspects `ShellCommand` stdout/stderr for fail-closed error prefixes.
///
/// # Errors
/// Returns the trimmed failure message when an error diagnostic is detected.
pub fn classify_shell_output(raw: &[u8]) -> Result<(), String> {
    if raw.is_empty() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(raw);
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("Error:")
            || trimmed.starts_with("Error type ")
            || trimmed.starts_with("Unknown command:")
            || trimmed.starts_with("Unknown option:")
            || trimmed.starts_with("Security exception")
            || trimmed.starts_with("Exception occurred")
            || trimmed.starts_with("Permission Denial:")
            || trimmed.starts_with("Failure [")
            || trimmed.starts_with("java.lang.")
        {
            return Err(text.trim().to_owned());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        BINDER_TYPE_FD, BINDER_TYPE_HANDLE, ParcelBuf, SYS_PARCEL_HEADER, classify_shell_output,
        decode_string16, extract_handles,
    };

    #[test]
    fn interface_token_matches_android17_syst_layout() {
        let mut p = ParcelBuf::new();
        p.write_interface_token("android.os.IServiceManager")
            .expect("interface token");
        let d = p.data();
        assert_eq!(&d[0..4], &0x8000_0000_u32.to_le_bytes());
        assert_eq!(&d[4..8], &(-1_i32).to_le_bytes());
        assert_eq!(&d[8..12], &SYS_PARCEL_HEADER.to_le_bytes());
        assert_eq!(&d[12..16], &26_i32.to_le_bytes());
        assert_eq!(d.len() & 3, 0);
    }

    #[test]
    fn string16_roundtrips_cleanly() {
        let mut p = ParcelBuf::new();
        p.write_string16("android.os.IPowerManager")
            .expect("write_string16");
        assert_eq!(
            decode_string16(p.data()).as_deref(),
            Ok("android.os.IPowerManager")
        );
    }

    #[test]
    fn fd_and_null_binder_offsets_are_tracked_strictly() {
        let mut p = ParcelBuf::new();
        p.write_fd(3).expect("fd 3");
        p.write_fd(4).expect("fd 4");
        p.write_null_binder();
        assert_eq!(p.offsets(), &[0, 24]);
        assert_eq!(
            u32::from_le_bytes([p.data()[0], p.data()[1], p.data()[2], p.data()[3]]),
            BINDER_TYPE_FD
        );
        assert!(p.write_fd(-1).is_err());
    }

    #[test]
    fn extract_handles_parses_flat_binder_objects_safely() {
        let mut reply = vec![0_u8; 4 + 24];
        reply[4..8].copy_from_slice(&BINDER_TYPE_HANDLE.to_le_bytes());
        reply[12..16].copy_from_slice(&7_u32.to_le_bytes());
        let offsets = 4_u64.to_le_bytes();
        let handles = extract_handles(&reply, &offsets).expect("extract");
        assert_eq!(handles, vec![7]);
        assert!(extract_handles(&reply[..10], &offsets).is_err());
    }

    #[test]
    fn shell_output_classifier_catches_silent_android_errors() {
        assert!(classify_shell_output(b"Broadcast completed: result=0\n").is_ok());
        assert!(classify_shell_output(b"Unknown command: bad-subcmd\n").is_err());
        assert!(classify_shell_output(b"Error: Not found; no service started.\n").is_err());
    }
}
