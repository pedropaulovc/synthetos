fn main() {
    let here = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg-bins=-T{here}/linker.ld");
    println!("cargo:rerun-if-changed=linker.ld");
}
