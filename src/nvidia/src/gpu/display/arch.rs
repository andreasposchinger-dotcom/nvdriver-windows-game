//! Per-architecture display profile table.
//!
//! Ported from `nvdriver/src/nvidia/src/gpu/display.rs` (`DisplayProfile`,
//! `get_display_profile`, `get_display_arch`, opt-display fuse handling) plus
//! `chip_arch.rs` v05_02 interrupt policy. Pure data + `const fn` — no MMIO, no
//! unsafe, `#![forbid(unsafe_code)]`.
//!
//! The `DisplayProfile` is the single source of truth for which RM object
//! classes a given GPU family uses for display (NvDisplay `0xca7x` on Blackwell2 /
//! GB203, `0xc97x` on Blackwell1, `0xc77x` on Hopper/Ada, ...), how many
//! heads/SORs/windows it has, and which vblank interrupt register layout the
//! hardware implements (v05_02+ on Blackwell2 moves vblank enable to
//! `RM_INTR_EN1` at `0x611ef0 + 4*head`).

use super::channels::DispChannelClass;
use crate::gpu::chip_arch::ArchFamily;

/// Display engine family. Mirrors the Linux `DisplayArch`/`DisplayFamily` split:
/// Windows only needs the families that differ in register layout or RM classes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayLayout {
    /// Maxwell1 (GM10x) — EVO v02_01.
    Maxwell1 = 0,
    /// Maxwell2 (GM20x) — EVO v02_05.
    Maxwell2 = 1,
    /// Pascal (GP10x) — EVO v02_05.
    Pascal = 2,
    /// Volta (GV100) — NvDisplay, `0xc37x` classes.
    Volta = 3,
    /// Turing (TU10x) — NvDisplay, `0xc57x` classes.
    Turing = 4,
    /// Ampere (GA10x) — NvDisplay, `0xc67x` classes.
    Ampere = 5,
    /// Hopper (GH100) / Ada (AD10x) — NvDisplay, `0xc77x` classes.
    HopperAda = 6,
    /// Blackwell1 (GB100) — NvDisplay, `0xc97x` classes.
    Blackwell1 = 7,
    /// Blackwell2 (GB202–GB207, incl. GB203 RTX 5070 Ti) / Rubin — NvDisplay,
    /// `0xca7x` classes, v05_02 interrupt layout.
    Blackwell2 = 8,
}

/// Static display capabilities for one GPU family: RM object classes, resource
/// counts, and interrupt-policy flags. All fields are `const` so profiles can be
/// used in const contexts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayProfile {
    pub family: DisplayLayout,
    /// `NvDisp` class (e.g. `0xca70` on Blackwell2).
    pub disp_class: u32,
    /// `DispSfUser` class (e.g. `0xca71`).
    pub sf_user_class: u32,
    /// `DispCapabilities` class (e.g. `0xca73`).
    pub capabilities_class: u32,
    /// `DispCoreChannelDma` class (e.g. `0xca7d`).
    pub core_channel_class: u32,
    /// `DispWindowChannelDma` class (e.g. `0xca7e`).
    pub window_channel_class: u32,
    /// `DispWindowImmChannelPio` class (e.g. `0xca7b`).
    pub window_imm_channel_class: u32,
    /// `DispCursorChannelPio` class (e.g. `0xca7a`).
    pub cursor_channel_class: u32,
    /// `DispOverlayChannelDma` class (`0x0000_917e` — only pre-NvDisplay).
    pub overlay_channel_class: u32,
    /// Maximum heads (e.g. 4 on GB203).
    pub max_heads: u32,
    /// Maximum SORs (e.g. 4 on GB203).
    pub max_sors: u32,
    /// Maximum windows per head (e.g. 8 on Blackwell2).
    pub max_windows: u32,
    /// True for NvDisplay (Volta+); false for EVO (Maxwell/Pascal).
    pub is_nvdisplay: bool,
}

