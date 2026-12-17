//! VBIOS DCB 4.x board display-output / connector / CCB / GPIO enumeration.
//!
//! Ported from `nvdriver/src/nvidia/src/gpu/display_outputs.rs` + `rom_dcb.rs`
//! (`#![no_std]`, `#![forbid(unsafe_code)]`). The existing [`super::dcb`] parser
//! API (`parse_dcb4x`, `DcbOutputEntry`, `DcbDeviceType`) is left untouched; this
//! module adds the richer board-info layer on top of the same 8-byte DCB 4.x
//! device entries: per-output { i2c_port, aux_port, hpd_gpio, head_mask, or_mask,
//! connector_index, sor_link_mask, boot_device }.
//!
//! All parsing works on an in-memory VBIOS image slice (`image[dcb_offset..]`);
//! on Windows the VBIOS is staged in non-paged pool by `kernel-wddm` before
//! display init (the Linux PROM-window word reader `0x30_0000 + off` maps 1:1
//! onto this slice).

use super::arch::DisplayProfile;
use super::dcb::{DcbDeviceType, DCB_SIGNATURE};
use super::nvdisp_pushbuf::{
    SOR_PROTOCOL_DP_A, SOR_PROTOCOL_DP_B, SOR_PROTOCOL_DUAL_TMDS, SOR_PROTOCOL_LVDS,
    SOR_PROTOCOL_SINGLE_TMDS_A, SOR_PROTOCOL_SINGLE_TMDS_B,
};
use nv_win_abi::NvStatus;

/// Maximum outputs tracked per board (matches Linux `MAX_BOARD_OUTPUTS` /
/// `NVKMS_MAX_CONNECTORS_PER_DISP`).
pub const MAX_BOARD_OUTPUTS: usize = 16;

/// `NV_ERR_BUFFER_TOO_SMALL` (0x03) — DCB contains more outputs than `MAX_BOARD_OUTPUTS`.
pub const NV_ERR_BUFFER_TOO_SMALL: NvStatus = NvStatus(0x03);
/// `NV_ERR_INVALID_OFFSET` (0x37) — DCB offset or table extends past the VBIOS image.
pub const NV_ERR_INVALID_OFFSET: NvStatus = NvStatus(0x37);
/// `NV_ERR_INVALID_STATE` (0x40) — DCB claims a display head beyond the silicon profile.
pub const NV_ERR_INVALID_STATE: NvStatus = NvStatus(0x40);

/// Unpacked DCB 4.x display device entry (8 bytes: `path_word`, `caps_word`)
/// matching `_nv021849rm` / `_nv060138rm` bit-for-bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dcb4xDeviceEntry {
    pub dev_type: u8,
    pub i2c_port: u8,
    pub head_mask: u8,
    pub connector_index: u8,
    pub bus: u8,
    pub location: u8,
    pub boot_device: bool,
    pub or_mask: u8,
    pub sor_link_mask: u8,
    pub raw_path: u32,
    pub raw_caps: u32,
}

impl Dcb4xDeviceEntry {
    /// Decodes an 8-byte DCB 4.x device entry `(path_word, caps_word)`.
    pub const fn decode(raw_path: u32, raw_caps: u32) -> Self {
        Self {
            dev_type: (raw_path & 0xf) as u8,
            i2c_port: ((raw_path >> 4) & 0xf) as u8,
            head_mask: ((raw_path >> 8) & 0xf) as u8,
            connector_index: ((raw_path >> 12) & 0xf) as u8,
            bus: ((raw_path >> 16) & 0xf) as u8,
            location: ((raw_path >> 20) & 0x3) as u8,
            boot_device: ((raw_path >> 22) & 0x1) != 0,
            or_mask: ((raw_path >> 24) & 0xf) as u8,
            sor_link_mask: ((raw_caps >> 4) & 0x3) as u8,
            raw_path,
            raw_caps,
        }
    }

    /// DCB 4.x type `0xe` terminates the display device table.
    pub const fn is_eol(&self) -> bool {
        self.dev_type == 0xe
    }

    /// DCB 4.x type `0xf` marks a skipped display device entry.
    pub const fn is_skip(&self) -> bool {
        self.dev_type == 0xf
    }

    pub const fn device_type(&self) -> Option<DcbDeviceType> {
        DcbDeviceType::from_u8(self.dev_type)
    }
}

/// Unpacked DCB 4.x connector table entry (4 bytes) per the NVIDIA DCB 4.x spec:
/// - bits `7:0`: `connector_type` (`0xff` = skip)
/// - bits `11:8`: `location`
/// - bits `12..=13` (A/B), `16..=17` (C/D), `24..=26` (E/F/G): `hotplug_mask` (bits `0..=6`)
/// - bits `14..=15` (DPA/DPB), `18..=19` (DPC/DPD): `dp2tmds_dongle`
/// - bits `30:28`: `lcd_id`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DcbConnectorEntry {
    pub connector_type: u8,
    pub location: u8,
    pub hotplug_mask: u8,
    pub dp2tmds_dongle: bool,
    pub lcd_id: u8,
    pub raw: u32,
}

impl DcbConnectorEntry {
    pub const fn decode(raw: u32) -> Self {
        let hotplug_mask =
            (((raw >> 12) & 0x3) | (((raw >> 16) & 0x3) << 2) | (((raw >> 24) & 0x7) << 4)) as u8;
        let dp2tmds_dongle = (((raw >> 14) & 0x3) | ((raw >> 18) & 0x3)) != 0;
        Self {
            connector_type: (raw & 0xff) as u8,
            location: ((raw >> 8) & 0xf) as u8,
            hotplug_mask,
            dp2tmds_dongle,
            lcd_id: ((raw >> 28) & 0x7) as u8,
            raw,
        }
    }

    /// `0xff` terminates the DCB connector table.
    pub const fn is_skip(&self) -> bool {
        self.connector_type == 0xff
    }
}

/// Sentinel value in CCB 4.1 (`0x1f`) indicating no physical I2C or AUX port is assigned.
pub const CCB_PORT_NONE: u8 = 0x1f;
/// CCB 4.0 access method (entry bits `31:24`) that stock assigns an I2C port for.
pub const CCB_ACCESS_I2C: u8 = 0x05;
/// CCB 4.0 access method (entry bits `31:24`) that stock assigns a DP AUX port for.
pub const CCB_ACCESS_DP_AUX: u8 = 0x06;
/// CCB 4.0 access method of an unused entry.
pub const CCB_ACCESS_UNUSED: u8 = 0xff;

