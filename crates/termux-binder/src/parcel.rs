//! Safe Android Binder parcel wire-format encoder, decoder, and shell output classifier.

pub const SM_CHECK_SERVICE_TX: u32 = 3;
pub const PING_TX: u32 = 0x5F50_4E47;
pub const INTERFACE_TX: u32 = 0x5F4E_5446;
pub const SHELL_COMMAND_TX: u32 = 0x5F43_4D44;
pub const SYS_PARCEL_HEADER: u32 = 0x5359_5354;

pub const CLIPBOARD_IFACE: &str = "android.content.IClipboard";
pub const CLIPBOARD_SET_PRIMARY_CLIP_TX: u32 = 1;
pub const CLIPBOARD_CLEAR_PRIMARY_CLIP_TX: u32 = 3;
pub const CLIPBOARD_GET_PRIMARY_CLIP_TX: u32 = 4;
pub const CLIPBOARD_HAS_CLIPBOARD_TEXT_TX: u32 = 9;

pub const POWER_IFACE: &str = "android.os.IPowerManager";
pub const POWER_ACQUIRE_WAKE_LOCK_TX: u32 = 1;
pub const POWER_RELEASE_WAKE_LOCK_TX: u32 = 3;
pub const PARTIAL_WAKE_LOCK: i32 = 1;

pub const BINDER_TYPE_BINDER: u32 = 0x7362_2A85;
pub const BINDER_TYPE_HANDLE: u32 = 0x7368_2A85;
pub const BINDER_TYPE_FD: u32 = 0x6664_2A85;

pub const FLAT_BINDER_FLAG_ACCEPTS_FDS: u32 = 0x0100;
pub const TF_ACCEPT_FDS: u32 = 0x0010;
pub const BINDER_STABILITY_SYSTEM: i32 = 0x0C;

const FLAT_OBJECT_SIZE: usize = 24;
const MAX_INLINE_OFFSETS: usize = 8;
const INLINE_DATA_CAP: usize = 512;
const BUNDLE_MAGIC: u32 = 0x4C44_4E42; // 'BNDL'

/// Compact Android Binder parcel buffer with 512-byte inline stack storage
/// (zero heap allocations on the common IPC hot path) and inline object offset tracking.
#[derive(Debug, Clone)]
pub struct ParcelBuf {
    inline: [u8; INLINE_DATA_CAP],
    inline_len: usize,
    heap: Option<Vec<u8>>,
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
    pub const fn new() -> Self {
        Self {
            inline: [0_u8; INLINE_DATA_CAP],
            inline_len: 0,
            heap: None,
            offsets: [0_u64; MAX_INLINE_OFFSETS],
            offsets_len: 0,
        }
    }

    #[must_use]
    pub fn data(&self) -> &[u8] {
        match &self.heap {
            Some(vec) => vec.as_slice(),
            None => &self.inline[..self.inline_len],
        }
    }

    #[must_use]
    pub fn offsets(&self) -> &[u64] {
        &self.offsets[..self.offsets_len]
    }

    fn len(&self) -> usize {
        match &self.heap {
            Some(vec) => vec.len(),
            None => self.inline_len,
        }
    }

    fn spill_to_heap(&mut self, additional: usize) -> &mut Vec<u8> {
        if self.heap.is_none() {
            let mut vec = Vec::with_capacity(self.inline_len.saturating_add(additional).max(1024));
            vec.extend_from_slice(&self.inline[..self.inline_len]);
            self.heap = Some(vec);
        }
        self.heap.as_mut().expect("heap initialized")
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if let Some(vec) = &mut self.heap {
            vec.extend_from_slice(bytes);
            return;
        }
        let end = self.inline_len.saturating_add(bytes.len());
        if end <= INLINE_DATA_CAP {
            self.inline[self.inline_len..end].copy_from_slice(bytes);
            self.inline_len = end;
        } else {
            self.spill_to_heap(bytes.len()).extend_from_slice(bytes);
        }
    }

    fn push_byte(&mut self, byte: u8) {
        if let Some(vec) = &mut self.heap {
            vec.push(byte);
            return;
        }
        if self.inline_len < INLINE_DATA_CAP {
            self.inline[self.inline_len] = byte;
            self.inline_len += 1;
        } else {
            self.spill_to_heap(1).push(byte);
        }
    }

