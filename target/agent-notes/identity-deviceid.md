# F12: PCI device ID threaded through ProbedIdentity — GB203 board variants served correctly

- **Agent:** Mistral Vibe (offline session; user away gaming)
- **Base:** `main` @ `f0c8167` (HEAD; docs child of `9b99a27` identity-statics)
- **Scope:** offline repo work only. **No host actions** (no reboot/bcdedit/signing/HVCI/driver
  load/GPU-PCI access/device opens). Not pushed (parent pushes). 100% pure Rust `#![no_std]`;
  clean-room; no proprietary bytes copied.
- **Evidence tags:** `[O]` observed stock behavior (live-verified RTX 5090/GB202 621.01),
  `[H]` bare-metal (quoted from repo records, not re-verified here), `[D]` disassembly/static
  analysis / repo+Linux-reference tables, `[E-pub]` NVIDIA public specification (external
  reference, never copied), `[A]` assumption/unknown — conservative, never guessed, `[V]`
  offline test/gate. Nothing here is newly `[H]`-verified; all verification is `[V]` offline.
- **Closes:** `target/agent-notes/identity-statics.md` §3.2 F12 + §5 items 7 and 9
  (UMDRIVERPRIVATE `pci_dev_id`; GB203 board-variant keying).

## 1. Device-id availability at identity-construction time — ANSWER: YES

The PCI device ID (and subsystem ID) **is available at the exact point `ProbedIdentity` is
constructed** — no layer hack needed:

1. `DxgkDdiStartDevice` (`kernel-wddm/src/dxgk.rs`) captures the full 256-byte PCI config-space
   header from the PDO into `ctx.pci_snapshot.config` (`ctx.pci_snapshot.capture(
   ctx.physical_device_object)`, dxgk.rs ~2393) **before** the identity probe.
2. `GpuAdapter::start_with_pci` (`src/nvidia/src/gpu.rs`) is called at dxgk.rs:2472 with
   `Some(&ctx.pci_snapshot.config)` and already extracted the device ID via
   `PciIdentity::from_header` (config offset 0x02; subsystem ID register at 0x2E) for PCI
   admission (`hardware::admit_pci_device`) — storing it in `GpuAdapter.pci_device_id` but
   **not** in `ProbedIdentity` (the F12 gap).
3. The live GSP-init path already consumes the same snapshot's real IDs (`boot_board`
   dxgk.rs:2261 → `gsp_session.rs:1407` `pci_vendor_device_id`/`pci_sub_id` from
   `dword(0)`/`dword(0x2c)`), confirming availability and correctness of the source.

**Change:** `ProbedIdentity` gains `pci_device_id: Option<u16>` and
`pci_subsystem_id: Option<u16>` (gpu.rs), set in `start_with_pci` from the header **only for
admitted NVIDIA devices** (vendor `0x10DE`, device != 0, `admit_pci_device` passes) — pinned
IDs only, never guessed. `None` when no header was available (offline `start_with_bars_mmio`
and all tests) — the same unknown convention as a `None` identity itself. The fields were
deliberately **not** added to `BootId`: `BootId` is the bit-exact decode of `PMC_BOOT_0`/
`PMC_BOOT_42`; the PCI device ID is not part of those registers. All 49 construction sites
(repo-wide) updated; offline/test sites default to `None`.

## 2. Pinned (chip_id, device_id) table — sources and tags

| (chip, device) | Board | Device-id pin source | Tag |
|---|---|---|---|
| (0x1b2, 0x2B85) | RTX 5090 (GB202) | repo INF `packaging/inf/nvdriver_wddm.inf:29`; `src/nvidia/src/hardware.rs` PRODUCTS; live-verified [O] | [O]/[D] |
| (0x1b3, 0x2C05) | RTX 5070 Ti (GB203, host card SUBSYS_F33310B0) | repo INF :37; `hardware.rs` PRODUCTS; Linux ref `device_name_vectors.rs:961`; chip link: Linux ref `chip_arch.rs` ("GB203 RTX 5070 Ti `0x1b30_00a1`") + `target/agent-notes/gb203-firmware.md` | [D] |
| (0x1b3, 0x2C02) | RTX 5080 (GB203) | repo INF :31; `hardware.rs` PRODUCTS; Linux ref `device_name_vectors.rs:960`; chip link: Linux ref `display_outputs.rs` ("MSI GeForce RTX 5080 (GB203, `10de:2c02`, subsystem `1462:5310`)") | [D] |

Board spec pins used for the new RTX 5080 entry (all `[E-pub]` NVIDIA public spec,
nvidia.com RTX 5080 specifications, verified via web search this session): 16 GB GDDR7,
256-bit, 10,752 CUDA cores → 84 SMs (÷128 FP32/SM, same derivation as the 5070 Ti entry),
reference boost 2.62 GHz (AIB partner cards advertise 2617 MHz — partner variance, not the
reference pin), CC 12.0, PCIe 5.0 x16. `max_threads_per_sm` 1536 stays `[A]` Blackwell-family
carry-over (no GB203-specific pin). No other (chip, device) pair is pinned — everything else
stays conservative `[A]` (see §4).

