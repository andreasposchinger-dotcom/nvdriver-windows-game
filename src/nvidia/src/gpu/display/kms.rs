//! NvDisplay / EVO KMS core: vblank interrupt arm & service, pushbuffer flip
//! commit, hardware LOADV counters, and EDID 1.4 preferred-mode parsing.
//!
//! Ported from `nvdriver/src/nvidia/src/gpu/display_kms.rs` (EVT-space vblank,
//! EVO v02_01–v02_08 head IRQs, LOADV, `commit_core_flip`, EDID DTD) plus the
//! RM_INTR-space vblank path and v05_01/v05_02 interrupt policy from
//! `nvdriver/src/nvidia/kernel/ga10x_events.rs` (`ack_disp`) and
//! `gpu/chip_arch.rs` (`PDISP_HEAD_TIMING_EN_BASE` / `PDISP_HEAD_TIMING_EN1_BASE`
//! / `PDISP_FE_INTR_RETRIGGER_LOW`). All MMIO goes through the safe
//! [`MmioAccess`] trait; a bad read (`u32::MAX` or a `0xbad*_0000` PRI fault word)
//! maps to [`NV_ERR_GPU_IS_LOST`]. `#![forbid(unsafe_code)]`, no_std.

use super::arch::DisplayProfile;
use crate::gpu::MmioAccess;
use nv_win_abi::NvStatus;

/// `NV_ERR_GPU_IS_LOST` (`0x0f`) — not part of the shared `nv_win_abi` set.
pub const NV_ERR_GPU_IS_LOST: NvStatus = NvStatus(0x0f);

/// Standard DDC2B I2C 7-bit address for monitor EDID EEPROM.
pub const DDC_EDID_I2C_ADDR: u8 = 0x50;
/// Standard EDID 1.4 base block length.
pub const EDID_BLOCK_BYTES: usize = 128;

/// Maximum NvDisplay heads (GB203 has 4).
pub const MAX_DISP_HEADS: u32 = 4;

// ---- NVDisplay event-space (EVT) registers ----

/// `NV_PDISP_FE_EVT_STAT_HEAD_TIMING(head)` (`0x611800 + 4*head`), W1C.
pub const NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE: u32 = 0x0061_1800;
/// `NV_PDISP_FE_EVT_EN_HEAD_TIMING(head)` (`0x611a00 + 4*head`).
pub const NV_PDISP_FE_EVT_EN_HEAD_TIMING_BASE: u32 = 0x0061_1a00;
/// EVT-space head-timing bit 0: vblank / end-of-active-scanout (`LAST_DATA`).
pub const HEAD_TIMING_LAST_DATA_BIT: u32 = 1 << 0;
/// EVT-space head-timing bit 1: RG line A.
pub const HEAD_TIMING_RG_LINE_A_BIT: u32 = 1 << 1;
/// `NV_PDISP_FE_EVT_STAT_AWAKEN_WIN` (flip-completion per window).
pub const NV_PDISP_FE_EVT_STAT_AWAKEN_WIN: u32 = 0x0061_1858;
/// `NV_PDISP_FE_EVT_STAT_AWAKEN_OTHER` (bit 0 = Core channel).
pub const NV_PDISP_FE_EVT_STAT_AWAKEN_OTHER: u32 = 0x0061_185c;
/// `NV_PDISP_FE_EVT_STAT_WIN_SEM` (window semaphore).
pub const NV_PDISP_FE_EVT_STAT_WIN_SEM: u32 = 0x0061_1868;

// ---- NVDisplay RM_INTR-space (masked status + enables) ----

/// `NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING(head)` (`0x611c00 + 4*head`), read-only
/// masked status: bit 1 = `LAST_DATA` VBLANK, bit 2 = `RG_VBLANK`, bits 5..6 =
/// `RG_LINE_A/B`, bits 16..21 = `RG_SEM[0..5]`. W1C clear happens in EVT space.
pub const NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING_BASE: u32 = 0x0061_1c00;
/// `NV_PDISP_FE_RM_INTR_STAT_CTRL_DISP` (`0x611c30`): bit 8 = AWAKEN, bit 9 = WIN_SEM.
pub const NV_PDISP_FE_RM_INTR_STAT_CTRL_DISP: u32 = 0x0061_1c30;
/// `NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING(head)` (`0x611d80 + 4*head`, v04_00..v05_01).
pub const NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING_BASE: u32 = 0x0061_1d80;
/// `NV_PDISP_FE_RM_INTR_EN1_HEAD_TIMING(head)` (`0x611ef0 + 4*head`, v05_02+ Blackwell).
pub const NV_PDISP_FE_RM_INTR_EN1_HEAD_TIMING_BASE: u32 = 0x0061_1ef0;
/// `NV_PDISP_FE_INTR_RETRIGGER(DISP_INTERRUPT_VECTOR_LOW_LATENCY)` (`0x611f34`,
/// v05_01+ Blackwell): pulse `1` after servicing `DISP_LOW` so subsequent
/// VBLANK/AWAKEN/WIN_SEM edges fire.
pub const NV_PDISP_FE_INTR_RETRIGGER_LOW: u32 = 0x0061_1f34;
/// RM_INTR-space head-timing bit 1 = `LAST_DATA` VBLANK.
pub const PDISP_HEAD_TIMING_VBLANK_BIT: u32 = 0x2;
/// RM_INTR-space head-timing bit 2 = `RG_VBLANK`.
pub const PDISP_HEAD_TIMING_RG_VBLANK_BIT: u32 = 0x4;
/// RM_INTR-space head-timing bits 5..6 = `RG_LINE_A/B`.
pub const PDISP_HEAD_TIMING_RG_LINE_MASK: u32 = 0x60;
/// RM_INTR-space head-timing bits 16..21 = `RG_SEM[0..5]`.
pub const PDISP_HEAD_TIMING_RG_SEM_MASK: u32 = 0x003f_0000;
/// `NV_PDISP_FE_EVT_DISPATCH` WIN_SEM pending bit (in `0x611a00` upper byte).
pub const PDISP_EVT_EN_OTHER_WIN_SEM_BIT: u32 = 0x0400_0000;

