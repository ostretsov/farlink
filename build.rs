//! Windows (mingw) builds: link the C++ runtime that OpenH264 needs into the
//! programs, so they don't need libstdc++-6.dll (see `.cargo/config.toml`).

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "windows" && env == "gnu" {
        // At the very end of the link, as a group with what libstdc++ itself
        // needs (C runtime, GCC support, threads): the linker reads libraries
        // once, in order, and OpenH264 comes in Rust's libraries before.
        for arg in [
            "-Wl,--start-group",
            "-l:libstdc++.a",
            "-lgcc",
            "-lgcc_eh",
            "-l:libpthread.a",
            "-lmingw32",
            "-lmingwex",
            "-lmsvcrt",
            "-lkernel32",
            "-Wl,--end-group",
        ] {
            println!("cargo:rustc-link-arg={arg}");
        }
    }
}
