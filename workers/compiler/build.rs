fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("emscripten") {
        // Keep the compiler Worker's own Wasm linear memory small (2 MiB vs Emscripten's
        // 16 MiB default) so it leaves full headroom for rustc's 150 MiB cap + 27 MiB sysroot.
        println!("cargo::rustc-link-arg=-sINITIAL_MEMORY=2MB");
        println!("cargo::rustc-link-arg=-sSTACK_SIZE=512KB");
    }
}