// ---- EVO (Maxwell/Pascal v02_01–v02_08) display RM interrupt registers ----

/// `NV_PDISP_EVO_DSI_RM_INTR_DISPATCH` (`0x610088`): bit `24 + head` = head pending.
pub const NV_PDISP_EVO_DSI_RM_INTR_DISPATCH: u32 = 0x0061_0088;
/// Head bit shift inside the EVO dispatch register.
pub const EVO_INTR_DISPATCH_HEAD_SHIFT: u32 = 24;
/// `NV_PDISP_EVO_DSI_RM_INTR_HEAD(head)` (`0x6100bc + head*0x800`), W1C.
pub const NV_PDISP_EVO_DSI_RM_INTR_HEAD_BASE: u32 = 0x0061_00bc;
/// `NV_PDISP_EVO_DSI_RM_INTR_EN0_HEAD(head)` (`0x6100c0 + head*0x800`).
pub const NV_PDISP_EVO_DSI_RM_INTR_EN0_HEAD_BASE: u32 = 0x0061_00c0;
/// EVO per-head register stride.
pub const EVO_HEAD_REG_STRIDE: u32 = 0x0800;
/// EVO head interrupt bit 0 = VBLANK.
pub const EVO_INTR_HEAD_VBLANK_BIT: u32 = 1 << 0;
/// EVO head interrupt bit 29 = PMU RG line.
pub const EVO_INTR_HEAD_PMU_RG_LINE_BIT: u32 = 1 << 29;
/// EVO head interrupt bit 31 = RM RG line.
pub const EVO_INTR_HEAD_RM_RG_LINE_BIT: u32 = 1 << 31;
/// `NV_PDISP_EVO_PIPE_IN_LOADV_COUNTER(head)` (`0x616118 + head*0x800`) —
/// hardware vblank frame counter.
pub const NV_PDISP_EVO_PIPE_IN_LOADV_COUNTER_BASE: u32 = 0x0061_6118;

// ---- Pushbuffer PUT/GET ----

/// NvDisplay Core channel pushbuffer PUT (`_nv040100rm`: `0x680000`).
pub const NV_PDISP_CORE_PUT: u32 = 0x0068_0000;
/// NvDisplay Core channel pushbuffer GET (`0x680004`).
pub const NV_PDISP_CORE_GET: u32 = 0x0068_0004;
/// Legacy EVO Core channel PUT (`_nv040098rm`: `0x640000`).
pub const NV_PDISP_EVO_CORE_PUT: u32 = 0x0064_0000;
/// Legacy EVO Core channel GET (`0x640004`).
pub const NV_PDISP_EVO_CORE_GET: u32 = 0x0064_0004;

/// A bad MMIO read word: `u32::MAX` (bus drop) or a `0xbad*_0000` PRI fault word
/// (port of `bar0_poll::is_pri_fault_word`).
pub const fn is_pri_fault_word(v: u32) -> bool {
    v == u32::MAX || (v & 0xfff0_0000) == 0xbad0_0000
}

/// Decoded preferred display mode from a verified 128-byte EDID 1.4 block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdidMode {
    pub manufacturer_id: u16,
    pub product_code: u16,
    pub pixel_clock_khz: u32,
    pub hactive: u16,
    pub hblank: u16,
    pub vactive: u16,
    pub vblank: u16,
    pub refresh_hz: u16,
}