    pub fn write_u32(&mut self, value: u32) {
        self.push_bytes(&value.to_le_bytes());
    }

    pub fn write_i32(&mut self, value: i32) {
        self.push_bytes(&value.to_le_bytes());
    }

    pub fn write_i64(&mut self, value: i64) {
        self.push_bytes(&value.to_le_bytes());
    }

    pub fn write_null_string(&mut self) {
        self.write_i32(-1);
    }

    /// Encodes a NUL-terminated `UTF-8` `String8` padded to a 4-byte boundary.
    ///
    /// # Errors
    /// Returns an error if the byte length overflows `i32::MAX`.
    pub fn write_string8(&mut self, value: &str) -> Result<(), &'static str> {
        let bytes = value.as_bytes();
        let len_i32 = i32::try_from(bytes.len()).map_err(|_| "UTF-8 string too long")?;
        self.write_i32(len_i32);
        self.push_bytes(bytes);
        self.push_byte(0);
        while (self.len() & 3) != 0 {
            self.push_byte(0);
        }
        Ok(())
    }

    /// Encodes a NUL-terminated `UTF-16LE` `String16` padded to a 4-byte boundary.
    ///
    /// Uses a single-pass fast path for ASCII strings (nearly all Android intents/flags).
    ///
    /// # Errors
    /// Returns an error if the UTF-16 unit count overflows `i32::MAX`.
    pub fn write_string16(&mut self, value: &str) -> Result<(), &'static str> {
        if value.is_ascii() {
            let len_i32 = i32::try_from(value.len()).map_err(|_| "UTF-16 string too long")?;
            self.write_i32(len_i32);
            let needed = (value.len() + 1) * 2 + 3;
            if self.heap.is_none() && self.inline_len.saturating_add(needed) <= INLINE_DATA_CAP {
                for &b in value.as_bytes() {
                    self.inline[self.inline_len] = b;
                    self.inline[self.inline_len + 1] = 0;
                    self.inline_len += 2;
                }
                self.inline[self.inline_len] = 0;
                self.inline[self.inline_len + 1] = 0;
                self.inline_len += 2;
                while (self.inline_len & 3) != 0 {
                    self.inline[self.inline_len] = 0;
                    self.inline_len += 1;
                }
                return Ok(());
            }
            let vec = self.spill_to_heap(needed);
            vec.reserve(needed);
            for &b in value.as_bytes() {
                vec.push(b);
                vec.push(0);
            }
            vec.extend_from_slice(&[0, 0]);
            while (vec.len() & 3) != 0 {
                vec.push(0);
            }
            return Ok(());
        }

        let unit_count = value.encode_utf16().count();
        let len_i32 = i32::try_from(unit_count).map_err(|_| "UTF-16 string too long")?;
        self.write_i32(len_i32);
        for unit in value.encode_utf16() {
            self.push_bytes(&unit.to_le_bytes());
        }
        self.push_bytes(&[0, 0]);
        while (self.len() & 3) != 0 {
            self.push_byte(0);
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
        let off = u64::try_from(self.len()).map_err(|_| "parcel data size overflow")?;
        self.offsets[self.offsets_len] = off;
        self.offsets_len += 1;
        self.write_u32(BINDER_TYPE_FD);
        self.write_u32(0x7F | FLAT_BINDER_FLAG_ACCEPTS_FDS);
        self.push_bytes(&u64::from(fd_u32).to_le_bytes());
        self.push_bytes(&0_u64.to_le_bytes());
        Ok(())
    }

    /// Appends a live local `flat_binder_object` (`BINDER_TYPE_BINDER`) with explicit stability
    /// level (e.g., [`BINDER_STABILITY_SYSTEM`]) and records its parcel offset.
    ///
    /// # Errors
    /// Returns an error if `token` is zero or the inline offset table is full.
    pub fn write_local_binder(&mut self, token: u64, stability: i32) -> Result<(), &'static str> {
        if token == 0 {
            return Err("local binder token must be non-zero");
        }
        if self.offsets_len >= self.offsets.len() {
            return Err("parcel object offset capacity exceeded");
        }
        let off = u64::try_from(self.len()).map_err(|_| "parcel data size overflow")?;
        self.offsets[self.offsets_len] = off;
        self.offsets_len += 1;
        self.write_u32(BINDER_TYPE_BINDER);
        self.write_u32(0x7F | FLAT_BINDER_FLAG_ACCEPTS_FDS);
        self.push_bytes(&token.to_le_bytes());
        self.push_bytes(&token.to_le_bytes());
        self.write_i32(stability);
        Ok(())
    }

    /// Appends a null `flat_binder_object` with trailing `UNDECLARED` stability word.
    pub fn write_null_binder(&mut self) {
        self.write_u32(BINDER_TYPE_BINDER);
        self.write_u32(0);
        self.push_bytes(&0_u64.to_le_bytes());
        self.push_bytes(&0_u64.to_le_bytes());
        self.write_i32(0);
    }
}

