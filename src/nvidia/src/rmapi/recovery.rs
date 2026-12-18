//! 621.01 adapter recovery telemetry. These are attempts, independent
//! of whether the worker ultimately succeeds or retires any packets.
use super::packet;
use crate::wddm_state::SCHEDULER_NODES;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use nv_win_abi::{NtStatus, NvStatus};

// 140dfac78..7e and 1418c3da7. Collection time is shared across
// adapters and is not part of adapter start/stop accounting.
static COLLECTION_TICKS: AtomicU64 = AtomicU64::new(0);

const NODES: usize = 31;
const PHYSICAL: usize = 8;
// The current miniport exposes one physical adapter per WDDM adapter.
const PHYSICAL_COUNT: u32 = 1;

pub struct RecoveryCounters {
    adapter: AtomicU32,
    channel_faults: AtomicU32,
    engines: [[AtomicU32; PHYSICAL]; NODES],
}

impl RecoveryCounters {
    pub(super) const fn new() -> Self {
        Self {
            adapter: AtomicU32::new(0),
            channel_faults: AtomicU32::new(0),
            engines: [const { [const { AtomicU32::new(0) }; PHYSICAL] }; NODES],
        }
    }

    pub fn clear(&self) {
        self.adapter.swap(0, Ordering::SeqCst);
        self.channel_faults.swap(0, Ordering::SeqCst);
        for row in &self.engines {
            for counter in row {
                counter.swap(0, Ordering::SeqCst);
            }
        }
    }

    pub fn begin_adapter_reset(&self) {
        self.adapter.fetch_add(1, Ordering::SeqCst);
    }

