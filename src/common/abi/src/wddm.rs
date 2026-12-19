//! Clean-room Windows WDDM DDI constants and REA-verified NVIDIA Windows escape envelopes.
//!
//! Provenance `[A]`:
//! - `DXGKDDI_INTERFACE_VERSION_*` whitelist and `IOCTL_DXGK_INITIALIZE_{V1,V2}` verified
//!   from `621.47` `nvlddmkm.sys` `displib!DxgkInitialize` (`0x1400e2b1c`) & `DriverEntry` (`0x1461f00b0`).
//! - `NvlEscapeHeader` (`0x30` bytes) and `NvAdminIoctlHeader` (`0x0c` bytes, `0x08DE0008`)
//!   verified from `621.47` `nvlddmkm.sys` (`0x140e4d0f0`) and `nvcuda64.dll` (`0x180283f40`, `0x18028511b`, `0x18041260c`).

use crate::{check, Wire, WireError};

/// REA-verified `DXGKDDI_INTERFACE_VERSION_*` constants accepted by `displib!DxgkInitialize`.
pub const DXGKDDI_INTERFACE_VERSION_WDDM2_0: u32 = 0x5023;
pub const DXGKDDI_INTERFACE_VERSION_WDDM2_4: u32 = 0x9006;
pub const DXGKDDI_INTERFACE_VERSION_WDDM2_5: u32 = 0xA00B;
pub const DXGKDDI_INTERFACE_VERSION_WDDM2_6: u32 = 0xB004;
pub const DXGKDDI_INTERFACE_VERSION_WDDM2_7: u32 = 0xC004;
pub const DXGKDDI_INTERFACE_VERSION_WDDM2_8: u32 = 0xD001;
pub const DXGKDDI_INTERFACE_VERSION_WDDM2_9: u32 = 0xE003;
pub const DXGKDDI_INTERFACE_VERSION_WDDM3_0: u32 = 0xF003;
pub const DXGKDDI_INTERFACE_VERSION_WDDM3_1: u32 = 0x10004;
/// 26100 DDI revision chosen by 621.01 at 1461e2570 and 1461e6ac1.
/// The 28000 revision 11008h is also accepted by 1400e257c.
pub const DXGKDDI_INTERFACE_VERSION_WDDM3_2: u32 = 0x11007;

/// Size of the 621.01 DRIVER_INITIALIZATION_DATA registration buffer.
pub const DRIVER_INITIALIZATION_DATA_SIZE_WDDM3_2: usize = 0x608;

/// Internal IOCTLs sent to `\Device\DxgKrnl` by `displib!DxgkInitialize` (`0x1400e285c`/`0x1400e2c5e`)
/// to retrieve the 8-byte `pfnDxgkInitialize` kernel function pointer.
pub const IOCTL_DXGK_INITIALIZE_V1: u32 = 0x0023_003F;
pub const IOCTL_DXGK_INITIALIZE_V2: u32 = 0x0023_0047;

/// Checks `version` against the exact whitelist verified in `displib!DxgkInitialize` (`0x1400e2b6c..0x1400e2c14`).
pub const fn is_supported_dxgk_interface_version(version: u32) -> bool {
    matches!(
        version,
        0x1052
            | 0x1053
            | 0x2005
            | 0x300E
            | 0x4002
            | 0x4003
            | 0x5023
            | 0x6003
            | 0x6010
            | 0x6011
            | 0x700A
            | 0x8001
            | 0x9006
            | 0xA00B
            | 0xB004
            | 0xC004
            | 0xD001
            | 0xE003
            | 0xF003
            | 0x10004
    ) || version >= 0x11007
}

/// Documented kernel-mode `DXGK_QUERYADAPTERINFOTYPE` values (`d3dkmddi.h`) passed to
/// `DxgkDdiQueryAdapterInfo` (`DXGKARG_QUERYADAPTERINFO.Type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum QueryAdapterInfoType {
    UmDriverPrivate = 0,
    DriverCaps = 1,
    QuerySegment = 2,
    QuerySegment2 = 4,
    QuerySegment3 = 5,
    NumPowerComponents = 6,
    PowerComponentInfo = 7,
    HistoryBufferPrecision = 10,
    QuerySegment4 = 11,
    SegmentMemoryState = 12,
    GpuMmuCaps = 13,
    PageTableLevelDesc = 14,
    PhysicalAdapterCaps = 15,
    DisplayDriverCapsExt = 16,
    IntegratedDisplayDescriptor = 17,
    UefiFramebufferRanges = 18,
    QueryColorimetryOverrides = 19,
    DisplayIdDescriptor = 20,
    FramebufferSaveSize = 21,
    HardwareReservedRanges = 22,
    IntegratedDisplayDescriptor2 = 23,
    NodePerfData = 24,
    AdapterPerfData = 25,
    AdapterPerfDataCaps = 26,
    GpuVersion = 27,
    DeviceTypeCaps = 28,
    WddmDeviceCaps = 29,
    GpupCaps = 30,
    QueryTargetGammaCaps = 31,
    ScanoutCaps = 33,
    PhysicalMemoryCaps = 34,
    IommuCaps = 35,
    HardwareReservedRanges2 = 36,
    NativeFenceCaps = 37,
    UserModeSubmissionCaps = 38,
    DirtyBitTrackingCaps = 39,
    DirtyBitTrackingSegmentCaps = 40,
    QueryPagingBufferInfo = 42,
    QuerySegmentCount = 43,
    QuerySegment5 = 44,
    QueryMmuCount = 45,
    QueryMmus = 46,
    /// `DXGKQAITYPE_64BITONLYCAPS` (47): 64-bit-only adapter capabilities.
    /// Not supported by this driver — refused with `STATUS_NOT_SUPPORTED`.
    Wddm64BitOnlyCaps = 47,
}

impl QueryAdapterInfoType {
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::UmDriverPrivate),
            1 => Some(Self::DriverCaps),
            2 => Some(Self::QuerySegment),
            4 => Some(Self::QuerySegment2),
            5 => Some(Self::QuerySegment3),
            6 => Some(Self::NumPowerComponents),
            7 => Some(Self::PowerComponentInfo),
            10 => Some(Self::HistoryBufferPrecision),
            11 => Some(Self::QuerySegment4),
            12 => Some(Self::SegmentMemoryState),
            13 => Some(Self::GpuMmuCaps),
            14 => Some(Self::PageTableLevelDesc),
            15 => Some(Self::PhysicalAdapterCaps),
            16 => Some(Self::DisplayDriverCapsExt),
            17 => Some(Self::IntegratedDisplayDescriptor),
            18 => Some(Self::UefiFramebufferRanges),
            19 => Some(Self::QueryColorimetryOverrides),
            20 => Some(Self::DisplayIdDescriptor),
            21 => Some(Self::FramebufferSaveSize),
            22 => Some(Self::HardwareReservedRanges),
            23 => Some(Self::IntegratedDisplayDescriptor2),
            24 => Some(Self::NodePerfData),
            25 => Some(Self::AdapterPerfData),
            26 => Some(Self::AdapterPerfDataCaps),
            27 => Some(Self::GpuVersion),
            28 => Some(Self::DeviceTypeCaps),
            29 => Some(Self::WddmDeviceCaps),
            30 => Some(Self::GpupCaps),
            31 => Some(Self::QueryTargetGammaCaps),
            33 => Some(Self::ScanoutCaps),
            34 => Some(Self::PhysicalMemoryCaps),
            35 => Some(Self::IommuCaps),
            36 => Some(Self::HardwareReservedRanges2),
            37 => Some(Self::NativeFenceCaps),
            38 => Some(Self::UserModeSubmissionCaps),
            39 => Some(Self::DirtyBitTrackingCaps),
            40 => Some(Self::DirtyBitTrackingSegmentCaps),
            42 => Some(Self::QueryPagingBufferInfo),
            43 => Some(Self::QuerySegmentCount),
            44 => Some(Self::QuerySegment5),
            45 => Some(Self::QueryMmuCount),
            46 => Some(Self::QueryMmus),
            47 => Some(Self::Wddm64BitOnlyCaps),
            _ => None,
        }
    }
}

/// Translated PCI memory/register BAR descriptor handed from WDDM `DxgkDdiStartDevice`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(C)]
pub struct PciResourceBar {
    pub bar_index: u32,
    pub flags: u32,
    pub physical_address: u64,
    pub size: u64,
}

impl Wire for PciResourceBar {
    const SIZE: usize = 24;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            bar_index: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            physical_address: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            size: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes.fill(0);
        bytes[0..4].copy_from_slice(&self.bar_index.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.flags.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.physical_address.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.size.to_le_bytes());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// REA-verified NVIDIA Windows Escape & NvAdminDevice Wire Envelopes (621.47)
// ---------------------------------------------------------------------------

/// Primary signature at `+0x00` of NVIDIA Windows private escape packets (`"NVDA"`).
pub const NVL_ESC_SIGNATURE: u32 = 0x4E56_4441;
/// Header version at `+0x04` observed across all 128 escape builders in `621.47` `nvcuda64.dll`.
pub const NVL_ESC_VERSION_1_2: u32 = 0x0001_0002;
/// Client signature at `+0x0c` (`"NV**"`) checked by `nvlddmkm.sys` `0x140e4d178`.
pub const NVL_ESC_CLIENT_SIGNATURE: u32 = 0x4E56_2A2A;
/// KMD reply signature written at `+0x0c` (`"NVKM"`) in `UMDRIVERPRIVATE` responses
/// (live-verified `[O]` on RTX 5090 stock `621.01`).
pub const NVL_ESC_KMD_SIGNATURE: u32 = 0x4E56_4B4D;
/// Minimum `D3DKMTEscape` private data size (`0x30` = 48 bytes) checked by `nvlddmkm.sys` `0x140e4d16c`.
pub const NVL_ESC_HEADER_BYTES: usize = 0x30;
/// Completion status written into `NvlEscapeHeader.reserved1[2]` (`+0x2c`) on success
/// (verified checked as `>= 1` in `621.47` `nvcuda64.dll` `0x1802857af`, `0x1802862ce` and live `[O]` `621.01`).
pub const NVL_ESC_STATUS_SUCCESS: u32 = 1;

/// `DeviceIoControl` code sent by `nvcuda64.dll` (`0x1802830da`, live `[O]` `621.01`) to
/// `\\.\NvAdminDevice` to enumerate WDDM (`mode=1`) / TCC (`mode=2`) adapter IDs (`0x88` B).
pub const IOCTL_NV_ADMIN_ENUM_ADAPTERS: u32 = 0x08DE_0004;
/// `DeviceIoControl` code sent by `nvcuda64.dll` (`0x18028517b`, live `[O]` `621.01`) to `\\.\NvAdminDevice`.
pub const IOCTL_NV_ADMIN_ESCAPE: u32 = 0x08DE_0008;

/// REA + live-verified `[O]` `KMTQAITYPE_UMDRIVERPRIVATE` (`Type = 0`) layout constants (`621.01`/`621.47` R620 & `582.78` R580).
pub const UMDRIVERPRIVATE_SIZE_621: usize = 0xCDF8;
pub const UMDRIVERPRIVATE_SIZE_582: usize = 0xC115;
pub const UMDRIVERPRIVATE_COMPACT_SIZE: usize = 0x040D;
pub const UMDRIVERPRIVATE_VERSION_1_4: u32 = 0x0001_0004;
pub const UMDRIVERPRIVATE_OFF_STATUS: usize = 0x0010;
pub const UMDRIVERPRIVATE_OFF_ADAPTER_ID: usize = 0x001C;
pub const UMDRIVERPRIVATE_OFF_PCI_DEV_ID: usize = 0x0030;
pub const UMDRIVERPRIVATE_OFF_PCI_SUBSYS_ID: usize = 0x0034;
pub const UMDRIVERPRIVATE_OFF_PCI_REV_ID: usize = 0x0038;
pub const UMDRIVERPRIVATE_OFF_PCI_VEN_DEV_ID: usize = 0x003C;
pub const UMDRIVERPRIVATE_OFF_ARCH_ID: usize = 0x00EC;
pub const UMDRIVERPRIVATE_OFF_GPU_COUNT: usize = 0x3DF8;
pub const UMDRIVERPRIVATE_OFF_GPU_COUNT_621: usize = 0x3DFC;
pub const UMDRIVERPRIVATE_OFF_GPU_IDS: usize = 0x3E04;
pub const UMDRIVERPRIVATE_OFF_BOARD_ID_A: usize = 0x3E24;
pub const UMDRIVERPRIVATE_OFF_BOARD_ID_B: usize = 0x3E44;
pub const UMDRIVERPRIVATE_OFF_DRV_VER_621: usize = 0xBCC0;

/// REA-verified `escape_id` constants observed in `621.47` `nvcuda64.dll`, `nvml.dll`, `nvapi64_impl.dll`.
pub mod esc_id {
    /// KMD adapter info escape (`0xc0` bytes, live `[O]` `621.01`: version num + branch + adapter name).
    pub const KMD_ADAPTER_INFO: u32 = 0x0100_0001;
    /// KMD registry / setting query escape (`>= 0x140` bytes, `0x240` B in `nvoglv64.dll`).
    pub const KMD_QUERY_REGISTRY: u32 = 0x0100_0003;
    /// KMD VRAM memory info escape (`0x54` bytes, live `[O]` `621.01`: total/usable/free VRAM & shared sysmem in KiB).
    pub const KMD_GET_VRAM_MEMORY_INFO: u32 = 0x0100_0012;
    /// Backwards-compatible alias for `0x0100_0012`.
    pub const KMD_GET_DRIVER_VERSION: u32 = KMD_GET_VRAM_MEMORY_INFO;
    /// Adapter recovery counters and shared diagnostic sample (0x54 bytes).
    pub const KMD_QUERY_RECOVERY_STATS: u32 = 0x0100_002b;
    /// KMD feature mask query (`0x3c` bytes, `nvapi64_impl.dll` `0x180041c50`).
    pub const KMD_QUERY_FEATURE_MASK: u32 = 0x0100_0046;
    /// KMD OpenGL/Vulkan device context cookie query (`0x38` bytes, `nvoglv64.dll` `0x180a6755f`).
    pub const KMD_GET_DEVICE_CONTEXT_HANDLE: u32 = 0x0100_0057;
    /// KMD Vulkan/OpenGL adapter capability query (`0x40` bytes, `nvoglv64.dll`).
    pub const KMD_QUERY_CAPS_69: u32 = 0x0100_0069;
    pub const KMD_QUERY_GL_CAPS_A7: u32 = 0x0100_00a7;
    pub const KMD_QUERY_GL_CAPS_124: u32 = 0x0100_0124;
    /// KMD OpenGL/Vulkan feature flag query (`0xa8` bytes, `"NVGL"`, `nvoglv64.dll` `0x180a6a8c3`).
    pub const KMD_QUERY_GL_FEATURE: u32 = 0x0100_0107;
    /// KMD registry / feature dword query (`0x3c` bytes, `nvcuda64.dll` `0x1804c11b3`).
    pub const KMD_GET_REGISTRY_DWORD: u32 = 0x0100_0077;
    /// KMD Resizable BAR state query (`0x34` bytes, `nvapi64_impl.dll` `0x180041e98`).
    pub const KMD_QUERY_REBAR_STATE: u32 = 0x0100_0080;
    /// KMD D3D12 context/channel property escape (0x3c bytes, nvwgf2umx+0x1ed277).
    pub const KMD_D3D_SET_CTX_PROP: u32 = 0x0100_0090;
    /// KMD D3D12 adapter feature query escape (0x3e bytes, nvwgf2umx).
    pub const KMD_D3D_QUERY_152: u32 = 0x0100_0152;
    /// KMD D3D12 process feature query escape (0x268 bytes, nvwgf2umx+0x271180).
    pub const KMD_D3D_QUERY_06B: u32 = 0x0100_006b;
    /// KMD NVENC session caps (`0x34` bytes, `nvapi64_impl.dll` `0x18004c217`).
    pub const KMD_QUERY_NVENC_CAPS: u32 = 0x0100_010e;
    /// CUDA KMD unified virtual address (UVA) range query (`0x45` bytes, `nvcuda64.dll` `0x1804c5b75`).
    pub const KMD_CUDA_QUERY_UVA_RANGE: u32 = 0x0100_0113;
    /// KMD WDDM caps query (`0x34` bytes, `nvcuda64.dll` `0x1804c74bf`).
    pub const KMD_QUERY_WDDM_CAPS: u32 = 0x0100_013e;
    /// KMD TCC mode query (`0x36` bytes, `nvcuda64.dll` `0x1804c730b`).
    pub const KMD_QUERY_TCC_MODE: u32 = 0x0100_0140;
    /// CUDA KMD adapter init (`0x3c` bytes, `nvcuda64.dll` `0x1803f357e`).
    pub const KMD_CUDA_INIT_ADAPTER: u32 = 0x0100_0144;
    /// CUDA KMD GPU VA caps (`0x38` bytes, `nvcuda64.dll` `0x1803f379b`).
    pub const KMD_CUDA_QUERY_GPU_VA_CAPS: u32 = 0x0100_0145;
    /// CUDA KMD sync object alloc (`0x48` bytes, `nvcuda64.dll` `0x1803f3b57`).
    pub const KMD_CUDA_ALLOC_SYNC_OBJ: u32 = 0x0100_0146;
    /// CUDA KMD sync object free (`0x38` bytes, `nvcuda64.dll` `0x1803f3d9b`).
    pub const KMD_CUDA_FREE_SYNC_OBJ: u32 = 0x0100_0147;
    /// CUDA KMD set context attr (`0x38` bytes, `nvcuda64.dll` `0x1803f4063`).
    pub const KMD_CUDA_SET_CONTEXT_ATTR: u32 = 0x0100_0149;
    /// CUDA KMD query engine caps (`0xcc8` bytes, `nvcuda64.dll` `0x1803f41b7`).
    pub const KMD_CUDA_QUERY_ENGINE_CAPS: u32 = 0x0100_014a;
    /// CUDA KMD reserve VA (`0x3c` bytes, `nvcuda64.dll` `0x1803f4c8a`).
    pub const KMD_CUDA_RESERVE_VA: u32 = 0x0100_014d;
    /// CUDA KMD batch map op (`0x1308` bytes, `nvcuda64.dll` `0x1803f4e7c`).
    pub const KMD_CUDA_BATCH_MAP_OP: u32 = 0x0100_014e;
    /// CUDA KMD API version (`0x34` bytes, `nvcuda64.dll` `0x1803f32f3`).
    pub const KMD_CUDA_GET_API_VERSION: u32 = 0x0100_0150;
    /// CUDA KMD GPU VA query / reservation (`0x50` bytes, `nvcuda64.dll` `0x1804c70a3`).
    pub const KMD_CUDA_QUERY_VA_162: u32 = 0x0100_0162;
    /// CUDA KMD static topology (`0x404d` bytes, `nvcuda64.dll` `0x1803f54d7`).
    pub const KMD_CUDA_GET_STATIC_TOPOLOGY: u32 = 0x0100_0164;
    /// CUDA KMD register resource (`0x44` bytes, `nvcuda64.dll` `0x1804c1ef3`).
    pub const KMD_CUDA_REGISTER_RESOURCE: u32 = 0x0100_0165;
    /// CUDA KMD unregister resource (`0x44` bytes, `nvcuda64.dll` `0x1804c2039`).
    pub const KMD_CUDA_UNREGISTER_RESOURCE: u32 = 0x0100_0166;
    /// CUDA KMD P2P caps (`0x38` bytes, `nvcuda64.dll` `0x1804c1b2f`).
    pub const KMD_CUDA_GET_P2P_CAPS: u32 = 0x0100_016b;
    /// CUDA KMD acquire context (`0x38` bytes, `nvcuda64.dll` `0x1804c18af`).
    pub const KMD_CUDA_ACQUIRE_CONTEXT: u32 = 0x0100_016c;
    /// CUDA KMD release context (`0x38` bytes, `nvcuda64.dll` `0x1804c19ef`).
    pub const KMD_CUDA_RELEASE_CONTEXT: u32 = 0x0100_016d;
    /// CUDA KMD query context ID (`0x34` bytes, `nvcuda64.dll` `0x1804c6e05`).
    pub const KMD_CUDA_QUERY_CTX_ID: u32 = 0x0100_0170;
    /// CUDA KMD set context param (`0x34` bytes, `nvcuda64.dll` `0x1804c6f7b`).
    pub const KMD_CUDA_SET_CTX_PARAM: u32 = 0x0100_0171;
    /// NVML KMD query power state (`0x36` bytes, `nvml.dll` `0x18016d046`).
    pub const KMD_NVML_QUERY_POWER_STATE: u32 = 0x0100_0176;
    /// NVML KMD telemetry snapshot (`0x78` bytes, `nvml.dll` `0x18016ce0e`).
    pub const KMD_NVML_GET_TELEMETRY: u32 = 0x0100_0177;
    /// NVML KMD utilization snapshot (`0x50` bytes, `nvml.dll` `0x18016cf56`).
    pub const KMD_NVML_GET_UTILIZATION: u32 = 0x0100_017b;
    /// Common context channel / GP-FIFO info query (`0x7d` bytes, `nvdxgdmal64.dll` `0x18000acdf`).
    pub const COMMON_QUERY_CONTEXT_CHANNEL: u32 = 0x0200_0002;
    /// Common DRS / profile setting query (`0xac` bytes, `"NVDX"`, `nvoglv64.dll`).
    pub const COMMON_DRS_QUERY: u32 = 0x0200_000c;
    /// Common query event state (`0x0200_001e`, `nvcuda64.dll`).
    pub const COMMON_QUERY_EVENT_STATE: u32 = 0x0200_001e;
    /// Common process/adapter identity (`0xdc` bytes, `nvcuda64.dll` `0x1804c6505`).
    pub const COMMON_GET_PROCESS_ADAPTER_INFO: u32 = 0x0200_0026;
    /// `NVOS21_PARAMETERS` `NvRmAlloc` (`0x50` bytes = `0x30` hdr + 32B payload, `0x1804136e1`).
    pub const RM_ALLOC_NVOS21: u32 = 0x0500_0003;
    /// `NvRmConfigGet` / 20B payload (`0x44` bytes, `0x1804132f9`).
    pub const RM_CONFIG_GET: u32 = 0x0500_000B;
    /// `NVOS00_PARAMETERS` `NvRmFree` (`0x40` bytes = `0x30` hdr + 16B payload, `0x1802853a9`).
    pub const RM_FREE: u32 = 0x0500_000C;
    /// `NvRmVidHeapControl` (`0xe8` bytes, `0x180413876`).
    pub const RM_VID_HEAP_CONTROL: u32 = 0x0500_0010;
    /// `NvRmI2cAccess` (`0x50` bytes = `0x30` hdr + 32B payload, `0x180413c2b`).
    pub const RM_I2C_ACCESS: u32 = 0x0500_0016;
    /// `NvRmMapMemory` (`0x68` bytes = `0x30` hdr + 56B payload, `0x180413dc8`).
    pub const RM_MAP_MEMORY: u32 = 0x0500_0018;
    /// `NvRmMapMemoryDma` (`0x60` bytes = `0x30` hdr + 48B payload, `0x180413f56`).
    pub const RM_MAP_MEMORY_DMA: u32 = 0x0500_001B;
    /// `NvRmUnmapMemoryDma` (`0x50` bytes = `0x30` hdr + 32B payload, `0x1804140ae`).
    pub const RM_UNMAP_MEMORY_DMA: u32 = 0x0500_001C;
    /// `NvRmAllocContextDma2` (`0x68` bytes = `0x30` hdr + 56B payload, `0x180414223`).
    pub const RM_ALLOC_CONTEXT_DMA2: u32 = 0x0500_001D;
    /// `NvRmBindContextDma` (`0x40` bytes = `0x30` hdr + 16B payload, `0x180414355`).
    pub const RM_BIND_CONTEXT_DMA: u32 = 0x0500_001E;
    /// `NvRmAllocMemory64` (`0x70` bytes = `0x30` hdr + 64B payload, `0x18041448d`).
    pub const RM_ALLOC_MEMORY64: u32 = 0x0500_0020;
    /// `NVOS64_PARAMETERS` `NvRmAllocWithRights` (`0x60` bytes = `0x30` hdr + 48B `RmAlloc`, `0x1804146d9`).
    pub const RM_ALLOC_WITH_RIGHTS: u32 = 0x0500_0021;
    /// `NVOS54_PARAMETERS` `NvRmControl` (`0x50` bytes = `0x30` hdr + 32B `RmControl`, `0x180413abe`).
    pub const RM_CONTROL: u32 = 0x0500_0024;
    /// `NVOS55_PARAMETERS` `NvRmDupObject` (`0x4c` bytes = `0x30` hdr + 28B `RmDupObject`, `0x180414979`).
    pub const RM_DUP_OBJECT: u32 = 0x0500_0026;
    /// Inline-parameter `NvRmAlloc` over `D3DKMTEscape` (`0x48 + params_size`, `0x18028576d`).
    pub const RM_ALLOC_INLINE: u32 = 0x0500_002A;
    /// Inline-parameter `NvRmControl` over `D3DKMTEscape` (`0x44 + params_size`, `0x18028623c`).
    pub const RM_CONTROL_INLINE: u32 = 0x0500_002B;
    /// `NVOS57_PARAMETERS` `NvRmShare` (`0x48` bytes = `0x30` hdr + 24B `RmShare`, `0x180414b80`).
    pub const RM_SHARE: u32 = 0x0500_002C;
}

/// 32-byte `NVOS21_PARAMETERS` (`RM_ALLOC_NVOS21 = 0x05000003`) payload at `+0x30`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmAlloc21 {
    pub h_root: u32,
    pub h_parent: u32,
    pub h_new: u32,
    pub class: u32,
    pub params: u64,
    pub status: u32,
    pub _pad: u32,
}

