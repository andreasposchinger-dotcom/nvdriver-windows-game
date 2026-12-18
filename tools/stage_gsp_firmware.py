#!/usr/bin/env python3
"""Stages local NVIDIA DriverStore GSP/FMC/Bootloader firmware for live GB202/GB203 bring-up.

Reads the locally installed stock NVIDIA DriverStore package on the host machine
(`C:\\Windows\\System32\\DriverStore\\FileRepository\\nv_dispi.inf_amd64_*\\`) and writes
three runtime firmware artifacts into `C:\\Windows\\System32\\drivers\\` (override with
`--out-dir`; inspect first with `--dry-run`, which writes nothing):

  1. `gsp_ga10x.bin`         - Direct copy of the DriverStore GSP-RM ELF64 image
                               (Blackwell/GB20x keeps the ga10x naming) [O].
  2. `fmc_<arch>.bin`        - Clean ELF32 container (`image`, `hash`, `publickey`,
                               `signature`) extracted from the local `nvlddmkm.sys` PROD
                               GSP-FMC `BINDATA_ARCHIVE` (SHA-384 verified against `image`).
  3. `bootloader_<arch>.bin` - `nvfw_bin_hdr` + `RM_RISCV_UCODE_DESC` + RISC-V bootloader
                               image extracted from the local `nvlddmkm.sys` PROD bootloader
                               `BINDATA_ARCHIVE`.

`<arch>` is `gb202` (default, unchanged behavior) or `gb203` (`--arch gb203`, RTX 5070 Ti,
VEN_10DE DEV_2C05). Runtime staging (writing into System32\\drivers) is performed later by
the user, elevated; this script only READS the user's own locally installed stock driver.
NEVER commits or writes proprietary firmware into the repository tree.

Evidence tags: [O] observed on this host, [A] static-analysis assumption,
[V] offline synthetic-fixture test. No live / bare-metal verification is claimed.

Host evidence [O] (stock driver 32.0.16.2140, `nvlddmkm.sys` 102,267,112 B, image base
0x140000000; active DriverStore folder `nv_dispi.inf_amd64_a627cd0923d8a1e4`, matched via
`DEVPKEY_Device_DriverInfPath` -> `oem74.inf` SHA-256 equality with the folder's
`nv_dispi.inf`; the other two `nv_dispi.inf_amd64_*` folders hold only stale `nvcubins.bin`):

  - The KernelGsp HAL-init dispatch (VA 0x140643e40) selects FMC/bootloader BINDATA
    archives by a u16 chip selector (family = sel>>5, low5 = sel&0x1f) gated on role == 1,
    storing archive pointers into HAL slots 0x7C8/0x7D0/0x7E0 (FMC) and 0x790 (bootloader).
  - 28 SHA-384-verified FMC archives exist in two signature tiers (97 B pubkey / 96 B sig
    vs 384 B / 384 B) plus 6 bootloader archives (`RM_RISCV_UCODE_DESC` v6/v7).
  - The family-2 / low5 in 1..5 dispatch case (pre-lea pattern `ff c8 83 f8 04` =
    `dec eax; cmp eax,4`) stores FMC slot 0x7D0 @ 0x141df5d90 (97/96 tier) and bootloader
    slot 0x790 @ 0x141df6100 (desc v7). The pre-existing GB202 heuristic resolves to
    exactly this case on this driver [O].
  - The family-2 / low5 in 6..7 dispatch case stores FMC slot 0x7D0 @ 0x141df5d40
    (384/384 tier) and bootloader slot 0x790 @ 0x141df60b0 (desc v7) [O disassembly].

GB203 chip-selector hypothesis [A] -- NOT directly observed; two candidates:

  H2 (default for `--arch gb203`): GB203 shares the GB202 dispatch case (family-2 /
  low5 in 1..5). Support: repo note "GB202 ... arch selector 41h" (low5 = 1); the sibling
  nvdriver project observed all GB20x boards (including RTX 5070 Ti) booting GSP-RM with
  one shared gb202 firmware pack [H in sibling, not re-verified here]; the repo
  `parse_fmc` only accepts the 97/96 signature tier (src/nvidia/src/gpu/fsp.rs:49-51),
  which the H1 FMC archive would violate. `--arch gb203` stages the H2 archives as
  `fmc_gb203.bin` / `bootloader_gb203.bin`.

  H1 (documented alternative): GB203 selector low5 in 6..7 -> FMC @ 0x141df5d40 +
  bootloader @ 0x141df60b0 on this driver build. Select manually with
  `--fmc-archive-va 0x141df5d40 --bl-archive-va 0x141df60b0` (VAs are driver-build
  specific; re-derive with `--list-archives` on other builds). WARNING: the H1 FMC
  archive is 384/384-tier and will be rejected by the current repo `parse_fmc` (97/96) --
  driver-side follow-up required before use.

Bootloader desc layout [O]/[A]: the v7 descs on this driver read (at the repo
`parse_riscv_bootloader` offsets +0x20/+0x28/+0x30) as manifest=0, data=0xa00,
code=0xf200 (BL @ 0x141df6100); raw dwords +0x24=0xa00, +0x2c=0xe800, +0x34=0x37000
suggest an alternative stride-8 layout. The desc is copied verbatim either way; which
layout is semantically correct for v7 descs is UNVERIFIED [A] -- verify on the first
boot (stage 1) before trusting the manifest/data/code offsets.

Driver-side expectations (repo, file:line): `kernel-wddm/src/firmware.rs:111,423`
(`gsp_ga10x.bin`), `kernel-wddm/src/firmware.rs:432-488` (hardcoded
`\\SystemRoot\\System32\\drivers\\fmc_gb202.bin` / `bootloader_gb202.bin`),
`kernel-wddm/src/gsp_session.rs:918-955` (hardcoded gb202 loaders +
`ArchFamily::Blackwell2`). GB203 staging therefore needs a driver-side filename
follow-up (out of scope here) before the miniport loads `fmc_gb203.bin` /
`bootloader_gb203.bin`.
"""

from __future__ import annotations

import argparse
import glob
import hashlib
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path
from typing import Dict, List, Optional, Tuple

DEF_DRIVER_STORE_ROOT = r"C:\Windows\System32\DriverStore\FileRepository"
GSP_FILE = "gsp_ga10x.bin"  # GB202 and GB203 (Blackwell) both use the ga10x naming [O]


