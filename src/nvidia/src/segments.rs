//! WDDM segment roles for the single-member discrete profile.
//!
//! 621.01 1419b3da0 inserts coherent system memory (C0) before the
//! CPU-visible local range (D0). At 1419b577d the ordinary aperture B0
//! aliases C0. This profile has no indexed ranges, C8, D8 or extra B8.
//! Private selector bits, one-based VidMm IDs, zero-based KMT indices
//! and GMMU aperture encodings have separate meanings.

use crate::mmu::Aperture;

pub const COUNT: u32 = 2;
pub const APERTURE: u32 = 1;
pub const LOCAL: u32 = 2;
pub const APERTURE_MASK: u32 = 1 << (APERTURE - 1);
pub const LOCAL_MASK: u32 = 1 << (LOCAL - 1);

/// Segment zero supplies host PFNs in the implicit system segment.
pub const fn gmmu_aperture(segment_id: u32) -> Aperture {
    if segment_id == LOCAL {
        Aperture::Video
    } else {
        Aperture::SystemCoherent
    }
}

/// Preserve the current WPR2/FRTS/heap exclusion pending a complete
/// reservation inventory. The measured stock local limit is different.
pub const fn local_bytes(bar1_bytes: u64) -> u64 {
    if bar1_bytes < 1 << 20 {
        0x1000_0000
    } else if bar1_bytes < 30 << 30 {
        bar1_bytes
    } else {
        30 << 30
    }
}

