//! NvDisplay / EVO display channel register & channel-layout tables.
//!
//! Ported from `nvdriver/src/nvidia/src/gpu/display_channels.rs` (`#![no_std]`,
//! `#![forbid(unsafe_code)]`). Pure const tables + `const fn` offset math — no MMIO,
//! no unsafe. Covers the BAR0 PDISP register bases (FE/SOR/SF/IHUB), the per-channel
//! user-area (`PUT`/`GET` pushbuffer window) layout, the RM channel-class mapping
//! (incl. Blackwell `0xca7a..0xca7e`), the EVO/NvDisplay channel-number functions,
//! and the `NV0073` (`NV04_DISPLAY_COMMON`) control IDs used by the RM display API.

use crate::gpu::chip_arch::ArchFamily;
use nv_win_abi::NvStatus;

pub const NV_ERR_INVALID_ARGUMENT: NvStatus = NvStatus(0x1f);
pub const NV_ERR_INVALID_CLASS: NvStatus = NvStatus(0x21);
pub const NV_ERR_INVALID_STATE: NvStatus = NvStatus(0x40);
pub const NV_ERR_NOT_SUPPORTED: NvStatus = NvStatus(0x56);
pub const NV_ERR_GENERIC: NvStatus = NvStatus(0xffff);

/// `NV04_DISPLAY_COMMON` (`0x0073`) and NvDisplay display-sw classes.
pub const NV04_DISPLAY_COMMON: u32 = 0x0073;
pub const NVC372_DISPLAY_SW: u32 = 0xc372;
pub const NVC77F_ANY_CHANNEL: u32 = 0xc77f;

/// BAR0 `NV_PDISP` register bases (identical on GB203 / Blackwell2).
pub mod regs {
    pub const NV_PDISP_FE_PBCLIENT_CONFIG: u32 = 0x0061_0010;
    pub const NV_PDISP_FE_PBCLIENT_ADDR: u32 = 0x0061_0014;
    pub const NV_PDISP_FE_HW_SYS_CAP: u32 = 0x0061_0018;
    pub const NV_PDISP_FE_SW_SYS_CAP: u32 = 0x0061_0020;
    pub const NV_PDISP_FE_SW_MISC_CAPA: u32 = 0x0061_0024;
    pub const NV_PDISP_FE_MISC_CONFIGA: u32 = 0x0061_0034;
    pub const NV_PDISP_FE_HEAD_CTRL_BASE: u32 = 0x0061_0038;
    pub const NV_PDISP_FE_HEAD_CTRL_STRIDE: u32 = 0x0000_0800;
    pub const NV_PDISP_FE_CAP_REG0: u32 = 0x0061_1848;
    pub const NV_PDISP_FE_CAP_REG1: u32 = 0x0061_1400;
    pub const NV_PDISP_FE_CAP_REG2: u32 = 0x0061_1408;
    pub const NV_PDISP_FE_CAP_REG3: u32 = 0x0061_140c;
    pub const NV_PDISP_FE_CAP_REG4: u32 = 0x0000_9080;
    pub const NV_PDISP_FE_SOR_CLK_MUX: u32 = 0x0061_2000;
    pub const NV_PDISP_FE_MISC_CTRL_61206C: u32 = 0x0061_206c;
    pub const NV_PDISP_RG_RASTER_ACTIVE_BASE: u32 = 0x0061_6340;
    pub const NV_PDISP_RG_RASTER_ACTIVE_STRIDE: u32 = 0x0000_0800;
    pub const NV_PDISP_RG_RASTER_V_EXTEND_HEIGHT_BP_BASE: u32 = 0x0061_6360;
    pub const NV_PDISP_RG_RASTER_V_EXTEND_HEIGHT_FP_BASE: u32 = 0x0061_6364;
    pub const NV_PDISP_RG_RASTER_V_EXTEND_MULT_BASE: u32 = 0x0061_63c8;

