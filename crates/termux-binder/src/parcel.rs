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

pub const AUDIO_IFACE: &str = "android.media.IAudioService";
pub const AUDIO_ADJUST_STREAM_VOLUME_TX: u32 = 13;
pub const AUDIO_SET_STREAM_VOLUME_TX: u32 = 15;
pub const AUDIO_IS_STREAM_MUTE_TX: u32 = 23;
pub const AUDIO_GET_STREAM_VOLUME_TX: u32 = 27;
pub const AUDIO_GET_STREAM_MIN_VOLUME_TX: u32 = 28;
pub const AUDIO_GET_STREAM_MAX_VOLUME_TX: u32 = 29;
pub const AUDIO_GET_RINGER_MODE_EXTERNAL_TX: u32 = 55;

pub const AUDIO_STREAM_VOICE_CALL: i32 = 0;
pub const AUDIO_STREAM_SYSTEM: i32 = 1;
pub const AUDIO_STREAM_RING: i32 = 2;
pub const AUDIO_STREAM_MUSIC: i32 = 3;
pub const AUDIO_STREAM_ALARM: i32 = 4;
pub const AUDIO_STREAM_NOTIFICATION: i32 = 5;

pub const DISPLAY_IFACE: &str = "android.hardware.display.IDisplayManager";
pub const DISPLAY_GET_DISPLAY_IDS_TX: u32 = 2;
pub const DISPLAY_GET_STABLE_DISPLAY_SIZE_TX: u32 = 26;
pub const DISPLAY_SET_BRIGHTNESS_TX: u32 = 37;
pub const DISPLAY_GET_BRIGHTNESS_TX: u32 = 39;
pub const DISPLAY_GET_BRIGHTNESS_INFO_TX: u32 = 43;

pub const VIBRATOR_IFACE: &str = "android.os.IVibratorManagerService";
pub const VIBRATOR_GET_IDS_TX: u32 = 1;
pub const VIBRATOR_GET_CAPABILITIES_TX: u32 = 2;
pub const VIBRATOR_IS_VIBRATING_TX: u32 = 4;
pub const VIBRATOR_VIBRATE_TX: u32 = 8;
pub const VIBRATOR_CANCEL_VIBRATE_TX: u32 = 9;

pub const VIBRATION_USAGE_UNKNOWN: i32 = 0;
pub const VIBRATION_USAGE_NOTIFICATION: i32 = 49;
pub const VIBRATION_FLAG_BYPASS_INTERRUPTION_POLICY: i32 = 1;