class PeImage:
    def __init__(self, data: bytes) -> None:
        self.data = data
        pe_off = struct.unpack_from("<I", data, 0x3C)[0]
        if data[pe_off : pe_off + 4] != b"PE\0\0":
            raise ValueError("Invalid PE signature")
        nsec = struct.unpack_from("<H", data, pe_off + 6)[0]
        opt_sz = struct.unpack_from("<H", data, pe_off + 20)[0]
        self.image_base = struct.unpack_from("<Q", data, pe_off + 24 + 24)[0]
        sec_off = pe_off + 24 + opt_sz
        self.sections: List[Tuple[str, int, int, int, int]] = []
        for i in range(nsec):
            o = sec_off + i * 40
            name = data[o : o + 8].rstrip(b"\0").decode("ascii", "replace")
            vsz, rva, rsz, raw = struct.unpack_from("<IIII", data, o + 8)
            self.sections.append((name, rva, vsz, raw, rsz))

    def va_to_off(self, va: int) -> Optional[int]:
        rva = va - self.image_base
        if rva < 0:
            return None
        for _, srva, svsz, sraw, srsz in self.sections:
            if srva <= rva < srva + max(svsz, srsz):
                off = sraw + (rva - srva)
                if 0 <= off < len(self.data):
                    return off
        return None

    def read_bindata_storage(self, psto_va: int) -> Optional[bytes]:
        off = self.va_to_off(psto_va)
        if off is None or off + 20 > len(self.data):
            return None
        actual_sz, comp_sz, pdata_va, flags = struct.unpack_from("<IIQI", self.data, off)
        if actual_sz == 0 or actual_sz > 0x400000:
            return None
        doff = self.va_to_off(pdata_va)
        if doff is None:
            return None
        if flags & 1:
            if comp_sz == 0 or doff + comp_sz > len(self.data):
                return None
            try:
                out = zlib.decompressobj(-15).decompress(self.data[doff : doff + comp_sz])
            except zlib.error:
                return None
            return out if len(out) == actual_sz else None
        if doff + actual_sz > len(self.data):
            return None
        return self.data[doff : doff + actual_sz]

    def read_bindata_archive(self, archive_va: int) -> Optional[Dict[int, bytes]]:
        off = self.va_to_off(archive_va)
        if off is None or off + 8 > len(self.data):
            return None
        entry_num, pad = struct.unpack_from("<II", self.data, off)
        if pad != 0 or not (1 <= entry_num <= 16):
            return None
        if off + 8 + entry_num * 16 > len(self.data):
            return None
        out: Dict[int, bytes] = {}
        for i in range(entry_num):
            label, pad2, psto_va = struct.unpack_from("<IIQ", self.data, off + 8 + i * 16)
            if pad2 != 0:
                return None
            blob = self.read_bindata_storage(psto_va)
            if blob is None:
                return None
            out[label] = blob
        return out


def find_gb202_hal_archives(pe: PeImage) -> Tuple[Dict[int, bytes], Dict[int, bytes]]:
    """Locates GB202 PROD GSP-FMC and RISC-V bootloader archives via KernelGsp HAL init."""
    # Search primary `.text` section for `lea <reg>, [rip+disp32]` targeting tiny getter stubs
    # `48 8d 05 <disp32> c3` (`lea rax, [rip+disp32]; ret`) whose returned BINDATA_ARCHIVE
    # matches GB202 FMC (`0x23/0x17/0x34/0x39`) or GB202 RISC-V bootloader (`0x25/0x13/0x27/0x14`)
    # and is assigned immediately after a `cmp <reg>, 4; ja` (`GB202..GB207`) dispatch.
    _, t_rva, _, t_raw, t_rsz = pe.sections[0]
    text = pe.data[t_raw : t_raw + t_rsz]

    fmc_candidates: List[Tuple[int, int, Dict[int, bytes]]] = []
    bl_candidates: List[Tuple[int, int, Dict[int, bytes]]] = []

    pos = 0
    while True:
        pos = text.find(b"\x48\x8d\x05", pos)
        if pos == -1 or pos + 8 > len(text):
            break
        if text[pos + 7] == 0xC3:
            stub_va = pe.image_base + t_rva + pos
            disp = struct.unpack_from("<i", text, pos + 3)[0]
            arch_va = stub_va + 7 + disp
            arch = pe.read_bindata_archive(arch_va)
            if arch is not None:
                keys = set(arch.keys())
                if {0x23, 0x17, 0x34, 0x39}.issubset(keys):
                    if (
                        len(arch[0x17]) == 48
                        and len(arch[0x34]) == 97
                        and len(arch[0x39]) == 96
                        and hashlib.sha384(arch[0x23]).digest() == arch[0x17]
                    ):
                        fmc_candidates.append((stub_va, arch_va, arch))
                elif {0x27, 0x14}.issubset(keys) and len(arch[0x14]) >= 0x34:
                    desc_ver = struct.unpack_from("<I", arch[0x14], 0)[0]
                    if desc_ver >= 5 and len(arch[0x27]) >= 0x10000:
                        bl_candidates.append((stub_va, arch_va, arch))
        pos += 1

    def referenced_in_gb202_dispatch(stub_va: int, target_slot: int) -> bool:
        """Checks whether `stub_va` is loaded by `lea reg, [rip+disp]` near a GB202 `cmp reg, 4`
        and stored into `KernelGsp` HAL slot `target_slot` (directly or via short `jmp rel8`)."""
        slot_bytes = struct.pack("<I", target_slot)
        p = 0
        while True:
            p = text.find(b"\x48\x8d", p)
            if p == -1 or p + 7 > len(text):
                break
            modrm = text[p + 2]
            if (modrm & 0xC7) == 0x05:
                disp = struct.unpack_from("<i", text, p + 3)[0]
                ins_va = pe.image_base + t_rva + p
                if ins_va + 7 + disp == stub_va:
                    window = text[max(0, p - 12) : p]
                    # GB202..GB207 HAL switch: `ff c8 83 f8 04` (`dec eax; cmp eax, 4`)
                    has_cmp4 = b"\xff\xc8\x83\xf8\x04" in window
                    if has_cmp4:
                        after = text[p + 7 : p + 32]
                        if slot_bytes in after:
                            return True
                        # Follow single short `jmp rel8` (`eb xx`) to the shared slot store.
                        if len(after) >= 2 and after[0] == 0xEB:
                            rel8 = struct.unpack_from("<b", after, 1)[0]
                            jmp_dst = p + 7 + 2 + rel8
                            if 0 <= jmp_dst < len(text) - 24:
                                if slot_bytes in text[jmp_dst : jmp_dst + 24]:
                                    return True
            p += 1
        return False

    gb202_fmc = [c for c in fmc_candidates if referenced_in_gb202_dispatch(c[0], 0x7D0)]
    gb202_bl = [c for c in bl_candidates if referenced_in_gb202_dispatch(c[0], 0x790)]

    if len(gb202_fmc) != 1:
        raise RuntimeError(
            f"Expected exactly 1 GB202 PROD FMC archive, found {len(gb202_fmc)} "
            f"(total FMC candidates: {len(fmc_candidates)})"
        )
    if len(gb202_bl) != 1:
        raise RuntimeError(
            f"Expected exactly 1 GB202 PROD bootloader archive, found {len(gb202_bl)} "
            f"(total BL candidates: {len(bl_candidates)})"
        )

    print(f"Resolved GB202 PROD FMC archive @ {hex(gb202_fmc[0][1])} (stub {hex(gb202_fmc[0][0])})")
    print(f"Resolved GB202 PROD Bootloader archive @ {hex(gb202_bl[0][1])} (stub {hex(gb202_bl[0][0])})")
    return gb202_fmc[0][2], gb202_bl[0][2]


