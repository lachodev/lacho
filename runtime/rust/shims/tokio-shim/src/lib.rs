//! Tokio, as a normal program calls it, on wasm32-wasip1.
//!
//! `TcpListener::bind` and `axum::serve` stay the program's own code. The
//! listener does not open a port: the host already accepted the connection
//! and hands it over when the program accepts. An outbound stream's address
//! is irrelevant; the bytes say whether the host should answer with Postgres,
//! Valkey, or fetch.

#[path = "classify.rs"]
mod classify;

mod host;
mod park;

#[cfg(feature = "net")]
mod tcp;

#[cfg(feature = "rt")]
mod builder;

pub use tokio_real::io;

#[cfg(feature = "macros")]
pub use tokio_real::{pin, select};

#[cfg(feature = "macros")]
#[doc(hidden)]
pub mod macros {
    pub use tokio_real::macros::*;
}

#[cfg(feature = "macros")]
pub use tokio_macros::main;
#[cfg(feature = "macros")]
pub use tokio_macros::test;

#[cfg(feature = "rt")]
pub use tokio_real::{spawn, task};

#[cfg(feature = "sync")]
pub use tokio_real::sync;

#[cfg(feature = "time")]
pub use tokio_real::time;

#[cfg(feature = "fs")]
pub mod fs {
    use std::io;
    use std::path::PathBuf;
    use std::task::{Context, Poll};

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

#[cfg(feature = "rt")]
pub mod runtime {
    pub use tokio_real::runtime::{Handle, Runtime};

    pub use crate::builder::Builder;
}

#[cfg(feature = "net")]
pub mod net {
    pub use crate::tcp::{TcpListener, TcpSocket, TcpStream};
}