/// Verifies EDID 1.4 header (`00 ff ff ff ff ff ff 00`) and 8-bit checksum, then
/// decodes the first Detailed Timing Descriptor (DTD) at bytes `54..72`.
/// Port of `display_kms::parse_edid_preferred_mode`.
pub fn parse_edid_preferred_mode(edid: &[u8; EDID_BLOCK_BYTES]) -> Result<EdidMode, NvStatus> {
    const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    if edid[0..8] != HEADER {
        return Err(NvStatus::INVALID_DATA);
    }
    let mut sum = 0u8;
    let mut i = 0usize;
    while i < EDID_BLOCK_BYTES {
        sum = sum.wrapping_add(edid[i]);
        i += 1;
    }
    if sum != 0 {
        return Err(NvStatus::INVALID_DATA);
    }

    let manufacturer_id = u16::from_be_bytes([edid[8], edid[9]]);
    let product_code = u16::from_le_bytes([edid[10], edid[11]]);

    // Detailed Timing Descriptor #1 at offset 54.
    let pclk_10khz = u16::from_le_bytes([edid[54], edid[55]]) as u32;
    if pclk_10khz == 0 {
        return Err(NvStatus::INVALID_DATA);
    }
    let pixel_clock_khz = pclk_10khz * 10;
    let hactive = (edid[56] as u16) | (((edid[58] as u16) & 0xf0) << 4);
    let hblank = (edid[57] as u16) | (((edid[58] as u16) & 0x0f) << 8);
    let vactive = (edid[59] as u16) | (((edid[61] as u16) & 0xf0) << 4);
    let vblank = (edid[60] as u16) | (((edid[61] as u16) & 0x0f) << 8);
    if hactive == 0 || vactive == 0 {
        return Err(NvStatus::INVALID_DATA);
    }

    let htotal = u64::from(hactive) + u64::from(hblank);
    let vtotal = u64::from(vactive) + u64::from(vblank);
    let pixels_per_frame = htotal.saturating_mul(vtotal);
    if pixels_per_frame == 0 {
        return Err(NvStatus::INVALID_DATA);
    }
    let refresh_hz = (u64::from(pixel_clock_khz)
        .saturating_mul(1000)
        .saturating_add(pixels_per_frame / 2)
        / pixels_per_frame)
        .min(u64::from(u16::MAX)) as u16;

    Ok(EdidMode {
        manufacturer_id,
        product_code,
        pixel_clock_khz,
        hactive,
        hblank,
        vactive,
        vblank,
        refresh_hz,
    })
}

/// Arms or disarms hardware vblank interrupts for NvDisplay `head` (EVT space,
/// `NV_PDISP_FE_EVT_EN_HEAD_TIMING(head)` bit 0). Port of
/// `display_kms::set_head_vblank_irq`.
pub fn set_head_vblank_irq(
    io: &mut impl MmioAccess,
    head: u8,
    enable: bool,
) -> Result<(), NvStatus> {
    if u32::from(head) >= MAX_DISP_HEADS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let reg = NV_PDISP_FE_EVT_EN_HEAD_TIMING_BASE + u32::from(head) * 4;
    let cur = io.read32(reg);
    if cur == u32::MAX {
        return Err(NV_ERR_GPU_IS_LOST);
    }
    let next = if enable {
        cur | HEAD_TIMING_LAST_DATA_BIT
    } else {
        cur & !HEAD_TIMING_LAST_DATA_BIT
    };
    io.write32(reg, next);
    Ok(())
}

/// Services and W1C-clears pending NvDisplay vblank interrupts across all 4 heads
/// (EVT space). Returns a bitmask of heads that fired vblank. Port of
/// `display_kms::service_vblank_irqs`.
pub fn service_vblank_irqs(io: &mut impl MmioAccess) -> Result<u8, NvStatus> {
    let mut fired = 0u8;
    for head in 0u8..MAX_DISP_HEADS as u8 {
        let stat_reg = NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE + u32::from(head) * 4;
        let stat = io.read32(stat_reg);
        if stat == u32::MAX {
            return Err(NV_ERR_GPU_IS_LOST);
        }
        if (stat & HEAD_TIMING_LAST_DATA_BIT) != 0 {
            io.write32(stat_reg, HEAD_TIMING_LAST_DATA_BIT);
            fired |= 1u8 << head;
        }
    }
    Ok(fired)
}

/// Arms or disarms the NvDisplay head-timing VBLANK (`LAST_DATA`) interrupt in
/// RM_INTR space for `head`, using the arch policy from `profile`:
/// v05_02+ (Blackwell2/GB203) -> `NV_PDISP_FE_RM_INTR_EN1_HEAD_TIMING`
/// (`0x611ef0 + 4*head`), v04_00..v05_01 -> `NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING`
/// (`0x611d80 + 4*head`); the enable bit is `PDISP_HEAD_TIMING_VBLANK_BIT` (0x2).
/// Stale pending bits are W1C-cleared in EVT space first (matching
/// `kheadWriteVblankIntrEnable_KERNEL_v05_02` + `kheadResetPendingLastData_v03_00`).
pub fn set_head_vblank_irq_rm_intr(
    io: &mut impl MmioAccess,
    profile: &DisplayProfile,
    head: u8,
    enable: bool,
) -> Result<(), NvStatus> {
    if !profile.validate_head_index(u32::from(head)) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let h = u32::from(head);
    // Clear any stale pending LAST_DATA in EVT space before touching the enable.
    let evt_stat = NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE + h * 4;
    let evt = io.read32(evt_stat);
    if is_pri_fault_word(evt) {
        return Err(NV_ERR_GPU_IS_LOST);
    }
    if (evt & HEAD_TIMING_LAST_DATA_BIT) != 0 {
        io.write32(evt_stat, HEAD_TIMING_LAST_DATA_BIT);
    }
    let en_reg = profile.vblank_rm_intr_en_reg(h);
    let cur = io.read32(en_reg);
    if is_pri_fault_word(cur) {
        return Err(NV_ERR_GPU_IS_LOST);
    }
    let next = if enable {
        cur | PDISP_HEAD_TIMING_VBLANK_BIT
    } else {
        cur & !PDISP_HEAD_TIMING_VBLANK_BIT
    };
    io.write32(en_reg, next);
    Ok(())
}

