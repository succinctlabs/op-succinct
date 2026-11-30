use std::env;

fn main() {
    // Custom RUSTFLAGS take precedence over the workspace target flags.
    println!("cargo:rerun-if-env-changed=CARGO_CFG_CURVE25519_DALEK_BACKEND");
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64") &&
        env::var("CARGO_CFG_CURVE25519_DALEK_BACKEND").as_deref() != Ok("serial")
    {
        panic!(
            r#"x86_64 host builds require --cfg curve25519_dalek_backend="serial" in custom Rust flags (RUSTSEC-2026-0620)"#
        );
    }
}
