# Display instance memory (0x2080_0a49) + pushbuffer detach REA — verdicts & ranked live risks

Date: offline session after `3ae5170` (HEAD at start). Branch `main`. Target GPU: RTX 5070 Ti **GB203**.
Linux reference: `C:\temp\nvdriver-linux` (read-only). **No host actions, no live run, no push.**
Evidence tags: [O]/[H] observed (stage-1 klog/dump), [D] repo REA pins (621.01 disassembly), [E] external
reference (nvdriver-linux 580.178.04 metadata/code), [A] static analysis of our code, [V] offline tests/gate,
[WDK] Microsoft WDK contract documentation.

**Bottom line: ONE small code fix implemented (QAITYPE 47 named arm, commit `975bfc5`). The 0x2080_0a49
instmem registration is NOT evidence-pinned as required for our display path — the Linux reference shows
no hard dependency and our path does not use the instmem mechanism. The pushbuffer detach keying value
(0x30) is confirmed unpinned. RootFail is not implementable (void DDI, temporally impossible). Nothing
was guessed.**

---

## 1. Display instance memory (`0x2080_0a49`) — VERDICT: NOT REQUIRED for our display path [E+A]

### 1.1 What the Linux reference does [E]

At GPU init, before any display use (`src/nvidia/kernel/ga10x.rs:2088-2130`), when display is not fused
off:

1. Allocate **64 KiB VRAM** (`0x1_0000`, aligned `0x1_0000`), zero-fill, `fb_flush`
2. Build 24-byte params: `pa`@0x00 (u64), `size=0x10000`@0x08 (u64), `ADDR_FBMEM=2`@0x10 (u32),
   `NV_MEMORY_UNCACHED=1`@0x14 (u32)
3. Send `NV2080_CTRL_CMD_INTERNAL_DISPLAY_WRITE_INST_MEM` (`0x2080_0a49`) to (client, subdevice)
4. On rc=0: record `disp_instmem_pa = pa`. On confirmed rejection: free memory, **boot continues**.
   On unconfirmed (published, outcome unknown): keep backing allocated until teardown.

Field report verification on our exact GPU [E/O]: `docs/FIELD-REPORT-gb203-5070ti.md:247` records
`display instmem: pa, size, rc 3ca000000 10000 0 0` — **rc=0** on GB203.

### 1.2 What instmem is used for — and what it is NOT used for [E]

**Used exclusively for:** the ctxdma→channel bind hash table. `disp_instmem_bind` /
`disp_instmem_bind_raw` / `disp_instmem_unbind` / `disp_instmem_update` (gsp_route.rs:8151-8533)
write host-side ctxdma descriptors into the 64 KiB VRAM region, matching 580.178.04
`instmemBindContextDma_IMPL` / `instmemCommitContextDma_v03_00`. This avoids per-bind GSP round-trips.

**NOT used for (verified by grep — zero `disp_instmem_pa` references):**

| Path | instmem reference? | Evidence |
|---|---|---|
| `set_disp_channel_pushbuf` (0x2080_0a58 attach, gsp_route.rs:8004-8121) | **NONE** | Resolves ctxdma host-side, sends physical address via 0x2080_0a58 |
| Channel alloc interception (gsp_route.rs:6519-6553) | **NONE** | Calls `set_disp_channel_pushbuf` then `rm_alloc`; no instmem check |
| `modeset_ffi.rs` (all modeset FFI entry points) | **NONE** | Zero instmem/0x2080_0a49 references in the entire file |
| Window flips / pushbuffer staging | **NONE** | Goes through 0x2080_0a58 physical registration |

### 1.3 The fallback proves optionality [E]

`modeset_gsp_bind_ctxdma` (gsp_route.rs:12585-12655): when `disp_instmem_pa == 0`, Linux **falls back**
to sending `GSP_RM_CONTROL 0x0002_0102` (`NV0002_CTRL_CMD_BIND_CONTEXTDMA`, 4-byte `hChannel`) to the
ctxdma handle. If instmem were required, no fallback would exist.

All instmem functions early-return when `disp_instmem_pa == 0`:
- `disp_instmem_bind` (:8173): `return ST_NOT_SUPPORTED`
- `disp_instmem_bind_raw` (:8323): early return
- `disp_instmem_unbind` (:8453), `disp_instmem_unbind_all` (:8477), `disp_instmem_unbind_client` (:8497),
  `disp_instmem_update` (:8517): all early return