def build_elf32_fmc(image: bytes, digest: bytes, pkey: bytes, sig: bytes) -> bytes:
    """Packs `(image, hash, publickey, signature)` into the ELF32 layout parsed by `fsp::parse_fmc`."""
    sections = [
        (b"image", image),
        (b"hash", digest),
        (b"publickey", pkey),
        (b"signature", sig),
    ]
    shstrtab = bytearray(b"\0")
    name_offsets: List[int] = []
    for name, _ in sections:
        name_offsets.append(len(shstrtab))
        shstrtab.extend(name + b"\0")
    shstrtab_name_off = len(shstrtab)
    shstrtab.extend(b".shstrtab\0")

    ehdr_size = 52
    shnum = 1 + len(sections) + 1  # null + 4 payload + .shstrtab
    shstrndx = shnum - 1

    body = bytearray()
    sec_meta: List[Tuple[int, int, int]] = []  # (name_off, file_off, size)
    for (name_off, (_, payload)) in zip(name_offsets, sections):
        while (ehdr_size + len(body)) % 16 != 0:
            body.append(0)
        file_off = ehdr_size + len(body)
        body.extend(payload)
        sec_meta.append((name_off, file_off, len(payload)))

    shstr_off = ehdr_size + len(body)
    body.extend(shstrtab)
    while (ehdr_size + len(body)) % 4 != 0:
        body.append(0)
    shoff = ehdr_size + len(body)

    # ELF32 little-endian header (`e_ident[0..4] = 0x7fELF`, class=1, data=1, version=1)
    ehdr = struct.pack(
        "<16sHHIIIIIHHHHHH",
        b"\x7fELF\x01\x01\x01" + b"\0" * 9,
        1,          # ET_REL
        0,          # EM_NONE
        1,          # EV_CURRENT
        0,          # e_entry
        0,          # e_phoff
        shoff,      # e_shoff
        0,          # e_flags
        ehdr_size,  # e_ehsize
        0,          # e_phentsize
        0,          # e_phnum
        40,         # e_shentsize
        shnum,      # e_shnum
        shstrndx,   # e_shstrndx
    )
    assert len(ehdr) == ehdr_size

    shdrs = bytearray(40)  # SHT_NULL
    for name_off, file_off, size in sec_meta:
        shdrs.extend(struct.pack("<IIIIIIIIII", name_off, 1, 0, 0, file_off, size, 0, 0, 16, 0))
    shdrs.extend(
        struct.pack("<IIIIIIIIII", shstrtab_name_off, 3, 0, 0, shstr_off, len(shstrtab), 0, 0, 1, 0)
    )
    return bytes(ehdr) + bytes(body) + bytes(shdrs)


def build_nvfw_bootloader(desc: bytes, image: bytes) -> bytes:
    """Packs `(RM_RISCV_UCODE_DESC, image)` into the `nvfw_bin_hdr` layout parsed by `parse_riscv_bootloader`."""
    hdr_off = 0x20
    data_off = (hdr_off + len(desc) + 0x1F) & ~0x1F
    total_size = data_off + len(image)
    hdr = struct.pack("<IIIIIIII", 0x10DE, 1, total_size, hdr_off, data_off, len(image), 0, 0)
    pad = b"\0" * (data_off - hdr_off - len(desc))
    return hdr + desc + pad + image


# ---------------------------------------------------------------------------
# Generalized archive inventory (GB203 mode / --list-archives) [O disassembly]
# ---------------------------------------------------------------------------

# KernelGsp HAL slots observed receiving archive pointers in the HAL-init dispatch.
HAL_SLOTS = (0x788, 0x790, 0x798, 0x7A0, 0x7B8, 0x7C8, 0x7D0, 0x7D8, 0x7E0, 0x7E8)

# Dispatch-case byte patterns in the 12 bytes before a `lea reg,[rip+disp]` archive load:
CASE_PATTERNS: Tuple[Tuple[str, Tuple[bytes, ...]], ...] = (
    # family 2, low5 in 1..5: `dec eax; cmp eax, 4` (the GB202-heuristic case)
    ("f2.low5_1-5", (b"\xff\xc8\x83\xf8\x04",)),
    # family 2, low5 in 6..7: `sub eax,6; cmp eax,r11d` / `lea eax,[rcx-6]; cmp eax,r11d`
    ("f2.low5_6-7", (b"\x83\xe8\x06\x41\x3b\xc3", b"\x8d\x41\xfa\x41\x3b\xc3")),
)


class ArchiveCandidate:
    """One BINDATA_ARCHIVE reachable from a `lea rax,[rip+disp32]; ret` getter stub."""

    def __init__(
        self, stub_va: int, arch_va: int, kind: str, tier: str, archive: Dict[int, bytes]
    ) -> None:
        self.stub_va = stub_va
        self.arch_va = arch_va
        self.kind = kind  # "fmc" | "bl"
        self.tier = tier  # FMC: "<pubkey>/<sig>" bytes; BL: "v<desc_ver>"
        self.archive = archive
        # (ref_va, slots stored after this ref, dispatch cases matching this ref's window)
        self.refs: List[Tuple[int, frozenset, frozenset]] = []


def _classify_archive(arch: Dict[int, bytes]) -> Optional[Tuple[str, str]]:
    """Returns (kind, tier) for FMC (SHA-384 verified, any sig tier) or BL archives."""
    keys = set(arch.keys())
    if {0x23, 0x17, 0x34, 0x39}.issubset(keys):
        if len(arch[0x17]) == 48 and hashlib.sha384(arch[0x23]).digest() == arch[0x17]:
            return ("fmc", f"{len(arch[0x34])}/{len(arch[0x39])}")
        return None
    if {0x27, 0x14}.issubset(keys) and len(arch[0x14]) >= 0x34:
        desc_ver = struct.unpack_from("<I", arch[0x14], 0)[0]
        if desc_ver >= 5 and len(arch[0x27]) >= 0x10000:
            return ("bl", f"v{desc_ver}")
    return None


def _find_slot_stores(sec: bytes, lea_off: int) -> frozenset:
    """HAL slot dwords stored within 25 bytes after the lea (directly or via one short jmp)."""
    found = set()
    after = sec[lea_off + 7 : lea_off + 32]
    for slot in HAL_SLOTS:
        if struct.pack("<I", slot) in after:
            found.add(slot)
    if len(after) >= 2 and after[0] == 0xEB:
        rel8 = struct.unpack_from("<b", after, 1)[0]
        jmp_dst = lea_off + 7 + 2 + rel8
        if 0 <= jmp_dst < len(sec) - 24:
            window = sec[jmp_dst : jmp_dst + 24]
            for slot in HAL_SLOTS:
                if struct.pack("<I", slot) in window:
                    found.add(slot)
    return frozenset(found)


