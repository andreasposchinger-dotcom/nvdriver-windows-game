//! Fixed 4 KiB NonPaged kernel-mode ring/linear diagnostic log readable via
//! `\\.\NvAdminDevice` (`IOCTL_NV_ADMIN_READ_KLOG = 0x08DE_00F0`).
//!
//! Zero heap allocation, zero SIMD, minimal stack frame — lets live bring-up inspect
//! every `DriverEntry` / `StartDevice` / `QueryAdapterInfo` / `QueryChildRelations` /
//! `GetNodeMetadata` / `StopDevice` event directly from user mode without requiring KDNET.

use crate::sync::SpinLock;

pub const IOCTL_NV_ADMIN_READ_KLOG: u32 = 0x08DE_00F0;
pub const IOCTL_NV_ADMIN_CLEAR_KLOG: u32 = 0x08DE_00F4;

const KLOG_CAP: usize = 16384;

struct KlogBuf {
    head: usize,
    total: usize,
    data: [u8; KLOG_CAP],
}

static KLOG_LOCK: SpinLock = SpinLock::uninit();
static mut KLOG: KlogBuf = KlogBuf {
    head: 0,
    total: 0,
    data: [0; KLOG_CAP],
};

pub unsafe fn init() {
    unsafe { KLOG_LOCK.init() };
    clear();
}

/// Resets the kernel diagnostic log buffer so targeted live traces start clean.
#[inline(never)]
pub fn clear() {
    let _g = unsafe { KLOG_LOCK.lock_raise_to_dpc() };
    unsafe {
        KLOG.head = 0;
        KLOG.total = 0;
    }
}

fn push_bytes_locked(buf: &mut KlogBuf, s: &[u8]) {
    for &b in s {
        buf.data[buf.head] = b;
        buf.head = (buf.head + 1) % KLOG_CAP;
        buf.total = buf.total.saturating_add(1);
    }
}

fn push_hex_u64_locked(buf: &mut KlogBuf, val: u64, digits: usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut tmp = [0u8; 18];
    tmp[0] = b'0';
    tmp[1] = b'x';
    let d = digits.clamp(1, 16);
    for i in 0..d {
        let shift = (d - 1 - i) * 4;
        tmp[2 + i] = HEX[((val >> shift) & 0xf) as usize];
    }
    push_bytes_locked(buf, &tmp[..2 + d]);
}

/// Appends one tagged event line: `<tag> a=0x... b=0x... c=0x... d=0x...\n`.
#[inline(never)]
pub fn record(tag: &[u8], a: u64, b: u64, c: u64, d: u64) {
    let ms =
        (unsafe { crate::nt::KeQueryPerformanceCounter(core::ptr::null_mut()) } as u64) / 10_000;
    let _g = unsafe { KLOG_LOCK.lock_raise_to_dpc() };
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(KLOG) };
    push_hex_u64_locked(buf, ms, 8);
    push_bytes_locked(buf, b" ");
    push_bytes_locked(buf, tag);
    push_bytes_locked(buf, b" a=");
    push_hex_u64_locked(buf, a, 8);
    push_bytes_locked(buf, b" b=");
    push_hex_u64_locked(buf, b, 8);
    push_bytes_locked(buf, b" c=");
    push_hex_u64_locked(buf, c, 8);
    push_bytes_locked(buf, b" d=");
    push_hex_u64_locked(buf, d, 8);
    push_bytes_locked(buf, b"\n");
}

/// Appends a 64-bit pair line: `<tag> x=0x................ y=0x................\n`.
#[inline(never)]
pub fn record_u64x2(tag: &[u8], x: u64, y: u64) {
    let _g = unsafe { KLOG_LOCK.lock_raise_to_dpc() };
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(KLOG) };
    push_bytes_locked(buf, tag);
    push_bytes_locked(buf, b" x=");
    push_hex_u64_locked(buf, x, 16);
    push_bytes_locked(buf, b" y=");
    push_hex_u64_locked(buf, y, 16);
    push_bytes_locked(buf, b"\n");
}

/// Appends a tagged printable ASCII string line: `<tag> <text>\n`.
#[inline(never)]
pub fn record_str(tag: &[u8], text: &[u8]) {
    let _g = unsafe { KLOG_LOCK.lock_raise_to_dpc() };
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(KLOG) };
    push_bytes_locked(buf, tag);
    push_bytes_locked(buf, b" ");
    let mut len = 0usize;
    while len < text.len() && len < 160 && text[len] != 0 {
        len += 1;
    }
    push_bytes_locked(buf, &text[..len]);
    push_bytes_locked(buf, b"\n");
}

