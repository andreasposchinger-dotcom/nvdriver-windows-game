//! Offline timing, pool, DMA, BAR and spinlock primitives for the miniport tests.
//! No entry point, driver imports, hardware, display or device file access.
use crate::nt::{KSpinLock, Kirql};
use core::sync::atomic::{AtomicUsize, Ordering};

// SAFETY: these names match the extern declarations in nt.rs. The test
// executable does not link ntoskrnl or hal. Each lock points to a valid,
// aligned, zero-initialized usize accessed atomically while the tests run.
#[unsafe(no_mangle)]
unsafe extern "system" fn KeAcquireSpinLockRaiseToDpc(lock: *mut KSpinLock) -> Kirql {
    let lock = unsafe { AtomicUsize::from_ptr(lock) };
    while lock.swap(1, Ordering::Acquire) != 0 {
        std::thread::yield_now();
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeReleaseSpinLock(lock: *mut KSpinLock, _: Kirql) {
    unsafe { AtomicUsize::from_ptr(lock) }.store(0, Ordering::Release);
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeQueryPerformanceCounter(frequency: *mut i64) -> i64 {
    if !frequency.is_null() {
        unsafe { frequency.write(10_000_000) };
    }
    TEST_TICKS.get()
}

pub type Event = (u8, usize, Kirql);
pub fn trace_event(op: u8, address: usize) {
    TRACE.with_borrow_mut(|t| {
        if let Some(v) = t {
            v.push((op, address, TEST_IRQL.get()))
        }
    });
}
pub fn trace_begin() {
    TRACE.with_borrow_mut(|t| *t = Some(std::vec::Vec::new()))
}
pub fn trace_end() -> std::vec::Vec<Event> {
    TRACE.with_borrow_mut(|t| t.take().unwrap())
}

std::thread_local! {
    static TRACE:core::cell::RefCell<Option<std::vec::Vec<Event>>>=const {core::cell::RefCell::new(None)};
    static TEST_TICKS: core::cell::Cell<i64> = const {core::cell::Cell::new(0)};
    static TEST_IRQL: core::cell::Cell<Kirql> = const {core::cell::Cell::new(0)};
    static FAIL_AT: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    static BALANCE: core::cell::Cell<isize> = const { core::cell::Cell::new(0) };
}

pub fn set_ticks(value: i64) {
    TEST_TICKS.set(value)
}

pub fn set_irql(value: Kirql) {
    TEST_IRQL.set(value)
}

pub fn fail_next_allocation() {
    fail_allocation(1)
}

pub fn fail_allocation(n: usize) {
    FAIL_AT.set(n)
}
pub fn pool_balance() -> isize {
    BALANCE.get()
}

// Allocate zeroed, 16-byte aligned test objects and remember their lengths.
// Only invoked by the callback tests, never linked into the kernel image.
#[unsafe(no_mangle)]
unsafe extern "system" fn ExAllocatePool2(_: u64, n: usize, _: u32) -> crate::nt::Pvoid {
    let nfail = FAIL_AT.get();
    FAIL_AT.set(nfail.saturating_sub(1));
    if nfail == 1 {
        return core::ptr::null_mut();
    }
    let Some(layout) = n
        .checked_add(16)
        .and_then(|size| std::alloc::Layout::from_size_align(size, 16).ok())
    else {
        return core::ptr::null_mut();
    };
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    if p.is_null() {
        return p.cast();
    }
    unsafe {
        BALANCE.set(BALANCE.get() + 1);
        p.cast::<usize>().write(layout.size());
        p.add(16).cast()
    }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn ExFreePoolWithTag(ptr: crate::nt::Pvoid, _: u32) {
    let p = unsafe { ptr.cast::<u8>().sub(16) };
    let layout =
        std::alloc::Layout::from_size_align(unsafe { p.cast::<usize>().read() }, 16).unwrap();
    BALANCE.set(BALANCE.get() - 1);
    unsafe { std::alloc::dealloc(p, layout) };
}

#[unsafe(no_mangle)]
extern "system" fn KeQueryUnbiasedInterruptTime() -> u64 {
    static NOW: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    NOW.fetch_add(10, Ordering::Relaxed)
}

// Only the queue tests use these mappings. The addresses are synthetic
// identifiers and every read/write goes to ordinary test process memory.
#[unsafe(no_mangle)]
unsafe extern "system" fn RtlCmDecodeMemIoResource(
    desc: *const crate::nt::CmPartialResourceDescriptor,
    start: *mut u64,
) -> u64 {
    let d = unsafe { desc.read_unaligned() };
    if !start.is_null() {
        unsafe { start.write(d.start) }
    };
    let shift = if d.r#type == 7 {
        match d.flags & 0xe00 {
            0x200 => 8,
            0x400 => 16,
            0x800 => 32,
            _ => 0,
        }
    } else {
        0
    };
    u64::from(d.length) << shift
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmMapIoSpace(_: u64, n: usize, _: u32) -> crate::nt::Pvoid {
    unsafe { ExAllocatePool2(0, n, 0) }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmMapIoSpaceEx(pa: u64, n: usize, _: u32) -> crate::nt::Pvoid {
    if PA_AWARE.with(|f| f.get()) && pa != 0 {
        // PA-aware model (opt-in, P6 persistent-mapping-cache tests): one
        // stable buffer per physical page; content survives unmap/remap like
        // real hardware, and repeated maps of the same PA return the same VA.
        PA_MAP_CALLS.with(|c| c.set(c.get() + 1));
        let found = PA_REGISTRY
            .with_borrow_mut(|reg| reg.iter().find(|(p, _)| *p == pa).map(|(_, va)| *va));
        if let Some(va) = found {
            return va as crate::nt::Pvoid;
        }
        let va = unsafe { ExAllocatePool2(0, n, 0) };
        if !va.is_null() {
            PA_REGISTRY.with_borrow_mut(|reg| reg.push((pa, va as usize)));
        }
        return va;
    }
    unsafe { ExAllocatePool2(0, n, 0) }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmUnmapIoSpace(p: crate::nt::Pvoid, _: usize) {
    if PA_AWARE.with(|f| f.get()) {
        // PA-aware model: unmapping detaches the kernel VA but the physical
        // page (buffer + content) stays registered until pa_aware_reset().
        PA_UNMAP_CALLS.with(|c| c.set(c.get() + 1));
        let _ = p;
        return;
    }
    unsafe { ExFreePoolWithTag(p, 0) }
}

std::thread_local! {
    static PA_AWARE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    static PA_REGISTRY: core::cell::RefCell<std::vec::Vec<(u64, usize)>> =
        const { core::cell::RefCell::new(std::vec::Vec::new()) };
    static PA_MAP_CALLS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
    static PA_UNMAP_CALLS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Opts this thread into the PA-aware `MmMapIoSpaceEx`/`MmUnmapIoSpace`
/// model. Default OFF: every pre-existing test keeps the original
/// fresh-buffer-per-map behavior, so this is purely additive.
pub fn set_pa_aware(on: bool) {
    PA_AWARE.with(|f| f.set(on));
}

/// Number of `MmMapIoSpaceEx` calls since the last `pa_aware_reset`.
pub fn pa_map_calls() -> u64 {
    PA_MAP_CALLS.with(|c| c.get())
}

/// Number of `MmUnmapIoSpace` calls since the last `pa_aware_reset`.
pub fn pa_unmap_calls() -> u64 {
    PA_UNMAP_CALLS.with(|c| c.get())
}

/// Frees every PA-aware buffer, restores the pool balance and zeroes the
/// call counters. Call at the end of every PA-aware test.
pub fn pa_aware_reset() {
    PA_REGISTRY.with_borrow_mut(|reg| {
        for (_, va) in reg.drain(..) {
            unsafe { ExFreePoolWithTag(va as crate::nt::Pvoid, 0) };
        }
    });
    PA_MAP_CALLS.with(|c| c.set(0));
    PA_UNMAP_CALLS.with(|c| c.set(0));
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmAllocateContiguousMemorySpecifyCache(
    n: usize,
    _: u64,
    _: u64,
    _: u64,
    _: u32,
) -> crate::nt::Pvoid {
    unsafe { ExAllocatePool2(0, n, 0) }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn MmFreeContiguousMemorySpecifyCache(
    p: crate::nt::Pvoid,
    _: usize,
    _: u32,
) {
    unsafe { ExFreePoolWithTag(p, 0) }
}

#[unsafe(no_mangle)]
extern "system" fn MmGetPhysicalAddress(_: crate::nt::Pvoid) -> u64 {
    0x1000
}

#[unsafe(no_mangle)]
extern "system" fn KeGetCurrentIrql() -> Kirql {
    TEST_IRQL.get()
}

#[unsafe(no_mangle)]
extern "system" fn KeStallExecutionProcessor(_: u32) {}

#[unsafe(no_mangle)]
extern "system" fn KeDelayExecutionThread(_: i8, _: u8, _: *const i64) -> crate::nt::NtStatusRaw {
    0
}

#[unsafe(no_mangle)]
extern "system" fn PsGetCurrentProcessId() -> crate::nt::Handle {
    std::process::id() as usize as crate::nt::Handle
}

// The offline model checks the call convention and mutual exclusion
// on the dedicated queue guard. No other dispatcher objects use this
// wait in the host fixtures.
#[unsafe(no_mangle)]
unsafe extern "system" fn KeInitializeMutex(m: crate::nt::Pvoid, level: u32) {
    debug_assert_eq!(level, 0);
    unsafe { m.cast::<usize>().write(0) };
}
#[unsafe(no_mangle)]
unsafe extern "system" fn KeWaitForSingleObject(
    m: crate::nt::Pvoid,
    reason: u32,
    mode: i8,
    alert: u8,
    timeout: *const i64,
) -> i32 {
    debug_assert_eq!((reason, mode, alert), (0, 0, 0));
    if !timeout.is_null() {
        // P1a poller-wakeup model: an auto-reset (synchronization) event
        // wait with a bounded timeout. A pending signal is consumed
        // (swap back to 0) and reported as STATUS_SUCCESS; with no pending
        // signal the bounded timeout is modeled as expiring immediately
        // (STATUS_TIMEOUT = 0x102), which keeps the sim deterministic.
        // The real poller re-scans all state after either return value.
        trace_event(9, m as usize);
        let word = unsafe { AtomicUsize::from_ptr(m.cast()) };
        let old = word.swap(0, Ordering::AcqRel);
        return if old != 0 { 0 } else { 0x102 };
    }
    trace_event(1, m as usize);
    let word = unsafe { AtomicUsize::from_ptr(m.cast()) };
    while word.swap(1, Ordering::Acquire) != 0 {
        std::thread::yield_now();
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "system" fn KeReleaseMutex(m: crate::nt::Pvoid, wait: u8) -> i32 {
    debug_assert_eq!(wait, 0);
    trace_event(2, m as usize);
    let old = unsafe { AtomicUsize::from_ptr(m.cast()) }.swap(0, Ordering::Release);
    debug_assert_eq!(old, 1);
    0
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeInitializeSpinLock(lock: *mut KSpinLock) {
    unsafe {
        lock.write(0);
    }
}
#[unsafe(no_mangle)]
unsafe extern "system" fn KeAcquireInStackQueuedSpinLock(
    lock: *mut KSpinLock,
    handle: *mut crate::nt::KLockQueueHandle,
) {
    unsafe {
        let old = TEST_IRQL.replace(crate::nt::DISPATCH_LEVEL);
        KeAcquireSpinLockRaiseToDpc(lock);
        handle.write(crate::nt::KLockQueueHandle {
            next: core::ptr::null_mut(),
            lock,
            old_irql: old,
        });
    }
    trace_event(3, lock as usize);
}
#[unsafe(no_mangle)]
unsafe extern "system" fn KeReleaseInStackQueuedSpinLock(handle: *mut crate::nt::KLockQueueHandle) {
    unsafe {
        trace_event(4, (*handle).lock as usize);
        KeReleaseSpinLock((*handle).lock, (*handle).old_irql);
        TEST_IRQL.set((*handle).old_irql);
    }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeClearEvent(event: *mut crate::nt::KEvent) {
    assert!(TEST_IRQL.get() <= 2);
    trace_event(8, event as usize);
    unsafe { AtomicUsize::from_ptr(event.cast::<usize>()) }.store(0, Ordering::Release);
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeSetEvent(
    event: *mut crate::nt::KEvent,
    increment: i32,
    wait: u8,
) -> i32 {
    assert_eq!((increment, wait), (0, 0));
    assert!(TEST_IRQL.get() <= 2);
    trace_event(7, event as usize);
    // Model the notification bit only in the synthetic event storage.
    unsafe { AtomicUsize::from_ptr(event.cast::<usize>()) }.swap(1, Ordering::AcqRel) as i32
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeAcquireSpinLockAtDpcLevel(lock: *mut KSpinLock) {
    assert_eq!(TEST_IRQL.get(), 2);
    unsafe { KeAcquireSpinLockRaiseToDpc(lock) };
}

#[unsafe(no_mangle)]
unsafe extern "system" fn KeReleaseSpinLockFromDpcLevel(lock: *mut KSpinLock) {
    assert_eq!(TEST_IRQL.get(), 2);
    unsafe { KeReleaseSpinLock(lock, 2) };
}
