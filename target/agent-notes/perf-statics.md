# Register #10 statics audit + identity-aware fix (RTX 5070 Ti, GB203, chip 0x1b3, DEV_2C05)

- **Agent:** Mistral Vibe (offline session; user away gaming)
- **Base:** `main` @ `e0cb210` (HEAD; docs child of `b429000` F12 device-id identity)
- **Scope:** offline repo work only. **No host actions** (no reboot/bcdedit/signing/HVCI/driver
  load/GPU-PCI access/device opens). Not pushed (parent pushes). 100% pure Rust `#![no_std]`;
  clean-room; no proprietary bytes copied.
- **Evidence tags:** `[O]` observed stock behavior (live-verified RTX 5090/GB202 621.01),
  `[H]` bare-metal (quoted from repo records, not re-verified here), `[D]` disassembly/static
  analysis / repo+Linux-reference tables, `[E-pub]` NVIDIA public specification (external
  reference, never copied), `[A]` assumption/unknown — conservative, never guessed, `[V]`
  offline test/gate. Nothing here is newly `[H]`-verified; all verification is `[V]` offline.
- **Register item:** `target/agent-notes/rea-backlog.md` §6 #10 (clocks/telemetry statics),
  plus the residuals flagged in `identity-statics.md` §5 and `identity-deviceid.md` §5.
- **Mechanism reused (not invented):** the `(boot_id.chip_id, pci_device_id)`-keyed
  `identity_statics.rs` table landed in `9b99a27` and extended in `b429000`
  (`StaticIdentityClass::{Gb202, Gb203, Gb203_5080, Unpinned}`, device-id precedence,
  present-but-unpinned pair → `Unpinned`, device-id-`None` → chip-id keying, `None` identity →
  GB202 offline convention). This session EXTENDS that table with two new columns and routes
  the remaining CPU-side fallback tables through it.

## 0. Audit method

Every site below was read directly at HEAD `e0cb210` (file:line verified by grep/read this
session). Verdicts follow the mission rule: **fix only what is pinned** (repo docs, Linux
reference `C:\temp\nvdriver-linux` read-only, NVIDIA public specs as `[E-pub]`); **if the value
itself is unpinned, leave the current behavior and document the exact closing evidence**;
**never guess a clock, wattage, RPM, or temperature**. Public WDK struct layouts
(`DXGK_ADAPTER_PERFDATACAPS`, `DXGK_ADAPTER_PERFDATA`) were confirmed against Microsoft Learn
(public documentation, external reference only).

## 1. AUDIT — (a) CPU-side clock fallback tables (no-session RM-control path)

