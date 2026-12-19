# Gaming-Performance-Roadmap für Mistral Vibe (`nvdriver-windows`)

> **Ziel:** Maximale reale Gaming-Performance (Avg FPS, **1%-Low**, Frame-Pacing & Latenz) im puren `#![no_std]` Rust-WDDM-Treiber (`nvdriver_wddm.sys`) — ohne Qualitätsverlust, ohne C/C++, und streng nach [AGENTS.md](AGENTS.md) (REA-first, `tools\validate_all.ps1` 6/6, ein Faktor pro Experiment).

---

## 1. Aktuelle Ausgangslage (Stand: `2026-12-18`)

Gemessen auf RTX 5090 (`GB202`), Windows 11 x64 (VFIO), 1920×1080 (MTT) bzw. 1280×800 (VirtIO historisch) — Quelle: [perf/scoreboard.md](perf/scoreboard.md) & [perf/optimization_status.md](perf/optimization_status.md):

| Benchmark | Stock `621.01` (Median) | `nvdriver_wddm.sys` (Median) | Verhältnis | Hauptverdacht |
|---|---:|---:|---:|---|
| **Cyberpunk 2077 2.51 High** (1080p MTT) | `70.50 FPS` (1%-Low `57.94`) | `20.45 FPS` (1%-Low `9.47`, Build `2471`) | **0.290×** | ~3.4× Lücke: Clocks/Power, TLB/L2-Flush, Poller/IRQ, Node-Topologie, ZCull/Kompression |
| **Togges D3D12 Tutorial** (1080p MTT) | `791.11 FPS` (1%-Low `580.79`) | `60.12 FPS` (1%-Low `46.47`, Build `2471`) | **0.076×** | Extremes ~60-FPS-Plateau trotz `SyncInterval=0` (`Present` nur `0.24 ms`!) |
| **Untitled Goose Game** (800p VirtIO, hist.) | `31.85 FPS` | `62.83 FPS` (1%-Low `36.98`, nach Exp 2+3) | **1.97×** | DWM-Cap ~62 Hz nach `Cached`-Segment-Fix |
| **Unigine Heaven 4.0** (800p VirtIO, hist.) | — | `8.12 FPS` (1%-Low `7.38`) | — | GPU-/Submit-/Clock-Limitiert |
| **3DMark Solar Bay** (Vulkan RT, hist.) | `8.18–9.0 FPS` | `155–160 FPS` (nach `NVGL` VRAM-Fix) | **~18×** | Cross-Adapter Swapchain-Present offen |

> **Wichtiger Blocker zuerst:** Auf dem RTX-5070-Ti-Host (`GB203`, `DEV_2C05`) liegt aktuell der Stage-1-`0x10E`-Fix (`paging_flush_servable()` / `FLUSH_TLB`). Vor jedem neuen Live-Benchmark müssen die Stage-1-Voraussetzungen und das unabhängige Pre-Live-Review aus [docs/PRE_LIVE_CHECKLIST.md](docs/PRE_LIVE_CHECKLIST.md) erfüllt sein.

---

## 2. Nicht nochmal bauen / Nicht nochmal versuchen!

Damit Mistral Vibe keine Zeit verbrennt oder bekannte Bugchecks/Hangs reproduziert:

