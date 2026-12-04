//! Windows: compile the icon, manifest and version info into clips.exe.

fn main() {
    println!("cargo:rerun-if-changed=windows");
    println!("cargo:rerun-if-changed=Cargo.toml");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("windows");
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    // The version in Cargo.toml is the only one; clips.rc reads it from here.
    let v = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut parts: Vec<&str> = v.split(['.', '-']).take(3).collect();
    parts.resize(3, "0");
    std::fs::write(out_dir.join("version.h"), format!("#define CLIPS_VERSION \"{v}\"\n#define CLIPS_VERSION_COMMA {},0\n", parts.join(","))).unwrap();
    let out = out_dir.join("clips-res.o");
    let windres = std::env::var("WINDRES").unwrap_or_else(|_| "windres".into());
    let status = std::process::Command::new(&windres)
        .current_dir(&dir)
        .arg("-I")
        .arg(&out_dir)
        .args(["-i", "clips.rc", "-O", "coff", "-o"])
        .arg(&out)
        .status()
        .unwrap_or_else(|e| panic!("{windres}: {e}"));
    assert!(status.success(), "{windres} failed");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}
