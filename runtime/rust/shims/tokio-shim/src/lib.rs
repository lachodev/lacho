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
pub use tokio_real::{pin, select};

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
pub mod fs {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::task::{Context, Poll};

    use lacho_platform_host::HostBytes;

    pub async fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        let path = path.as_ref().to_string_lossy().into_owned();
        let id = match lacho_platform_host::file_io(1, path.as_bytes(), 0, &[], 8 * 1024 * 1024) {
            Ok((3, id, _)) => id,
            Ok((0, _, bytes)) => return Ok(bytes),
            _ => return Err(io::Error::other("file read failed")),
        };
        std::future::poll_fn(|cx| {
            crate::park::register(cx.waker());
            match lacho_platform_host::io_poll(id) {
                Ok(HostBytes::Ready(bytes)) => Poll::Ready(Ok(bytes)),
                Ok(HostBytes::Pending(_)) => Poll::Pending,
                Err(()) => Poll::Ready(Err(io::Error::other("file read failed"))),
            }
        })
        .await
    }

    pub async fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> io::Result<()> {
        let path = path.as_ref().to_string_lossy().into_owned();
        let contents = contents.as_ref();
        let id = match lacho_platform_host::file_io(2, path.as_bytes(), 0, contents, 0) {
            Ok((3, id, _)) => id,
            Ok((0, _, _)) => return Ok(()),
            _ => return Err(io::Error::other("file write failed")),
        };
        std::future::poll_fn(|cx| {
            crate::park::register(cx.waker());
            match lacho_platform_host::io_poll(id) {
                Ok(HostBytes::Ready(_)) => Poll::Ready(Ok(())),
                Ok(HostBytes::Pending(_)) => Poll::Pending,
                Err(()) => Poll::Ready(Err(io::Error::other("file write failed"))),
            }
        })
        .await
    }

    /// Directory entry. sqlx turns on `tokio-stream/fs`, which names these types.
    #[derive(Debug)]
    pub struct DirEntry {
        path: PathBuf,
    }

    impl DirEntry {
        pub fn path(&self) -> PathBuf {
            self.path.clone()
        }
    }

    #[derive(Debug)]
    pub struct ReadDir;

    impl ReadDir {
        pub fn poll_next_entry(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<io::Result<Option<DirEntry>>> {
            Poll::Ready(Ok(None))
        }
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
