fn main() {
    // Ask Windows for the UAC prompt at launch: the purge calls need admin rights.
    // shortcut: MSVC-linker flags only; other toolchains get no manifest and rely on
    // the runtime privilege check in main().
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:level='requireAdministrator'");
    }
}