impl DisplayProfile {
    pub const fn for_layout(family: DisplayLayout) -> Self {
        match family {
            DisplayLayout::Maxwell1 => Self {
                family,
                disp_class: 0x0022,
                sf_user_class: 0x0023,
                capabilities_class: 0x0022,
                core_channel_class: 0x0027,
                window_channel_class: 0x002a,
                window_imm_channel_class: 0x002b,
                cursor_channel_class: 0x0040,
                overlay_channel_class: 0x917e,
                max_heads: 4,
                max_sors: 4,
                max_windows: 16,
                is_nvdisplay: false,
            },
            DisplayLayout::Maxwell2 | DisplayLayout::Pascal => Self {
                family,
                disp_class: 0x0027,
                sf_user_class: 0x0023,
                capabilities_class: 0x0027,
                core_channel_class: 0x002d,
                window_channel_class: 0x002e,
                window_imm_channel_class: 0x002b,
                cursor_channel_class: 0x0040,
                overlay_channel_class: 0x917e,
                max_heads: 4,
                max_sors: 4,
                max_windows: 16,
                is_nvdisplay: false,
            },
            DisplayLayout::Volta => Self {
                family,
                disp_class: 0xc370,
                sf_user_class: 0xc371,
                capabilities_class: 0xc373,
                core_channel_class: 0xc37d,
                window_channel_class: 0xc37e,
                window_imm_channel_class: 0xc37b,
                cursor_channel_class: 0xc37a,
                overlay_channel_class: 0x0000,
                max_heads: 4,
                max_sors: 4,
                max_windows: 8,
                is_nvdisplay: true,
            },
            DisplayLayout::Turing => Self {
                family,
                disp_class: 0xc570,
                sf_user_class: 0xc571,
                capabilities_class: 0xc573,
                core_channel_class: 0xc57d,
                window_channel_class: 0xc57e,
                window_imm_channel_class: 0xc57b,
                cursor_channel_class: 0xc57a,
                overlay_channel_class: 0x0000,
                max_heads: 4,
                max_sors: 4,
                max_windows: 8,
                is_nvdisplay: true,
            },
            DisplayLayout::Ampere => Self {
                family,
                disp_class: 0xc670,
                sf_user_class: 0xc671,
                capabilities_class: 0xc673,
                core_channel_class: 0xc67d,
                window_channel_class: 0xc67e,
                window_imm_channel_class: 0xc67b,
                cursor_channel_class: 0xc67a,
                overlay_channel_class: 0x0000,
                max_heads: 4,
                max_sors: 4,
                max_windows: 8,
                is_nvdisplay: true,
            },
            DisplayLayout::HopperAda => Self {
                family,
                disp_class: 0xc770,
                sf_user_class: 0xc771,
                capabilities_class: 0xc773,
                core_channel_class: 0xc77d,
                window_channel_class: 0xc77e,
                window_imm_channel_class: 0xc77b,
                cursor_channel_class: 0xc77a,
                overlay_channel_class: 0x0000,
                max_heads: 4,
                max_sors: 4,
                max_windows: 8,
                is_nvdisplay: true,
            },
            DisplayLayout::Blackwell1 => Self {
                family,
                disp_class: 0xc970,
                sf_user_class: 0xc971,
                capabilities_class: 0xc973,
                core_channel_class: 0xc97d,
                window_channel_class: 0xc97e,
                window_imm_channel_class: 0xc97b,
                cursor_channel_class: 0xc97a,
                overlay_channel_class: 0x0000,
                max_heads: 4,
                max_sors: 4,
                max_windows: 8,
                is_nvdisplay: true,
            },
            DisplayLayout::Blackwell2 => Self {
                family,
                // GB202–GB207 (incl. GB203, RTX 5070 Ti) + Rubin: 0xca70..0xca7e.
                disp_class: 0xca70,
                sf_user_class: 0xca71,
                capabilities_class: 0xca73,
                core_channel_class: 0xca7d,
                window_channel_class: 0xca7e,
                window_imm_channel_class: 0xca7b,
                cursor_channel_class: 0xca7a,
                overlay_channel_class: 0x0000,
                max_heads: 4,
                max_sors: 4,
                max_windows: 8,
                is_nvdisplay: true,
            },
        }
    }

