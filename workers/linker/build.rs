fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("emscripten") {
        println!("cargo::rustc-link-arg=-sINITIAL_MEMORY=2MB");
        println!("cargo::rustc-link-arg=-sSTACK_SIZE=512KB");
    }
}