def scan_archive_inventory(pe: PeImage) -> List[ArchiveCandidate]:
    """Scans ALL sections for getter stubs + dispatch refs; classifies every FMC/BL archive."""
    cands: List[ArchiveCandidate] = []
    stub_set: Dict[int, ArchiveCandidate] = {}
    # Pass 1: `48 8d 05 <disp32> c3` getter stubs returning a classifiable BINDATA_ARCHIVE.
    for _, s_rva, _, s_raw, s_rsz in pe.sections:
        sec = pe.data[s_raw : s_raw + s_rsz]
        pos = 0
        while True:
            pos = sec.find(b"\x48\x8d\x05", pos)
            if pos == -1 or pos + 8 > len(sec):
                break
            if sec[pos + 7] == 0xC3:
                stub_va = pe.image_base + s_rva + pos
                disp = struct.unpack_from("<i", sec, pos + 3)[0]
                arch = pe.read_bindata_archive(stub_va + 7 + disp)
                if arch is not None:
                    cls = _classify_archive(arch)
                    if cls is not None:
                        cand = ArchiveCandidate(stub_va, stub_va + 7 + disp, cls[0], cls[1], arch)
                        cands.append(cand)
                        stub_set[stub_va] = cand
            pos += 1
    if not cands:
        return cands
    # Pass 2: `lea reg,[rip+disp32]` refs targeting a candidate stub, with case window + slots.
    for _, s_rva, _, s_raw, s_rsz in pe.sections:
        sec = pe.data[s_raw : s_raw + s_rsz]
        p = 0
        while True:
            p = sec.find(b"\x48\x8d", p)
            if p == -1 or p + 7 > len(sec):
                break
            if (sec[p + 2] & 0xC7) == 0x05:
                disp = struct.unpack_from("<i", sec, p + 3)[0]
                ins_va = pe.image_base + s_rva + p
                cand = stub_set.get(ins_va + 7 + disp)
                if cand is not None:
                    window = sec[max(0, p - 12) : p]
                    cases = frozenset(
                        tag for tag, pats in CASE_PATTERNS if any(pat in window for pat in pats)
                    )
                    cand.refs.append((ins_va, _find_slot_stores(sec, p), cases))
            p += 1
    return cands


def print_inventory(inv: List[ArchiveCandidate]) -> None:
    n_fmc = sum(1 for c in inv if c.kind == "fmc")
    n_bl = sum(1 for c in inv if c.kind == "bl")
    print(f"Archive inventory: {len(inv)} candidate(s) ({n_fmc} FMC, {n_bl} bootloader)")
    for c in sorted(inv, key=lambda c: c.arch_va):
        slots = sorted({s for _, sl, _ in c.refs for s in sl})
        cases = sorted({k for _, _, cs in c.refs for k in cs})
        size = len(c.archive.get(0x23, c.archive.get(0x27, b"")))
        print(
            f"  {c.kind.upper():3s} tier={c.tier:8s} arch@{c.arch_va:#x} stub@{c.stub_va:#x} "
            f"img={size} B slots={[hex(s) for s in slots]} cases={cases} refs={len(c.refs)}"
        )


def find_gb203_hal_archives(pe: PeImage) -> Tuple[Dict[int, bytes], Dict[int, bytes]]:
    """Resolves the GB203 PROD GSP-FMC + RISC-V bootloader archives.

    Default (H2, see module docstring): the family-2 / low5 in 1..5 dispatch case -- the
    same case the live-verified GB202 heuristic resolves -- staged under gb203 names.
    The family-2 / low5 in 6..7 case (H1) is reported as a documented alternative.
    """
    inv = scan_archive_inventory(pe)
    print_inventory(inv)
    fmc_cands = [c for c in inv if c.kind == "fmc"]
    bl_cands = [c for c in inv if c.kind == "bl"]

    def refs_with(c: ArchiveCandidate, slot: int, case: str) -> bool:
        return any(slot in sl and case in cs for _, sl, cs in c.refs)

    # H2 (default): family-2 / low5 in 1..5, FMC slot 0x7D0 (97/96 tier only: repo
    # parse_fmc accepts only 97 B pubkey / 96 B sig), bootloader slot 0x790.
    fmc_sel = [c for c in fmc_cands if c.tier == "97/96" and refs_with(c, 0x7D0, "f2.low5_1-5")]
    bl_sel = [c for c in bl_cands if refs_with(c, 0x790, "f2.low5_1-5")]
    # H1 (documented alternative): family-2 / low5 in 6..7.
    fmc_alt = [c for c in fmc_cands if refs_with(c, 0x7D0, "f2.low5_6-7")]
    bl_alt = [c for c in bl_cands if refs_with(c, 0x790, "f2.low5_6-7")]

    print(
        "GB203 H2 (default) selection: "
        + ", ".join(f"FMC@{c.arch_va:#x}" for c in fmc_sel)
        + " | "
        + ", ".join(f"BL@{c.arch_va:#x}" for c in bl_sel)
    )
    print(
        "GB203 H1 (alternative, --fmc-archive-va/--bl-archive-va): "
        + ", ".join(f"FMC@{c.arch_va:#x} (tier {c.tier})" for c in fmc_alt)
        + " | "
        + ", ".join(f"BL@{c.arch_va:#x}" for c in bl_alt)
    )
    if len(fmc_sel) != 1:
        raise RuntimeError(
            f"Expected exactly 1 GB203 H2 FMC archive (family-2/low5 1..5, slot 0x7D0, "
            f"97/96 tier), found {len(fmc_sel)} (FMC candidates: {len(fmc_cands)}); "
            f"inspect with --list-archives and consider --fmc-archive-va"
        )
    if len(bl_sel) != 1:
        raise RuntimeError(
            f"Expected exactly 1 GB203 H2 bootloader archive (family-2/low5 1..5, slot 0x790), "
            f"found {len(bl_sel)} (BL candidates: {len(bl_cands)}); "
            f"inspect with --list-archives and consider --bl-archive-va"
        )

    # Cross-check: under H2 the GB202 heuristic must resolve to the same archives.
    try:
        g_fmc, g_bl = find_gb202_hal_archives(pe)
        same_fmc = g_fmc.get(0x23) == fmc_sel[0].archive.get(0x23)
        same_bl = g_bl.get(0x27) == bl_sel[0].archive.get(0x27)
        print(f"Cross-check vs GB202 heuristic: FMC identical={same_fmc} BL identical={same_bl}")
        if not (same_fmc and same_bl):
            print("WARNING: GB203 H2 selection differs from the GB202 heuristic resolution [A]")
    except RuntimeError as exc:
        print(f"Cross-check vs GB202 heuristic: n/a ({exc})")

    print(f"Resolved GB203 PROD FMC archive @ {hex(fmc_sel[0].arch_va)} (stub {hex(fmc_sel[0].stub_va)})")
    print(f"Resolved GB203 PROD Bootloader archive @ {hex(bl_sel[0].arch_va)} (stub {hex(bl_sel[0].stub_va)})")
    return fmc_sel[0].archive, bl_sel[0].archive