    /// Profile for a chip family. Blackwell2 covers GB202–GB207 and Rubin shares
    /// the v05_02 layout, so both map to `DisplayLayout::Blackwell2`.
    pub const fn for_chip(family: ArchFamily) -> Self {
        Self::for_layout(match family {
            ArchFamily::Maxwell1 => DisplayLayout::Maxwell1,
            ArchFamily::Maxwell2 => DisplayLayout::Maxwell2,
            ArchFamily::Pascal => DisplayLayout::Pascal,
            ArchFamily::Volta => DisplayLayout::Volta,
            ArchFamily::Turing => DisplayLayout::Turing,
            ArchFamily::Ampere => DisplayLayout::Ampere,
            ArchFamily::Hopper | ArchFamily::Ada => DisplayLayout::HopperAda,
            ArchFamily::Blackwell1 => DisplayLayout::Blackwell1,
            ArchFamily::Blackwell2 | ArchFamily::Rubin => DisplayLayout::Blackwell2,
        })
    }

    /// Alias of [`DisplayProfile::for_chip`] taking the chip [`ArchFamily`] directly
    /// (used by the board-outputs enumeration in `outputs.rs`).
    pub const fn for_family(family: ArchFamily) -> Self {
        Self::for_chip(family)
    }

    /// Returns the `DispChannelClass` for an RM display class ID, or `None` if
    /// the class is not a display channel class.
    pub const fn channel_class_of(rm_class: u32) -> Option<DispChannelClass> {
        match DispChannelClass::from_rm_class(rm_class) {
            Ok(c) => Some(c),
            Err(_) => None,
        }
    }

    /// True if `rm_class` is one of this profile's display channel classes.
    pub const fn supports_rm_class(&self, rm_class: u32) -> bool {
        let c = rm_class;
        c == self.disp_class
            || c == self.sf_user_class
            || c == self.capabilities_class
            || c == self.core_channel_class
            || c == self.window_channel_class
            || c == self.window_imm_channel_class
            || c == self.cursor_channel_class
            || (self.overlay_channel_class != 0 && c == self.overlay_channel_class)
            || c == 0xc77f
    }

    /// Bitmask of valid head indices (`(1 << max_heads) - 1`).
    pub const fn head_mask(&self) -> u32 {
        (1u32 << self.max_heads) - 1
    }

    /// Bitmask of valid window indices (`(1 << max_windows) - 1`).
    pub const fn window_mask(&self) -> u32 {
        (1u32 << self.max_windows) - 1
    }

    /// Validates a head index against this profile.
    pub const fn validate_head_index(&self, head: u32) -> bool {
        head < self.max_heads
    }

    /// OPT_DISPLAY fuse register offset (`_nv040140rm` / `bios.c`):
    /// pre-Ampere `0x21c04`, Ampere+ `0x820c04`.
    pub const fn opt_display_fuse_reg(family: ArchFamily) -> u32 {
        match family {
            ArchFamily::Maxwell1
            | ArchFamily::Maxwell2
            | ArchFamily::Pascal
            | ArchFamily::Volta
            | ArchFamily::Turing => 0x0002_1c04,
            ArchFamily::Ampere
            | ArchFamily::Ada
            | ArchFamily::Hopper
            | ArchFamily::Blackwell1
            | ArchFamily::Blackwell2
            | ArchFamily::Rubin => 0x0082_0c04,
        }
    }

    /// True if the OPT_DISPLAY fuse (bit 0) is set, i.e. display engine present.
    pub const fn is_fused_enabled(fuse_value: u32) -> bool {
        fuse_value & 1 != 0
    }

    /// Number of heads reported by `NV_PDISP_FE_CAP_REG0` bits 0..3 for this family
    /// (`count_heads` in Linux `display.rs`). The register encodes `heads - 1` in
    /// bits 0..1 and more heads in bit 2..3 for 4-head parts.
    pub const fn count_heads(cap_reg0: u32) -> u32 {
        (cap_reg0 & 0x3) + 1
    }

    // ---- vblank interrupt policy (chip_arch.rs v05_02, display_kms.rs) ----

