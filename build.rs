fn main() {
    // The bundled UnRAR source reads the registry (GetRarDataPath) and needs advapi32 on Windows.
    let windows = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows");
    if windows && std::env::var_os("CARGO_FEATURE_RAR").is_some() {
        println!("cargo:rustc-link-lib=advapi32");
    }
    // Embed nothing else; keep the build script cheap.
    println!("cargo:rerun-if-changed=build.rs");
}