/// One DCB Communications Control Block (CCB) entry (4 bytes), decoded exactly as
/// stock 580.178.04 `_nv021796rm` assigns it:
/// - CCB `<= 0x40` (4.0): access method bits `31:24`; `0x05` -> I2C port bits `3:0`
///   (speed code `7:4`); `0x06` -> AUX port bits `3:0`; anything else -> unused.
/// - CCB `> 0x40` (4.1): I2C port bits `4:0`, AUX port bits `9:5`, speed code `31:28`;
///   each assigned unless `0x1f`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DcbI2cEntry {
    pub write_port: u8,
    pub read_port: u8,
    pub access_type: u8,
    pub aux_channel: u8,
    pub speed_khz: u16,
    pub ccb_v41: bool,
    pub raw: u32,
}

impl DcbI2cEntry {
    const fn new(i2c_port: u8, aux_port: u8, access_type: u8, ccb_v41: bool, raw: u32) -> Self {
        let entry = Self {
            write_port: i2c_port,
            read_port: i2c_port,
            access_type,
            aux_channel: aux_port,
            speed_khz: 0,
            ccb_v41,
            raw,
        };
        Self {
            speed_khz: entry.bus_speed_khz(true, true),
            ..entry
        }
    }

    /// Decodes a CCB 4.0 (`version <= 0x40`) entry.
    pub const fn decode(raw: u32) -> Self {
        let access_type = (raw >> 24) as u8;
        let port = (raw & 0xf) as u8;
        let (i2c_port, aux_port) = match access_type {
            CCB_ACCESS_I2C => (port, CCB_PORT_NONE),
            CCB_ACCESS_DP_AUX => (CCB_PORT_NONE, port),
            _ => (CCB_PORT_NONE, CCB_PORT_NONE),
        };
        Self::new(i2c_port, aux_port, access_type, false, raw)
    }

    /// Decodes a CCB 4.1 (`version > 0x40`) entry.
    pub const fn decode_v41(raw: u32) -> Self {
        let i2c_port = (raw & 0x1f) as u8;
        let aux_port = ((raw >> 5) & 0x1f) as u8;
        let access_type = if i2c_port == CCB_PORT_NONE && aux_port == CCB_PORT_NONE {
            CCB_ACCESS_UNUSED
        } else if aux_port != CCB_PORT_NONE {
            CCB_ACCESS_DP_AUX
        } else {
            CCB_ACCESS_I2C
        };
        Self::new(i2c_port, aux_port, access_type, true, raw)
    }

    /// Decodes an entry of a CCB table with version byte `version`.
    pub const fn decode_for_version(version: u8, raw: u32) -> Self {
        if version > 0x40 {
            Self::decode_v41(raw)
        } else {
            Self::decode(raw)
        }
    }

    pub const fn is_unused(&self) -> bool {
        self.access_type == CCB_ACCESS_UNUSED
    }

    /// Physical DP AUX port index if stock assigns one for this entry.
    pub const fn aux_port(&self) -> Option<u8> {
        if self.aux_channel != CCB_PORT_NONE {
            Some(self.aux_channel)
        } else {
            None
        }
    }

    /// Physical PMGR I2C bus index if stock assigns one for this entry and it is below 10.
    pub const fn pmgr_i2c_port(&self) -> Option<u8> {
        if self.write_port < 10 {
            Some(self.write_port)
        } else {
            None
        }
    }

    /// I2C speed code: bits `7:4` (CCB 4.0) or `31:28` (CCB 4.1).
    pub const fn speed_code(&self) -> u8 {
        if self.ccb_v41 {
            (self.raw >> 28) as u8
        } else {
            ((self.raw >> 4) & 0xf) as u8
        }
    }

    /// I2C speed in kHz stock passes with the I2C port (both OBJI2C speed flags set).
    pub const fn bus_speed_khz(&self, fast_400: bool, rate_300: bool) -> u16 {
        if self.write_port == CCB_PORT_NONE {
            return 0;
        }
        match self.speed_code() {
            2 => 200,
            3 if fast_400 => 400,
            4 => 800,
            5 => 1600,
            6 => 3400,
            7 => 60,
            8 if rate_300 => 300,
            _ => 100,
        }
    }
}

/// Unpacked DCB 4.0 (`"1d"`) / 4.1 (`"1d1w"`) GPIO table entry matching `_nv059910rm`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DcbGpioEntry {
    pub pin: u8,
    pub function: u8,
    pub off_data: u8,
    pub off_enable: u8,
    pub on_data: u8,
    pub on_enable: u8,
    pub pwm: u8,
    pub mode: u8,
    pub input_hw_enum: u8,
    pub output_hw_enum: u8,
    pub init_state: u8,
}

impl DcbGpioEntry {
    /// Decodes a DCB 4.0 32-bit GPIO entry (`version == 0x40`); `None` when unused (`0xff`).
    pub const fn decode_v40(word: u32) -> Option<Self> {
        let function = ((word >> 8) & 0xff) as u8;
        if function == 0xff {
            return None;
        }
        let output_hw_enum = ((word >> 16) & 0x7) as u8;
        let pin = if output_hw_enum == 1 {
            0xff
        } else {
            (word & 0x1f) as u8
        };
        Some(Self {
            pin,
            function,
            off_data: ((word >> 27) & 1) as u8,
            off_enable: ((word >> 28) & 1) as u8,
            on_data: ((word >> 29) & 1) as u8,
            on_enable: ((word >> 30) & 1) as u8,
            pwm: ((word >> 31) & 1) as u8,
            mode: ((word >> 25) & 3) as u8,
            input_hw_enum: ((word >> 5) & 7) as u8,
            output_hw_enum,
            init_state: ((word >> 24) & 1) as u8,
        })
    }

    /// Decodes a DCB 4.1 48-bit (`u32`, `u16`) GPIO entry (`version == 0x41`).
    pub const fn decode_v41(word0: u32, word1: u16) -> Option<Self> {
        let function = ((word0 >> 8) & 0xff) as u8;
        if function == 0xff {
            return None;
        }
        let disabled = (word0 & 0x40) != 0;
        let pin = if disabled { 0xff } else { (word0 & 0x3f) as u8 };
        Some(Self {
            pin,
            function,
            off_data: ((word1 >> 4) & 1) as u8,
            off_enable: ((word1 >> 5) & 1) as u8,
            on_data: ((word1 >> 6) & 1) as u8,
            on_enable: ((word1 >> 7) & 1) as u8,
            pwm: ((word0 >> 31) & 1) as u8,
            mode: ((word0 >> 16) & 0xff) as u8,
            input_hw_enum: (word1 & 0xf) as u8,
            output_hw_enum: ((word0 >> 29) & 1) as u8,
            init_state: ((word0 >> 7) & 1) as u8,
        })
    }
}

/// Hotplug GPIO routing decoded from the DCB GPIO table (`HOTPLUG_A..G`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HpdGpioPin {
    pub valid: bool,
    pub pin: u8,
    pub active_low: bool,
}

/// One enumerated physical display output on a board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayOutput {
    pub entry: Dcb4xDeviceEntry,
    pub connector: Option<DcbConnectorEntry>,
}

