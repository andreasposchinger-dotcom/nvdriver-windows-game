# GB203 identity-statics audit + fix (RTX 5070 Ti, chip 0x1b3, DEV_2C05)

- **Agent:** Mistral Vibe (offline session; user away gaming)
- **Base:** `main` @ `4d2c99e` (HEAD; mission named `f71dc14`, current HEAD is its docs child)
- **Scope:** offline repo work only. **No host actions** (no reboot/bcdedit/signing/HVCI/driver
  load/GPU-PCI access/device opens). Not pushed (parent pushes). 100% pure Rust `#![no_std]`;
  clean-room; no proprietary bytes copied.
- **Evidence tags:** `[O]` observed stock behavior (live-verified RTX 5090/GB202 621.01),
  `[H]` bare-metal (quoted from repo records, not re-verified here), `[D]` disassembly/static
  analysis / repo+Linux-reference tables, `[E-pub]` NVIDIA public specification (external
  reference, never copied), `[A]` assumption/unknown — conservative, never guessed, `[V]`
  offline test/gate. Nothing here is newly `[H]`-verified; all verification is `[V]` offline.
- **Register items addressed:** `target/agent-notes/rea-backlog.md` §6 #9 (P9 VRAM cap),
  #10 (clocks/telemetry statics), #15 (GB203 telemetry layouts + per-chip TjMax).

## 1. Identity mechanism (reused, not invented)

- `ProbedIdentity { boot0, boot42, boot_id: BootId { chip_id, .. }, arch_family, gsp_abi, .. }`
  — `src/nvidia/src/gpu.rs:55`, `src/nvidia/src/gpu/chip_arch.rs:12`; probed once in
  `GpuAdapter::start_with_pci` (`kernel-wddm/src/dxgk.rs:2472`), stored in
  `ctx.adapter.identity`, klog `ProbeOK` (GB203 card: chip `0x1b3`, DEV_2C05).
- Existing classification consumers: `paging_identity_class`
  (`src/nvidia/src/rmapi/capabilities.rs:49`, commit `7094e29`) and chip-id keying precedents
  (`src/nvidia/src/rmapi/mod.rs:1086` `chip_id == 0x1b2 ? 2407 : 1530`;
  `kernel-wddm/src/dxgk.rs:2576`; `src/nvidia/src/rmapi/controls.rs:780`).
- **New table** `src/nvidia/src/rmapi/identity_statics.rs`: `StaticIdentityClass`
  {`Gb202`, `Gb203`, `Unpinned`} keyed on `boot_id.chip_id` (`0x1b2`/`0x1b3`/other);
  `None` → `Gb202` (offline default-5090 convention, mirrors `paging_identity_class`).
  Deliberately separate from `PagingIdentityClass`: paging caps are GSP-ABI-keyed (a serving
  capability), these statics are chip-property-keyed (a silicon fact).
- **Live-reachability note:** the PgGate (`kernel-wddm/src/dxgk.rs:2681`) fails StartDevice for
  unserved identities (incl. GB203) today, so the QAI perf paths are unreachable live on GB203
  until a verified non-GB202 flush producer exists. These fixes are correctness hygiene for
  that landing + the offline RM server; they change no live GB202 behavior (regression-guarded
  by tests).

## 2. Pins available for GB203 (RTX 5070 Ti)

| Pin | Value | Tag | Source |
|---|---|---|---|
| Device identity | DEV_2C05 = "NVIDIA GeForce RTX 5070 Ti", Blackwell2 | [D] | `src/nvidia/src/hardware.rs:475`; Linux reference `device_name_vectors.rs:961`; `target/agent-notes/gb203-firmware.md` §1 (host GPU DEV_2C05 SUBSYS_F33310B0 REV_A1) |
| Boost clock | 2.45 GHz | [E-pub] | NVIDIA public spec (nvidia.com RTX 5070 family specifications), verified via web search this session |
| FB size | 16 GB GDDR7 | [E-pub] | same |
| Bus width | 256-bit | [E-pub] | same |
| Memory type | 28 Gbps GDDR7 (896 GB/s) | [E-pub] | same |
| CUDA cores | 8960 → 70 SMs (÷128 FP32/SM) | [E-pub derived] | same + public Blackwell SM architecture |
| Compute capability | 12.0; PCIe 5.0 x16 | [E-pub] | same |
| GSP boot | GSP-RM boot observed on GB203 | [D]/[H] | `target/agent-notes/crash-10e.md` (quoted record) |
| **TjMax** | **none** | — | not in repo, not in Linux reference (`C:\temp\nvdriver-linux`, read-only sweep), not in NVIDIA public specs |
| **GB203 MCLK (MHz)** | **none** (only 28 Gbps transfer rate) | — | NVIDIA public specs state no MHz clock |

