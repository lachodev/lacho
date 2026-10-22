//! `getrandom` 0.3 for wasm32-wasip3.
//!
//! 0.3.4 refuses to compile unless the target is preview 1 or 2. Preview 3
//! already has `wasi:random/random@0.3.0`, which is what 0.4 calls.

#![no_std]

use core::fmt;
use core::mem::MaybeUninit;
use core::num::NonZeroI32;

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "wasi:random/random@0.3.0")]
unsafe extern "C" {
    #[link_name = "get-random-u64"]
    safe fn get_random_u64() -> u64;
}

#[cfg(not(target_arch = "wasm32"))]
unsafe extern "C" {
    fn getentropy(buf: *mut u8, len: usize) -> i32;
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub struct Error(NonZeroI32);

impl Error {
    pub const UNSUPPORTED: Error = Self::internal(0);
    pub const ERRNO_NOT_POSITIVE: Error = Self::internal(1);
    pub const UNEXPECTED: Error = Self::internal(2);

    const fn internal(n: u16) -> Error {
        Error(NonZeroI32::new((1 << 16) + n as i32).unwrap())
    }

    pub fn raw_os_error(self) -> Option<i32> {
        None
    }

    pub const fn new_custom(n: u16) -> Error {
        Error(NonZeroI32::new((1 << 17) + n as i32).unwrap())
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("internal_code", &self.0.get())
            .finish()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "getrandom error {}", self.0.get())
    }
}

#[cfg(feature = "std")]
extern crate std;

#[cfg(feature = "std")]
impl From<Error> for std::io::Error {
    fn from(err: Error) -> Self {
        std::io::Error::new(std::io::ErrorKind::Other, err)
    }
}

#[cfg(feature = "std")]
impl std::error::Error for Error {}

pub fn fill(dest: &mut [u8]) -> Result<(), Error> {
    fill_bytes(dest);
    Ok(())
}

pub fn fill_uninit(dest: &mut [MaybeUninit<u8>]) -> Result<&mut [u8], Error> {
    let dest = unsafe { &mut *(dest as *mut [MaybeUninit<u8>] as *mut [u8]) };
    fill_bytes(dest);
    Ok(dest)
}

pub fn u32() -> Result<u32, Error> {
    Ok(next_u64() as u32)
}

pub fn u64() -> Result<u64, Error> {
    Ok(next_u64())
}

fn fill_bytes(dest: &mut [u8]) {
    let mut at = 0;
    while at < dest.len() {
        let bytes = next_u64().to_le_bytes();
        let n = (dest.len() - at).min(bytes.len());
        dest[at..at + n].copy_from_slice(&bytes[..n]);
        at += n;
    }
}

#[cfg(target_arch = "wasm32")]
fn next_u64() -> u64 {
    get_random_u64()
}

#[cfg(not(target_arch = "wasm32"))]
fn next_u64() -> u64 {
    let mut bytes = [0u8; 8];
    let rc = unsafe { getentropy(bytes.as_mut_ptr(), bytes.len()) };
    if rc != 0 {
        panic!("getentropy");
    }
    u64::from_le_bytes(bytes)
}