**GB203 MCLK / TjMax (mission item 4):** re-swept the Linux reference (`C:\temp\nvdriver-linux`,
read-only) for GB203/5070/5080 MCLK and TjMax pins — **none exist** (device-name tables and
VBIOS DCB/GPIO fixtures only; no per-chip clock/thermal spec tables). Repo sources: none.
Both remain **open** (unchanged behavior): MCLK carries the GB202 [O] 14 GHz forward
`[A-provisional]` (identity_statics.rs table comments), TjMax serves the GB202 90 °C
`[A per-chip]`. Closing evidence unchanged: stock `0x2080_852b` / AdapterPerfData captures on
the 5070 Ti, or NVIDIA public MHz/thermal specs.

## 3. Serving paths fixed (all keyed on (chip_id, device_id), device id precedence)

1. **`ProbedIdentity`** (`src/nvidia/src/gpu.rs`) — new `pci_device_id`/`pci_subsystem_id`
   fields threaded from the PDO header at probe time (§1).
2. **UMDRIVERPRIVATE device-id field** (`src/nvidia/src/rmapi/mod.rs`
   `fill_umdriver_private_with_inventory`, was F12): serves the **probed** device id when
   present (a fact, never a guess) at `UMDRIVERPRIVATE_OFF_PCI_DEV_ID` (+0x30), the compact
   reply +0x34, and `VEN_DEV` (+0x3C) — previously the arch-family catch-all `_ => 0x2b85`
   served the RTX 5090's DEV_2B85 to every GB203 board. Device-id-less identities keep the
   arch-family representative table (offline convention, unchanged); `None` identity
   unchanged.
3. **`chip_specs`** (`src/nvidia/src/rmapi/controls.rs`) — Blackwell2 arm re-keyed on
   (chip_id, device_id): pinned pairs → `gb202_5090_specs()` / `gb203_5070ti_specs()` /
   **`gb203_5080_specs()` (new)**; present-but-unpinned pair → conservative generic entry
   (probed device id served as fact; generic `NVIDIA GPU`/`UNKNOWN` names; serve-less 0
   capacity fields `[A]`; Blackwell-family carry-over only for derivation-sanity fields);
   device-id-less → chip-id keying unchanged. This flows automatically into
   `handle_gpu_name`, `handle_fb_info_v2` (RAM_SIZE/BUS_WIDTH), `handle_bus_pci_info`
   (ven_dev/pciExtDeviceId), `handle_bus_pci_bar_info` (BAR1), `fill_gr_info_entries`
   (SM/GPC/TPC counts), and the `== 0x2b85`-keyed consumers (`handle_clk_info`,
   `pmgr_synthetic_power_mw`, BAR0 size) which take their conservative else-branches on any
   non-5090 probed id.
4. **`identity_statics.rs`** — `StaticIdentityClass` gains `Gb203_5080`;
   `static_identity_class` keyed on (chip_id, device_id) with device-id precedence: pinned
   pairs classify as their board; **present-but-unpinned pair → `Unpinned`** (0 clocks, no
   FB ceiling `[A]`); device-id-`None` → chip-id keying unchanged. New table entry:
   RTX 5080 = 2.62 GHz `[E-pub]` / 14 GHz `[A-provisional]` / 16 GiB `[E-pub]`. Flows into
   QAI NodePerfData/AdapterPerfData (`dxgk.rs`) and `segments::local_bytes_for` FB ceiling.
5. **Regression guards:** GB202 (0x1b2 + DEV_2B85, device-None, and `None` identity) serving
   is byte-identical `[O]` — pinned by tests in every touched path.

## 4. Known behavior changes for unpinned boards (conservative direction, `[A]`)

- A **present but unpinned** (chip, device) pair — e.g. RTX 5090 D (DEV_2B87, chip 0x1b2) or
  RTX PRO 6000 (DEV_2BB1) — no longer receives a pinned board's name/clocks/FB ceiling: it
  gets the generic chip_specs entry (probed device id served as fact) and the `Unpinned`
  statics class (0 clock maxima, BAR1-bounded FB). Previously it received chip-keyed values
  (5090 entry / GB202 clocks). This is the mission's "unknown device ids stay conservative"
  rule; the served device id itself becomes *more* correct (probed fact instead of 0x2B85).
  Side effect: the UMDRIVERPRIVATE `single_gb202` tuple check `(0x1b0, 2, 0x2b85)` no longer
  matches such boards, so they lose the GB202-only private-caps table (serve-less direction).
  *Closing evidence:* per-board pins (public specs or stock captures) added to the tables.
- Live reachability today is unchanged: the PgGate (`dxgk.rs` ~2681) still fails StartDevice
  for every non-GB202/R620 identity, so these paths are offline-RM-server correctness hygiene
  plus preparation for a verified non-GB202 flush producer.