    /// True for Blackwell v05_02+ (GB202–GB207 / Blackwell2, and Rubin): vblank
    /// events are delivered through `RM_INTR_EN1` (`0x611ef0 + 4*head`) instead of
    /// the legacy `RM_INTR_EN` (`0x611d80 + 4*head`), and a retrigger pulse at
    /// `0x611f34` is required (v05_01+).
    pub const fn has_disp_v05_intr_retrigger(&self) -> bool {
        matches!(
            self.family,
            DisplayLayout::Blackwell1 | DisplayLayout::Blackwell2
        )
    }

    /// True only on v05_02+ (Blackwell2/Rubin): the vblank *enable* bit lives in
    /// `RM_INTR_EN1` (`0x611ef0 + 4*head`), not `RM_INTR_EN` (`0x611d80 + 4*head`).
    pub const fn uses_disp_v05_vblank_en1(&self) -> bool {
        self.family as u8 == DisplayLayout::Blackwell2 as u8
    }

    /// `RM_INTR` vblank-enable register for `head` per family policy:
    /// v05_02+ -> `0x611ef0 + 4*head` (`NV_PDISP_FE_RM_INTR_EN1_HEAD_TIMING`),
    /// older -> `0x611d80 + 4*head` (`NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING`).
    pub const fn vblank_rm_intr_en_reg(&self, head: u32) -> u32 {
        if self.uses_disp_v05_vblank_en1() {
            super::kms::NV_PDISP_FE_RM_INTR_EN1_HEAD_TIMING_BASE + 4 * head
        } else {
            super::kms::NV_PDISP_FE_RM_INTR_EN_HEAD_TIMING_BASE + 4 * head
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blackwell2_profile_is_ca7x_set() {
        // RTX 5070 Ti = GB203, Blackwell2 (Blackwell2 family in chip_arch).
        let p = DisplayProfile::for_chip(ArchFamily::Blackwell2);
        assert_eq!(p.family, DisplayLayout::Blackwell2);
        assert_eq!(p.disp_class, 0xca70);
        assert_eq!(p.sf_user_class, 0xca71);
        assert_eq!(p.capabilities_class, 0xca73);
        assert_eq!(p.cursor_channel_class, 0xca7a);
        assert_eq!(p.window_imm_channel_class, 0xca7b);
        assert_eq!(p.core_channel_class, 0xca7d);
        assert_eq!(p.window_channel_class, 0xca7e);
        assert_eq!(p.max_heads, 4);
        assert_eq!(p.max_sors, 4);
        assert_eq!(p.max_windows, 8);
        assert!(p.is_nvdisplay);
        // Rubin shares the v05_02 layout.
        assert_eq!(
            DisplayProfile::for_chip(ArchFamily::Rubin),
            DisplayProfile::for_chip(ArchFamily::Blackwell2)
        );
    }

    #[test]
    fn channel_class_of_maps_blackwell2_classes() {
        let p = DisplayProfile::for_chip(ArchFamily::Blackwell2);
        assert_eq!(
            DisplayProfile::channel_class_of(0xca7d),
            Some(DispChannelClass::Core)
        );
        assert_eq!(
            DisplayProfile::channel_class_of(0xca7e),
            Some(DispChannelClass::Window)
        );
        assert_eq!(
            DisplayProfile::channel_class_of(0xca7b),
            Some(DispChannelClass::WindowImm)
        );
        assert_eq!(
            DisplayProfile::channel_class_of(0xca7a),
            Some(DispChannelClass::CursorImm)
        );
        assert_eq!(
            DisplayProfile::channel_class_of(0xc77f),
            Some(DispChannelClass::Any)
        );
        assert_eq!(DisplayProfile::channel_class_of(0x1234), None);
        assert!(p.supports_rm_class(0xca70));
        assert!(p.supports_rm_class(0xca7d));
        assert!(p.supports_rm_class(0xc77f));
        assert!(!p.supports_rm_class(0xc97d)); // Blackwell1 core class not on GB203
        assert!(!p.supports_rm_class(0xc37e));
    }

    #[test]
    fn older_families_have_expected_classes() {
        assert_eq!(DisplayProfile::for_chip(ArchFamily::Ada).disp_class, 0xc770);
        assert_eq!(
            DisplayProfile::for_chip(ArchFamily::Hopper).core_channel_class,
            0xc77d
        );
        assert_eq!(
            DisplayProfile::for_chip(ArchFamily::Ampere).window_channel_class,
            0xc67e
        );
        assert_eq!(
            DisplayProfile::for_chip(ArchFamily::Turing).disp_class,
            0xc570
        );
        assert_eq!(
            DisplayProfile::for_chip(ArchFamily::Volta).sf_user_class,
            0xc371
        );
        assert!(!DisplayProfile::for_chip(ArchFamily::Pascal).is_nvdisplay);
        assert!(DisplayProfile::for_chip(ArchFamily::Ada).is_nvdisplay);
        // Ada is NOT Blackwell2:
        assert_ne!(
            DisplayProfile::for_chip(ArchFamily::Ada),
            DisplayProfile::for_chip(ArchFamily::Blackwell2)
        );
    }

    #[test]
    fn masks_and_head_validation() {
        let p = DisplayProfile::for_chip(ArchFamily::Blackwell2);
        assert_eq!(p.head_mask(), 0xf);
        assert_eq!(p.window_mask(), 0xff);
        assert!(p.validate_head_index(0));
        assert!(p.validate_head_index(3));
        assert!(!p.validate_head_index(4));
    }

    #[test]
    fn opt_display_fuse_offsets_and_parsing() {
        assert_eq!(
            DisplayProfile::opt_display_fuse_reg(ArchFamily::Turing),
            0x0002_1c04
        );
        assert_eq!(
            DisplayProfile::opt_display_fuse_reg(ArchFamily::Blackwell2),
            0x0082_0c04
        );
        assert!(DisplayProfile::is_fused_enabled(1));
        assert!(DisplayProfile::is_fused_enabled(0xff));
        assert!(!DisplayProfile::is_fused_enabled(0));
        assert!(!DisplayProfile::is_fused_enabled(2));
        // FE_CAP_REG0 encodes heads-1 in bits 0..1: 0 -> 1 head, 3 -> 4 heads.
        assert_eq!(DisplayProfile::count_heads(0), 1);
        assert_eq!(DisplayProfile::count_heads(3), 4);
        assert_eq!(DisplayProfile::count_heads(0xffff_fffc), 1);
    }

    #[test]
    fn vblank_interrupt_policy_per_family() {
        let bw2 = DisplayProfile::for_chip(ArchFamily::Blackwell2);
        let bw1 = DisplayProfile::for_chip(ArchFamily::Blackwell1);
        let ada = DisplayProfile::for_chip(ArchFamily::Ada);
        let turing = DisplayProfile::for_chip(ArchFamily::Turing);

        // v05_02+ (Blackwell2 only) uses RM_INTR_EN1 at 0x611ef0 + 4*head.
        assert!(bw2.uses_disp_v05_vblank_en1());
        assert!(!bw1.uses_disp_v05_vblank_en1());
        assert!(!ada.uses_disp_v05_vblank_en1());
        assert_eq!(bw2.vblank_rm_intr_en_reg(0), 0x0061_1ef0);
        assert_eq!(bw2.vblank_rm_intr_en_reg(3), 0x0061_1ef0 + 12);
        // v04..v05_01 use RM_INTR_EN at 0x611d80 + 4*head.
        assert_eq!(ada.vblank_rm_intr_en_reg(0), 0x0061_1d80);
        assert_eq!(turing.vblank_rm_intr_en_reg(2), 0x0061_1d80 + 8);
        assert_eq!(bw1.vblank_rm_intr_en_reg(1), 0x0061_1d80 + 4);
        // Retrigger required on Blackwell (v05_01+), not on Ada/Turing.
        assert!(bw2.has_disp_v05_intr_retrigger());
        assert!(bw1.has_disp_v05_intr_retrigger());
        assert!(!ada.has_disp_v05_intr_retrigger());
        assert!(!turing.has_disp_v05_intr_retrigger());
    }
}