def _read_fmc_archive_at(pe: PeImage, va: int) -> Dict[int, bytes]:
    arch = pe.read_bindata_archive(va)
    if arch is None or not {0x23, 0x17, 0x34, 0x39}.issubset(arch):
        raise RuntimeError(f"No valid FMC BINDATA_ARCHIVE at {hex(va)}")
    if len(arch[0x17]) != 48 or hashlib.sha384(arch[0x23]).digest() != arch[0x17]:
        raise RuntimeError(f"FMC archive at {hex(va)} failed SHA-384 verification")
    return arch


def _read_bl_archive_at(pe: PeImage, va: int) -> Dict[int, bytes]:
    arch = pe.read_bindata_archive(va)
    if arch is None or not {0x14, 0x27}.issubset(arch) or len(arch[0x14]) < 0x34:
        raise RuntimeError(f"No valid bootloader BINDATA_ARCHIVE at {hex(va)}")
    if struct.unpack_from("<I", arch[0x14], 0)[0] < 5 or len(arch[0x27]) < 0x10000:
        raise RuntimeError(f"Bootloader archive at {hex(va)} failed desc/image checks")
    return arch


# ---------------------------------------------------------------------------
# DriverStore location (read-only, non-elevated)
# ---------------------------------------------------------------------------


def _sha256_file(p: Path) -> str:
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def _active_nvidia_inf_hashes() -> List[str]:
    """Best-effort, non-elevated: SHA-256 of `C:\\Windows\\INF\\oemNN.inf` for every active
    NVIDIA (VEN_10DE) display device, via `DEVPKEY_Device_DriverInfPath`. [] on any failure."""
    ps = (
        "$ids = Get-PnpDevice -Class Display -ErrorAction SilentlyContinue "
        "| Where-Object { $_.InstanceId -like 'PCI\\VEN_10DE*' } "
        "| Select-Object -ExpandProperty InstanceId; "
        "foreach ($id in $ids) { "
        "$p = Get-PnpDeviceProperty -InstanceId $id "
        "-KeyName 'DEVPKEY_Device_DriverInfPath' -ErrorAction SilentlyContinue; "
        "if ($p -and $p.Data) { Write-Output $p.Data } }"
    )
    try:
        r = subprocess.run(
            ["powershell", "-NoProfile", "-Command", ps],
            capture_output=True,
            text=True,
            timeout=120,
        )
    except (OSError, subprocess.SubprocessError):
        return []
    hashes: List[str] = []
    for line in r.stdout.splitlines():
        name = line.strip()
        if not name.lower().endswith(".inf"):
            continue
        p = Path(r"C:\Windows\INF") / name
        if p.is_file():
            hashes.append(_sha256_file(p))
    return hashes


def locate_driver_store(override: Optional[str], root: str = DEF_DRIVER_STORE_ROOT) -> Path:
    """Selects the ACTIVE local NVIDIA DriverStore package (read-only).

    Preference order: (1) explicit --driver-store override; (2) the only complete package
    (contains gsp_ga10x.bin + nvlddmkm.sys); (3) among multiple complete packages, the one
    whose nv_dispi.inf SHA-256 matches the active display device's INF (PowerShell
    DEVPKEY_Device_DriverInfPath, non-elevated); (4) newest nv_dispi.inf mtime (tie-break:
    alphabetically last, the legacy behavior).
    """
    if override:
        p = Path(override)
        if not p.is_dir():
            raise FileNotFoundError(f"DriverStore path not found: {p}")
        return p
    dirs = sorted(
        d for d in glob.glob(os.path.join(root, "nv_dispi.inf_amd64_*")) if os.path.isdir(d)
    )
    if not dirs:
        raise FileNotFoundError("No NVIDIA nv_dispi.inf_amd64_* package found in Windows DriverStore")
    complete = [
        d
        for d in dirs
        if (Path(d) / GSP_FILE).is_file() and (Path(d) / "nvlddmkm.sys").is_file()
    ]
    pool = complete if complete else dirs
    if len(pool) == 1:
        return Path(pool[0])
    active = _active_nvidia_inf_hashes()
    if active:
        for d in pool:
            inf = Path(d) / "nv_dispi.inf"
            if inf.is_file() and _sha256_file(inf) in active:
                return Path(d)
    def key(d: str) -> Tuple[float, str]:
        inf = Path(d) / "nv_dispi.inf"
        return (inf.stat().st_mtime if inf.is_file() else 0.0, d)
    return Path(max(pool, key=key))


# ---------------------------------------------------------------------------
# Offline synthetic fixture (self-test / unit tests; contains NO real driver bytes)
# ---------------------------------------------------------------------------


def _parse_elf32_sections(blob: bytes) -> Dict[str, bytes]:
    """Minimal ELF32-LE section reader mirroring `fsp::parse_fmc` expectations (offline check)."""
    if blob[:4] != b"\x7fELF" or blob[4] != 1 or blob[5] != 1:
        raise ValueError("not ELF32 little-endian")
    shoff = struct.unpack_from("<I", blob, 0x20)[0]
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", blob, 0x2E)
    secs = []
    for i in range(shnum):
        o = shoff + i * shentsize
        name_off, _, _, _, off, size = struct.unpack_from("<IIIIII", blob, o)
        secs.append((name_off, off, size))
    strtab = blob[secs[shstrndx][1] : secs[shstrndx][1] + secs[shstrndx][2]]
    out: Dict[str, bytes] = {}
    for name_off, off, size in secs:
        end = strtab.index(b"\0", name_off)
        name = strtab[name_off:end].decode()
        if name and name != ".shstrtab":
            out[name] = blob[off : off + size]
    return out


def _parse_nvfw_bootloader(blob: bytes) -> Tuple[bytes, int, int, int]:
    """Offline mirror of repo `parse_riscv_bootloader` (src/nvidia/src/gpu/ga10x_gsp.rs:531).

    Returns (image, code_offset, data_offset, manifest_offset).
    """
    def rd32(o: int) -> int:
        return struct.unpack_from("<I", blob, o)[0]

    if rd32(0) != 0x10DE:
        return (blob, 0, 0, 0)
    if rd32(4) != 1:
        raise ValueError("unsupported nvfw version")
    hdr_off, data_off, data_len = rd32(12), rd32(16), rd32(20)
    if data_len == 0:
        raise ValueError("bad layout")
    img = blob[data_off : data_off + data_len]
    if len(img) != data_len:
        raise ValueError("truncated image")
    if hdr_off and hdr_off + 0x34 <= data_off:
        if rd32(hdr_off) >= 5:
            man, dat, cod = rd32(hdr_off + 0x20), rd32(hdr_off + 0x28), rd32(hdr_off + 0x30)
            if man >= data_len or dat >= data_len or cod >= data_len:
                raise ValueError("bad desc offsets")
            return (img, cod, dat, man)
    return (img, 0, 0, 0)


