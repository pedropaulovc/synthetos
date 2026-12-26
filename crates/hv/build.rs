use std::{env, path::PathBuf};

fn main() {
    let here = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rustc-link-arg-bins=-T{}", here.join("linker.ld").display());
    println!("cargo:rerun-if-changed=linker.ld");
    println!("cargo:rerun-if-changed=src/boot.s");
    println!("cargo:rerun-if-env-changed=GUEST_ELF");
    let guest = env::var("GUEST_ELF").expect("GUEST_ELF must point at the built guest image; use `make`");
    println!("cargo:rerun-if-changed={guest}");
    println!("cargo:rustc-env=GUEST_ELF={guest}");
}
