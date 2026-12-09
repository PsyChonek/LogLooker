fn main() {
    tauri_build::build();
    embed_test_manifest();
}

/// Integration test binaries that start the agent bridge need the Common
/// Controls v6 manifest the app binary gets from tauri-build, otherwise they
/// exit with STATUS_ENTRYPOINT_NOT_FOUND (the confirmation dialog imports
/// TaskDialogIndirect). Applies to test targets only.
fn embed_test_manifest() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }
    let manifest = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("tests")
        .join("windows-app-manifest.xml");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rustc-link-arg-tests=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-tests=/MANIFESTINPUT:{}",
        manifest.display()
    );
}
