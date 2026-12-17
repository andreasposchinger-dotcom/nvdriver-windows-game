use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_wdk_km_x64_dir() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("WDK_KM_LIB_DIR") {
        let p = PathBuf::from(explicit);
        if p.join("ntoskrnl.lib").is_file() {
            return Some(p);
        }
    }
    let kits_lib = Path::new(r"C:\Program Files (x86)\Windows Kits\10\Lib");
    let entries = std::fs::read_dir(kits_lib).ok()?;
    let mut versions: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|d| d.path()))
        .filter(|p| p.join("km").join("x64").join("ntoskrnl.lib").is_file())
        .collect();
    versions.sort();
    versions.pop().map(|v| v.join("km").join("x64"))
}

/// MSVC `lib.exe` candidates from any Visual Studio install on this host
/// (`<VS root>\<version>\<edition>\VC\Tools\MSVC\*\bin\Hostx64\x64`), so import-library
/// generation works even when no WDK `km` libs and no `llvm-dlltool` are on PATH.
fn find_vs_lib_exe_candidates() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in [
        r"C:\Program Files\Microsoft Visual Studio",
        r"C:\Program Files (x86)\Microsoft Visual Studio",
    ] {
        let Ok(versions) = std::fs::read_dir(root) else {
            continue;
        };
        for version in versions.filter_map(|e| e.ok()) {
            let Ok(editions) = std::fs::read_dir(version.path()) else {
                continue;
            };
            for edition in editions.filter_map(|e| e.ok()) {
                let msvc = edition.path().join("VC").join("Tools").join("MSVC");
                let Ok(tools) = std::fs::read_dir(&msvc) else {
                    continue;
                };
                for tool in tools.filter_map(|e| e.ok()) {
                    let p = tool
                        .path()
                        .join("bin")
                        .join("Hostx64")
                        .join("x64")
                        .join("lib.exe");
                    if p.is_file() {
                        candidates.push(p);
                    }
                }
            }
        }
    }
    candidates.sort();
    candidates
}

fn generate_import_lib(def_path: &Path, out_lib: &Path) {
    let dlltool_status = Command::new("llvm-dlltool")
        .args(["-m", "i386:x86-64", "-d"])
        .arg(def_path)
        .arg("-l")
        .arg(out_lib)
        .status();

    if matches!(dlltool_status, Ok(s) if s.success()) {
        return;
    }

    // No `llvm-dlltool` on PATH: try the Visual Studio MSVC `lib.exe` installs
    // (newest first), then a bare `lib.exe` from PATH as the last resort.
    let mut candidates = find_vs_lib_exe_candidates();
    candidates.reverse();
    candidates.push(PathBuf::from("lib.exe"));

    let mut errors: Vec<String> = Vec::new();
    for lib_exe in &candidates {
        let status = Command::new(lib_exe)
            .arg("/NOLOGO")
            .arg("/MACHINE:X64")
            .arg(format!("/DEF:{}", def_path.display()))
            .arg(format!("/OUT:{}", out_lib.display()))
            .status();
        match status {
            Ok(s) if s.success() => return,
            Ok(s) => errors.push(format!("{} exited with {s}", lib_exe.display())),
            Err(e) => errors.push(format!("{} could not be started: {e}", lib_exe.display())),
        }
    }

    panic!(
        "neither llvm-dlltool nor MSVC lib.exe succeeded for kernel import library generation: {}",
        errors.join("; ")
    );
}

fn find_windows_kit_rc() -> Option<PathBuf> {
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = std::fs::read_dir(kits_bin).ok()?;
    let mut versions: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|d| d.path()))
        .filter(|p| p.join("x64").join("rc.exe").is_file())
        .collect();
    versions.sort();
    versions.pop().map(|v| v.join("x64").join("rc.exe"))
}

fn compile_version_resource(out_dir: &Path) -> Option<PathBuf> {
    let rc_exe = find_windows_kit_rc()?;
    let rc_path = out_dir.join("nvdriver_wddm_ver.rc");
    let res_path = out_dir.join("nvdriver_wddm_ver.res");
    // Embed VS_VERSION_INFO so dxgkrnl KMTQAITYPE_KMD_DRIVER_VERSION (0x31)
    // reports 20.0.16.2171 -> NVML formats KMD Version as 621.49.
    let rc_src = "1 VERSIONINFO\r\nFILEVERSION 20,0,16,2171\r\nPRODUCTVERSION 20,0,16,2171\r\nFILEFLAGSMASK 0x3fL\r\nFILEFLAGS 0x0L\r\nFILEOS 0x40004L\r\nFILETYPE 0x3L\r\nFILESUBTYPE 0x7L\r\nBEGIN\r\n    BLOCK \"StringFileInfo\"\r\n    BEGIN\r\n        BLOCK \"040904b0\"\r\n        BEGIN\r\n            VALUE \"CompanyName\", \"nvdriver\"\r\n            VALUE \"FileDescription\", \"nvdriver-windows WDDM Kernel Mode Driver\"\r\n            VALUE \"FileVersion\", \"20.0.16.2171\"\r\n            VALUE \"InternalName\", \"nvdriver_wddm.sys\"\r\n            VALUE \"OriginalFilename\", \"nvdriver_wddm.sys\"\r\n            VALUE \"ProductName\", \"nvdriver-windows\"\r\n            VALUE \"ProductVersion\", \"20.0.16.2171\"\r\n        END\r\n    END\r\n    BLOCK \"VarFileInfo\"\r\n    BEGIN\r\n        VALUE \"Translation\", 0x0409, 1200\r\n    END\r\nEND\r\n";
    std::fs::write(&rc_path, rc_src).ok()?;
    let st = Command::new(rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .ok()?;
    if st.success() && res_path.is_file() {
        Some(res_path)
    } else {
        None
    }
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    println!("cargo:rerun-if-changed=defs/ntoskrnl.def");
    println!("cargo:rerun-if-changed=defs/hal.def");
    println!("cargo:rerun-if-env-changed=WDK_KM_LIB_DIR");

    if let Some(wdk_dir) = find_wdk_km_x64_dir() {
        println!("cargo:rustc-link-search=native={}", wdk_dir.display());
    } else {
        let defs_dir = manifest_dir.join("defs");
        generate_import_lib(
            &defs_dir.join("ntoskrnl.def"),
            &out_dir.join("ntoskrnl.lib"),
        );
        generate_import_lib(&defs_dir.join("hal.def"), &out_dir.join("hal.lib"));
        println!("cargo:rustc-link-search=native={}", out_dir.display());
    }

    if let Some(res_path) = compile_version_resource(&out_dir) {
        println!("cargo:rustc-cdylib-link-arg={}", res_path.display());
    }

    // Native Windows x64 kernel-mode driver PE32+ link flags (matching nvlddmkm.sys hardening).
    for arg in [
        "/NODEFAULTLIB",
        "/SUBSYSTEM:NATIVE",
        "/DRIVER",
        "/ENTRY:DriverEntry",
        "/INTEGRITYCHECK",
        "/DYNAMICBASE",
        "/HIGHENTROPYVA",
        "/NXCOMPAT",
        "/OPT:REF",
        "/OPT:ICF",
        "/MERGE:.edata=.rdata",
    ] {
        println!("cargo:rustc-cdylib-link-arg={arg}");
    }
}