def build_synthetic_fixture(tamper_fmc_hash: bool = False) -> Dict[str, object]:
    """Builds a synthetic PE32+ with getter stubs, a KernelGsp-style dispatch, and
    BINDATA_ARCHIVEs (FMC 97/96 + 384/384 tiers, bootloader v7 descs, a decoy archive).
    Returns a dict with the PE bytes, VAs, and source payloads. Offline use only."""
    image_base = 0x140000000
    text_rva, text_raw, text_size = 0x1000, 0x200, 0x1000
    rdata_rva, rdata_raw, rdata_size = 0x2000, 0x1200, 0x30000

    def pattern(n: int, mul: int, add: int) -> bytes:
        return bytes(((i * mul + add) & 0xFF) for i in range(n))

    fmc_image = pattern(0x1000, 7, 13)
    fmc_hash = bytearray(hashlib.sha384(fmc_image).digest())
    if tamper_fmc_hash:
        fmc_hash[-1] ^= 0xFF
    fmc_pubkey = pattern(97, 3, 1)
    fmc_sig = pattern(96, 5, 2)
    bl_image = pattern(0x10000, 11, 7)
    bl_desc = bytearray(96)  # v7 layout mirroring this host's BL @ 0x141df6100 [O]
    struct.pack_into("<I", bl_desc, 0x00, 7)
    struct.pack_into("<I", bl_desc, 0x24, 0xA00)
    struct.pack_into("<I", bl_desc, 0x28, 0xA00)
    struct.pack_into("<I", bl_desc, 0x2C, 0xE800)
    struct.pack_into("<I", bl_desc, 0x30, 0xF200)
    struct.pack_into("<I", bl_desc, 0x34, 0x3700)
    struct.pack_into("<I", bl_desc, 0x38, 1)

    decoy_image = pattern(0x1000, 13, 29)
    decoy_hash = hashlib.sha384(decoy_image).digest()
    alt_fmc_image = pattern(0x800, 17, 31)
    alt_fmc_hash = hashlib.sha384(alt_fmc_image).digest()
    alt_fmc_pubkey = pattern(384, 19, 37)
    alt_fmc_sig = pattern(384, 23, 41)
    alt_bl_image = pattern(0x10000, 29, 43)
    alt_bl_desc = bytearray(96)
    struct.pack_into("<I", alt_bl_desc, 0x00, 7)
    struct.pack_into("<I", alt_bl_desc, 0x24, 0xA00)
    struct.pack_into("<I", alt_bl_desc, 0x28, 0xA00)
    struct.pack_into("<I", alt_bl_desc, 0x2C, 0xE700)
    struct.pack_into("<I", alt_bl_desc, 0x30, 0xF100)
    struct.pack_into("<I", alt_bl_desc, 0x34, 0x3650)
    struct.pack_into("<I", alt_bl_desc, 0x38, 1)

    rdata = bytearray()  # append semantics; padded to rdata_size at assembly

    def align8() -> None:
        while len(rdata) % 8:
            rdata.append(0)

    def append_archive(entries: List[Tuple[int, bytes, bool]]) -> int:
        """entries: (label, payload, compress). Returns the archive VA."""
        align8()
        arch_off = len(rdata)
        rdata.extend(b"\0" * (8 + 16 * len(entries)))
        stored_vas: List[Tuple[int, int]] = []
        for label, payload, compress in entries:
            align8()
            sto_off = len(rdata)
            rdata.extend(b"\0" * 20)
            if compress:
                co = zlib.compressobj(9, zlib.DEFLATED, -15)
                stored = co.compress(payload) + co.flush()
                flags = 1
            else:
                stored = payload
                flags = 0
            align8()
            data_off = len(rdata)
            rdata.extend(stored)
            struct.pack_into(
                "<IIQI", rdata, sto_off, len(payload), len(stored),
                image_base + rdata_rva + data_off, flags,
            )
            stored_vas.append((label, image_base + rdata_rva + sto_off))
        struct.pack_into("<II", rdata, arch_off, len(entries), 0)
        for i, (label, sto_va) in enumerate(stored_vas):
            struct.pack_into("<IIQ", rdata, arch_off + 8 + i * 16, label, 0, sto_va)
        return image_base + rdata_rva + arch_off

    fmc_arch_va = append_archive([
        (0x23, fmc_image, True), (0x17, bytes(fmc_hash), False),
        (0x34, fmc_pubkey, False), (0x39, fmc_sig, False),
    ])
    bl_arch_va = append_archive([
        (0x13, pattern(16, 31, 5), False), (0x14, bytes(bl_desc), False),
        (0x25, pattern(16, 37, 9), False), (0x27, bl_image, True),
    ])
    decoy_fmc_arch_va = append_archive([
        (0x23, decoy_image, False), (0x17, decoy_hash, False),
        (0x34, pattern(97, 41, 11), False), (0x39, pattern(96, 43, 13), False),
    ])
    alt_fmc_arch_va = append_archive([
        (0x23, alt_fmc_image, True), (0x17, alt_fmc_hash, False),
        (0x34, alt_fmc_pubkey, False), (0x39, alt_fmc_sig, False),
    ])
    alt_bl_arch_va = append_archive([
        (0x14, bytes(alt_bl_desc), False), (0x27, alt_bl_image, True),
    ])

    text = bytearray(text_size)

    def put(off: int, blob: bytes) -> None:
        text[off : off + len(blob)] = blob

    def stub(off: int, target_va: int) -> int:
        stub_va = image_base + text_rva + off
        put(off, b"\x48\x8d\x05" + struct.pack("<i", target_va - (stub_va + 7)) + b"\xc3")
        return stub_va

    def ref(off: int, prelude: bytes, target_stub_va: int, store: bytes, via_jmp: bool = False) -> None:
        p = off + len(prelude)
        put(off, prelude)
        ins_va = image_base + text_rva + p
        put(p, b"\x48\x8d\x05" + struct.pack("<i", target_stub_va - (ins_va + 7)))
        after = p + 7
        if via_jmp:
            put(after, b"\xeb\x28")
            jmp_dst = after + 2 + 0x28
            for i in range(after + 2, jmp_dst):
                text[i] = 0x90
            put(jmp_dst, store)
        else:
            put(after, store)

    fmc_stub_va = stub(0x000, fmc_arch_va)
    bl_stub_va = stub(0x010, bl_arch_va)
    decoy_stub_va = stub(0x020, decoy_fmc_arch_va)  # no dispatch refs -> must not be selected
    alt_fmc_stub_va = stub(0x030, alt_fmc_arch_va)
    alt_bl_stub_va = stub(0x040, alt_bl_arch_va)

    pre_h2 = b"\x83\xe0\x1f\xff\xc8\x83\xf8\x04\x77\x10"       # and eax,0x1f; dec eax; cmp eax,4; ja
    pre_h1a = b"\x83\xe0\x1f\x83\xe8\x06\x41\x3b\xc3\x77\x10"  # and; sub eax,6; cmp eax,r11d; ja
    pre_h1b = b"\x83\xe0\x1f\x8d\x41\xfa\x41\x3b\xc3\x77\x10"  # and; lea eax,[rcx-6]; cmp eax,r11d; ja
    store_fmc = b"\x49\x89\x82" + struct.pack("<I", 0x7D0)  # mov [r10+0x7d0], rax
    store_bl = b"\x49\x89\x82" + struct.pack("<I", 0x790)   # mov [r10+0x790], rax

    ref(0x100, pre_h2, fmc_stub_va, store_fmc)
    ref(0x180, pre_h2, bl_stub_va, store_bl, via_jmp=True)
    ref(0x200, pre_h1a, alt_fmc_stub_va, store_fmc)
    ref(0x280, pre_h1b, alt_bl_stub_va, store_bl)

    pe_off, opt_sz = 0x80, 0xF0
    sec_hdrs_off = pe_off + 24 + opt_sz
    data = bytearray(rdata_raw + rdata_size)
    data[0:2] = b"MZ"
    struct.pack_into("<I", data, 0x3C, pe_off)
    data[pe_off : pe_off + 4] = b"PE\0\0"
    struct.pack_into("<H", data, pe_off + 4, 0x8664)   # Machine AMD64
    struct.pack_into("<H", data, pe_off + 6, 2)         # NumberOfSections
    struct.pack_into("<H", data, pe_off + 20, opt_sz)   # SizeOfOptionalHeader
    struct.pack_into("<H", data, pe_off + 22, 0x2022)   # Characteristics
    opt = pe_off + 24
    struct.pack_into("<H", data, opt, 0x20B)            # Magic PE32+
    struct.pack_into("<Q", data, opt + 24, image_base)  # ImageBase
    struct.pack_into("<I", data, opt + 32, 0x1000)      # SectionAlignment
    struct.pack_into("<I", data, opt + 36, 0x200)       # FileAlignment
    struct.pack_into("<I", data, opt + 56, rdata_rva + rdata_size)  # SizeOfImage
    struct.pack_into("<I", data, opt + 60, text_raw)    # SizeOfHeaders
    struct.pack_into("<H", data, opt + 68, 1)           # Subsystem NATIVE
    for i, (name, vsz, rva, rsz, raw, chars) in enumerate([
        (b".text", text_size, text_rva, text_size, text_raw, 0x60000020),
        (b".rdata", rdata_size, rdata_rva, rdata_size, rdata_raw, 0x40000040),
    ]):
        o = sec_hdrs_off + i * 40
        data[o : o + 8] = name.ljust(8, b"\0")
        struct.pack_into("<IIII", data, o + 8, vsz, rva, rsz, raw)
        struct.pack_into("<I", data, o + 36, chars)
    data[text_raw : text_raw + text_size] = text
    data[rdata_raw : rdata_raw + len(rdata)] = rdata

    return {
        "pe": bytes(data),
        "image_base": image_base,
        "vas": {
            "fmc_stub": fmc_stub_va, "fmc_arch": fmc_arch_va,
            "bl_stub": bl_stub_va, "bl_arch": bl_arch_va,
            "decoy_fmc_stub": decoy_stub_va, "decoy_fmc_arch": decoy_fmc_arch_va,
            "alt_fmc_stub": alt_fmc_stub_va, "alt_fmc_arch": alt_fmc_arch_va,
            "alt_bl_stub": alt_bl_stub_va, "alt_bl_arch": alt_bl_arch_va,
        },
        "fmc_image": fmc_image, "fmc_hash": bytes(fmc_hash),
        "fmc_pubkey": fmc_pubkey, "fmc_sig": fmc_sig,
        "bl_desc": bytes(bl_desc), "bl_image": bl_image,
        "alt_fmc_image": alt_fmc_image, "alt_bl_image": alt_bl_image,
        "gsp": pattern(0x2000, 47, 53),
    }


