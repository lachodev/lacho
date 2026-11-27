//! Polls guest futures. An idle guest is a pending task, not an OS thread.
//!
//! Wasmtime stores are not `Send`, so each future stays on the lane that
//! created it. A lane is one thread with a local set. It parks when every
//! guest on it is waiting.

use std::sync::OnceLock;

use anyhow::{anyhow, Result};
use tokio::sync::mpsc;

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Exec {
    lanes: Vec<mpsc::UnboundedSender<Job>>,
}

pub(crate) fn spawn(app_id: &str, job: Job) -> Result<()> {
    let exec = exec();
    let i = lane(app_id, exec.lanes.len());
    exec.lanes[i]
        .send(job)
        .map_err(|_| anyhow!("wasm executor stopped"))
}

fn exec() -> &'static Exec {
    static EXEC: OnceLock<Exec> = OnceLock::new();
    EXEC.get_or_init(|| {
        let n = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(2, 8);
        let mut lanes = Vec::with_capacity(n);
        for i in 0..n {
            let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
            std::thread::Builder::new()
                .name(format!("lacho-wasm-{i}"))
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("wasm executor");
                    let local = tokio::task::LocalSet::new();
                    rt.block_on(local.run_until(async move {
                        while let Some(job) = rx.recv().await {
                            job();
                        }
                    }));
                })
                .expect("spawn wasm executor");
            lanes.push(tx);
        }
        Exec { lanes }
    })
}

fn lane(app_id: &str, n: usize) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in app_id.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    (h as usize) % n
}