/// Copies the most recent kernel log bytes (oldest-to-newest) into `out`, returning bytes written.
#[inline(never)]
pub fn read_into(out: &mut [u8]) -> usize {
    let _g = unsafe { KLOG_LOCK.lock_raise_to_dpc() };
    let buf = unsafe { &*core::ptr::addr_of!(KLOG) };
    let used = buf.total.min(KLOG_CAP);
    let n = used.min(out.len());
    if n == 0 {
        return 0;
    }
    let start = if buf.total <= KLOG_CAP {
        used - n
    } else {
        (buf.head + KLOG_CAP - n) % KLOG_CAP
    };
    let first = (KLOG_CAP - start).min(n);
    out[..first].copy_from_slice(&buf.data[start..start + first]);
    if first < n {
        out[first..n].copy_from_slice(&buf.data[..n - first]);
    }
    n
}

/// Flushes the current kernel log to `\SystemRoot\Temp\nvwin_klog.txt` (must be called at PASSIVE_LEVEL).
#[inline(never)]
pub unsafe fn flush_to_file() {
    use crate::nt::{
        Handle, IoStatusBlock, ObjectAttributes, RtlInitUnicodeString, UnicodeString, ZwClose,
        ZwCreateFile, ZwWriteFile, FILE_ATTRIBUTE_NORMAL, FILE_NON_DIRECTORY_FILE,
        FILE_OVERWRITE_IF, FILE_SHARE_READ, FILE_SYNCHRONOUS_IO_NONALERT, GENERIC_WRITE,
        OBJ_CASE_INSENSITIVE, OBJ_KERNEL_HANDLE,
    };

    if crate::sync::SpinLock::at_or_above_dpc() {
        return;
    }

    // UTF-16LE "\SystemRoot\Temp\nvwin_klog.txt"
    const PATH_UTF16: [u16; 32] = [
        b'\\' as u16,
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b't' as u16,
        b'e' as u16,
        b'm' as u16,
        b'R' as u16,
        b'o' as u16,
        b'o' as u16,
        b't' as u16,
        b'\\' as u16,
        b'T' as u16,
        b'e' as u16,
        b'm' as u16,
        b'p' as u16,
        b'\\' as u16,
        b'n' as u16,
        b'v' as u16,
        b'w' as u16,
        b'i' as u16,
        b'n' as u16,
        b'_' as u16,
        b'k' as u16,
        b'l' as u16,
        b'o' as u16,
        b'g' as u16,
        b'.' as u16,
        b't' as u16,
        b'x' as u16,
        b't' as u16,
        0,
    ];

    let mut ustr = UnicodeString::empty();
    unsafe { RtlInitUnicodeString(&mut ustr, PATH_UTF16.as_ptr()) };
    let mut oa = ObjectAttributes {
        length: core::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: core::ptr::null_mut(),
        object_name: &mut ustr,
        attributes: OBJ_CASE_INSENSITIVE | OBJ_KERNEL_HANDLE,
        security_descriptor: core::ptr::null_mut(),
        security_quality_of_service: core::ptr::null_mut(),
    };
    let mut handle: Handle = core::ptr::null_mut();
    let mut iosb = IoStatusBlock::default();
    let st = unsafe {
        ZwCreateFile(
            &mut handle,
            GENERIC_WRITE,
            &mut oa,
            &mut iosb,
            core::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ,
            FILE_OVERWRITE_IF,
            FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE,
            core::ptr::null_mut(),
            0,
        )
    };
    if st < 0 || handle.is_null() {
        return;
    }

    let (ptr, len) = {
        let _g = unsafe { KLOG_LOCK.lock_raise_to_dpc() };
        let buf = unsafe { &*core::ptr::addr_of!(KLOG) };
        (buf.data.as_ptr(), buf.total.min(KLOG_CAP))
    };
    if len > 0 {
        let offset: i64 = 0;
        let _ = unsafe {
            ZwWriteFile(
                handle,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                &mut iosb,
                ptr as *mut core::ffi::c_void,
                len as u32,
                &offset,
                core::ptr::null(),
            )
        };
    }
    unsafe { ZwClose(handle) };
}