impl Wire for RmAlloc21 {
    const SIZE: usize = 32;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_root: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            h_parent: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            h_new: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            class: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            params: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            _pad: u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes.fill(0);
        bytes[0..4].copy_from_slice(&self.h_root.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.h_parent.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.h_new.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.class.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.params.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.status.to_le_bytes());
        bytes[28..32].copy_from_slice(&self._pad.to_le_bytes());
        Ok(())
    }
}

/// 28-byte `NVOS55_PARAMETERS` (`RM_DUP_OBJECT = 0x05000026`) payload at `+0x30`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmDupObject {
    pub h_client: u32,
    pub h_parent: u32,
    pub h_object: u32,
    pub h_client_src: u32,
    pub h_object_src: u32,
    pub flags: u32,
    pub status: u32,
}

impl Wire for RmDupObject {
    const SIZE: usize = 28;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_client: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            h_parent: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            h_object: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            h_client_src: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            h_object_src: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes.fill(0);
        bytes[0..4].copy_from_slice(&self.h_client.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.h_parent.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.h_object.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.h_client_src.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.h_object_src.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.flags.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.status.to_le_bytes());
        Ok(())
    }
}

/// 24-byte `NVOS57_PARAMETERS` (`RM_SHARE = 0x0500002C`) payload at `+0x30`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmShare {
    pub h_client: u32,
    pub h_object: u32,
    pub share_policy: u64,
    pub status: u32,
    pub _pad: u32,
}

impl Wire for RmShare {
    const SIZE: usize = 24;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_client: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            h_object: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            share_policy: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            _pad: u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes.fill(0);
        bytes[0..4].copy_from_slice(&self.h_client.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.h_object.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.share_policy.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.status.to_le_bytes());
        bytes[20..24].copy_from_slice(&self._pad.to_le_bytes());
        Ok(())
    }
}

/// Live-verified `[O]` 144-byte (`0x90` B) `KMD_ADAPTER_INFO` (`0x01000001`, total `0xc0` B)
/// payload layout observed on RTX 5090 stock `621.01`:
/// - `+0x00`: decimal driver version (`62101` = `621.01 * 100`)
/// - `+0x10`: 64-byte ASCII branch string (e.g. `"r620_97-3\0"`)
/// - `+0x50`: 64-byte ASCII adapter product name (e.g. `"NVIDIA GeForce RTX 5090\0"`)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct KmdAdapterInfo {
    pub driver_version_num: u32,
    pub reserved0: [u32; 3],
    pub branch_name: [u8; 64],
    pub adapter_name: [u8; 64],
}

impl Wire for KmdAdapterInfo {
    const SIZE: usize = 0x90;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        let mut branch_name = [0u8; 64];
        branch_name.copy_from_slice(&bytes[0x10..0x50]);
        let mut adapter_name = [0u8; 64];
        adapter_name.copy_from_slice(&bytes[0x50..0x90]);
        Ok(Self {
            driver_version_num: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            reserved0: [
                u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
                u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
                u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            ],
            branch_name,
            adapter_name,
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes.fill(0);
        bytes[0x00..0x04].copy_from_slice(&self.driver_version_num.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.reserved0[0].to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.reserved0[1].to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.reserved0[2].to_le_bytes());
        bytes[0x10..0x50].copy_from_slice(&self.branch_name);
        bytes[0x50..0x90].copy_from_slice(&self.adapter_name);
        Ok(())
    }
}

/// Live-verified `[O]` 36-byte (`0x24` B) `KMD_GET_VRAM_MEMORY_INFO` (`0x01000012`, total `0x54` B)
/// payload layout observed on RTX 5090 stock `621.01`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct KmdVramMemoryInfo {
    /// `+0x00`: Total framebuffer VRAM in KiB (e.g. `33_389_568` = `32,607` MiB on RTX 5090).
    pub total_vram_kb: u32,
    /// `+0x04`: Usable framebuffer VRAM in KiB (total minus reserved).
    pub usable_vram_kb: u32,
    /// `+0x08`: Currently free framebuffer VRAM in KiB.
    pub free_vram_kb: u32,
    /// `+0x0c`: Reserved / eviction count.
    pub reserved0: u32,
    /// `+0x10`: Shared system memory limit in KiB.
    pub shared_sysmem_kb: u32,
    /// `+0x14..+0x24`: Trailing reserved dwords.
    pub reserved1: [u32; 4],
}

impl Wire for KmdVramMemoryInfo {
    const SIZE: usize = 0x24;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        let rd = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        Ok(Self {
            total_vram_kb: rd(0x00),
            usable_vram_kb: rd(0x04),
            free_vram_kb: rd(0x08),
            reserved0: rd(0x0c),
            shared_sysmem_kb: rd(0x10),
            reserved1: [rd(0x14), rd(0x18), rd(0x1c), rd(0x20)],
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes.fill(0);
        bytes[0x00..0x04].copy_from_slice(&self.total_vram_kb.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.usable_vram_kb.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.free_vram_kb.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.reserved0.to_le_bytes());
        bytes[0x10..0x14].copy_from_slice(&self.shared_sysmem_kb.to_le_bytes());
        for (i, &v) in self.reserved1.iter().enumerate() {
            let off = 0x14 + i * 4;
            bytes[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        Ok(())
    }
}

/// Live-verified `[O]` 136-byte (`0x88` B) `\\.\NvAdminDevice` `IOCTL_NV_ADMIN_ENUM_ADAPTERS`
/// (`0x08DE0004`) buffer layout observed on RTX 5090 stock `621.01`:
/// - `+0x00`: `mode` (`1` = WDDM, `2` = TCC)
/// - `+0x04`: `adapter_count`
/// - `+0x08..+0x88`: `adapter_ids[32]` (e.g. `adapter_ids[0] = 0x0600`)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct NvAdminEnumAdapters {
    pub mode: u32,
    pub adapter_count: u32,
    pub adapter_ids: [u32; 32],
}

impl Wire for NvAdminEnumAdapters {
    const SIZE: usize = 0x88;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        let rd = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        let mut adapter_ids = [0u32; 32];
        for (i, slot) in adapter_ids.iter_mut().enumerate() {
            *slot = rd(0x08 + i * 4);
        }
        Ok(Self {
            mode: rd(0x00),
            adapter_count: rd(0x04),
            adapter_ids,
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes.fill(0);
        bytes[0x00..0x04].copy_from_slice(&self.mode.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.adapter_count.to_le_bytes());
        for (i, &id) in self.adapter_ids.iter().enumerate() {
            let off = 0x08 + i * 4;
            bytes[off..off + 4].copy_from_slice(&id.to_le_bytes());
        }
        Ok(())
    }
}

/// 20-byte `NVOS13_PARAMETERS` (`RM_CONFIG_GET = 0x0500000B`, total `0x44` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmConfigGet {
    pub h_client: u32,
    pub h_device: u32,
    pub index: u32,
    pub value: u32,
    pub status: u32,
}

impl Wire for RmConfigGet {
    const SIZE: usize = 20;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_client: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            h_device: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            index: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            value: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0..4].copy_from_slice(&self.h_client.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.h_device.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.index.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.value.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.status.to_le_bytes());
        Ok(())
    }
}

/// 184-byte (`0xb8`) `NVOS32_PARAMETERS` (`RM_VID_HEAP_CONTROL = 0x05000010`, total `0xe8` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmVidHeapControl {
    pub h_root: u32,
    pub h_object_parent: u32,
    pub function: u32,
    pub h_vaspace: u32,
    pub ivc_heap_number: u16,
    pub _pad0: u16,
    pub status: u32,
    pub total: u64,
    pub free: u64,
    pub data: [u8; 144],
}

impl Wire for RmVidHeapControl {
    const SIZE: usize = 0xb8;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        let mut data = [0u8; 144];
        data.copy_from_slice(&bytes[0x28..0xb8]);
        Ok(Self {
            h_root: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            h_object_parent: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            function: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            h_vaspace: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            ivc_heap_number: u16::from_le_bytes(bytes[0x10..0x12].try_into().unwrap()),
            _pad0: u16::from_le_bytes(bytes[0x12..0x14].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[0x14..0x18].try_into().unwrap()),
            total: u64::from_le_bytes(bytes[0x18..0x20].try_into().unwrap()),
            free: u64::from_le_bytes(bytes[0x20..0x28].try_into().unwrap()),
            data,
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.h_root.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.h_object_parent.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.function.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.h_vaspace.to_le_bytes());
        bytes[0x10..0x12].copy_from_slice(&self.ivc_heap_number.to_le_bytes());
        bytes[0x12..0x14].copy_from_slice(&self._pad0.to_le_bytes());
        bytes[0x14..0x18].copy_from_slice(&self.status.to_le_bytes());
        bytes[0x18..0x20].copy_from_slice(&self.total.to_le_bytes());
        bytes[0x20..0x28].copy_from_slice(&self.free.to_le_bytes());
        bytes[0x28..0xb8].copy_from_slice(&self.data);
        Ok(())
    }
}

/// 32-byte `NVOS_I2C_ACCESS_PARAMS` (`RM_I2C_ACCESS = 0x05000016`, total `0x50` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmI2cAccess {
    pub h_client: u32,
    pub h_device: u32,
    pub param_size: u32,
    pub _pad0: u32,
    pub param_struct_ptr: u64,
    pub status: u32,
    pub _pad1: u32,
}

impl Wire for RmI2cAccess {
    const SIZE: usize = 32;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_client: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            h_device: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            param_size: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            _pad0: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            param_struct_ptr: u64::from_le_bytes(bytes[0x10..0x18].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[0x18..0x1c].try_into().unwrap()),
            _pad1: u32::from_le_bytes(bytes[0x1c..0x20].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.h_client.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.h_device.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.param_size.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self._pad0.to_le_bytes());
        bytes[0x10..0x18].copy_from_slice(&self.param_struct_ptr.to_le_bytes());
        bytes[0x18..0x1c].copy_from_slice(&self.status.to_le_bytes());
        bytes[0x1c..0x20].copy_from_slice(&self._pad1.to_le_bytes());
        Ok(())
    }
}

/// 56-byte `NVOS33_PARAMETERS` (`RM_MAP_MEMORY = 0x05000018`, total `0x68` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmMapMemory {
    pub h_client: u32,
    pub h_device: u32,
    pub h_memory: u32,
    pub h_memory_ctx: u32,
    pub offset: u64,
    pub length: u64,
    pub linear_address: u64,
    pub flags: u32,
    pub reserved: u32,
    pub status: u32,
    pub _pad: u32,
}

impl Wire for RmMapMemory {
    const SIZE: usize = 56;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_client: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            h_device: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            h_memory: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            h_memory_ctx: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            offset: u64::from_le_bytes(bytes[0x10..0x18].try_into().unwrap()),
            length: u64::from_le_bytes(bytes[0x18..0x20].try_into().unwrap()),
            linear_address: u64::from_le_bytes(bytes[0x20..0x28].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[0x28..0x2c].try_into().unwrap()),
            reserved: u32::from_le_bytes(bytes[0x2c..0x30].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[0x30..0x34].try_into().unwrap()),
            _pad: u32::from_le_bytes(bytes[0x34..0x38].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.h_client.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.h_device.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.h_memory.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.h_memory_ctx.to_le_bytes());
        bytes[0x10..0x18].copy_from_slice(&self.offset.to_le_bytes());
        bytes[0x18..0x20].copy_from_slice(&self.length.to_le_bytes());
        bytes[0x20..0x28].copy_from_slice(&self.linear_address.to_le_bytes());
        bytes[0x28..0x2c].copy_from_slice(&self.flags.to_le_bytes());
        bytes[0x2c..0x30].copy_from_slice(&self.reserved.to_le_bytes());
        bytes[0x30..0x34].copy_from_slice(&self.status.to_le_bytes());
        bytes[0x34..0x38].copy_from_slice(&self._pad.to_le_bytes());
        Ok(())
    }
}

/// 48-byte `NVOS46_PARAMETERS` (`RM_MAP_MEMORY_DMA = 0x0500001B`, total `0x60` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmMapMemoryDma {
    pub h_client: u32,
    pub h_device: u32,
    pub h_dma: u32,
    pub h_memory: u32,
    pub offset: u64,
    pub length: u64,
    pub dma_offset: u64,
    pub status: u32,
    pub flags: u32,
}

impl Wire for RmMapMemoryDma {
    const SIZE: usize = 48;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_client: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            h_device: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            h_dma: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            h_memory: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            offset: u64::from_le_bytes(bytes[0x10..0x18].try_into().unwrap()),
            length: u64::from_le_bytes(bytes[0x18..0x20].try_into().unwrap()),
            dma_offset: u64::from_le_bytes(bytes[0x20..0x28].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[0x28..0x2c].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[0x2c..0x30].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.h_client.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.h_device.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.h_dma.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.h_memory.to_le_bytes());
        bytes[0x10..0x18].copy_from_slice(&self.offset.to_le_bytes());
        bytes[0x18..0x20].copy_from_slice(&self.length.to_le_bytes());
        bytes[0x20..0x28].copy_from_slice(&self.dma_offset.to_le_bytes());
        bytes[0x28..0x2c].copy_from_slice(&self.status.to_le_bytes());
        bytes[0x2c..0x30].copy_from_slice(&self.flags.to_le_bytes());
        Ok(())
    }
}

/// 32-byte `NVOS47_PARAMETERS` (`RM_UNMAP_MEMORY_DMA = 0x0500001C`, total `0x50` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmUnmapMemoryDma {
    pub h_client: u32,
    pub h_device: u32,
    pub h_dma: u32,
    pub h_memory: u32,
    pub dma_offset: u64,
    pub status: u32,
    pub flags: u32,
}

impl Wire for RmUnmapMemoryDma {
    const SIZE: usize = 32;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_client: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            h_device: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            h_dma: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            h_memory: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            dma_offset: u64::from_le_bytes(bytes[0x10..0x18].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[0x18..0x1c].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[0x1c..0x20].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.h_client.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.h_device.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.h_dma.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.h_memory.to_le_bytes());
        bytes[0x10..0x18].copy_from_slice(&self.dma_offset.to_le_bytes());
        bytes[0x18..0x1c].copy_from_slice(&self.status.to_le_bytes());
        bytes[0x1c..0x20].copy_from_slice(&self.flags.to_le_bytes());
        Ok(())
    }
}

/// 56-byte `NVOS39_PARAMETERS` (`RM_ALLOC_CONTEXT_DMA2 = 0x0500001D`, total `0x68` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmAllocContextDma2 {
    pub h_object_parent: u32,
    pub h_sub_device: u32,
    pub h_object_new: u32,
    pub h_class: u32,
    pub flags: u32,
    pub selector: u32,
    pub h_memory: u32,
    pub _pad0: u32,
    pub offset: u64,
    pub limit: u64,
    pub status: u32,
    pub _pad1: u32,
}

impl Wire for RmAllocContextDma2 {
    const SIZE: usize = 56;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_object_parent: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            h_sub_device: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            h_object_new: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            h_class: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[0x10..0x14].try_into().unwrap()),
            selector: u32::from_le_bytes(bytes[0x14..0x18].try_into().unwrap()),
            h_memory: u32::from_le_bytes(bytes[0x18..0x1c].try_into().unwrap()),
            _pad0: u32::from_le_bytes(bytes[0x1c..0x20].try_into().unwrap()),
            offset: u64::from_le_bytes(bytes[0x20..0x28].try_into().unwrap()),
            limit: u64::from_le_bytes(bytes[0x28..0x30].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[0x30..0x34].try_into().unwrap()),
            _pad1: u32::from_le_bytes(bytes[0x34..0x38].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.h_object_parent.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.h_sub_device.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.h_object_new.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.h_class.to_le_bytes());
        bytes[0x10..0x14].copy_from_slice(&self.flags.to_le_bytes());
        bytes[0x14..0x18].copy_from_slice(&self.selector.to_le_bytes());
        bytes[0x18..0x1c].copy_from_slice(&self.h_memory.to_le_bytes());
        bytes[0x1c..0x20].copy_from_slice(&self._pad0.to_le_bytes());
        bytes[0x20..0x28].copy_from_slice(&self.offset.to_le_bytes());
        bytes[0x28..0x30].copy_from_slice(&self.limit.to_le_bytes());
        bytes[0x30..0x34].copy_from_slice(&self.status.to_le_bytes());
        bytes[0x34..0x38].copy_from_slice(&self._pad1.to_le_bytes());
        Ok(())
    }
}