const PARCEL_VAL_PARCELABLE: i32 = 4;
const COMBINED_VIBRATION_TOKEN_MONO: i32 = 1;
const VIBRATION_EFFECT_TOKEN_COMPOSED: i32 = 1;
const VIBRATION_SEGMENT_TOKEN_STEP: i32 = 3;
const STEP_SEGMENT_CLASS: &str = "android.os.vibrator.StepSegment";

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
const MAX_I32_ARRAY_LEN: usize = 1024;
const MAX_STRING_UNITS: usize = 1_048_576;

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

    #[must_use]
    pub fn len(&self) -> usize {
        match &self.heap {
            Some(vec) => vec.len(),
            None => self.inline_len,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.push_bytes(bytes);
    }

    /// Patches a 4-byte little-endian `i32` at `offset` (e.g. for length-prefixed `Bundle` payloads).
    ///
    /// # Errors
    /// Returns an error if `offset..offset + 4` lies outside the written parcel buffer.
    pub fn write_i32_at(&mut self, offset: usize, value: i32) -> Result<(), &'static str> {
        let end = offset
            .checked_add(4)
            .ok_or("parcel patch offset overflow")?;
        let slice = match &mut self.heap {
            Some(vec) => vec.get_mut(offset..end),
            None => self
                .inline
                .get_mut(..self.inline_len)
                .and_then(|s| s.get_mut(offset..end)),
        }
        .ok_or("parcel patch offset out of bounds")?;
        slice.copy_from_slice(&value.to_le_bytes());
        Ok(())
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

    pub fn write_f32(&mut self, value: f32) {
        self.push_bytes(&value.to_bits().to_le_bytes());
    }

    pub fn write_bool(&mut self, value: bool) {
        self.write_i32(i32::from(value));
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
#[derive(Debug, Clone)]
pub struct ParcelReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ParcelReader<'a> {
    #[must_use]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    /// Reads `len` raw bytes from the current cursor.
    ///
    /// # Errors
    /// Returns an error if the parcel does not contain `len` remaining bytes.
    pub fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], &'static str> {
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

    /// Reads a little-endian `i32`.
    ///
    /// # Errors
    /// Returns an error if fewer than 4 bytes remain.
    pub fn read_i32(&mut self) -> Result<i32, &'static str> {
        let b = self.read_bytes(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Reads a little-endian `u32`.
    ///
    /// # Errors
    /// Returns an error if fewer than 4 bytes remain.
    pub fn read_u32(&mut self) -> Result<u32, &'static str> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Reads a little-endian `i64`.
    ///
    /// # Errors
    /// Returns an error if fewer than 8 bytes remain.
    pub fn read_i64(&mut self) -> Result<i64, &'static str> {
        let b = self.read_bytes(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// Reads an IEEE-754 little-endian `f32`.
    ///
    /// # Errors
    /// Returns an error if fewer than 4 bytes remain.
    pub fn read_f32(&mut self) -> Result<f32, &'static str> {
        Ok(f32::from_bits(self.read_u32()?))
    }

    /// Reads a strict Binder boolean (`0` or `1`).
    ///
    /// # Errors
    /// Returns an error if truncated or not `0`/`1`.
    pub fn read_bool(&mut self) -> Result<bool, &'static str> {
        match self.read_i32()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("invalid boolean value in parcel"),
        }
    }

    /// Reads a bounds-checked `int[]` (`-1` => empty, `0..=1024` => elements).
    ///
    /// # Errors
    /// Returns an error if the length header is out of range or exceeds remaining bytes.
    pub fn read_i32_array(&mut self) -> Result<Vec<i32>, &'static str> {
        let raw_len = self.read_i32()?;
        if raw_len == -1 {
            return Ok(Vec::new());
        }
        let len = usize::try_from(raw_len).map_err(|_| "invalid int[] length in parcel")?;
        if len > MAX_I32_ARRAY_LEN {
            return Err("invalid int[] length in parcel");
        }
        let needed = len
            .checked_mul(4)
            .ok_or("int[] byte length overflow in parcel")?;
        if self.remaining() < needed {
            return Err("truncated int[] payload in parcel");
        }
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(self.read_i32()?);
        }
        Ok(out)
    }

    /// Reads a NUL-terminated 4-byte padded `UTF-8` `String8` (`-1` => `None`).
    ///
    /// # Errors
    /// Returns an error if length is negative (`< -1`), exceeds limits, truncated, or invalid UTF-8.
    pub fn read_string8(&mut self) -> Result<Option<&'a str>, &'static str> {
        let raw_len = self.read_i32()?;
        if raw_len == -1 {
            return Ok(None);
        }
        let byte_len = usize::try_from(raw_len).map_err(|_| "negative String8 length")?;
        if byte_len > MAX_STRING_UNITS {
            return Err("String8 length exceeds limit");
        }
        let padded = byte_len
            .checked_add(1)
            .and_then(|n| n.checked_add(3))
            .map(|n| n & !3)
            .ok_or("String8 length overflow")?;
        let raw = self.read_bytes(padded)?;
        let text = std::str::from_utf8(&raw[..byte_len]).map_err(|_| "non-UTF-8 String8")?;
        Ok(Some(text))
    }

    /// Reads a NUL-terminated 4-byte padded `UTF-16LE` `String16` (`-1` => `None`).
    ///
    /// # Errors
    /// Returns an error if length is invalid, exceeds limits, or payload is truncated.
    pub fn read_string16(&mut self) -> Result<Option<String>, &'static str> {
        let raw_len = self.read_i32()?;
        if raw_len == -1 {
            return Ok(None);
        }
        let units = usize::try_from(raw_len).map_err(|_| "negative String16 length")?;
        if units > MAX_STRING_UNITS {
            return Err("String16 length exceeds limit");
        }
        let byte_len = units
            .checked_mul(2)
            .ok_or("String16 byte length overflow")?;
        let padded = units
            .checked_add(1)
            .and_then(|n| n.checked_mul(2))
            .and_then(|n| n.checked_add(3))
            .map(|n| n & !3)
            .ok_or("String16 length overflow")?;
        let raw = self.read_bytes(padded)?;
        let mut code_units = Vec::with_capacity(units);
        for pair in raw[..byte_len].chunks_exact(2) {
            code_units.push(u16::from_le_bytes([pair[0], pair[1]]));
        }
        Ok(Some(String::from_utf16_lossy(&code_units)))
    }

    /// Skips a NUL-terminated 4-byte padded `UTF-16LE` `String16`.
    ///
    /// # Errors
    /// Returns an error if length is invalid, exceeds limits, or payload is truncated.
    pub fn skip_string16(&mut self) -> Result<(), &'static str> {
        let raw_len = self.read_i32()?;
        if raw_len == -1 {
            return Ok(());
        }
        let units = usize::try_from(raw_len).map_err(|_| "negative String16 length")?;
        if units > MAX_STRING_UNITS {
            return Err("String16 length exceeds limit");
        }
        let padded = units
            .checked_add(1)
            .and_then(|n| n.checked_mul(2))
            .and_then(|n| n.checked_add(3))
            .map(|n| n & !3)
            .ok_or("String16 length overflow")?;
        let _ = self.read_bytes(padded)?;
        Ok(())
    }

    /// Skips an Android `BaseBundle` / `Bundle` (including Android 17's trailing boolean flag).
    ///
    /// # Errors
    /// Returns an error if magic, length, payload, or trailing flag is malformed.
    pub fn skip_bundle(&mut self) -> Result<(), &'static str> {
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

