//! Host calls. The bindings live in one crate so the component type is linked once.

pub use lacho_platform_host::dial as lacho_dial;
pub use lacho_platform_host::hangup as lacho_hangup;
pub use lacho_platform_host::exchange as lacho_exchange;
pub use lacho_platform_host::respond as lacho_respond;
pub use lacho_platform_host::try_accept as lacho_try_accept;
pub use lacho_platform_host::wait as lacho_wait;
pub use lacho_platform_host::Accepted;
