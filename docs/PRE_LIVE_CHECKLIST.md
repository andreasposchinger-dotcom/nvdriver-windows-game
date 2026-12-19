# Pre-Live Checklist — mandatory before loading `nvdriver_wddm.sys` on hardware

Referenced by AGENTS.md §2 item 5. An **independent review agent** (fresh child, no shared
context with the implementation agents) must verify every item against the **exact commit**
being loaded and record its GO/NO-GO verdict in `HANDOFF.md`. No live load without a
recorded GO. (Rule added after the 2026-12-18 stage-1 incident: bugcheck 0x10E + boot
crash-loop on RTX 5070 Ti GB203 bare metal.)

## A. Code contract (offline-verifiable)

- [ ] `tools/validate_all.ps1` passes 6/6 on the **exact commit** (clean tree or clean worktree).
- [ ] `DxgkDdiStartDevice` fails **cleanly** (valid error NTSTATUS, no half-initialized adapter
      state, no dangling allocations/locks) when any required init step fails — explicitly
      test the display-channel-alloc-rejected-by-GSP-RM path (stage-1 incident shape).
- [ ] `DxgkDdiBuildPagingBuffer` and every other DDI never return a contract-invalid NTSTATUS
      (e.g. `STATUS_NOT_SUPPORTED` from BuildPagingBuffer is invalid → dxgmms2 bugcheck 0x10E).
      Enumerate all return paths and check them against the WDK contract / REA pins.
- [ ] Capability advertisement (`QueryAdapterInfo` paging/segment/device caps) matches what the
      driver actually implements — no advertised capability without a serving implementation.
- [ ] Regression tests exist and pass for every previously observed live failure shape
      (2472 scheduler/paging sequence, stage-1 0x10E BuildPagingBuffer shape, …).

## B. Staging & boot safety

- [ ] Driver package staged with `nvdriver_wddm` service **Disabled** (INF StartType / registry);
      enable only for one explicitly user-approved attempt, disable immediately after.
- [ ] Rollback nets verified present: stock driver package backup + published INF name,
      rollback script, recent restore point, kernel dump configured (`CrashDumpEnabled=2`).
- [ ] Fallback display adapter (e.g. iGPU) **active with a working image** before the load.
- [ ] Observability ready without relying on local KD (blocked on some builds): klog read
      via admin-device IOCTL, klog auto-flush file, `MEMORY.DMP` on bugcheck, event-log watch.
      - klog read via admin-device IOCTL, klog auto-flush file, perf-counter snapshot:
        tool landed — `tools/perf/read_live_state.py` (offline `[V]` tests:
        `tools/test_read_live_state.py`, gate step 4/6; usage: `tools/perf/README.md`
        "Live observability without KD"; notes: `target/agent-notes/obs-tooling.md`).
        Live exercise pending the next session; the independent reviewer checks this
        box against the exact commit.
      - `MEMORY.DMP` on bugcheck: host config (`CrashDumpEnabled=2`, rollback nets above).
      - event-log watch: still open (no tool yet).

## C. Process

- [ ] `HANDOFF.md` updated with exact commit SHA + artifact SHA-256 **before** the load.
- [ ] Every test command bounded with an explicit timeout; stop conditions armed
      (any bugcheck/TDR/timeout → capture dump + traces first, stop; no hot-PnP rebind,
      no forced PCI reset/FLR; cold power cycle only as the user's decision).
- [ ] Explicit user approval recorded for the specific load attempt and the host changes made.
- [ ] Independent review agent verdict recorded in `HANDOFF.md` (GO / NO-GO + findings).