### 1.4 Our driver does not use the instmem mechanism [A]

Our display path (`kernel-wddm/src/disp_channel.rs`):
- Registers the pushbuffer **physically** via `0x2080_0a58` (step 2 of `allocate_live`) — accepted [O]
- Sends `h_object_buffer = 0` in the 40-byte `NvDispDmaChannelAllocParams` (step 3)
- **Never binds a ctxdma to a channel** — no `0x0002` alloc, no ctxdma bind control
- Window flips stage methods into the pushbuffer and kick the BAR0 PUT register directly

Since we never perform ctxdma binds, the instmem hash table would be empty/unused even if registered.

### 1.5 Repo pins [D]

Searched `parity.md`, `analysis/closed-driver-621/*.md`, `docs/*.md` for `0x2080_0a49`, `instmem`,
`instance memory`, `WRITE_INST_MEM`: **zero hits**. No stock Windows display-alloc sequence pins exist.
`captures/golden/` is empty.

### 1.6 Decision: DO NOT IMPLEMENT

Per the REA-first rule and the task's own condition ("If the Linux code shows a hard dependency ... AND
the control layout is pinned ... implement ... If the dependency or layout is not pinned, document"):

- **Control layout IS pinned** [E]: 24 bytes, fields at ga10x.rs:2095-2098
- **Hard dependency is NOT shown** — the evidence affirmatively points the other way: fallbacks exist,
  registration failure is non-fatal at boot, our path doesn't use the mechanism

**What would close the question:**
1. Live modeset attempt post-f81e6f7: if scanout works without instmem → confirmed optional. If scanout
   fails with a display FE error → instmem becomes suspect #1.
2. Stock 621.x capture showing whether Windows registers instmem at boot and whether display fails
   without it.
3. REA of the GSP-RM firmware's display FE channel constructor to determine if it reads instmem.

**If instmem ever becomes pinned as required**, the implementation prerequisites are: (a) a VRAM
allocator capable of 64 KiB aligned allocation (we currently allocate pushbuffers from NonPagedPool
sysmem, not VRAM), (b) the 24-byte encode (pinned above), (c) placement at boot before any display use
(ga10x.rs:2088 model), not in the per-channel alloc sequence.

---

## 2. Pushbuffer detach on teardown — VERDICT: keying value UNPINNED, documented as risk R1 [E+A+D]

### 2.1 What Linux sends [E]

`modeset_gsp_detach_pushbuf` (gsp_route.rs:12359-12383), called from `nv_rs_modeset_gsp_detach_pushbuf`
(modeset_ffi.rs:1446) by the proprietary C `nvidia-modeset.ko` (not in tree):

| Field | Offset | Value |
|---|---|---|
| class | 0x1c | the channel class (e.g. 0xca7d) |
| inst | 0x20 | `h_instance` from C caller |
| valid | 0x24 | 1 for non-cursor (`class & 0xff != 0x7a`), 0 for cursor |
| **subdev** | **0x30** | **hardcoded `1`** — "The 580 ABI carries the display subdevice instance in the last dword; nouveau always uses BIT(0)" |
| all others | 0x00-0x2c | 0 (addr_space, phys, limit, snoop, aperture, pb_size) |

Purpose (modeset_ffi.rs:1440-1441): *"so the FE push-buffer client stops reading instance memory the
next driver will reuse. The equivalent of nouveau `r535_chan_fini()` →
`r535_disp_chan_set_pushbuf(..., NULL)`."*

### 2.2 The keying conflict — disp-alloc-rea2 claim VERIFIED [E+A]

| Source | 0x30 (subdev) value | Evidence |
|---|---|---|
| Linux **detach** | hardcoded `1` (subdevice **instance**) | [E] gsp_route.rs:12371 |
| Linux **attach** | read from C-caller alloc params `+0x20` — **C caller not in tree** | [E] gsp_route.rs:8027-8031, [A] unpinned |
| **Our attach** | firmware subdevice **handle** (e.g. `0xc1d0_0003`) | [A] disp_channel.rs `encode_pushbuf_params`; accepted rc=0 [O] |
| Stock Windows teardown | **no capture exists** | [D] confirmed absent |

