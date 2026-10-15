//! `lacho_host` imports. Off wasm no host is present: operations fail at
//! once, so app code still compiles and unit-tests on the build machine.

#[cfg(target_family = "wasm")]
mod imp {
    #[link(wasm_import_module = "lacho_host")]
    extern "C" {
        fn submit(kind: i32, ptr: i32, len: i32) -> i32;
        fn finish(task: i32, status: i32, ptr: i32, len: i32);
        fn abandon(op: i32);
    }

    /// The host copies `payload` before this returns.
    pub fn submit_op(kind: i32, payload: &[u8]) -> u32 {
        unsafe { submit(kind, payload.as_ptr() as i32, payload.len() as i32) as u32 }
    }

    pub fn finish_task(task: u32, status: i32, result: &[u8]) {
        unsafe { finish(task as i32, status, result.as_ptr() as i32, result.len() as i32) }
    }

    pub fn abandon_op(op: u32) {
        unsafe { abandon(op as i32) }
    }
}

#[cfg(not(target_family = "wasm"))]
mod imp {
    pub fn submit_op(_kind: i32, _payload: &[u8]) -> u32 {
        0
    }

    pub fn finish_task(_task: u32, _status: i32, _result: &[u8]) {}

    pub fn abandon_op(_op: u32) {}
}

pub(crate) use imp::*;

pub(crate) const NO_HOST: &str = "not running on a Lacho host";
