//! Write Lacho apps in Rust.
//!
//! An app is a `cdylib` built for `wasm32-wasip1`. It hands Lacho a tower
//! service, normally an axum `Router`:
//!
//! ```ignore
//! use axum::{routing::get, Router};
//!
//! fn router() -> Router {
//!     Router::new().route("/", get(|| async { "hello" }))
//! }
//!
//! lacho_sdk::app!(router);
//! ```
//!
//! One instance serves every request of an app, many at a time: while a
//! request waits on a fetch, a database call or a timer, other requests run.
//! Statics and heap survive between requests and across sleep: the host
//! snapshots the instance's memory when no request is in flight and restores
//! it on the next wake. Data that must outlive a redeploy belongs in an addon.
//!
//! Host clients are async: [`fetch()`], [`sqlite`], [`postgres`], [`valkey`],
//! [`vfs`], [`sleep`]. Guests have no sockets; outbound HTTPS runs on the host.
//!
//! Optional handlers:
//!
//! - `init = f` (`async fn() -> Result<(), E>`) runs once per fresh boot,
//!   after env is loaded (not after a snapshot restore). `Err` fails the boot.
//! - `command = f` (`async fn(Vec<String>) -> Result<String, E>`) runs
//!   one-off commands (`lacho run`) with the app's addons attached.

pub mod env;
pub mod fetch;
pub mod postgres;
pub mod sqlite;
pub mod valkey;
pub mod vfs;

#[doc(hidden)]
pub mod __rt;
mod addon;
mod host;
mod op;

pub use addon::AddonError;
pub use fetch::{fetch, fetch_all, FetchError, FetchRequest, FetchResponse};
pub use op::sleep;

/// Register the app's service and export the guest ABI. `$service` is a
/// function returning the service (an axum `Router`); it runs once, on the
/// first request after a fresh boot.
///
/// ```ignore
/// lacho_sdk::app!(router);
/// lacho_sdk::app!(router, init = init);
/// lacho_sdk::app!(router, init = init, command = command);
/// lacho_sdk::app!(router, command = command);
/// ```
#[macro_export]
macro_rules! app {
    ($service:path) => {
        $crate::app!(@emit $service, $crate::__rt::no_init, $crate::__rt::no_command);
    };
    ($service:path, init = $init:path) => {
        $crate::app!(@emit $service, $init, $crate::__rt::no_command);
    };
    ($service:path, command = $command:path) => {
        $crate::app!(@emit $service, $crate::__rt::no_init, $command);
    };
    ($service:path, init = $init:path, command = $command:path) => {
        $crate::app!(@emit $service, $init, $command);
    };
    (@emit $service:path, $init:path, $command:path) => {
        const _: () = {
            fn __lacho_service() -> $crate::__rt::Handler {
                $crate::__rt::handler($service())
            }
            fn __lacho_init() -> $crate::__rt::LocalFut<::std::result::Result<(), ::std::string::String>> {
                $crate::__rt::init_fut($init())
            }
            fn __lacho_command(
                args: ::std::vec::Vec<::std::string::String>,
            ) -> $crate::__rt::LocalFut<::std::result::Result<::std::string::String, ::std::string::String>> {
                $crate::__rt::command_fut($command(args))
            }
            static __LACHO_APP: $crate::__rt::App = $crate::__rt::App {
                service: __lacho_service,
                init: __lacho_init,
                command: __lacho_command,
            };
            #[no_mangle]
            pub extern "C" fn lacho_start(task: i32, kind: i32, ptr: i32, len: i32) {
                $crate::__rt::start(task, kind, ptr, len, &__LACHO_APP)
            }
            #[no_mangle]
            pub extern "C" fn lacho_wake(op: i32, status: i32, ptr: i32, len: i32) {
                $crate::__rt::wake(op, status, ptr, len)
            }
            #[no_mangle]
            pub extern "C" fn lacho_cancel(task: i32) {
                $crate::__rt::cancel(task)
            }
            #[no_mangle]
            pub unsafe extern "C" fn cabi_realloc(
                old_ptr: i32,
                old_size: i32,
                align: i32,
                new_size: i32,
            ) -> i32 {
                $crate::__rt::realloc(old_ptr, old_size, align, new_size)
            }
        };
    };
}