    // 141964300 checks the physical adapter (1400a45d0) before the
    // node, then KeGetCurrentIrql. Storage bounds are independent.
    pub fn begin_engine_reset(
        &self,
        ready: bool,
        node: u32,
        physical: u32,
        irql: u8,
    ) -> Result<(), NtStatus> {
        if physical >= PHYSICAL_COUNT || !ready {
            return Err(NtStatus::NOT_SUPPORTED);
        }
        if node >= SCHEDULER_NODES {
            return Err(NtStatus::INVALID_PARAMETER);
        }
        if irql != 0 {
            return Err(NtStatus::UNSUCCESSFUL);
        }
        if let Some(c) = self.engine(node, physical) {
            c.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    fn engine(&self, node: u32, physical: u32) -> Option<&AtomicU32> {
        self.engines.get(node as usize)?.get(physical as usize)
    }

    // 14192dea0 validates with <=. Execution at 1418c3d44 uses <
    // and resets both indices on equality. The dispatcher retains
    // the 48-byte reply header length even after writing the payload.
    pub(super) fn query(&self, id: u32, b: &mut [u8]) -> Result<usize, NvStatus> {
        if b.len() != 0x54 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let selector = u32::from_le_bytes(b[48..52].try_into().unwrap());
        let mut node = u32::from_le_bytes(b[52..56].try_into().unwrap());
        let mut physical = u32::from_le_bytes(b[56..60].try_into().unwrap());
        if selector == 0 || node > SCHEDULER_NODES || physical > PHYSICAL_COUNT {
            packet::reply(b, -14);
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if selector != u32::MAX && selector != id {
            packet::reply(b, -18);
            return Ok(b.len());
        }
        b[60..64].copy_from_slice(&self.adapter.load(Ordering::Acquire).to_le_bytes());
        b[64..68].copy_from_slice(&self.channel_faults.load(Ordering::Acquire).to_le_bytes());
        b[68..72].copy_from_slice(&10u32.to_le_bytes());
        if node >= SCHEDULER_NODES || physical >= PHYSICAL_COUNT {
            b[52..60].fill(0);
            node = 0;
            physical = 0;
        }
        let count = self.engine(node, physical).map_or(0, |c| {
            // 1418c3d8f reads once then returns the observation of a
            // compare-exchange against zero. It does not drain the slot.
            let observed = c.load(Ordering::Acquire);
            match c.compare_exchange(0, observed, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(v) | Err(v) => v,
            }
        });
        b[72..76].copy_from_slice(&count.to_le_bytes());
        b[76..84].copy_from_slice(&COLLECTION_TICKS.load(Ordering::Acquire).to_le_bytes());
        packet::reply(b, 1);
        Ok(b.len())
    }
}

pub fn begin_diagnostic_collection(ticks: u64) {
    COLLECTION_TICKS.store(ticks, Ordering::Release);
}

/// 140dfaca4..c5 initializes the 1Ch-byte NVCD header only if there is
/// also space for the terminator. The GUID is the wire format identifier
/// at 14113bed8. The length and checksum remain zero until finalization.
pub fn diagnostic_header(capacity: usize) -> Option<[u8; 28]> {
    if capacity < 0x20 {
        return None;
    }
    let mut bytes = [0u8; 28];
    bytes[..4].copy_from_slice(b"NVCD");
    bytes[4..8].copy_from_slice(&0xe3d5_dc6eu32.to_le_bytes());
    bytes[8..10].copy_from_slice(&0xdb7du16.to_le_bytes());
    bytes[10..12].copy_from_slice(&0x4e28u16.to_le_bytes());
    bytes[12..20].copy_from_slice(&0xb09e_f59a_942f_4a24u64.to_be_bytes());
    Some(bytes)
}

// Bug 2472 (H2): the 2472 TDR sections carried only the 28-byte NVCD
// header with the length and checksum fields still zero, which hid the
// failure from the dump. The stock diagnostic body and its finalization
// are still under REA (docs/parity.md §8, function 2213); the layout
// below is the clean-room port format: the 28-byte header followed by
// one fixed-size progress record per node/engine with unreported work.

/// Byte offset of the total block length inside the NVCD header.
pub const LENGTH_OFFSET: usize = 20;
/// Byte offset of the body checksum inside the NVCD header.
pub const CHECKSUM_OFFSET: usize = 24;
/// Size of one serialized per-node progress record.
pub const PROGRESS_RECORD_SIZE: usize = 32;

/// Head-state bits for [`NodeProgress::head_state`].
pub const HEAD_PRESENT: u32 = 1;
pub const HEAD_ISSUED: u32 = 2;
pub const HEAD_CHANNEL: u32 = 4;
pub const HEAD_WITHDRAWN: u32 = 8;

/// One per-node progress sample for the TDR diagnostic block.
///
/// `submitted`/`completed` are the lane's fence counters (work sent to
/// the driver vs. reported complete), `processed` is the scheduler's
/// retirement cursor, and `head_ticks` is the front record's issue tick
/// — or its enqueue tick when the head was accepted but never issued,
/// which is exactly the state the 2472 watchdog could not see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeProgress {
    pub node: u32,
    pub engine: u32,
    pub submitted: u32,
    pub completed: u32,
    pub processed: u32,
    pub head_state: u32,
    pub head_ticks: u64,
}

/// Serialize one progress record at the start of `out`.
///
/// Returns false when `out` cannot hold a full record; nothing is
/// written in that case so a truncated record never enters the dump.
pub fn write_progress_record(out: &mut [u8], rec: &NodeProgress) -> bool {
    if out.len() < PROGRESS_RECORD_SIZE {
        return false;
    }
    out[0..4].copy_from_slice(&rec.node.to_le_bytes());
    out[4..8].copy_from_slice(&rec.engine.to_le_bytes());
    out[8..12].copy_from_slice(&rec.submitted.to_le_bytes());
    out[12..16].copy_from_slice(&rec.completed.to_le_bytes());
    out[16..20].copy_from_slice(&rec.processed.to_le_bytes());
    out[20..24].copy_from_slice(&rec.head_state.to_le_bytes());
    out[24..32].copy_from_slice(&rec.head_ticks.to_le_bytes());
    true
}

/// Port-defined body checksum (clean-room; the stock finalization is
/// still under REA): the wrapping sum of the body's little-endian u32
/// words, zero-padded on a partial tail word.
pub fn diagnostic_checksum(body: &[u8]) -> u32 {
    body.chunks(4).fold(0u32, |acc, chunk| {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        acc.wrapping_add(u32::from_le_bytes(word))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_capacity_gate_and_layout_are_preserved() {
        assert!(diagnostic_header(0).is_none());
        assert!(diagnostic_header(31).is_none());
        let h = diagnostic_header(32).unwrap();
        assert_eq!(&h[..4], b"NVCD");
        assert_eq!(&h[LENGTH_OFFSET..CHECKSUM_OFFSET], &[0u8; 4]);
        assert_eq!(&h[CHECKSUM_OFFSET..28], &[0u8; 4]);
    }

    #[test]
    fn progress_record_round_trips_and_refuses_truncation() {
        let rec = NodeProgress {
            node: 2,
            engine: 0,
            submitted: 49,
            completed: 48,
            processed: 48,
            head_state: HEAD_PRESENT | HEAD_ISSUED | HEAD_CHANNEL,
            head_ticks: 0x1122_3344_5566_7788,
        };
        let mut short = [0u8; PROGRESS_RECORD_SIZE - 1];
        assert!(!write_progress_record(&mut short, &rec));
        assert_eq!(short, [0u8; PROGRESS_RECORD_SIZE - 1]);
        let mut out = [0u8; PROGRESS_RECORD_SIZE];
        assert!(write_progress_record(&mut out, &rec));
        assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), 49);
        assert_eq!(u32::from_le_bytes(out[12..16].try_into().unwrap()), 48);
        assert_eq!(u32::from_le_bytes(out[16..20].try_into().unwrap()), 48);
        assert_eq!(
            u32::from_le_bytes(out[20..24].try_into().unwrap()),
            HEAD_PRESENT | HEAD_ISSUED | HEAD_CHANNEL
        );
        assert_eq!(
            u64::from_le_bytes(out[24..32].try_into().unwrap()),
            0x1122_3344_5566_7788
        );
    }

    #[test]
    fn checksum_is_wrapping_and_zero_for_empty_body() {
        assert_eq!(diagnostic_checksum(&[]), 0);
        assert_eq!(diagnostic_checksum(&[1, 0, 0, 0]), 1);
        // Partial tail word is zero-padded.
        assert_eq!(diagnostic_checksum(&[0xff, 0xff]), 0xffff);
        // Wrapping sum of the 2472-shape record body.
        let rec = NodeProgress {
            node: 2,
            engine: 0,
            submitted: 49,
            completed: 48,
            processed: 48,
            head_state: HEAD_PRESENT | HEAD_ISSUED | HEAD_CHANNEL,
            head_ticks: 2_000,
        };
        let mut out = [0u8; PROGRESS_RECORD_SIZE];
        assert!(write_progress_record(&mut out, &rec));
        assert_eq!(diagnostic_checksum(&out), 2 + 49 + 48 + 48 + 7 + 2_000);
    }
}
