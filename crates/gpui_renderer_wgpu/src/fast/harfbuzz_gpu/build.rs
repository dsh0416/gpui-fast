fn main() {
    println!("cargo:rustc-check-cfg=cfg(fast_harfbuzz_gpu)");
    #[cfg(feature = "harfbuzz-gpu")]
    if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|family| family.contains("wasm"))
        || pkg_config::Config::new()
            .atleast_version("15.2.0")
            .probe("harfbuzz-gpu")
            .is_ok()
    {
        println!("cargo:rustc-cfg=fast_harfbuzz_gpu");
    } else {
        println!("cargo:warning=harfbuzz-gpu >= 15.2.0 unavailable. Using native bitmap glyphs.");
    }
}