/// Safe bounds-checked reader for Android Binder reply parcels.
struct ParcelReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ParcelReader<'a> {
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], &'static str> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or("parcel read offset overflow")?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or("truncated binder reply parcel")?;
        self.pos = end;
        Ok(slice)
    }

    fn read_i32(&mut self) -> Result<i32, &'static str> {
        let b = self.read_bytes(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u32(&mut self) -> Result<u32, &'static str> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_i64(&mut self) -> Result<i64, &'static str> {
        let b = self.read_bytes(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_string8(&mut self) -> Result<Option<&'a str>, &'static str> {
        let raw_len = self.read_i32()?;
        if raw_len == -1 {
            return Ok(None);
        }
        let byte_len = usize::try_from(raw_len).map_err(|_| "negative String8 length")?;
        let padded = byte_len
            .checked_add(1)
            .and_then(|n| n.checked_add(3))
            .map(|n| n & !3)
            .ok_or("String8 length overflow")?;
        let raw = self.read_bytes(padded)?;
        let text = std::str::from_utf8(&raw[..byte_len]).map_err(|_| "non-UTF-8 String8")?;
        Ok(Some(text))
    }

    fn skip_string16(&mut self) -> Result<(), &'static str> {
        let raw_len = self.read_i32()?;
        if raw_len == -1 {
            return Ok(());
        }
        let units = usize::try_from(raw_len).map_err(|_| "negative String16 length")?;
        let padded = units
            .checked_add(1)
            .and_then(|n| n.checked_mul(2))
            .and_then(|n| n.checked_add(3))
            .map(|n| n & !3)
            .ok_or("String16 length overflow")?;
        let _ = self.read_bytes(padded)?;
        Ok(())
    }

    fn skip_bundle(&mut self) -> Result<(), &'static str> {
        let raw_len = self.read_i32()?;
        if raw_len == -1 || raw_len == 0 {
            return Ok(());
        }
        if raw_len < 0 {
            return Err("invalid BaseBundle length");
        }
        let magic = self.read_u32()?;
        if magic != BUNDLE_MAGIC {
            return Err("unexpected BaseBundle magic");
        }
        let payload_len = usize::try_from(raw_len).map_err(|_| "bundle len overflow")?;
        let _ = self.read_bytes(payload_len)?;
        // Android 17 BaseBundle::writeToParcelInner appends a 4-byte boolean after non-empty payloads.
        let trailing_flag = self.read_i32()?;
        if trailing_flag != 0 && trailing_flag != 1 {
            return Err("unexpected BaseBundle trailing flag");
        }
        Ok(())
    }
}

/// Builds an `IClipboard::getPrimaryClip(pkg, null, userId, 0)` request parcel.
///
/// # Errors
/// Returns an error if `package` cannot be encoded as `String16`.
pub fn build_get_primary_clip_parcel(
    package: &str,
    user_id: i32,
) -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(CLIPBOARD_IFACE)?;
    p.write_string16(package)?;
    p.write_null_string();
    p.write_i32(user_id);
    p.write_i32(0); // deviceId = Context.DEVICE_ID_DEFAULT
    Ok(p)
}

