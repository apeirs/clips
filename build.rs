//! Windows: compile the icon, manifest and version info into clips.exe.

fn main() {
    println!("cargo:rerun-if-changed=windows");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("windows");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("clips-res.o");
    let windres = std::env::var("WINDRES").unwrap_or_else(|_| "windres".into());
    let status = std::process::Command::new(&windres)
        .current_dir(&dir)
        .args(["-i", "clips.rc", "-O", "coff", "-o"])
        .arg(&out)
        .status()
        .unwrap_or_else(|e| panic!("{windres}: {e}"));
    assert!(status.success(), "{windres} failed");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}
