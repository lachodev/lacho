//! Tokio, as a normal program calls it, on wasm32-wasip1.
//!
//! `TcpListener::bind` and `axum::serve` stay the program's own code. The
//! listener does not open a port: the host already accepted the connection
//! and hands it over when the program accepts. An outbound stream's address
//! is irrelevant; the bytes say whether the host should answer with Postgres,
//! Valkey, or fetch.

//!
//! Only the program is built against this. What Cargo builds for the build
//! machine itself (a proc macro's dependencies, such as `sqlx`'s macros,
//! which use Tokio's sockets) gets Tokio as it is.

#[cfg(not(target_os = "wasi"))]
pub use tokio_host::*;

#[cfg(target_os = "wasi")]
#[path = "classify.rs"]
mod classify;

#[cfg(target_os = "wasi")]
mod host;
#[cfg(target_os = "wasi")]
mod park;

#[cfg(all(target_os = "wasi", feature = "net"))]
mod tcp;

#[cfg(all(target_os = "wasi", feature = "rt"))]
mod builder;
#[cfg(all(target_os = "wasi", feature = "rt"))]
mod exec;
#[cfg(all(target_os = "wasi", feature = "rt"))]
mod file_host;

#[cfg(target_os = "wasi")]
pub use tokio_real::io;

#[cfg(all(target_os = "wasi", feature = "macros"))]
pub use tokio_real::{join, pin, select, try_join};

#[cfg(all(target_os = "wasi", feature = "rt"))]
pub use tokio_real::task_local;

#[cfg(all(target_os = "wasi", feature = "macros"))]
#[doc(hidden)]
pub mod macros {
    pub use tokio_real::macros::*;
}

#[cfg(all(target_os = "wasi", feature = "macros"))]
pub use tokio_macros::main;
#[cfg(all(target_os = "wasi", feature = "macros"))]
pub use tokio_macros::test;

#[cfg(all(target_os = "wasi", feature = "rt"))]
pub use crate::exec::spawn;

/// Tokio's `task`, with the spawns and their handle from this executor: a
/// task given to Tokio's own scheduler would never run, and
/// `tokio::task::JoinHandle` has to be the type `tokio::spawn` returns.
#[cfg(all(target_os = "wasi", feature = "rt"))]
pub mod task {
    pub use tokio_real::task::*;

    pub use crate::exec::{spawn, spawn_blocking, JoinError, JoinHandle};
}

#[cfg(all(target_os = "wasi", feature = "sync"))]
pub use tokio_real::sync;

#[cfg(all(target_os = "wasi", feature = "time"))]
pub mod time;

#[cfg(all(target_os = "wasi", feature = "fs"))]
pub mod fs;

#[cfg(all(target_os = "wasi", feature = "process"))]
pub mod process;

/// The host stops an app; no signal reaches it. Shutdown code that waits on
/// Ctrl+C builds and waits for good.
#[cfg(all(target_os = "wasi", feature = "signal"))]
pub mod signal {
    pub async fn ctrl_c() -> std::io::Result<()> {
        std::future::pending().await
    }
}

#[cfg(all(target_os = "wasi", feature = "rt"))]
pub mod runtime {
    pub use tokio_real::runtime::{EnterGuard, RuntimeFlavor, TryCurrentError};

    pub use crate::builder::Builder;
    pub use crate::exec::{Handle, Runtime};
}

#[cfg(all(target_os = "wasi", feature = "net"))]
pub mod net {
    pub use crate::tcp::{lookup_host, TcpListener, TcpSocket, TcpStream, ToSocketAddrs};
}