/// Builds an `IClipboard::setPrimaryClip(ClipData, pkg, null, userId, 0)` request parcel
/// matching Android 17's `ClipDescription` + `ClipData` wire layout.
///
/// # Errors
/// Returns an error if `text` or `package` exceeds parcel string limits.
pub fn build_set_primary_clip_parcel(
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
    // ClipData.Item[0]
    p.write_i32(1); // mText CharSequence kind = String8
    p.write_string8(text)?;
    p.write_null_string(); // mHtmlText = null
    p.write_i32(0); // mIntent = null
    p.write_i32(0); // mIntentSender = null
    p.write_i32(0); // mUri = null
    p.write_i32(0); // mTextLinks = null
    p.write_i32(0); // mTokenVerificationEnabled = false
    p.write_i32(-10_000); // mCallingUserId = USER_NULL
    p.write_null_string(); // mCallingPackageName = null
    // Trailing IClipboard::setPrimaryClip parameters
    p.write_string16(package)?;
    p.write_null_string(); // attributionTag = null
    p.write_i32(user_id);
    p.write_i32(0); // deviceId = DEVICE_ID_DEFAULT
    Ok(p)
}

/// Decodes the plain-text payload of `Item[0]` from an `IClipboard::getPrimaryClip` reply parcel.
///
/// Fails closed with `Err(...)` on non-zero Binder exception codes, non-text/styled `CharSequence`
/// kinds, bitmap icons, or unsupported classification tails so callers can transparently fall back.
///
/// # Errors
/// Returns an error if the reply indicates a remote exception or an unsupported `ClipData` layout.
pub fn decode_clip_data_text(buf: &[u8]) -> Result<Option<String>, &'static str> {
    let mut r = ParcelReader::new(buf);
    let exc = r.read_i32()?;
    if exc != 0 {
        return Err("IClipboard returned remote exception");
    }
    let present = r.read_i32()?;
    if present == 0 {
        return Ok(None);
    }
    if present != 1 {
        return Err("unexpected ClipData presence flag");
    }
    // ClipDescription.mLabel (CharSequence)
    let label_kind = r.read_i32()?;
    if label_kind != 1 {
        return Err("unsupported ClipDescription label CharSequence kind");
    }
    let _ = r.read_string8()?;
    // ClipDescription.mMimeTypes (String16[])
    let mime_count = r.read_i32()?;
    if !(-1..=1024).contains(&mime_count) {
        return Err("invalid ClipDescription MIME count");
    }
    for _ in 0..mime_count.max(0) {
        r.skip_string16()?;
    }
    // ClipDescription.mExtras (PersistableBundle)
    r.skip_bundle()?;
    let _timestamp = r.read_i64()?;
    let _is_styled = r.read_i32()?;
    let classification_status = r.read_i32()?;
    if !(1..=3).contains(&classification_status) {
        return Err("unsupported ClipDescription classification status");
    }
    // ClipDescription.mEntityConfidence (Bundle)
    r.skip_bundle()?;
    // ClipData.mIcon, mItems.size()
    let has_icon = r.read_i32()?;
    if has_icon != 0 {
        return Err("ClipData contains bitmap icon");
    }
    let item_count = r.read_i32()?;
    if item_count <= 0 {
        return Ok(None);
    }
    // ClipData.Item[0].mText (CharSequence)
    let text_kind = r.read_i32()?;
    if text_kind != 1 {
        return Err("unsupported ClipData item CharSequence kind");
    }
    match r.read_string8()? {
        Some(text) => Ok(Some(text.to_owned())),
        None => Err("ClipData item has null mText"),
    }
}

/// Builds an `IPowerManager::acquireWakeLock(...)` request parcel for a `PARTIAL_WAKE_LOCK`.
///
/// # Errors
/// Returns an error if `token` is zero or `tag`/`package` fail to encode.
pub fn build_acquire_wake_lock_parcel(
    token: u64,
    tag: &str,
    package: &str,
) -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(POWER_IFACE)?;
    p.write_local_binder(token, BINDER_STABILITY_SYSTEM)?;
    p.write_i32(PARTIAL_WAKE_LOCK);
    p.write_string16(tag)?;
    p.write_string16(package)?;
    p.write_i32(0); // WorkSource = null
    p.write_null_string(); // historyTag = null
    p.write_i32(-1); // displayId = INVALID_DISPLAY
    p.write_null_binder(); // IWakeLockCallback = null
    Ok(p)
}