## 5. Residual open items (unpinned — NOT guessed)

1. **GB203 MCLK** (independent MHz pin) and **GB203 TjMax** — no pin in any allowed source
   (re-swept this session, §2). Current carry-over behavior unchanged.
2. **Other GB203/GB202 board variants** (5090 D DEV_2B87, RTX PRO 6000 DEV_2BB1, GB205/6/7/
   GB20B boards): unpinned pairs stay conservative (§4). *Closing evidence:* per-board pins.
3. **Subsystem-ID serving**: `pci_subsystem_id` is threaded into `ProbedIdentity` but no
   serving path consumes it yet — UMDRIVERPRIVATE `+0x34` and `handle_bus_pci_info` still
   serve the hardcoded GB202 `[O]` subsys dword `0x1761_19da` (32-bit packed
   subsys_vendor|subsys_id format needs a stock capture per board before serving probed
   values). *Closing evidence:* stock UMDRIVERPRIVATE/BUS_GET_PCI_INFO captures on the 5070 Ti.
4. **CPU-side arch-family fallback tables** (identity-statics.md §5 item 3: `handle_clk_get_info_v2`,
   `0x2080_9064`, `0x2080_2080`, `admin.rs:451`, and the UMDRIVERPRIVATE `+0xA8` clock /
   FB-cache `vram_kb` arch tables in `rmapi/mod.rs`) still key on arch_family, not
   (chip, device). Out of F12's named scope (they serve no device id); route them through
   the identity tables when their pins exist.
5. **Other Blackwell2 chips with device-id-`None`** (offline convention) keep the
   representative 5090 chip_specs entry `[A]` (identity-statics.md §5 item 8).

## 6. Tests added (all `[V]` offline; 9 new + 1 extended)

- `src/nvidia/src/gpu.rs` — `probe_threads_pci_device_and_subsystem_id_into_identity`:
  header → identity threading (5070 Ti DEV_2C05, 5080 DEV_2C02 same chip, no-header → None,
  non-NVIDIA vendor → None).
- `src/nvidia/src/rmapi/identity_statics.rs` — 3 new: device-id precedence over chip id;
  present-but-unpinned → conservative; RTX 5080 pinned values (2.62 GHz/16 GiB) + distinct
  from 5070 Ti. Existing classification/GB202-guard/GB203/unpinned tests updated for the new
  keying (device-None behavior unchanged).
- `src/nvidia/src/rmapi/controls.rs` — 3 new: device precedence (5070 Ti vs 5080 vs 5090
  entries); present-unpinned → generic conservative entry (incl. 5090 D case) + device-None
  chip-keyed unchanged; device-keyed serving paths (gpu_name/fb_info_v2/bus_pci_info per
  board, 5070 Ti name/16 GB/DEV_2C05 everywhere, unknown id → conservative clk else-branch,
  5090 [O] clocks unchanged).
- `src/nvidia/src/rmapi/mod.rs` — `umdriverprivate_serves_the_probed_pci_device_id`:
  DEV_2C05/DEV_2C02/DEV_2B85 served at +0x30/+0x3C (+ compact +0x34); unknown probed id
  served as fact; device-None → arch table unchanged; None identity unchanged.
- `src/nvidia/src/segments.rs` — `device_keyed_ceiling_follows_the_board_variant`: 16 GiB
  ceiling for both GB203 boards, GB202 unchanged, present-unpinned → BAR1-derived bound.
- `kernel-wddm/src/dxgk.rs` — `perf_data_statics_follow_the_probed_identity` extended in
  place with 4 device-keyed QAI cases (5090/5070 Ti/5080/unknown-device) through the real
  `dxgk_ddi_query_adapter_info` NodePerfData (type 24) + AdapterPerfData (type 25) path.

## 7. Gate result

`powershell -NoProfile -ExecutionPolicy Bypass -File tools\validate_all.ps1` → **6/6 PASS**
("=== ALL 6/6 VALIDATION GATES PASSED ===", exit 0): fmt workspace, fmt kernel-wddm, clippy
`-D warnings`, cargo test workspace + compare_paging + miniport callbacks + 3 python oracle
scripts, .sys build + callback check, PE hygiene + gate self-tests (machine 0x8664,
subsystem 1, largest stack 968 ≤ 1024, 0 SIMD, ntoskrnl/HAL imports only).

Test counts at the gate commit: workspace **583 passed / 0 failed** (nv-win-core lib 340,
incl. the 9 new core tests; was 574 at `9b99a27`), miniport callbacks **308 passed**
(QAI test extended in place), bug2472 16, present_caps 5, stage1_10e 8. Pre-existing,
unrelated failure noted: `gsp_session::tests::gr_construction_orders_member_tokens` fails
under direct `cargo test --all-targets` in `kernel-wddm/` (dev profile) on the base commit
too — it is not part of the gate's miniport configuration and is untouched by this change.
No live/VM/hardware verification claimed.
