"""Offline unit tests for stage_gsp_firmware.py on a synthetic PE fixture [V].

Builds a fake PE32+ (getter stubs + KernelGsp-style dispatch + BINDATA_ARCHIVEs) in a
temp dir -- NO real nvlddmkm.sys bytes, NO writes outside the temp dir, NO live runs.
Run: python tools/test_stage_gsp_firmware.py
"""

import contextlib
import io
import struct
import sys
import tempfile
import unittest
from pathlib import Path

import stage_gsp_firmware as stg


def run_main(argv):
    """Runs stg.main() with a patched argv, capturing stdout; returns (rc, output)."""
    backup = sys.argv
    buf = io.StringIO()
    try:
        sys.argv = ["stage_gsp_firmware.py"] + argv
        with contextlib.redirect_stdout(buf):
            rc = stg.main()
    finally:
        sys.argv = backup
    return rc, buf.getvalue()


class FixtureTestCase(unittest.TestCase):
    def setUp(self):
        self.fx = stg.build_synthetic_fixture()
        self.vas = self.fx["vas"]
        self.pe = stg.PeImage(self.fx["pe"])
        self.tmp = tempfile.TemporaryDirectory(prefix="gspfw-test-")
        self.root = Path(self.tmp.name)
        self.addCleanup(self.tmp.cleanup)

    def make_store(self, name="nv_dispi.inf_amd64_synthetic"):
        store = self.root / name
        store.mkdir(parents=True, exist_ok=True)
        (store / stg.GSP_FILE).write_bytes(self.fx["gsp"])
        (store / "nvlddmkm.sys").write_bytes(self.fx["pe"])
        (store / "nv_dispi.inf").write_text("[Version]\nDriverVer=01/01/2026,32.0.16.2140\n")
        return store


class TestPeImage(FixtureTestCase):
    def test_parse_header_and_sections(self):
        self.assertEqual(self.pe.image_base, self.fx["image_base"])
        self.assertEqual(len(self.pe.sections), 2)
        names = [s[0] for s in self.pe.sections]
        self.assertEqual(names, [".text", ".rdata"])

    def test_va_to_off_roundtrip(self):
        va = self.vas["fmc_arch"]
        off = self.pe.va_to_off(va)
        self.assertIsNotNone(off)
        # archive header: entry_num=4, pad=0
        entry_num, pad = struct.unpack_from("<II", self.pe.data, off)
        self.assertEqual((entry_num, pad), (4, 0))

    def test_invalid_pe_rejected(self):
        with self.assertRaises(ValueError):
            stg.PeImage(b"MZ" + b"\0" * 0x200)


class TestBindataRead(FixtureTestCase):
    def test_compressed_and_raw_storage(self):
        arch = self.pe.read_bindata_archive(self.vas["fmc_arch"])
        self.assertIsNotNone(arch)
        self.assertEqual(arch[0x23], self.fx["fmc_image"])       # zlib-compressed storage
        self.assertEqual(arch[0x17], self.fx["fmc_hash"])         # raw storage
        self.assertEqual(arch[0x34], self.fx["fmc_pubkey"])
        self.assertEqual(arch[0x39], self.fx["fmc_sig"])

    def test_bl_archive_labels(self):
        arch = self.pe.read_bindata_archive(self.vas["bl_arch"])
        self.assertEqual(arch[0x14], self.fx["bl_desc"])
        self.assertEqual(arch[0x27], self.fx["bl_image"])         # compressed
        self.assertIn(0x13, arch)
        self.assertIn(0x25, arch)

    def test_bad_va_returns_none(self):
        self.assertIsNone(self.pe.read_bindata_archive(self.fx["image_base"] + 0x500))