    pub const NV_PDISP_SF_STRIDE: u32 = 0x0000_0800;
    pub const NV_PDISP_SF_DP_STREAM_CTL_TS_BASE: u32 = 0x0061_c118;
    pub const NV_PDISP_SF_DP_STREAM_CTL_SLOTS_BASE: u32 = 0x0061_c120;
    pub const NV_PDISP_SF_DP_LINKCTL_BASE: u32 = 0x0061_c130;
    pub const NV_PDISP_SF_DP_STREAM_CTL_ALLOC_BASE: u32 = 0x0061_c14c;

    pub const NV_PDISP_SOR_STRIDE: u32 = 0x0000_0800;
    pub const NV_PDISP_SOR_CAP_BASE: u32 = 0x0062_0004;
    pub const NV_PDISP_SOR_SEQ_CTL_BASE: u32 = 0x0062_0018;
    pub const NV_PDISP_SOR_PWR_BASE: u32 = 0x0062_002c;
    pub const NV_PDISP_SOR_SET_CONTROL_BASE: u32 = 0x0062_0030;

    pub const NV_PDISP_IHUB_COMMON_CAPA: u32 = 0x0062_5000;
    pub const NV_PDISP_IHUB_COMMON_CAPB: u32 = 0x0062_5004;
    pub const NV_PDISP_IHUB_COMMON_CAPC: u32 = 0x0062_5008;
    pub const NV_PDISP_IHUB_COMMON_CAPD: u32 = 0x0062_500c;
    pub const NV_PDISP_IHUB_COMMON_CAPE: u32 = 0x0062_5010;

    /// EVO (Maxwell/Pascal) core channel user-area base.
    pub const NV_UDISP_EVO_BASE: u32 = 0x0064_0000;
    /// NvDisplay core channel user-area base (`PUT`/`GET` at `+0x0`/`+0x4`).
    pub const NV_UDISP_NVDISP_CORE_BASE: u32 = 0x0068_0000;
    pub const NV_UDISP_NVDISP_CORE_SIZE: u32 = 0x0001_0000;
    pub const NV_UDISP_NVDISP_NONCORE_BASE: u32 = 0x0068_f000;
    /// EVO `DispSfUser` user-area base.
    pub const NV_UDISP_EVO_SFUSER_BASE: u32 = 0x0069_0000;
    /// NvDisplay `DispSfUser` user-area base (Volta–Blackwell incl. GB203).
    pub const NV_UDISP_NVDISP_SFUSER_BASE: u32 = 0x006f_0000;
    pub const NV_UDISP_BLACKWELL_SFUSER_BASE: u32 = 0x006f_0000;
    /// Per-channel user-area stride (4 KiB page per channel).
    pub const NV_UDISP_CHANNEL_STRIDE: u32 = 0x0000_1000;
}

/// Exact `DISPCHNCLASS` enum matching `nv-kernel.o_binary` `_nv040104rm`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispChannelClass {
    CursorImm = 0,
    OverlayImm = 1,
    Base = 2,
    Core = 3,
    Overlay = 4,
    WindowImm = 5,
    Window = 6,
    Any = 7,
}

impl DispChannelClass {
    /// Maps an RM display channel class ID (`0x917a..0xcc7e`, `0xc77f`) to
    /// `DispChannelClass` with exact parity to `_nv040104rm` (580.178.04),
    /// including the Blackwell `0xca7x` / `0xcb7x` / `0xcc7x` families.
    pub const fn from_rm_class(rm_class: u32) -> Result<Self, NvStatus> {
        match rm_class {
            0x917a | 0xc37a | 0xc57a | 0xc67a | 0xc97a | 0xca7a | 0xcb7a | 0xcc7a => {
                Ok(Self::CursorImm)
            }
            0x917b => Ok(Self::OverlayImm),
            0x927c => Ok(Self::Base),
            0x947d | 0x957d | 0x977d | 0x987d | 0xc37d | 0xc57d | 0xc67d | 0xc77d | 0xc97d
            | 0xca7d | 0xcb7d | 0xcc7d => Ok(Self::Core),
            0x917e => Ok(Self::Overlay),
            0xc37b | 0xc57b | 0xc67b | 0xc97b | 0xca7b | 0xcb7b | 0xcc7b => Ok(Self::WindowImm),
            0xc37e | 0xc57e | 0xc67e | 0xc97e | 0xca7e | 0xcb7e | 0xcc7e => Ok(Self::Window),
            0xc77f => Ok(Self::Any),
            _ => Err(NV_ERR_INVALID_ARGUMENT),
        }
    }