The conflict: if GSP-RM keys the pushbuffer registration by (class, ch_inst, subdev), then our attach
keyed with (0xca7d, 0, firmware_handle) would NOT match a detach keyed with (0xca7d, 0, 1). We cannot
determine from available evidence:
- Whether GSP-RM uses 0x30 as part of the registration key at all
- What value the C caller passes at alloc-params +0x20 (Linux attach source)
- Whether our attach's firmware-handle value was correctly keyed (rc=0 proves acceptance, not keying)

**Verified: the disp-alloc-rea2 claim ("the keying value is unpinned") is CORRECT.**

### 2.3 Decision: DO NOT IMPLEMENT — ranked live risk R1

Choosing either value (1 or firmware handle) for the detach would be a guess. Per REA-first, this stays
documented as a risk.

**What would close it:**
1. Stock 621.x capture of `kdispSetPushBufferParamsToPhysical` teardown params (the 0x2080_0a58 detach)
2. A supervised live reload observation: stage/enable/disable/reload cycles are expected in the staging
   workflow; a stale FE registration could fault on reload
3. REA of the GSP-RM firmware's 0x2080_0a58 handler to determine the actual keying fields

**Our `release_live`/`unwind_alloc_locked`** (disp_channel.rs:604, 636) free pushbuffer DMA memory with
no detach — the reload hazard remains open.

---

## 3. RootFail (SetRootPageTable void DDI) — VERDICT: NOT IMPLEMENTABLE, documented [WDK+A]

### 3.1 The WDK contract [WDK]

`DxgkDdiSetRootPageTable` returns **void** — the driver cannot report failure to dxgkrnl. Our
implementation (`dxgk.rs:5647`):
```rust
unsafe extern "system" fn dxgk_ddi_set_root_page_table(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSetRootPageTable,
) // returns ()
```

### 3.2 Why "fail StartDevice earlier" is temporally impossible [A]

The crash-10e recommendation was "consider failing StartDevice earlier when the root install fails."
But `DxgkDdiSetRootPageTable` is called by VidMm at **context-creation time**, which is **after**
`DxgkDdiStartDevice` has already returned. The stage-1 klog confirms the ordering:

```
0x00002777 GspReady          ; StartDevice: GSP-RM boot
0x00002b0f DispAlEr ...      ; StartDevice: display alloc (failed pre-f81e6f7)
0x00002b18 CreateCtx (node 5) ; post-StartDevice: process creates context
0x00002b1f SetRootPT ...     ; post-StartDevice: VidMm root page table setup
0x00002b1f RootFail ...      ; void DDI failed silently
0x000043ec CreateProc ...    ; second process (~17.39s)
<crash>                      ; 0x10E via BuildPagingBuffer FLUSH_TLB
```

There is no earlier point at which we could "fail StartDevice" for a root-install failure that hasn't
happened yet. The DDI is only invoked via the driver initialization data table (dxgk.rs:1846), never
from within StartDevice.

### 3.3 Current mitigation is the maximum within the contract [A]

