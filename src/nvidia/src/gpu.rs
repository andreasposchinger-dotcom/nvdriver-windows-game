//! OS-agnostic GPU adapter lifecycle and MMIO probing boundary.
//! Mirrors `nvdriver/src/nvidia/src/gpu.rs` for Windows WDDM miniport states.

pub mod ada_tensor_unlock;
pub mod chip_arch;
pub mod display;
pub mod fan_cooler;
pub mod fsp;
pub mod ga10x_gsp;
pub mod gsp_boot;
pub mod gsp_clk_perf;
pub mod gsp_image;
pub mod gsp_live;
pub mod gsp_pointer_controls;
pub mod gsp_queue;
pub mod gsp_rpc;
pub mod gsp_sequencer;
pub mod gsp_split_turing;
pub mod gsp_telemetry;
pub mod gsp_transport;
pub mod inventory;
pub mod nvlink;
pub mod ofa_nvjpg;
pub mod pre_gsp;
pub mod rc_watchdog;
pub mod registers;
pub mod rtd3_pm;
pub mod startup;
pub mod sync_timeline;
pub mod video_falcon;

use crate::hardware;
use chip_arch::{ArchFamily, BootId};
use gsp_boot::{driver_store_gsp_filename, GspAbiVersion, DEFAULT_GSP_ABI};
use nv_win_abi::wddm::PciResourceBar;
use nv_win_abi::NvStatus;
use startup::{BootProbe, PciIdentity};