impl DisplayOutput {
    pub const fn device_type(&self) -> Option<DcbDeviceType> {
        self.entry.device_type()
    }
    pub const fn is_dp(&self) -> bool {
        matches!(self.entry.device_type(), Some(DcbDeviceType::Dp))
    }
    pub const fn is_tmds(&self) -> bool {
        matches!(self.entry.device_type(), Some(DcbDeviceType::Tmds))
    }
    pub const fn is_lvds(&self) -> bool {
        matches!(self.entry.device_type(), Some(DcbDeviceType::Lvds))
    }
    pub const fn is_wfd(&self) -> bool {
        self.entry.dev_type == 8
    }
}

/// Complete set of physical display outputs enumerated from a board's VBIOS DCB table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardOutputs {
    outputs: [Option<DisplayOutput>; MAX_BOARD_OUTPUTS],
    count: usize,
    distinct_connectors: usize,
}

impl BoardOutputs {
    /// Empty (headless) board output set.
    pub const fn headless() -> Self {
        Self {
            outputs: [None; MAX_BOARD_OUTPUTS],
            count: 0,
            distinct_connectors: 0,
        }
    }

    pub const fn is_headless(&self) -> bool {
        self.count == 0
    }

    pub const fn output_count(&self) -> usize {
        self.count
    }

    pub const fn connector_count(&self) -> usize {
        self.distinct_connectors
    }

    pub const fn get(&self, index: usize) -> Option<DisplayOutput> {
        if index < self.count {
            self.outputs[index]
        } else {
            None
        }
    }

    /// Enumerates all display outputs from `image` starting at `dcb_offset`.
    ///
    /// - Rejects out-of-bounds offsets with [`NV_ERR_INVALID_OFFSET`].
    /// - Rejects invalid DCB versions, signatures, or non-8-byte entries with
    ///   `NvStatus::INVALID_DATA`.
    /// - Skips `0xf` entries, terminates on `0xe` (EOL) or an all-zero path word.
    /// - Optionally pairs each output's `connector_index` with its connector entry.
    #[inline(never)] // keep the ~600 B `BoardOutputs` local out of caller frames (1024 B cap)
    pub fn enumerate(image: &[u8], dcb_offset: u32) -> Result<Self, NvStatus> {
        let mut out = Self::headless();
        Self::enumerate_into(image, dcb_offset, &mut out)?;
        Ok(out)
    }

    /// Like [`Self::enumerate`] but writes into `out` (no by-value return copy, so
    /// callers with a 1024 B stack-frame cap can parse directly into their field).
    #[inline(never)]
    pub fn enumerate_into(image: &[u8], dcb_offset: u32, out: &mut Self) -> Result<(), NvStatus> {
        let hdr = parse_dcb_header(image, dcb_offset)?;
        let connectors = parse_connector_table(image, hdr.conn_ptr);
        let entries_start = (dcb_offset as usize)
            .checked_add(hdr.hdr_len)
            .ok_or(NV_ERR_INVALID_OFFSET)?;

        let mut seen_conn_mask: u16 = 0;

        let mut i = 0usize;
        while i < hdr.entry_count {
            let off = entries_start
                .checked_add(i.checked_mul(8).ok_or(NV_ERR_INVALID_OFFSET)?)
                .ok_or(NV_ERR_INVALID_OFFSET)?;
            if off + 8 > image.len() {
                return Err(NV_ERR_INVALID_OFFSET);
            }
            let raw_path =
                u32::from_le_bytes([image[off], image[off + 1], image[off + 2], image[off + 3]]);
            let raw_caps = u32::from_le_bytes([
                image[off + 4],
                image[off + 5],
                image[off + 6],
                image[off + 7],
            ]);
            if raw_path == 0 {
                break;
            }
            let entry = Dcb4xDeviceEntry::decode(raw_path, raw_caps);
            if entry.is_eol() {
                break;
            }
            if entry.is_skip() {
                i += 1;
                continue;
            }
            if out.count >= MAX_BOARD_OUTPUTS {
                return Err(NV_ERR_BUFFER_TOO_SMALL);
            }
            let conn = connectors
                .get(usize::from(entry.connector_index))
                .copied()
                .flatten();
            out.outputs[out.count] = Some(DisplayOutput {
                entry,
                connector: conn,
            });
            out.count += 1;
            if entry.connector_index < 16 {
                seen_conn_mask |= 1u16 << entry.connector_index;
            }
            i += 1;
        }
        out.distinct_connectors = seen_conn_mask.count_ones() as usize;
        Ok(())
    }

    /// Verifies that no enumerated output claims a head index `>= profile.max_heads`.
    pub fn validate_heads(&self, profile: &DisplayProfile) -> Result<(), NvStatus> {
        let allowed_mask: u8 = if profile.max_heads >= 8 {
            0xff
        } else {
            (1u8 << profile.max_heads).wrapping_sub(1)
        };
        let mut i = 0usize;
        while i < self.count {
            if let Some(output) = self.outputs[i] {
                if (output.entry.head_mask & !allowed_mask) != 0 {
                    return Err(NV_ERR_INVALID_STATE);
                }
            }
            i += 1;
        }
        Ok(())
    }
}

/// Parsed DCB 4.x header fields (raw image layout).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DcbHeader {
    pub version: u8,
    pub hdr_len: usize,
    pub entry_count: usize,
    pub entry_size: usize,
    pub i2c_ptr: usize,
    pub gpio_ptr: usize,
    pub conn_ptr: usize,
}