/// P0.1 rate-limited kernel performance counters (roadmap
/// `GAMING_PERF_ROADMAP_MISTRAL_VIBE.md` §3 P0.1, backlog `perf-backlog.md`
/// §1c P0.1). Readable from user mode through `\\.\NvAdminDevice` via
/// `IOCTL_NV_ADMIN_READ_PERFCOUNTERS`; runtime gate/clear via
/// `IOCTL_NV_ADMIN_PERFCOUNTERS_CONTROL`.
///
/// All state is fixed statics — **no init call, no allocation, no locks**.
/// Instrumentation uses only relaxed atomics plus
/// `KeQueryUnbiasedInterruptTime` (100 ns units, legal at any IRQL), so every
/// site is safe from PASSIVE_LEVEL to DIRQL and hot paths stay
/// allocation-free.
///
/// Overhead model [A] (no live measurement possible offline):
/// - gate OFF (`ENABLED = 0`): one relaxed atomic load per site;
/// - gate ON, not sampled: one load + one relaxed fetch_add (sample
///   sequence) per sampled site, one load + one fetch_add per plain count;
/// - sampled (1 in `SAMPLE_EVERY` invocations): two timestamp reads plus the
///   counter updates.
/// Default: **ON, rate-limited** (every 1000th invocation), because the
/// counters exist to make the next live window count; the runtime gate can
/// turn them fully off. Host-test (`cfg(test)`) builds use a thread-local
/// gate defaulting OFF so parallel tests cannot perturb the shared statics —
/// tests opt in on their own thread under `TEST_LOCK`. Timestamps are
/// 100 ns ticks; `_ns` counters accumulate ticks*100, `_us` counters
/// accumulate ticks/10.
pub mod perf {
    use core::sync::atomic::{AtomicU64, Ordering};

    /// Read IOCTL: returns the fixed little-endian snapshot (version 2 with
    /// the telemetry extension when the buffer is `SNAPSHOT_BYTES`, else the
    /// version-1 block for `SNAPSHOT_BYTES_V1` buffers).
    pub const IOCTL_NV_ADMIN_READ_PERFCOUNTERS: u32 = 0x08DE_00F8;
    /// Control IOCTL: input u32 — bit0 = apply enable, bit1 = enable value,
    /// bit2 = clear counters + restart the rate window.
    pub const IOCTL_NV_ADMIN_PERFCOUNTERS_CONTROL: u32 = 0x08DE_00FC;

    pub const SNAPSHOT_MAGIC: u32 = 0x4350_564E; // 'NVPC'
    /// Version stamped when the reader's buffer only fits the v1 block.
    pub const SNAPSHOT_VERSION_V1: u32 = 1;
    /// Current version: v1 block + the live-telemetry extension (additive;
    /// every v1 offset is unchanged).
    pub const SNAPSHOT_VERSION: u32 = 2;
    /// v1 block size (184 B) — readers with exactly this buffer keep working.
    pub const SNAPSHOT_BYTES_V1: usize = 0xB8;
    /// Full v2 size (240 B): v1 block + telemetry extension.
    pub const SNAPSHOT_BYTES: usize = 0xF0;

    // Latency counter indices (total + sample count each).
    pub const SUBMIT_CPU_NS: usize = 0;
    pub const STATE_LOCK_WAIT_NS: usize = 1;
    pub const FLUSH_TLB_NS: usize = 2;
    pub const ENQUEUE_TO_DISPATCH_US: usize = 3;
    pub const DOORBELL_TO_COMPLETE_US: usize = 4;
    pub const NOTIFY_LATENCY_US: usize = 5;
    pub const PRESENT_TO_FLIP_COMPLETE_US: usize = 6;
    pub const LATENCY_COUNT: usize = 7;

    // Plain invocation counters.
    pub const SUBMITS_TOTAL: usize = 0;
    pub const MM_MAP_CALLS_TOTAL: usize = 1;
    pub const VBLANK_WAIT_COUNT: usize = 2;
    pub const TLB_FLUSHES_TOTAL: usize = 3;
    pub const COUNT_COUNT: usize = 4;

    /// Runtime gate. Production default ON (1), rate-limited — see module
    /// docs. Host-test builds use a **thread-local** gate defaulting OFF:
    /// the miniport tests run in parallel threads and share the counter
    /// statics, so a test that exercises the counters opts in on its own
    /// thread (while holding `TEST_LOCK` for the clear/read cycles) and no
    /// other thread can perturb the counters or pay any overhead.
    #[cfg(not(test))]
    static ENABLED: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(1);

    #[cfg(test)]
    std::thread_local! {
        static ENABLED_TEST: core::cell::Cell<u8> = const { core::cell::Cell::new(0) };
    }

    #[inline(always)]
    fn gate_on() -> bool {
        #[cfg(test)]
        {
            ENABLED_TEST.with(|e| e.get() != 0)
        }
        #[cfg(not(test))]
        {
            ENABLED.load(Ordering::Relaxed) != 0
        }
    }
    /// Sampling period in invocations, default 1000.
    static SAMPLE_EVERY: AtomicU64 = AtomicU64::new(1000);
    /// Global sampling sequence shared by all sampled sites.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    /// 100 ns timestamp of the rate-window start (0 until first clear/read).
    static WINDOW_START: AtomicU64 = AtomicU64::new(0);

