fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("emscripten") {
        // Shrink Emscripten's default 16 MiB initial linear memory + ~2 MiB stack to 2 MiB
        // (ALLOW_MEMORY_GROWTH remains enabled so linear memory grows on demand).
        println!("cargo::rustc-link-arg=-sINITIAL_MEMORY=2MB");
        println!("cargo::rustc-link-arg=-sSTACK_SIZE=512KB");
    }
}