Linux reference sweep (`C:\temp\nvdriver-linux`, read-only): device-name tables only; **no**
per-chip boost-clock/FB-size/TjMax spec tables for GB203 (checked `chip_arch.rs`, `gsp_boot.rs`,
`mmu/vram.rs`, `rmapi/`). Repo notes sweep (`target/agent-notes/*.md`, `parity.md`,
`analysis/`): no GB203 clock/VRAM captures; `captures/golden/` holds GB202 only.

## 3. Audit findings (file:line @ `4d2c99e`) and verdicts

### 3.1 Served via QueryAdapterInfo (`kernel-wddm/src/dxgk.rs`)

| # | Site | Value today | Verdict |
|---|---|---|---|
| F1 | `dxgk.rs:4050` (NodePerfData `Frequency` static fallback), `:4067`, `:4068` (`MaxFrequency`/`MaxFrequencyOC`) | `2_407_000_000` Hz hardcoded | GB202/5090 boost [O]; **wrong on GB203 → FIXED** (table: GB203 2.45 GHz [E-pub], unpinned 0 [A]) |
| F2 | `dxgk.rs:4082` (AdapterPerfData `MemoryFrequency` fallback), `:4105`, `:4106` (`MaxMemoryFrequency`/`OC`) | `14_000_000_000` Hz hardcoded | GB202 [O]; no independent GB203 MCLK pin → **FIXED structurally** (table; GB203 carries the GB202 [O] value forward marked [A-provisional], unpinned 0 [A]); open item §5 |
| F3 | `dxgk.rs:4108` AdapterPerfData `Power` +0x2c | `73` fixed | unit/semantics unpinned [A] (register #10) → **left, open** |
| F4 | `dxgk.rs:4122-4126` AdapterPerfDataCaps | `1.792e12 / 6.4e10 / 3200 / 900 / 880` | no pin anywhere [A] → **left, open** |
| F5 | `dxgk.rs:4153-4160` GpuVersion | `"98.02.2E.00.01"` / `"Blackwell (GB202)"` | VBIOS source unpinned [A]; no pinned GB203 replacement string → **left, open** (the GB202 arch string is wrong on GB203 but inventing one is worse) |
| F6 | `dxgk.rs:4005` PhysicalAdapterCaps `nodes` | `SCHEDULER_NODES` (`wddm_state.rs:863` = rmapi `NODE_COUNT`) | node topology unpinned (register #7) → **left, open** |
| F7 | `dxgk.rs:4028` DisplayDriverCapsExt | `0x3` | stock 621.01 value; no per-chip pin; not a clock/memory static → **left** (noted) |

### 3.2 VRAM / segments

| # | Site | Value today | Verdict |
|---|---|---|---|
| F8 | `src/nvidia/src/segments.rs:28-36` `local_bytes` | `min(BAR1, 30 GiB)` (256 MiB floor <1 MiB) | BAR1-derived; the 30 GiB cap **cannot bind on GB203** (16 GiB FB ⇒ BAR1 ≤ 16 GiB) — not an identity bug in the served value today; the cap is WPR2/FRTS/heap reservation preservation, inventory unpinned (register #9; `parity.md:2117`: stock 5090 = 32,187 MiB vs port 30,720 MiB [O,VFIO]). **FIXED per mission**: new `local_bytes_for(identity, bar1)` adds the per-chip pinned FB ceiling on top of the unchanged 30 GiB cap (GB202 32 GiB [E-pub] — never binds below the 30 GiB cap; GB203 16 GiB [E-pub]; unpinned none [A]). Identity threaded through `segment_description`/`fill_legacy_segment`/`fill_segment_descriptor4` (`src/nvidia/src/rmapi/mod.rs`) and the call sites `dxgk.rs:3826/3828` (QAI segment export), `dxgk.rs:4563` (allocation fits), `dxgk/page_table.rs:159` (page-table bound) |
| F9 | `src/nvidia/src/rmapi/controls.rs:202` `chip_specs` | Blackwell2 arm keyed **only on arch_family** → serves RTX 5090 name / `0x2b85` / 32 GB / 512-bit / 170 SMs to **all** Blackwell2 incl. GB203, via `handle_gpu_name` (:503), `handle_fb_info_v2` RAM_SIZE (:551, `vram_mb*1024` KiB), `handle_bus_pci_bar_info` (:612, BAR1 = vram_mb), `fill_gr_info_entries` (:724) | **FIXED**: Blackwell2 arm now keyed on `boot_id.chip_id`; GB203 arm with pinned fields (§2). GB202/`None` unchanged [O]; other Blackwell2 chips keep the representative entry [A] (open item) |
| F10 | `src/nvidia/src/rmapi/mod.rs:78` `DEFAULT_VRAM_BYTES` | 32 GiB default `vram_total` | live detection path **exists**: `dxgk.rs:2561` `set_vram_total(gsp.static_info.fb_length)` (GSP-RM-reported FB size); the default is the offline-5090 convention → **left, documented** |
| F11 | `src/nvidia/src/gpu/gsp_transport.rs:845/:694`, `gsp_boot.rs:515` | 32 GiB `fb_size` | **test fixtures only** (GB202 simulations) → no change |
| F12 | `src/nvidia/src/rmapi/mod.rs:1633` UMDRIVERPRIVATE `pci_dev_id` | arch_family → `_ => 0x2b85` (serves 5090's device id to GB203) | **left, open**: chip `0x1b3` is shared by board variants (RTX 5080 DEV_2C02 also GB203), and `ProbedIdentity` carries no PCI device id — a correct fix needs `GpuAdapter.pci_device_id` threaded in, not a chip-id guess. Closing evidence: device-id-aware identity or per-board stock capture |

### 3.3 CPU-side clock/telemetry fallbacks (RM controls/escapes; live forwarding wins when a session exists)

| # | Site | Value today | Verdict |
|---|---|---|---|
| F13 | `controls.rs:780-787` `handle_clk_info` | keys on `specs.pci_device_id == 0x2b85` → else `1_530_000/877_000` kHz | after the F9 fix GB203 (`0x2c05`) automatically falls to the conservative else-branch → **left** (note: behavior becomes conservative by construction) |
| F14 | `controls.rs:813-817` `handle_clk_get_info_v2` | arch-family table; Blackwell2 → `2_407_000/14_001_000` kHz | wrong boost on GB203 ([E-pub] pin exists) but these are register-#10 CPU-side fallbacks outside the named fix scope → **left, open** |
| F15 | `controls.rs:1334-1339` (`0x2080_9064`) | same arch table | **left, open** (same) |
| F16 | `controls.rs:1418-1423` (`0x2080_2080` boost_khz) | same arch table | **left, open** (same) |
| F17 | `kernel-wddm/src/admin.rs:451-460` (`0x2080_1002` marshaling) | `14_000_000/2_407_000/1_500_000` hardcoded | **left, open** (same class) |
| F18 | `src/nvidia/src/rmapi/mod.rs:1086-1089` KMD_NVML_GET_TELEMETRY | already identity-keyed conservative (`chip_id == 0x1b2 ? GB202 : 1530/877/300000/gen3`) | GB203 gets conservative values by design → **left** (note) |
| F19 | `rmapi/mod.rs:1075+` NVML escape statics (temp 38 C, 42000 mW, fan 30%) | fixed | register #10 → **left, open** |

### 3.4 TjMax (register #15)

| # | Site | Value today | Verdict |
|---|---|---|---|
| F20 | `kernel-wddm/src/live_telemetry.rs:72` `TJMAX_24_8_GB202 = 90*256`; `kernel-wddm/src/gsp_session.rs:2098` `TJMAX_24_8`; decode in `src/nvidia/src/gpu/gsp_telemetry.rs` | 90 C, GB202 pin [A per-chip] | **GB203 TjMax UNPINNED** in every allowed source → per mission item 5 **left at current behavior**, open item §5 (code already carries `[A: per-chip]` comments) |

## 4. Changes made (all `[V]`-verified offline; gate 6/6)

1. **NEW `src/nvidia/src/rmapi/identity_statics.rs`** — `StaticIdentityClass`,
   `static_identity_class`, `IdentityStatics { max_gpc_hz, max_mem_hz, fb_ceiling_bytes }`,
   `identity_statics_info`, `identity_statics_for`; exported from `rmapi/mod.rs`.
   - GB202: `2_407_000_000` [O] / `14_000_000_000` [O] / 32 GiB [E-pub] — byte-identical to the
     previous hardcoded constants (regression guard).
   - GB203: `2_450_000_000` [E-pub] / `14_000_000_000` [A-provisional carry-over, §5] / 16 GiB [E-pub].
   - Unpinned: `0` / `0` / `u64::MAX` [A] — claim no unverified clock (same serve-less pattern as
     `paging_caps_info`); no unverified FB ceiling (BAR1 physically bounds local bytes).
2. **`kernel-wddm/src/dxgk.rs`** — NodePerfData (fallback `hz`, Max, MaxOC) and AdapterPerfData
   (mem fallback, MaxMem, MaxOC) now serve from `identity_statics_for(ctx.adapter.identity)`.
3. **`src/nvidia/src/segments.rs`** — new `local_bytes_for(identity, bar1)` =
   `min(local_bytes(bar1), fb_ceiling)`; `local_bytes` unchanged.
4. **`src/nvidia/src/rmapi/mod.rs`** — `segment_description`/`fill_legacy_segment`/
   `fill_segment_descriptor4` take `identity: Option<ProbedIdentity>` (A4-style explicit
   threading); LOCAL size uses `local_bytes_for`. Call sites updated: `dxgk.rs:3826/3828`,
   `dxgk.rs:4563`, `dxgk/page_table.rs:159`, tests (`rmapi/mod.rs`, `tests/miniport/contracts.rs:503`).
5. **`src/nvidia/src/rmapi/controls.rs`** — `chip_specs` Blackwell2 arm keyed on chip id; new
   GB203 arm (name/short_name/`0x2c05`/16 GB/256-bit/70 SM [E-pub derived]/cc 12/PCIe 5 x16/
   uses_gsp; `max_threads_per_sm` 1536 [A same-family carry-over]).

## 5. Residual open items (unpinned — NOT guessed; exact closing evidence)

1. **GB203 TjMax** (F20): no pin in repo / Linux reference / NVIDIA public specs. Current 90 C
   GB202 value keeps serving (mission item 5). *Closing evidence:* stock `0x2080_852b` capture
   on the 5070 Ti, or an NVIDIA public thermal specification for GB203.
2. **GB203 MaxMemoryFrequency independent pin** (F2): table carries the GB202 [O] 14 GHz forward
   marked [A-provisional] (NVIDIA public specs give only the 28 Gbps transfer rate, shared with
   the 5090). *Closing evidence:* stock AdapterPerfData capture on the 5070 Ti, or an NVIDIA
   public MCLK (MHz) spec; then flip one constant in `identity_statics.rs`.
3. **CPU-side clock fallback tables** (F14-F17): `controls.rs` `handle_clk_get_info_v2` /
   `0x2080_9064` / `0x2080_2080` and `admin.rs:451` still serve arch-family GB202 clocks to
   GB203 (register #10). *Closing evidence:* route them through `identity_statics_for` (pin
   exists for the GPC max) or stock RM-control captures on the 5070 Ti.
4. **AdapterPerfDataCaps / Power unit / FanRPM / GpuVersion strings** (F3-F5): no pins anywhere.
   *Closing evidence:* stock QAI captures on the 5070 Ti (and 5090 for the units).
5. **Node topology** (F6): register #7. *Closing evidence:* paired D3DKMTQueryAdapterInfo
   type-25/0 stock node-table captures.
6. **Reservation inventory** (F8, register #9): the 30 GiB cap remains a conservative
   preservation pending the per-region WPR2/FRTS/heap inventory. *Closing evidence:* stock
   reservation inventory (parity.md W02 entries).
7. **GB203 board variants** (F9/F12): chip `0x1b3` is shared by RTX 5080 (DEV_2C02, boost
   2.617 GHz [E-pub]) and RTX 5070 Ti; `ProbedIdentity` carries no PCI device id, so the new
   arms key on chip id and serve 5070 Ti pins to any GB203 board (under-claim vs the 5080 =
   conservative direction; both boards fail the PgGate live today). *Closing evidence:* thread
   `GpuAdapter.pci_device_id` into the identity key, or per-board stock captures.
8. **Other Blackwell2 chips** (GB205/GB206/GB207/GB20B): keep the representative 5090 entry in
   `chip_specs` [A] and classify `Unpinned` in the statics table. *Closing evidence:* per-chip
   pins (public specs or captures) per chip.
9. **UMDRIVERPRIVATE pci_dev_id** (F12): serves `0x2b85` for all non-Volta/Hopper/Ada families.
   *Closing evidence:* device-id-aware identity (see item 7).

## 6. Tests added (all `[V]` offline)

- `src/nvidia/src/rmapi/identity_statics.rs` — 4 tests: classification matrix (None/GB202/GB203/
  GB207/Ada/GB202+R580), GB202 unchanged regression guard, GB203 pinned values, unpinned
  conservative.
- `src/nvidia/src/segments.rs` — 3 tests: GB202/None unchanged across BAR1 sizes, GB203 16 GiB
  ceiling (binds only above 16 GiB), unpinned keeps BAR1-derived bound.
- `src/nvidia/src/rmapi/mod.rs` (`identity_statics_segment_tests`) — 1 test:
  `fill_segment_descriptor4` LOCAL size per identity (GB202 30 GiB cap unchanged, GB203 clamped
  to 16 GiB, unpinned unchanged).
- `src/nvidia/src/rmapi/controls.rs` (`identity_statics_tests`) — 4 tests: GB203 pinned specs,
  GB202/None 5090 entry unchanged (+ unpinned status quo), `handle_fb_info_v2` RAM_SIZE/BUS_WIDTH
  per identity, `handle_gpu_name` long/short per identity.
- `kernel-wddm/src/dxgk.rs` (`identity_statics_qai_tests`) — 1 test: live
  `dxgk_ddi_query_adapter_info` NodePerfData (type 24) + AdapterPerfData (type 25) serve the
  table values per identity (None/GB202/GB203/GB207), with the telemetry cache reset for
  deterministic static fallbacks.

**13 new tests** (12 in `nv-win-core`, 1 in `kernel-wddm`). Full gate
`tools\validate_all.ps1`: **6/6 PASS** (see §7).

## 7. Gate result

`powershell -NoProfile -ExecutionPolicy Bypass -File tools\validate_all.ps1` → **6/6 PASS**
("=== ALL 6/6 VALIDATION GATES PASSED ===", exit 0): fmt workspace, fmt kernel-wddm,
clippy `-D warnings`, cargo test workspace + miniport callbacks + 3 python oracle scripts,
.sys build + callback check, PE hygiene + gate self-tests.
Test counts at the gate commit: workspace **574 passed / 0 failed** (nv-win-core lib 331,
incl. the 12 new core tests), miniport callbacks **308 passed** (incl. the new QAI identity
test), present_caps 5, stage1_10e 8. No live/VM/hardware verification claimed.