fn rd_u16(image: &[u8], off: usize) -> Option<u16> {
    let b = image.get(off..off + 2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn rd_u32(image: &[u8], off: usize) -> Option<u32> {
    let b = image.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Parses and validates the raw DCB 4.x header at `dcb_offset`.
/// Raw layout: `+0` version, `+1` hdr_len, `+2` entry_count, `+3` entry_size,
/// `+4..6` I2C/CCB table ptr (u16), `+6..10` signature, `+10..12` GPIO table ptr
/// (u16), `+20..22` connector table ptr (u16).
#[inline(never)]
pub fn parse_dcb_header(image: &[u8], dcb_offset: u32) -> Result<DcbHeader, NvStatus> {
    let off = dcb_offset as usize;
    if off >= image.len() {
        return Err(NV_ERR_INVALID_OFFSET);
    }
    let version = *image.get(off).ok_or(NV_ERR_INVALID_OFFSET)?;
    if !(0x40..=0x43).contains(&version) {
        return Err(NvStatus::INVALID_DATA);
    }
    let hdr_len = usize::from(*image.get(off + 1).ok_or(NV_ERR_INVALID_OFFSET)?);
    let entry_count = usize::from(*image.get(off + 2).ok_or(NV_ERR_INVALID_OFFSET)?);
    let entry_size = usize::from(*image.get(off + 3).ok_or(NV_ERR_INVALID_OFFSET)?);
    if hdr_len < 23 || off + hdr_len > image.len() {
        return Err(NV_ERR_INVALID_OFFSET);
    }
    let sig = rd_u32(image, off + 6).ok_or(NV_ERR_INVALID_OFFSET)?;
    if sig != DCB_SIGNATURE {
        return Err(NvStatus::INVALID_DATA);
    }
    if entry_count > 0 && entry_size != 8 {
        return Err(NvStatus::INVALID_DATA);
    }
    Ok(DcbHeader {
        version,
        hdr_len,
        entry_count,
        entry_size,
        i2c_ptr: usize::from(rd_u16(image, off + 4).ok_or(NV_ERR_INVALID_OFFSET)?),
        gpio_ptr: usize::from(rd_u16(image, off + 10).ok_or(NV_ERR_INVALID_OFFSET)?),
        conn_ptr: usize::from(rd_u16(image, off + 20).ok_or(NV_ERR_INVALID_OFFSET)?),
    })
}

/// Decodes the optional DCB 4.x connector table (`version`, `hdr_size`, `entry_count`, `entry_size`).
/// Absent (`0`) or disabled (`ver == 0`) tables yield an all-empty result.
#[inline(never)]
pub fn parse_connector_table(
    image: &[u8],
    conn_ptr: usize,
) -> [Option<DcbConnectorEntry>; MAX_BOARD_OUTPUTS] {
    let mut table = [None; MAX_BOARD_OUTPUTS];
    if conn_ptr == 0 {
        return table;
    }
    let Some(hdr) = image.get(conn_ptr..conn_ptr + 4) else {
        return table;
    };
    if hdr[0] == 0 {
        return table;
    }
    let hdr_size = usize::from(hdr[1]);
    let count = usize::from(hdr[2]);
    let entry_size = usize::from(hdr[3]);
    if hdr_size < 4 || entry_size != 4 {
        return table;
    }
    let Some(tbl) = image.get(conn_ptr..conn_ptr + hdr_size + count * 4) else {
        return table;
    };
    let mut i = 0usize;
    while i < count && i < MAX_BOARD_OUTPUTS {
        let raw = u32::from_le_bytes([
            tbl[hdr_size + i * 4],
            tbl[hdr_size + i * 4 + 1],
            tbl[hdr_size + i * 4 + 2],
            tbl[hdr_size + i * 4 + 3],
        ]);
        let entry = DcbConnectorEntry::decode(raw);
        if !entry.is_skip() {
            table[i] = Some(entry);
        }
        i += 1;
    }
    table
}

/// Parses the DCB CCB/I2C table at `i2c_ptr` into `i2c_ports`; sets `ccb_present` when an
/// enabled (`ver != 0`) table was present. Returns `false` on malformed/oversized tables.
#[inline(never)]
fn parse_ccb_table(
    image: &[u8],
    i2c_ptr: usize,
    i2c_ports: &mut [Option<DcbI2cEntry>; MAX_BOARD_OUTPUTS],
) -> Result<bool, NvStatus> {
    if i2c_ptr == 0 {
        return Ok(false);
    }
    let Some(hdr) = image.get(i2c_ptr..i2c_ptr + 4) else {
        return Err(NV_ERR_INVALID_OFFSET);
    };
    let ver = hdr[0];
    if ver == 0 {
        return Ok(false);
    }
    let hdr_size = usize::from(hdr[1]);
    let count = usize::from(hdr[2]);
    let entry_size = usize::from(hdr[3]);
    if hdr_size < 4 || entry_size != 4 || i2c_ptr + hdr_size + count * 4 > image.len() {
        return Err(NV_ERR_INVALID_OFFSET);
    }
    let mut i = 0usize;
    while i < count && i < MAX_BOARD_OUTPUTS {
        let off = i2c_ptr + hdr_size + i * 4;
        let raw = rd_u32(image, off).ok_or(NV_ERR_INVALID_OFFSET)?;
        let entry = DcbI2cEntry::decode_for_version(ver, raw);
        if !entry.is_unused() {
            i2c_ports[i] = Some(entry);
        }
        i += 1;
    }
    Ok(true)
}

const fn hpd_slot_for_gpio_func(func: u8) -> Option<usize> {
    match func {
        0x07 => Some(0), // HOTPLUG_A
        0x08 => Some(1), // HOTPLUG_B
        0x51 => Some(2), // HOTPLUG_C
        0x52 => Some(3), // HOTPLUG_D
        0x5e => Some(4), // HOTPLUG_E
        0x5f => Some(5), // HOTPLUG_F
        0x60 => Some(6), // HOTPLUG_G
        _ => None,
    }
}

/// Parses the DCB GPIO table at `gpio_ptr` into `hpd_gpios` (slots `HOTPLUG_A..G`).
#[inline(never)]
fn parse_gpio_table(
    image: &[u8],
    gpio_ptr: usize,
    hpd_gpios: &mut [HpdGpioPin; 7],
) -> Result<(), NvStatus> {
    if gpio_ptr == 0 {
        return Ok(());
    }
    let Some(hdr) = image.get(gpio_ptr..gpio_ptr + 4) else {
        return Err(NV_ERR_INVALID_OFFSET);
    };
    let ver = hdr[0];
    if ver == 0 {
        return Ok(());
    }
    let hdr_size = usize::from(hdr[1]);
    let count = usize::from(hdr[2]);
    let entry_size = usize::from(hdr[3]);
    if hdr_size < 4
        || !matches!((ver, entry_size), (0x40, 4) | (0x41, 5..=6))
        || gpio_ptr + hdr_size + count * entry_size > image.len()
    {
        return Err(NV_ERR_INVALID_OFFSET);
    }
    let limit = count.min(64);
    let mut i = 0usize;
    while i < limit {
        let off = gpio_ptr + hdr_size + i * entry_size;
        let parsed = if ver == 0x40 && entry_size == 4 {
            DcbGpioEntry::decode_v40(rd_u32(image, off).ok_or(NV_ERR_INVALID_OFFSET)?)
        } else {
            let w0 = rd_u32(image, off).ok_or(NV_ERR_INVALID_OFFSET)?;
            let w1 = if entry_size >= 6 {
                rd_u16(image, off + 4).ok_or(NV_ERR_INVALID_OFFSET)?
            } else {
                u16::from(*image.get(off + 4).ok_or(NV_ERR_INVALID_OFFSET)?)
            };
            DcbGpioEntry::decode_v41(w0, w1)
        };
        if let Some(g) = parsed {
            if g.pin < 32 {
                if let Some(slot) = hpd_slot_for_gpio_func(g.function) {
                    hpd_gpios[slot] = HpdGpioPin {
                        valid: true,
                        pin: g.pin,
                        active_low: g.on_data == 0,
                    };
                }
            }
        }
        i += 1;
    }
    Ok(())
}

/// Complete board display topology parsed from a VBIOS DCB 4.x image: outputs,
/// connectors, CCB/I2C/AUX port descriptors, and HPD GPIO pins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardDisplayInfo {
    pub outputs: BoardOutputs,
    /// True when an enabled (`ver != 0`) DCB I2C/CCB table was present, even if all
    /// of its entries were unused.
    pub ccb_present: bool,
    pub i2c_ports: [Option<DcbI2cEntry>; MAX_BOARD_OUTPUTS],
    /// Indexed by connector hotplug bit `0..7` (`HOTPLUG_A..G`).
    pub hpd_gpios: [HpdGpioPin; 7],
}

// Stack-frame budget: `BoardDisplayInfo` is produced by value through `#[inline(never)]`
// parsers; keep the struct well under the 1024 B per-frame cap.
const _: () = assert!(size_of::<BoardDisplayInfo>() <= 768);

impl BoardDisplayInfo {
    pub const fn empty() -> Self {
        Self {
            outputs: BoardOutputs::headless(),
            ccb_present: false,
            i2c_ports: [None; MAX_BOARD_OUTPUTS],
            hpd_gpios: [HpdGpioPin {
                valid: false,
                pin: 0,
                active_low: false,
            }; 7],
        }
    }

    /// Parses the full board display info from `image` at `dcb_offset`
    /// (outputs + connector table + CCB/I2C table + GPIO/HPD table).
    #[inline(never)] // ~750 B `BoardDisplayInfo` local; must not inline into `probe_board` (1024 B cap)
    pub fn parse(image: &[u8], dcb_offset: u32) -> Result<Self, NvStatus> {
        let mut info = Self::empty();
        Self::parse_into(image, dcb_offset, &mut info)?;
        Ok(info)
    }

    /// Like [`Self::parse`] but writes into `out`, avoiding a by-value return copy so
    /// `DisplayEngine::probe_board` can parse directly into `self.board` within the
    /// 1024 B stack-frame cap. On error `out` may be partially written; callers must
    /// only consume it after `Ok`.
    #[inline(never)]
    pub fn parse_into(image: &[u8], dcb_offset: u32, out: &mut Self) -> Result<(), NvStatus> {
        let hdr = parse_dcb_header(image, dcb_offset)?;
        BoardOutputs::enumerate_into(image, dcb_offset, &mut out.outputs)?;
        out.ccb_present = parse_ccb_table(image, hdr.i2c_ptr, &mut out.i2c_ports)?;
        parse_gpio_table(image, hdr.gpio_ptr, &mut out.hpd_gpios)?;
        Ok(())
    }

    /// Bitmask of all enumerated display IDs (`1 << i` for `i in 0..output_count()`).
    pub const fn supported_display_mask(&self) -> u32 {
        let count = self.outputs.output_count();
        if count == 0 {
            0
        } else if count >= 32 {
            u32::MAX
        } else {
            (1u32 << count) - 1
        }
    }

    fn has_ccb_table(&self) -> bool {
        self.ccb_present || self.i2c_ports.iter().any(Option::is_some)
    }

    /// Bitmask of enumerated displays with a valid DDC/AUX port in DCB.
    pub fn ddc_display_mask(&self) -> u32 {
        let mut mask = 0u32;
        let mut i = 0usize;
        while i < self.outputs.output_count() {
            if self.aux_port_for_output(i).is_some() || self.pmgr_i2c_port_for_output(i).is_some() {
                mask |= 1u32 << i;
            }
            i += 1;
        }
        mask
    }

    /// Resolves a single-bit `display_id` to `(output_index, DisplayOutput)`.
    pub const fn output_for_dpy_id(&self, display_id: u32) -> Option<(usize, DisplayOutput)> {
        if display_id == 0 || (display_id & (display_id - 1)) != 0 {
            return None;
        }
        let idx = display_id.trailing_zeros() as usize;
        match self.outputs.get(idx) {
            Some(out) => Some((idx, out)),
            None => None,
        }
    }

    /// Physical DP AUX port index for output `idx` (preserving ports > 3 such as AUX 4/5
    /// from CCB 4.1), if it is a DP output or uses an AUX-backed hybrid pad.
    pub fn aux_port_for_output(&self, idx: usize) -> Option<u8> {
        let out = self.outputs.get(idx)?;
        let port_idx = usize::from(out.entry.i2c_port);
        if self.has_ccb_table() {
            return self
                .i2c_ports
                .get(port_idx)
                .copied()
                .flatten()
                .and_then(|i2c| i2c.aux_port());
        }
        if out.is_dp() && out.entry.i2c_port < 8 {
            Some(out.entry.i2c_port)
        } else {
            None
        }
    }

    /// Physical PMGR HW I2C bus index (`0..10`) for output `idx`.
    pub fn pmgr_i2c_port_for_output(&self, idx: usize) -> Option<u8> {
        let out = self.outputs.get(idx)?;
        let port_idx = usize::from(out.entry.i2c_port);
        if self.has_ccb_table() {
            return self
                .i2c_ports
                .get(port_idx)
                .copied()
                .flatten()
                .and_then(|i2c| i2c.pmgr_i2c_port());
        }
        if out.entry.i2c_port < 10 {
            Some(out.entry.i2c_port)
        } else {
            None
        }
    }

    /// HPD GPIO pin and active-low polarity for output `idx`, if present.
    pub fn hpd_gpio_for_output(&self, idx: usize) -> Option<HpdGpioPin> {
        let out = self.outputs.get(idx)?;
        let conn = out.connector?;
        let hp_mask = conn.hotplug_mask;
        let mut bit = 0usize;
        while bit < self.hpd_gpios.len() {
            if ((hp_mask >> bit) & 1) != 0 && self.hpd_gpios[bit].valid {
                return Some(self.hpd_gpios[bit]);
            }
            bit += 1;
        }
        None
    }

    /// Bitmask of all physical DP AUX ports (`0..8`) used by outputs on this board.
    pub fn aux_port_mask(&self) -> u8 {
        let mut mask = 0u8;
        let mut i = 0usize;
        while i < self.outputs.output_count() {
            if let Some(p) = self.aux_port_for_output(i) {
                if p < 8 {
                    mask |= 1u8 << p;
                }
            }
            i += 1;
        }
        mask
    }

    /// Bitmask of display IDs mapped to physical DP AUX `port`.
    pub fn dpy_mask_for_aux_port(&self, port: u8) -> u32 {
        let mut mask = 0u32;
        let mut i = 0usize;
        while i < self.outputs.output_count() {
            if self.aux_port_for_output(i) == Some(port) {
                mask |= 1u32 << i;
            }
            i += 1;
        }
        mask
    }

    /// SOR protocol code (`SOR_PROTOCOL_*`) for output `idx`.
    pub fn or_protocol_for_output(&self, idx: usize) -> u32 {
        let Some(out) = self.outputs.get(idx) else {
            return SOR_PROTOCOL_SINGLE_TMDS_A;
        };
        if out.is_dp() {
            if out.entry.sor_link_mask == 2 {
                SOR_PROTOCOL_DP_B
            } else {
                SOR_PROTOCOL_DP_A
            }
        } else if out.is_tmds() {
            match out.entry.sor_link_mask {
                2 => SOR_PROTOCOL_SINGLE_TMDS_B,
                3 => SOR_PROTOCOL_DUAL_TMDS,
                _ => SOR_PROTOCOL_SINGLE_TMDS_A,
            }
        } else if out.is_lvds() {
            SOR_PROTOCOL_LVDS
        } else {
            SOR_PROTOCOL_SINGLE_TMDS_A
        }
    }

    /// Physical pad link index (`0..6`) for output `idx` for `FE_CMGR_CLK_LINK_CTRL`.
    pub fn pad_link_for_output(&self, idx: usize) -> u8 {
        if let Some(aux) = self.aux_port_for_output(idx) {
            return aux.min(5);
        }
        if let Some(out) = self.outputs.get(idx) {
            if out.entry.connector_index < 6 {
                return out.entry.connector_index;
            }
        }
        (idx as u8).min(5)
    }

    /// Bitmask of outputs flagged as boot devices in DCB 4.x.
    pub fn boot_display_mask(&self) -> u32 {
        let mut mask = 0u32;
        let mut i = 0usize;
        while i < self.outputs.output_count() {
            if let Some(out) = self.outputs.get(i) {
                if out.entry.boot_device {
                    mask |= 1u32 << i;
                }
            }
            i += 1;
        }
        mask
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::chip_arch::ArchFamily;
    use std::vec::Vec;

    fn dcb_path(dev_type: u32, i2c: u32, head_mask: u32, conn_idx: u32, or_mask: u32) -> u32 {
        (dev_type & 0xf)
            | ((i2c & 0xf) << 4)
            | ((head_mask & 0xf) << 8)
            | ((conn_idx & 0xf) << 12)
            | ((or_mask & 0xf) << 24)
    }

    /// Builds a synthetic DCB 4.1 image at offset 64 with optional connector/CCB/GPIO
    /// subtables. Mirrors the Linux `make_dcb41_image` / `build_rom` helpers.
    fn make_image(
        entries: &[(u32, u32)],
        conns: &[(u32, &[u8])],
        ccb: Option<(u16, &[u8])>,
        gpio: Option<(u16, &[u8])>,
    ) -> [u8; 512] {
        let mut img = [0u8; 512];
        let d = 64usize;
        let hdr_len = 25u8;
        img[d] = 0x41; // DCB 4.1
        img[d + 1] = hdr_len;
        img[d + 2] = entries.len() as u8;
        img[d + 3] = 8;
        img[d + 6..d + 10].copy_from_slice(&DCB_SIGNATURE.to_le_bytes());
        if let Some((ptr, bytes)) = ccb {
            img[d + 4..d + 6].copy_from_slice(&ptr.to_le_bytes());
            img[usize::from(ptr)..usize::from(ptr) + bytes.len()].copy_from_slice(bytes);
        }
        if let Some((ptr, bytes)) = gpio {
            img[d + 10..d + 12].copy_from_slice(&ptr.to_le_bytes());
            img[usize::from(ptr)..usize::from(ptr) + bytes.len()].copy_from_slice(bytes);
        }
        let mut conn_off = 320usize;
        for &(ptr, bytes) in conns {
            let _ = ptr;
            img[conn_off..conn_off + bytes.len()].copy_from_slice(bytes);
            img[d + 20..d + 22].copy_from_slice(&(conn_off as u16).to_le_bytes());
            conn_off += bytes.len();
        }
        let start = d + usize::from(hdr_len);
        for (i, &(path, caps)) in entries.iter().enumerate() {
            let p = start + i * 8;
            img[p..p + 4].copy_from_slice(&path.to_le_bytes());
            img[p + 4..p + 8].copy_from_slice(&caps.to_le_bytes());
        }
        img
    }

    fn conn_table(entries: &[u32]) -> Vec<u8> {
        let mut v = std::vec![0x40u8, 4, entries.len() as u8, 4];
        for &e in entries {
            v.extend_from_slice(&e.to_le_bytes());
        }
        v
    }

    #[test]
    fn enumerates_four_connector_consumer_card() {
        let entries = [
            (dcb_path(6, 0, 0xf, 0, 0x1), 0x10), // DP on conn 0
            (dcb_path(6, 1, 0xf, 1, 0x2), 0x10), // DP on conn 1
            (dcb_path(6, 2, 0xf, 2, 0x4), 0x10), // DP on conn 2
            (dcb_path(2, 3, 0xf, 3, 0x8), 0x10), // HDMI/TMDS on conn 3
            (0x0000_000e, 0),                    // EOL
        ];
        // Connector types: 0x46 = DP (loc 3, Hotplug C), 0x61 = HDMI-A (loc 0, Hotplug A)
        let conns = [0x0001_0346, 0x0000_1146, 0x0000_2246, 0x0000_1061];
        let img = make_image(&entries, &[(0, &conn_table(&conns))], None, None);
        let board = BoardOutputs::enumerate(&img, 64).expect("valid consumer DCB");
        assert!(!board.is_headless());
        assert_eq!(board.output_count(), 4);
        assert_eq!(board.connector_count(), 4);
        let conn0 = board.get(0).unwrap().connector.unwrap();
        assert!(board.get(0).unwrap().is_dp());
        assert_eq!(conn0.connector_type, 0x46);
        assert_eq!(conn0.location, 3);
        assert_eq!(conn0.hotplug_mask, 0x04);
        let conn3 = board.get(3).unwrap().connector.unwrap();
        assert!(board.get(3).unwrap().is_tmds());
        assert_eq!(conn3.connector_type, 0x61);
        assert_eq!(conn3.location, 0);
        assert_eq!(conn3.hotplug_mask, 0x01);
        assert_eq!(
            board.validate_heads(&DisplayProfile::for_family(ArchFamily::Ampere)),
            Ok(())
        );
    }

    #[test]
    fn skips_type_f_and_stops_on_type_e() {
        let entries = [
            (dcb_path(6, 0, 0x1, 0, 0x1), 0x10), // DP
            (0x0000_000f, 0),                    // Skip (0xf)
            (dcb_path(2, 1, 0x2, 1, 0x2), 0x10), // TMDS
            (0x0000_000e, 0),                    // EOL (0xe)
            (dcb_path(6, 2, 0x4, 2, 0x4), 0x10), // after EOL — must not be read
        ];
        let img = make_image(&entries, &[], None, None);
        let board = BoardOutputs::enumerate(&img, 64).expect("valid DCB");
        assert_eq!(board.output_count(), 2);
        assert!(board.get(0).unwrap().is_dp());
        assert!(board.get(1).unwrap().is_tmds());
    }

    #[test]
    fn headless_and_invalid_images_are_rejected() {
        let entries = [(0x0000_000e, 0)];
        let img = make_image(&entries, &[], None, None);
        let board = BoardOutputs::enumerate(&img, 64).expect("valid headless DCB");
        assert!(board.is_headless());
        assert_eq!(board.output_count(), 0);

        let zeros = [0u8; 64];
        assert_eq!(
            BoardOutputs::enumerate(&zeros, 64),
            Err(NV_ERR_INVALID_OFFSET)
        );
        assert_eq!(
            BoardOutputs::enumerate(&zeros, 0),
            Err(NvStatus::INVALID_DATA)
        );

        // Bad signature.
        let mut bad = make_image(&entries, &[], None, None);
        bad[70] ^= 0xff;
        assert_eq!(
            BoardOutputs::enumerate(&bad, 64),
            Err(NvStatus::INVALID_DATA)
        );

        // Head 3 claimed on a 2-head profile -> INVALID_STATE.
        let entries = [(dcb_path(6, 0, 0x8, 0, 0x1), 0x10)];
        let img2 = make_image(&entries, &[], None, None);
        let board = BoardOutputs::enumerate(&img2, 64).expect("valid DCB");
        let mut two_head = DisplayProfile::for_family(ArchFamily::Turing);
        two_head.max_heads = 2;
        assert_eq!(board.validate_heads(&two_head), Err(NV_ERR_INVALID_STATE));

        // More than MAX_BOARD_OUTPUTS usable entries -> BUFFER_TOO_SMALL.
        let mut many = [(0u32, 0u32); MAX_BOARD_OUTPUTS + 1];
        for (i, slot) in many.iter_mut().enumerate() {
            *slot = (dcb_path(6, (i & 0xf) as u32, 0x1, 0, 0x1), 0x10);
        }
        let img3 = make_image(&many, &[], None, None);
        assert_eq!(
            BoardOutputs::enumerate(&img3, 64),
            Err(NV_ERR_BUFFER_TOO_SMALL)
        );
    }

    /// GB203-style desktop board (RTX 5080/5070 Ti class): 3 DisplayPort connectors
    /// (each with a DP + TMDS entry) + 1 HDMI, CCB 4.1 routing, GPIO 4.1 HPD pins.
    /// Entry values mirror the structure documented for the real GB203 VBIOS in the
    /// Linux `enumerates_real_gb203_rtx5080_desktop_dcb` test (synthesized here; no
    /// VBIOS blob is copied into this repo).
    #[test]
    fn gb203_style_board_with_ccb41_and_gpio41() {
        // (dev_type, conn, or_mask, sor_link_mask, ccb_slot)
        let outs: [(u32, u32, u32, u32, u32); 7] = [
            (6, 0, 0x2, 2, 6), // DP conn 0
            (2, 0, 0x2, 2, 6), // TMDS partner conn 0
            (6, 1, 0x2, 1, 5), // DP conn 1
            (2, 1, 0x2, 1, 5), // TMDS partner conn 1
            (6, 2, 0x1, 2, 4), // DP conn 2
            (2, 2, 0x1, 2, 4), // TMDS partner conn 2
            (2, 3, 0x1, 1, 3), // HDMI conn 3
        ];
        let mut entries = [(0u32, 0u32); 8];
        for (i, &(dev, conn, or, link, ccb)) in outs.iter().enumerate() {
            entries[i] = (dcb_path(dev, ccb, 0xf, conn, or), (link & 0x3) << 4);
        }
        entries[7] = (0x0000_000e, 0); // EOL
                                       // Connector table: types 0x46 (DP) loc i hotplug bit, 0x61 (HDMI-A).
                                       // Connector table: type 0x46 (DP) / 0x61 (HDMI-A), location i, hotplug bit
                                       // A=raw bit 12, B=13, C=16, D=17 -> hotplug_mask 0x08/0x04/0x02/0x01.
        let conns = [0x0002_0846u32, 0x0001_0446, 0x0000_2246, 0x0000_1161];
        // CCB 4.1: ver 0x41, hdr 6, cnt 7, sz 4; slot i: i2c_port = (i+3) & 0x1f, aux = i, speed 8.
        let mut ccb = std::vec![0x41u8, 6, 7, 4, 0, 0];
        for i in 0..7u32 {
            let i2c = (i + 3) & 0x1f;
            let aux = i & 0x1f;
            let w = i2c | (aux << 5) | (8u32 << 28);
            ccb.extend_from_slice(&w.to_le_bytes());
        }
        // GPIO 4.1: ver 0x41, hdr 4, cnt 4, sz 6; HOTPLUG_A..D on pins 0..3, on_data=1.
        let mut gpio = std::vec![0x41u8, 4, 4, 6];
        for (i, func) in [0x07u8, 0x08, 0x51, 0x52].iter().enumerate() {
            let w0 = (i as u32) | ((*func as u32) << 8);
            let w1 = 1u16 << 6; // on_data = 1 -> active high
            gpio.extend_from_slice(&w0.to_le_bytes());
            gpio.extend_from_slice(&w1.to_le_bytes());
        }
        let img = make_image(
            &entries,
            &[(0, &conn_table(&conns))],
            Some((160, &ccb)),
            Some((240, &gpio)),
        );

        let info = BoardDisplayInfo::parse(&img, 64).expect("valid GB203-style DCB");
        assert_eq!(info.outputs.output_count(), 7);
        assert_eq!(info.outputs.connector_count(), 4);
        assert!(info.ccb_present);
        assert_eq!(info.supported_display_mask(), 0x7f);
        assert_eq!(info.ddc_display_mask(), 0x7f);
        // CCB slot 6 (output 0/1): i2c = 9 % 0x1f = 9? -> (6+3)&0x1f = 9, aux = 6.
        assert_eq!(info.pmgr_i2c_port_for_output(0), Some(9));
        assert_eq!(info.aux_port_for_output(0), Some(6));
        // CCB slot 3 (HDMI output 6): i2c = 6, aux = 3.
        assert_eq!(info.pmgr_i2c_port_for_output(6), Some(6));
        assert_eq!(info.aux_port_for_output(6), Some(3));
        assert_eq!(info.or_protocol_for_output(0), SOR_PROTOCOL_DP_B); // link 2
        assert_eq!(info.or_protocol_for_output(2), SOR_PROTOCOL_DP_A); // link 1
        assert_eq!(info.or_protocol_for_output(6), SOR_PROTOCOL_SINGLE_TMDS_A);
        // HPD: conn 0 hotplug_mask bit 3 (0x08) -> HOTPLUG_D slot 3 -> pin 3, active high.
        let hpd0 = info.hpd_gpio_for_output(0).expect("HPD for output 0");
        assert!(hpd0.valid);
        assert_eq!(hpd0.pin, 3);
        assert!(!hpd0.active_low);
        // conn 3 (HDMI) hotplug_mask = 0x01 -> HOTPLUG_A slot 0 -> pin 0.
        let hpd6 = info.hpd_gpio_for_output(6).expect("HPD for output 6");
        assert_eq!(hpd6.pin, 0);
        assert_eq!(info.boot_display_mask(), 0);
        assert_eq!(
            info.outputs
                .validate_heads(&DisplayProfile::for_family(ArchFamily::Blackwell2)),
            Ok(())
        );
    }

    #[test]
    fn ccb40_i2c_and_aux_access_entries_decode() {
        // CCB 4.0 entries: 0x05000080 = I2C port 0 speed code 8 (300 kHz), 0x06000d00 = AUX 0.
        let e_i2c = DcbI2cEntry::decode(0x0500_0080);
        assert_eq!(e_i2c.pmgr_i2c_port(), Some(0));
        assert_eq!(e_i2c.aux_port(), None);
        assert_eq!(e_i2c.speed_khz, 300);
        let e_aux = DcbI2cEntry::decode(0x0600_0d00);
        assert_eq!(e_aux.aux_port(), Some(0));
        assert_eq!(e_aux.pmgr_i2c_port(), None);
        assert_eq!(e_aux.speed_khz, 0);
        let e_unused = DcbI2cEntry::decode(0xff00_0000);
        assert!(e_unused.is_unused());
        assert_eq!(e_unused.aux_port(), None);
        assert_eq!(e_unused.pmgr_i2c_port(), None);
        // CCB 4.1 unused sentinel 0x0000_03ff.
        let e41 = DcbI2cEntry::decode_v41(0x0000_03ff);
        assert!(e41.is_unused());
        assert!(DcbI2cEntry::decode_for_version(0x41, 0x0000_03ff).is_unused());
        assert_eq!(
            DcbI2cEntry::decode_for_version(0x40, 0x0500_0080).speed_khz,
            300
        );
    }

    #[test]
    fn ccb_present_vs_absent_routing_fallback() {
        // No CCB: DP output falls back to i2c_port as AUX port; TMDS gets PMGR I2C only.
        let entries = [
            (dcb_path(6, 2, 0x1, 0, 0x1), 0x10),
            (dcb_path(2, 5, 0x2, 1, 0x2), 0x10),
            (0x0000_000e, 0),
        ];
        let img = make_image(&entries, &[], None, None);
        let info = BoardDisplayInfo::parse(&img, 64).unwrap();
        assert!(!info.ccb_present);
        assert_eq!(info.aux_port_for_output(0), Some(2));
        assert_eq!(info.pmgr_i2c_port_for_output(0), Some(2));
        assert_eq!(info.aux_port_for_output(1), None);
        assert_eq!(info.pmgr_i2c_port_for_output(1), Some(5));
        assert_eq!(info.ddc_display_mask(), 0x3);
        assert_eq!(info.aux_port_mask(), 0x04);
        assert_eq!(info.dpy_mask_for_aux_port(2), 0x1);

        // Present-but-all-unused CCB 4.1: routing accessors return None, mask 0.
        let ccb_all_unused: [u8; 10] = [0x41, 6, 1, 4, 0, 0, 0xff, 0x03, 0x00, 0x00];
        let img2 = make_image(&entries, &[], Some((160, &ccb_all_unused)), None);
        let info2 = BoardDisplayInfo::parse(&img2, 64).unwrap();
        assert!(info2.ccb_present);
        assert_eq!(info2.aux_port_for_output(0), None);
        assert_eq!(info2.pmgr_i2c_port_for_output(0), None);
        assert_eq!(info2.ddc_display_mask(), 0);
    }

    #[test]
    fn gpio_table_version_size_guards() {
        let entries = [(dcb_path(6, 0, 0x1, 0, 0x1), 0x10), (0x0000_000e, 0)];
        // Reject unsupported (ver, size) pairs.
        for (ver, sz) in [(0x41u8, 4u8), (0x40, 5), (0x40, 6), (0x42, 6)] {
            let mut gpio = [0u8; 16];
            gpio[0] = ver;
            gpio[1] = 4;
            gpio[2] = 1;
            gpio[3] = sz;
            let img = make_image(&entries, &[], None, Some((240, &gpio)));
            assert_eq!(
                BoardDisplayInfo::parse(&img, 64),
                Err(NV_ERR_INVALID_OFFSET),
                "GPIO ver=0x{ver:02x} sz={sz} must be rejected"
            );
        }
        // Accept valid pairs.
        for (ver, sz) in [(0x40u8, 4u8), (0x41, 5), (0x41, 6)] {
            let mut gpio = [0u8; 16];
            gpio[0] = ver;
            gpio[1] = 4;
            gpio[2] = 1;
            gpio[3] = sz;
            let img = make_image(&entries, &[], None, Some((240, &gpio)));
            assert!(
                BoardDisplayInfo::parse(&img, 64).is_ok(),
                "GPIO ver=0x{ver:02x} sz={sz} must be accepted"
            );
        }
    }

    #[test]
    fn connector_and_gpio_entry_decoders_match_spec_bit_layout() {
        // Connector: type=0x46, loc=3 (bits 11:8), Hotplug C (bits 16..17 = 1 -> bit 2).
        let conn = DcbConnectorEntry::decode(0x0001_0346);
        assert_eq!(conn.connector_type, 0x46);
        assert_eq!(conn.location, 3);
        assert_eq!(conn.hotplug_mask, 0x04);
        assert!(!conn.dp2tmds_dongle);
        // Hotplug A+B via bits 12..13 = 0b11 -> mask 0x03; lcd_id bits 30:28.
        let conn2 = DcbConnectorEntry::decode(0x5000_3061);
        assert_eq!(conn2.hotplug_mask, 0x03);
        assert_eq!(conn2.lcd_id, 5);
        assert!(DcbConnectorEntry::decode(0x0000_00ff).is_skip());

        // GPIO 4.0: function 0x07 (HOTPLUG_A), pin 5, on_data=1 (bit 29).
        let g = DcbGpioEntry::decode_v40((5) | (0x07 << 8) | (1 << 29)).unwrap();
        assert_eq!(g.pin, 5);
        assert_eq!(g.function, 0x07);
        assert_eq!(g.on_data, 1);
        assert_eq!(DcbGpioEntry::decode_v40(0x0000_ff00), None);
        // GPIO 4.1: function 0x51, pin 7, on_data=1 (w1 bit 6).
        let g1 = DcbGpioEntry::decode_v41(7 | (0x51 << 8), 1 << 6).unwrap();
        assert_eq!(g1.pin, 7);
        assert_eq!(g1.function, 0x51);
        assert_eq!(g1.on_data, 1);
    }
}
