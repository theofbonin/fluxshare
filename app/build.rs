fn main() {
    // Linux: packed relative relocations (DT_RELR) shrink the PIE's relocation table from ~2 MB to
    // ~25 KB, which ld.so otherwise reads (and keeps resident) at startup. Needs glibc >= 2.36 at
    // runtime; we already require 2.39 and the Flatpak runtime has 2.44. Here rather than in
    // .cargo/config.toml rustflags so that only the final link changes, not every crate's build.
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") == "linux" && var("CARGO_CFG_TARGET_ENV") == "gnu" {
        println!("cargo:rustc-link-arg-bins=-Wl,-z,pack-relative-relocs");
    }
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("slint compile");
}
