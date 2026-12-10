use std::path::{Path, PathBuf};
use std::process::Command;

fn find_windows_rc() -> Option<(PathBuf, bool)> {
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if kits_bin.is_dir() {
        if let Ok(entries) = std::fs::read_dir(kits_bin) {
            let mut candidates: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|x| x.path().join("x64").join("rc.exe")))
                .filter(|p| p.is_file())
                .collect();
            candidates.sort();
            if let Some(newest) = candidates.pop() {
                return Some((newest, false));
            }
        }
    }
    for tool in ["rc.exe", "llvm-rc.exe"] {
        if let Ok(out) = Command::new("where.exe").arg(tool).output() {
            if out.status.success() {
                let first = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                if !first.is_empty() && Path::new(&first).is_file() {
                    return Some((PathBuf::from(first), tool == "llvm-rc.exe"));
                }
            }
        }
    }
    None
}

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/icon.rc");
    println!("cargo:rerun-if-changed=assets/phosphor.ico");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR missing"));
    let res = out_dir.join("icon.res");

    let Some((rc_exe, is_llvm)) = find_windows_rc() else {
        panic!("Could not find rc.exe or llvm-rc.exe to compile assets/icon.rc");
    };

    let mut cmd = Command::new(&rc_exe);
    if !is_llvm {
        cmd.arg("/nologo");
    }
    let status = cmd
        .arg("/fo")
        .arg(&res)
        .arg("assets/icon.rc")
        .status()
        .expect("Failed to execute Windows resource compiler");

    assert!(status.success(), "Resource compiler failed with {status}");
    println!("cargo:rustc-link-arg-bins={}", res.display());
}