/// 16-byte `NVOS49_PARAMETERS` (`RM_BIND_CONTEXT_DMA = 0x0500001E`, total `0x40` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmBindContextDma {
    pub h_client: u32,
    pub h_channel: u32,
    pub h_ctx_dma: u32,
    pub status: u32,
}

impl Wire for RmBindContextDma {
    const SIZE: usize = 16;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_client: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            h_channel: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            h_ctx_dma: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.h_client.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.h_channel.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.h_ctx_dma.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.status.to_le_bytes());
        Ok(())
    }
}

/// 64-byte `NVOS02_PARAMETERS` (`RM_ALLOC_MEMORY64 = 0x05000020`, total `0x70` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmAllocMemory64 {
    pub h_root: u32,
    pub h_object_parent: u32,
    pub h_object_new: u32,
    pub h_class: u32,
    pub flags: u32,
    pub _pad0: u32,
    pub p_memory: u64,
    pub limit: u64,
    pub reserved0: u64,
    pub reserved1: u64,
    pub status: u32,
    pub _pad1: u32,
}

impl Wire for RmAllocMemory64 {
    const SIZE: usize = 64;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_root: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            h_object_parent: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            h_object_new: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            h_class: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[0x10..0x14].try_into().unwrap()),
            _pad0: u32::from_le_bytes(bytes[0x14..0x18].try_into().unwrap()),
            p_memory: u64::from_le_bytes(bytes[0x18..0x20].try_into().unwrap()),
            limit: u64::from_le_bytes(bytes[0x20..0x28].try_into().unwrap()),
            reserved0: u64::from_le_bytes(bytes[0x28..0x30].try_into().unwrap()),
            reserved1: u64::from_le_bytes(bytes[0x30..0x38].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[0x38..0x3c].try_into().unwrap()),
            _pad1: u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.h_root.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.h_object_parent.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.h_object_new.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.h_class.to_le_bytes());
        bytes[0x10..0x14].copy_from_slice(&self.flags.to_le_bytes());
        bytes[0x14..0x18].copy_from_slice(&self._pad0.to_le_bytes());
        bytes[0x18..0x20].copy_from_slice(&self.p_memory.to_le_bytes());
        bytes[0x20..0x28].copy_from_slice(&self.limit.to_le_bytes());
        bytes[0x28..0x30].copy_from_slice(&self.reserved0.to_le_bytes());
        bytes[0x30..0x38].copy_from_slice(&self.reserved1.to_le_bytes());
        bytes[0x38..0x3c].copy_from_slice(&self.status.to_le_bytes());
        bytes[0x3c..0x40].copy_from_slice(&self._pad1.to_le_bytes());
        Ok(())
    }
}

/// 24-byte (`0x18`) fixed header for `RM_ALLOC_INLINE` (`0x0500002A`, followed by `params_size` inline bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmAllocInlineHeader {
    pub h_root: u32,
    pub h_parent: u32,
    pub h_new: u32,
    pub class: u32,
    pub params_size: u32,
    pub status: u32,
}

impl Wire for RmAllocInlineHeader {
    const SIZE: usize = 24;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_root: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            h_parent: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            h_new: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            class: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            params_size: u32::from_le_bytes(bytes[0x10..0x14].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[0x14..0x18].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.h_root.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.h_parent.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.h_new.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.class.to_le_bytes());
        bytes[0x10..0x14].copy_from_slice(&self.params_size.to_le_bytes());
        bytes[0x14..0x18].copy_from_slice(&self.status.to_le_bytes());
        Ok(())
    }
}

/// 20-byte (`0x14`) fixed header for `RM_CONTROL_INLINE` (`0x0500002B`, followed by `params_size` inline bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RmControlInlineHeader {
    pub h_client: u32,
    pub h_object: u32,
    pub cmd: u32,
    pub params_size: u32,
    pub status: u32,
}

impl Wire for RmControlInlineHeader {
    const SIZE: usize = 20;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            h_client: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            h_object: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            cmd: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            params_size: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[0x10..0x14].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.h_client.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.h_object.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.cmd.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.params_size.to_le_bytes());
        bytes[0x10..0x14].copy_from_slice(&self.status.to_le_bytes());
        Ok(())
    }
}

/// High-byte escape namespace categories observed across 57 opcodes in `621.47` `nvcuda64.dll`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EscapeCategory {
    /// `0x0100_xxxx` ?????????????????? KMD / WDDM adapter & allocation escapes (37 opcodes in `nvcuda64.dll`).
    Kmd,
    /// `0x0200_xxxx` ?????????????????? Common shared escapes (2 opcodes in `nvcuda64.dll`).
    Common,
    /// `0x0500_xxxx` ?????????????????? RM API escapes (18 opcodes in `nvcuda64.dll`).
    Rm,
    /// Unrecognized category.
    Unknown(u8),
}

impl EscapeCategory {
    pub const fn from_escape_id(escape_id: u32) -> Self {
        match (escape_id >> 24) as u8 {
            0x01 => Self::Kmd,
            0x02 => Self::Common,
            0x05 => Self::Rm,
            other => Self::Unknown(other),
        }
    }
}

/// REA-verified 48-byte (`0x30`) NVIDIA Windows private escape header shared by
/// WDDM `D3DKMTEscape` and `\\.\NvAdminDevice` `DeviceIoControl(0x08DE0008)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct NvlEscapeHeader {
    /// `+0x00`: `NVL_ESC_SIGNATURE` (`0x4E564441`)
    pub signature: u32,
    /// `+0x04`: `NVL_ESC_VERSION_1_2` (`0x00010002`)
    pub version: u32,
    /// `+0x08`: Total escape packet size in bytes (`>= 0x30`)
    pub size: u32,
    /// `+0x0c`: `NVL_ESC_CLIENT_SIGNATURE` (`0x4E562A2A`)
    pub client_signature: u32,
    /// `+0x10`: Escape opcode (`0x0100xxxx` / `0x0200xxxx` / `0x0500xxxx`)
    pub escape_id: u32,
    /// `+0x14..+0x1f`: Requestor mode followed by two reserved fields
    pub reserved0: [u32; 3],
    /// `+0x20`: Preserved context/GPU selector (`nvcuda64.dll` `0x180283f74`)
    pub context_id: u32,
    /// `+0x24..+0x2f`: Reserved/status tail
    pub reserved1: [u32; 3],
}

impl NvlEscapeHeader {
    pub const fn is_valid_signature(&self) -> bool {
        // 621.01, 14192d4d0..53f. These are the distinct tags in the
        // twelve section records. A wildcard is also a specific tag.
        self.signature == NVL_ESC_SIGNATURE
            && matches!(
                self.client_signature,
                NVL_ESC_CLIENT_SIGNATURE | 0x4E56_4458 | 0x4E56_474C | 0x4E56_4350
            )
    }

    pub const fn category(&self) -> EscapeCategory {
        EscapeCategory::from_escape_id(self.escape_id)
    }
}

impl Wire for NvlEscapeHeader {
    const SIZE: usize = NVL_ESC_HEADER_BYTES;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            signature: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            version: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            size: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            client_signature: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            escape_id: u32::from_le_bytes(bytes[0x10..0x14].try_into().unwrap()),
            reserved0: [
                u32::from_le_bytes(bytes[0x14..0x18].try_into().unwrap()),
                u32::from_le_bytes(bytes[0x18..0x1c].try_into().unwrap()),
                u32::from_le_bytes(bytes[0x1c..0x20].try_into().unwrap()),
            ],
            context_id: u32::from_le_bytes(bytes[0x20..0x24].try_into().unwrap()),
            reserved1: [
                u32::from_le_bytes(bytes[0x24..0x28].try_into().unwrap()),
                u32::from_le_bytes(bytes[0x28..0x2c].try_into().unwrap()),
                u32::from_le_bytes(bytes[0x2c..0x30].try_into().unwrap()),
            ],
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes.fill(0);
        bytes[0x00..0x04].copy_from_slice(&self.signature.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.version.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.size.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.client_signature.to_le_bytes());
        bytes[0x10..0x14].copy_from_slice(&self.escape_id.to_le_bytes());
        for (i, v) in self.reserved0.iter().enumerate() {
            bytes[0x14 + i * 4..0x18 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        bytes[0x20..0x24].copy_from_slice(&self.context_id.to_le_bytes());
        for (i, v) in self.reserved1.iter().enumerate() {
            bytes[0x24 + i * 4..0x28 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        Ok(())
    }
}

/// REA-verified 12-byte prefix wrapping `NvlEscapeHeader` on `\\.\NvAdminDevice`
/// `DeviceIoControl(IOCTL_NV_ADMIN_ESCAPE = 0x08DE0008)` (`nvcuda64.dll` `0x180285161..0x1802851cb`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct NvAdminIoctlHeader {
    pub adapter_id: u32,
    pub flags: u32,
    pub escape_size: u32,
}

impl Wire for NvAdminIoctlHeader {
    const SIZE: usize = 12;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            adapter_id: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            escape_size: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes.fill(0);
        bytes[0..4].copy_from_slice(&self.adapter_id.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.flags.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.escape_size.to_le_bytes());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Internal clean-room diagnostic escape header (`NVWN`)
// ---------------------------------------------------------------------------

pub const NVWIN_ESCAPE_MAGIC: u32 = u32::from_le_bytes(*b"NVWN");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum NativeEscapeOp {
    QueryVersion = 1,
    QueryChipIdentity = 2,
    RmAlloc = 3,
    RmControl = 4,
    RmFree = 5,
}

impl NativeEscapeOp {
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::QueryVersion),
            2 => Some(Self::QueryChipIdentity),
            3 => Some(Self::RmAlloc),
            4 => Some(Self::RmControl),
            5 => Some(Self::RmFree),
            _ => None,
        }
    }
}

/// 16-byte wire header for `nvdriver-windows` internal diagnostic escapes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct EscapeHeader {
    pub magic: u32,
    pub op: u32,
    pub payload_size: u32,
    pub status: u32,
}

impl Wire for EscapeHeader {
    const SIZE: usize = 16;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            magic: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            op: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            payload_size: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes.fill(0);
        bytes[0..4].copy_from_slice(&self.magic.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.op.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.payload_size.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.status.to_le_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    #[test]
    fn registration_versions_match_the_26100_header_and_r620_dispatcher() {
        assert_eq!(
            [
                DXGKDDI_INTERFACE_VERSION_WDDM2_0,
                DXGKDDI_INTERFACE_VERSION_WDDM2_4,
                DXGKDDI_INTERFACE_VERSION_WDDM2_5,
                DXGKDDI_INTERFACE_VERSION_WDDM2_6,
                DXGKDDI_INTERFACE_VERSION_WDDM2_7,
                DXGKDDI_INTERFACE_VERSION_WDDM3_0,
                DXGKDDI_INTERFACE_VERSION_WDDM3_1,
                DXGKDDI_INTERFACE_VERSION_WDDM3_2
            ],
            [0x5023, 0x9006, 0xa00b, 0xb004, 0xc004, 0xf003, 0x10004, 0x11007]
        );
        assert_eq!(
            [
                DXGKDDI_INTERFACE_VERSION_WDDM2_8,
                DXGKDDI_INTERFACE_VERSION_WDDM2_9
            ],
            [0xd001, 0xe003]
        );
        for v in [
            0xc004,
            0xd001,
            0xe003,
            0xf003,
            0x10004,
            0x11007,
            0x11008,
            u32::MAX,
        ] {
            assert!(is_supported_dxgk_interface_version(v));
        }
        for v in [0xb001, 0xc003, 0x10003, 0x11006] {
            assert!(!is_supported_dxgk_interface_version(v));
        }
    }

    #[test]
    fn wddm_and_rea_escape_layouts() {
        assert!(is_supported_dxgk_interface_version(
            DXGKDDI_INTERFACE_VERSION_WDDM3_2
        ));
        assert!(is_supported_dxgk_interface_version(0x11008));
        assert!(!is_supported_dxgk_interface_version(0x10002)); // pre-REA wrong guess

        assert_eq!(size_of::<PciResourceBar>(), 24);
        assert_eq!(align_of::<PciResourceBar>(), 8);
        assert_eq!(offset_of!(PciResourceBar, bar_index), 0);
        assert_eq!(offset_of!(PciResourceBar, flags), 4);
        assert_eq!(offset_of!(PciResourceBar, physical_address), 8);
        assert_eq!(offset_of!(PciResourceBar, size), 16);

        assert_eq!(size_of::<NvlEscapeHeader>(), 0x30);
        assert_eq!(align_of::<NvlEscapeHeader>(), 4);
        assert_eq!(offset_of!(NvlEscapeHeader, signature), 0x00);
        assert_eq!(offset_of!(NvlEscapeHeader, version), 0x04);
        assert_eq!(offset_of!(NvlEscapeHeader, size), 0x08);
        assert_eq!(offset_of!(NvlEscapeHeader, client_signature), 0x0c);
        assert_eq!(offset_of!(NvlEscapeHeader, escape_id), 0x10);
        assert_eq!(offset_of!(NvlEscapeHeader, context_id), 0x20);

        let nvl = NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: 0x50,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: 0x0500_0003,
            reserved0: [0; 3],
            context_id: 0x1234,
            reserved1: [0; 3],
        };
        assert!(nvl.is_valid_signature());
        assert_eq!(nvl.category(), EscapeCategory::Rm);
        let mut raw_nvl = [0u8; NvlEscapeHeader::SIZE];
        nvl.encode(&mut raw_nvl).unwrap();
        assert_eq!(NvlEscapeHeader::decode(&raw_nvl).unwrap(), nvl);

        assert_eq!(size_of::<NvAdminIoctlHeader>(), 12);
        let adm = NvAdminIoctlHeader {
            adapter_id: 1,
            flags: 0,
            escape_size: 0x50,
        };
        let mut raw_adm = [0u8; NvAdminIoctlHeader::SIZE];
        adm.encode(&mut raw_adm).unwrap();
        assert_eq!(NvAdminIoctlHeader::decode(&raw_adm).unwrap(), adm);

        assert_eq!(size_of::<EscapeHeader>(), 16);
        let hdr = EscapeHeader {
            magic: NVWIN_ESCAPE_MAGIC,
            op: NativeEscapeOp::QueryChipIdentity as u32,
            payload_size: 0,
            status: 0,
        };
        let mut raw = [0u8; EscapeHeader::SIZE];
        hdr.encode(&mut raw).unwrap();
        assert_eq!(EscapeHeader::decode(&raw).unwrap(), hdr);
    }

    #[test]
    fn wave5_rm_0500_and_kmd_adapter_info_layouts_and_roundtrips() {
        assert_eq!(size_of::<KmdAdapterInfo>(), 0x90);
        assert_eq!(offset_of!(KmdAdapterInfo, driver_version_num), 0x00);
        assert_eq!(offset_of!(KmdAdapterInfo, branch_name), 0x10);
        assert_eq!(offset_of!(KmdAdapterInfo, adapter_name), 0x50);
        assert_eq!(size_of::<KmdVramMemoryInfo>(), 0x24);
        assert_eq!(offset_of!(KmdVramMemoryInfo, total_vram_kb), 0x00);
        assert_eq!(offset_of!(KmdVramMemoryInfo, usable_vram_kb), 0x04);
        assert_eq!(offset_of!(KmdVramMemoryInfo, free_vram_kb), 0x08);
        assert_eq!(offset_of!(KmdVramMemoryInfo, shared_sysmem_kb), 0x10);
        assert_eq!(size_of::<NvAdminEnumAdapters>(), 0x88);
        assert_eq!(offset_of!(NvAdminEnumAdapters, mode), 0x00);
        assert_eq!(offset_of!(NvAdminEnumAdapters, adapter_count), 0x04);
        assert_eq!(offset_of!(NvAdminEnumAdapters, adapter_ids), 0x08);

        assert_eq!(size_of::<RmConfigGet>(), 20);
        assert_eq!(offset_of!(RmConfigGet, value), 0x0c);
        assert_eq!(offset_of!(RmConfigGet, status), 0x10);

        assert_eq!(size_of::<RmVidHeapControl>(), 0xb8);
        assert_eq!(offset_of!(RmVidHeapControl, status), 0x14);
        assert_eq!(offset_of!(RmVidHeapControl, total), 0x18);
        assert_eq!(offset_of!(RmVidHeapControl, free), 0x20);

        assert_eq!(size_of::<RmI2cAccess>(), 32);
        assert_eq!(offset_of!(RmI2cAccess, param_size), 0x08);
        assert_eq!(offset_of!(RmI2cAccess, param_struct_ptr), 0x10);
        assert_eq!(offset_of!(RmI2cAccess, status), 0x18);

        assert_eq!(size_of::<RmMapMemory>(), 56);
        assert_eq!(offset_of!(RmMapMemory, offset), 0x10);
        assert_eq!(offset_of!(RmMapMemory, linear_address), 0x20);
        assert_eq!(offset_of!(RmMapMemory, status), 0x30);

        assert_eq!(size_of::<RmMapMemoryDma>(), 48);
        assert_eq!(offset_of!(RmMapMemoryDma, offset), 0x10);
        assert_eq!(offset_of!(RmMapMemoryDma, dma_offset), 0x20);
        assert_eq!(offset_of!(RmMapMemoryDma, status), 0x28);

        assert_eq!(size_of::<RmUnmapMemoryDma>(), 32);
        assert_eq!(offset_of!(RmUnmapMemoryDma, dma_offset), 0x10);
        assert_eq!(offset_of!(RmUnmapMemoryDma, status), 0x18);

        assert_eq!(size_of::<RmAllocContextDma2>(), 56);
        assert_eq!(offset_of!(RmAllocContextDma2, h_memory), 0x18);
        assert_eq!(offset_of!(RmAllocContextDma2, offset), 0x20);
        assert_eq!(offset_of!(RmAllocContextDma2, status), 0x30);

        assert_eq!(size_of::<RmBindContextDma>(), 16);
        assert_eq!(offset_of!(RmBindContextDma, status), 0x0c);

        assert_eq!(size_of::<RmAllocMemory64>(), 64);
        assert_eq!(offset_of!(RmAllocMemory64, p_memory), 0x18);
        assert_eq!(offset_of!(RmAllocMemory64, limit), 0x20);
        assert_eq!(offset_of!(RmAllocMemory64, status), 0x38);

        assert_eq!(size_of::<RmAllocInlineHeader>(), 24);
        assert_eq!(offset_of!(RmAllocInlineHeader, params_size), 0x10);
        assert_eq!(offset_of!(RmAllocInlineHeader, status), 0x14);

        assert_eq!(size_of::<RmControlInlineHeader>(), 20);
        assert_eq!(offset_of!(RmControlInlineHeader, params_size), 0x0c);
        assert_eq!(offset_of!(RmControlInlineHeader, status), 0x10);

        // Roundtrip spot checks
        let dma = RmMapMemoryDma {
            h_client: 1,
            h_device: 2,
            h_dma: 3,
            h_memory: 4,
            offset: 0x1000,
            length: 0x2000,
            dma_offset: 0x1_0000_0000,
            status: 0,
            flags: 0x10,
        };
        let mut b48 = [0u8; RmMapMemoryDma::SIZE];
        dma.encode(&mut b48).unwrap();
        assert_eq!(RmMapMemoryDma::decode(&b48).unwrap(), dma);

        let inline_ctrl = RmControlInlineHeader {
            h_client: 0xc1d0_0001,
            h_object: 0x2080_0001,
            cmd: 0x2080_0102,
            params_size: 16,
            status: 0,
        };
        let mut b20 = [0u8; RmControlInlineHeader::SIZE];
        inline_ctrl.encode(&mut b20).unwrap();
        assert_eq!(RmControlInlineHeader::decode(&b20).unwrap(), inline_ctrl);
    }

