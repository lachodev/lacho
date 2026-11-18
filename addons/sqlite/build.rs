//! SQLite's WAL code names `mmap` in its system call table (the engine never
//! maps: its wal-index is on the heap). WASI has it in an emulation library.
fn main() {
    println!("cargo:rerun-if-env-changed=WASI_SYSROOT");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("wasi") {
        return;
    }
    let sysroot = std::env::var("WASI_SYSROOT").expect("WASI_SYSROOT is not set (see addons/build.sh)");
    println!("cargo:rustc-link-search=native={sysroot}/lib/wasm32-wasip1");
    println!("cargo:rustc-link-lib=static=wasi-emulated-mman");
}