    static LATENCY_TOTAL: [AtomicU64; LATENCY_COUNT] = [const { AtomicU64::new(0) }; LATENCY_COUNT];
    static LATENCY_SAMPLES: [AtomicU64; LATENCY_COUNT] =
        [const { AtomicU64::new(0) }; LATENCY_COUNT];
    static COUNTS: [AtomicU64; COUNT_COUNT] = [const { AtomicU64::new(0) }; COUNT_COUNT];

    #[cfg(test)]
    pub static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[inline(always)]
    pub fn enabled() -> bool {
        gate_on()
    }

    pub fn set_enabled(on: bool) {
        #[cfg(test)]
        {
            ENABLED_TEST.with(|e| e.set(u8::from(on)));
        }
        #[cfg(not(test))]
        {
            ENABLED.store(u8::from(on), Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub fn set_sample_every(n: u64) {
        SAMPLE_EVERY.store(n.max(1), Ordering::Relaxed);
    }

    /// Applies the control-IOCTL word: bit0 apply-enable, bit1 enable value,
    /// bit2 clear counters + restart the rate window.
    pub fn apply_control(control: u32) {
        if control & 1 != 0 {
            set_enabled(control & 2 != 0);
        }
        if control & 4 != 0 {
            clear();
        }
    }

    /// Zeroes every counter and restarts the rate window at now.
    pub fn clear() {
        for c in LATENCY_TOTAL
            .iter()
            .chain(LATENCY_SAMPLES.iter())
            .chain(COUNTS.iter())
        {
            c.store(0, Ordering::Relaxed);
        }
        SEQ.store(0, Ordering::Relaxed);
        WINDOW_START.store(now_ticks(), Ordering::Relaxed);
    }

    /// Current 100 ns tick count (`KeQueryUnbiasedInterruptTime`, any IRQL).
    #[inline(always)]
    pub fn now_ticks() -> u64 {
        unsafe { crate::nt::KeQueryUnbiasedInterruptTime() }
    }

    /// Sampling gate: true when this invocation should be measured. One
    /// relaxed load when the gate is off; load + fetch_add when on.
    #[inline(always)]
    pub fn sample_gate() -> bool {
        if !gate_on() {
            return false;
        }
        let every = SAMPLE_EVERY.load(Ordering::Relaxed).max(1);
        SEQ.fetch_add(1, Ordering::Relaxed) % every == 0
    }

    /// Increments a plain invocation counter (no-op when the gate is off).
    #[inline(always)]
    pub fn count(idx: usize) {
        if !gate_on() {
            return;
        }
        COUNTS[idx].fetch_add(1, Ordering::Relaxed);
    }

    /// Adds one sampled latency value (already in the counter's unit) and
    /// increments its sample count. Self-gates on the runtime gate so a gate
    /// turned off between a stamp and its consume still records nothing; the
    /// extra check only ever runs on the rare sampled path.
    #[inline(always)]
    pub fn add_latency(idx: usize, value: u64) {
        if !gate_on() {
            return;
        }
        LATENCY_TOTAL[idx].fetch_add(value, Ordering::Relaxed);
        LATENCY_SAMPLES[idx].fetch_add(1, Ordering::Relaxed);
    }

    /// Drop guard measuring a whole region (submit DDI, TLB flush) when the
    /// sample gate fires. Packed to **8 bytes** of stack (the submit DDIs
    /// run close to the 1024-byte kernel stack limit). Layout:
    /// `word = (ticks << 5) | (idx << 2) | (ns_unit << 1) | 1` when sampled
    /// (bit 0 set), `word == 0` when not sampled — so the unsampled drop
    /// path is a single compare. 100 ns ticks since boot stay below 2^59
    /// for ~18'000 years.
    pub struct LatencyGuard {
        word: u64,
    }

    impl LatencyGuard {
        #[inline(always)]
        pub fn new(idx: usize, ns_unit: bool) -> Self {
            let word = if sample_gate() {
                (now_ticks() << 5) | ((idx as u64) << 2) | ((ns_unit as u64) << 1) | 1
            } else {
                0
            };
            Self { word }
        }
    }

    impl Drop for LatencyGuard {
        #[inline(always)]
        fn drop(&mut self) {
            if self.word == 0 {
                return;
            }
            let ticks = self.word >> 5;
            let idx = ((self.word >> 2) & 0x7) as usize;
            let ns_unit = (self.word >> 1) & 1 != 0;
            let dt = now_ticks().saturating_sub(ticks);
            add_latency(
                idx,
                if ns_unit {
                    dt.saturating_mul(100)
                } else {
                    dt / 10
                },
            );
        }
    }

    /// Fixed little-endian snapshot writer (no large stack struct).
    struct Writer<'a> {
        buf: &'a mut [u8],
        pos: usize,
    }

    impl Writer<'_> {
        #[inline(always)]
        fn u32(&mut self, v: u32) {
            self.buf[self.pos..self.pos + 4].copy_from_slice(&v.to_le_bytes());
            self.pos += 4;
        }

        #[inline(always)]
        fn u64(&mut self, v: u64) {
            self.buf[self.pos..self.pos + 8].copy_from_slice(&v.to_le_bytes());
            self.pos += 8;
        }
    }

    /// Writes the fixed snapshot into `out`; returns `None` when `out` is
    /// smaller than `SNAPSHOT_BYTES_V1` (caller maps that to BUFFER_TOO_SMALL).
    ///
    /// Layout (all little-endian). The version word describes the bytes
    /// actually written: a buffer of at least `SNAPSHOT_BYTES` gets version 2
    /// with the telemetry extension appended; a smaller (but >= v1) buffer
    /// gets version 1 with exactly the v1 block, so old readers keep working.
    /// ```text
    /// 0x00 u32 magic 'NVPC'   0x04 u32 version   0x08 u32 enabled
    /// 0x0C u32 sample_every   0x10 u64 window_start_100ns
    /// 0x18 u64 read_time_100ns        0x20 u64 qpc_frequency
    /// 0x28 u64 submits_total          0x30 u64 mm_map_calls_total
    /// 0x38 u64 vblank_wait_count      0x40 u64 tlb_flushes_total
    /// 0x48/0x50 submit_cpu_ns total/samples
    /// 0x58/0x60 state_lock_wait_ns total/samples
    /// 0x68/0x70 flush_tlb_ns total/samples
    /// 0x78/0x80 enqueue_to_dispatch_us total/samples
    /// 0x88/0x90 doorbell_to_complete_us total/samples
    /// 0x98/0xA0 notify_latency_us total/samples
    /// 0xA8/0xB0 present_to_flip_complete_us total/samples
    /// --- version 2 extension (live_telemetry TTL cache; valid bits below) ---
    /// 0xB8 u32 telemetry_valid_mask (bit0 GPCCLK, bit1 MCLK, bit2 PState,
    ///                                 bit3 Temp, bit4 PowerMW, bit5 PowerCapMW)
    /// 0xBC u32 gpc_mhz                0xC0 u32 mem_mhz
    /// 0xC4 u32 pstate                 0xC8 u32 temp_deci_c (0.1 C)
    /// 0xCC u32 reserved (0)           0xD0 u64 power_mw
    /// 0xD8 u64 power_cap_mw           0xE0 u64 last_refresh_100ns
    /// 0xE8 u64 refresh_failures
    /// ```
    /// Telemetry fields are zero with their valid bit clear when no live value
    /// was ever published (gate off, query failed, or no GSP session); readers
    /// must check the valid mask before using a field. Power fields stay
    /// invalid until the opt-in `EnableLivePowerTelemetry` setting is on.
    /// `tlb_flushes_per_sec` = tlb_flushes_total /
    /// ((read_time_100ns - window_start_100ns) / 10_000_000), computed
    /// reader-side; issue the control IOCTL with bit2 before a benchmark
    /// run to zero the counters and restart the window.
    pub fn read_into(out: &mut [u8]) -> Option<usize> {
        if out.len() < SNAPSHOT_BYTES_V1 {
            return None;
        }
        let full = out.len() >= SNAPSHOT_BYTES;
        let read_time = now_ticks();
        let mut window = WINDOW_START.load(Ordering::Relaxed);
        if window == 0 {
            // First read since load: start the window now so the rate is
            // never computed against an unbounded interval.
            WINDOW_START.store(read_time, Ordering::Relaxed);
            window = read_time;
        }
        let mut freq: i64 = 0;
        unsafe { crate::nt::KeQueryPerformanceCounter(&mut freq) };
        let mut w = Writer { buf: out, pos: 0 };
        w.u32(SNAPSHOT_MAGIC);
        w.u32(if full {
            SNAPSHOT_VERSION
        } else {
            SNAPSHOT_VERSION_V1
        });
        w.u32(u32::from(gate_on() as u8));
        w.u32(SAMPLE_EVERY.load(Ordering::Relaxed) as u32);
        w.u64(window);
        w.u64(read_time);
        w.u64(freq as u64);
        for i in 0..COUNT_COUNT {
            w.u64(COUNTS[i].load(Ordering::Relaxed));
        }
        for i in 0..LATENCY_COUNT {
            w.u64(LATENCY_TOTAL[i].load(Ordering::Relaxed));
            w.u64(LATENCY_SAMPLES[i].load(Ordering::Relaxed));
        }
        if full {
            // Live-telemetry extension (version 2, additive): pure atomic
            // loads from the TTL cache, any IRQL, allocation-free.
            let t = crate::live_telemetry::read_published().unwrap_or_default();
            w.u32(t.valid_mask());
            w.u32(t.gpc_mhz.unwrap_or(0));
            w.u32(t.mem_mhz.unwrap_or(0));
            w.u32(t.pstate.unwrap_or(0));
            w.u32(t.temp_deci_c.unwrap_or(0));
            w.u32(0); // reserved
            w.u64(u64::from(t.power_mw.unwrap_or(0)));
            w.u64(u64::from(t.power_cap_mw.unwrap_or(0)));
            w.u64(t.last_refresh_ticks);
            w.u64(t.refresh_failures);
            debug_assert_eq!(w.pos, SNAPSHOT_BYTES);
        }
        Some(w.pos)
    }
}

#[cfg(test)]
mod perf_tests {
    //! P0.1 perf-counter unit tests [V] — host-mock sim only; no hardware,
    //! no VM, no driver load (AGENTS.md §2). The counter statics are shared
    //! with the dxgk site tests, so every test serializes on `TEST_LOCK` and
    //! restores production defaults (enabled, every=1000) on drop.
    use super::perf::*;
    use std::sync::MutexGuard;