    #[test]
    fn wave10_kmd_and_common_escape_layouts_and_roundtrips() {
        assert_eq!(size_of::<KmdDriverVersion>(), 0x24);
        assert_eq!(offset_of!(KmdDriverVersion, branch_major), 0x00);
        assert_eq!(offset_of!(KmdDriverVersion, driver_string), 0x10);
        let ver = KmdDriverVersion {
            branch_major: 621,
            branch_minor: 47,
            wddm_version: 0x3300,
            flags: 1,
            driver_string: *b"621.47\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        };
        let mut raw_v = [0u8; KmdDriverVersion::SIZE];
        ver.encode(&mut raw_v).unwrap();
        assert_eq!(KmdDriverVersion::decode(&raw_v).unwrap(), ver);

        assert_eq!(size_of::<KmdNvmlTelemetry>(), 0x48);
        assert_eq!(offset_of!(KmdNvmlTelemetry, temp_c), 0x00);
        assert_eq!(offset_of!(KmdNvmlTelemetry, power_mw), 0x04);
        assert_eq!(offset_of!(KmdNvmlTelemetry, fan_pct), 0x08);
        assert_eq!(offset_of!(KmdNvmlTelemetry, sm_clock_mhz), 0x0c);
        let tel = KmdNvmlTelemetry {
            temp_c: 38,
            power_mw: 42_000,
            fan_pct: 30,
            sm_clock_mhz: 2407,
            mem_clock_mhz: 14000,
            power_limit_mw: 575_000,
            pcie_gen: 5,
            pcie_width: 16,
            vram_used_mb: 512,
            vram_total_mb: 32768,
            pstate: 0,
            ecc_errors: 0,
            reserved: [0; 6],
        };
        let mut raw_t = [0u8; KmdNvmlTelemetry::SIZE];
        tel.encode(&mut raw_t).unwrap();
        assert_eq!(KmdNvmlTelemetry::decode(&raw_t).unwrap(), tel);

        assert_eq!(size_of::<KmdNvmlUtilization>(), 0x20);
        let util = KmdNvmlUtilization {
            gpu_pct: 12,
            mem_pct: 8,
            enc_pct: 0,
            dec_pct: 0,
            nvenc_sessions_max: 0xFFFF,
            status: 0,
            reserved: [0; 2],
        };
        let mut raw_u = [0u8; KmdNvmlUtilization::SIZE];
        util.encode(&mut raw_u).unwrap();
        assert_eq!(KmdNvmlUtilization::decode(&raw_u).unwrap(), util);

        assert_eq!(size_of::<KmdCudaSyncObj>(), 0x18);
        assert_eq!(size_of::<KmdCudaP2pCaps>(), 0x08);
        assert_eq!(size_of::<CommonProcessAdapterInfo>(), 0xac);
    }

    #[test]
    fn wave12_umd_private_data_and_query_adapter_info_codecs() {
        assert_eq!(size_of::<UmdPrivateAllocData>(), 0x28);
        let a = UmdPrivateAllocData {
            magic: NVL_ESC_SIGNATURE,
            umd_kind: UmdClientKind::Direct3D12 as u32,
            size_bytes: 0x10_0000,
            width: 3840,
            height: 2160,
            pitch: 15360,
            format: 28,
            flags: 0x3,
            prefer_vram: 1,
        };
        let mut raw_a = [0u8; UmdPrivateAllocData::SIZE];
        a.encode(&mut raw_a).unwrap();
        assert_eq!(UmdPrivateAllocData::decode(&raw_a).unwrap(), a);

        assert_eq!(size_of::<QueryGpuMmuCaps>(), 0x18);
        let mmu = QueryGpuMmuCaps {
            flags: 0x11,
            page_table_update_mode: 0,
            va_bit_count: 48,
            leaf_page_table_size_64k: 0x1000,
            page_table_level_count: 4,
            legacy_behaviors: 0,
        };
        let mut raw_m = [0u8; QueryGpuMmuCaps::SIZE];
        mmu.encode(&mut raw_m).unwrap();
        assert_eq!(QueryGpuMmuCaps::decode(&raw_m).unwrap(), mmu);
    }

    #[test]
    fn wave16_wddm24_qai_and_client_signatures() {
        assert!(is_supported_dxgk_interface_version(
            DXGKDDI_INTERFACE_VERSION_WDDM2_4
        ));
        assert_eq!(
            QueryAdapterInfoType::from_raw(19),
            Some(QueryAdapterInfoType::QueryColorimetryOverrides)
        );
        assert_eq!(
            QueryAdapterInfoType::from_raw(24),
            Some(QueryAdapterInfoType::NodePerfData)
        );
        assert_eq!(
            QueryAdapterInfoType::from_raw(25),
            Some(QueryAdapterInfoType::AdapterPerfData)
        );
        assert_eq!(
            QueryAdapterInfoType::from_raw(26),
            Some(QueryAdapterInfoType::AdapterPerfDataCaps)
        );
        assert_eq!(
            QueryAdapterInfoType::from_raw(47),
            Some(QueryAdapterInfoType::Wddm64BitOnlyCaps)
        );
        for sig in [NVL_ESC_CLIENT_SIGNATURE, 0x4E56_4458, 0x4E56_474C] {
            let h = NvlEscapeHeader {
                signature: NVL_ESC_SIGNATURE,
                version: NVL_ESC_VERSION_1_2,
                size: 0x45,
                client_signature: sig,
                escape_id: esc_id::KMD_CUDA_QUERY_UVA_RANGE,
                reserved0: [0; 3],
                context_id: 0,
                reserved1: [0; 3],
            };
            assert!(h.is_valid_signature());
        }
    }
}

/// User-mode driver client family tagging `CreateAllocation` / `CreateContext` private driver data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum UmdClientKind {
    Direct3D9 = 1,
    Direct3D11 = 2,
    Direct3D12 = 3,
    Vulkan = 4,
    OpenGl = 5,
    Cuda = 6,
    Nvenc = 7,
}

/// Clean-room UMD `CreateAllocation` private driver data codec (`0x28` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct UmdPrivateAllocData {
    pub magic: u32,
    pub umd_kind: u32,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
    pub flags: u32,
    pub prefer_vram: u32,
}

impl Wire for UmdPrivateAllocData {
    const SIZE: usize = 0x28;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        let rd = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        Ok(Self {
            magic: rd(0x00),
            umd_kind: rd(0x04),
            size_bytes: u64::from_le_bytes(bytes[0x08..0x10].try_into().unwrap()),
            width: rd(0x10),
            height: rd(0x14),
            pitch: rd(0x18),
            format: rd(0x1c),
            flags: rd(0x20),
            prefer_vram: rd(0x24),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.magic.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.umd_kind.to_le_bytes());
        bytes[0x08..0x10].copy_from_slice(&self.size_bytes.to_le_bytes());
        bytes[0x10..0x14].copy_from_slice(&self.width.to_le_bytes());
        bytes[0x14..0x18].copy_from_slice(&self.height.to_le_bytes());
        bytes[0x18..0x1c].copy_from_slice(&self.pitch.to_le_bytes());
        bytes[0x1c..0x20].copy_from_slice(&self.format.to_le_bytes());
        bytes[0x20..0x24].copy_from_slice(&self.flags.to_le_bytes());
        bytes[0x24..0x28].copy_from_slice(&self.prefer_vram.to_le_bytes());
        Ok(())
    }
}

/// Exact WDK `DXGK_GPUMMUCAPS` (`DXGKQAITYPE_GPUMMUCAPS = 13`, `0x18` B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct QueryGpuMmuCaps {
    /// `+0x00`: `ReadOnlyMemorySupported (0x1) | CacheCoherentMemorySupported (0x10)`
    pub flags: u32,
    /// `+0x04`: `DXGK_PAGETABLEUPDATEMODE` (`0` = `CPU_VIRTUAL`)
    pub page_table_update_mode: u32,
    /// `+0x08`: `VirtualAddressBitCount` (`48` for 4-level 4 KiB paging)
    pub va_bit_count: u32,
    /// `+0x0c`: `LeafPageTableSizeFor64KPagesInBytes` (`0x1000`)
    pub leaf_page_table_size_64k: u32,
    /// `+0x10`: `PageTableLevelCount` (`4`)
    pub page_table_level_count: u32,
    /// `+0x14`: `LegacyBehaviors`
    pub legacy_behaviors: u32,
}

impl Wire for QueryGpuMmuCaps {
    const SIZE: usize = 0x18;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        let rd = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        Ok(Self {
            flags: rd(0x00),
            page_table_update_mode: rd(0x04),
            va_bit_count: rd(0x08),
            leaf_page_table_size_64k: rd(0x0c),
            page_table_level_count: rd(0x10),
            legacy_behaviors: rd(0x14),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        let vals = [
            self.flags,
            self.page_table_update_mode,
            self.va_bit_count,
            self.leaf_page_table_size_64k,
            self.page_table_level_count,
            self.legacy_behaviors,
        ];
        for (i, v) in vals.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        Ok(())
    }
}

/// `0x01000012` (`KMD_GET_DRIVER_VERSION`, `0x54` total = `0x30` hdr + `0x24` payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct KmdDriverVersion {
    pub branch_major: u32,
    pub branch_minor: u32,
    pub wddm_version: u32,
    pub flags: u32,
    pub driver_string: [u8; 20],
}

impl Wire for KmdDriverVersion {
    const SIZE: usize = 0x24;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        let mut s = [0u8; 20];
        s.copy_from_slice(&bytes[0x10..0x24]);
        Ok(Self {
            branch_major: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            branch_minor: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            wddm_version: u32::from_le_bytes(bytes[0x08..0x0c].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[0x0c..0x10].try_into().unwrap()),
            driver_string: s,
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.branch_major.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.branch_minor.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.wddm_version.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.flags.to_le_bytes());
        bytes[0x10..0x24].copy_from_slice(&self.driver_string);
        Ok(())
    }
}

/// `0x01000146` (`KMD_CUDA_ALLOC_SYNC_OBJ`, `0x48` total = `0x30` hdr + `0x18` payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct KmdCudaSyncObj {
    pub sync_handle: u32,
    pub flags: u32,
    pub fence_gpu_va: u64,
    pub initial_value: u64,
}

impl Wire for KmdCudaSyncObj {
    const SIZE: usize = 0x18;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            sync_handle: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
            fence_gpu_va: u64::from_le_bytes(bytes[0x08..0x10].try_into().unwrap()),
            initial_value: u64::from_le_bytes(bytes[0x10..0x18].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.sync_handle.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.flags.to_le_bytes());
        bytes[0x08..0x10].copy_from_slice(&self.fence_gpu_va.to_le_bytes());
        bytes[0x10..0x18].copy_from_slice(&self.initial_value.to_le_bytes());
        Ok(())
    }
}

/// `0x0100016b` (`KMD_CUDA_GET_P2P_CAPS`, `0x38` total = `0x30` hdr + `0x08` payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct KmdCudaP2pCaps {
    pub peer_gpu_id: u32,
    pub p2p_caps_mask: u32,
}

impl Wire for KmdCudaP2pCaps {
    const SIZE: usize = 0x08;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        Ok(Self {
            peer_gpu_id: u32::from_le_bytes(bytes[0x00..0x04].try_into().unwrap()),
            p2p_caps_mask: u32::from_le_bytes(bytes[0x04..0x08].try_into().unwrap()),
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.peer_gpu_id.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.p2p_caps_mask.to_le_bytes());
        Ok(())
    }
}

/// `0x01000177` (`KMD_NVML_GET_TELEMETRY`, `0x78` total = `0x30` hdr + `0x48` payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct KmdNvmlTelemetry {
    pub temp_c: u32,
    pub power_mw: u32,
    pub fan_pct: u32,
    pub sm_clock_mhz: u32,
    pub mem_clock_mhz: u32,
    pub power_limit_mw: u32,
    pub pcie_gen: u32,
    pub pcie_width: u32,
    pub vram_used_mb: u32,
    pub vram_total_mb: u32,
    pub pstate: u32,
    pub ecc_errors: u32,
    pub reserved: [u32; 6],
}

impl Wire for KmdNvmlTelemetry {
    const SIZE: usize = 0x48;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        let rd = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        Ok(Self {
            temp_c: rd(0x00),
            power_mw: rd(0x04),
            fan_pct: rd(0x08),
            sm_clock_mhz: rd(0x0c),
            mem_clock_mhz: rd(0x10),
            power_limit_mw: rd(0x14),
            pcie_gen: rd(0x18),
            pcie_width: rd(0x1c),
            vram_used_mb: rd(0x20),
            vram_total_mb: rd(0x24),
            pstate: rd(0x28),
            ecc_errors: rd(0x2c),
            reserved: [rd(0x30), rd(0x34), rd(0x38), rd(0x3c), rd(0x40), rd(0x44)],
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        let vals = [
            self.temp_c,
            self.power_mw,
            self.fan_pct,
            self.sm_clock_mhz,
            self.mem_clock_mhz,
            self.power_limit_mw,
            self.pcie_gen,
            self.pcie_width,
            self.vram_used_mb,
            self.vram_total_mb,
            self.pstate,
            self.ecc_errors,
            self.reserved[0],
            self.reserved[1],
            self.reserved[2],
            self.reserved[3],
            self.reserved[4],
            self.reserved[5],
        ];
        for (i, v) in vals.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        Ok(())
    }
}

/// `0x0100017b` (`KMD_NVML_GET_UTILIZATION`, `0x50` total = `0x30` hdr + `0x20` payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct KmdNvmlUtilization {
    pub gpu_pct: u32,
    pub mem_pct: u32,
    pub enc_pct: u32,
    pub dec_pct: u32,
    pub nvenc_sessions_max: u32,
    pub status: u32,
    pub reserved: [u32; 2],
}

impl Wire for KmdNvmlUtilization {
    const SIZE: usize = 0x20;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        let rd = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        Ok(Self {
            gpu_pct: rd(0x00),
            mem_pct: rd(0x04),
            enc_pct: rd(0x08),
            dec_pct: rd(0x0c),
            nvenc_sessions_max: rd(0x10),
            status: rd(0x14),
            reserved: [rd(0x18), rd(0x1c)],
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        let vals = [
            self.gpu_pct,
            self.mem_pct,
            self.enc_pct,
            self.dec_pct,
            self.nvenc_sessions_max,
            self.status,
            self.reserved[0],
            self.reserved[1],
        ];
        for (i, v) in vals.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        Ok(())
    }
}

/// `0x02000026` (`COMMON_GET_PROCESS_ADAPTER_INFO`, `0xdc` total = `0x30` hdr + `0xac` payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct CommonProcessAdapterInfo {
    pub adapter_id: u32,
    pub gpu_id: u32,
    pub chip_id: u32,
    pub wddm_version: u32,
    pub flags: u32,
    pub reserved: [u32; 38],
}

impl Wire for CommonProcessAdapterInfo {
    const SIZE: usize = 0xac;

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        check(bytes, Self::SIZE)?;
        let rd = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        let mut reserved = [0u32; 38];
        for (i, slot) in reserved.iter_mut().enumerate() {
            *slot = rd(0x14 + i * 4);
        }
        Ok(Self {
            adapter_id: rd(0x00),
            gpu_id: rd(0x04),
            chip_id: rd(0x08),
            wddm_version: rd(0x0c),
            flags: rd(0x10),
            reserved,
        })
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> {
        check(bytes, Self::SIZE)?;
        bytes[0x00..0x04].copy_from_slice(&self.adapter_id.to_le_bytes());
        bytes[0x04..0x08].copy_from_slice(&self.gpu_id.to_le_bytes());
        bytes[0x08..0x0c].copy_from_slice(&self.chip_id.to_le_bytes());
        bytes[0x0c..0x10].copy_from_slice(&self.wddm_version.to_le_bytes());
        bytes[0x10..0x14].copy_from_slice(&self.flags.to_le_bytes());
        for (i, v) in self.reserved.iter().enumerate() {
            bytes[0x14 + i * 4..0x18 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// WDK 10.0.26100.0 VidPn / present / display DDI argument structures (Phase 2 prep)
//
// Provenance:
// - All `D3DKMDT_*` / `D3DDDI_*` member types are cross-checked against the REAL
//   on-host WDK headers `C:\Program Files (x86)\Windows Kits\10\Include\10.0.26100.0\
//   shared\d3dkmdt.h` and `shared\d3dukmdt.h` (cited per item as `d3dkmdt.h:L` /
//   `d3dukmdt.h:L`).
// - The `DXGKARG_*` / `DXGK_*` wrappers live in the km-only headers `km\d3dkmddi.h`
//   / `km\dispmprt.h`, which are NOT installed on this host (user-mode SDK only;
//   no `km\` tree). Their layouts are taken from the public Microsoft WDK
//   10.0.26100.0 header definitions as published on learn.microsoft.com (full
//   syntax blocks) and cross-checked against repo REA
//   (`analysis/closed-driver-621/wddm-vidpn-display.md`, `parity.md:1067-1086`)
//   and the raw offset reads already in `kernel-wddm/src/dxgk.rs`
//   (present `+0x00` u64 / `+0x08` u32 / `+0x6c` u32 flags; child descriptor
//   `0x1c`; QueryConnectionChange `24` B). Items not machine-verifiable on this
//   host are marked `verify-vs-km-header` in their doc comment.
// - Pointer/handle-shaped fields are opaque `u64` integers per crate convention
//   (`lib.rs`: "Pointer-shaped fields are opaque integers"); km `DECLARE_HANDLE`
//   types (`D3DKMDT_HVIDPN` etc., `d3dkmdt.h:44-52`) are pointer-sized on x64.
// - Evidence tags: `[A]` WDK header layout, `[D]` repo REA cross-check, `[V]`
//   compile-time layout proofs below.
// ---------------------------------------------------------------------------

// `offset_of!` is not in the edition-2024 prelude; `size_of` is imported
// explicitly as well so the const asserts below do not rely on prelude details.
use core::mem::{offset_of, size_of};

/// `D3DDDI_VIDEO_PRESENT_SOURCE_ID` (`d3dukmdt.h:357`).
pub type D3ddiVideoPresentSourceId = u32;
/// `D3DDDI_VIDEO_PRESENT_TARGET_ID` (`d3dukmdt.h:362`).
pub type D3ddiVideoPresentTargetId = u32;
/// `D3DKMT_HANDLE` (`d3dukmdt.h:367`).
pub type D3dkmtHandle = u32;
/// `D3DDDIFORMAT` (`d3dukmdt.h:796`); `D3DDDIFMT_A8R8G8B8 = 21` (`d3dukmdt.h:802`).
pub type D3ddiFormat = u32;
pub const D3DDDIFMT_A8R8G8B8: D3ddiFormat = 21;
/// `D3DGPU_VIRTUAL_ADDRESS` (UINT64).
pub type D3dgpuVirtualAddress = u64;
/// `PHYSICAL_ADDRESS` = `LARGE_INTEGER`.
pub type PhysicalAddress = i64;
/// km `DECLARE_HANDLE` DDI object handles (`d3dkmdt.h:44-52`), pointer-sized on
/// x64; modeled as opaque `u64` per crate convention.
pub type D3dkmtHvidpn = u64;
pub type D3dkmtHvidpnTopology = u64;
pub type D3dkmtHvidpnSourceModeSet = u64;
pub type D3dkmtHvidpnTargetModeSet = u64;
pub type D3dkmtHmonitorSourceModeSet = u64;
/// `HANDLE` / `PVOID` in km DDI args, pointer-sized on x64, opaque `u64` here.
pub type Handle = u64;
/// `SIZE_T` on x64.
pub type SizeT = u64;
/// `D3DDDI_MAX_BROADCAST_CONTEXT` (`d3dukmdt.h:2072`).
pub const D3DDDI_MAX_BROADCAST_CONTEXT: usize = 64;

/// `D3DDDI_RATIONAL` (`d3dukmdt.h:386-390`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3ddiRational {
    pub numerator: u32,
    pub denominator: u32,
}
const _: () = assert!(size_of::<D3ddiRational>() == 8);
const _: () = assert!(offset_of!(D3ddiRational, numerator) == 0);
const _: () = assert!(offset_of!(D3ddiRational, denominator) == 4);

/// `D3DDDI_RGBA` palette entry (4 bytes); pointer target of
/// `DXGKARG_SETPALETTE.pPalette`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3ddiRgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}
const _: () = assert!(size_of::<D3ddiRgba>() == 4);

/// `POINT` (windef.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}
const _: () = assert!(size_of::<Point>() == 8);

/// `RECT` (windef.h) used by `DXGKARG_PRESENT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
const _: () = assert!(size_of::<Rect>() == 16);

/// `D3DKMDT_VIDEO_SIGNAL_STANDARD` (`d3dkmdt.h:84-134`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtVideoSignalStandard {
    Uninitialized = 0,
    VesaDmt = 1,
    VesaGtf = 2,
    VesaCvt = 3,
    Ibm = 4,
    Apple = 5,
    NtscM = 6,
    NtscJ = 7,
    Ntsc443 = 8,
    PalB = 9,
    Eia861 = 25,
    Eia861A = 26,
    Eia861B = 27,
    Other = 255,
}

/// `D3DKMDT_VIDPN_SOURCE_MODE_TYPE` (`d3dkmdt.h:158-166`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtVidPnSourceModeType {
    Uninitialized = 0,
    Graphics = 1,
    Text = 2,
    GraphicsStereo = 3,
    GraphicsStereoAdvancedScan = 4,
}

/// `D3DKMDT_PIXEL_VALUE_ACCESS_MODE` (`d3dkmdt.h:175-181`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtPixelValueAccessMode {
    Uninitialized = 0,
    Direct = 1,
    PresetPalette = 2,
    SettablePalette = 3,
}

/// `D3DKMDT_COLOR_BASIS` (`d3dkmdt.h:200-208`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtColorBasis {
    Uninitialized = 0,
    Intensity = 1,
    Srgb = 2,
    Scrgb = 3,
    Ycbcr = 4,
    Ypbpr = 5,
}