fn build_set_primary_clip_parcel_inner(
    text: &str,
    package: &str,
    user_id: i32,
    include_oneui_calling_fields: bool,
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
    p.write_i32(0); // mActivityInfo / mTextLinks = null
    p.write_i32(0); // mTextLinks / mTokenVerificationEnabled = null/false
    if include_oneui_calling_fields {
        // Samsung One UI extends ClipData.Item with caller metadata fields.
        p.write_i32(-10_000); // mCallingUserId = USER_NULL
        p.write_null_string(); // mCallingPackageName = null
    }
    // Trailing IClipboard::setPrimaryClip parameters
    p.write_string16(package)?;
    p.write_null_string(); // attributionTag = null
    p.write_i32(user_id);
    p.write_i32(0); // deviceId = DEVICE_ID_DEFAULT
    Ok(p)
}

/// Builds an `IClipboard::setPrimaryClip(ClipData, pkg, null, userId, 0)` request parcel
/// matching Samsung One UI / Android 17's `ClipDescription` + `ClipData` wire layout.
///
/// # Errors
/// Returns an error if `text` or `package` exceeds parcel string limits.
pub fn build_set_primary_clip_parcel(
    text: &str,
    package: &str,
    user_id: i32,
) -> Result<ParcelBuf, &'static str> {
    build_set_primary_clip_parcel_inner(text, package, user_id, true)
}

/// Builds an AOSP Android 17 `IClipboard::setPrimaryClip` request parcel (without One UI's
/// trailing `mCallingUserId` / `mCallingPackageName` fields).
///
/// # Errors
/// Returns an error if `text` or `package` exceeds parcel string limits.
pub fn build_set_primary_clip_parcel_aosp(
    text: &str,
    package: &str,
    user_id: i32,
) -> Result<ParcelBuf, &'static str> {
    build_set_primary_clip_parcel_inner(text, package, user_id, false)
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

/// Builds an `IAudioService` request parcel taking a single `int streamType` argument
/// (`getStreamVolume`, `getStreamMinVolume`, `getStreamMaxVolume`, `isStreamMute`).
///
/// # Errors
/// Returns an error if the interface token cannot be encoded.
pub fn build_audio_stream_query_parcel(stream: i32) -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(AUDIO_IFACE)?;
    p.write_i32(stream);
    Ok(p)
}

/// Builds an `IAudioService::setStreamVolume(streamType, index, flags, callingPackage)` parcel.
///
/// # Errors
/// Returns an error if `package` cannot be encoded as `String16`.
pub fn build_audio_set_stream_volume_parcel(
    stream: i32,
    index: i32,
    flags: i32,
    package: &str,
) -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(AUDIO_IFACE)?;
    p.write_i32(stream);
    p.write_i32(index);
    p.write_i32(flags);
    p.write_string16(package)?;
    Ok(p)
}