pub const fn aperture_bytes(measured: Option<u64>) -> u64 {
    match measured {
        Some(bytes) => bytes,
        None => 8 << 30,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selectors {
    pub read: u8,
    pub write: u8,
    pub preferred: u8,
    pub explicit: u8,
}

impl Selectors {
    // 1418c7c9d and 1418c7e97 check the outer header, 1418d62d9
    // validates three full dwords before 1418ca132 reads the low bytes.
    pub fn decode(private: &[u8]) -> Option<Self> {
        if private.len() != 0x24a {
            return None;
        }
        let word = |i: usize| u32::from_le_bytes(private[i..i + 4].try_into().unwrap());
        if word(0) != nv_win_abi::wddm::NVL_ESC_SIGNATURE
            || word(4) >> 16 != 1
            || word(8) != 0x24a
            || word(12) == 0
        {
            return None;
        }
        let (read, write, preferred) = (word(0x72), word(0x76), word(0x7a));
        let combined = read | write | preferred;
        if combined & !0xeb != 0
            || !preferred.is_power_of_two()
            || (word(0x20) & 0x10000 != 0 && combined & 0x80 != 0)
        {
            return None;
        }
        Some(Self {
            read: read as u8,
            write: write as u8,
            preferred: preferred as u8,
            explicit: if word(0x1e6) == 5 { private[0x7e] } else { 0 },
        })
    }

    /// 1418d12a0..13da. In particular, (read=2, write=8) does
    /// not grant write access even though 8 folds to 2.
    pub(crate) fn fold(&mut self) {
        fn fold(s: u8) -> u8 {
            if s & 8 == 0 {
                s
            } else {
                (s & !8) | 2
            }
        }
        self.write = fold(self.write & self.read);
        self.read = fold(self.read);
        self.preferred = fold(self.preferred);
        if self.read == 0 && self.write == 0 {
            self.read = 2;
            self.write = 2;
        }
        if self.preferred == 0 {
            self.preferred = 2;
        }
    }

    pub(crate) fn force(&mut self, value: u8) {
        self.read = value;
        self.write = value;
        self.preferred = value;
    }

    /// 1419389c0, 1418cee60 and 1418d1665. A nonzero explicit ID on
    /// type 5 replaces both masks. A missing provider has no capacity.
    pub fn resolve(self, remove_local: bool) -> Placement {
        let mask = |s: u8| {
            if self.explicit != 0 {
                return match u32::from(self.explicit) {
                    APERTURE => APERTURE_MASK,
                    LOCAL => LOCAL_MASK,
                    _ => 0,
                };
            }
            let mut m = 0;
            if s & 0x6a != 0 {
                m |= APERTURE_MASK;
            }
            if s & 1 != 0 && !remove_local {
                m |= LOCAL_MASK;
            }
            m
        };
        let read = mask(self.read);
        let write = mask(self.write);
        let preferred = self.pack(read & write);
        Placement {
            read,
            write,
            preferred,
            eviction: APERTURE_MASK,
        }
    }

    // 1418cf3f0, 1418cfbd0, 1418d5830. Five 5-bit IDs at a 6-bit
    // pitch. A newly constructed allocation has all direction bits zero.
    // B0 and C0 can name the same ID and both produce entries.
    fn pack(self, eligible: u32) -> u32 {
        let mut bits = 0;
        let mut cursor = 0;
        let mut emit = |selector: u8, promote: bool| {
            let id = match selector {
                1 if eligible & LOCAL_MASK != 0 => LOCAL,
                2 | 8 if eligible & APERTURE_MASK != 0 => APERTURE,
                0x20 | 0x40 => APERTURE,
                _ => return,
            };
            bits |= id << (6 * cursor);
            cursor += 1;
            if promote {
                cursor = cursor.max(2);
            }
        };
        emit(self.preferred, true);
        let rest = self.read & self.write & !self.preferred;
        if rest & 1 != 0 {
            emit(1, true);
        }
        // B8 (0x80) is absent on this provider.
        if rest & 0x2a != 0 {
            emit(2, false);
        }
        if rest & 0x40 != 0 {
            emit(0x40, false);
        }
        if (2..=4).contains(&cursor) {
            bits |= ((bits >> ((cursor - 1) * 6)) & 31) << 24;
        }
        bits
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub read: u32,
    pub write: u32,
    pub preferred: u32,
    pub eviction: u32,
}

impl Placement {
    /// 1418d1855..18ff accepts the first nonzero capacity covering
    /// the allocation. The scan uses the union, unlike the ranking.
    pub fn fits(self, size: u64, local: u64, aperture: u64) -> bool {
        let allowed = self.read | self.write;
        (allowed & APERTURE_MASK != 0 && aperture != 0 && size <= aperture)
            || (allowed & LOCAL_MASK != 0 && local != 0 && size <= local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_private() -> [u8; 0x24a] {
        let mut private = [0u8; 0x24a];
        let word = |private: &mut [u8], i: usize, v: u32| {
            private[i..i + 4].copy_from_slice(&v.to_le_bytes());
        };
        word(&mut private, 0, nv_win_abi::wddm::NVL_ESC_SIGNATURE);
        word(&mut private, 4, 1 << 16);
        word(&mut private, 8, 0x24a);
        word(&mut private, 12, 1);
        private
    }

    fn set_word(private: &mut [u8], i: usize, v: u32) {
        private[i..i + 4].copy_from_slice(&v.to_le_bytes());
    }

    #[test]
    fn segment_constants_are_one_based_ids_with_matching_masks() {
        assert_eq!(COUNT, 2);
        assert_eq!(APERTURE, 1);
        assert_eq!(LOCAL, 2);
        assert_eq!(APERTURE_MASK, 1);
        assert_eq!(LOCAL_MASK, 2);
    }

    #[test]
    fn gmmu_aperture_maps_only_local_to_video() {
        assert_eq!(gmmu_aperture(LOCAL), Aperture::Video);
        assert_eq!(gmmu_aperture(APERTURE), Aperture::SystemCoherent);
        assert_eq!(gmmu_aperture(0), Aperture::SystemCoherent);
        assert_eq!(gmmu_aperture(u32::MAX), Aperture::SystemCoherent);
    }

    #[test]
    fn local_bytes_clamps_below_one_mib_and_above_thirty_gib() {
        assert_eq!(local_bytes(0), 0x1000_0000);
        assert_eq!(local_bytes((1 << 20) - 1), 0x1000_0000);
        assert_eq!(local_bytes(1 << 20), 1 << 20);
        assert_eq!(local_bytes(8 << 30), 8 << 30);
        assert_eq!(local_bytes((30 << 30) - 1), (30 << 30) - 1);
        assert_eq!(local_bytes(30 << 30), 30 << 30);
        assert_eq!(local_bytes(u64::MAX), 30 << 30);
    }

    #[test]
    fn aperture_bytes_uses_measured_or_eight_gib_default() {
        assert_eq!(aperture_bytes(None), 8 << 30);
        assert_eq!(aperture_bytes(Some(0)), 0);
        assert_eq!(aperture_bytes(Some(4 << 30)), 4 << 30);
        assert_eq!(aperture_bytes(Some(u64::MAX)), u64::MAX);
    }

    #[test]
    fn decode_rejects_wrong_length() {
        assert!(Selectors::decode(&[0u8; 0x249]).is_none());
        assert!(Selectors::decode(&[0u8; 0x24b]).is_none());
        assert!(Selectors::decode(&[]).is_none());
    }

    #[test]
    fn decode_rejects_bad_header_fields() {
        let mut private = valid_private();
        set_word(&mut private, 0, 0);
        assert!(Selectors::decode(&private).is_none());

        let mut private = valid_private();
        set_word(&mut private, 4, 2 << 16);
        assert!(Selectors::decode(&private).is_none());

        let mut private = valid_private();
        set_word(&mut private, 8, 0x248);
        assert!(Selectors::decode(&private).is_none());

        let mut private = valid_private();
        set_word(&mut private, 12, 0);
        assert!(Selectors::decode(&private).is_none());
    }

    #[test]
    fn decode_rejects_invalid_selector_bits() {
        let mut private = valid_private();
        set_word(&mut private, 0x72, 0x10);
        assert!(Selectors::decode(&private).is_none());

        let mut private = valid_private();
        set_word(&mut private, 0x7a, 3);
        assert!(Selectors::decode(&private).is_none());

        let mut private = valid_private();
        set_word(&mut private, 0x7a, 0);
        assert!(Selectors::decode(&private).is_none());

        let mut private = valid_private();
        set_word(&mut private, 0x72, 0x80);
        set_word(&mut private, 0x20, 0x10000);
        assert!(Selectors::decode(&private).is_none());
    }

    #[test]
    fn decode_accepts_valid_header_and_reads_selectors() {
        let mut private = valid_private();
        set_word(&mut private, 0x72, 2);
        set_word(&mut private, 0x76, 1);
        set_word(&mut private, 0x7a, 2);
        let s = Selectors::decode(&private).unwrap();
        assert_eq!(s.read, 2);
        assert_eq!(s.write, 1);
        assert_eq!(s.preferred, 2);
        assert_eq!(s.explicit, 0);
    }

    #[test]
    fn decode_reads_explicit_only_on_type_five() {
        let mut private = valid_private();
        set_word(&mut private, 0x7a, 2);
        private[0x7e] = 7;
        set_word(&mut private, 0x1e6, 5);
        assert_eq!(Selectors::decode(&private).unwrap().explicit, 7);

        let mut private = valid_private();
        set_word(&mut private, 0x7a, 2);
        private[0x7e] = 7;
        set_word(&mut private, 0x1e6, 4);
        assert_eq!(Selectors::decode(&private).unwrap().explicit, 0);
    }

    #[test]
    fn decode_allows_bit_seven_without_the_word_20_gate() {
        let mut private = valid_private();
        set_word(&mut private, 0x72, 0x80);
        set_word(&mut private, 0x7a, 2);
        let s = Selectors::decode(&private).unwrap();
        assert_eq!(s.read, 0x80);
    }

    #[test]
    fn fold_maps_bit_three_to_bit_one_and_enforces_nonzero() {
        let mut s = Selectors {
            read: 0,
            write: 0,
            preferred: 0,
            explicit: 0,
        };
        s.fold();
        assert_eq!((s.read, s.write, s.preferred), (2, 2, 2));

        let mut s = Selectors {
            read: 8,
            write: 8,
            preferred: 8,
            explicit: 0,
        };
        s.fold();
        assert_eq!((s.read, s.write, s.preferred), (2, 2, 2));

        let mut s = Selectors {
            read: 0x22,
            write: 0x22,
            preferred: 8,
            explicit: 0,
        };
        s.fold();
        assert_eq!((s.read, s.write, s.preferred), (0x22, 0x22, 2));

        let mut s = Selectors {
            read: 1,
            write: 2,
            preferred: 0,
            explicit: 0,
        };
        s.fold();
        assert_eq!((s.read, s.write, s.preferred), (1, 0, 2));
    }

    #[test]
    fn fold_write_is_masked_by_read_before_folding() {
        let mut s = Selectors {
            read: 0xa,
            write: 8,
            preferred: 2,
            explicit: 0,
        };
        s.fold();
        assert_eq!(s.write, 2);

        let mut s = Selectors {
            read: 2,
            write: 8,
            preferred: 2,
            explicit: 0,
        };
        s.fold();
        assert_eq!(s.write, 0);
        assert_eq!(s.read, 2);

        let mut s = Selectors {
            read: 1,
            write: 8,
            preferred: 2,
            explicit: 0,
        };
        s.fold();
        assert_eq!(s.write, 0);
        assert_eq!(s.read, 1);
    }

    #[test]
    fn force_overwrites_all_direction_selectors() {
        let mut s = Selectors {
            read: 1,
            write: 2,
            preferred: 8,
            explicit: 3,
        };
        s.force(0x40);
        assert_eq!((s.read, s.write, s.preferred), (0x40, 0x40, 0x40));
        assert_eq!(s.explicit, 3);
    }

    #[test]
    fn resolve_explicit_id_replaces_both_masks() {
        let s = Selectors {
            read: 0xff,
            write: 0xff,
            preferred: 0xff,
            explicit: APERTURE as u8,
        };
        let p = s.resolve(false);
        assert_eq!(p.read, APERTURE_MASK);
        assert_eq!(p.write, APERTURE_MASK);
        assert_eq!(p.eviction, APERTURE_MASK);

        let s = Selectors {
            read: 0,
            write: 0,
            preferred: 0,
            explicit: LOCAL as u8,
        };
        let p = s.resolve(true);
        assert_eq!(p.read, LOCAL_MASK);
        assert_eq!(p.write, LOCAL_MASK);

        let s = Selectors {
            read: 0xff,
            write: 0xff,
            preferred: 0xff,
            explicit: 99,
        };
        let p = s.resolve(false);
        assert_eq!(p.read, 0);
        assert_eq!(p.write, 0);
    }

    #[test]
    fn resolve_maps_selector_bits_to_segment_masks() {
        let s = Selectors {
            read: 0x6a,
            write: 0x6a,
            preferred: 2,
            explicit: 0,
        };
        let p = s.resolve(false);
        assert_eq!(p.read, APERTURE_MASK);
        assert_eq!(p.write, APERTURE_MASK);

        let s = Selectors {
            read: 1,
            write: 1,
            preferred: 1,
            explicit: 0,
        };
        let p = s.resolve(false);
        assert_eq!(p.read, LOCAL_MASK);
        assert_eq!(p.write, LOCAL_MASK);

        let s = Selectors {
            read: 1,
            write: 1,
            preferred: 1,
            explicit: 0,
        };
        let p = s.resolve(true);
        assert_eq!(p.read, 0);
        assert_eq!(p.write, 0);

        let s = Selectors {
            read: 0x6b,
            write: 0x6b,
            preferred: 2,
            explicit: 0,
        };
        let p = s.resolve(false);
        assert_eq!(p.read, APERTURE_MASK | LOCAL_MASK);
        assert_eq!(p.write, APERTURE_MASK | LOCAL_MASK);
    }

    #[test]
    fn resolve_always_sets_eviction_to_aperture() {
        for explicit in [0, 1, 2, 99] {
            let s = Selectors {
                read: 0,
                write: 0,
                preferred: 0,
                explicit,
            };
            assert_eq!(s.resolve(false).eviction, APERTURE_MASK);
            assert_eq!(s.resolve(true).eviction, APERTURE_MASK);
        }
    }

    #[test]
    fn pack_emits_preferred_first_at_slot_zero() {
        let s = Selectors {
            read: 0,
            write: 0,
            preferred: 2,
            explicit: 0,
        };
        assert_eq!(s.pack(APERTURE_MASK), APERTURE);

        let s = Selectors {
            read: 0,
            write: 0,
            preferred: 1,
            explicit: 0,
        };
        assert_eq!(s.pack(LOCAL_MASK), LOCAL);
    }

    #[test]
    fn pack_skips_ineligible_preferred() {
        let s = Selectors {
            read: 0,
            write: 0,
            preferred: 2,
            explicit: 0,
        };
        assert_eq!(s.pack(LOCAL_MASK), 0);

        let s = Selectors {
            read: 0,
            write: 0,
            preferred: 1,
            explicit: 0,
        };
        assert_eq!(s.pack(APERTURE_MASK), 0);
    }

    #[test]
    fn pack_unconditional_selectors_ignore_eligible() {
        let s = Selectors {
            read: 0,
            write: 0,
            preferred: 0x20,
            explicit: 0,
        };
        assert_eq!(s.pack(0), APERTURE);

        let s = Selectors {
            read: 0,
            write: 0,
            preferred: 0x40,
            explicit: 0,
        };
        assert_eq!(s.pack(0), APERTURE);
    }

    #[test]
    fn pack_promotes_cursor_past_slot_one_after_preferred() {
        let s = Selectors {
            read: 2,
            write: 2,
            preferred: 2,
            explicit: 0,
        };
        let packed = s.pack(APERTURE_MASK);
        assert_eq!(packed & 0x3f, APERTURE);
        assert_eq!((packed >> 6) & 0x3f, 0);
        assert_eq!((packed >> 12) & 0x3f, 0);
    }

    #[test]
    fn pack_rest_excludes_preferred_bits() {
        let s = Selectors {
            read: 3,
            write: 3,
            preferred: 1,
            explicit: 0,
        };
        let packed = s.pack(LOCAL_MASK | APERTURE_MASK);
        assert_eq!(packed & 0x3f, LOCAL);
        assert_eq!((packed >> 6) & 0x3f, 0);
        assert_eq!((packed >> 12) & 0x3f, APERTURE);
    }

    #[test]
    fn pack_local_rest_emits_at_slot_two() {
        let s = Selectors {
            read: 3,
            write: 3,
            preferred: 2,
            explicit: 0,
        };
        let packed = s.pack(LOCAL_MASK | APERTURE_MASK);
        assert_eq!(packed & 0x3f, APERTURE);
        assert_eq!((packed >> 12) & 0x3f, LOCAL);
    }

    #[test]
    fn pack_replicates_last_entry_at_bit_24() {
        let s = Selectors {
            read: 3,
            write: 3,
            preferred: 1,
            explicit: 0,
        };
        let packed = s.pack(LOCAL_MASK | APERTURE_MASK);
        assert_eq!((packed >> 24) & 31, APERTURE);

        let s = Selectors {
            read: 3,
            write: 3,
            preferred: 2,
            explicit: 0,
        };
        let packed = s.pack(LOCAL_MASK | APERTURE_MASK);
        assert_eq!((packed >> 24) & 31, LOCAL);
    }

    #[test]
    fn pack_replicates_zero_when_slot_one_is_empty() {
        let s = Selectors {
            read: 2,
            write: 2,
            preferred: 2,
            explicit: 0,
        };
        let packed = s.pack(APERTURE_MASK);
        assert_eq!((packed >> 24) & 31, 0);
    }

    #[test]
    fn pack_ignores_absent_b8_selector() {
        let s = Selectors {
            read: 0x80,
            write: 0x80,
            preferred: 0,
            explicit: 0,
        };
        assert_eq!(s.pack(APERTURE_MASK | LOCAL_MASK), 0);
    }

    #[test]
    fn pack_no_replication_at_cursor_five() {
        let s = Selectors {
            read: 0x4b,
            write: 0x4b,
            preferred: 8,
            explicit: 0,
        };
        let packed = s.pack(LOCAL_MASK | APERTURE_MASK);
        assert_eq!(packed & 0x3f, APERTURE);
        assert_eq!((packed >> 6) & 0x3f, 0);
        assert_eq!((packed >> 12) & 0x3f, LOCAL);
        assert_eq!((packed >> 18) & 0x3f, APERTURE);
        assert_eq!((packed >> 24) & 0x3f, APERTURE);
    }

    #[test]
    fn fits_accepts_covering_capacity_on_any_allowed_segment() {
        let p = Placement {
            read: APERTURE_MASK,
            write: 0,
            preferred: 0,
            eviction: 0,
        };
        assert!(p.fits(4096, 0, 4096));
        assert!(!p.fits(4097, 0, 4096));
        assert!(!p.fits(4096, 0, 0));
        assert!(!p.fits(4096, 4096, 0));

        let p = Placement {
            read: 0,
            write: LOCAL_MASK,
            preferred: 0,
            eviction: 0,
        };
        assert!(p.fits(4096, 4096, 0));
        assert!(!p.fits(4097, 4096, 0));
        assert!(!p.fits(4096, 0, 0));

        let p = Placement {
            read: APERTURE_MASK,
            write: LOCAL_MASK,
            preferred: 0,
            eviction: 0,
        };
        assert!(p.fits(4096, 4096, 0));
        assert!(p.fits(4096, 0, 4096));
        assert!(!p.fits(4096, 0, 0));

        let p = Placement {
            read: 0,
            write: 0,
            preferred: 0,
            eviction: 0,
        };
        assert!(!p.fits(0, u64::MAX, u64::MAX));
    }
}