    /// True if this channel class uses a DMA pushbuffer (`is_dma != 0` in `_nv025217rm`).
    pub const fn is_dma(self) -> bool {
        matches!(
            self,
            Self::Core | Self::Base | Self::Overlay | Self::Window | Self::WindowImm
        )
    }
}

/// EVO v02_01 (Maxwell1) channel number, matching `_nv040092rm`.
pub const fn evo_v0201_channel_num(
    class: DispChannelClass,
    instance: u32,
) -> Result<u32, NvStatus> {
    match class {
        DispChannelClass::Core => Ok(0),
        DispChannelClass::Base if instance < 4 => Ok(instance + 1),
        DispChannelClass::Overlay if instance < 4 => Ok(instance + 5),
        DispChannelClass::OverlayImm if instance < 4 => Ok(instance + 9),
        DispChannelClass::CursorImm if instance < 4 => Ok(instance + 13),
        _ => Err(NV_ERR_GENERIC),
    }
}

/// EVO v02_05 (Maxwell2 / Pascal) channel number, matching `_nv040093rm`.
pub const fn evo_v0205_channel_num(
    class: DispChannelClass,
    instance: u32,
) -> Result<u32, NvStatus> {
    match class {
        DispChannelClass::Core => Ok(0),
        DispChannelClass::Base if instance < 4 => Ok(instance + 1),
        DispChannelClass::Overlay if instance < 4 => Ok(instance + 5),
        DispChannelClass::OverlayImm if instance < 4 => Ok(instance + 0x0d),
        DispChannelClass::CursorImm if instance < 4 => Ok(instance + 0x11),
        _ => Err(NV_ERR_INVALID_ARGUMENT),
    }
}

/// NvDisplay v03_00+ (Volta–Blackwell) channel number, matching `_nv040094rm`.
pub const fn nvdisp_v0300_channel_num(
    class: DispChannelClass,
    instance: u32,
    head_mask: u32,
    window_mask: u32,
) -> Result<u32, NvStatus> {
    match class {
        DispChannelClass::Core => Ok(0),
        DispChannelClass::Window => {
            if instance >= 32 {
                Err(NV_ERR_INVALID_ARGUMENT)
            } else if ((window_mask >> instance) & 1) == 0 {
                Err(NV_ERR_NOT_SUPPORTED)
            } else {
                Ok(instance + 1)
            }
        }
        DispChannelClass::WindowImm => {
            if instance >= 32 {
                Err(NV_ERR_INVALID_ARGUMENT)
            } else if ((window_mask >> instance) & 1) == 0 {
                Err(NV_ERR_NOT_SUPPORTED)
            } else {
                Ok(instance + 0x21)
            }
        }
        DispChannelClass::CursorImm => {
            if instance >= 8 {
                Err(NV_ERR_INVALID_ARGUMENT)
            } else if ((head_mask >> instance) & 1) == 0 {
                Err(NV_ERR_NOT_SUPPORTED)
            } else {
                Ok(instance + 0x49)
            }
        }
        DispChannelClass::Any => Ok(0x7f),
        DispChannelClass::OverlayImm | DispChannelClass::Base | DispChannelClass::Overlay => {
            Err(NV_ERR_INVALID_CLASS)
        }
    }
}

/// User-area (pushbuffer / DMA-control) BAR0 offset and mapping size for a display channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispUserArea {
    pub offset: u32,
    pub size: u32,
}

impl DispUserArea {
    /// BAR0 `PUT` register offset within the user area (`+0x0`).
    pub const PUT_OFF: u32 = 0x0;
    /// BAR0 `GET` register offset within the user area (`+0x4`).
    pub const GET_OFF: u32 = 0x4;
}