| # | Site @ `e0cb210` | Current value | Verdict |
|---|---|---|---|
| A1 | `src/nvidia/src/rmapi/controls.rs:878-896` `handle_clk_info` | keys on `specs.pci_device_id == 0x2b85` → `2_407_000/14_000_000` kHz [O]; else `1_530_000/877_000` (Volta figures) | Post-F12 GB203 boards (DEV_2C05/2C02) take the conservative else-branch — no GB202 figure served, but the pinned GB203 GPC boost [E-pub] is not served either → **FIX** (else-branch via identity table; `0x2b85` arm byte-identical; V/H/A families keep status quo via family guard) |
| A2 | `controls.rs:910-930` `handle_clk_get_info_v2` (`0x2080_9004`) | arch-family table; `_` catch-all → `2_407_000/14_001_000` kHz served to **all** non-V/H/A identities incl. GB203 | serves GB202 figures to GB203 (the pre-F9 `chip_specs` bug class) → **FIX** (`_` arm via identity table; V/H/A arms untouched) |
| A3 | `controls.rs:1430-1456` `0x2080_9064` (CLK_GET_PUBLIC_DOMAINS_INFO) | `_` → `2_407_000/14_001_000/1_950_000` kHz (gr/mem/vid) | same bug class → **FIX** (triple via table) |
| A4 | `controls.rs:1513-1535` `0x2080_2080` (PERF_GET_VIRTUAL_PSTATE_INFO) | `_` → boost `2_407_000` kHz | same bug class → **FIX** (gpc via table) |
| A5 | `controls.rs:948-956` `pmgr_synthetic_power_mw` | `0x2b85` → `(42_000, 575_000)` mW; else `(38_000, 300_000)` | already conservative post-F12 (GB203 gets the generic else, not the GB202 arm); wattage semantics (cap ≡ TGP) unpinned `[A]`; public TGP figures **conflict across sources** (RTX 5070 Ti: 300 W NVIDIA spec vs 350 W TBP in press) → **LEAVE** + document (§4) |
| A6 | `controls.rs:867-875` `handle_thermal_temp` | fixed `38` C baseline | no per-board pin; never guess a temperature → **LEAVE** + document |
| A7 | `src/nvidia/src/rmapi/mod.rs:1774-1786` UMDRIVERPRIVATE `+0xA8/+0xAC/+0xB0` clock cache | arch table; `_` → `2_407_000/14_001_000/1_950_000` kHz | same bug class (flagged `identity-deviceid.md` §5.4) → **FIX** (triple via table) |
| A8 | `mod.rs:1815-1821` UMDRIVERPRIVATE FB-cache `vram_kb` (`+0x11AB` table) | V/H/A arms; `_` → `capabilities::GB202_RAM_KIB` = `0x01fd_7c00` KiB | `GB202_RAM_KIB` is **stock-verified [O]** (32 GiB − 512 KiB, not nominal-derived), so the correct GB203 *served* value is **not offline-derivable** (stock subtracts an unpinned reservation; the nominal 16 GiB [E-pub] is already served on the `handle_fb_info_v2` path post-F9) → **LEAVE** + document closing evidence (§4) |
| A9 | `kernel-wddm/src/admin.rs:451-470` `0x2080_1002` CLK_GET_INFO user-pointer marshaling | fixed per-domain `14_000_000` (MCLK) / `2_407_000` (GPC/SYS) / `1_500_000` (other) kHz, **no identity keying** | serves the GB202 GPC figure to every board → **FIX** (GPC/SYS domains via table `gpc_khz`; MCLK class-gated: GB202 class keeps the path's status-quo `14_000_000` byte-identical, every other class serves `0` [A] — the table's `mem_khz` column cannot be used here because its GB202 row must stay `14_001_000` for the controls.rs catch-all paths' byte-identity; other domains status quo) |
| A10 | `mod.rs:1080-1100` `KMD_NVML_GET_TELEMETRY` escape | `temp_c 38` / `power_mw 42_000` / `fan_pct 30` fixed for all chips; `sm_clock_mhz`/`mem_clock_mhz`/`power_limit_mw`/`pcie_gen` already chip-id-keyed conservative (`0x1b2` ? GB202 : `1530/877/300000/gen3`) | already conservative for GB203 (under-claims); routing `mem_clock_mhz` through the table would change GB202 `14000` → `14001` (column conflict) and temp/power/fan have no pins → **LEAVE** + document (§4) |

## 2. AUDIT — (b)–(f) QueryAdapterInfo perf paths (`kernel-wddm/src/dxgk.rs`)

### (b) AdapterPerfDataCaps (`dxgk.rs:4131-4148`, type 26, `DXGK_ADAPTER_PERFDATACAPS` 0x1c B)

Field names confirmed against public WDK documentation (Microsoft Learn, `d3dkmdt.h`):

| Offset | Field | Value today | Source / verdict |
|---|---|---|---|
| +0x00 | `MaxMemoryBandwidth` (B/s) | `1_792_000_000_000` | = NVIDIA public spec 1792 GB/s (28 Gbps GDDR7 × 512-bit ÷ 8) [E-pub] — **pinnable per board** → **FIX** (new table column `max_mem_bandwidth_bps`; GB202 byte-identical; 5070 Ti 896 GB/s = 28 Gbps × 256 ÷ 8 [E-pub]; 5080 960 GB/s = 30 Gbps × 256 ÷ 8 [E-pub]; unpinned 0 [A]) |
| +0x08 | `MaxPCIEBandwidth` (B/s) | `64_000_000_000` | round-number synthetic [A] (PCIe 5.0 x16 theoretical ≈ 63.02 GB/s); all three pinned boards are PCIe 5.0 x16 [E-pub] so no per-board delta exists; exact figure unpinned → **LEAVE** + document |
| +0x10 | `MaxFanRPM` | `3200` | no pin in any allowed source (cooler/AIB-specific) → **LEAVE** + document |
| +0x14 | `TemperatureMax` | `900` (deci-°C = 90.0 C) | = GB202 TjMax [A per-chip; register #15 open — GB203 TjMax unpinned] → **LEAVE** + document |
| +0x18 | `TemperatureWarning` | `880` (88.0 C) | no pin → **LEAVE** + document |

### (c) AdapterPerfData `Power` (`dxgk.rs:4122`, +0x2c)

Value `73` fixed for all identities. Public WDK docs: unit = **0.1 %** (tenths of a
percentage; 1000 = 100 %). The normalization base (% of TGP) is unpinned [A]; a live
`power_mw` exists in the telemetry cache but converting it needs the unpinned base semantics
→ **LEAVE** + document (closing evidence: stock QAI type-25 capture + stock REA of the base).

### (d) AdapterPerfData `FanRPM` (`dxgk.rs:4121`, +0x28)

Value `0` fixed. No live fan source exists (`live_telemetry.rs` `VALID_*` mask has no fan
bit; no RM fan-control query is wired). `0` is already the serve-less conservative value →
**LEAVE** + document (closing evidence: stock QAI capture + an RM fan-control capture to add
a live source).

### (e) GpuVersion (`dxgk.rs:4151-4168`)

`BiosVersion = "98.02.2E.00.01"` (GB202 VBIOS string) and `GpuArchitecture = "Blackwell
(GB202)"` served to all identities. The arch string is wrong on GB203, but composing
"Blackwell (GB203)" from the [O] GB202 format + the [D] chip name would invent an unverified
served string (what stock serves on GB203 is unknown without a capture) — the previous
session's F5 verdict stands → **LEAVE** + document (closing evidence: stock QAI GpuVersion
capture on the 5070 Ti).

### (f) MaxFrequency static fallbacks (`dxgk.rs:4049-4077` NodePerfData type 24, `4085-4129` AdapterPerfData type 25)

**VERIFIED — no change needed.** Both paths serve from
`nv_win_core::rmapi::identity_statics_for(ctx.adapter.identity)` (landed `9b99a27`, extended
`b429000`): `Frequency` fallback, `MaxFrequency`, `MaxFrequencyOC` ← `statics.max_gpc_hz`;
`MemoryFrequency` fallback, `MaxMemoryFrequency`, `MaxMemoryFrequencyOC` ← `statics.max_mem_hz`.
Repo-wide grep at HEAD: `2_407_000_000` / `2407000000` exists **only** in
`src/nvidia/src/rmapi/identity_statics.rs` (the table row itself) and in test assertions —
**no hardcoded value remains on any serving path**. Regression-guarded by the existing
`perf_data_statics_follow_the_probed_identity` test.

## 3. AUDIT — (g) other flagged-but-unfixed statics

| # | Site | Value today | Verdict |
|---|---|---|---|
| G1 | UMDRIVERPRIVATE `+0x34` / `handle_bus_pci_info` subsystem dword (`identity-deviceid.md` §5.3) | hardcoded GB202 `[O]` subsys dword `0x1761_19da` | probed `pci_subsystem_id` is threaded but the 32-bit packed subsys format needs a per-board stock capture before serving probed values → **LEAVE** + document |
| G2 | GB203 TjMax (`live_telemetry.rs:72`, `gsp_session.rs:2098`; register #15) | GB202 90 C `[A per-chip]` | unpinned in every allowed source (re-swept) → **LEAVE** + document |
| G3 | Node topology (`dxgk.rs` PhysicalAdapterCaps nodes; register #7) | `SCHEDULER_NODES` | out of #10 scope → **LEAVE** (register #7) |
| G4 | Reservation inventory / 30 GiB cap (`segments.rs`; register #9) | `min(BAR1, 30 GiB)` + per-board FB ceiling | out of #10 scope → **LEAVE** (register #9) |
| G5 | Device-id-`None` other-Blackwell2 chips keep the representative 5090 `chip_specs` entry (`identity-statics.md` §5.8) | status quo [A] | offline/tests convention only (live identities always carry a probed device id) → **LEAVE** + document |
| G6 | **New observation this sweep:** `admin.rs:446-448` serves hardcoded `"NVIDIA GeForce RTX 5090\0"` as the GPU name for pointer-bearing `0x0000_0202` (NV0000_CTRL_CMD_GPU_GET_ID_INFO) to all boards | fixed 5090 name | name pins exist in `chip_specs` (private to nv-win-core); wiring needs the board-name table exposed across the nv-win-core/kernel-wddm crate boundary — not a clock/wattage/RPM/temperature value and not in either prior audit's flagged list → **LEAVE** + document as adjacent observation |
| G7 | **New comment correction:** `identity_statics.rs` GB203_5080 `max_mem_hz` comment claims "the 5080 also uses 28 Gbps GDDR7 [E-pub]" | comment only | public specs (two independent sources this session): desktop RTX 5080 = **30 Gbps** class (960 GB/s), 5070 Ti = 28 Gbps (896 GB/s), 5090 = 28 Gbps (1792 GB/s). The carried-forward 14 GHz for the 5080 is therefore a conservative **under-claim**, not a same-technology carry-over → **comment corrected**, no value change |

## 4. Fixes implemented (all `[V]`-verified offline; see §6 for tests)

### 4.1 `src/nvidia/src/rmapi/identity_statics.rs` — table extended (same mechanism, new columns)

New columns on `IdentityStatics`:

- `clk_fallback_khz: ClkFallbackKhz { gpc_khz, mem_khz, vid_khz }` — the CPU-side no-session
  RM-control clock fallback (kHz) consumed by A1–A4, A7, A9.
- `max_mem_bandwidth_bps: u64` — `DXGK_ADAPTER_PERFDATACAPS.MaxMemoryBandwidth` (B/s)
  consumed by (b).

| Class | `gpc_khz` | `mem_khz` | `vid_khz` | `max_mem_bandwidth_bps` |
|---|---|---|---|---|
| Gb202 | `2_407_000` [O] | `14_001_000` [A status-quo RM-path synthetic, perf-plan.md] | `1_950_000` [A status-quo] | `1_792_000_000_000` [E-pub] |
| Gb203 (5070 Ti) | `2_450_000` [E-pub] | `0` [A — no GB203 MCLK pin in any allowed source; serve-less] | `0` [A — no VID-clock pin] | `896_000_000_000` [E-pub] |
| Gb203_5080 | `2_620_000` [E-pub] | `0` [A] | `0` [A] | `960_000_000_000` [E-pub] |
| Unpinned | `0` [A] | `0` [A] | `0` [A] | `0` [A] |

Key decisions (rea-first, nothing guessed):

- **GB202 rows are byte-identical to the status quo on every rewired path** (regression
  guards): the catch-all paths (A2/A3/A4/A7) keep `2_407_000/14_001_000(/1_950_000)`; A1's
  `0x2b85` arm and A9's MCLK keep their own status-quo `14_000_000` (see A9 note — the two
  status-quo MCLK synthetics, `14_000_000` vs `14_001_000`, are a pre-existing cross-path
  inconsistency this session preserves rather than silently unifies; resolving it needs a
  stock capture, §5).
- **GB203 MCLK/VID serve `0`** (serve-less [A], the repo's established conservative pattern —
  same as the `Unpinned` class and `paging_caps_info`): no MHz pin exists in the repo, the
  Linux reference, or NVIDIA public specs (public specs state transfer rates, not MHz
  clocks). This session does NOT extend the QAI `max_mem_hz` 14 GHz `[A-provisional]`
  carry-over (last session's explicit QAI-cap decision, out of this session's scope) to
  current-clock fallbacks. Cross-path note: QAI still serves GB203 `MaxMemoryFrequency`
  14 GHz [A-provisional] while RM-control current-clock fallbacks serve 0 — coherent
  (cap vs unknown-current) and documented as an open item (§5).
- **Bandwidth pins cross-validated:** published bandwidth = transfer rate × bus width ÷ 8
  holds for all three boards (5090: 28×512/8 = 1792; 5070 Ti: 28×256/8 = 896; 5080:
  30×256/8 = 960 GB/s), and the GB202 row matches the previous hardcoded value exactly.
- **GB203_5080 `max_mem_hz` comment corrected** (G7): 30 Gbps class → the carried-forward
  14 GHz is a conservative under-claim [A-provisional]; value unchanged.

### 4.2 `src/nvidia/src/rmapi/controls.rs`

- `handle_clk_info` now takes `identity: Option<ProbedIdentity>`; the `0x2b85` arm is
  untouched [O]; the else-branch keeps V/H/A families at their status-quo
  `(1_530_000, 877_000)` [A] via a family guard and routes everything else through
  `identity_statics_for(identity).clk_fallback_khz` (GB203 boards → pinned GPC + 0 MCLK;
  present-but-unpinned pairs and other unpinned classes → `0/0` [A]).
- `handle_clk_get_info_v2`, `0x2080_9064`, `0x2080_2080`: V/H/A arms untouched; the `_`
  catch-all now serves from the table (None/GB202 byte-identical; GB203 per-board pinned
  GPC; unpinned classes → 0 [A]).
- `pmgr_synthetic_power_mw`, `handle_thermal_temp`: untouched (A5/A6).

### 4.3 `src/nvidia/src/rmapi/mod.rs`

- UMDRIVERPRIVATE `+0xA8/+0xAC/+0xB0` clock cache (A7): V/H/A arms untouched; `_` catch-all
  serves the table triple.
- FB-cache `vram_kb` (A8) and `KMD_NVML_GET_TELEMETRY` (A10): untouched (documented §5).

### 4.4 `kernel-wddm/src/admin.rs`

- `0x2080_1002` marshaling (A9): identity extracted from `ctx_ptr` (same pattern as the
  existing `0x2080_1201` marshaling at admin.rs:268); GPC/SYS domains serve
  `identity_statics_for(identity).clk_fallback_khz.gpc_khz` (None/GB202 → `2_407_000`
  byte-identical; GB203 → pinned; unpinned → 0 [A]); MCLK domains serve the status-quo
  `14_000_000` only for the GB202 class, else `0` [A]; other domains keep `1_500_000`
  status quo [A].

### 4.5 `kernel-wddm/src/dxgk.rs`

- AdapterPerfDataCaps (b): `+0x00 MaxMemoryBandwidth` now serves
  `identity_statics_for(ctx.adapter.identity).max_mem_bandwidth_bps` (GB202/None
  byte-identical `1_792_000_000_000`; GB203 boards per-board [E-pub]; unpinned 0 [A]).
  `+0x08/+0x10/+0x14/+0x18` keep their status-quo values for all identities with updated
  comments documenting the audit verdicts (unpinned → leave + closing evidence).
- NodePerfData/AdapterPerfData (f): verified already table-driven; untouched.
- Power (+0x2c = 73), FanRPM (+0x28 = 0), GpuVersion strings (e): untouched (documented §5).

### 4.6 Hygiene fix (secondary item) — `tests/miniport/gsp.rs:972`

See §7.

## 5. Residual open items (unpinned — NOT guessed; exact closing evidence)

1. **GB203 MCLK (MHz) and VID clock** (A1–A4, A7, A9; also QAI `max_mem_hz` [A-provisional]
   from last session): no pin in repo / Linux reference / NVIDIA public specs. RM-control
   fallbacks now serve 0 [A]; QAI caps still carry 14 GHz [A-provisional]. *Closing
   evidence:* stock `CLK_GET_INFO_V2` / `0x2080_9064` / AdapterPerfData captures on the
   5070 Ti, or an NVIDIA public MCLK (MHz) specification; then flip the table constants.
2. **Pre-existing cross-path MCLK synthetic split** (`14_000_000` on A1-arm/A9/A10 vs
   `14_001_000` on A2/A3/A7; QAI serves `14_000_000_000` Hz [O]): preserved byte-identical
   this session. *Closing evidence:* stock capture per path to pick the true served value,
   then unify the table columns.
3. **AdapterPerfDataCaps +0x08/+0x10/+0x14/+0x18** (MaxPCIEBandwidth 64e9, MaxFanRPM 3200,
   TemperatureMax 900, TemperatureWarning 880): no pins. *Closing evidence:* stock QAI
   type-26 captures per board.
4. **AdapterPerfData Power unit base** (+0x2c = 73, 0.1 % units): % base semantics unpinned.
   *Closing evidence:* stock QAI type-25 capture + stock REA of the normalization base.
5. **FanRPM live source** (+0x28 = 0): no live fan telemetry exists. *Closing evidence:*
   stock QAI capture + RM fan-control capture to wire a live source.
6. **GpuVersion strings** (e): GB202 VBIOS/arch strings served to all boards. *Closing
   evidence:* stock QAI GpuVersion capture on the 5070 Ti.
7. **PMGR power arms** (A5): synthetic [A]; public TGP figures conflict across sources
   (5070 Ti 300 W vs 350 W TBP) and the cap≡TGP semantic mapping is unpinned. *Closing
   evidence:* stock `0x2080_a613`/`0x2080_a61f` captures per board.
8. **NVML escape statics** (A10): temp 38 C / power 42_000 mW / fan 30 % fixed; clocks
   chip-keyed conservative. *Closing evidence:* stock `KMD_NVML_GET_TELEMETRY` captures per
   board (and resolution of item 2 for the mem column).
9. **UMDRIVERPRIVATE FB-cache vram_kb** (A8): serves stock-verified GB202 `0x01fd_7c00` KiB
   to all non-V/H/A identities. *Closing evidence:* stock UMDRIVERPRIVATE `+0x11AB` FB-cache
   capture on the 5070 Ti (the served value is nominal-minus-reservation; not derivable).
10. **Subsystem-ID serving** (G1), **GB203 TjMax** (G2, register #15), **node topology**
    (G3, register #7), **reservation inventory** (G4, register #9), **device-None
    representative entry** (G5), **admin GPU-name string** (G6): unchanged; closing evidence
    as listed in §3.
11. **V/H/A arch-family arms** on the rewired paths: kept at status quo [A] (out of #10's
    named scope; no per-board pins exist for them either).

## 6. Tests (all `[V]` offline; 8 new + 1 extended)

- `src/nvidia/src/rmapi/identity_statics.rs` — 2 new: `clk_fallback_rows_are_per_board`
  (GB202/None/5090 byte-identical `2_407_000/14_001_000/1_950_000`; 5070 Ti
  `2_450_000/0/0`; 5080 `2_620_000/0/0`; device-None GB203 chip-keyed; unpinned and
  present-but-unpinned `0/0/0`), `bandwidth_rows_are_per_board` (1792/896/960 GB/s
  [E-pub]; unpinned 0 [A]; None convention).
- `src/nvidia/src/rmapi/controls.rs` — 3 new (`perf_statics_clk_tests`):
  `clk_get_info_v2_serves_the_per_board_row`, `public_domains_info_serves_the_per_board_row`,
  `virtual_pstate_info_serves_the_per_board_boost` — each covers None/GB202/5090
  byte-identical [O], 5070 Ti/5080 pinned GPC [E-pub] + serve-less 0 MCLK [A],
  device-None GB203 chip-keyed, unpinned pair + unpinned chip 0 [A]. 1 extended: the
  F12 `handle_clk_info` test now asserts the per-board else-branch (unpinned pair →
  `0/0` [A] was `1_530_000/877_000`; 5070 Ti/5080 → pinned GPC + 0 MCLK; None →
  byte-identical 5090 arm).
- `src/nvidia/src/rmapi/mod.rs` — 1 new:
  `umdriverprivate_clock_cache_serves_the_per_board_row` (+0xA8/+0xAC/+0xB0 per identity
  through the real `fill_umdriver_private` path).
- `kernel-wddm/src/dxgk.rs` — 1 new (`identity_statics_qai_tests`):
  `perf_data_caps_bandwidth_follows_the_probed_identity` — 8 identity cases through the
  real `dxgk_ddi_query_adapter_info` type-26 path (None/GB202/5090 → 1792 GB/s
  byte-identical; 5070 Ti → 896; 5080 → 960; unpinned chip + unpinned device → 0 [A]),
  plus regression guards asserting the four unpinned status-quo caps fields
  (64e9/3200/900/880) are unchanged for every identity.
- Hygiene: `tests/miniport/gsp.rs` fixture fix (§7) — no new test; the previously failing
  `gsp_session::tests::gr_construction_orders_member_tokens` now passes in every profile.

Test counts at the gate commit: workspace **589 passed / 0 failed** (nv-win-core lib 346,
was 340 at `b429000`; +6 new core tests), miniport callbacks **309 passed** (was 308; +1
new QAI test), bug2472 16, present_caps 5, stage1_10e 8. Direct dev-profile
`cargo test` in `kernel-wddm/`: **309/309 pass with `RUST_MIN_STACK=33554432`** (see §7
for the pre-existing default-stack overflow). No live/VM/hardware verification claimed.

## 7. Hygiene finding — `gsp_session::tests::gr_construction_orders_member_tokens`

**Root cause (verified by direct reproduction at base `e0cb210` and after the fix):**

1. **Why the gate passes while direct dev-profile `cargo test` fails — it is a
   profile/workspace-configuration difference, not a code difference.** `kernel-wddm` is
   **excluded from the root workspace** (root `Cargo.toml`: `exclude = ["kernel-wddm",
   "tools/live_wire_probe"]`), so gate step 4's `cargo test --workspace` never runs
   kernel-wddm's own `#[cfg(test)]` tests. The gate exercises that code through
   `tests/miniport/Cargo.toml` — **its own workspace root** (`[workspace]` table, no
   `[profile]` section) with `[[test]] callbacks path = "../../kernel-wddm/src/lib.rs"` —
   run with `--release`. Cargo release defaults there are **overflow-checks OFF** and
   opt-level 3 (inlining). The `[profile.release] overflow-checks = true` in
   `kernel-wddm/Cargo.toml` applies only when kernel-wddm is the workspace root (direct
   builds, e.g. `tools/build_sys.ps1`), NOT when the same sources are built from the
   miniport workspace. A direct `cargo test` in `kernel-wddm/` uses the **dev profile**
   (overflow-checks ON, no inlining) — the only configuration that saw the failure.
2. **The failure itself:** `gr_token_failure` (tests/miniport/gsp.rs) builds fixture
   packets; for every parent==0 packet it eagerly computed
   `let t = (0x4000_0000 | (object - g)).to_le_bytes();` (gsp.rs:972) although `t` is read
   **only** by the `TOKEN` match arm. The PROMOTE packets carry `object = 999` while `g`
   (`HwExecManager::next_rm_handle`, hw_exec.rs:697) starts at `0x7700_0001`, so
   `999 - 0x7700_0001` **underflows** → dev-profile panic "attempt to subtract with
   overflow". In the gate's release build the subtraction wrapped silently and the
   garbage value was never used (PROMOTE encodes `&[0; 0x230]`), so the test passed.
   TOKEN packets (`object` = g+1/g+7/g+9) and ENABLE (`object` = g) never underflow.
3. **Fix (test-fixture only, byte-identical wire behavior in every profile):** compute
   `t` lazily inside the `TOKEN` arm via deferred initialization (`let t;` …
   `TOKEN => { t = …; &t[..] }`). PROMOTE/ENABLE never compute it; TOKEN computes the
   identical value as before. Verified: the test passes in dev profile, and the gate's
   release miniport run is unchanged (309 passed).
4. **Second pre-existing dev-profile-only failure found during the sweep (NOT fixed, out
   of scope):** `hw_exec::p6_doorbell_batch_tests::flush_doorbell_rings_only_when_pending_with_token`
   **stack-overflows the default 2 MiB test-thread stack in dev profile** (unoptimized
   deep recursion; exit 0xc00000fd). Reproduced on the base commit with all session
   changes stashed — pre-existing and unrelated to register #10. It passes in the gate's
   release configuration (inlining) and in dev with `RUST_MIN_STACK=33554432`, under
   which the **full dev suite is 309/309 green**. Recommended follow-up (not done here):
   raise the test-thread stack for direct dev runs or move the deep fixture recursion
   out of the test thread; do not change gate configuration for it.

## 8. Gate result

`powershell -NoProfile -ExecutionPolicy Bypass -File tools\validate_all.ps1` → **6/6 PASS**
("=== ALL 6/6 VALIDATION GATES PASSED ===", exit 0): fmt workspace, fmt kernel-wddm,
clippy `-D warnings`, cargo test workspace (589 passed) + compare_paging + miniport
callbacks release (309 passed) + bug2472/present_caps/stage1_10e + 3 python oracle
scripts, .sys build (385,024 bytes) + 101-callback check, PE hygiene (machine 0x8664,
subsystem 1 (NATIVE), largest stack 968 ≤ 1024, 0 SIMD, ntoskrnl/HAL imports only,
DYNAMIC_BASE/HIGH_ENTROPY_VA/NX/FORCE_INTEGRITY) + 7 gate self-tests. No live/VM/hardware
verification claimed; no host action taken.
