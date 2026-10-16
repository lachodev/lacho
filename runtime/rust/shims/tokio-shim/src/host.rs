//! Host imports the shim calls. The names are `lacho_host::{wait, try_accept, respond, dial, exchange}`.

#[link(wasm_import_module = "lacho_host")]
unsafe extern "C" {
    #[link_name = "wait"]
    pub fn lacho_wait() -> i32;

    #[link_name = "try_accept"]
    pub fn lacho_try_accept(ptr: *mut u8, cap: i32, id_out: *mut i32, n_out: *mut i32) -> i32;

    #[link_name = "respond"]
    pub fn lacho_respond(id: i32, ptr: *const u8, len: i32) -> i32;

    #[link_name = "dial"]
    pub fn lacho_dial() -> i32;

    #[link_name = "exchange"]
    pub fn lacho_exchange(
        id: i32,
        class: i32,
        ptr: *const u8,
        len: i32,
        out_ptr: *mut u8,
        out_cap: i32,
        n_out: *mut i32,
    ) -> i32;
}