/// Builds a 0-argument `IAudioService` request parcel (e.g. `getRingerModeExternal`).
///
/// # Errors
/// Returns an error if the interface token cannot be encoded.
pub fn build_audio_empty_parcel() -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(AUDIO_IFACE)?;
    Ok(p)
}

/// Builds an `IDisplayManager::getDisplayIds(includeDisabled)` request parcel.
///
/// # Errors
/// Returns an error if the interface token cannot be encoded.
pub fn build_display_get_ids_parcel(include_disabled: bool) -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(DISPLAY_IFACE)?;
    p.write_bool(include_disabled);
    Ok(p)
}

/// Builds an `IDisplayManager::getStableDisplaySize()` request parcel.
///
/// # Errors
/// Returns an error if the interface token cannot be encoded.
pub fn build_display_get_stable_size_parcel() -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(DISPLAY_IFACE)?;
    Ok(p)
}

/// Builds an `IDisplayManager::getBrightness(displayId)` / `getBrightnessInfo(displayId)` parcel.
///
/// # Errors
/// Returns an error if the interface token cannot be encoded.
pub fn build_display_id_parcel(display_id: i32) -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(DISPLAY_IFACE)?;
    p.write_i32(display_id);
    Ok(p)
}

/// Builds an `IDisplayManager::setBrightness(displayId, brightness)` request parcel.
///
/// # Errors
/// Returns an error if `brightness` is NaN or outside `0.0..=1.0`.
pub fn build_display_set_brightness_parcel(
    display_id: i32,
    brightness: f32,
) -> Result<ParcelBuf, &'static str> {
    if !brightness.is_finite() || !(0.0..=1.0).contains(&brightness) {
        return Err("display brightness must be finite and within 0.0..=1.0");
    }
    let mut p = ParcelBuf::new();
    p.write_interface_token(DISPLAY_IFACE)?;
    p.write_i32(display_id);
    p.write_f32(brightness);
    Ok(p)
}

/// Builds a 0-argument `IVibratorManagerService` request parcel (`getVibratorIds`, `getCapabilities`).
///
/// # Errors
/// Returns an error if the interface token cannot be encoded.
pub fn build_vibrator_empty_parcel() -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(VIBRATOR_IFACE)?;
    Ok(p)
}

/// Builds an `IVibratorManagerService::isVibrating(vibratorId)` request parcel.
///
/// # Errors
/// Returns an error if the interface token cannot be encoded.
pub fn build_vibrator_is_vibrating_parcel(vibrator_id: i32) -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(VIBRATOR_IFACE)?;
    p.write_i32(vibrator_id);
    Ok(p)
}

/// Builds an Android 17 (API 37) `IVibratorManagerService::vibrate(...)` request parcel
/// encoding `CombinedVibration.Mono(VibrationEffect.Composed([StepSegment]))` and
/// `VibrationAttributes`.
///
/// Android 17 `StepSegment` encodes `(token=3, amplitude: f32, duration_ms: i32, start_time_ms: i64)`
/// (omitting `mFrequencyHz` present on earlier Android releases).
///
/// # Errors
/// Returns an error if `duration_ms <= 0`, `amplitude == Some(0)`, `token == 0`, or string encoding fails.
#[allow(clippy::too_many_arguments)]
pub fn build_vibrator_vibrate_oneshot_parcel(
    uid: i32,
    display_id: i32,
    package: &str,
    duration_ms: i32,
    amplitude: Option<u8>,
    force: bool,
    reason: &str,
    token: u64,
) -> Result<ParcelBuf, &'static str> {
    if duration_ms <= 0 {
        return Err("vibration duration must be positive");
    }
    let amp_f32 = match amplitude {
        None => -1.0_f32,
        Some(0) => return Err("vibration amplitude must be 1..=255 or default"),
        Some(v) => f32::from(v) / 255.0_f32,
    };
    let mut p = ParcelBuf::new();
    p.write_interface_token(VIBRATOR_IFACE)?;
    p.write_i32(uid);
    p.write_i32(display_id);
    p.write_string16(package)?;
    // writeTypedObject(CombinedVibration.Mono, 0)
    p.write_i32(1);
    p.write_i32(COMBINED_VIBRATION_TOKEN_MONO);
    // VibrationEffect.Composed
    p.write_i32(VIBRATION_EFFECT_TOKEN_COMPOSED);
    // Parcel.writeList([StepSegment]): Android 13+ Parcel.writeValue length-prefixes VAL_PARCELABLE.
    let mut seg = ParcelBuf::new();
    seg.write_string16(STEP_SEGMENT_CLASS)?;
    seg.write_i32(VIBRATION_SEGMENT_TOKEN_STEP);
    seg.write_f32(amp_f32);
    seg.write_i32(duration_ms);
    seg.write_i64(-1); // StepSegment.startTimeMillis = -1
    let seg_len = i32::try_from(seg.data().len()).map_err(|_| "StepSegment parcel overflow")?;

    p.write_i32(1); // list size = 1
    p.write_i32(PARCEL_VAL_PARCELABLE);
    p.write_i32(seg_len);
    p.push_bytes(seg.data());
    p.write_i32(-1); // Composed.mRepeatIndex = -1
    // writeTypedObject(VibrationAttributes, 0)
    p.write_i32(1);
    p.write_i32(VIBRATION_USAGE_NOTIFICATION);
    p.write_i32(0); // mOriginalAudioUsage = USAGE_UNKNOWN
    p.write_i32(if force {
        VIBRATION_FLAG_BYPASS_INTERRUPTION_POLICY
    } else {
        0
    });
    // reason + IBinder token
    p.write_string16(reason)?;
    p.write_local_binder(token, BINDER_STABILITY_SYSTEM)?;
    Ok(p)
}