/// `D3DKMDT_MONITOR_ORIENTATION_AWARENESS` (`d3dkmdt.h:446-452`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtMonitorOrientationAwareness {
    Uninitialized = 0,
    None = 1,
    Polled = 2,
    Interruptible = 3,
}

/// `D3DKMDT_VIDEO_OUTPUT_TECHNOLOGY` (`d3dkmdt.h:397-430`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtVideoOutputTechnology {
    Uninitialized = 0xFFFF_FFFE,
    Other = 0xFFFF_FFFF,
    Hd15 = 0,
    Svideo = 1,
    CompositeVideo = 2,
    ComponentVideo = 3,
    Dvi = 4,
    Hdmi = 5,
    Lvds = 6,
    DJpn = 8,
    Sdi = 9,
    DisplayPortExternal = 10,
    DisplayPortEmbedded = 11,
    UdiExternal = 12,
    UdiEmbedded = 13,
    SdtvDongle = 14,
    Miracast = 15,
    IndirectWired = 16,
    Internal = 0x8000_0000,
}

/// `DXGK_CHILD_DEVICE_HPD_AWARENESS` (`d3dkmdt.h:368-374`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum DxgkChildDeviceHpdAwareness {
    Uninitialized = 0,
    AlwaysConnected = 1,
    None = 2,
    Polled = 3,
    Interruptible = 4,
}

/// `DXGK_CHILD_DEVICE_TYPE` (dispmprt.h; `TypeVideoOutput = 1` confirmed by the
/// `dxgk.rs:2380` child-relations writer `[D]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum DxgkChildDeviceType {
    Uninitialized = 0,
    VideoOutput = 1,
    Other = 2,
    IntegratedDisplay = 3,
    LogicalGpu = 4,
}

/// `D3DKMDT_MODE_PREFERENCE` (`d3dkmdt.h:497-503`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtModePreference {
    Uninitialized = 0,
    Preferred = 1,
    NotPreferred = 2,
}

/// `D3DKMDT_MONITOR_CAPABILITIES_ORIGIN` (`d3dkmdt.h:748-755`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtMonitorCapabilitiesOrigin {
    Uninitialized = 0,
    DefaultMonitorProfile = 1,
    MonitorDescriptor = 2,
    MonitorDescriptorRegistryOverride = 3,
    SpecificCapRegistryOverride = 4,
    Driver = 5,
}

/// `D3DKMDT_MONITOR_DESCRIPTOR_TYPE` (`d3dkmdt.h:1254-1261`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtMonitorDescriptorType {
    Uninitialized = 0,
    VesaEdidV1BaseBlock = 1,
    VesaEdidV1BlockMap = 2,
    Other = 255,
}

/// `D3DKMDT_ENUMCOFUNCMODALITY_PIVOT_TYPE` (`d3dkmdt.h:1249-1256`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtEnumCofuncModalityPivotType {
    Uninitialized = 0,
    VidPnSource = 1,
    VidPnTarget = 2,
    Scaling = 3,
    Rotation = 4,
    NoPivot = 5,
}

/// `D3DKMDT_MONITOR_CONNECTIVITY_CHECKS` (`d3dkmdt.h:1240-1245`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtMonitorConnectivityChecks {
    Uninitialized = 0,
    Ignore = 1,
    Enforce = 2,
}

/// `D3DKMDT_VIDPN_PRESENT_PATH_SCALING` (`d3dkmdt.h:871-903`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtVidPnPresentPathScaling {
    Uninitialized = 0,
    Identity = 1,
    Centered = 2,
    Stretched = 3,
    AspectRatioCenteredMax = 4,
    Custom = 5,
    Unpinned = 254,
    NotSpecified = 255,
}

/// `D3DKMDT_VIDPN_PRESENT_PATH_ROTATION` (`d3dkmdt.h:910-957`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtVidPnPresentPathRotation {
    Uninitialized = 0,
    Identity = 1,
    Rotate90 = 2,
    Rotate180 = 3,
    Rotate270 = 4,
    Unpinned = 254,
    NotSpecified = 255,
}

/// `D3DKMDT_VIDPN_PRESENT_PATH_IMPORTANCE` (`d3dkmdt.h:1060-1073`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtVidPnPresentPathImportance {
    Uninitialized = 0,
    Primary = 1,
    Secondary = 2,
    Tertiary = 3,
}

/// `D3DKMDT_VIDPN_PRESENT_PATH_CONTENT` (`d3dkmdt.h:1080-1090`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtVidPnPresentPathContent {
    Uninitialized = 0,
    Graphics = 1,
    Video = 2,
    NotSpecified = 255,
}

/// `D3DKMDT_VIDPN_PRESENT_PATH_COPYPROTECTION_TYPE` (`d3dkmdt.h:1091-1103`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtVidPnPresentPathCopyProtectionType {
    Uninitialized = 0,
    NoProtection = 1,
    MacroVisionApsTrigger = 2,
    MacroVisionFullSupport = 3,
}

/// `D3DKMDT_GRAPHICS_PREEMPTION_GRANULARITY` (`d3dkmdt.h:1287-1295`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtGraphicsPreemptionGranularity {
    None = 0,
    DmaBufferBoundary = 100,
    PrimitiveBoundary = 200,
    TriangleBoundary = 300,
    PixelBoundary = 400,
    ShaderBoundary = 500,
}

/// `D3DKMDT_COMPUTE_PREEMPTION_GRANULARITY` (`d3dkmdt.h:1298-1305`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3dkmdtComputePreemptionGranularity {
    None = 0,
    DmaBufferBoundary = 100,
    DispatchBoundary = 200,
    ThreadGroupBoundary = 300,
    ThreadBoundary = 400,
    ShaderBoundary = 500,
}

/// `D3DDDI_VIDEO_SIGNAL_SCANLINE_ORDERING` (`d3dukmdt.h:1162-1169`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3ddiVideoSignalScanlineOrdering {
    Uninitialized = 0,
    Progressive = 1,
    InterlacedUpperFieldFirst = 2,
    InterlacedLowerFieldFirst = 3,
    Other = 255,
}

/// `D3DDDI_FLIPINTERVAL_TYPE` (`d3dukmdt.h:1173-1185`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum D3ddiFlipIntervalType {
    Immediate = 0,
    One = 1,
    Two = 2,
    Three = 3,
    Four = 4,
    ImmediateAllowTearing = 5,
}

/// `D3DDDI_COLOR_SPACE_TYPE` (`d3dukmdt.h:938-966`); used by
/// `DXGK_SET_TIMING_PATH_INFO`.
pub type D3ddiColorSpaceType = u32;
pub const D3DDDI_COLOR_SPACE_RGB_FULL_G22_NONE_P709: D3ddiColorSpaceType = 0;
pub const D3DDDI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020: D3ddiColorSpaceType = 12;
pub const D3DDDI_COLOR_SPACE_CUSTOM: D3ddiColorSpaceType = 0xFFFF_FFFF;

/// `DXGK_CONNECTION_STATUS` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum DxgkConnectionStatus {
    Uninitialized = 0,
    TargetDisconnected = 1,
    TargetConnected = 2,
    TargetJoined = 3,
    MonitorDisconnected = 4,
    MonitorUnknown = 5,
    MonitorConnected = 6,
    LinkConfigurationStarted = 7,
    LinkConfigurationFailed = 8,
    LinkConfigurationSucceeded = 9,
}

/// `DXGK_DISPLAYDETECTCONTROLTYPE` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum DxgkDisplayDetectControlType {
    Uninitialized = 0,
    PollOne = 1,
    PollAll = 2,
    EnableHpd = 3,
    DisableHpd = 4,
}

/// `DXGK_RECOMMENDVIDPNTOPOLOGY_REASON` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum DxgkRecommendVidPnTopologyReason {
    Uninitialized = 0,
    InitializationNoLkg = 1,
    AugmentationNoLkg = 2,
    AugmentationLkgOverride = 3,
    InitializationLkgOverride = 4,
}

/// `DXGK_RECOMMENDFUNCTIONALVIDPN_REASON` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum DxgkRecommendFunctionalVidPnReason {
    Uninitialized = 0,
    Hotkey = 1,
    UserMode = 2,
    Firmware = 3,
}

/// `D3DKMDT_2DREGION` (`d3dkmdt.h:253-258`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdt2dRegion {
    pub cx: u32,
    pub cy: u32,
}
const _: () = assert!(size_of::<D3dkmdt2dRegion>() == 8);
const _: () = assert!(offset_of!(D3dkmdt2dRegion, cx) == 0);
const _: () = assert!(offset_of!(D3dkmdt2dRegion, cy) == 4);

/// `D3DKMDT_2DOFFSET` = `D3DKMDT_2DREGION` (`d3dkmdt.h:266`).
pub type D3dkmdt2dOffset = D3dkmdt2dRegion;

/// `D3DKMDT_COLOR_COEFF_DYNAMIC_RANGES` (`d3dkmdt.h:238-243`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtColorCoeffDynamicRanges {
    pub first_channel: u32,
    pub second_channel: u32,
    pub third_channel: u32,
    pub fourth_channel: u32,
}
const _: () = assert!(size_of::<D3dkmdtColorCoeffDynamicRanges>() == 0x10);

/// `D3DKMDT_GRAPHICS_RENDERING_FORMAT` (`d3dkmdt.h:282-293`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtGraphicsRenderingFormat {
    pub prim_surf_size: D3dkmdt2dRegion,
    pub visible_region_size: D3dkmdt2dRegion,
    pub stride: u32,
    pub pixel_format: D3ddiFormat,
    pub color_basis: u32,
    pub pixel_value_access_mode: u32,
}
const _: () = assert!(size_of::<D3dkmdtGraphicsRenderingFormat>() == 0x20);
const _: () = assert!(offset_of!(D3dkmdtGraphicsRenderingFormat, prim_surf_size) == 0x00);
const _: () = assert!(offset_of!(D3dkmdtGraphicsRenderingFormat, visible_region_size) == 0x08);
const _: () = assert!(offset_of!(D3dkmdtGraphicsRenderingFormat, stride) == 0x10);
const _: () = assert!(offset_of!(D3dkmdtGraphicsRenderingFormat, pixel_format) == 0x14);
const _: () = assert!(offset_of!(D3dkmdtGraphicsRenderingFormat, color_basis) == 0x18);
const _: () = assert!(offset_of!(D3dkmdtGraphicsRenderingFormat, pixel_value_access_mode) == 0x1c);

/// `D3DKMDT_VIDPN_SOURCE_MODE.Format` union (`d3dkmdt.h:336-342`): the
/// `Graphics` arm (`D3DKMDT_GRAPHICS_RENDERING_FORMAT`, 0x20 B) is the maximum;
/// the `Text` arm is a single u32 overlapping its start. Modeled as the max arm.
pub type D3dkmdtVidPnSourceModeFormat = D3dkmdtGraphicsRenderingFormat;

/// `D3DKMDT_VIDPN_SOURCE_MODE` (`d3dkmdt.h:325-343`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVidPnSourceMode {
    pub id: u32,
    pub r#type: u32,
    pub format: D3dkmdtVidPnSourceModeFormat,
}
const _: () = assert!(size_of::<D3dkmdtVidPnSourceMode>() == 0x28);
const _: () = assert!(offset_of!(D3dkmdtVidPnSourceMode, id) == 0x00);
const _: () = assert!(offset_of!(D3dkmdtVidPnSourceMode, r#type) == 0x04);
const _: () = assert!(offset_of!(D3dkmdtVidPnSourceMode, format) == 0x08);

/// `D3DKMDT_VIDEO_PRESENT_SOURCE` (`d3dkmdt.h:141-149`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVideoPresentSource {
    pub id: D3ddiVideoPresentSourceId,
    pub dw_reserved: u32,
}
const _: () = assert!(size_of::<D3dkmdtVideoPresentSource>() == 8);

/// `D3DKMDT_VIDEO_PRESENT_TARGET` (`d3dkmdt.h:461-483`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVideoPresentTarget {
    pub id: D3ddiVideoPresentTargetId,
    pub video_output_technology: u32,
    pub video_output_hpd_awareness: u32,
    pub monitor_orientation_awareness: u32,
    pub supports_sdtv_modes: u8,
    pub _pad: [u8; 3],
}
const _: () = assert!(size_of::<D3dkmdtVideoPresentTarget>() == 0x14);
const _: () = assert!(offset_of!(D3dkmdtVideoPresentTarget, id) == 0x00);
const _: () = assert!(offset_of!(D3dkmdtVideoPresentTarget, video_output_technology) == 0x04);
const _: () = assert!(offset_of!(D3dkmdtVideoPresentTarget, video_output_hpd_awareness) == 0x08);
const _: () = assert!(offset_of!(D3dkmdtVideoPresentTarget, monitor_orientation_awareness) == 0x0c);
const _: () = assert!(offset_of!(D3dkmdtVideoPresentTarget, supports_sdtv_modes) == 0x10);

/// `D3DKMDT_VIDEO_SIGNAL_INFO` (`d3dkmdt.h:525-565`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVideoSignalInfo {
    pub video_standard: u32,
    pub total_size: D3dkmdt2dRegion,
    pub active_size: D3dkmdt2dRegion,
    pub vsync_freq: D3ddiRational,
    pub hsync_freq: D3ddiRational,
    pub pixel_rate: SizeT,
    /// Union of `AdditionalSignalInfo` bitfields (ScanLineOrdering:3,
    /// VSyncFreqDivider:6, Reserved:23) and `ScanLineOrdering`; one u32.
    pub scan_line_ordering: u32,
}
// x64 layout: `PixelRate` (SIZE_T, align 8) lands at 0x28, not 0x24.
const _: () = assert!(size_of::<D3dkmdtVideoSignalInfo>() == 0x38);
const _: () = assert!(offset_of!(D3dkmdtVideoSignalInfo, video_standard) == 0x00);
const _: () = assert!(offset_of!(D3dkmdtVideoSignalInfo, total_size) == 0x04);
const _: () = assert!(offset_of!(D3dkmdtVideoSignalInfo, active_size) == 0x0c);
const _: () = assert!(offset_of!(D3dkmdtVideoSignalInfo, vsync_freq) == 0x14);
const _: () = assert!(offset_of!(D3dkmdtVideoSignalInfo, hsync_freq) == 0x1c);
const _: () = assert!(offset_of!(D3dkmdtVideoSignalInfo, pixel_rate) == 0x28);
const _: () = assert!(offset_of!(D3dkmdtVideoSignalInfo, scan_line_ordering) == 0x30);

/// `D3DKMDT_WIRE_FORMAT_AND_PREFERENCE` union (`d3dkmdt.h:598-609`), one u32
/// (Preference:2, Rgb:6, YCbCr444:6, YCbCr422:6, YCbCr420:6, Intensity:6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtWireFormatAndPreference {
    pub value: u32,
}
pub const D3DKMDT_WIRE_FORMAT_PREFERENCE_MASK: u32 = 0x3;

/// `D3DKMDT_VIDPN_TARGET_MODE` at `DXGKDDI_INTERFACE_VERSION >= WDDM2_9`
/// (`d3dkmdt.h:612-641`); at WDDM 2.6 (our registration version) the
/// `MinimumVSyncFreq` tail is absent and the size is 0x48.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVidPnTargetMode {
    pub id: u32,
    pub video_signal_info: D3dkmdtVideoSignalInfo,
    pub wire_format_and_preference: D3dkmdtWireFormatAndPreference,
    pub minimum_vsync_freq: D3ddiRational,
}
// x64 layout: `VideoSignalInfo` has align 8 (SIZE_T `PixelRate`), so it lands at 0x08.
const _: () = assert!(size_of::<D3dkmdtVidPnTargetMode>() == 0x50);
const _: () = assert!(offset_of!(D3dkmdtVidPnTargetMode, id) == 0x00);
const _: () = assert!(offset_of!(D3dkmdtVidPnTargetMode, video_signal_info) == 0x08);
const _: () = assert!(offset_of!(D3dkmdtVidPnTargetMode, wire_format_and_preference) == 0x40);
const _: () = assert!(offset_of!(D3dkmdtVidPnTargetMode, minimum_vsync_freq) == 0x44);
/// Size of `D3DKMDT_VIDPN_TARGET_MODE` when compiled for WDDM <= 2.8.
pub const D3DKMDT_VIDPN_TARGET_MODE_SIZE_WDDM2_6: usize = 0x48;

/// `D3DKMDT_VIDPN_HW_CAPABILITY` (`d3dkmdt.h:730-737`); `DXGK_VIDPN_HW_CAPABILITY`
/// is a typedef of this in km d3dkmddi.h.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVidPnHwCapability {
    pub value: u32,
}
pub const D3DKMDT_VIDPN_HW_CAP_DRIVER_ROTATION: u32 = 1 << 0;
pub const D3DKMDT_VIDPN_HW_CAP_DRIVER_SCALING: u32 = 1 << 1;
pub const D3DKMDT_VIDPN_HW_CAP_DRIVER_CLONING: u32 = 1 << 2;
pub const D3DKMDT_VIDPN_HW_CAP_DRIVER_COLOR_CONVERT: u32 = 1 << 3;
pub const D3DKMDT_VIDPN_HW_CAP_DRIVER_LINKED_ADAPTER_OUTPUT: u32 = 1 << 4;
pub const D3DKMDT_VIDPN_HW_CAP_DRIVER_REMOTE_DISPLAY: u32 = 1 << 5;
const _: () = assert!(size_of::<D3dkmdtVidPnHwCapability>() == 4);

/// `D3DKMDT_MONITOR_SOURCE_MODE` (`d3dkmdt.h:777-797`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtMonitorSourceMode {
    pub id: u32,
    pub video_signal_info: D3dkmdtVideoSignalInfo,
    pub color_basis: u32,
    pub color_coeff_dynamic_ranges: D3dkmdtColorCoeffDynamicRanges,
    pub origin: u32,
    pub preference: u32,
}
const _: () = assert!(size_of::<D3dkmdtMonitorSourceMode>() == 0x60);
const _: () = assert!(offset_of!(D3dkmdtMonitorSourceMode, id) == 0x00);
const _: () = assert!(offset_of!(D3dkmdtMonitorSourceMode, video_signal_info) == 0x08);
const _: () = assert!(offset_of!(D3dkmdtMonitorSourceMode, color_basis) == 0x40);
const _: () = assert!(offset_of!(D3dkmdtMonitorSourceMode, color_coeff_dynamic_ranges) == 0x44);
const _: () = assert!(offset_of!(D3dkmdtMonitorSourceMode, origin) == 0x54);
const _: () = assert!(offset_of!(D3dkmdtMonitorSourceMode, preference) == 0x58);

/// `D3DKMDT_FREQUENCY_RANGE` (`d3dkmdt.h:804-820`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtFrequencyRange {
    pub min_vsync_freq: D3ddiRational,
    pub max_vsync_freq: D3ddiRational,
    pub min_hsync_freq: D3ddiRational,
    pub max_hsync_freq: D3ddiRational,
}
const _: () = assert!(size_of::<D3dkmdtFrequencyRange>() == 0x20);

/// `D3DKMDT_MONITOR_FREQUENCY_RANGE` (`d3dkmdt.h:834-853`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtMonitorFrequencyRange {
    pub origin: u32,
    pub range_limits: D3dkmdtFrequencyRange,
    pub constraint_type: u32,
    /// Union of `ActiveSize` (`D3DKMDT_2DREGION`) and `MaxPixelRate`
    /// (`SIZE_T`); 8 bytes.
    pub constraint: [u32; 2],
}
const _: () = assert!(size_of::<D3dkmdtMonitorFrequencyRange>() == 0x30);
const _: () = assert!(offset_of!(D3dkmdtMonitorFrequencyRange, origin) == 0x00);
const _: () = assert!(offset_of!(D3dkmdtMonitorFrequencyRange, range_limits) == 0x04);
const _: () = assert!(offset_of!(D3dkmdtMonitorFrequencyRange, constraint_type) == 0x24);
const _: () = assert!(offset_of!(D3dkmdtMonitorFrequencyRange, constraint) == 0x28);

/// `D3DKMDT_VIDPN_PRESENT_PATH_SCALING_SUPPORT` (`d3dkmdt.h:1010-1017`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVidPnPresentPathScalingSupport {
    pub value: u32,
}
/// `D3DKMDT_VIDPN_PRESENT_PATH_ROTATION_SUPPORT` (`d3dkmdt.h:1022-1037`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVidPnPresentPathRotationSupport {
    pub value: u32,
}
/// `D3DKMDT_VIDPN_PRESENT_PATH_TRANSFORMATION` (`d3dkmdt.h:1041-1050`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVidPnPresentPathTransformation {
    pub scaling: u32,
    pub scaling_support: D3dkmdtVidPnPresentPathScalingSupport,
    pub rotation: u32,
    pub rotation_support: D3dkmdtVidPnPresentPathRotationSupport,
}
const _: () = assert!(size_of::<D3dkmdtVidPnPresentPathTransformation>() == 0x10);

