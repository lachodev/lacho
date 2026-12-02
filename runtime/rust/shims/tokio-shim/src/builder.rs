//! `#[tokio::main]` builds a multi-thread runtime. Here one thread at a time
//! runs the tasks (`exec`); the builder still accepts that call and parks it
//! on the host.

use std::io;

use crate::park;

pub struct Builder {
    inner: tokio_real::runtime::Builder,
}

impl Builder {
    pub fn new_current_thread() -> Self {
        let mut inner = tokio_real::runtime::Builder::new_current_thread();
        inner.on_thread_park(park::park);
        Self { inner }
    }

    pub fn new_multi_thread() -> Self {
        Self::new_current_thread()
    }

    pub fn enable_all(&mut self) -> &mut Self {
        self.inner.enable_all();
        self
    }

    pub fn enable_time(&mut self) -> &mut Self {
        #[cfg(feature = "time")]
        self.inner.enable_time();
        self
    }

    pub fn enable_io(&mut self) -> &mut Self {
        self
    }

    pub fn worker_threads(&mut self, _n: usize) -> &mut Self {
        self
    }

    pub fn max_blocking_threads(&mut self, _n: usize) -> &mut Self {
        self
    }

    pub fn thread_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.inner.thread_name(name);
        self
    }

    pub fn thread_stack_size(&mut self, _n: usize) -> &mut Self {
        self
    }

    pub fn build(&mut self) -> io::Result<crate::exec::Runtime> {
        #[cfg(feature = "time")]
        self.inner.enable_time();
        self.inner.build().map(crate::exec::Runtime::from_inner)
    }
}