/// EVO channel user-area offset & size (`_nv040098rm` / `_nv040099rm`):
/// `(channel_num + 0x640) * 0x1000`, size `0x1000`.
pub const fn evo_user_area(channel_num: u32) -> DispUserArea {
    DispUserArea {
        offset: (channel_num + 0x640) * regs::NV_UDISP_CHANNEL_STRIDE,
        size: regs::NV_UDISP_CHANNEL_STRIDE,
    }
}

/// NvDisplay channel user-area offset & size (`_nv040100rm`):
/// - Core (`channel_num == 0`): `offset = 0x680000`, `size = 0x10000`
/// - Non-core (`channel_num > 0`): `offset = (channel_num + 0x68f) * 0x1000`, `size = 0x1000`
pub const fn nvdisp_user_area(class: DispChannelClass, channel_num: u32) -> DispUserArea {
    let offset = if channel_num == 0 {
        regs::NV_UDISP_NVDISP_CORE_BASE
    } else {
        (channel_num + 0x68f) * regs::NV_UDISP_CHANNEL_STRIDE
    };
    let size = match class {
        DispChannelClass::Core => regs::NV_UDISP_NVDISP_CORE_SIZE,
        DispChannelClass::CursorImm | DispChannelClass::WindowImm | DispChannelClass::Window => {
            regs::NV_UDISP_CHANNEL_STRIDE
        }
        _ => 0,
    };
    DispUserArea { offset, size }
}

/// `DispSfUser` BAR0 register base and size for `family` (`_nv005909rm`:
/// EVO at `0x690000`, NvDisplay v03_00+ at `0x6f0000`).
pub const fn disp_sf_user_area(family: ArchFamily) -> DispUserArea {
    let offset = match family {
        ArchFamily::Maxwell1 | ArchFamily::Maxwell2 | ArchFamily::Pascal => {
            regs::NV_UDISP_EVO_SFUSER_BASE
        }
        ArchFamily::Volta
        | ArchFamily::Turing
        | ArchFamily::Ampere
        | ArchFamily::Ada
        | ArchFamily::Hopper
        | ArchFamily::Blackwell1
        | ArchFamily::Blackwell2
        | ArchFamily::Rubin => regs::NV_UDISP_NVDISP_SFUSER_BASE,
    };
    DispUserArea {
        offset,
        size: regs::NV_UDISP_CHANNEL_STRIDE,
    }
}

/// Exact per-SOR register offsets returned by `_nv051392rm` (`NV_PDISP_SOR_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SorRegOffsets {
    pub set_control: u32,
    pub cap: u32,
    pub pwr: u32,
}

impl SorRegOffsets {
    /// Matches `_nv051392rm` bit-for-bit:
    /// `set_control = sor * 0x800 + 0x620030`, `cap = sor * 0x800 + 0x620004`,
    /// `pwr = sor * 0x800 + 0x62002c`.
    pub const fn for_sor(sor_index: u32) -> Self {
        let base = sor_index * regs::NV_PDISP_SOR_STRIDE;
        Self {
            set_control: base + regs::NV_PDISP_SOR_SET_CONTROL_BASE,
            cap: base + regs::NV_PDISP_SOR_CAP_BASE,
            pwr: base + regs::NV_PDISP_SOR_PWR_BASE,
        }
    }
}

/// Computes the updated `NV_PDISP_SOR_SEQ_CTL` (`sor * 0x800 + 0x620018`) value
/// matching `_nv051408rm`: `(cur & 0xf8f8ffff) | ((protocol & 7) << 16) | ((owner & 7) << 24)`.
pub const fn sor_seq_ctl_rmw(current: u32, protocol: u32, owner: u32) -> u32 {
    (current & 0xf8f8_ffff) | ((protocol & 7) << 16) | ((owner & 7) << 24)
}

/// Computes the updated `NV_PDISP_FE_HEAD_CTRL` (`head * 0x800 + 0x610038`) value
/// matching `_nv040167rm` (`val == 0` -> `0x3ff`, else `val & 0xffffff`).
/// Returns `(prev, next)`.
pub const fn head_ctrl_rmw(current: u32, requested: u32) -> (u32, u32) {
    let prev = current & 0x00ff_ffff;
    let next = if requested == 0 {
        (current & 0xff00_0000) | 0x3ff
    } else {
        (current & 0xff00_0000) | (requested & 0x00ff_ffff)
    };
    (prev, next)
}