/// `D3DKMDT_VIDPN_PRESENT_PATH_COPYPROTECTION_SUPPORT` (`d3dkmdt.h:1115-1121`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVidPnPresentPathCopyProtectionSupport {
    pub value: u32,
}
/// `D3DKMDT_MACROVISION_OEMCOPYPROTECTION_SIZE` (`d3dkmdt.h:1122`).
pub const D3DKMDT_MACROVISION_OEMCOPYPROTECTION_SIZE: usize = 256;

/// `D3DKMDT_VIDPN_PRESENT_PATH_COPYPROTECTION` (`d3dkmdt.h:1126-1138`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVidPnPresentPathCopyProtection {
    pub copy_protection_type: u32,
    pub aps_trigger_bits: u32,
    pub oem_copy_protection: [u8; D3DKMDT_MACROVISION_OEMCOPYPROTECTION_SIZE],
    pub copy_protection_support: D3dkmdtVidPnPresentPathCopyProtectionSupport,
}
const _: () = assert!(size_of::<D3dkmdtVidPnPresentPathCopyProtection>() == 0x10c);

/// `D3DKMDT_GAMMA_RAMP` (`d3dkmdt.h:1140-1158`); the `Data` union is one pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtGammaRamp {
    pub r#type: u32,
    pub _pad: u32,
    pub data_size: SizeT,
    pub data: Handle,
}
const _: () = assert!(size_of::<D3dkmdtGammaRamp>() == 0x18);
const _: () = assert!(offset_of!(D3dkmdtGammaRamp, r#type) == 0x00);
const _: () = assert!(offset_of!(D3dkmdtGammaRamp, data_size) == 0x08);
const _: () = assert!(offset_of!(D3dkmdtGammaRamp, data) == 0x10);

/// `D3DKMDT_VIDPN_PRESENT_PATH` (`d3dkmdt.h:1169-1236`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtVidPnPresentPath {
    pub vid_pn_source_id: D3ddiVideoPresentSourceId,
    pub vid_pn_target_id: D3ddiVideoPresentTargetId,
    pub importance_ordinal: u32,
    pub content_transformation: D3dkmdtVidPnPresentPathTransformation,
    pub visible_from_active_tl_offset: D3dkmdt2dOffset,
    pub visible_from_active_br_offset: D3dkmdt2dOffset,
    pub vid_pn_target_color_basis: u32,
    pub vid_pn_target_color_coeff_dynamic_ranges: D3dkmdtColorCoeffDynamicRanges,
    pub content: u32,
    pub copy_protection: D3dkmdtVidPnPresentPathCopyProtection,
    pub gamma_ramp: D3dkmdtGammaRamp,
}
const _: () = assert!(size_of::<D3dkmdtVidPnPresentPath>() == 0x168);
const _: () = assert!(offset_of!(D3dkmdtVidPnPresentPath, vid_pn_source_id) == 0x00);
const _: () = assert!(offset_of!(D3dkmdtVidPnPresentPath, vid_pn_target_id) == 0x04);
const _: () = assert!(offset_of!(D3dkmdtVidPnPresentPath, importance_ordinal) == 0x08);
const _: () = assert!(offset_of!(D3dkmdtVidPnPresentPath, content_transformation) == 0x0c);
const _: () = assert!(offset_of!(D3dkmdtVidPnPresentPath, visible_from_active_tl_offset) == 0x1c);
const _: () = assert!(offset_of!(D3dkmdtVidPnPresentPath, visible_from_active_br_offset) == 0x24);
const _: () = assert!(offset_of!(D3dkmdtVidPnPresentPath, vid_pn_target_color_basis) == 0x2c);
const _: () = assert!(
    offset_of!(
        D3dkmdtVidPnPresentPath,
        vid_pn_target_color_coeff_dynamic_ranges
    ) == 0x30
);
const _: () = assert!(offset_of!(D3dkmdtVidPnPresentPath, content) == 0x40);
const _: () = assert!(offset_of!(D3dkmdtVidPnPresentPath, copy_protection) == 0x44);
const _: () = assert!(offset_of!(D3dkmdtVidPnPresentPath, gamma_ramp) == 0x150);

/// `D3DKMDT_VIDPN_PRESENT_PATH_INDEX` = `SIZE_T` (`d3dkmdt.h:866`).
pub type D3dkmdtVidPnPresentPathIndex = SizeT;

/// `D3DKMDT_MONITOR_DESCRIPTOR` (`d3dkmdt.h:1263-1271`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtMonitorDescriptor {
    pub id: u32,
    pub r#type: u32,
    pub data_size: SizeT,
    pub p_data: Handle,
    pub origin: u32,
    pub _pad: u32,
}
const _: () = assert!(size_of::<D3dkmdtMonitorDescriptor>() == 0x20);
const _: () = assert!(offset_of!(D3dkmdtMonitorDescriptor, id) == 0x00);
const _: () = assert!(offset_of!(D3dkmdtMonitorDescriptor, r#type) == 0x04);
const _: () = assert!(offset_of!(D3dkmdtMonitorDescriptor, data_size) == 0x08);
const _: () = assert!(offset_of!(D3dkmdtMonitorDescriptor, p_data) == 0x10);
const _: () = assert!(offset_of!(D3dkmdtMonitorDescriptor, origin) == 0x18);

/// `D3DKMDT_PREEMPTION_CAPS` (`d3dkmdt.h:1307-1311`) — the "graphics preemption
/// limits" referenced by the mode-set interfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct D3dkmdtPreemptionCaps {
    pub graphics_preemption_granularity: u32,
    pub compute_preemption_granularity: u32,
}
const _: () = assert!(size_of::<D3dkmdtPreemptionCaps>() == 8);

// ---------------------------------------------------------------------------
// km d3dkmddi.h / dispmprt.h DXGK wrapper structures
// ---------------------------------------------------------------------------

/// `DXGK_VIDEO_OUTPUT_CAPABILITIES` (dispmprt.h) — the common arm of the
/// `DXGK_CHILD_CAPABILITIES.Type` union.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkVideoOutputCapabilities {
    pub interface_technology: u32,
    pub monitor_orientation_awareness: u32,
    pub supports_sdtv_modes: u8,
    pub _pad: [u8; 3],
}
const _: () = assert!(size_of::<DxgkVideoOutputCapabilities>() == 0x0c);

/// `DXGK_CHILD_CAPABILITIES` (dispmprt.h): union `Type` (max arm 0x0c B,
/// `VideoOutput` / `Other.MustBeZero` / `IntegratedDisplayChild`) followed by
/// `HpdAwareness`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkChildCapabilities {
    pub r#type: DxgkVideoOutputCapabilities,
    pub hpd_awareness: u32,
}
const _: () = assert!(size_of::<DxgkChildCapabilities>() == 0x10);
const _: () = assert!(offset_of!(DxgkChildCapabilities, hpd_awareness) == 0x0c);

/// `DXGK_CHILD_DESCRIPTOR` (dispmprt.h) — 0x1c B; offsets match the raw writes in
/// `dxgk.rs` `dxgk_ddi_query_child_relations` (`[D]`: Type@0, InterfaceTechnology@4,
/// MOA@8, SupportsSdtv@0xc, HpdAwareness@0x10, AcpiUid@0x14, ChildUid@0x18).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkChildDescriptor {
    pub child_device_type: u32,
    pub capabilities: DxgkChildCapabilities,
    pub acpi_uid: u32,
    pub child_uid: u32,
}
const _: () = assert!(size_of::<DxgkChildDescriptor>() == 0x1c);
const _: () = assert!(offset_of!(DxgkChildDescriptor, child_device_type) == 0x00);
const _: () = assert!(offset_of!(DxgkChildDescriptor, capabilities) == 0x04);
const _: () = assert!(offset_of!(DxgkChildDescriptor, acpi_uid) == 0x14);
const _: () = assert!(offset_of!(DxgkChildDescriptor, child_uid) == 0x18);

/// `DXGKARG_QUERYCHILDSTATUS` (dispmprt.h) — matches the local
/// `DxgkChildStatus` in `kernel-wddm/src/dxgk.rs:540` `[D]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgQueryChildStatus {
    pub r#type: u32,
    pub child_uid: u32,
    pub value: u8,
    pub _pad: [u8; 7],
}
const _: () = assert!(size_of::<DxgkArgQueryChildStatus>() == 0x10);
const _: () = assert!(offset_of!(DxgkArgQueryChildStatus, r#type) == 0x00);
const _: () = assert!(offset_of!(DxgkArgQueryChildStatus, child_uid) == 0x04);
const _: () = assert!(offset_of!(DxgkArgQueryChildStatus, value) == 0x08);

/// `DXGK_DEVICE_DESCRIPTOR` (dispmprt.h) — matches `DxgkDeviceDescriptor` in
/// `dxgk.rs:549` `[D]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkDeviceDescriptor {
    pub descriptor_offset: u32,
    pub descriptor_length: u32,
    pub descriptor_buffer: Handle,
}
const _: () = assert!(size_of::<DxgkDeviceDescriptor>() == 0x10);
const _: () = assert!(offset_of!(DxgkDeviceDescriptor, descriptor_offset) == 0x00);
const _: () = assert!(offset_of!(DxgkDeviceDescriptor, descriptor_length) == 0x04);
const _: () = assert!(offset_of!(DxgkDeviceDescriptor, descriptor_buffer) == 0x08);

/// `DXGKARG_ISSUPPORTEDVIDPN` (d3dkmddi.h) — matches `DxgkArgIsSupportedVidPn`
/// in `dxgk.rs:557` and REA `wddm-vidpn-display.md` `[D]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgIsSupportedVidPn {
    pub h_desired_vid_pn: D3dkmtHvidpn,
    pub is_vid_pn_supported: u8,
    pub _pad: [u8; 7],
}
const _: () = assert!(size_of::<DxgkArgIsSupportedVidPn>() == 0x10);
const _: () = assert!(offset_of!(DxgkArgIsSupportedVidPn, h_desired_vid_pn) == 0x00);
const _: () = assert!(offset_of!(DxgkArgIsSupportedVidPn, is_vid_pn_supported) == 0x08);

/// `DXGK_PRIMARYDATA` (km d3dkmddi.h) `verify-vs-km-header`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkPrimaryData {
    pub h_allocation: Handle,
    pub vid_pn_source_id: D3ddiVideoPresentSourceId,
    pub flags: u32,
    pub dma_buffer_gpu_virtual_address: D3dgpuVirtualAddress,
    pub dma_buffer_segment_id: u32,
    pub _pad: u32,
    pub dma_buffer_size: SizeT,
    pub dma_buffer_physical_address: PhysicalAddress,
}
const _: () = assert!(size_of::<DxgkPrimaryData>() == 0x30);
const _: () = assert!(offset_of!(DxgkPrimaryData, h_allocation) == 0x00);
const _: () = assert!(offset_of!(DxgkPrimaryData, vid_pn_source_id) == 0x08);
const _: () = assert!(offset_of!(DxgkPrimaryData, flags) == 0x0c);
const _: () = assert!(offset_of!(DxgkPrimaryData, dma_buffer_gpu_virtual_address) == 0x10);
const _: () = assert!(offset_of!(DxgkPrimaryData, dma_buffer_segment_id) == 0x18);
const _: () = assert!(offset_of!(DxgkPrimaryData, dma_buffer_size) == 0x20);
const _: () = assert!(offset_of!(DxgkPrimaryData, dma_buffer_physical_address) == 0x28);

/// `DXGK_SETVIDPNSOURCEADDRESS_FLAGS` (km d3dkmddi.h): ModeChange:1,
/// FlipImmediate:1, FlipOnNextVSync:1, FlipStereo:1, FlipStereoTemporaryMono:1,
/// FlipStereoPreferRight:1, SharedPrimaryTransition:1,
/// IndependentFlipExclusive:1, MoveFlip:1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkSetVidPnSourceAddressFlags {
    pub value: u32,
}
pub const DXGK_SETVIDPNSOURCEADDRESS_FLAG_MODE_CHANGE: u32 = 1 << 0;
pub const DXGK_SETVIDPNSOURCEADDRESS_FLAG_FLIP_IMMEDIATE: u32 = 1 << 1;
pub const DXGK_SETVIDPNSOURCEADDRESS_FLAG_FLIP_ON_NEXT_VSYNC: u32 = 1 << 2;

/// `DXGKARG_SETVIDPNSOURCEADDRESS` (km d3dkmddi.h). Header fields match the
/// local `DxgkArgSetVidPnSourceAddress` in `dxgk.rs:565` and REA
/// `wddm-vidpn-display.md` `[D]`; `Context[1 + D3DDDI_MAX_BROADCAST_CONTEXT]` and
/// `PrimaryData[D3DDDI_MAX_BROADCAST_CONTEXT]` make the full struct 0xe40 B.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgSetVidPnSourceAddress {
    pub vid_pn_source_id: D3ddiVideoPresentSourceId,
    pub primary_segment: u32,
    pub primary_address: PhysicalAddress,
    pub h_allocation: Handle,
    pub context_count: u32,
    pub _pad: u32,
    pub context: [Handle; 1 + D3DDDI_MAX_BROADCAST_CONTEXT],
    pub flags: DxgkSetVidPnSourceAddressFlags,
    pub duration: u32,
    pub primary_data: [DxgkPrimaryData; D3DDDI_MAX_BROADCAST_CONTEXT],
    pub driver_private_data_size: u32,
    pub _pad2: u32,
    pub p_driver_private_data: Handle,
}
const _: () = assert!(size_of::<DxgkArgSetVidPnSourceAddress>() == 0xe40);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, vid_pn_source_id) == 0x00);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, primary_segment) == 0x04);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, primary_address) == 0x08);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, h_allocation) == 0x10);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, context_count) == 0x18);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, context) == 0x20);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, flags) == 0x228);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, duration) == 0x22c);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, primary_data) == 0x230);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, driver_private_data_size) == 0xe30);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceAddress, p_driver_private_data) == 0xe38);

/// `DXGKARG_SETVIDPNSOURCEVISIBILITY` (d3dkmddi.h) — matches
/// `DxgkArgSetVidPnSourceVisibility` in `dxgk.rs:576` and REA `[D]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgSetVidPnSourceVisibility {
    pub vid_pn_source_id: D3ddiVideoPresentSourceId,
    pub visible: u8,
    pub _pad: [u8; 3],
}
const _: () = assert!(size_of::<DxgkArgSetVidPnSourceVisibility>() == 8);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceVisibility, vid_pn_source_id) == 0x00);
const _: () = assert!(offset_of!(DxgkArgSetVidPnSourceVisibility, visible) == 0x04);

/// `DXGKARG_GETSCANLINE` (d3dkmddi.h) — matches `DxgkArgGetScanLine` in
/// `dxgk.rs:584` and REA `[D]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgGetScanLine {
    pub vid_pn_target_id: D3ddiVideoPresentTargetId,
    pub in_vertical_blank: u8,
    pub _pad: [u8; 3],
    pub scan_line: u32,
}
const _: () = assert!(size_of::<DxgkArgGetScanLine>() == 0x0c);
const _: () = assert!(offset_of!(DxgkArgGetScanLine, vid_pn_target_id) == 0x00);
const _: () = assert!(offset_of!(DxgkArgGetScanLine, in_vertical_blank) == 0x04);
const _: () = assert!(offset_of!(DxgkArgGetScanLine, scan_line) == 0x08);

/// `DXGKARG_CONTROLINTERRUPT2` (d3dkmddi.h) — matches `DxgkArgControlInterrupt2`
/// in `dxgk.rs:595` `[D]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgControlInterrupt2 {
    pub interrupt_type: u32,
    pub interrupt_state: u32,
}
const _: () = assert!(size_of::<DxgkArgControlInterrupt2>() == 8);

/// `DXGKARG_CONTROLINTERRUPT3` (d3dkmddi.h) — matches `DxgkArgControlInterrupt3`
/// in `dxgk.rs:604` `[D]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgControlInterrupt3 {
    pub interrupt_type: u32,
    pub interrupt_state: u32,
    pub vid_pn_source_id: D3ddiVideoPresentSourceId,
}
const _: () = assert!(size_of::<DxgkArgControlInterrupt3>() == 0x0c);

/// `DXGKARG_QUERYVIDPNHWCAPABILITY` (km d3dkmddi.h). `VidPnHWCaps` at `+0x10`
/// matches the stock-621.47 write of capability value 7 at `+0x10` `[D]`
/// (`parity.md:749`, `141884e64 -> 141955c20`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgQueryVidPnHwCapability {
    pub h_functional_vid_pn: D3dkmtHvidpn,
    pub source_id: D3ddiVideoPresentSourceId,
    pub target_id: D3ddiVideoPresentTargetId,
    pub vid_pn_hw_caps: D3dkmdtVidPnHwCapability,
}
const _: () = assert!(size_of::<DxgkArgQueryVidPnHwCapability>() == 0x18);
const _: () = assert!(offset_of!(DxgkArgQueryVidPnHwCapability, h_functional_vid_pn) == 0x00);
const _: () = assert!(offset_of!(DxgkArgQueryVidPnHwCapability, source_id) == 0x08);
const _: () = assert!(offset_of!(DxgkArgQueryVidPnHwCapability, target_id) == 0x0c);
const _: () = assert!(offset_of!(DxgkArgQueryVidPnHwCapability, vid_pn_hw_caps) == 0x10);

/// `DXGKARG_RECOMMENDVIDPNTOPOLOGY` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgRecommendVidPnTopology {
    pub h_vid_pn: D3dkmtHvidpn,
    pub vid_pn_source_id: D3ddiVideoPresentSourceId,
    pub request_reason: u32,
    pub h_fallback_topology: D3dkmtHvidpnTopology,
}
const _: () = assert!(size_of::<DxgkArgRecommendVidPnTopology>() == 0x18);
const _: () = assert!(offset_of!(DxgkArgRecommendVidPnTopology, h_vid_pn) == 0x00);
const _: () = assert!(offset_of!(DxgkArgRecommendVidPnTopology, vid_pn_source_id) == 0x08);
const _: () = assert!(offset_of!(DxgkArgRecommendVidPnTopology, request_reason) == 0x0c);
const _: () = assert!(offset_of!(DxgkArgRecommendVidPnTopology, h_fallback_topology) == 0x10);

/// `DXGK_VIDPNTOPOLOGY_INTERFACE` (km d3dkmddi.h) — 12 function pointers in this
/// order: GetNumPaths, GetNumPathsFromSource, EnumPathTargetsFromSource,
/// GetPathSourceFromTarget, AcquirePathInfo, AcquireFirstPathInfo,
/// AcquireNextPathInfo, UpdatePathSupportInfo, ReleasePathInfo,
/// CreateNewPathInfo, AddPath, RemovePath. Modeled as opaque slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkVidPnTopologyInterface {
    pub pfn: [Handle; 12],
}
const _: () = assert!(size_of::<DxgkVidPnTopologyInterface>() == 0x60);

/// `DXGK_VIDPNSOURCEMODESET_INTERFACE` (km d3dkmddi.h) — 8 function pointers:
/// GetNumModes, AcquireFirstModeInfo, AcquireNextModeInfo, AcquirePinnedModeInfo,
/// ReleaseModeInfo, CreateNewModeInfo, AddMode, PinMode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkVidPnSourceModeSetInterface {
    pub pfn: [Handle; 8],
}
const _: () = assert!(size_of::<DxgkVidPnSourceModeSetInterface>() == 0x40);

/// `DXGK_VIDPNTARGETMODESET_INTERFACE` (km d3dkmddi.h) — same 8 slots as the
/// source mode set interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkVidPnTargetModeSetInterface {
    pub pfn: [Handle; 8],
}
const _: () = assert!(size_of::<DxgkVidPnTargetModeSetInterface>() == 0x40);

/// `DXGK_VIDPN_SOURCE_MODE` (km d3dkmddi.h) — wraps `D3DKMDT_VIDPN_SOURCE_MODE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkVidPnSourceMode {
    pub video_present_source_mode: D3dkmdtVidPnSourceMode,
}
const _: () = assert!(size_of::<DxgkVidPnSourceMode>() == 0x28);

/// `DXGK_VIDPN_TARGET_MODE` (km d3dkmddi.h) — wraps `D3DKMDT_VIDPN_TARGET_MODE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkVidPnTargetMode {
    pub video_present_target_mode: D3dkmdtVidPnTargetMode,
}
const _: () = assert!(size_of::<DxgkVidPnTargetMode>() == 0x50);

/// `DXGK_ENUM_PIVOT` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkEnumPivot {
    pub vid_pn_source_id: D3ddiVideoPresentSourceId,
    pub vid_pn_target_id: D3ddiVideoPresentTargetId,
}
const _: () = assert!(size_of::<DxgkEnumPivot>() == 8);

/// `DXGK_ENUM_PIVOT_TYPE` (km d3dkmddi.h).
pub const DXGK_ENUM_PIVOT_TYPE_UNINITIALIZED: u32 = 0;
pub const DXGK_ENUM_PIVOT_TYPE_SOURCE: u32 = 1;
pub const DXGK_ENUM_PIVOT_TYPE_TARGET: u32 = 2;