### Bereits erledigt (nicht neu erfinden)
- **Exp 2 (LANDED):** Der künstliche `100 µs`-Queue-Hold wurde entfernt und das Active-Burst-Window in `hw_completion_poller` ([dxgk.rs](kernel-wddm/src/dxgk.rs#L5356)) von `20 ms` auf `250 ms` verlängert (`+39.5%` auf Goose).
- **Exp 3 (LANDED):** `DXGK_ALLOCATIONINFOFLAGS::Cached (0x04)` auf CrossAdapter Segment 2 (`+105.8%` auf Goose → `62.83 FPS`).
- **Vulkan `NVGL` VRAM-Routing (LANDED):** `is_std_cross_adapter` nur bei `!is_nvgl` → Solar Bay `3.21 → 155–160 FPS`.
- **Clock/P-State-Basis (LANDED, `b1f0e31` / `3a15fc0`):** Read-only Live-Query `query_live_clock_perf` (`CLK_GET_INFO_V2` `0x2080_9004` + `PERF_GET_CURRENT_PSTATE` `0x2080_2068`) in [gsp_session.rs](kernel-wddm/src/gsp_session.rs#L2125) und Opt-in `apply_live_clock_offsets` ([gsp_session.rs](kernel-wddm/src/gsp_session.rs#L2168), default OFF via `EnableClockPerfControl` in [driver_settings.rs](kernel-wddm/src/driver_settings.rs#L27)).

### Bereits verworfen (NICHT wiederholen!)
- **Exp 1 (`HwHung`):** Komplettes Weglassen von `flush_tlb_gb202()` auf Submit → Blackwell `GB202` behält stale SysMem-Lines im L2!
- **Exp 1b (`GspEvt 0x1004`):** `BAR0_MMU_INVALIDATE` weglassen und nur `BAR0_L2_SYSMEM_INVALIDATE` behalten → MMU-Fault, weil `SYS_MEMBAR | ACK_GLOBALLY` fehlt.
- **Exp 5 (`dwm.exe` Crash-Loop):** `is_std_cross_adapter` auf `(seg_pref & 1) == 0` einschränken → DWM-Cross-Adapter-Surfaces nutzen `seg_pref == 0x41` + `nvda_flags & 0x800`.
- **Exp 6 (`GspEvt 0x1004`):** Blockierender `150 µs` Spin direkt in `submit_d3d_async` → blockiert den Poller-Thread beim Drainen.
- **P8-Hypothese ohne Live-Daten:** Frühere "P8-Beweise" waren ungültig, weil Teile der Telemetrie nur Konstanten zurückgaben (siehe [perf/findings.md](perf/findings.md#L7)). **Immer erst live messen!**

---

## 3. Alles, was Mistral Vibe noch bauen kann (priorisiert nach FPS-Hebel)

### P0 — Echte Live-Profilierung & Ursache des Togges-60-FPS-Plateaus finden
**Warum:** Solange `Togges` bei `60.12 FPS` klebt (Stock `791.11 FPS`, also **13× langsamer**!), obwohl `Present` selbst nur `0.24 ms` braucht, ist Blind-Tuning sinnlos.

**Was bauen:**
1. **Leichtgewichtige Kernel-Perf-Zähler im `klog`** (rate-limited, z. B. alle 1000 Submits / 1 s, kein Hot-Path-Overhead):
   - `submit_cpu_ns`, `state_lock_wait_ns`, `flush_tlb_ns`, `mm_map_calls_per_submit`
   - `enqueue_to_dispatch_us`, `doorbell_to_complete_us`, `notify_latency_us`
   - `present_to_flip_complete_us`, `vblank_wait_count`, `tlb_flushes_per_sec`
2. **Offline-Auswertung erweitern** in [tools/perf/parse_present_fences.py](tools/perf/parse_present_fences.py), damit Queue-Zeit, GPU-Zeit, Present/Flip-Zeit und Live-Clocks in **einem** Report pro Run nebeneinander stehen.
3. **Gezielte Root-Cause-Untersuchung für das ~60-FPS-Plateau** (Queue/Fence-Warten, `MaxQueuedFlipOnVSync = 1`, `SyncInterval=0`-Handling oder GPU-Takt/P-State?).

---

### P1 — Echte MSI-X / `NON_STALL_INTERRUPT` Completion + `KEVENT`-Wakeup (statt Poller-Sleep)
**Ist-Zustand:**
- `dxgk_ddi_interrupt_routine` ([dxgk.rs](kernel-wddm/src/dxgk.rs#L7994)) bedient aktuell **nur Display-VBlank**, keine `DMA_COMPLETED`-Notifications!
- `hw_completion_poller` ([dxgk.rs](kernel-wddm/src/dxgk.rs#L5175)) pollt im Hintergrund und fällt nach 250 ms Idle in `KeDelayExecutionThread(-10_000)` ([dxgk.rs](kernel-wddm/src/dxgk.rs#L5366)) — mit Windows-Timer-Tick-Jitter von bis zu **15,6 ms**!

**Was bauen:**
1. **Sofortiger Quick Win (`KEVENT`):** Ein `KEVENT` auf `WddmAdapterContext`, das `dxgk_ddi_submit_command_virtual` / `dxgk_ddi_submit_command` beim Enqueue signalisiert → Poller schläft via `KeWaitForSingleObject` statt `KeDelayExecutionThread` (Dispatch-Latenz von bis zu 15,6 ms auf `< 5 µs`).
2. **Struktur-Win (`NON_STALL_INTERRUPT` / `0x2001_0008`):** GPU-Completion-Interrupts via MSI-X sauber an `dxgk_ddi_interrupt_routine` anbinden → DIRQL-sicher (lock-free, **ohne** `state_lock`!) `DxgkCbNotifyInterrupt(DMA_COMPLETED)` + `DxgkCbQueueDpc` auslösen (strikte Beachtung von Bugcheck `0x119` — niemals einen bereits per `notify_dma_completed_sync` gemeldeten Fence doppelt melden!).
3. **Synchronous Node-2-Wait eliminieren:** Prüfen, ob `dxgk_ddi_submit_command` ([dxgk.rs](kernel-wddm/src/dxgk.rs#L6417)) beim Paging noch synchron blockiert, und auf rein asynchrone Fence-Completion umbauen.

**Erwarteter Gewinn:** `+10% bis +35% Avg FPS`, **massiv bessere 1%-Lows** und strafferes Frame-Pacing.

---

### P2 — Echte Dynamic Clocks, P0-Boost unter Last & Opt-in Tuning (Power/VF-Offsets)
**Ist-Zustand:**
- `query_live_clock_perf` ([gsp_session.rs](kernel-wddm/src/gsp_session.rs#L2125)) und `apply_live_clock_offsets` ([gsp_session.rs](kernel-wddm/src/gsp_session.rs#L2168)) existieren bereits, aber viele RM-/WDDM-Pfade liefern noch statische Fallback-Werte statt echter Live-Domänendaten (siehe [perf/findings.md](perf/findings.md#L7)).
- Auf `GB202`/`GB203` entscheidet der GSP-RM-P-State/Boost-Algorithmus direkt darüber, ob die Karte im Spiel auf ~2500–3000 MHz hochboostet oder bei einem niedrigen Takt kleben bleibt.

**Was bauen:**
1. **Alle statischen Clock-/Power-Fallbacks durch echte Live-GSP-RM-Abfragen ersetzen** (inkl. Caching mit kurzem TTL, damit `query_live_clock_perf` nie den Submit-Hot-Path ausbremst).
2. **Perf-Policy / P-State-Übergang unter 3D-Last via REA verifizieren:** Prüfen, ob der Stock-Treiber (`621.01`/`621.47`) beim Start von 3D-Kontexten bzw. beim Boot spezielle GSP-RM-Perf-Controls / PerfMon-Hints sendet, damit die GPU sofort auf **P0 / Max Boost** geht.
3. **Opt-in Power-Limit & VF-Curve-Tuning vervollständigen** (hinter `EnableClockPerfControl`, default OFF, mit VBIOS-Clamping + sicherem Rollback bei Unload/Error).
4. **Thermische & Power-Telemetry** für das Benchmark-Harness bereitstellen, damit jedes FPS-Ergebnis mit `GPCCLK`, `MCLK`, `P-State`, `Watt`, `Temp` korreliert ist.

**Erwarteter Gewinn:** Falls die GPU aktuell nicht voll boostet: **bis zu +50% bis +250% FPS** (potenziell der größte Einzelhebel bei Cyberpunk & Heaven!).

---

### P3 — Präzise TLB- & L2-Kohärenz statt globalem `ALL_PDB | ALL_VA`-Hammer
**Ist-Zustand:**
- `flush_tlb_gb202` ([hw_exec.rs](kernel-wddm/src/hw_exec.rs#L107)) führt bei jedem Aufruf synchron aus:
  1. `BAR0_UFLUSH_FB_FLUSH` (`0x0007_0000`, bis zu `50_000` Spins)
  2. `BAR0_MMU_INVALIDATE` (`0x00b8_30b0`, **`ACK_GLOBALLY | SYS_MEMBAR | ALL_PDB | ALL_VA = 0x8000_00c3`**, bis zu 2× `100_000` Spins)
  3. `BAR0_L2_SYSMEM_INVALIDATE` (`0x00b8_0f10` / `0x00b8_0f14`, bis zu `50_000` Spins)
- Das spült auf jedem Submit **alle Address-Spaces (alle PDBs), alle VAs und L2-Cachelines** — tödlich für Texture-/Shader-L2-Hitrate und Multi-Engine-Durchsatz!

**Was bauen (NUR nach REA gegen Stock `621.01`/`621.47`!):**
1. **Zwei getrennte Stufen statt Einheits-Hammer:**
   - **Stufe A (nur bei echtem PTE/PDE-Update, `pt_dirty`):** Vollständiger MMU-TLB-Invalidate — aber idealerweise **PDB-spezifisch / VA-Range-spezifisch** (statt `ALL_PDB | ALL_VA`!).
   - **Stufe B (normaler Submit ohne Page-Table-Änderung):** Genau die minimale Kohärenz-Sequenz, die Stock `nvlddmkm.sys` für SysMem-Pushbuffer nutzt (z. B. `SYS_MEMBAR` + L2-SysMem-Token oder GPU-seitige `MEMBAR`-Semaphor-Ordering im GPFIFO statt synchronem CPU-BAR0-Spin-Wait!).
2. **Asynchrones Token-Pipelining für L2-Invalidierung:** Statt bei jedem Submit die CPU in `spin_loop()` zu parken, Token-Completion vor dem nächsten relevanten Consumer prüfen oder GPU-seitig per Method-Stream synchronisieren.
3. **Wichtig:** Jede Änderung gegen `HwHung` & `GspEvt 0x1004` auf **allen** Games (inkl. Cyberpunk & Heaven) testen — niemals wieder Exp 1/1b blind wiederholen!

**Erwarteter Gewinn:** `+15% bis +60% FPS` auf draw-call-lastigen Szenen + deutlich geringere CPU-Last.

---

### P4 — Volle Scheduler-Node-Topologie (5 → Stock-17-Nodes) & Echte Async-Queues
**Ist-Zustand:**
- Stock `621.01` exponiert **17 Scheduler-Nodes** auf der RTX 5090; unser Treiber aktuell deutlich weniger (`README.md` nennt 5 Nodes; `SCHEDULER_NODES` in [rmapi/mod.rs](src/nvidia/src/rmapi/mod.rs#L2375)).
- Viele Workloads (insb. D3D12 wie Cyberpunk 2077 und UE5/UE4) teilen **Graphics**, **Async Compute**, **Copy Engine (CE)** und **Paging** bewusst auf getrennte Queues auf, um Transfers, Raytracing/Post-FX und Raster zu überlappen.

**Was bauen:**
1. **REA-Abgleich der fehlenden Nodes** gegen Stock `621.01` (insb. Async-Compute-, Copy-Alias- und Video-/DMA-Nodes).
2. **Unabhängige Hardware-Channels & Runlists pro Engine-Klasse**, sodass CE-Transfers (Texture-Streaming!) und Async-Compute **echt parallel** zur Graphics-Engine (Node 3) laufen statt serialisiert zu warten.
3. **Fehlertolerante TSG-Sibling-Fence-Verfolgung** (siehe [dxgk.rs](kernel-wddm/src/dxgk.rs#L5206)): Sicherstellen, dass ein einzelner wartender Sibling niemals den gesamten Fortschritt anderer unabhängiger Queues blockiert.

**Erwarteter Gewinn:** `+15% bis +45% FPS` in modernen D3D12-/Vulkan-Titeln (Cyberpunk 2077, UE5) + spürbar weniger Streaming-Stutter (1%-Low!).

---

### P5 — WDDM 2.6 → WDDM 3.2/3.3 & Hardware-Accelerated GPU Scheduling (HAGS)
**Ist-Zustand:**
- `DRIVER_INITIALIZATION_DATA` hat bereits die `WDDM3_2`-Strukturgröße (`0x608` B), aber `REGISTERED_INTERFACE` steht noch auf `DXGKDDI_INTERFACE_VERSION_WDDM2_6` ([dxgk.rs](kernel-wddm/src/dxgk.rs#L1730)).
- Ohne **HAGS (`HwSchMode=2`)** muss jeder GPU-Submit durch den Windows-Kernel-Software-Scheduler (`VidSch`).

**Was bauen:**
1. **Saubere Hochstufung auf WDDM 2.7 → 3.0 → 3.2/3.3** (Schritt für Schritt, nur DDIs/Caps bewerben, die wirklich implementiert sind — Lektion aus `0x10E`!).
2. **HAGS / Native GPU Fence & Hardware-Queue-Scheduling (`HwQueue`):** Direkte User-Mode-Doorbell-Submission (UMD schreibt in GPFIFO + ringt Doorbell ohne Kernel-Mode-Transition pro Draw/Submit-Batch!).
3. **Monitored Fence / Native Fence Fast-Path** für D3D12 & Vulkan-Sync ohne unnötige Kernel-Kontextwechsel.

**Erwarteter Gewinn:** Niedrigste denkbare CPU-Submit-Latenz, `+10% bis +30%` auf CPU-limitierten Szenen (z. B. Togges / High-FPS-Esports) und deutlich bessere 0.1%/1%-Lows.

---

### P6 — Hot-Path-Entflechtung in `submit_command_virtual` & Lock-Optimierung
**Ist-Zustand:**
- `dxgk_ddi_submit_command_virtual` ([dxgk.rs](kernel-wddm/src/dxgk.rs#L6591)) akquiriert mehrfach `state_lock` (erhöht IRQL auf `DISPATCH_LEVEL`!).
- `PG_INTERVAL` / `paging_summary()` und diverse Debug-/Diagnostik-Pfade hängen direkt im Submit-Pfad.
- Jeder unnötige `MmMapIoSpaceEx` + `MmUnmapIoSpace` im `walk_va_to_pa` ([hw_exec.rs](kernel-wddm/src/hw_exec.rs#L2538)) löst auf Windows x64 teure **Cross-Core-IPI-TLB-Shootdowns** aus!

**Was bauen:**
1. **`state_lock` aus dem schnellen Submit-Pfad herausziehen** (per-Channel atomics / RCU-ähnliche Snapshot-Struktur für read-only Channel-/Context-Metadaten; `state_lock` nur noch bei Create/Destroy/Reset/Rebind).
2. **Persistentes Mapping** aktiver GPFIFO-, USERD- und Semaphore-Seiten statt wiederholtem Map/Unmap pro Submit.
3. **32-Entry VA→PA-MRU-Cache gezielt auf High-FPS-D3D12 neu testen:** Exp 4 war nur auf `goose` (62 Hz gedeckelt) und `heaven` (8.1 FPS) neutral — bei `Togges` (Ziel: `791 FPS`!) und `Cyberpunk` ist der Test noch offen!
4. **Doorbell-Batching / Submission-Coalescing:** Wenn in `d3d_q` mehrere Items desselben Channels hintereinander liegen, alle GPFIFO-Einträge in einem Rutsch schreiben und **einmal** die Doorbell ringen.
5. **Debug-/Summary-Logs auf Hot-Path deaktivieren** (Compile-time Feature-Flag oder selteneres Sampling).

**Erwarteter Gewinn:** `+10% bis +40% FPS` auf CPU-/Submit-limitierten Titeln (Togges, CS/Valorant-artige Workloads, MMOs).

---

### P7 — Present-/Flip-Pipeline: Contextless Present, Immediate Flip, MPO3 & VRR
**Ist-Zustand:**
- `MiscCaps` bewirbt `SupportContextlessPresent (0x1)` ([rmapi/mod.rs](src/nvidia/src/rmapi/mod.rs#L2402)), aber `dxgk_ddi_present` ([dxgk.rs](kernel-wddm/src/dxgk.rs#L4885)) gibt bei `h_context == NULL` noch `NOT_SUPPORTED` zurück!
- `dxgk_ddi_present_to_hw_queue` ([dxgk.rs](kernel-wddm/src/dxgk.rs#L4908)) ist noch ein Alias auf `present_common` ohne echtes per-Queue-Routing.
- `MaxQueuedFlipOnVSync` ist fix `1` ([rmapi/mod.rs](src/nvidia/src/rmapi/mod.rs#L2366)).
- Bare-Metal HDMI/DP Scanout ist nach `0xca7d`-Rejection (`status 0x36`) auf GB203 noch offen.

**Was bauen:**
1. **`SupportContextlessPresent` sauber implementieren** (oder ehrlich abschalten, bis die Adapter-Route bei `h_context == NULL` existiert — kein Cap/Impl-Mismatch!).
2. **Echtes `SyncInterval=0` / Tearing / Immediate Flip:** Prüfen, warum `Togges` trotz `SyncInterval=0` bei ~60 FPS klebt; sofortiger Scanout-Flip ohne VBlank-Zwangs-Stall.
3. **Independent Flip / DirectFlip + Multiplane Overlay (MPO3):** DWM-Komposition komplett umgehen, sobald ein Spiel im Borderless-/Fullscreen-Modus läuft (reduziert Present-Latenz um 1–2 Frames!).
4. **VRR / G-Sync & Adaptive-Sync** auf echtem Display-Scanout aktivieren + **HDR10**.
5. **Cross-Adapter-Present optimieren** (nur relevant für VM/VirtIO/MTT-Setups): `TRANSFER_VIRTUAL`-Batching + Zero-Copy-Staging-Pfad zwischen Segment 1 (VRAM) und Segment 2 (Cached SysMem).

**Erwarteter Gewinn:** Eliminierung von VSync-artige Plateaus (**potenziell 5×–13× auf Togges**, falls dort das Limit liegt) + deutlich geringere Input-Latenz.

---

### P8 — Hardware-Kompression, `ZCull` & GMMU-V3-Cache-Flags
**Ist-Zustand:**
- Laut [README.md](README.md#L199) fehlt für volles 3D-Gaming u. a. noch die Finalisierung von **Hardware Depth/Stencil (`ZCull` / `CTXSW_ZCULL_BIND`)**.
- Auf modernen GPUs sparen **Delta Color Compression (DCC/TC)**, **ZCull** und korrekte **L2-Cacheability/Compression-Flags** in GMMU V3 PTEs enorm viel GDDR7-Bandbreite!

**Was bauen (REA gegen Stock `621.01`/`621.47`):**
1. **`ZCull` / `CTXSW_ZCULL_BIND` sauber aktivieren** und gegen visuelle Artefakte verifizieren.
2. **PTE-/Memory-Kind-Handling in GMMU V3 prüfen:** Werden Render-Targets, Depth-Buffer und Texturen tatsächlich mit den schnellen **compressible / L2-cached** Kinds gemappt, oder fallen sie auf unkomprimierte Fallback-Kinds zurück?
3. **Eviction-/Segment-Migration minimieren:** Sicherstellen, dass Texturen & Render-Targets dauerhaft im lokalen **Segment 1 (GDDR7)** bleiben und nicht versehentlich nach Segment 2 (SysMem) auslagern (wie früher beim `NVGL`-Bug, der 50× kostete!).

**Erwarteter Gewinn:** `+15% bis +50% FPS` in bandbreiten- und fillrate-limitierten 3D-Spielen (Cyberpunk 2077, 1440p/4K!).

---

### P9 — Resizable BAR (ReBAR) & Volle VRAM-Kapazität (30,720 → 32,187 MiB)
**Ist-Zustand:**
- In `Cyberpunk 2077` meldet unser Treiber `30,720 MiB` VRAM, Stock `621.01` meldet `32,187 MiB` (+1,467 MiB Unterschied — siehe [perf/scoreboard.md](perf/scoreboard.md#L38)).
- Große AAA-Spiele nutzen das verfügbare VRAM-Budget aggressiv für Texture-Streaming & Shader-Caches; künstlich kleineres Budget verursacht früheres Evicting/Stutter!

**Was bauen:**
1. **`fill_segment_descriptor4` / `segments::local_bytes`** ([rmapi/mod.rs](src/nvidia/src/rmapi/mod.rs#L2482)) gegen Stock `621.01` abgleichen — nur echte reservierte GSP/WPR2/Display-Bereiche abziehen, keine unnötige Pauschale.
2. **Volle ReBAR-BAR1-Größe** sauber für CPU-sichtbare Uploads (Direct-Map-Fast-Path ohne Staging-Bounce-Copy!).
3. **Korrekte Segment-Flags je Allocation-Typ:**
   - GPU-only Textures/RTs → VRAM (Segment 1), komprimiert
   - CPU-to-GPU Dynamic Buffers → WriteCombined Aperture (voller PCIe-Burst!)
   - GPU-to-CPU Readbacks / CrossAdapter-DWM → Cached (Segment 2, bereits bewährter Exp-3-Win)

**Erwarteter Gewinn:** Weniger Textur-Nachladeruckler, deutlich stabilere **1%-Lows**, schnelleres Streaming bei ReBAR.

---

### P10 — Bonus / Open-Source-Vorteil (über Stock NVIDIA hinaus!)
Weil wir **keine künstlichen NVIDIA-Software-Locks** nachbauen (siehe [docs/PARITY_AND_UNLOCKS.md](docs/PARITY_AND_UNLOCKS.md)):
1. **PCIe P2P & BAR1 P2P** komplett offen (Multi-GPU / DirectStorage-ähnliche Pfade).
2. **Opt-in GPU-Tuning & Custom-Fan/Power-Targets** ohne künstliche GeForce-Grenzen (sicher geclampt auf Hardware-/VBIOS-Limits, Default = Stock-sicher).
3. **Zero-Telemetry-/Low-Overhead-Kernel:** Kein schwerer Hintergrund-Overhead im Kernel, keine unnötigen User-Mode-Shims im Spielbetrieb — langfristig sogar Chancen auf **bessere 1%-Lows als Stock `nvlddmkm.sys`**!
4. **Unlimitierte NVENC-Sessions + paralleles Gaming/Streaming** ohne künstliche Consumer-Session-Sperren.

---

## 4. Empfohlene Umsetzungs-Reihenfolge für Mistral Vibe

| Schritt | Paket | Aufwand | Risiko | Erwarteter Impact |
|---:|---|---|---|---|
| **1** | **P0** Perf-Zähler + Ursache Togges-60-FPS-Plateau finden | Klein | Sehr niedrig | Macht alle nächsten Schritte messbar |
| **2** | **P1a** `KEVENT`-Wakeup für `hw_completion_poller` | Klein | Niedrig | Sofort weniger Dispatch-Jitter & bessere 1%-Lows |
| **3** | **P2** Live-Clocks durchverdrahten + P0-Boost unter Last verifizieren | Mittel | Niedrig–Mittel | **Riesig**, falls die GPU aktuell zu niedrig taktet |
| **4** | **P9** Volles VRAM-Reporting (`32 GiB`) + ReBAR-Segment-Audit | Klein | Niedrig | Bessere 1%-Lows & weniger Streaming-Stutter |
| **5** | **P6** `state_lock`-Entflechtung + Persistentes Mapping + Doorbell-Batching + VA→PA-Cache auf High-FPS testen | Mittel | Mittel | Hoher CPU-/Submit-Gewinn (Togges, High-FPS) |
| **6** | **P1b** Echte MSI-X / `NON_STALL_INTERRUPT` Completions | Mittel–Hoch | Mittel (0x119!) | Sehr straffes Frame-Pacing, Poller-Wegfall |
| **7** | **P3** PDB-/Range-spezifischer TLB-Flush + schlanker Submit-Membar (REA!) | Mittel–Hoch | Hoch (MMU-Fault!) | `+15% bis +60%` auf Draw-heavy-Szenen |
| **8** | **P8** `ZCull` + GMMU-V3-Kompression / Memory-Kinds | Hoch | Mittel–Hoch | `+15% bis +50%` Bandbreite/Fillrate (Cyberpunk) |
| **9** | **P4** Node-Topologie auf Stock (17 Nodes: Async Compute + CE + Paging) | Hoch | Hoch | `+15% bis +45%` in modernen D3D12-Engines |
| **10** | **P7** Contextless Present, Immediate Flip, MPO3, VRR/HDR | Mittel–Hoch | Mittel | Volle Display-/Latenz-Parität, kein 60-Hz-Cap |
| **11** | **P5** WDDM 3.2/3.3 + **HAGS** (User-Mode-Doorbell-Scheduling) | Sehr hoch | Hoch | Endstufe für CPU-Overhead & Latenz |

---

## 5. Pflicht-Spielregeln für Mistral Vibe (bei JEDEM Schritt)

1. **REA zuerst:** Keine Register, Bitfelder, Struct-Offsets oder `NTSTATUS`-Codes raten — immer gegen Stock `621.01`/`621.47` bzw. [analysis/](analysis/) und [parity.md](parity.md) absichern.
2. **Ein Faktor pro Commit/Benchmark:** Niemals 3 Performance-Änderungen gleichzeitig testen — sonst weiß man bei Regression oder Hang nicht, woran es lag.
3. **100% pure `#![no_std]` Rust:** Zero C/C++, `panic = "abort"`, Stack `<= 1,024 B` pro Funktion, `0` SIMD/FP-Instruktionen im Kernel, strikte IRQL-Regeln (kein Paged-Pool/Lock bei `>= DISPATCH_LEVEL`).
4. **Offline-Gate muss grün sein:** Vor jedem Commit und vor jedem Live-Test muss `powershell -NoProfile -ExecutionPolicy Bypass -File tools\validate_all.ps1` **6/6** bestehen.
5. **Sicherheit vor Live-Runs:** Kein `.sys` laden ohne Eintrag in [HANDOFF.md](HANDOFF.md) und unabhängiges Pre-Live-Review nach [docs/PRE_LIVE_CHECKLIST.md](docs/PRE_LIVE_CHECKLIST.md). Service nach jedem Test wieder auf `Disabled` lassen, bis ein stabiles Boot bewiesen ist.
6. **Sauber messen:** Immer **3 Wiederholungen**, Median entscheidet, Repeat-Spread `< 10%`, identische Game-Settings, entsperrte Session (`LogonUI=0`), `compare_cyberpunk.py` bzw. `PresentMon` für Cyberpunk / Togges / Goose / Heaven.
7. **Alles loggen:** Gewinne, neutrale Tests **und** Verworfene immer in [perf/optimization_status.md](perf/optimization_status.md) nachtragen.
8. **Evidenz sauber trennen:** `[V]` (offline Unit-/Gate-Tests) strikt von VM-Runs und `[H]` (Bare-Metal-Silizium) trennen — niemals ungetestete Gewinne behaupten.