/// Unpacks `NV_PDISP_RG_RASTER_ACTIVE` (`head * 0x800 + 0x616340`, `_nv040140rm`)
/// into `(active_x, active_y)` = `(raw & 0xffff, raw >> 16)`.
pub const fn unpack_raster_active(raw: u32) -> (u32, u32) {
    (raw & 0xffff, raw >> 16)
}

/// Exact 16-byte PIO display channel alloc params (`NV507A`/`NVC37A`/`NVC37B` etc.,
/// `_nv025217rm`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NvDispPioChannelAllocParams {
    pub channel_instance: u32,
    pub h_object_notify: u32,
    pub p_control: u64,
}

/// Exact 40-byte DMA display channel alloc params (`NV947D`/`NVC37D`/`NVC37E` etc.,
/// `_nv025217rm`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NvDispDmaChannelAllocParams {
    pub channel_instance: u32,
    pub h_object_buffer: u32,
    pub h_object_notify: u32,
    pub offset: u32,
    pub p_control: u64,
    pub flags: u32,
    pub initial_get_put_offset: u32,
    pub h_object_error: u32,
    pub pad: u32,
}

impl NvDispDmaChannelAllocParams {
    /// Extracts the `connectPbAtGrab` flag matching `_nv025217rm`: `((flags >> 1) ^ 1) & 1`.
    pub const fn connect_pb_at_grab(&self) -> bool {
        (((self.flags >> 1) ^ 1) & 1) != 0
    }

    /// Validates pushbuffer backing size against `pb_size_log2` matching `_nv040165rm`:
    /// requires `buffer_size >= (1 << ((pb_size_log2 + 12) & 31)) - 1`.
    pub const fn validate_pb_size(buffer_size: u64, pb_size_log2: u32) -> Result<(), NvStatus> {
        let min_bytes = (1u64 << ((pb_size_log2.wrapping_add(12)) & 31)) - 1;
        if buffer_size < min_bytes {
            Err(NV_ERR_INVALID_ARGUMENT)
        } else {
            Ok(())
        }
    }
}

/// `NV0073_CTRL_CMD_*` control IDs verified against `nv-kernel.o_binary`
/// `.rodata+0x4d984e0` (248 entries).
pub mod ctrl {
    pub const NV0073_CTRL_CMD_SYSTEM_GET_CAPS_V2: u32 = 0x0073_0101;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_NUM_HEADS: u32 = 0x0073_0102;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_SCANLINE: u32 = 0x0073_0103;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_VBLANK_COUNTER: u32 = 0x0073_0104;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_VBLANK_ENABLE: u32 = 0x0073_0105;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_VBLANK_ACTIVE: u32 = 0x0073_0106;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED_DISPLAYS: u32 = 0x0073_0107;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE: u32 = 0x0073_0108;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE_V2: u32 = 0x0073_0109;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_ACTIVE: u32 = 0x0073_010c;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_HEAD_ROUTING_MAP: u32 = 0x0073_010b;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED: u32 = 0x0073_0116;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_INTERNAL_DISPLAYS: u32 = 0x0073_0129;
    pub const NV0073_CTRL_CMD_SPECIFIC_GET_TYPE: u32 = 0x0073_0240;
    pub const NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2: u32 = 0x0073_0245;
    pub const NV0073_CTRL_CMD_SPECIFIC_GET_CONNECTOR_DATA: u32 = 0x0073_0250;
    pub const NV0073_CTRL_CMD_SPECIFIC_GET_PCLK_LIMIT: u32 = 0x0073_028a;
    pub const NV0073_CTRL_CMD_SPECIFIC_GET_ALL_HEAD_MASK: u32 = 0x0073_0287;
    pub const NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO: u32 = 0x0073_028b;
    pub const NV0073_CTRL_CMD_SPECIFIC_GET_VALID_HEAD_WINDOW_ASSIGNMENT: u32 = 0x0073_02ad;
    pub const NV0073_CTRL_CMD_NOTIFY: u32 = 0x0073_02a4;
    pub const NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE: u32 = 0x0073_0273;
    pub const NV0073_CTRL_CMD_SPECIFIC_SET_OD_PACKET: u32 = 0x0073_0288;
    pub const NV0073_CTRL_CMD_SPECIFIC_SET_OD_PACKET_CTRL: u32 = 0x0073_02a9;
    pub const NV0073_CTRL_CMD_SYSTEM_GET_HOTPLUG_UNPLUG_STATE: u32 = 0x0073_0401;
    pub const NV0073_CTRL_CMD_SYSTEM_SET_RG_LINE_CALLBACK: u32 = 0x0073_0402;
    pub const NV0073_CTRL_CMD_DFP_GET_INFO: u32 = 0x0073_1140;

