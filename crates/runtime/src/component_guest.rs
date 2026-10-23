//! WASI 0.3 command components. A guest is a component whose `run` is the
//! program. The host imports are `lacho:platform/host@0.1.0`.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime::{Engine, Store};
use wasmtime_wasi::p3::bindings::Command;
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::guest::{self, LogCapture};
use crate::memory_budget::AppMemoryBudget;
use crate::WasmtimeResult;

wasmtime::component::bindgen!({
    inline: r#"
        package lacho:platform@0.1.0;

        interface host {
            wait: func() -> s32;
            try-accept: func() -> tuple<s32, s32, list<u8>>;
            respond: func(id: s32, bytes: list<u8>) -> s32;
            dial: func() -> s32;
            exchange: func(id: s32, class: s32, bytes: list<u8>) -> tuple<s32, list<u8>>;
            wait-dial: func(id: s32) -> s32;
            sqlite-exec: func(sql: list<u8>, params: list<u8>) -> tuple<s32, s32, list<u8>>;
            io-poll: func(id: s32) -> tuple<s32, list<u8>>;
            file-io: func(op: s32, path: list<u8>, offset: s64, input: list<u8>, read-len: s32) -> tuple<s32, s32, list<u8>>;
            timer: func(ms: s64) -> tuple<s32, s32>;
        }

        world app {
            import host;
        }
    "#,
});

pub(crate) fn is_component(wasm: &[u8]) -> bool {
    wasm.len() >= 8 && wasm[..4] == *b"\0asm" && wasm[4..8] == [0x0d, 0x00, 0x01, 0x00]
}

pub(crate) fn compile(engine: &Engine, wasm: &[u8]) -> Result<Component> {
    let component = Component::from_binary(engine, wasm)
        .wt()
        .context("compile guest component")?;
    let mut linker = Linker::new(engine);
    link(&mut linker)?;
    linker
        .instantiate_pre(&component)
        .wt()
        .context("guest imports something Lacho does not provide")?;
    Ok(component)
}

fn link(linker: &mut Linker<CommandState>) -> Result<()> {
    wasmtime_wasi::p3::add_to_linker(linker)
        .wt()
        .context("link WASI 0.3")?;
    lacho::platform::host::add_to_linker::<_, HasSelf<_>>(linker, |state| state)
        .wt()
        .context("link lacho host")?;
    Ok(())
}

struct CommandState {
    ctx: WasiCtx,
    table: ResourceTable,
    memory_budget: AppMemoryBudget,
    hub: Arc<crate::sock::SockHub>,
    logs: LogCapture,
    app_id: String,
    durable_dir: PathBuf,
}

impl WasiView for CommandState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.ctx,
            table: &mut self.table,
        }
    }
}

impl lacho::platform::host::Host for CommandState {
    fn wait(&mut self) -> i32 {
        self.hub.set_memory(self.memory_budget.owned() as u64);
        let open = self.hub.wait();
        self.logs.flush(&self.durable_dir, &self.app_id);
        if open { 0 } else { 1 }
    }

    fn try_accept(&mut self) -> (i32, i32, Vec<u8>) {
        match self.hub.take(16 * 1024 * 1024) {
            crate::sock::Take::Empty => (0, 0, Vec::new()),
            crate::sock::Take::Closed => (-1, 0, Vec::new()),
            crate::sock::Take::Need(_) => (-1, 0, Vec::new()),
            crate::sock::Take::Ready { id, bytes } => (bytes.len() as i32, id as i32, bytes),
        }
    }

    fn respond(&mut self, id: i32, bytes: Vec<u8>) -> i32 {
        self.hub.respond(id as u32, bytes);
        self.logs.flush(&self.durable_dir, &self.app_id);
        0
    }

    fn dial(&mut self) -> i32 {
        match self.hub.dial() {
            Ok(id) => id as i32,
            Err(_) => -1,
        }
    }

    fn exchange(&mut self, id: i32, class: i32, bytes: Vec<u8>) -> (i32, Vec<u8>) {
        match self.hub.exchange(id as u32, class, &bytes) {
            crate::sock::IoReply::Ready(reply) => (0, reply),
            crate::sock::IoReply::Pending => (3, Vec::new()),
            crate::sock::IoReply::Failed => (-1, Vec::new()),
        }
    }