/// Builds an `IVibratorManagerService::cancelVibrate(usageFilter, token)` request parcel.
///
/// # Errors
/// Returns an error if `token` is zero.
pub fn build_vibrator_cancel_parcel(
    usage_filter: i32,
    token: u64,
) -> Result<ParcelBuf, &'static str> {
    let mut p = ParcelBuf::new();
    p.write_interface_token(VIBRATOR_IFACE)?;
    p.write_i32(usage_filter);
    p.write_local_binder(token, BINDER_STABILITY_SYSTEM)?;
    Ok(p)
}

/// Decodes a `NoException + i32` reply parcel.
///
/// # Errors
/// Returns an error if the reply is truncated or carries a non-zero Binder exception header.
pub fn decode_i32_reply(buf: &[u8]) -> Result<i32, &'static str> {
    let mut r = ParcelReader::new(buf);
    if r.read_i32()? != 0 {
        return Err("binder reply carried remote exception");
    }
    r.read_i32()
}

/// Decodes a `NoException + bool` (`0`/`1`) reply parcel.
///
/// # Errors
/// Returns an error if the reply is truncated, non-boolean, or carries a remote exception.
pub fn decode_bool_reply(buf: &[u8]) -> Result<bool, &'static str> {
    let mut r = ParcelReader::new(buf);
    if r.read_i32()? != 0 {
        return Err("binder reply carried remote exception");
    }
    r.read_bool()
}

/// Decodes a `NoException + f32` reply parcel.
///
/// # Errors
/// Returns an error if the reply is truncated or carries a remote exception.
pub fn decode_f32_reply(buf: &[u8]) -> Result<f32, &'static str> {
    let mut r = ParcelReader::new(buf);
    if r.read_i32()? != 0 {
        return Err("binder reply carried remote exception");
    }
    r.read_f32()
}

/// Decodes a `NoException + int[]` reply parcel.
///
/// # Errors
/// Returns an error if the reply is truncated, out of bounds, or carries a remote exception.
pub fn decode_i32_array_reply(buf: &[u8]) -> Result<Vec<i32>, &'static str> {
    let mut r = ParcelReader::new(buf);
    if r.read_i32()? != 0 {
        return Err("binder reply carried remote exception");
    }
    r.read_i32_array()
}

/// Decodes a `NoException + typed android.graphics.Point` reply parcel (`(x, y)`).
///
/// # Errors
/// Returns an error if the reply is truncated, invalid, or carries a remote exception.
pub fn decode_point_reply(buf: &[u8]) -> Result<Option<(i32, i32)>, &'static str> {
    let mut r = ParcelReader::new(buf);
    if r.read_i32()? != 0 {
        return Err("binder reply carried remote exception");
    }
    match r.read_i32()? {
        0 => Ok(None),
        1 => Ok(Some((r.read_i32()?, r.read_i32()?))),
        _ => Err("unexpected Point presence flag"),
    }
}

