//! The system package is optional even for a workspace-wide --all-features
//! build. HarfBuzz can also be built without its Core Text bridge.

pub(super) fn configure() {
    println!("cargo:rustc-check-cfg=cfg(fast_harfbuzz_gpu)");
    #[cfg(all(target_os = "macos", feature = "harfbuzz-gpu"))]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos")
        && std::env::var_os("DOCS_RS").is_none()
    {
        match pkg_config::Config::new()
            .atleast_version("15.2.0")
            .probe("harfbuzz-gpu")
        {
            Ok(lib)
                if lib
                    .include_paths
                    .iter()
                    .any(|path| path.join("hb-coretext.h").is_file()) =>
            {
                println!("cargo:rustc-cfg=fast_harfbuzz_gpu");
            }
            _ => println!(
                "cargo:warning=harfbuzz-gpu >= 15.2.0 with Core Text unavailable via pkg-config. Using native glyph rasterization."
            ),
        }
    }
}