/// Services pending NvDisplay head-timing interrupts in RM_INTR space across all
/// heads: reads the read-only masked status `0x611c00 + 4*head`, W1C-clears the
/// fired bits in EVT space (`0x611800 + 4*head`), and returns a bitmask of heads
/// whose VBLANK (`LAST_DATA`, bit 1) fired. Port of `ga10x_events::ack_disp`
/// (head-timing part).
pub fn service_vblank_irqs_rm_intr(io: &mut impl MmioAccess) -> Result<u8, NvStatus> {
    let mut fired = 0u8;
    for head in 0u32..MAX_DISP_HEADS {
        let stat_reg = NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING_BASE + head * 4;
        let s = io.read32(stat_reg);
        if is_pri_fault_word(s) {
            return Err(NV_ERR_GPU_IS_LOST);
        }
        if s == 0 {
            continue;
        }
        let mut clr = 0u32;
        let vb_last = s & PDISP_HEAD_TIMING_VBLANK_BIT;
        if vb_last != 0 {
            clr |= vb_last;
            fired |= 1u8 << head;
        }
        clr |= s
            & (PDISP_HEAD_TIMING_RG_VBLANK_BIT
                | PDISP_HEAD_TIMING_RG_LINE_MASK
                | PDISP_HEAD_TIMING_RG_SEM_MASK);
        if clr != 0 {
            io.write32(NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE + head * 4, clr);
        }
    }
    Ok(fired)
}

/// Pulses `NV_PDISP_FE_INTR_RETRIGGER(1)` (`0x611f34 = 1`) when `profile` requires
/// it (Blackwell v05_01+), so subsequent VBLANK/AWAKEN/WIN_SEM edges fire.
/// Port of `ga10x_events::ack_disp`'s `should_retrigger_disp()` path.
pub fn pulse_disp_retrigger(
    io: &mut impl MmioAccess,
    profile: &DisplayProfile,
) -> Result<(), NvStatus> {
    if profile.has_disp_v05_intr_retrigger() {
        let v = io.read32(NV_PDISP_FE_INTR_RETRIGGER_LOW);
        if is_pri_fault_word(v) {
            return Err(NV_ERR_GPU_IS_LOST);
        }
        io.write32(NV_PDISP_FE_INTR_RETRIGGER_LOW, 1);
    }
    Ok(())
}

/// Full `DISP_LOW` low-latency service for NvDisplay: services RM_INTR-space
/// head-timing interrupts and then pulses the v05_01+ retrigger when required.
/// Returns the vblank-fired head bitmask.
pub fn service_disp_low(
    io: &mut impl MmioAccess,
    profile: &DisplayProfile,
) -> Result<u8, NvStatus> {
    let fired = service_vblank_irqs_rm_intr(io)?;
    pulse_disp_retrigger(io, profile)?;
    Ok(fired)
}

/// Submits a Core display channel flip by advancing `NV_PDISP_CORE_PUT`
/// (must be 4-byte aligned). Port of `display_kms::commit_core_flip`.
pub fn commit_core_flip(io: &mut impl MmioAccess, new_put: u32) -> Result<(), NvStatus> {
    if (new_put & 3) != 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    io.write32(NV_PDISP_CORE_PUT, new_put);
    Ok(())
}

/// Arms or disarms hardware vblank interrupts on Maxwell/Pascal EVO for `head`,
/// clearing any stale pending VBLANK bit in `NV_PDISP_EVO_DSI_RM_INTR_HEAD` before
/// updating `NV_PDISP_EVO_DSI_RM_INTR_EN0_HEAD` while preserving other bits.
/// Port of `display_kms::set_evo_head_vblank_irq`.
pub fn set_evo_head_vblank_irq(
    io: &mut impl MmioAccess,
    head: u8,
    enable: bool,
) -> Result<(), NvStatus> {
    if u32::from(head) >= MAX_DISP_HEADS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let stride = u32::from(head) * EVO_HEAD_REG_STRIDE;
    let stat_reg = NV_PDISP_EVO_DSI_RM_INTR_HEAD_BASE + stride;
    let en_reg = NV_PDISP_EVO_DSI_RM_INTR_EN0_HEAD_BASE + stride;
    let cur = io.read32(en_reg);
    if is_pri_fault_word(cur) {
        return Err(NV_ERR_GPU_IS_LOST);
    }
    io.write32(stat_reg, EVO_INTR_HEAD_VBLANK_BIT);
    let next = if enable {
        cur | EVO_INTR_HEAD_VBLANK_BIT
    } else {
        cur & !EVO_INTR_HEAD_VBLANK_BIT
    };
    io.write32(en_reg, next);
    Ok(())
}