/// `DXGKARG_ENUMVIDPNCOFUNCMODALITY` (km d3dkmddi.h; the `_CONST` in/out variant
/// passed to `DxgkDdiEnumVidPnCofuncModality` has the same layout). No `_2`/`_3`
/// variants exist in the 26100 header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgEnumVidPnCofuncModality {
    pub h_constraining_vid_pn: D3dkmtHvidpn,
    pub enum_pivot_type: u32,
    pub enum_pivot: DxgkEnumPivot,
    pub _pad: u32,
}
const _: () = assert!(size_of::<DxgkArgEnumVidPnCofuncModality>() == 0x18);
const _: () = assert!(offset_of!(DxgkArgEnumVidPnCofuncModality, h_constraining_vid_pn) == 0x00);
const _: () = assert!(offset_of!(DxgkArgEnumVidPnCofuncModality, enum_pivot_type) == 0x08);
const _: () = assert!(offset_of!(DxgkArgEnumVidPnCofuncModality, enum_pivot) == 0x0c);

/// `DXGK_VIDPN_COFUNCMODALITY` (km d3dkmddi.h) `verify-vs-km-header`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkVidPnCofuncModality {
    pub p_vid_pn_cofunc_modality_interface: Handle,
    pub h_constraining_vid_pn: D3dkmtHvidpn,
    pub vid_pn_present_path_index: D3dkmdtVidPnPresentPathIndex,
}
const _: () = assert!(size_of::<DxgkVidPnCofuncModality>() == 0x18);
const _: () =
    assert!(offset_of!(DxgkVidPnCofuncModality, p_vid_pn_cofunc_modality_interface) == 0x00);
const _: () = assert!(offset_of!(DxgkVidPnCofuncModality, h_constraining_vid_pn) == 0x08);
const _: () = assert!(offset_of!(DxgkVidPnCofuncModality, vid_pn_present_path_index) == 0x10);

/// `DXGKARG_COMMITVIDPN_FLAGS` (km d3dkmddi.h): UseVidPnScaling:1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgCommitVidPnFlags {
    pub value: u32,
}
pub const DXGKARG_COMMITVIDPN_FLAG_USE_VID_PN_SCALING: u32 = 1 << 0;

/// `DXGKARG_COMMITVIDPN` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgCommitVidPn {
    pub h_functional_vid_pn: D3dkmtHvidpn,
    pub affected_vid_pn_source_id: D3ddiVideoPresentSourceId,
    pub monitor_connectivity_checks: u32,
    pub h_primary_allocation: Handle,
    pub flags: DxgkArgCommitVidPnFlags,
    pub _pad: u32,
}
const _: () = assert!(size_of::<DxgkArgCommitVidPn>() == 0x20);
const _: () = assert!(offset_of!(DxgkArgCommitVidPn, h_functional_vid_pn) == 0x00);
const _: () = assert!(offset_of!(DxgkArgCommitVidPn, affected_vid_pn_source_id) == 0x08);
const _: () = assert!(offset_of!(DxgkArgCommitVidPn, monitor_connectivity_checks) == 0x0c);
const _: () = assert!(offset_of!(DxgkArgCommitVidPn, h_primary_allocation) == 0x10);
const _: () = assert!(offset_of!(DxgkArgCommitVidPn, flags) == 0x18);

/// `DXGKARG_RECOMMENDFUNCTIONALVIDPN` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgRecommendFunctionalVidPn {
    pub number_of_vid_pn_targets: u32,
    pub _pad: u32,
    pub p_vid_pn_target_prioritization_vector: Handle,
    pub h_recommended_functional_vid_pn: D3dkmtHvidpn,
    pub request_reason: u32,
    pub _pad2: u32,
    pub p_private_driver_data: Handle,
    pub private_driver_data_size: u32,
    pub _pad3: u32,
}
const _: () = assert!(size_of::<DxgkArgRecommendFunctionalVidPn>() == 0x30);
const _: () =
    assert!(offset_of!(DxgkArgRecommendFunctionalVidPn, number_of_vid_pn_targets) == 0x00);
const _: () = assert!(
    offset_of!(
        DxgkArgRecommendFunctionalVidPn,
        p_vid_pn_target_prioritization_vector
    ) == 0x08
);
const _: () = assert!(
    offset_of!(
        DxgkArgRecommendFunctionalVidPn,
        h_recommended_functional_vid_pn
    ) == 0x10
);
const _: () = assert!(offset_of!(DxgkArgRecommendFunctionalVidPn, request_reason) == 0x18);
const _: () = assert!(offset_of!(DxgkArgRecommendFunctionalVidPn, p_private_driver_data) == 0x20);
const _: () =
    assert!(offset_of!(DxgkArgRecommendFunctionalVidPn, private_driver_data_size) == 0x28);

/// `DXGKARG_RECOMMENDMONITORMODES` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgRecommendMonitorModes {
    pub video_present_target_id: D3ddiVideoPresentTargetId,
    pub _pad: u32,
    pub h_monitor_source_mode_set: D3dkmtHmonitorSourceModeSet,
    pub p_monitor_source_mode_set_interface: Handle,
}
const _: () = assert!(size_of::<DxgkArgRecommendMonitorModes>() == 0x18);
const _: () = assert!(offset_of!(DxgkArgRecommendMonitorModes, video_present_target_id) == 0x00);
const _: () = assert!(offset_of!(DxgkArgRecommendMonitorModes, h_monitor_source_mode_set) == 0x08);
const _: () = assert!(
    offset_of!(
        DxgkArgRecommendMonitorModes,
        p_monitor_source_mode_set_interface
    ) == 0x10
);

/// `DXGK_MONITORSOURCEMODESET_INTERFACE` (km d3dkmddi.h) — 7 function pointers:
/// GetNumModes, AcquirePreferredModeInfo, AcquireFirstModeInfo,
/// AcquireNextModeInfo, CreateNewModeInfo, AddMode, ReleaseModeInfo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkMonitorSourceModeSetInterface {
    pub pfn: [Handle; 7],
}
const _: () = assert!(size_of::<DxgkMonitorSourceModeSetInterface>() == 0x38);

/// `DXGK_CONNECTION_CHANGE` (km d3dkmddi.h): bitfield u32 at `+0x08` is
/// `TargetId:24 | ConnectionStatus:4 | Reserved:4`; the union at `+0x0c` is
/// `MonitorConnect { LinkTargetType, MonitorConnectFlags }` /
/// `TargetConnect { BaseTargetType, NewTargetId }` / `TargetJoin` (8 B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkConnectionChange {
    pub connection_change_id: u64,
    pub target_id_status: u32,
    pub union_: [u32; 2],
    pub _pad: u32,
}
pub const DXGK_CONNECTION_CHANGE_TARGET_ID_MASK: u32 = 0x00ff_ffff;
pub const DXGK_CONNECTION_CHANGE_STATUS_SHIFT: u32 = 24;
const _: () = assert!(size_of::<DxgkConnectionChange>() == 0x18);
const _: () = assert!(offset_of!(DxgkConnectionChange, connection_change_id) == 0x00);
const _: () = assert!(offset_of!(DxgkConnectionChange, target_id_status) == 0x08);
const _: () = assert!(offset_of!(DxgkConnectionChange, union_) == 0x0c);

/// `DXGK_CONNECTION_USB4_INFO` (km d3dkmddi.h, WDDM 2.9+).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkConnectionUsb4Info {
    pub dpcd_dp_in_adapter_number: u32,
    pub dpcd_usb4_driver_id: u32,
    pub dpcd_usb4_router_topology_id: [u8; 5],
    pub _pad: [u8; 3],
}
const _: () = assert!(size_of::<DxgkConnectionUsb4Info>() == 0x10);

/// `DXGKARG_QUERYCONNECTIONCHANGE` (km d3dkmddi.h). At WDDM <= 2.8 the
/// `Usb4MonitorInfo` member is absent and the struct is 0x18 B — the 24 bytes
/// zeroed by `dxgk_ddi_query_connection_change` (`dxgk.rs:7089`) `[D]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgQueryConnectionChange {
    pub connection_change: DxgkConnectionChange,
    pub usb4_monitor_info: DxgkConnectionUsb4Info,
}
const _: () = assert!(size_of::<DxgkArgQueryConnectionChange>() == 0x28);
const _: () = assert!(offset_of!(DxgkArgQueryConnectionChange, connection_change) == 0x00);
const _: () = assert!(offset_of!(DxgkArgQueryConnectionChange, usb4_monitor_info) == 0x18);
/// Size of `DXGKARG_QUERYCONNECTIONCHANGE` at the registered WDDM 2.6
/// interface version (no `Usb4MonitorInfo`).
pub const DXGKARG_QUERYCONNECTIONCHANGE_SIZE_WDDM2_6: usize = 0x18;

/// `DXGKARG_DISPLAYDETECTCONTROL` (km d3dkmddi.h) — one u32 bitfield:
/// `TargetId:24 | Type:4 | NonDestructiveOnly:1 | Reserved:3`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgDisplayDetectControl {
    pub value: u32,
}
pub const DXGK_DISPLAYDETECTCONTROL_TARGET_ID_MASK: u32 = 0x00ff_ffff;
pub const DXGK_DISPLAYDETECTCONTROL_TYPE_SHIFT: u32 = 24;
pub const DXGK_DISPLAYDETECTCONTROL_NON_DESTRUCTIVE_ONLY: u32 = 1 << 28;
const _: () = assert!(size_of::<DxgkArgDisplayDetectControl>() == 4);

/// `DXGK_SET_TIMING_FLAGS` (km d3dkmddi.h) — currently reserved/zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkSetTimingFlags {
    pub value: u32,
}
/// `DXGK_SET_TIMING_RESULTS` (km d3dkmddi.h): ConnectionStatusChanges:1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkSetTimingResults {
    pub value: u32,
}
pub const DXGK_SET_TIMING_RESULT_CONNECTION_STATUS_CHANGES: u32 = 1 << 0;

/// `DXGK_SET_TIMING_PATH_INFO` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkSetTimingPathInfo {
    pub vid_pn_target_id: D3ddiVideoPresentTargetId,
    /// Union of `D3DDDI_COLOR_SPACE_TYPE` / `D3DDDI_OUTPUT_WIRE_COLOR_SPACE_TYPE`.
    pub output_color_space: u32,
    pub selected_wire_format: D3dkmdtWireFormatAndPreference,
    pub input_flags: u32,
    pub output_flags: u32,
    pub _pad: u32,
    pub target_state: DxgkConnectionChange,
    /// Union of the glitch descriptor struct and `DiagnosticInfo` (u32).
    pub diagnostic_info: u32,
    pub _pad2: u32,
}
const _: () = assert!(size_of::<DxgkSetTimingPathInfo>() == 0x38);
const _: () = assert!(offset_of!(DxgkSetTimingPathInfo, vid_pn_target_id) == 0x00);
const _: () = assert!(offset_of!(DxgkSetTimingPathInfo, output_color_space) == 0x04);
const _: () = assert!(offset_of!(DxgkSetTimingPathInfo, selected_wire_format) == 0x08);
const _: () = assert!(offset_of!(DxgkSetTimingPathInfo, input_flags) == 0x0c);
const _: () = assert!(offset_of!(DxgkSetTimingPathInfo, output_flags) == 0x10);
const _: () = assert!(offset_of!(DxgkSetTimingPathInfo, target_state) == 0x18);
const _: () = assert!(offset_of!(DxgkSetTimingPathInfo, diagnostic_info) == 0x30);

/// `DXGKARG_SETTIMINGSFROMVIDPN` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgSetTimingsFromVidPn {
    pub h_functional_vid_pn: D3dkmtHvidpn,
    pub set_flags: DxgkSetTimingFlags,
    pub _pad: u32,
    pub p_results_flags: Handle,
    pub path_count: u32,
    pub _pad2: u32,
    pub p_set_timing_path_info: Handle,
}
const _: () = assert!(size_of::<DxgkArgSetTimingsFromVidPn>() == 0x28);
const _: () = assert!(offset_of!(DxgkArgSetTimingsFromVidPn, h_functional_vid_pn) == 0x00);
const _: () = assert!(offset_of!(DxgkArgSetTimingsFromVidPn, set_flags) == 0x08);
const _: () = assert!(offset_of!(DxgkArgSetTimingsFromVidPn, p_results_flags) == 0x10);
const _: () = assert!(offset_of!(DxgkArgSetTimingsFromVidPn, path_count) == 0x18);
const _: () = assert!(offset_of!(DxgkArgSetTimingsFromVidPn, p_set_timing_path_info) == 0x20);

/// `DXGKARG_UPDATEACTIVEVIDPNPRESENTPATH` (km d3dkmddi.h) — embeds
/// `D3DKMDT_VIDPN_PRESENT_PATH` by value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgUpdateActiveVidPnPresentPath {
    pub vid_pn_present_path_info: D3dkmdtVidPnPresentPath,
}
const _: () = assert!(size_of::<DxgkArgUpdateActiveVidPnPresentPath>() == 0x168);

/// `DXGKARG_EXCHANGEPRESTARTINFO` (km d3dkmddi.h) `verify-vs-km-header`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgExchangePreStartInfo {
    pub target_id: u32,
    pub _pad: u32,
    pub p_display_info: Handle,
}
const _: () = assert!(size_of::<DxgkArgExchangePreStartInfo>() == 0x10);
const _: () = assert!(offset_of!(DxgkArgExchangePreStartInfo, target_id) == 0x00);
const _: () = assert!(offset_of!(DxgkArgExchangePreStartInfo, p_display_info) == 0x08);

/// `DXGK_PRESENTFLAGS` (km d3dkmddi.h): Blt:1, ColorFill:1, Flip:1,
/// FlipWithNoWait:1, SrcColorKey:1, DstColorKey:1, LinearToSrgb:1, Rotate:1,
/// FlipStereo:1, FlipStereoTemporaryMono:1, FlipStereoPreferRight:1,
/// BltStereoUseRight:1, FlipWithMultiPlaneOverlay:1, RedirectedFlip:1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkPresentFlags {
    pub value: u32,
}
pub const DXGK_PRESENT_FLAG_BLT: u32 = 1 << 0;
pub const DXGK_PRESENT_FLAG_COLOR_FILL: u32 = 1 << 1;
pub const DXGK_PRESENT_FLAG_FLIP: u32 = 1 << 2;
pub const DXGK_PRESENT_FLAG_FLIP_WITH_NO_WAIT: u32 = 1 << 3;
pub const DXGK_PRESENT_FLAG_SRC_COLOR_KEY: u32 = 1 << 4;
pub const DXGK_PRESENT_FLAG_DST_COLOR_KEY: u32 = 1 << 5;
pub const DXGK_PRESENT_FLAG_LINEAR_TO_SRGB: u32 = 1 << 6;
pub const DXGK_PRESENT_FLAG_ROTATE: u32 = 1 << 7;
pub const DXGK_PRESENT_FLAG_FLIP_STEREO: u32 = 1 << 8;
pub const DXGK_PRESENT_FLAG_FLIP_STEREO_TEMPORARY_MONO: u32 = 1 << 9;
pub const DXGK_PRESENT_FLAG_FLIP_STEREO_PREFER_RIGHT: u32 = 1 << 10;
pub const DXGK_PRESENT_FLAG_BLT_STEREO_USE_RIGHT: u32 = 1 << 11;
pub const DXGK_PRESENT_FLAG_FLIP_WITH_MULTIPLANE_OVERLAY: u32 = 1 << 12;
pub const DXGK_PRESENT_FLAG_REDIRECTED_FLIP: u32 = 1 << 13;

/// `DXGKARG_PRESENT` (km d3dkmddi.h). Offsets match the raw reads in
/// `dxgk_ddi_present` (`dxgk.rs:3806`: `pDmaBuffer` u64 `+0x00`, `DmaSize` u32
/// `+0x08`, `Flags` u32 `+0x6c`) `[D]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgPresent {
    pub p_dma_buffer: Handle,
    pub dma_size: u32,
    pub _pad: u32,
    pub p_dma_buffer_private_data: Handle,
    pub dma_buffer_private_data_size: u32,
    pub _pad2: u32,
    /// Union: `pAllocationList` / `pAllocationInfo` / `pPresentMultiPlaneOverlayInfo`.
    pub p_allocation_list: Handle,
    pub p_patch_location_list_out: Handle,
    pub patch_location_list_out_size: u32,
    pub multipass_offset: u32,
    pub color: u32,
    pub dst_rect: Rect,
    pub src_rect: Rect,
    pub sub_rect_cnt: u32,
    // Natural 8-byte alignment places `p_dst_sub_rects` at 0x60 (no explicit pad).
    pub p_dst_sub_rects: Handle,
    pub flip_interval: u32,
    pub flags: DxgkPresentFlags,
    pub dma_buffer_segment_id: u32,
    pub _pad4: u32,
    pub dma_buffer_physical_address: PhysicalAddress,
    pub reserved: u32,
    pub _pad5: u32,
    pub dma_buffer_gpu_virtual_address: D3dgpuVirtualAddress,
    pub num_src_allocations: u32,
    pub num_dst_allocations: u32,
    pub private_driver_data_size: u32,
    pub _pad6: u32,
    pub p_private_driver_data: Handle,
}
const _: () = assert!(size_of::<DxgkArgPresent>() == 0xa8);
const _: () = assert!(offset_of!(DxgkArgPresent, p_dma_buffer) == 0x00);
const _: () = assert!(offset_of!(DxgkArgPresent, dma_size) == 0x08);
const _: () = assert!(offset_of!(DxgkArgPresent, p_dma_buffer_private_data) == 0x10);
const _: () = assert!(offset_of!(DxgkArgPresent, dma_buffer_private_data_size) == 0x18);
const _: () = assert!(offset_of!(DxgkArgPresent, p_allocation_list) == 0x20);
const _: () = assert!(offset_of!(DxgkArgPresent, p_patch_location_list_out) == 0x28);
const _: () = assert!(offset_of!(DxgkArgPresent, patch_location_list_out_size) == 0x30);
const _: () = assert!(offset_of!(DxgkArgPresent, multipass_offset) == 0x34);
const _: () = assert!(offset_of!(DxgkArgPresent, color) == 0x38);
const _: () = assert!(offset_of!(DxgkArgPresent, dst_rect) == 0x3c);
const _: () = assert!(offset_of!(DxgkArgPresent, src_rect) == 0x4c);
const _: () = assert!(offset_of!(DxgkArgPresent, sub_rect_cnt) == 0x5c);
const _: () = assert!(offset_of!(DxgkArgPresent, p_dst_sub_rects) == 0x60);
const _: () = assert!(offset_of!(DxgkArgPresent, flip_interval) == 0x68);
const _: () = assert!(offset_of!(DxgkArgPresent, flags) == 0x6c);
const _: () = assert!(offset_of!(DxgkArgPresent, dma_buffer_segment_id) == 0x70);
const _: () = assert!(offset_of!(DxgkArgPresent, dma_buffer_physical_address) == 0x78);
const _: () = assert!(offset_of!(DxgkArgPresent, dma_buffer_gpu_virtual_address) == 0x88);
const _: () = assert!(offset_of!(DxgkArgPresent, num_src_allocations) == 0x90);
const _: () = assert!(offset_of!(DxgkArgPresent, num_dst_allocations) == 0x94);
const _: () = assert!(offset_of!(DxgkArgPresent, private_driver_data_size) == 0x98);
const _: () = assert!(offset_of!(DxgkArgPresent, p_private_driver_data) == 0xa0);

/// `DxgkDdiPresentToHwQueue` takes the same `DXGKARG_PRESENT` (`[A]`
/// learn.microsoft.com `nc-d3dkmddi-dxgkddi_presenttohwqueue`), so the
/// `DXGKARG_PRESENTTOHWQUEUE` name is an alias.
pub type DxgkArgPresentToHwQueue = DxgkArgPresent;

/// `DXGK_SETPOINTERPOSITIONFLAGS` (km d3dkmddi.h): Visible:1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkSetPointerPositionFlags {
    pub value: u32,
}
pub const DXGK_SETPOINTERPOSITION_FLAG_VISIBLE: u32 = 1 << 0;

/// `DXGKARG_SETPOINTERPOSITION` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgSetPointerPosition {
    pub vid_pn_source_id: D3ddiVideoPresentSourceId,
    pub x: i32,
    pub y: i32,
    pub flags: DxgkSetPointerPositionFlags,
}
const _: () = assert!(size_of::<DxgkArgSetPointerPosition>() == 0x10);
const _: () = assert!(offset_of!(DxgkArgSetPointerPosition, vid_pn_source_id) == 0x00);
const _: () = assert!(offset_of!(DxgkArgSetPointerPosition, x) == 0x04);
const _: () = assert!(offset_of!(DxgkArgSetPointerPosition, y) == 0x08);
const _: () = assert!(offset_of!(DxgkArgSetPointerPosition, flags) == 0x0c);