/// Builds an `IPowerManager::releaseWakeLock(token, 0)` request parcel.
///
/// # Errors
/// Returns an error if `token` is zero.
pub fn build_release_wake_lock_parcel(token: u64) -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(POWER_IFACE)?;
    p.write_local_binder(token, BINDER_STABILITY_SYSTEM)?;
    p.write_i32(0); // flags = 0
    Ok(p)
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
        BINDER_TYPE_BINDER, BINDER_TYPE_FD, BINDER_TYPE_HANDLE, BUNDLE_MAGIC, ParcelBuf,
        SYS_PARCEL_HEADER, build_acquire_wake_lock_parcel, build_release_wake_lock_parcel,
        build_set_primary_clip_parcel, classify_shell_output, decode_clip_data_text,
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
        assert!(p.heap.is_none());
    }

    #[test]
    fn string16_roundtrips_cleanly_including_utf8_and_heap_spill() {
        let mut p = ParcelBuf::new();
        p.write_string16("android.os.IPowerManager")
            .expect("write_string16 ascii");
        assert_eq!(
            decode_string16(p.data()).as_deref(),
            Ok("android.os.IPowerManager")
        );

        let mut u = ParcelBuf::new();
        u.write_string16("hello 🔥 мир")
            .expect("write_string16 utf8");
        assert_eq!(decode_string16(u.data()).as_deref(), Ok("hello 🔥 мир"));

        let long = "a".repeat(400);
        let mut big = ParcelBuf::new();
        big.write_string16(&long).expect("write_string16 spill");
        assert!(big.heap.is_some());
        assert_eq!(decode_string16(big.data()).as_deref(), Ok(long.as_str()));
    }

    #[test]
    fn clip_data_decoder_handles_empty_plain_utf8_and_extras_bundle() {
        // Empty clipboard (exc=0, present=0)
        let mut empty = ParcelBuf::new();
        empty.write_i32(0);
        empty.write_i32(0);
        assert_eq!(decode_clip_data_text(empty.data()), Ok(None));

        // Synthetic reply with BOTH non-empty PersistableBundle mExtras AND non-empty
        // TextClassifier mEntityConfidence Bundle (Android 17 trailing BaseBundle boolean)
        let mut rep = ParcelBuf::new();
        rep.write_i32(0); // NoException
        rep.write_i32(1); // ClipData present
        rep.write_i32(1); // label kind = String8
        rep.write_string8("label").expect("label");
        rep.write_i32(1); // 1 mime type
        rep.write_string16("text/plain").expect("mime");
        rep.write_i32(8); // mExtras payload len = 8 bytes
        rep.write_u32(BUNDLE_MAGIC);
        rep.write_i64(0x1122_3344_5566_7788);
        rep.write_i32(0); // BaseBundle trailing flag
        rep.write_i64(1_700_000_000_000); // timestamp
        rep.write_i32(0); // isStyledText
        rep.write_i32(3); // classificationStatus = CLASSIFICATION_COMPLETE
        rep.write_i32(8); // mEntityConfidence payload len = 8 bytes
        rep.write_u32(BUNDLE_MAGIC);
        rep.write_i64(0x3F80_0000_0000_0001);
        rep.write_i32(0); // BaseBundle trailing flag
        rep.write_i32(0); // mIcon = null
        rep.write_i32(1); // mItems.size() = 1
        rep.write_i32(1); // mText kind = String8
        rep.write_string8("direct-clip 🔥\nline2").expect("text");
        assert_eq!(
            decode_clip_data_text(rep.data()),
            Ok(Some("direct-clip 🔥\nline2".to_owned()))
        );

        // Remote exception fails closed
        let mut exc = ParcelBuf::new();
        exc.write_i32(-1);
        assert!(decode_clip_data_text(exc.data()).is_err());

        // Set parcel builds cleanly on stack for normal payloads
        let set_p = build_set_primary_clip_parcel("ABC", "com.termux", 0).expect("set parcel");
        assert!(set_p.heap.is_none());
    }

    #[test]
    fn wake_lock_parcels_track_local_binder_offset() {
        let acq = build_acquire_wake_lock_parcel(0x1234, "termux:wake", "com.termux")
            .expect("acquire parcel");
        assert_eq!(acq.offsets().len(), 1);
        let off = usize::try_from(acq.offsets()[0]).expect("offset");
        let obj_type = u32::from_le_bytes([
            acq.data()[off],
            acq.data()[off + 1],
            acq.data()[off + 2],
            acq.data()[off + 3],
        ]);
        assert_eq!(obj_type, BINDER_TYPE_BINDER);

        let rel = build_release_wake_lock_parcel(0x1234).expect("release parcel");
        assert_eq!(rel.offsets().len(), 1);
        assert!(build_release_wake_lock_parcel(0).is_err());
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
