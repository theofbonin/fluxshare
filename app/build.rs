fn main() {
    // Linux: packed relative relocations (DT_RELR) shrink the PIE's relocation table from ~2 MB to
    // ~25 KB, which ld.so otherwise reads (and keeps resident) at startup. Needs glibc >= 2.36 at
    // runtime; we already require 2.39 and the Flatpak runtime has 2.44. Here rather than in
    // .cargo/config.toml rustflags so that only the final link changes, not every crate's build.
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") == "linux" && var("CARGO_CFG_TARGET_ENV") == "gnu" {
        println!("cargo:rustc-link-arg-bins=-Wl,-z,pack-relative-relocs");
    }
    if var("CARGO_CFG_TARGET_OS") == "windows" {
        // Icon plus version info (Properties > Details): SignPath checks the product name and
        // version of every signed file. The .rc is generated to fill in the crate version.
        println!("cargo:rerun-if-changed=fluxshare.rc");
        println!("cargo:rerun-if-changed=../packaging/windows/fluxshare.ico");
        let version = var("CARGO_PKG_VERSION");
        let nums: Vec<&str> = version.split(['.', '-']).take(3).collect();
        let num = format!("{},{},{},0", nums[0], nums[1], nums[2]);
        let icon = std::path::Path::new(&var("CARGO_MANIFEST_DIR")).join("../packaging/windows/fluxshare.ico");
        let icon = icon.to_str().unwrap().replace('\\', "/");
        let rc = format!(
            r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {num}
PRODUCTVERSION {num}
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "ProductName", "FluxShare"
      VALUE "FileDescription", "FluxShare"
      VALUE "OriginalFilename", "fluxshare.exe"
      VALUE "ProductVersion", "{version}"
      VALUE "FileVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
        );
        let path = std::path::Path::new(&var("OUT_DIR")).join("fluxshare.rc");
        std::fs::write(&path, rc).expect("write fluxshare.rc");
        embed_resource::compile(&path, embed_resource::NONE)
            .manifest_required()
            .expect("embed the FluxShare executable icon and version");
    }
    if var("CARGO_CFG_TARGET_OS") == "macos" {
        // WebRTC's static archive contains Objective-C categories (including NSString
        // conversions). The final executable must link those objects for runtime dispatch.
        println!("cargo:rustc-link-arg=-ObjC");

        // The ScreenCaptureKit bridge uses @rpath Swift libraries in the system dyld cache.
        // Add the system path to both the test executable and the distributed binary.
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    }
    // @tr() text is translated from translations/<lang>/LC_MESSAGES/fluxshare.po, compiled into
    // the binary. No default context, so one .po entry serves every use of the same text.
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent-dark".into())
        .with_bundled_translations("translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("slint compile");
}