/// Decodes a `UTF-16LE` `String16` from the beginning of a Binder reply parcel.
///
/// # Errors
/// Returns an error if `buf` is truncated, exceeds size limits, or contains a negative length header.
pub fn decode_string16(buf: &[u8]) -> Result<String, &'static str> {
    let len_bytes = buf.get(0..4).ok_or("short String16 header")?;
    let raw_len = i32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]);
    if raw_len < 0 {
        return Err("null String16 in parcel");
    }
    let unit_count = usize::try_from(raw_len).map_err(|_| "negative String16 length")?;
    if unit_count > MAX_STRING_UNITS {
        return Err("String16 length exceeds limit");
    }
    let byte_len = unit_count
        .checked_mul(2)
        .ok_or("String16 byte length overflow")?;
    let end = 4_usize
        .checked_add(byte_len)
        .ok_or("String16 end offset overflow")?;
    let payload = buf.get(4..end).ok_or("truncated String16 payload")?;
    let mut units = Vec::with_capacity(unit_count);
    for pair in payload.chunks_exact(2) {
        units.push(u16::from_le_bytes([pair[0], pair[1]]));
    }
    Ok(String::from_utf16_lossy(&units))
}

/// Formats up to `max_bytes` of `buf` as compact lowercase hex for wire-drift diagnostics.
#[must_use]
pub fn hex_preview(buf: &[u8], max_bytes: usize) -> String {
    use std::fmt::Write;
    let shown = buf.len().min(max_bytes);
    let mut out = String::with_capacity(shown * 2 + 3);
    for &b in &buf[..shown] {
        let _ = write!(out, "{b:02x}");
    }
    if buf.len() > shown {
        out.push_str("...");
    }
    out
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
        AUDIO_STREAM_MUSIC, BINDER_TYPE_BINDER, BINDER_TYPE_FD, BINDER_TYPE_HANDLE, BUNDLE_MAGIC,
        ParcelBuf, SYS_PARCEL_HEADER, build_acquire_wake_lock_parcel,
        build_audio_set_stream_volume_parcel, build_audio_stream_query_parcel,
        build_display_get_ids_parcel, build_display_set_brightness_parcel,
        build_release_wake_lock_parcel, build_set_primary_clip_parcel,
        build_set_primary_clip_parcel_aosp, build_vibrator_cancel_parcel,
        build_vibrator_vibrate_oneshot_parcel, classify_shell_output, decode_bool_reply,
        decode_clip_data_text, decode_f32_reply, decode_i32_array_reply, decode_i32_reply,
        decode_point_reply, decode_string16, extract_handles,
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

    #[test]
    fn set_primary_clip_aosp_omits_oneui_caller_fields() {
        let oneui = build_set_primary_clip_parcel("hi", "com.termux", 0).expect("oneui");
        let aosp = build_set_primary_clip_parcel_aosp("hi", "com.termux", 0).expect("aosp");
        assert_eq!(oneui.data().len() - aosp.data().len(), 8);
    }

    #[test]
    fn audio_display_and_vibrator_parcels_encode_and_decode_strictly() {
        let q = build_audio_stream_query_parcel(AUDIO_STREAM_MUSIC).expect("audio query");
        assert!(q.heap.is_none());
        assert_eq!(
            &q.data()[q.data().len() - 4..],
            &AUDIO_STREAM_MUSIC.to_le_bytes()
        );

        let set_vol = build_audio_set_stream_volume_parcel(AUDIO_STREAM_MUSIC, 7, 0, "com.termux")
            .expect("audio set");
        assert!(set_vol.heap.is_none());

        let disp_ids = build_display_get_ids_parcel(false).expect("display ids");
        assert_eq!(
            &disp_ids.data()[disp_ids.data().len() - 4..],
            &0_i32.to_le_bytes()
        );

        let bright = build_display_set_brightness_parcel(0, 0.5).expect("display brightness");
        assert_eq!(
            &bright.data()[bright.data().len() - 4..],
            &0.5_f32.to_bits().to_le_bytes()
        );
        assert!(build_display_set_brightness_parcel(0, 1.5).is_err());
        assert!(build_display_set_brightness_parcel(0, f32::NAN).is_err());

        let vib = build_vibrator_vibrate_oneshot_parcel(
            2000,
            0,
            "com.android.shell",
            250,
            Some(128),
            true,
            "termux-vibrate",
            0x5678,
        )
        .expect("vibrate parcel");
        assert_eq!(vib.offsets().len(), 1);
        let off = usize::try_from(vib.offsets()[0]).expect("offset");
        assert_eq!(
            u32::from_le_bytes([
                vib.data()[off],
                vib.data()[off + 1],
                vib.data()[off + 2],
                vib.data()[off + 3],
            ]),
            BINDER_TYPE_BINDER
        );
        assert!(
            build_vibrator_vibrate_oneshot_parcel(
                2000,
                0,
                "com.termux",
                0,
                None,
                false,
                "r",
                0x5678
            )
            .is_err()
        );
        assert!(
            build_vibrator_vibrate_oneshot_parcel(
                2000,
                0,
                "com.termux",
                100,
                Some(0),
                false,
                "r",
                0x5678
            )
            .is_err()
        );

        let cancel = build_vibrator_cancel_parcel(-1, 0x5678).expect("cancel parcel");
        assert_eq!(cancel.offsets().len(), 1);
        assert!(build_vibrator_cancel_parcel(-1, 0).is_err());
    }

    #[test]
    fn primitive_and_point_reply_decoders_validate_wire_bounds() {
        let mut int_parcel = ParcelBuf::new();
        int_parcel.write_i32(0);
        int_parcel.write_i32(15);
        assert_eq!(decode_i32_reply(int_parcel.data()), Ok(15));

        let mut bool_parcel = ParcelBuf::new();
        bool_parcel.write_i32(0);
        bool_parcel.write_bool(true);
        assert_eq!(decode_bool_reply(bool_parcel.data()), Ok(true));

        let mut float_parcel = ParcelBuf::new();
        float_parcel.write_i32(0);
        float_parcel.write_f32(0.397_637_78);
        assert_eq!(
            decode_f32_reply(float_parcel.data()).map(f32::to_bits),
            Ok(0.397_637_78_f32.to_bits())
        );

        let mut arr_parcel = ParcelBuf::new();
        arr_parcel.write_i32(0);
        arr_parcel.write_i32(2);
        arr_parcel.write_i32(0);
        arr_parcel.write_i32(1);
        assert_eq!(decode_i32_array_reply(arr_parcel.data()), Ok(vec![0, 1]));

        let mut point_parcel = ParcelBuf::new();
        point_parcel.write_i32(0);
        point_parcel.write_i32(1);
        point_parcel.write_i32(1080);
        point_parcel.write_i32(2400);
        assert_eq!(
            decode_point_reply(point_parcel.data()),
            Ok(Some((1080, 2400)))
        );

        let mut null_point = ParcelBuf::new();
        null_point.write_i32(0);
        null_point.write_i32(0);
        assert_eq!(decode_point_reply(null_point.data()), Ok(None));
    }

    #[test]
    fn array_and_string_decoders_reject_oneui9_drift_and_truncated_lengths() {
        // Simulated One UI 9 IDisplayManager reply: NoException (0) + bogus int[] length
        let mut bogus_len = ParcelBuf::new();
        bogus_len.write_i32(0);
        bogus_len.write_i32(0x0010_0000);
        assert_eq!(
            decode_i32_array_reply(bogus_len.data()),
            Err("invalid int[] length in parcel")
        );

        let mut neg_len = ParcelBuf::new();
        neg_len.write_i32(0);
        neg_len.write_i32(-2);
        assert_eq!(
            decode_i32_array_reply(neg_len.data()),
            Err("invalid int[] length in parcel")
        );

        // Length claims 8 elements but only 2 elements follow -> fails closed before allocating
        let mut truncated = ParcelBuf::new();
        truncated.write_i32(0);
        truncated.write_i32(8);
        truncated.write_i32(0);
        truncated.write_i32(1);
        assert_eq!(
            decode_i32_array_reply(truncated.data()),
            Err("truncated int[] payload in parcel")
        );

        // ParcelBuf::write_i32_at + ParcelReader::read_string16
        let mut patched = ParcelBuf::new();
        patched.write_i32(0);
        patched
            .write_string16("android.app.IActivityManager")
            .expect("s16");
        patched.write_i32_at(0, 42).expect("patch");
        let mut reader = super::ParcelReader::new(patched.data());
        assert_eq!(reader.read_i32(), Ok(42));
        assert_eq!(
            reader.read_string16().expect("read_string16").as_deref(),
            Some("android.app.IActivityManager")
        );
        assert!(patched.write_i32_at(1000, 1).is_err());
    }
}