/// `DXGK_POINTERFLAGS` (km d3dkmddi.h): Monochrome:1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkPointerFlags {
    pub value: u32,
}
pub const DXGK_POINTER_FLAG_MONOCHROME: u32 = 1 << 0;

/// `DXGKARG_SETPOINTERSHAPE` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgSetPointerShape {
    pub flags: DxgkPointerFlags,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub vid_pn_source_id: D3ddiVideoPresentSourceId,
    pub _pad: u32,
    pub p_pixels: Handle,
    pub x_hot: u32,
    pub y_hot: u32,
}
const _: () = assert!(size_of::<DxgkArgSetPointerShape>() == 0x28);
const _: () = assert!(offset_of!(DxgkArgSetPointerShape, flags) == 0x00);
const _: () = assert!(offset_of!(DxgkArgSetPointerShape, width) == 0x04);
const _: () = assert!(offset_of!(DxgkArgSetPointerShape, height) == 0x08);
const _: () = assert!(offset_of!(DxgkArgSetPointerShape, pitch) == 0x0c);
const _: () = assert!(offset_of!(DxgkArgSetPointerShape, vid_pn_source_id) == 0x10);
const _: () = assert!(offset_of!(DxgkArgSetPointerShape, p_pixels) == 0x18);
const _: () = assert!(offset_of!(DxgkArgSetPointerShape, x_hot) == 0x20);
const _: () = assert!(offset_of!(DxgkArgSetPointerShape, y_hot) == 0x24);

/// `DXGKARG_SETPALETTE` (km d3dkmddi.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgSetPalette {
    pub vid_pn_source_id: D3ddiVideoPresentSourceId,
    pub first_entry: u32,
    pub num_entries: u32,
    pub _pad: u32,
    pub p_palette: Handle,
}
const _: () = assert!(size_of::<DxgkArgSetPalette>() == 0x18);
const _: () = assert!(offset_of!(DxgkArgSetPalette, vid_pn_source_id) == 0x00);
const _: () = assert!(offset_of!(DxgkArgSetPalette, first_entry) == 0x04);
const _: () = assert!(offset_of!(DxgkArgSetPalette, num_entries) == 0x08);
const _: () = assert!(offset_of!(DxgkArgSetPalette, p_palette) == 0x10);

/// `DXGKARG_SYSTEM_DISPLAY_ENABLE_FLAGS` (dispmprt.h) — reserved/zero.
/// `DxgkDdiSystemDisplayEnable(MiniportDeviceContext, TargetId,
/// pFlags, pWidth, pHeight, pColorFormat)` passes these as separate args
/// (see `dxgk.rs:6900` signature `[D]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgSystemDisplayEnableFlags {
    pub value: u32,
}
const _: () = assert!(size_of::<DxgkArgSystemDisplayEnableFlags>() == 4);

/// `DxgkDdiSystemDisplayWrite(MiniportDeviceContext, pSource, SourceWidth,
/// SourceHeight, SourceStride, PositionX, PositionY)` — separate args
/// (`dxgk.rs:6911` `[D]`); modeled as one struct for the Phase-2 caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkArgSystemDisplayWrite {
    pub p_source: Handle,
    pub source_width: u32,
    pub source_height: u32,
    pub source_stride: u32,
    pub pos_x: u32,
    pub pos_y: u32,
}
// Size rounds up to 0x20 because of the 8-byte-aligned `p_source` pointer.
const _: () = assert!(size_of::<DxgkArgSystemDisplayWrite>() == 0x20);
const _: () = assert!(offset_of!(DxgkArgSystemDisplayWrite, p_source) == 0x00);
const _: () = assert!(offset_of!(DxgkArgSystemDisplayWrite, source_width) == 0x08);
const _: () = assert!(offset_of!(DxgkArgSystemDisplayWrite, source_height) == 0x0c);
const _: () = assert!(offset_of!(DxgkArgSystemDisplayWrite, source_stride) == 0x10);
const _: () = assert!(offset_of!(DxgkArgSystemDisplayWrite, pos_x) == 0x14);
const _: () = assert!(offset_of!(DxgkArgSystemDisplayWrite, pos_y) == 0x18);

/// `DXGK_DISPLAY_INFORMATION` (`d3dkmdt.h:1474-1483`) — the `DisplayInfo` out
/// param of `DxgkDdiStopDeviceAndReleasePostDisplayOwnership`. Note: the port
/// zeroes 0x28 B at `dxgk.rs:6886` `[D]`, 8 bytes beyond this 0x20-B struct.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkDisplayInformation {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub color_format: D3ddiFormat,
    pub physic_address: PhysicalAddress,
    pub target_id: D3ddiVideoPresentTargetId,
    pub acpi_id: u32,
}
const _: () = assert!(size_of::<DxgkDisplayInformation>() == 0x20);
const _: () = assert!(offset_of!(DxgkDisplayInformation, width) == 0x00);
const _: () = assert!(offset_of!(DxgkDisplayInformation, height) == 0x04);
const _: () = assert!(offset_of!(DxgkDisplayInformation, pitch) == 0x08);
const _: () = assert!(offset_of!(DxgkDisplayInformation, color_format) == 0x0c);
const _: () = assert!(offset_of!(DxgkDisplayInformation, physic_address) == 0x10);
const _: () = assert!(offset_of!(DxgkDisplayInformation, target_id) == 0x18);
const _: () = assert!(offset_of!(DxgkDisplayInformation, acpi_id) == 0x1c);
/// Bytes zeroed by the `dxgk.rs:6886` handler `[D]`.
pub const DXGK_DISPLAY_INFORMATION_ZEROED_BY_PORT: usize = 0x28;

/// `DXGK_ALLOCATIONLIST` (km d3dkmddi.h) — one element of the
/// `DXGKARG_PRESENT.pAllocationList` array. Layout machine-checked against the
/// public WDK syntax block on learn.microsoft.com (`ns-d3dkmddi-_dxgk_allocationlist`):
/// `HANDLE hDeviceSpecificAllocation`; bitfield `WriteOperation:1 | SegmentId:5 |
/// Reserved:26`; then, for `DXGKDDI_INTERFACE_VERSION >= WDDM2_0`, a union of
/// `PHYSICAL_ADDRESS PhysicalAddress` / `D3DGPU_VIRTUAL_ADDRESS VirtualAddress`.
/// Natural x64 alignment places the union at +0x10 (8-byte aligned) `[A]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DxgkAllocationList {
    pub h_device_specific_allocation: Handle,
    /// `WriteOperation` (bit 0) | `SegmentId` (bits 1..=5, mask 0x2E) | `Reserved`.
    pub flags: u32,
    pub _pad: u32,
    /// Union arm (`PhysicalAddress` / `VirtualAddress`, WDDM 2.0+). Valid pre-patch
    /// information only when `segment_id() != 0` (WDK `DxgkDdiPresent` remarks).
    pub address: u64,
}
const _: () = assert!(size_of::<DxgkAllocationList>() == 0x18);
const _: () = assert!(offset_of!(DxgkAllocationList, h_device_specific_allocation) == 0x00);
const _: () = assert!(offset_of!(DxgkAllocationList, flags) == 0x08);
const _: () = assert!(offset_of!(DxgkAllocationList, address) == 0x10);

impl DxgkAllocationList {
    /// `WriteOperation` bit (allocation can be written anywhere in the DMA buffer).
    pub const fn write_operation(self) -> bool {
        self.flags & 0x1 != 0
    }
    /// `SegmentId` bitfield (bits 1..=5). Nonzero => pre-patch info is provided
    /// for this element (WDK `DxgkDdiPresent` remarks `[A]`).
    pub const fn segment_id(self) -> u32 {
        (self.flags & 0x2e) >> 1
    }
}

/// Index of the source allocation inside `DXGKARG_PRESENT.pAllocationList`.
/// `[A]` MicrosoftDocs `DXGKARG_PRESENT` page: the source handle is read from
/// "`pAllocationList`[`DXGK_PRESENT_SOURCE_INDEX`] (that is, **element 1**)",
/// the destination from "**element 2**", and "the first element (**element 0**)
/// is always **NULL**". The `#define` itself lives in the km header, which is
/// not installed on this host — flagged verify-vs-km-header.
pub const DXGK_PRESENT_SOURCE_INDEX: usize = 1;
/// Index of the destination allocation inside `DXGKARG_PRESENT.pAllocationList`
/// (see `DXGK_PRESENT_SOURCE_INDEX`; verify-vs-km-header).
pub const DXGK_PRESENT_DESTINATION_INDEX: usize = 2;
/// Number of leading `DXGK_ALLOCATIONLIST` elements a present arg carries
/// (element 0 always NULL + source + destination) `[A]`.
pub const DXGK_PRESENT_ALLOCATION_LIST_ELEMENTS: usize = 3;

#[cfg(test)]
mod vidpn_tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    #[test]
    fn vidpn_scalar_and_leaf_layouts() {
        assert_eq!(size_of::<D3ddiRational>(), 8);
        assert_eq!(offset_of!(D3ddiRational, denominator), 4);
        assert_eq!(size_of::<D3ddiRgba>(), 4);
        assert_eq!(size_of::<Point>(), 8);
        assert_eq!(size_of::<Rect>(), 16);
        assert_eq!(size_of::<D3dkmdt2dRegion>(), 8);
        assert_eq!(size_of::<D3dkmdtColorCoeffDynamicRanges>(), 0x10);
        assert_eq!(size_of::<D3dkmdtGraphicsRenderingFormat>(), 0x20);
        assert_eq!(size_of::<D3dkmdtVidPnSourceMode>(), 0x28);
        assert_eq!(size_of::<D3dkmdtVideoPresentSource>(), 8);
        assert_eq!(size_of::<D3dkmdtVideoPresentTarget>(), 0x14);
        assert_eq!(size_of::<D3dkmdtVideoSignalInfo>(), 0x38);
        assert_eq!(align_of::<D3dkmdtVideoSignalInfo>(), 8);
        assert_eq!(offset_of!(D3dkmdtVideoSignalInfo, pixel_rate), 0x28);
        assert_eq!(size_of::<D3dkmdtVidPnTargetMode>(), 0x50);
        assert_eq!(size_of::<D3dkmdtVidPnHwCapability>(), 4);
        assert_eq!(size_of::<D3dkmdtMonitorSourceMode>(), 0x60);
        assert_eq!(size_of::<D3dkmdtFrequencyRange>(), 0x20);
        assert_eq!(size_of::<D3dkmdtMonitorFrequencyRange>(), 0x30);
        assert_eq!(size_of::<D3dkmdtVidPnPresentPathTransformation>(), 0x10);
        assert_eq!(size_of::<D3dkmdtVidPnPresentPathCopyProtection>(), 0x10c);
        assert_eq!(size_of::<D3dkmdtGammaRamp>(), 0x18);
        assert_eq!(size_of::<D3dkmdtVidPnPresentPath>(), 0x168);
        assert_eq!(size_of::<D3dkmdtMonitorDescriptor>(), 0x20);
        assert_eq!(size_of::<D3dkmdtPreemptionCaps>(), 8);
    }

    #[test]
    fn dxgk_child_and_descriptor_layouts_match_dxgk_rs_raw_reads() {
        // dxgk.rs:2380 writes child descriptor fields at these raw offsets [D].
        assert_eq!(size_of::<DxgkChildDescriptor>(), 0x1c);
        assert_eq!(offset_of!(DxgkChildDescriptor, child_device_type), 0x00);
        assert_eq!(offset_of!(DxgkChildDescriptor, capabilities), 0x04);
        assert_eq!(offset_of!(DxgkChildCapabilities, r#type), 0x00);
        assert_eq!(
            offset_of!(DxgkVideoOutputCapabilities, interface_technology),
            0x00
        );
        assert_eq!(
            offset_of!(DxgkVideoOutputCapabilities, monitor_orientation_awareness),
            0x04
        );
        assert_eq!(
            offset_of!(DxgkVideoOutputCapabilities, supports_sdtv_modes),
            0x08
        );
        assert_eq!(offset_of!(DxgkChildCapabilities, hpd_awareness), 0x0c);
        assert_eq!(offset_of!(DxgkChildDescriptor, acpi_uid), 0x14);
        assert_eq!(offset_of!(DxgkChildDescriptor, child_uid), 0x18);

        assert_eq!(size_of::<DxgkArgQueryChildStatus>(), 0x10);
        assert_eq!(offset_of!(DxgkArgQueryChildStatus, value), 0x08);
        assert_eq!(size_of::<DxgkDeviceDescriptor>(), 0x10);
        assert_eq!(offset_of!(DxgkDeviceDescriptor, descriptor_buffer), 0x08);
    }

    #[test]
    fn vidpn_arg_layouts() {
        assert_eq!(size_of::<DxgkArgIsSupportedVidPn>(), 0x10);
        assert_eq!(size_of::<DxgkArgSetVidPnSourceAddress>(), 0xe40);
        assert_eq!(
            offset_of!(DxgkArgSetVidPnSourceAddress, context_count),
            0x18
        );
        assert_eq!(size_of::<DxgkArgSetVidPnSourceVisibility>(), 8);
        assert_eq!(size_of::<DxgkArgGetScanLine>(), 0x0c);
        assert_eq!(offset_of!(DxgkArgGetScanLine, scan_line), 0x08);
        assert_eq!(size_of::<DxgkArgControlInterrupt2>(), 8);
        assert_eq!(size_of::<DxgkArgControlInterrupt3>(), 0x0c);
        // Stock 621.47 writes capability value 7 at +0x10 [D] parity.md:749.
        assert_eq!(size_of::<DxgkArgQueryVidPnHwCapability>(), 0x18);
        assert_eq!(
            offset_of!(DxgkArgQueryVidPnHwCapability, vid_pn_hw_caps),
            0x10
        );
        assert_eq!(size_of::<DxgkArgRecommendVidPnTopology>(), 0x18);
        assert_eq!(size_of::<DxgkArgEnumVidPnCofuncModality>(), 0x18);
        assert_eq!(offset_of!(DxgkArgEnumVidPnCofuncModality, enum_pivot), 0x0c);
        assert_eq!(size_of::<DxgkVidPnCofuncModality>(), 0x18);
        assert_eq!(size_of::<DxgkArgCommitVidPn>(), 0x20);
        assert_eq!(offset_of!(DxgkArgCommitVidPn, flags), 0x18);
        assert_eq!(size_of::<DxgkArgRecommendFunctionalVidPn>(), 0x30);
        assert_eq!(size_of::<DxgkArgRecommendMonitorModes>(), 0x18);
        assert_eq!(size_of::<DxgkVidPnTopologyInterface>(), 0x60);
        assert_eq!(size_of::<DxgkVidPnSourceModeSetInterface>(), 0x40);
        assert_eq!(size_of::<DxgkVidPnTargetModeSetInterface>(), 0x40);
        assert_eq!(size_of::<DxgkMonitorSourceModeSetInterface>(), 0x38);
        assert_eq!(size_of::<DxgkVidPnSourceMode>(), 0x28);
        assert_eq!(size_of::<DxgkVidPnTargetMode>(), 0x50);
    }

    #[test]
    fn timing_connection_and_present_layouts() {
        assert_eq!(size_of::<DxgkConnectionChange>(), 0x18);
        assert_eq!(size_of::<DxgkConnectionUsb4Info>(), 0x10);
        assert_eq!(size_of::<DxgkArgQueryConnectionChange>(), 0x28);
        assert_eq!(DXGKARG_QUERYCONNECTIONCHANGE_SIZE_WDDM2_6, 0x18); // dxgk.rs:7089 zeroes 24 B [D]
        assert_eq!(size_of::<DxgkArgDisplayDetectControl>(), 4);
        assert_eq!(size_of::<DxgkSetTimingPathInfo>(), 0x38);
        assert_eq!(size_of::<DxgkArgSetTimingsFromVidPn>(), 0x28);
        assert_eq!(size_of::<DxgkArgUpdateActiveVidPnPresentPath>(), 0x168);
        assert_eq!(size_of::<DxgkArgExchangePreStartInfo>(), 0x10);
        // dxgk.rs:3806 reads pDmaBuffer@0x00 (u64), DmaSize@0x08 (u32), Flags@0x6c (u32) [D].
        assert_eq!(size_of::<DxgkArgPresent>(), 0xa8);
        assert_eq!(offset_of!(DxgkArgPresent, p_dma_buffer), 0x00);
        assert_eq!(offset_of!(DxgkArgPresent, dma_size), 0x08);
        assert_eq!(offset_of!(DxgkArgPresent, flags), 0x6c);
        assert_eq!(size_of::<DxgkArgPresentToHwQueue>(), 0xa8);
        assert_eq!(size_of::<DxgkArgSetPointerPosition>(), 0x10);
        assert_eq!(size_of::<DxgkArgSetPointerShape>(), 0x28);
        assert_eq!(size_of::<DxgkArgSetPalette>(), 0x18);
        assert_eq!(size_of::<DxgkArgSystemDisplayEnableFlags>(), 4);
        assert_eq!(size_of::<DxgkArgSystemDisplayWrite>(), 0x20);
        assert_eq!(offset_of!(DxgkArgSystemDisplayWrite, pos_y), 0x18);
        assert_eq!(size_of::<DxgkDisplayInformation>(), 0x20);
        assert_eq!(DXGK_DISPLAY_INFORMATION_ZEROED_BY_PORT, 0x28); // dxgk.rs:6886 [D]
    }

    #[test]
    fn flag_bit_constants_match_wdk_bitfields() {
        // D3DKMDT_VIDPN_HW_CAPABILITY: Rotation|Scaling|Cloning = 7 (stock value [D]).
        assert_eq!(
            D3DKMDT_VIDPN_HW_CAP_DRIVER_ROTATION
                | D3DKMDT_VIDPN_HW_CAP_DRIVER_SCALING
                | D3DKMDT_VIDPN_HW_CAP_DRIVER_CLONING,
            7
        );
        assert_eq!(DXGK_SET_TIMING_RESULT_CONNECTION_STATUS_CHANGES, 1);
        assert_eq!(DXGKARG_COMMITVIDPN_FLAG_USE_VID_PN_SCALING, 1);
        assert_eq!(DXGK_PRESENT_FLAG_FLIP, 4);
        assert_eq!(DXGK_PRESENT_FLAG_BLT, 1);
        assert_eq!(DXGK_PRESENT_FLAG_COLOR_FILL, 2);
        assert_eq!(DXGK_PRESENT_FLAG_FLIP_WITH_NO_WAIT, 8);
        assert_eq!(DXGK_PRESENT_FLAG_SRC_COLOR_KEY, 1 << 4);
        assert_eq!(DXGK_PRESENT_FLAG_DST_COLOR_KEY, 1 << 5);
        assert_eq!(DXGK_PRESENT_FLAG_LINEAR_TO_SRGB, 1 << 6);
        assert_eq!(DXGK_PRESENT_FLAG_ROTATE, 1 << 7);
        assert_eq!(DXGK_PRESENT_FLAG_FLIP_WITH_MULTIPLANE_OVERLAY, 1 << 12);
        assert_eq!(DXGK_PRESENT_FLAG_REDIRECTED_FLIP, 1 << 13);
        assert_eq!(DXGK_PRESENT_SOURCE_INDEX, 1);
        assert_eq!(DXGK_PRESENT_DESTINATION_INDEX, 2);
        assert_eq!(DXGK_PRESENT_ALLOCATION_LIST_ELEMENTS, 3);
        assert_eq!(DXGK_CONNECTION_CHANGE_TARGET_ID_MASK, 0x00ff_ffff);
        assert_eq!(DXGK_DISPLAYDETECTCONTROL_NON_DESTRUCTIVE_ONLY, 1 << 28);
    }

    #[test]
    fn present_allocation_list_layout_matches_wdk_syntax() {
        // DXGK_ALLOCATIONLIST per the learn.microsoft.com syntax block [A]:
        // HANDLE @0x00, WriteOperation:1|SegmentId:5|Reserved:26 @0x08,
        // PhysicalAddress/VirtualAddress union @0x10, size 0x18.
        assert_eq!(size_of::<DxgkAllocationList>(), 0x18);
        assert_eq!(
            offset_of!(DxgkAllocationList, h_device_specific_allocation),
            0x00
        );
        assert_eq!(offset_of!(DxgkAllocationList, flags), 0x08);
        assert_eq!(offset_of!(DxgkAllocationList, address), 0x10);
        // Bitfield helpers: WriteOperation bit0, SegmentId bits 1..=5 (mask 0x2E).
        let e = DxgkAllocationList {
            h_device_specific_allocation: 0xdea_d00d,
            flags: 0x1 | (0x15 << 1),
            _pad: 0,
            address: 0x1_0000_0000,
        };
        assert!(e.write_operation());
        assert_eq!(e.segment_id(), 0x15);
        let e2 = DxgkAllocationList {
            h_device_specific_allocation: 0,
            flags: 0,
            _pad: 0,
            address: 0,
        };
        assert!(!e2.write_operation());
        assert_eq!(e2.segment_id(), 0);
    }
}