/// Error returned by [`service_evo_vblank_irqs`], preserving any heads whose
/// VBLANK interrupt bit was already W1C-acknowledged before the hardware error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvoVblankError {
    /// Bitmask of heads already W1C-cleared prior to `status`.
    pub acknowledged_heads: u8,
    /// Underlying error (`NV_ERR_GPU_IS_LOST`, ...).
    pub status: NvStatus,
}

/// Services and W1C-clears pending EVO vblank interrupts across heads 0..4,
/// checking `NV_PDISP_EVO_DSI_RM_INTR_DISPATCH` bits `24..=27` before reading each
/// pending head's stat register. Reads all pending status registers before any
/// W1C clear; on a mid-pass write fault, `acknowledged_heads` reports every head
/// already cleared. Port of `display_kms::service_evo_vblank_irqs`.
pub fn service_evo_vblank_irqs(io: &mut impl MmioAccess) -> Result<u8, EvoVblankError> {
    let err = |acknowledged_heads: u8| EvoVblankError {
        acknowledged_heads,
        status: NV_ERR_GPU_IS_LOST,
    };
    let dispatch = io.read32(NV_PDISP_EVO_DSI_RM_INTR_DISPATCH);
    if is_pri_fault_word(dispatch) {
        return Err(err(0));
    }
    let mut pending = 0u8;
    for head in 0u8..MAX_DISP_HEADS as u8 {
        if (dispatch & (1u32 << (EVO_INTR_DISPATCH_HEAD_SHIFT + u32::from(head)))) == 0 {
            continue;
        }
        let stat_reg = NV_PDISP_EVO_DSI_RM_INTR_HEAD_BASE + u32::from(head) * EVO_HEAD_REG_STRIDE;
        let stat = io.read32(stat_reg);
        if is_pri_fault_word(stat) {
            return Err(err(0));
        }
        if (stat & EVO_INTR_HEAD_VBLANK_BIT) != 0 {
            pending |= 1u8 << head;
        }
    }
    let mut acknowledged = 0u8;
    for head in 0u8..MAX_DISP_HEADS as u8 {
        if (pending & (1u8 << head)) == 0 {
            continue;
        }
        let stat_reg = NV_PDISP_EVO_DSI_RM_INTR_HEAD_BASE + u32::from(head) * EVO_HEAD_REG_STRIDE;
        // MmioAccess writes are infallible; emulate the fault path via a poisoned
        // read so callers can still detect a lost GPU before the W1C loop.
        let check = io.read32(NV_PDISP_EVO_DSI_RM_INTR_DISPATCH);
        if is_pri_fault_word(check) {
            return Err(err(acknowledged));
        }
        io.write32(stat_reg, EVO_INTR_HEAD_VBLANK_BIT);
        acknowledged |= 1u8 << head;
    }
    Ok(acknowledged)
}