    pub const NV0073_CTRL_DFP_FLAGS_LANE_SINGLE: u32 = 1 << 3;
    pub const NV0073_CTRL_DFP_FLAGS_HDMI_CAPABLE: u32 = 1 << 8;
    pub const NV0073_CTRL_DFP_FLAGS_FORMAT_YCBCR422_CAPABLE: u32 = 1 << 11;
    pub const NV0073_CTRL_DFP_FLAGS_FORMAT_YCBCR444_CAPABLE: u32 = 1 << 12;
    pub const NV0073_CTRL_DFP_FLAGS_HDMI_ALLOWED: u32 = 1 << 14;
    pub const NV0073_CTRL_DFP_FLAGS_LINK_SINGLE: u32 = 1 << 20;

    pub const NV0073_CTRL_CMD_DP_SET_STREAM_CONFIG: u32 = 0x0073_1362;
    pub const NV0073_CTRL_CMD_DP_GET_CAPS: u32 = 0x0073_1369;
    pub const NV0073_CTRL_CMD_DP_SINGLE_HEAD_MULTI_STREAM_MODE: u32 = 0x0073_136c;

    pub const NV0073_CTRL_CMD_SYSTEM_GET_VRR_STATE: u32 = 0x0073_1701;
    pub const NV0073_CTRL_CMD_SYSTEM_SET_VRR_CONTROL: u32 = 0x0073_1702;
    pub const NV0073_CTRL_CMD_SPECIFIC_SET_VRR: u32 = 0x0073_1703;
    pub const NV0073_CTRL_CMD_SYSTEM_ENABLE_VRR_HEAD: u32 = 0x0073_1704;
    pub const NV0073_CTRL_CMD_SYSTEM_DISABLE_VRR_HEAD: u32 = 0x0073_1705;

    pub const HDMI20_TMDS_MAX_PIXEL_CLOCK_KHZ: u32 = 600_000;
    pub const DFP_DEFAULT_PIXEL_CLOCK_KHZ: u32 = 165_000;
}

