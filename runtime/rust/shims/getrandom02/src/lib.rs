//! `getrandom` 0.2 for wasm32-wasip3.
//!
//! The published crate calls preview 1 `random_get`. This target has
//! `wasi:random/random@0.3.0` instead.

#![no_std]

use core::fmt;
use core::mem::MaybeUninit;
use core::num::NonZeroU32;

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
pub struct Error(NonZeroU32);

impl Error {
    pub const UNSUPPORTED: Error = Self::internal(0);
    pub const ERRNO_NOT_POSITIVE: Error = Self::internal(1);
    pub const UNEXPECTED: Error = Self::internal(2);
    pub const IOS_SEC_RANDOM: Error = Self::internal(3);
    pub const WINDOWS_RTL_GEN_RANDOM: Error = Self::internal(4);
    pub const FAILED_RDRAND: Error = Self::internal(5);
    pub const NO_RDRAND: Error = Self::internal(6);
    pub const WEB_CRYPTO: Error = Self::internal(7);
    pub const WEB_GET_RANDOM_VALUES: Error = Self::internal(8);
    pub const VXWORKS_RAND_SECURE: Error = Self::internal(11);
    pub const NODE_CRYPTO: Error = Self::internal(12);
    pub const NODE_RANDOM_FILL_SYNC: Error = Self::internal(13);
    pub const NODE_ES_MODULE: Error = Self::internal(14);
    pub const INTERNAL_START: u32 = 1 << 31;
    pub const CUSTOM_START: u32 = (1 << 31) + (1 << 30);

    const fn internal(n: u16) -> Error {
        Error(NonZeroU32::new(Self::INTERNAL_START + n as u32).unwrap())
    }

    pub fn raw_os_error(self) -> Option<i32> {
        None
    }

    pub const fn code(self) -> NonZeroU32 {
        self.0
    }
}

impl From<NonZeroU32> for Error {
    fn from(code: NonZeroU32) -> Self {
        Self(code)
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
        write!(f, "getrandom: {}", self.0.get())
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

pub fn getrandom(dest: &mut [u8]) -> Result<(), Error> {
    fill(dest);
    Ok(())
}

pub fn getrandom_uninit(dest: &mut [MaybeUninit<u8>]) -> Result<&mut [u8], Error> {
    let dest = unsafe { &mut *(dest as *mut [MaybeUninit<u8>] as *mut [u8]) };
    fill(dest);
    Ok(dest)
}

fn fill(dest: &mut [u8]) {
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