    fn wait_dial(&mut self, id: i32) -> i32 {
        if self.hub.wait_dial(id as u32) { 0 } else { 1 }
    }

    fn sqlite_exec(&mut self, sql: Vec<u8>, params: Vec<u8>) -> (i32, i32, Vec<u8>) {
        match self.hub.sqlite_start(&sql, &params) {
            Ok(id) => (3, id as i32, Vec::new()),
            Err(()) => (-1, 0, Vec::new()),
        }
    }

    fn io_poll(&mut self, id: i32) -> (i32, Vec<u8>) {
        match self.hub.poll_job(id as u32, None) {
            crate::sock::PollJob::Pending => (3, Vec::new()),
            crate::sock::PollJob::Failed => (-1, Vec::new()),
            crate::sock::PollJob::Need(_) => (2, Vec::new()),
            crate::sock::PollJob::Ready(bytes) => (0, bytes),
        }
    }

    fn file_io(
        &mut self,
        op: i32,
        path: Vec<u8>,
        offset: i64,
        input: Vec<u8>,
        read_len: i32,
    ) -> (i32, i32, Vec<u8>) {
        match self.hub.file_start(op, &path, offset, &input, read_len.max(0) as usize) {
            Ok(id) => (3, id as i32, Vec::new()),
            Err(()) => (-1, 0, Vec::new()),
        }
    }

    fn timer(&mut self, ms: i64) -> (i32, i32) {
        match self.hub.timer_start(ms.max(0) as u64) {
            Ok(id) => (3, id as i32),
            Err(()) => (-1, 0),
        }
    }
}

pub(crate) fn run(
    component: Component,
    budget: AppMemoryBudget,
    durable: PathBuf,
    app: String,
    hub: Arc<crate::sock::SockHub>,
    logs: LogCapture,
) -> Result<()> {
    let files = durable.join("files");
    std::fs::create_dir_all(&files).with_context(|| format!("create {}", files.display()))?;
    let mut builder = WasiCtxBuilder::new();
    builder.stdout(logs.clone()).stderr(logs.clone());
    builder
        .preopened_dir(&files, ".", wasmtime_wasi::FsPerms::ReadWrite)
        .wt()
        .with_context(|| format!("preopen {} as .", files.display()))?;
    builder
        .preopened_dir(&files, "/data", wasmtime_wasi::FsPerms::ReadWrite)
        .wt()
        .with_context(|| format!("preopen {} as /data", files.display()))?;
    let engine = component.engine().clone();
    let wake = hub.clone();
    let mut linker = Linker::new(&engine);
    link(&mut linker)?;
    let mut store = Store::new(
        &engine,
        CommandState {
            ctx: builder.build(),
            table: ResourceTable::new(),
            memory_budget: budget,
            hub,
            logs,
            app_id: app,
            durable_dir: durable,
        },
    );
    store.limiter(|s| &mut s.memory_budget);
    store.set_fuel(guest::CALL_FUEL).wt()?;
    store.epoch_deadline_trap();
    store.set_epoch_deadline(u64::MAX / 4);
    // Drive the component without entering a Tokio runtime. The sqlite addon
    // blocks on Wasmtime's own runtime, and a current Tokio handle makes that
    // nested `block_on` panic. WASI filesystem work uses wasmtime's own
    // blocking pool, started only for the spawn.
    block_on(wake, async move {
        let command = Command::instantiate_async(&mut store, &component, &linker)
            .await
            .wt()
            .context("instantiate guest")?;
        let result = store
            .run_concurrent(async move |store| command.wasi_cli_run().call_run(store).await)
            .await
            .wt()
            .context("guest run")?
            .wt()
            .context("guest run")?;
        match result {
            Ok(()) => Ok(()),
            Err(()) => Ok(()),
        }
    })
}

fn block_on<F: std::future::Future>(hub: Arc<crate::sock::SockHub>, future: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake};

    struct ThreadWaker {
        thread: std::thread::Thread,
        hub: Arc<crate::sock::SockHub>,
    }
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.hub.poke();
            self.thread.unpark();
        }
    }

    let mut future = std::pin::pin!(future);
    let waker = std::task::Waker::from(Arc::new(ThreadWaker {
        thread: std::thread::current(),
        hub,
    }));
    let mut cx = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}
