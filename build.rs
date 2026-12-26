//! Build metadata for the client diagnostic (F-059).
//!
//! Cargo exposes the resolved target triple only to build scripts. The doctor
//! reports it as `target`; nothing here is a runtime test hook (ruling R1).

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=POSTQUAY_TARGET={target}");
}