On root-install failure, `dxgk_ddi_set_root_page_table` already:
1. Marks the channel `ready = false` (so it's not eligible for work)
2. Calls `ctx.wddm_state.withdraw_context_root(ctx_h)`
3. Logs `RootFail` with context handle, node ordinal, members, and whether binding succeeded

This is the best a void DDI can do. The actual 0x10E trigger was **BuildPagingBuffer returning
STATUS_NOT_SUPPORTED** (Arg3=0xC00000BB), which is a separate issue addressed by the paging contract
filter (crash-10e.md §1.2, stage1_10e_tests).

### 3.4 Decision: DO NOT IMPLEMENT

No code change is possible within the WDK contract. The recommendation to "fail StartDevice earlier"
is based on a temporal misunderstanding — SetRootPageTable runs after StartDevice. Documented here for
the record.

---

## 4. QAITYPE 47 (64BITONLYCAPS) — IMPLEMENTED [WDK+D+V] commit `975bfc5`

### 4.1 Change

- **`src/common/abi/src/wddm.rs`**: Added `Wddm64BitOnlyCaps = 47` to `QueryAdapterInfoType` enum +
  `from_raw(47)` case + test assertion
- **`kernel-wddm/src/dxgk.rs`**: Added named match arm before the `_` catch-all:
  ```rust
  // `DXGKQAITYPE_64BITONLYCAPS` (47): this adapter is not 64-bit-only, so the
  // caps query is refused with STATUS_NOT_SUPPORTED — identical to the generic
  // arm's behavior, but named and documented so the refusal is explicit rather
  // than a silent fallthrough.
  Some(QueryAdapterInfoType::Wddm64BitOnlyCaps) => NtStatus::NOT_SUPPORTED.raw(),
  ```
- **Test**: `qaitype_47_64bitonlycaps_has_named_not_supported_arm` in `stage1_10e_tests`

### 4.2 Evidence

- [WDK] `DXGKQAITYPE_64BITONLYCAPS = 47` in `d3dkmddi.h` (Microsoft Learn:
  DXGK_QUERYADAPTERINFOTYPE enumeration)
- [D] crash-10e.md:36: "QAITYPE 47 = 64BITONLYCAPS -> NOT_SUPPORTED (legit caps query)"
- [D] crash-10e.md:50-52: "type 47 = DXGKQAITYPE_64BITONLYCAPS, a legitimate caps-query refusal,
  not a crash trigger"
- [V] Gate 6/6 passed on commit `975bfc5`

### 4.3 Behavior change: NONE

The named arm returns the identical `STATUS_NOT_SUPPORTED` (0xC00000BB) as the generic `_` arm did.
The change is purely documentary — the refusal is now explicit and named in code rather than a silent
fallthrough.

---

## 5. Ranked live-attempt risks (updated from disp-alloc-rea2 §7)

1. **R1 — No pushbuffer detach on teardown** [E+A+D]. `release_live`/`unwind_alloc_locked` free
   pushbuffer DMA memory without the `0x2080_0a58` detach. The detach shape is [E]-pinned but the
   `subdev`@0x30 keying value is confirmed unpinned (§2). Reload cycles are expected in the staging
   workflow; a stale FE registration could fault on reload. **Closure:** stock 621.x teardown capture
   or supervised live reload observation. Pre-live reviewers should weigh this explicitly.
2. **R2 — No display instance memory (`0x2080_0a49`) registration** [E+A]. Downgraded from disp-alloc-rea2:
   the Linux reference shows **no hard dependency** (§1) — instmem is used exclusively for ctxdma binds,
   which our path never performs, and Linux has explicit fallbacks when instmem is absent. Remains a
   risk only if the Blackwell display FE independently requires instmem at scanout time (firmware-internal,
   not visible in host-side Linux code). **Closure:** live modeset attempt post-f81e6f7.
3. **R3 — `h_object_buffer=0`** (Q1 from disp-alloc-rea2). If the channel constructor rejects it,
   expect `DispAlEr c=0x37` (INVALID_OBJECT_BUFFER). **Closure:** live probe post-f81e6f7.
4. **R4 — cursor `0xca7a` / window-imm `0xca7b` not allocated** [A]. Pointer DDIs are SUCCESS stubs
   (software cursor) — a parity gap, not a crash risk.
5. **R5 — `0xca71`/`0xca73` not allocated** [D+E optional]. Low per pins.

---

## 6. Evidence tags

[O]/[H] stage-1 klog + dump facts (prior incident, quoted from crash-10e.md and disp-alloc-rea.md);
[D] repo pins (crash-10e.md, rmapi/allocation.rs registry, parity.md — and confirmed ABSENCE of
0x2080_0a49/instmem pins); [E] nvdriver-linux reference (`src/nvidia/kernel/ga10x.rs:2088-2130`,
`src/nvidia/kernel/gsp_route.rs:6519-6553, 8004-8121, 8151-8533, 12359-12383, 12585-12655`,
`src/nvidia/kernel/modeset_ffi.rs:1440-1456`, `docs/FIELD-REPORT-gb203-5070ti.md:247`);
[A] static analysis of our code (`kernel-wddm/src/disp_channel.rs`, `kernel-wddm/src/dxgk.rs:3853-4360,
5647-5731`); [WDK] Microsoft WDK `d3dkmddi.h` (DXGK_QUERYADAPTERINFOTYPE, DxgkDdiSetRootPageTable
void contract); [V] offline gate 6/6 on commit `975bfc5` (QAITYPE 47 named arm + test). No VFIO VM run
and no post-f81e6f7 live run was performed or claimed. No host actions taken.