class TestInventory(FixtureTestCase):
    def test_candidate_counts_and_tiers(self):
        inv = stg.scan_archive_inventory(self.pe)
        fmc = [c for c in inv if c.kind == "fmc"]
        bl = [c for c in inv if c.kind == "bl"]
        self.assertEqual(len(fmc), 3)
        self.assertEqual(len(bl), 2)
        tiers = sorted(c.tier for c in fmc)
        self.assertEqual(tiers, ["384/384", "97/96", "97/96"])
        self.assertEqual(sorted(c.tier for c in bl), ["v7", "v7"])

    def test_dispatch_case_tagging(self):
        inv = {c.arch_va: c for c in stg.scan_archive_inventory(self.pe)}
        main_fmc = inv[self.vas["fmc_arch"]]
        self.assertTrue(any(0x7D0 in sl and "f2.low5_1-5" in cs for _, sl, cs in main_fmc.refs))
        main_bl = inv[self.vas["bl_arch"]]
        # short-jmp slot store path
        self.assertTrue(any(0x790 in sl and "f2.low5_1-5" in cs for _, sl, cs in main_bl.refs))
        alt_fmc = inv[self.vas["alt_fmc_arch"]]
        self.assertTrue(any(0x7D0 in sl and "f2.low5_6-7" in cs for _, sl, cs in alt_fmc.refs))
        alt_bl = inv[self.vas["alt_bl_arch"]]
        self.assertTrue(any(0x790 in sl and "f2.low5_6-7" in cs for _, sl, cs in alt_bl.refs))

    def test_decoy_has_no_dispatch_refs(self):
        inv = {c.arch_va: c for c in stg.scan_archive_inventory(self.pe)}
        self.assertEqual(inv[self.vas["decoy_fmc_arch"]].refs, [])


class TestResolution(FixtureTestCase):
    def test_gb202_resolution_unique(self):
        with contextlib.redirect_stdout(io.StringIO()):
            fmc, bl = stg.find_gb202_hal_archives(self.pe)
        self.assertEqual(fmc[0x23], self.fx["fmc_image"])
        self.assertEqual(bl[0x27], self.fx["bl_image"])

    def test_gb203_h2_resolution_matches_gb202(self):
        with contextlib.redirect_stdout(io.StringIO()):
            fmc, bl = stg.find_gb203_hal_archives(self.pe)
            g_fmc, g_bl = stg.find_gb202_hal_archives(self.pe)
        self.assertEqual(fmc[0x23], g_fmc[0x23])
        self.assertEqual(bl[0x27], g_bl[0x27])
        self.assertEqual(fmc[0x23], self.fx["fmc_image"])

    def test_tampered_fmc_hash_rejected(self):
        bad = stg.build_synthetic_fixture(tamper_fmc_hash=True)
        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(RuntimeError):
                stg.find_gb203_hal_archives(stg.PeImage(bad["pe"]))
            with self.assertRaises(RuntimeError):
                stg.find_gb202_hal_archives(stg.PeImage(bad["pe"]))

    def test_va_override_reads_alt_archives(self):
        alt_fmc = stg._read_fmc_archive_at(self.pe, self.vas["alt_fmc_arch"])
        alt_bl = stg._read_bl_archive_at(self.pe, self.vas["alt_bl_arch"])
        self.assertEqual(alt_fmc[0x23], self.fx["alt_fmc_image"])
        self.assertEqual(len(alt_fmc[0x34]), 384)  # 384/384 tier (H1)
        self.assertEqual(alt_bl[0x27], self.fx["alt_bl_image"])

    def test_va_override_rejects_bad_va(self):
        with self.assertRaises(RuntimeError):
            stg._read_fmc_archive_at(self.pe, self.vas["bl_arch"])  # BL labels, not FMC
        with self.assertRaises(RuntimeError):
            stg._read_bl_archive_at(self.pe, self.fx["image_base"] + 0x500)