/// Maximum EDID payload served by `NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2`.
pub const NV0073_MAX_EDID_BYTES: usize = 0x800;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blackwell2_ca7x_classes_map_to_channel_kinds() {
        // GB203 (Blackwell2) display channel classes 0xca7a..0xca7e:
        assert_eq!(
            DispChannelClass::from_rm_class(0xca7d),
            Ok(DispChannelClass::Core)
        );
        assert_eq!(
            DispChannelClass::from_rm_class(0xca7e),
            Ok(DispChannelClass::Window)
        );
        assert_eq!(
            DispChannelClass::from_rm_class(0xca7b),
            Ok(DispChannelClass::WindowImm)
        );
        assert_eq!(
            DispChannelClass::from_rm_class(0xca7a),
            Ok(DispChannelClass::CursorImm)
        );
        assert_eq!(
            DispChannelClass::from_rm_class(0xc77f),
            Ok(DispChannelClass::Any)
        );
        // Older generations still map:
        assert_eq!(
            DispChannelClass::from_rm_class(0xc37d),
            Ok(DispChannelClass::Core)
        );
        assert_eq!(
            DispChannelClass::from_rm_class(0xc67e),
            Ok(DispChannelClass::Window)
        );
        assert_eq!(
            DispChannelClass::from_rm_class(0x927c),
            Ok(DispChannelClass::Base)
        );
        assert_eq!(
            DispChannelClass::from_rm_class(0xdead),
            Err(NV_ERR_INVALID_ARGUMENT)
        );
        assert!(DispChannelClass::Core.is_dma());
        assert!(DispChannelClass::Window.is_dma());
        assert!(!DispChannelClass::CursorImm.is_dma());
    }

    #[test]
    fn nvdisp_channel_numbers_and_user_areas() {
        // Core is channel 0; window 0 -> channel 1; windowImm 0 -> 0x21; cursor 0 -> 0x49.
        assert_eq!(
            nvdisp_v0300_channel_num(DispChannelClass::Core, 0, 0xf, 0xff),
            Ok(0)
        );
        assert_eq!(
            nvdisp_v0300_channel_num(DispChannelClass::Window, 0, 0xf, 0xff),
            Ok(1)
        );
        assert_eq!(
            nvdisp_v0300_channel_num(DispChannelClass::Window, 7, 0xf, 0xff),
            Ok(8)
        );
        assert_eq!(
            nvdisp_v0300_channel_num(DispChannelClass::WindowImm, 0, 0xf, 0xff),
            Ok(0x21)
        );
        assert_eq!(
            nvdisp_v0300_channel_num(DispChannelClass::CursorImm, 3, 0xf, 0xff),
            Ok(0x4c)
        );
        // Window instance not in window_mask -> NOT_SUPPORTED.
        assert_eq!(
            nvdisp_v0300_channel_num(DispChannelClass::Window, 3, 0xf, 0x7),
            Err(NV_ERR_NOT_SUPPORTED)
        );
        // Cursor head not in head_mask -> NOT_SUPPORTED.
        assert_eq!(
            nvdisp_v0300_channel_num(DispChannelClass::CursorImm, 2, 0x3, 0xff),
            Err(NV_ERR_NOT_SUPPORTED)
        );
        assert_eq!(
            nvdisp_v0300_channel_num(DispChannelClass::Base, 0, 0xf, 0xff),
            Err(NV_ERR_INVALID_CLASS)
        );

        // User areas: core channel 0 -> 0x680000 / 0x10000; window ch 1 -> 0x690000 / 0x1000.
        let core = nvdisp_user_area(DispChannelClass::Core, 0);
        assert_eq!(core.offset, 0x0068_0000);
        assert_eq!(core.size, 0x0001_0000);
        let win = nvdisp_user_area(DispChannelClass::Window, 1);
        assert_eq!(win.offset, (1 + 0x68f) * 0x1000);
        assert_eq!(win.offset, 0x0069_0000);
        assert_eq!(win.size, 0x1000);
        let wimm = nvdisp_user_area(DispChannelClass::WindowImm, 0x21);
        assert_eq!(wimm.offset, (0x21 + 0x68f) * 0x1000);
        // EVO: (ch + 0x640) * 0x1000.
        assert_eq!(evo_user_area(0).offset, 0x0064_0000);
        assert_eq!(evo_user_area(1).offset, 0x0064_1000);
        // PUT/GET live at user-area +0x0/+0x4.
        assert_eq!(core.offset + DispUserArea::PUT_OFF, 0x0068_0000);
        assert_eq!(core.offset + DispUserArea::GET_OFF, 0x0068_0004);
    }

    #[test]
    fn sf_user_area_per_family() {
        assert_eq!(
            disp_sf_user_area(ArchFamily::Pascal).offset,
            regs::NV_UDISP_EVO_SFUSER_BASE
        );
        assert_eq!(
            disp_sf_user_area(ArchFamily::Blackwell2).offset,
            regs::NV_UDISP_NVDISP_SFUSER_BASE
        );
        assert_eq!(regs::NV_UDISP_BLACKWELL_SFUSER_BASE, 0x006f_0000);
    }

    #[test]
    fn sor_and_head_register_math() {
        let sor = SorRegOffsets::for_sor(3);
        assert_eq!(sor.set_control, 3 * 0x800 + 0x0062_0030);
        assert_eq!(sor.cap, 3 * 0x800 + 0x0062_0004);
        assert_eq!(sor.pwr, 3 * 0x800 + 0x0062_002c);

        // SOR_SEQ_CTL RMW preserves unrelated bits, sets protocol/owner fields.
        let cur = 0xffff_ffff;
        let next = sor_seq_ctl_rmw(cur, 0x8, 0x2);
        assert_eq!(next, 0xfaf8_ffff); // 0xf8f8_ffff | (2 << 24), protocol nibble cleared
        assert_eq!(sor_seq_ctl_rmw(0, 0x9, 1), (1 << 16) | (1 << 24));

        // HEAD_CTRL RMW: requested 0 -> 0x3ff, else masked value; upper byte preserved.
        let (prev, next) = head_ctrl_rmw(0xaa12_3456, 0);
        assert_eq!(prev, 0x0012_3456);
        assert_eq!(next, 0xaa00_03ff);
        let (prev, next) = head_ctrl_rmw(0xaa12_3456, 0x42);
        assert_eq!(prev, 0x0012_3456);
        assert_eq!(next, 0xaa00_0042);

        assert_eq!(unpack_raster_active(0x0870_0f00), (0x0f00, 0x0870));
    }

    #[test]
    fn dma_alloc_params_layout_and_pb_size_validation() {
        assert_eq!(core::mem::size_of::<NvDispDmaChannelAllocParams>(), 40);
        assert_eq!(core::mem::size_of::<NvDispPioChannelAllocParams>(), 16);
        // `connectPbAtGrab` = `((flags >> 1) ^ 1) & 1` (matches `_nv025217rm`):
        // flags = 0 -> true, flags = 2 -> false.
        let p = NvDispDmaChannelAllocParams {
            flags: 0,
            ..Default::default()
        };
        assert!(p.connect_pb_at_grab());
        let p2 = NvDispDmaChannelAllocParams {
            flags: 2,
            ..Default::default()
        };
        assert!(!p2.connect_pb_at_grab());

        // pb_size_log2 = 0 -> min bytes = (1 << 12) - 1 = 4095.
        assert_eq!(
            NvDispDmaChannelAllocParams::validate_pb_size(4096, 0),
            Ok(())
        );
        assert_eq!(
            NvDispDmaChannelAllocParams::validate_pb_size(4094, 0),
            Err(NV_ERR_INVALID_ARGUMENT)
        );
    }

    #[test]
    fn nv0073_control_ids_match_nv_kernel_rodata() {
        assert_eq!(ctrl::NV0073_CTRL_CMD_SYSTEM_GET_NUM_HEADS, 0x0073_0102);
        assert_eq!(ctrl::NV0073_CTRL_CMD_SYSTEM_GET_SCANLINE, 0x0073_0103);
        assert_eq!(ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2, 0x0073_0245);
        assert_eq!(ctrl::NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE, 0x0073_0108);
        assert_eq!(
            ctrl::NV0073_CTRL_CMD_SYSTEM_GET_HOTPLUG_UNPLUG_STATE,
            0x0073_0401
        );
        assert_eq!(ctrl::NV0073_CTRL_CMD_DP_GET_CAPS, 0x0073_1369);
        assert_eq!(ctrl::NV0073_CTRL_CMD_SPECIFIC_GET_PCLK_LIMIT, 0x0073_028a);
        assert_eq!(ctrl::HDMI20_TMDS_MAX_PIXEL_CLOCK_KHZ, 600_000);
        assert_eq!(NV04_DISPLAY_COMMON, 0x0073);
        assert_eq!(NVC372_DISPLAY_SW, 0xc372);
    }

    #[test]
    fn evo_channel_numbers_match_rm() {
        assert_eq!(evo_v0201_channel_num(DispChannelClass::Core, 0), Ok(0));
        assert_eq!(
            evo_v0201_channel_num(DispChannelClass::CursorImm, 3),
            Ok(16)
        );
        assert_eq!(
            evo_v0205_channel_num(DispChannelClass::CursorImm, 3),
            Ok(0x14)
        );
        assert_eq!(
            evo_v0205_channel_num(DispChannelClass::Base, 4),
            Err(NV_ERR_INVALID_ARGUMENT)
        );
    }
}
