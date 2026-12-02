use std::path::PathBuf;
use std::process::Command;

fn main() {
    // The window UI: Slint with its Fluent (Windows 11) style.
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent".into()),
    )
    .expect("compile ui/app.slint");

    // Common Controls v6 (themed controls) without a resource compiler.
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
    );

    // Build the virtual-camera DLL and embed it, so the app ships as one exe
    // that extracts the driver on Install. A separate target dir avoids
    // deadlocking on the outer build's lock.
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("..");
    for p in ["vcam/src", "vcam/Cargo.toml", "common/shm.rs"] {
        println!("cargo:rerun-if-changed={}", root.join(p).display());
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let target = out.join("vcam-target");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--release", "-p", "lenslink_vcam", "--target-dir"])
        .arg(&target)
        .current_dir(&root)
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .expect("run cargo for lenslink_vcam");
    assert!(status.success(), "building lenslink_vcam failed");
    std::fs::copy(target.join("release").join("lenslink_vcam.dll"), out.join("lenslink_vcam.dll"))
        .expect("copy lenslink_vcam.dll");
}