class TestContainers(FixtureTestCase):
    def test_elf32_fmc_roundtrip(self):
        elf = stg.build_elf32_fmc(
            self.fx["fmc_image"], self.fx["fmc_hash"], self.fx["fmc_pubkey"], self.fx["fmc_sig"]
        )
        secs = stg._parse_elf32_sections(elf)
        self.assertEqual(secs["image"], self.fx["fmc_image"])
        self.assertEqual(secs["hash"], self.fx["fmc_hash"])
        self.assertEqual(secs["publickey"], self.fx["fmc_pubkey"])
        self.assertEqual(secs["signature"], self.fx["fmc_sig"])
        self.assertEqual(len(secs["hash"]), 48)
        self.assertEqual(len(secs["publickey"]), 97)   # repo PUBLIC_KEY_BYTES
        self.assertEqual(len(secs["signature"]), 96)   # repo SIGNATURE_BYTES

    def test_nvfw_bootloader_roundtrip(self):
        nvfw = stg.build_nvfw_bootloader(self.fx["bl_desc"], self.fx["bl_image"])
        img, cod, dat, man = stg._parse_nvfw_bootloader(nvfw)
        self.assertEqual(img, self.fx["bl_image"])
        # repo parse offsets +0x20/+0x28/+0x30 on the v7-style desc
        self.assertEqual((cod, dat, man), (0xF200, 0xA00, 0))
        # header fields per parse_riscv_bootloader
        self.assertEqual(struct.unpack_from("<I", nvfw, 0)[0], 0x10DE)
        self.assertEqual(struct.unpack_from("<I", nvfw, 4)[0], 1)
        self.assertEqual(struct.unpack_from("<I", nvfw, 12)[0], 0x20)  # hdr_off

    def test_nvfw_raw_image_passthrough(self):
        raw = b"\x01\x02\x03\x04" * 64
        img, cod, dat, man = stg._parse_nvfw_bootloader(raw)
        self.assertEqual((img, cod, dat, man), (raw, 0, 0, 0))

    def test_h1_container_tier_incompatible_with_parse_fmc(self):
        # Documents [A] the H1 risk: a 384/384-tier container builds fine but the repo
        # parse_fmc (fsp.rs:49-51) requires exactly 97/96 B and would reject it.
        alt_fmc = stg._read_fmc_archive_at(self.pe, self.vas["alt_fmc_arch"])
        elf = stg.build_elf32_fmc(alt_fmc[0x23], alt_fmc[0x17], alt_fmc[0x34], alt_fmc[0x39])
        secs = stg._parse_elf32_sections(elf)
        self.assertNotEqual(len(secs["publickey"]), 97)
        self.assertNotEqual(len(secs["signature"]), 96)