/// Safe MMIO access trait implemented by `kernel-wddm` (over `MmMapIoSpaceEx`)
/// and by offline host unit tests.
pub trait MmioAccess {
    fn read32(&self, offset: u32) -> u32;
    fn write32(&mut self, offset: u32, value: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterLifecycle {
    Added,
    Started,
    Stopped,
    Removed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbedIdentity {
    pub boot0: u32,
    pub boot42: u32,
    pub boot_id: BootId,
    pub arch_family: ArchFamily,
    pub gsp_abi: GspAbiVersion,
    pub gsp_firmware: Option<&'static str>,
    /// PCI device ID (config-space offset 0x02) from the PDO header that
    /// `DxgkDdiStartDevice` captures into `ctx.pci_snapshot.config` BEFORE
    /// calling [`GpuAdapter::start_with_pci`] (kernel-wddm `dxgk.rs`). Board
    /// variants that share one chip — GB203 silicon `0x1b3` is shared by the
    /// RTX 5070 Ti (`DEV_2C05`) and the RTX 5080 (`DEV_2C02`) — are
    /// distinguished by this ID, not by `boot_id.chip_id`. `None` when no
    /// PCI header was available (offline `start_with_bars_mmio` and tests),
    /// the same unknown convention as a `None` identity itself. Only set
    /// for admitted NVIDIA devices (see `start_with_pci`) — never guessed.
    pub pci_device_id: Option<u16>,
    /// PCI Subsystem ID register (config-space offset 0x2E) from the same
    /// header (`PciIdentity::from_header`). `None` exactly when
    /// [`Self::pci_device_id`] is `None`.
    pub pci_subsystem_id: Option<u16>,
}

/// Core per-GPU adapter state owned by `kernel-wddm`'s WDDM miniport context.
#[derive(Clone, Copy, Debug)]
pub struct GpuAdapter {
    pub lifecycle: AdapterLifecycle,
    pub bar0: PciResourceBar,
    pub bar1: PciResourceBar,
    pub bar2: PciResourceBar,
    pub pci_device_id: u16,
    pub boot_probe: Option<BootProbe>,
    pub identity: Option<ProbedIdentity>,
}

impl GpuAdapter {
    pub const fn new_added() -> Self {
        Self {
            lifecycle: AdapterLifecycle::Added,
            bar0: PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0,
                size: 0,
            },
            bar1: PciResourceBar {
                bar_index: 1,
                flags: 0,
                physical_address: 0,
                size: 0,
            },
            bar2: PciResourceBar {
                bar_index: 2,
                flags: 0,
                physical_address: 0,
                size: 0,
            },
            pci_device_id: 0,
            boot_probe: None,
            identity: None,
        }
    }

    /// For callers without a PCI snapshot. Leave the device ID unknown.
    pub fn start_with_bars_mmio(
        &mut self,
        bar0: PciResourceBar,
        bar1: PciResourceBar,
        bar2: PciResourceBar,
        mmio: &impl MmioAccess,
    ) -> Result<ProbedIdentity, NvStatus> {
        self.start_with_pci(bar0, bar1, bar2, mmio, None)
    }

    /// The ordinary path samples BAR0 for the GPU constructor and uses
    /// the bus interface header for PCI identity (141936646).
    pub fn start_with_pci(
        &mut self,
        bar0: PciResourceBar,
        bar1: PciResourceBar,
        bar2: PciResourceBar,
        mmio: &impl MmioAccess,
        header: Option<&[u8; 256]>,
    ) -> Result<ProbedIdentity, NvStatus> {
        if !matches!(
            self.lifecycle,
            AdapterLifecycle::Added | AdapterLifecycle::Stopped
        ) {
            return Err(NvStatus::STATE_IN_USE);
        }
        if bar0.size < 0x1000 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }

        let probe = BootProbe::read(mmio);
        let BootProbe { boot0, boot42, .. } = probe;
        if boot0 == u32::MAX || boot42 == u32::MAX {
            return Err(NvStatus::INSUFFICIENT_RESOURCES);
        }

        let mut pci_dev_id = 0;
        let mut pci_identity: Option<PciIdentity> = None;
        if let Some(header) = header {
            let vendor = u16::from_le_bytes([header[0], header[1]]);
            let pci = PciIdentity::from_header(header);
            if vendor == hardware::NVIDIA_PCI_VENDOR_ID && pci.device != 0 {
                hardware::admit_pci_device(vendor, pci.device).ok_or(NvStatus::NOT_SUPPORTED)?;
                pci_dev_id = pci.device;
                pci_identity = Some(pci);
            }
        }

        let boot_id = BootId::decode(boot0, boot42);
        let arch_family = boot_id.arch_family().ok_or(NvStatus::NOT_SUPPORTED)?;
        let identity = ProbedIdentity {
            boot0,
            boot42,
            boot_id,
            arch_family,
            gsp_abi: DEFAULT_GSP_ABI,
            gsp_firmware: driver_store_gsp_filename(arch_family),
            pci_device_id: pci_identity.map(|p| p.device),
            pci_subsystem_id: pci_identity.map(|p| p.subsystem),
        };

        self.bar0 = bar0;
        self.bar1 = bar1;
        self.bar2 = bar2;
        self.pci_device_id = pci_dev_id;
        self.boot_probe = Some(probe);
        self.identity = Some(identity);
        self.lifecycle = AdapterLifecycle::Started;
        Ok(identity)
    }

    /// Convenience wrapper over [`Self::start_with_bars_mmio`] for BAR0 + BAR1 callers.
    pub fn start_with_mmio(
        &mut self,
        bar0: PciResourceBar,
        bar1: PciResourceBar,
        mmio: &impl MmioAccess,
    ) -> Result<ProbedIdentity, NvStatus> {
        self.start_with_bars_mmio(bar0, bar1, PciResourceBar::default(), mmio)
    }

    pub fn stop(&mut self) {
        if self.lifecycle == AdapterLifecycle::Started {
            self.lifecycle = AdapterLifecycle::Stopped;
        }
    }

    pub fn remove(&mut self) {
        self.lifecycle = AdapterLifecycle::Removed;
        self.boot_probe = None;
        self.identity = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chip_arch::{NV_PMC_BOOT_0, NV_PMC_BOOT_42};

    struct MockMmio {
        boot0: u32,
        boot42: u32,
    }

    impl MmioAccess for MockMmio {
        fn read32(&self, offset: u32) -> u32 {
            match offset {
                NV_PMC_BOOT_0 => self.boot0,
                NV_PMC_BOOT_42 => self.boot42,
                _ => 0,
            }
        }
        fn write32(&mut self, _offset: u32, _value: u32) {}
    }

    #[test]
    fn lifecycle_probes_gb202_and_rejects_bus_drop() {
        let bar0 = PciResourceBar {
            bar_index: 0,
            flags: 0,
            physical_address: 0xf600_0000,
            size: 0x0100_0000,
        };
        let bar1 = PciResourceBar {
            bar_index: 1,
            flags: 0,
            physical_address: 0x10_0000_0000,
            size: 0x08_0000_0000,
        };

        let mut adapter = GpuAdapter::new_added();
        let bad_mmio = MockMmio {
            boot0: u32::MAX,
            boot42: u32::MAX,
        };
        assert_eq!(
            adapter.start_with_mmio(bar0, bar1, &bad_mmio),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );
        assert_eq!(adapter.lifecycle, AdapterLifecycle::Added);

        let gb202 = MockMmio {
            boot0: 0,
            boot42: (0x1b2 << 20) | (0xa << 16) | (0x1 << 12),
        };
        let id = adapter.start_with_mmio(bar0, bar1, &gb202).unwrap();
        assert_eq!(id.arch_family, ArchFamily::Blackwell2);
        assert_eq!(id.gsp_firmware, Some("gsp_ga10x.bin"));
        assert_eq!(adapter.lifecycle, AdapterLifecycle::Started);

        adapter.stop();
        assert_eq!(adapter.lifecycle, AdapterLifecycle::Stopped);
        adapter.remove();
        assert_eq!(adapter.lifecycle, AdapterLifecycle::Removed);
    }

    /// F12 (`target/agent-notes/identity-deviceid.md`): the PCI device ID and
    /// subsystem ID from the PDO config-space header are threaded into
    /// `ProbedIdentity` at probe time; without a header they stay `None`.
    #[test]
    fn probe_threads_pci_device_and_subsystem_id_into_identity() {
        let bar0 = PciResourceBar {
            bar_index: 0,
            flags: 0,
            physical_address: 0xf600_0000,
            size: 0x0100_0000,
        };
        let bar1 = PciResourceBar {
            bar_index: 1,
            flags: 0,
            physical_address: 0x10_0000_0000,
            size: 0x08_0000_0000,
        };
        let gb203 = MockMmio {
            boot0: 0,
            boot42: (0x1b3 << 20) | (0xa << 16) | (0x1 << 12),
        };

        // RTX 5070 Ti header: VEN_10DE DEV_2C05, subsystem ID register 0x10B0.
        let mut header = [0u8; 256];
        header[0..2].copy_from_slice(&0x10deu16.to_le_bytes());
        header[2..4].copy_from_slice(&0x2c05u16.to_le_bytes());
        header[0x2e..0x30].copy_from_slice(&0x10b0u16.to_le_bytes());

        let mut adapter = GpuAdapter::new_added();
        let id = adapter
            .start_with_pci(bar0, bar1, PciResourceBar::default(), &gb203, Some(&header))
            .unwrap();
        assert_eq!(id.boot_id.chip_id, 0x1b3);
        assert_eq!(id.pci_device_id, Some(0x2c05));
        assert_eq!(id.pci_subsystem_id, Some(0x10b0));
        assert_eq!(adapter.pci_device_id, 0x2c05);

        // RTX 5080 header (same chip 0x1b3, DEV_2C02): distinguished by the
        // device id alone.
        let mut header5080 = [0u8; 256];
        header5080[0..2].copy_from_slice(&0x10deu16.to_le_bytes());
        header5080[2..4].copy_from_slice(&0x2c02u16.to_le_bytes());
        let mut adapter = GpuAdapter::new_added();
        let id = adapter
            .start_with_pci(
                bar0,
                bar1,
                PciResourceBar::default(),
                &gb203,
                Some(&header5080),
            )
            .unwrap();
        assert_eq!(id.boot_id.chip_id, 0x1b3);
        assert_eq!(id.pci_device_id, Some(0x2c02));

        // No header (offline `start_with_bars_mmio` path): both stay None.
        let mut adapter = GpuAdapter::new_added();
        let id = adapter
            .start_with_bars_mmio(bar0, bar1, PciResourceBar::default(), &gb203)
            .unwrap();
        assert_eq!(id.pci_device_id, None);
        assert_eq!(id.pci_subsystem_id, None);
        assert_eq!(adapter.pci_device_id, 0);

        // A non-NVIDIA vendor header is not threaded (pinned IDs only).
        let mut header_amd = [0u8; 256];
        header_amd[0..2].copy_from_slice(&0x1002u16.to_le_bytes());
        header_amd[2..4].copy_from_slice(&0x13c0u16.to_le_bytes());
        let mut adapter = GpuAdapter::new_added();
        let id = adapter
            .start_with_pci(
                bar0,
                bar1,
                PciResourceBar::default(),
                &gb203,
                Some(&header_amd),
            )
            .unwrap();
        assert_eq!(id.pci_device_id, None);
        assert_eq!(id.pci_subsystem_id, None);
    }
}