/// Reads the 32-bit EVO hardware LOADV (vblank frame) counter
/// `NV_PDISP_PIPE_IN_LOADV_COUNTER(head)` (`0x616118 + head*0x800`).
pub fn read_evo_loadv_counter(io: &mut impl MmioAccess, head: u8) -> Result<u32, NvStatus> {
    if u32::from(head) >= MAX_DISP_HEADS {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let v =
        io.read32(NV_PDISP_EVO_PIPE_IN_LOADV_COUNTER_BASE + u32::from(head) * EVO_HEAD_REG_STRIDE);
    if is_pri_fault_word(v) {
        return Err(NV_ERR_GPU_IS_LOST);
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::chip_arch::ArchFamily;

    /// Mock BAR0 register file with an operation log, ported from the Linux
    /// `MockDispRegs` / `MockEvoVblank` test doubles.
    struct MockDispRegs {
        stat: [u32; 4],
        en: [u32; 4],
        rm_stat: [u32; 4],
        rm_en: [u32; 4],
        rm_en1: [u32; 4],
        retrigger: u32,
        put: u32,
        poison: bool,
        log: std::vec::Vec<(u32, u32)>,
    }

    impl MockDispRegs {
        fn new() -> Self {
            Self {
                stat: [0; 4],
                en: [0; 4],
                rm_stat: [0; 4],
                rm_en: [0; 4],
                rm_en1: [0; 4],
                retrigger: 0,
                put: 0,
                poison: false,
                log: std::vec::Vec::new(),
            }
        }
    }

    impl MmioAccess for MockDispRegs {
        fn read32(&self, offset: u32) -> u32 {
            if self.poison {
                return u32::MAX;
            }
            for h in 0..4usize {
                let s = (h as u32) * 4;
                if offset == NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE + s {
                    return self.stat[h];
                }
                if offset == NV_PDISP_FE_EVT_EN_HEAD_TIMING_BASE + s {
                    return self.en[h];
                }
                if offset == NV_PDISP_FE_RM_INTR_STAT_HEAD_TIMING_BASE + s {
                    return self.rm_stat[h];
                }
                if offset == NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING_BASE + s {
                    return self.rm_en[h];
                }
                if offset == NV_PDISP_FE_RM_INTR_EN1_HEAD_TIMING_BASE + s {
                    return self.rm_en1[h];
                }
            }
            match offset {
                NV_PDISP_FE_INTR_RETRIGGER_LOW => self.retrigger,
                NV_PDISP_CORE_PUT => self.put,
                _ => 0,
            }
        }
        fn write32(&mut self, offset: u32, value: u32) {
            self.log.push((offset, value));
            for h in 0..4usize {
                let s = (h as u32) * 4;
                if offset == NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE + s {
                    self.stat[h] &= !value;
                    return;
                }
                if offset == NV_PDISP_FE_EVT_EN_HEAD_TIMING_BASE + s {
                    self.en[h] = value;
                    return;
                }
                if offset == NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING_BASE + s {
                    self.rm_en[h] = value;
                    return;
                }
                if offset == NV_PDISP_FE_RM_INTR_EN1_HEAD_TIMING_BASE + s {
                    self.rm_en1[h] = value;
                    return;
                }
            }
            match offset {
                NV_PDISP_FE_INTR_RETRIGGER_LOW => self.retrigger = value,
                NV_PDISP_CORE_PUT => self.put = value,
                _ => {}
            }
        }
    }

    fn edid_1080p60() -> [u8; EDID_BLOCK_BYTES] {
        // Valid 1920x1080@60Hz (148.5 MHz, hblank=280, vblank=45) EDID 1.4 block.
        let mut edid = [0u8; EDID_BLOCK_BYTES];
        edid[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid[54..56].copy_from_slice(&14850u16.to_le_bytes());
        edid[56] = (1920 & 0xff) as u8;
        edid[57] = (280 & 0xff) as u8;
        edid[58] = (((1920 >> 8) as u8) << 4) | ((280 >> 8) as u8);
        edid[59] = (1080 & 0xff) as u8;
        edid[60] = (45 & 0xff) as u8;
        edid[61] = (((1080 >> 8) as u8) << 4) | ((45 >> 8) as u8);
        let sum: u8 = edid[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        edid[127] = 0u8.wrapping_sub(sum);
        edid
    }

    #[test]
    fn parses_1080p60_edid_and_services_evt_vblank() {
        let edid = edid_1080p60();
        let mode = parse_edid_preferred_mode(&edid).unwrap();
        assert_eq!(mode.hactive, 1920);
        assert_eq!(mode.hblank, 280);
        assert_eq!(mode.vactive, 1080);
        assert_eq!(mode.vblank, 45);
        assert_eq!(mode.pixel_clock_khz, 148_500);
        assert_eq!(mode.refresh_hz, 60);

        let mut regs = MockDispRegs::new();
        regs.stat = [HEAD_TIMING_LAST_DATA_BIT, 0, HEAD_TIMING_LAST_DATA_BIT, 0];
        set_head_vblank_irq(&mut regs, 0, true).unwrap();
        assert_eq!(regs.en[0], HEAD_TIMING_LAST_DATA_BIT);
        let fired = service_vblank_irqs(&mut regs).unwrap();
        assert_eq!(fired, 0b0101);
        assert_eq!(regs.stat[0], 0);
        assert_eq!(regs.stat[2], 0);
        commit_core_flip(&mut regs, 0x40).unwrap();
        assert_eq!(regs.put, 0x40);
        assert_eq!(
            commit_core_flip(&mut regs, 0x41),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(NV_PDISP_CORE_PUT, 0x0068_0000);
        assert_eq!(NV_PDISP_EVO_CORE_PUT, 0x0064_0000);
        // head >= 4 rejected
        assert_eq!(
            set_head_vblank_irq(&mut regs, 4, true),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn edid_rejects_bad_header_checksum_and_zero_active() {
        // Bad header.
        let mut edid = edid_1080p60();
        edid[0] = 0x01;
        assert_eq!(
            parse_edid_preferred_mode(&edid),
            Err(NvStatus::INVALID_DATA)
        );
        // Bad checksum.
        let mut edid = edid_1080p60();
        edid[127] ^= 0xff;
        assert_eq!(
            parse_edid_preferred_mode(&edid),
            Err(NvStatus::INVALID_DATA)
        );
        // Zero active with valid checksum.
        let mut edid = [0u8; EDID_BLOCK_BYTES];
        edid[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid[54..56].copy_from_slice(&14850u16.to_le_bytes());
        let sum: u8 = edid[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        edid[127] = 0u8.wrapping_sub(sum);
        assert_eq!(
            parse_edid_preferred_mode(&edid),
            Err(NvStatus::INVALID_DATA)
        );
        // Zero pclk.
        let mut edid = edid_1080p60();
        edid[54] = 0;
        edid[55] = 0;
        let sum: u8 = edid[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        edid[127] = 0u8.wrapping_sub(sum);
        assert_eq!(
            parse_edid_preferred_mode(&edid),
            Err(NvStatus::INVALID_DATA)
        );
    }

    #[test]
    fn vblank_detects_lost_gpu_on_poisoned_mmio() {
        let mut lost = MockDispRegs::new();
        lost.poison = true;
        assert_eq!(service_vblank_irqs(&mut lost), Err(NV_ERR_GPU_IS_LOST));
        assert_eq!(
            set_head_vblank_irq(&mut lost, 0, true),
            Err(NV_ERR_GPU_IS_LOST)
        );
        assert_eq!(
            service_vblank_irqs_rm_intr(&mut lost),
            Err(NV_ERR_GPU_IS_LOST)
        );
        let bw2 = DisplayProfile::for_chip(ArchFamily::Blackwell2);
        assert_eq!(
            set_head_vblank_irq_rm_intr(&mut lost, &bw2, 0, true),
            Err(NV_ERR_GPU_IS_LOST)
        );
    }

    #[test]
    fn blackwell2_rm_intr_en1_math_and_retrigger() {
        // GB203 (Blackwell2): vblank enable lives at 0x611ef0 + 4*head, bit 0x2.
        let bw2 = DisplayProfile::for_chip(ArchFamily::Blackwell2);
        assert_eq!(bw2.vblank_rm_intr_en_reg(0), 0x0061_1ef0);
        assert_eq!(bw2.vblank_rm_intr_en_reg(3), 0x0061_1efc);
        let ada = DisplayProfile::for_chip(ArchFamily::Ada);
        assert_eq!(ada.vblank_rm_intr_en_reg(2), 0x0061_1d88);

        let mut regs = MockDispRegs::new();
        regs.rm_en1 = [0x40; 4]; // unrelated enable bits preserved
        set_head_vblank_irq_rm_intr(&mut regs, &bw2, 2, true).unwrap();
        assert_eq!(regs.rm_en1[2], 0x42);
        // No stale EVT bit -> no W1C write to EVT_STAT.
        assert!(!regs.log.iter().any(|&(o, _)| o == 0x0061_1808));
        set_head_vblank_irq_rm_intr(&mut regs, &bw2, 2, false).unwrap();
        assert_eq!(regs.rm_en1[2], 0x40);
        // Ada uses the legacy 0x611d80 base.
        set_head_vblank_irq_rm_intr(&mut regs, &ada, 0, true).unwrap();
        assert_eq!(regs.rm_en[0], 0x2);
        assert_eq!(regs.rm_en1[0], 0x40);
        // head out of range rejected.
        assert_eq!(
            set_head_vblank_irq_rm_intr(&mut regs, &bw2, 4, true),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // RM_INTR-space service: masked stat bit 1 fires vblank; W1C in EVT space.
        let mut regs = MockDispRegs::new();
        regs.rm_stat = [0x2, 0, 0x2 | 0x4 | 0x60, 0x003f_0000];
        let fired = service_vblank_irqs_rm_intr(&mut regs).unwrap();
        assert_eq!(fired, 0b0101);
        // EVT_STAT W1C writes: head0=0x2, head2=0x2|0x4|0x60, head3=0x3f0000.
        assert!(regs
            .log
            .contains(&(NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE, 0x2)));
        assert!(regs
            .log
            .contains(&(NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE + 8, 0x66)));
        assert!(regs
            .log
            .contains(&(NV_PDISP_FE_EVT_STAT_HEAD_TIMING_BASE + 12, 0x003f_0000)));

        // service_disp_low pulses 0x611f34 = 1 on Blackwell2 but not on Ada.
        let mut regs = MockDispRegs::new();
        regs.rm_stat = [0x2; 4];
        let fired = service_disp_low(&mut regs, &bw2).unwrap();
        assert_eq!(fired, 0b1111);
        assert_eq!(regs.retrigger, 1);
        let mut regs = MockDispRegs::new();
        service_disp_low(&mut regs, &ada).unwrap();
        assert_eq!(regs.retrigger, 0);
        assert!(!regs
            .log
            .iter()
            .any(|&(o, _)| o == NV_PDISP_FE_INTR_RETRIGGER_LOW));
        // pulse_disp_retrigger directly:
        pulse_disp_retrigger(&mut regs, &bw2).unwrap();
        assert_eq!(regs.retrigger, 1);
    }

    /// Mock EVO register file (dispatch + per-head stat/en + LOADV), ported from
    /// the Linux `MockEvoVblank`.
    struct MockEvoVblank {
        dispatch: u32,
        head_stat: [u32; 4],
        head_en: [u32; 4],
        loadv: [u32; 4],
        poison: bool,
        writes: std::vec::Vec<(u32, u32)>,
    }

    impl MockEvoVblank {
        fn new() -> Self {
            Self {
                dispatch: 0,
                head_stat: [0; 4],
                head_en: [0; 4],
                loadv: [0; 4],
                poison: false,
                writes: std::vec::Vec::new(),
            }
        }
    }

    impl MmioAccess for MockEvoVblank {
        fn read32(&self, offset: u32) -> u32 {
            if self.poison {
                return u32::MAX;
            }
            if offset == NV_PDISP_EVO_DSI_RM_INTR_DISPATCH {
                return self.dispatch;
            }
            for h in 0..4usize {
                let s = (h as u32) * EVO_HEAD_REG_STRIDE;
                if offset == NV_PDISP_EVO_DSI_RM_INTR_HEAD_BASE + s {
                    return self.head_stat[h];
                }
                if offset == NV_PDISP_EVO_DSI_RM_INTR_EN0_HEAD_BASE + s {
                    return self.head_en[h];
                }
                if offset == NV_PDISP_EVO_PIPE_IN_LOADV_COUNTER_BASE + s {
                    return self.loadv[h];
                }
            }
            0
        }
        fn write32(&mut self, offset: u32, value: u32) {
            self.writes.push((offset, value));
            for h in 0..4usize {
                let s = (h as u32) * EVO_HEAD_REG_STRIDE;
                if offset == NV_PDISP_EVO_DSI_RM_INTR_HEAD_BASE + s {
                    self.head_stat[h] &= !value;
                    return;
                }
                if offset == NV_PDISP_EVO_DSI_RM_INTR_EN0_HEAD_BASE + s {
                    self.head_en[h] = value;
                    return;
                }
            }
        }
    }

    #[test]
    fn evo_head_vblank_irq_and_loadv_replay() {
        // [O] GP104 Head 3: INTR_HEAD(3) = 0x6118bc, EN0_HEAD(3) = 0x6118c0,
        // DISPATCH = 0x610088 bit 27, LOADV(3) = 0x617918.
        let mut evo = MockEvoVblank::new();
        evo.dispatch = 0x0800_0100; // HEAD(3) | AWAKEN
        evo.head_stat = [0, 0, 0, 0x0200_0003];
        evo.head_en = [0x40; 4];
        evo.loadv = [0, 0, 0, 42_000];
        assert_eq!(service_evo_vblank_irqs(&mut evo), Ok(1 << 3));
        // Only VBLANK bit 0 was W1C-cleared; bits 1 & 25 stay intact.
        assert_eq!(evo.head_stat[3], 0x0200_0002);
        assert_eq!(
            evo.writes,
            std::vec![(0x0061_18bc, EVO_INTR_HEAD_VBLANK_BIT)]
        );

        // Dispatch without head bits -> nothing pending.
        evo.writes.clear();
        evo.dispatch = 0x0100;
        evo.head_stat = [EVO_INTR_HEAD_VBLANK_BIT; 4];
        assert_eq!(service_evo_vblank_irqs(&mut evo), Ok(0));
        assert!(evo.writes.is_empty());

        // Arm & disarm preserves existing EN0 bit 6 (0x40) and clears stale VBLANK.
        evo.writes.clear();
        set_evo_head_vblank_irq(&mut evo, 3, true).unwrap();
        assert_eq!(evo.head_en[3], 0x41);
        set_evo_head_vblank_irq(&mut evo, 3, false).unwrap();
        assert_eq!(evo.head_en[3], 0x40);
        assert_eq!(
            evo.writes,
            std::vec![
                (0x0061_18bc, 1),
                (0x0061_18c0, 0x41),
                (0x0061_18bc, 1),
                (0x0061_18c0, 0x40),
            ]
        );
        assert_eq!(read_evo_loadv_counter(&mut evo, 3), Ok(42_000));

        // Guard rails.
        assert_eq!(
            set_evo_head_vblank_irq(&mut evo, 4, true),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            read_evo_loadv_counter(&mut evo, 4),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        evo.poison = true;
        assert_eq!(
            service_evo_vblank_irqs(&mut evo),
            Err(EvoVblankError {
                acknowledged_heads: 0,
                status: NV_ERR_GPU_IS_LOST,
            })
        );
        assert_eq!(
            set_evo_head_vblank_irq(&mut evo, 0, true),
            Err(NV_ERR_GPU_IS_LOST)
        );
        assert_eq!(read_evo_loadv_counter(&mut evo, 0), Err(NV_ERR_GPU_IS_LOST));

        // PRI fault word (0xbad*_0000) also counts as lost.
        assert!(is_pri_fault_word(0xbadf_0000));
        assert!(is_pri_fault_word(u32::MAX));
        assert!(!is_pri_fault_word(0x0200_0002));
    }
}