class TestEndToEnd(FixtureTestCase):
    def test_main_gb203_stages_three_files(self):
        store = self.make_store()
        out = self.root / "out-gb203"
        rc, _ = run_main(["--arch", "gb203", "--driver-store", str(store), "--out-dir", str(out)])
        self.assertEqual(rc, 0)
        self.assertEqual((out / stg.GSP_FILE).read_bytes(), self.fx["gsp"])
        fmc_secs = stg._parse_elf32_sections((out / "fmc_gb203.bin").read_bytes())
        self.assertEqual(fmc_secs["image"], self.fx["fmc_image"])
        img, _, _, _ = stg._parse_nvfw_bootloader((out / "bootloader_gb203.bin").read_bytes())
        self.assertEqual(img, self.fx["bl_image"])

    def test_main_gb202_default_naming_unchanged(self):
        store = self.make_store()
        out = self.root / "out-gb202"
        rc, _ = run_main(["--driver-store", str(store), "--out-dir", str(out)])
        self.assertEqual(rc, 0)
        self.assertTrue((out / "fmc_gb202.bin").is_file())
        self.assertTrue((out / "bootloader_gb202.bin").is_file())
        self.assertFalse((out / "fmc_gb203.bin").exists())

    def test_main_gb203_h2_bytes_identical_to_gb202(self):
        # Under H2 the staged payload bytes must not depend on --arch (only names do).
        store = self.make_store()
        out2 = self.root / "o2"
        out3 = self.root / "o3"
        run_main(["--arch", "gb202", "--driver-store", str(store), "--out-dir", str(out2)])
        run_main(["--arch", "gb203", "--driver-store", str(store), "--out-dir", str(out3)])
        self.assertEqual(
            (out2 / "fmc_gb202.bin").read_bytes(), (out3 / "fmc_gb203.bin").read_bytes()
        )
        self.assertEqual(
            (out2 / "bootloader_gb202.bin").read_bytes(),
            (out3 / "bootloader_gb203.bin").read_bytes(),
        )

    def test_main_h1_override_stages_alt_archives(self):
        store = self.make_store()
        out = self.root / "out-h1"
        rc, output = run_main([
            "--arch", "gb203",
            "--fmc-archive-va", hex(self.vas["alt_fmc_arch"]),
            "--bl-archive-va", hex(self.vas["alt_bl_arch"]),
            "--driver-store", str(store), "--out-dir", str(out),
        ])
        self.assertEqual(rc, 0)
        self.assertIn("WARNING", output)  # 384/384 tier warning
        fmc_secs = stg._parse_elf32_sections((out / "fmc_gb203.bin").read_bytes())
        self.assertEqual(fmc_secs["image"], self.fx["alt_fmc_image"])
        img, _, _, _ = stg._parse_nvfw_bootloader((out / "bootloader_gb203.bin").read_bytes())
        self.assertEqual(img, self.fx["alt_bl_image"])

    def test_dry_run_writes_nothing(self):
        store = self.make_store()
        out = self.root / "dry-out"
        rc, output = run_main([
            "--arch", "gb203", "--dry-run",
            "--driver-store", str(store), "--out-dir", str(out),
        ])
        self.assertEqual(rc, 0)
        self.assertIn("no files written", output)
        self.assertFalse(out.exists())

    def test_list_archives_read_only(self):
        store = self.make_store()
        out = self.root / "list-out"
        rc, output = run_main([
            "--list-archives", "--driver-store", str(store), "--out-dir", str(out),
        ])
        self.assertEqual(rc, 0)
        self.assertIn("3 FMC, 2 bootloader", output)
        self.assertFalse(out.exists())

    def test_missing_files_error(self):
        empty = self.root / "nv_dispi.inf_amd64_empty"
        empty.mkdir()
        with self.assertRaises(FileNotFoundError):
            run_main(["--driver-store", str(empty), "--out-dir", str(self.root / "x")])


class TestLocateDriverStore(FixtureTestCase):
    def test_single_complete_package(self):
        fake_root = self.root / "FileRepository"
        store = self.make_store()
        # move store under fake_root
        target = fake_root / store.name
        fake_root.mkdir(exist_ok=True)
        store.rename(target)
        self.assertEqual(stg.locate_driver_store(None, root=str(fake_root)), target)

    def test_complete_preferred_over_stale(self):
        fake_root = self.root / "FileRepository"
        fake_root.mkdir()
        stale = fake_root / "nv_dispi.inf_amd64_FFFFFFFFFFFFFFFF"
        stale.mkdir()
        (stale / "nvcubins.bin").write_bytes(b"stale")
        complete = fake_root / "nv_dispi.inf_amd64_0000000000000001"
        complete.mkdir()
        (complete / stg.GSP_FILE).write_bytes(self.fx["gsp"])
        (complete / "nvlddmkm.sys").write_bytes(self.fx["pe"])
        # alphabetically-last is the stale one; the complete package must still win
        self.assertEqual(stg.locate_driver_store(None, root=str(fake_root)), complete)

    def test_override_wins(self):
        fake_root = self.root / "FileRepository"
        fake_root.mkdir()
        other = fake_root / "nv_dispi.inf_amd64_0000000000000002"
        other.mkdir()
        self.assertEqual(stg.locate_driver_store(str(other), root=str(fake_root)), other)

    def test_override_missing_dir_raises(self):
        with self.assertRaises(FileNotFoundError):
            stg.locate_driver_store(str(self.root / "nope"), root=str(self.root))

    def test_no_packages_raises(self):
        empty = self.root / "EmptyRoot"
        empty.mkdir()
        with self.assertRaises(FileNotFoundError):
            stg.locate_driver_store(None, root=str(empty))


class TestSelfTest(unittest.TestCase):
    def test_self_test_passes(self):
        with contextlib.redirect_stdout(io.StringIO()):
            rc = stg.run_self_test()
        self.assertEqual(rc, 0)


if __name__ == "__main__":
    unittest.main(verbosity=2)