    fn lock() -> MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            // Restore the host-test default (gate off) for other tests.
            set_enabled(false);
            set_sample_every(1000);
            clear();
        }
    }

    fn read_u32(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
    }

    fn read_u64(buf: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
    }

    fn snapshot() -> [u8; SNAPSHOT_BYTES] {
        let mut buf = [0u8; SNAPSHOT_BYTES];
        assert_eq!(read_into(&mut buf), Some(SNAPSHOT_BYTES));
        buf
    }

    #[test]
    fn gate_off_means_zero_counter_activity() {
        let _g = lock();
        let _r = Reset;
        clear();
        set_enabled(false);
        assert!(!sample_gate(), "gate off -> never sampled");
        count(SUBMITS_TOTAL);
        add_latency(SUBMIT_CPU_NS, 5);
        {
            let _guard = LatencyGuard::new(FLUSH_TLB_NS, true);
        }
        let buf = snapshot();
        assert_eq!(read_u32(&buf, 0x08), 0, "enabled field reads 0");
        assert_eq!(read_u64(&buf, 0x28), 0, "submits_total stays 0");
        assert_eq!(read_u64(&buf, 0x48), 0, "submit_cpu total stays 0");
        assert_eq!(read_u64(&buf, 0x50), 0, "submit_cpu samples stay 0");
        assert_eq!(read_u64(&buf, 0x68), 0, "flush_tlb total stays 0");
        assert_eq!(read_u64(&buf, 0x70), 0, "flush_tlb samples stay 0");
    }

    #[test]
    fn rate_limiting_samples_every_nth_invocation() {
        let _g = lock();
        let _r = Reset;
        clear();
        set_enabled(true);
        set_sample_every(4);
        let hits = (0..8).filter(|_| sample_gate()).count();
        assert_eq!(hits, 2, "invocations 0 and 4 of 8 at every=4");
        set_sample_every(1);
        assert!(sample_gate(), "every=1 samples everything");
    }

    #[test]
    fn latency_guard_and_counts_accumulate() {
        let _g = lock();
        let _r = Reset;
        clear();
        set_enabled(true);
        set_sample_every(1);
        count(SUBMITS_TOTAL);
        count(SUBMITS_TOTAL);
        count(MM_MAP_CALLS_TOTAL);
        {
            let _guard = LatencyGuard::new(SUBMIT_CPU_NS, true);
            // Host mock clock advances 10 ticks (1 us) per read.
        }
        add_latency(ENQUEUE_TO_DISPATCH_US, 7);
        let buf = snapshot();
        assert_eq!(read_u64(&buf, 0x28), 2, "submits_total");
        assert_eq!(read_u64(&buf, 0x30), 1, "mm_map_calls_total");
        assert_eq!(read_u64(&buf, 0x50), 1, "one submit_cpu sample");
        assert!(
            read_u64(&buf, 0x48) >= 1000,
            "guard measured >= 1 us in ns (mock clock may advance more under parallel tests)"
        );
        assert_eq!(read_u64(&buf, 0x78), 7, "enqueue_to_dispatch total");
        assert_eq!(read_u64(&buf, 0x80), 1, "enqueue_to_dispatch samples");
    }

    #[test]
    fn read_format_stable_offsets() {
        let _g = lock();
        let _r = Reset;
        clear();
        set_enabled(true);
        set_sample_every(1);
        count(SUBMITS_TOTAL);
        count(MM_MAP_CALLS_TOTAL);
        count(MM_MAP_CALLS_TOTAL);
        count(VBLANK_WAIT_COUNT);
        for _ in 0..5 {
            count(TLB_FLUSHES_TOTAL);
        }
        add_latency(SUBMIT_CPU_NS, 111);
        add_latency(STATE_LOCK_WAIT_NS, 222);
        add_latency(FLUSH_TLB_NS, 333);
        add_latency(ENQUEUE_TO_DISPATCH_US, 444);
        add_latency(DOORBELL_TO_COMPLETE_US, 555);
        add_latency(NOTIFY_LATENCY_US, 666);
        add_latency(PRESENT_TO_FLIP_COMPLETE_US, 777);
        let buf = snapshot();
        assert_eq!(read_u32(&buf, 0x00), SNAPSHOT_MAGIC);
        assert_eq!(read_u32(&buf, 0x04), SNAPSHOT_VERSION);
        assert_eq!(read_u32(&buf, 0x08), 1, "enabled");
        assert_eq!(read_u32(&buf, 0x0C), 1, "sample_every");
        assert_eq!(read_u64(&buf, 0x20), 10_000_000, "host mock QPC frequency");
        assert_eq!(read_u64(&buf, 0x28), 1, "submits_total");
        assert_eq!(read_u64(&buf, 0x30), 2, "mm_map_calls_total");
        assert_eq!(read_u64(&buf, 0x38), 1, "vblank_wait_count");
        assert_eq!(read_u64(&buf, 0x40), 5, "tlb_flushes_total");
        assert_eq!(read_u64(&buf, 0x48), 111, "submit_cpu_ns total");
        assert_eq!(read_u64(&buf, 0x50), 1, "submit_cpu samples");
        assert_eq!(read_u64(&buf, 0x58), 222, "state_lock_wait_ns total");
        assert_eq!(read_u64(&buf, 0x60), 1, "state_lock_wait samples");
        assert_eq!(read_u64(&buf, 0x68), 333, "flush_tlb_ns total");
        assert_eq!(read_u64(&buf, 0x70), 1, "flush_tlb samples");
        assert_eq!(read_u64(&buf, 0x78), 444, "enqueue_to_dispatch_us total");
        assert_eq!(read_u64(&buf, 0x88), 555, "doorbell_to_complete_us total");
        assert_eq!(read_u64(&buf, 0x98), 666, "notify_latency_us total");
        assert_eq!(
            read_u64(&buf, 0xA8),
            777,
            "present_to_flip_complete_us total"
        );
        let window = read_u64(&buf, 0x10);
        let read_time = read_u64(&buf, 0x18);
        assert!(read_time >= window, "read time never precedes window start");
        // A too-small output buffer is rejected (caller maps to
        // BUFFER_TOO_SMALL) so partial snapshots are never parsed. The bound
        // is the v1 block: a v1-sized buffer still gets a complete v1 snapshot.
        let mut small = [0u8; SNAPSHOT_BYTES_V1 - 1];
        assert_eq!(read_into(&mut small), None);
        let mut v1_sized = [0u8; SNAPSHOT_BYTES_V1];
        assert_eq!(read_into(&mut v1_sized), Some(SNAPSHOT_BYTES_V1));
        assert_eq!(read_u32(&v1_sized, 0x04), SNAPSHOT_VERSION_V1);
    }

    #[test]
    fn control_word_semantics() {
        let _g = lock();
        let _r = Reset;
        clear();
        set_enabled(true);
        apply_control(1); // apply enable, value 0 -> off
        assert!(!enabled());
        apply_control(1 | 2); // apply enable, value 1 -> on
        assert!(enabled());
        count(SUBMITS_TOTAL);
        apply_control(4); // clear counters + restart window
        let buf = snapshot();
        assert_eq!(read_u64(&buf, 0x28), 0, "clear zeroed submits_total");
        assert!(enabled(), "clear does not change the gate");
    }

    /// Lock ordering for tests that touch both counter and telemetry statics:
    /// always perf TEST_LOCK first, then live_telemetry TEST_LOCK.
    fn lock_telemetry() -> std::sync::MutexGuard<'static, ()> {
        crate::live_telemetry::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn snapshot_v2_extension_carries_telemetry_at_appended_offsets() {
        let _g = lock();
        let _t = lock_telemetry();
        let _r = Reset;
        crate::live_telemetry::reset_for_tests();
        clear();
        set_enabled(true);
        // Nothing published yet: valid mask zero, fields zero.
        let buf = snapshot();
        assert_eq!(read_u32(&buf, 0x04), SNAPSHOT_VERSION, "full buffer -> v2");
        assert_eq!(read_u32(&buf, 0xB8), 0, "valid mask empty");
        assert_eq!(read_u32(&buf, 0xBC), 0, "gpc zero");
        assert_eq!(read_u64(&buf, 0xD0), 0, "power zero");
        assert_eq!(read_u64(&buf, 0xE0), 0, "stamp zero");

        // Publish a full reading and re-read.
        let reading = crate::live_telemetry::TelemetryReading {
            gpc_mhz: Some(2450),
            mem_mhz: Some(14001),
            pstate: Some(0),
            temp_deci_c: Some(623),
            power_mw: Some(345_000),
            power_cap_mw: Some(575_000),
            last_refresh_ticks: 0,
            refresh_failures: 0,
        };
        crate::live_telemetry::test_publish(0xAAAA_0009, &reading, 12_345_678);
        let buf = snapshot();
        assert_eq!(
            read_u32(&buf, 0xB8),
            crate::live_telemetry::VALID_GPC_MHZ
                | crate::live_telemetry::VALID_MEM_MHZ
                | crate::live_telemetry::VALID_PSTATE
                | crate::live_telemetry::VALID_TEMP_DECI_C
                | crate::live_telemetry::VALID_POWER_MW
                | crate::live_telemetry::VALID_POWER_CAP_MW,
            "all six valid bits"
        );
        assert_eq!(read_u32(&buf, 0xBC), 2450, "gpc_mhz @0xBC");
        assert_eq!(read_u32(&buf, 0xC0), 14001, "mem_mhz @0xC0");
        assert_eq!(read_u32(&buf, 0xC4), 0, "pstate @0xC4");
        assert_eq!(read_u32(&buf, 0xC8), 623, "temp_deci_c @0xC8");
        assert_eq!(read_u32(&buf, 0xCC), 0, "reserved @0xCC");
        assert_eq!(read_u64(&buf, 0xD0), 345_000, "power_mw @0xD0");
        assert_eq!(read_u64(&buf, 0xD8), 575_000, "power_cap_mw @0xD8");
        assert_eq!(read_u64(&buf, 0xE0), 12_345_678, "last_refresh @0xE0");
        assert_eq!(read_u64(&buf, 0xE8), 0, "refresh_failures @0xE8");
        // v1 counter fields are untouched by the extension.
        assert_eq!(read_u32(&buf, 0x00), SNAPSHOT_MAGIC);
        assert_eq!(read_u32(&buf, 0x08), 1, "enabled still at 0x08");
        crate::live_telemetry::reset_for_tests();
    }

    #[test]
    fn snapshot_version_bump_keeps_v1_offsets_byte_stable() {
        let _g = lock();
        let _t = lock_telemetry();
        let _r = Reset;
        crate::live_telemetry::reset_for_tests();
        clear();
        set_enabled(true);
        set_sample_every(1);
        count(SUBMITS_TOTAL);
        add_latency(SUBMIT_CPU_NS, 111);
        let reading = crate::live_telemetry::TelemetryReading {
            gpc_mhz: Some(2450),
            mem_mhz: Some(14001),
            pstate: Some(0),
            temp_deci_c: Some(623),
            power_mw: None,
            power_cap_mw: None,
            last_refresh_ticks: 0,
            refresh_failures: 0,
        };
        crate::live_telemetry::test_publish(0xAAAA_000A, &reading, 999);

        // Full v2 read and a v1-sized read of the same state.
        let mut v2 = [0u8; SNAPSHOT_BYTES];
        assert_eq!(read_into(&mut v2), Some(SNAPSHOT_BYTES));
        let mut v1 = [0u8; SNAPSHOT_BYTES_V1];
        assert_eq!(read_into(&mut v1), Some(SNAPSHOT_BYTES_V1));
        assert_eq!(read_u32(&v1, 0x04), SNAPSHOT_VERSION_V1, "v1 buffer -> v1");
        assert_eq!(read_u32(&v2, 0x04), SNAPSHOT_VERSION, "full buffer -> v2");
        // Every v1 offset outside the clock-read words is byte-identical
        // (0x10..0x20 holds window/read_time, which advance per read).
        assert_eq!(&v1[0x00..0x04], &v2[0x00..0x04], "magic stable");
        assert_eq!(
            &v1[0x08..0x10],
            &v2[0x08..0x10],
            "enabled/sample_every stable"
        );
        assert_eq!(
            &v1[0x20..SNAPSHOT_BYTES_V1],
            &v2[0x20..SNAPSHOT_BYTES_V1],
            "all counter offsets stable across the version bump"
        );
        // The v2 extension is appended strictly after the v1 block.
        assert_eq!(read_u32(&v2, 0xBC), 2450);
        assert_eq!(
            read_u32(&v2, 0xB8),
            crate::live_telemetry::VALID_GPC_MHZ
                | crate::live_telemetry::VALID_MEM_MHZ
                | crate::live_telemetry::VALID_PSTATE
                | crate::live_telemetry::VALID_TEMP_DECI_C,
            "power bits clear while power fields are None"
        );
        assert_eq!(read_u64(&v2, 0xD0), 0, "power_mw zero when invalid");
        crate::live_telemetry::reset_for_tests();
    }
}