def _write_fake_store(root: Path, fixture: Dict[str, object]) -> Path:
    store = root / "nv_dispi.inf_amd64_synthetic"
    store.mkdir(parents=True, exist_ok=True)
    (store / GSP_FILE).write_bytes(fixture["gsp"])
    (store / "nvlddmkm.sys").write_bytes(fixture["pe"])
    (store / "nv_dispi.inf").write_text("[Version]\nDriverVer=01/01/2026,32.0.16.2140\n")
    return store


def run_self_test() -> int:
    """Offline self-test on a synthetic PE fixture [V]. Writes only to a temp dir."""
    failures = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failures
        print(f"[V] {'PASS' if ok else 'FAIL'} {name}{(' -- ' + detail) if detail else ''}")
        if not ok:
            failures += 1

    with tempfile.TemporaryDirectory(prefix="gspfw-selftest-") as tmp:
        root = Path(tmp)
        fx = build_synthetic_fixture()
        vas = fx["vas"]
        pe = PeImage(fx["pe"])
        check("PeImage parses synthetic PE", pe.image_base == fx["image_base"] and len(pe.sections) == 2)

        inv = scan_archive_inventory(pe)
        check(
            "inventory finds 3 FMC + 2 BL candidates",
            sum(1 for c in inv if c.kind == "fmc") == 3 and sum(1 for c in inv if c.kind == "bl") == 2,
            f"got {len(inv)}",
        )

        fmc_arch, bl_arch = find_gb202_hal_archives(pe)
        check("gb202 resolution picks main archives",
              fmc_arch[0x23] == fx["fmc_image"] and bl_arch[0x27] == fx["bl_image"])

        fmc_arch, bl_arch = find_gb203_hal_archives(pe)
        check("gb203 H2 resolution picks main archives",
              fmc_arch[0x23] == fx["fmc_image"] and bl_arch[0x27] == fx["bl_image"])

        elf = build_elf32_fmc(fmc_arch[0x23], fmc_arch[0x17], fmc_arch[0x34], fmc_arch[0x39])
        secs = _parse_elf32_sections(elf)
        check("ELF32 FMC round-trip",
              secs.get("image") == fx["fmc_image"] and secs.get("hash") == fx["fmc_hash"]
              and secs.get("publickey") == fx["fmc_pubkey"] and secs.get("signature") == fx["fmc_sig"])

        nvfw = build_nvfw_bootloader(bl_arch[0x14], bl_arch[0x27])
        img, cod, dat, man = _parse_nvfw_bootloader(nvfw)
        check("nvfw bootloader round-trip",
              img == fx["bl_image"] and (cod, dat, man) == (0xF200, 0xA00, 0),
              f"code={cod:#x} data={dat:#x} manifest={man:#x}")

        alt_fmc = _read_fmc_archive_at(pe, vas["alt_fmc_arch"])
        alt_bl = _read_bl_archive_at(pe, vas["alt_bl_arch"])
        check("VA overrides read alt (H1) archives",
              alt_fmc[0x23] == fx["alt_fmc_image"] and alt_bl[0x27] == fx["alt_bl_image"])

        bad = build_synthetic_fixture(tamper_fmc_hash=True)
        try:
            find_gb203_hal_archives(PeImage(bad["pe"]))
            check("tampered FMC hash rejected", False, "no error raised")
        except RuntimeError:
            check("tampered FMC hash rejected", True)

        store = _write_fake_store(root, fx)
        out = root / "out"
        argv_backup = sys.argv
        try:
            sys.argv = ["stage_gsp_firmware.py", "--arch", "gb203",
                        "--driver-store", str(store), "--out-dir", str(out)]
            rc = main()
        finally:
            sys.argv = argv_backup
        check("end-to-end main() --arch gb203 rc=0", rc == 0)
        check("end-to-end output names",
              (out / GSP_FILE).is_file() and (out / "fmc_gb203.bin").is_file()
              and (out / "bootloader_gb203.bin").is_file())
        check("end-to-end gsp copy identical", (out / GSP_FILE).read_bytes() == fx["gsp"])
        check("end-to-end fmc_gb203.bin parses",
              _parse_elf32_sections((out / "fmc_gb203.bin").read_bytes()).get("image") == fx["fmc_image"])
        check("end-to-end bootloader_gb203.bin parses",
              _parse_nvfw_bootloader((out / "bootloader_gb203.bin").read_bytes())[0] == fx["bl_image"])

        dry = root / "dry"
        try:
            sys.argv = ["stage_gsp_firmware.py", "--arch", "gb203", "--dry-run",
                        "--driver-store", str(store), "--out-dir", str(dry)]
            rc = main()
        finally:
            sys.argv = argv_backup
        check("--dry-run writes nothing", rc == 0 and not dry.exists())

        # locate_driver_store: complete package preferred over stale leftover; override wins.
        fake_root = root / "FileRepository"
        stale = fake_root / "nv_dispi.inf_amd64_0000000000ffffff"
        stale.mkdir(parents=True)
        (stale / "nvcubins.bin").write_bytes(b"stale")
        complete = _write_fake_store(fake_root, fx)
        check("locate_driver_store picks complete package",
              locate_driver_store(None, root=str(fake_root)) == complete)
        check("locate_driver_store override wins",
              locate_driver_store(str(stale), root=str(fake_root)) == stale)

    print(f"[V] self-test {'PASSED' if failures == 0 else f'FAILED ({failures} failure(s))'}")
    return 0 if failures == 0 else 1


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--arch", choices=("gb202", "gb203"), default="gb202",
                    help="Target GPU architecture (default: gb202)")
    ap.add_argument("--driver-store", help="Path to local DriverStore nv_dispi.inf_amd64_* folder")
    ap.add_argument("--out-dir", default=r"C:\Windows\System32\drivers",
                    help="Runtime destination directory (default: C:\\Windows\\System32\\drivers)")
    ap.add_argument("--dry-run", action="store_true",
                    help="Resolve and print hashes only; write nothing")
    ap.add_argument("--list-archives", action="store_true",
                    help="Print the FMC/bootloader archive inventory and exit (read-only)")
    ap.add_argument("--fmc-archive-va", type=lambda s: int(s, 0), default=None,
                    help="Override: read the FMC BINDATA_ARCHIVE at this VA (e.g. 0x141df5d40)")
    ap.add_argument("--bl-archive-va", type=lambda s: int(s, 0), default=None,
                    help="Override: read the bootloader BINDATA_ARCHIVE at this VA (e.g. 0x141df60b0)")
    ap.add_argument("--self-test", action="store_true",
                    help="Run the offline synthetic-fixture self-test and exit")
    args = ap.parse_args()

    if args.self_test:
        return run_self_test()

    store_dir = locate_driver_store(args.driver_store)
    gsp_src = store_dir / GSP_FILE
    sys_src = store_dir / "nvlddmkm.sys"
    if not gsp_src.is_file() or not sys_src.is_file():
        raise FileNotFoundError(f"Missing {GSP_FILE} or nvlddmkm.sys in {store_dir}")

    print(f"Source DriverStore: {store_dir}")
    pe = PeImage(sys_src.read_bytes())

    if args.list_archives:
        print_inventory(scan_archive_inventory(pe))
        return 0

    if args.arch == "gb202":
        fmc_arch, bl_arch = find_gb202_hal_archives(pe)
    else:
        fmc_arch, bl_arch = find_gb203_hal_archives(pe)

    if args.fmc_archive_va is not None:
        fmc_arch = _read_fmc_archive_at(pe, args.fmc_archive_va)
        print(f"Override: FMC archive @ {hex(args.fmc_archive_va)}")
    if args.bl_archive_va is not None:
        bl_arch = _read_bl_archive_at(pe, args.bl_archive_va)
        print(f"Override: bootloader archive @ {hex(args.bl_archive_va)}")

    fmc_elf = build_elf32_fmc(fmc_arch[0x23], fmc_arch[0x17], fmc_arch[0x34], fmc_arch[0x39])
    bl_nvfw = build_nvfw_bootloader(bl_arch[0x14], bl_arch[0x27])

    if len(fmc_arch[0x34]) != 97 or len(fmc_arch[0x39]) != 96:
        print(
            f"WARNING: FMC pubkey/sig tier is {len(fmc_arch[0x34])}/{len(fmc_arch[0x39])} B; "
            "repo parse_fmc requires 97/96 B (src/nvidia/src/gpu/fsp.rs:49-51) and will "
            "reject this container [A]."
        )

    desc = bl_arch[0x14]
    desc_ver = struct.unpack_from("<I", desc, 0)[0]
    man_off = struct.unpack_from("<I", desc, 0x20)[0]
    dat_off = struct.unpack_from("<I", desc, 0x28)[0]
    cod_off = struct.unpack_from("<I", desc, 0x30)[0]
    raw = " ".join(
        f"+{o:#04x}={struct.unpack_from('<I', desc, o)[0]:#x}" for o in range(0x20, 0x3C, 4)
    )
    print(
        f"Bootloader desc v{desc_ver}: repo-parse manifest={man_off:#x} data={dat_off:#x} "
        f"code={cod_off:#x} image={len(bl_arch[0x27])} B"
    )
    print(f"Bootloader desc raw dwords: {raw}")

    out_dir = Path(args.out_dir)
    fmc_dst = out_dir / f"fmc_{args.arch}.bin"
    bl_dst = out_dir / f"bootloader_{args.arch}.bin"
    gsp_dst = out_dir / GSP_FILE

    if args.dry_run:
        print(f"[dry-run] would stage {gsp_dst} ({gsp_src.stat().st_size} bytes, "
              f"SHA-256: {_sha256_file(gsp_src)})")
        for payload, dst in ((fmc_elf, fmc_dst), (bl_nvfw, bl_dst)):
            print(f"[dry-run] would stage {dst} ({len(payload)} bytes, "
                  f"SHA-256: {hashlib.sha256(payload).hexdigest()})")
        print("[dry-run] no files written")
        return 0

    out_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(gsp_src, gsp_dst)
    fmc_dst.write_bytes(fmc_elf)
    bl_dst.write_bytes(bl_nvfw)

    for p in (gsp_dst, fmc_dst, bl_dst):
        raw_bytes = p.read_bytes()
        print(f"Staged {p} ({len(raw_bytes)} bytes, SHA-256: {hashlib.sha256(raw_bytes).hexdigest()})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
