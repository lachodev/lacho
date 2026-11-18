//! One queue for every task the program spawned. A synchronous host wait
//! polls the other tasks before it blocks, so a request can run while another
//! waits on sqlite or a file.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use crate::park;

struct Exec {
    tasks: Vec<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>,
    ready: VecDeque<usize>,
    stack: Vec<usize>,
}

thread_local! {
    static EXEC: RefCell<Exec> = RefCell::new(Exec {
        tasks: Vec::new(),
        ready: VecDeque::new(),
        stack: Vec::new(),
    });
    /// This thread runs the program's executor (`block_on`).
    static ON_MAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tasks woken, and tasks spawned, from another guest thread. The main thread
/// takes them before it polls.
static REMOTE_READY: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static REMOTE_SPAWN: Mutex<Vec<Pin<Box<dyn Future<Output = ()> + Send>>>> = Mutex::new(Vec::new());

fn on_main() -> bool {
    ON_MAIN.with(|m| m.get())
}

struct TaskWaker(usize);

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        if !on_main() {
            REMOTE_READY.lock().expect("remote wakes").push(self.0);
            lacho_platform_host::notify_main();
            return;
        }
        EXEC.with(|exec| {
            let mut exec = exec.borrow_mut();
            if !exec.ready.contains(&self.0) {
                exec.ready.push_back(self.0);
            }
        });
    }
}

/// Move what other threads queued into this (the main) thread's executor.
fn take_remote() {
    let woken = std::mem::take(&mut *REMOTE_READY.lock().expect("remote wakes"));
    let spawned = std::mem::take(&mut *REMOTE_SPAWN.lock().expect("remote spawns"));
    if woken.is_empty() && spawned.is_empty() {
        return;
    }
    EXEC.with(|exec| {
        let mut exec = exec.borrow_mut();
        for id in woken {
            if !exec.ready.contains(&id) {
                exec.ready.push_back(id);
            }
        }
        for fut in spawned {
            let id = exec.tasks.len();
            exec.tasks.push(Some(fut));
            exec.ready.push_back(id);
        }
    });
}

fn waker(id: usize) -> Waker {
    Waker::from(Arc::new(TaskWaker(id)))
}

fn spawn_box(fut: Pin<Box<dyn Future<Output = ()> + Send>>) {
    if !on_main() {
        REMOTE_SPAWN.lock().expect("remote spawns").push(fut);
        lacho_platform_host::notify_main();
        return;
    }
    EXEC.with(|exec| {
        let mut exec = exec.borrow_mut();
        let id = exec.tasks.len();
        exec.tasks.push(Some(fut));
        exec.ready.push_back(id);
    });
}

pub fn spawn<F>(fut: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let slot = Arc::new(Mutex::new(Slot {
        value: None,
        waker: None,
    }));
    let mine = Arc::clone(&slot);
    spawn_box(Box::pin(async move {
        let value = fut.await;
        let mut guard = mine.lock().expect("join");
        guard.value = Some(value);
        if let Some(waker) = guard.waker.take() {
            waker.wake();
        }
    }));
    JoinHandle { slot }
}

struct Slot<T> {
    value: Option<T>,
    waker: Option<Waker>,
}

pub struct JoinHandle<T> {
    slot: Arc<Mutex<Slot<T>>>,
}

impl<T> JoinHandle<T> {
    pub fn abort(&self) {}

    pub fn is_finished(&self) -> bool {
        self.slot.lock().expect("join").value.is_some()
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = Result<T, JoinError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut guard = self.slot.lock().expect("join");
        if let Some(value) = guard.value.take() {
            Poll::Ready(Ok(value))
        } else {
            guard.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

pub struct JoinError;

impl std::fmt::Display for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("task failed")
    }
}

impl std::fmt::Debug for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JoinError")
    }
}

impl std::error::Error for JoinError {}

pub struct Runtime {
    inner: tokio_real::runtime::Runtime,
}

impl Runtime {
    pub(crate) fn new(inner: tokio_real::runtime::Runtime) -> Self {
        Self { inner }
    }

    /// Tokio's signature: the future need not be `Send` or `'static`.
    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        let _enter = self.inner.enter();
        ON_MAIN.with(|m| m.set(true));
        let out = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&out);
        MAIN_DONE.store(false, Ordering::SeqCst);
        MAIN_RUNNING.store(true, Ordering::SeqCst);
        let main: Pin<Box<dyn Future<Output = ()> + '_>> = Box::pin(async move {
            let value = fut.await;
            *slot.lock().expect("main") = Some(value);
            MAIN_DONE.store(true, Ordering::SeqCst);
        });
        // SAFETY: the queue is thread-local, so the task never changes thread.
        // It outlives nothing it borrows: this call returns only after the
        // task finished and was dropped, and after an idle pause the host
        // resumes below this frame (`resume_sp`), so the borrowed frames stay.
        let main: Pin<Box<dyn Future<Output = ()> + Send + 'static>> =
            unsafe { std::mem::transmute(main) };
        spawn_box(main);
        loop {
            drive();
            if let Some(value) = out.lock().expect("main").take() {
                MAIN_RUNNING.store(false, Ordering::SeqCst);
                return value;
            }
            park::park_top();
        }
    }
}

/// A `block_on` is running the program's main future.
static MAIN_RUNNING: AtomicBool = AtomicBool::new(false);
/// That future finished.
static MAIN_DONE: AtomicBool = AtomicBool::new(false);

/// Entered by the host after a pause (idle image or not). Continues
/// `block_on`'s loop: every task is in the queue, nothing lived on the stack.
/// When the program's main future finishes, the process exits like `main`
/// returning.
#[no_mangle]
pub extern "C" fn lacho_resume() {
    ON_MAIN.with(|m| m.set(true));
    loop {
        drive();
        let done = !MAIN_RUNNING.load(Ordering::SeqCst) || MAIN_DONE.load(Ordering::SeqCst);
        if done {
            std::process::exit(0);
        }
        park::park_top();
    }
}

fn drive() {
    take_remote();
    loop {
        let id = EXEC.with(|exec| {
            let mut exec = exec.borrow_mut();
            let mut deferred = Vec::new();
            let found = loop {
                let Some(id) = exec.ready.pop_front() else {
                    break None;
                };
                if exec.stack.contains(&id) {
                    deferred.push(id);
                    continue;
                }
                if exec.tasks.get(id).and_then(|task| task.as_ref()).is_some() {
                    break Some(id);
                }
            };
            for id in deferred {
                if !exec.ready.contains(&id) {
                    exec.ready.push_back(id);
                }
            }
            found
        });
        let Some(id) = id else {
            return;
        };
        poll_task(id);
    }
}

fn poll_task(id: usize) {
    let task = EXEC.with(|exec| {
        let mut exec = exec.borrow_mut();
        exec.stack.push(id);
        exec.tasks.get_mut(id).and_then(|task| task.take())
    });
    let Some(mut task) = task else {
        EXEC.with(|exec| {
            exec.borrow_mut().stack.pop();
        });
        return;
    };
    let waker = waker(id);
    let mut cx = Context::from_waker(&waker);
    let pending = matches!(task.as_mut().poll(&mut cx), Poll::Pending);
    EXEC.with(|exec| {
        let mut exec = exec.borrow_mut();
        exec.stack.pop();
        if pending {
            exec.tasks[id] = Some(task);
        }
    });
}

/// Polls every other task, then waits until the host has a request or a finished job.
#[no_mangle]
pub extern "C" fn lacho_drive() {
    drive();
    park::park();
    drive();
}

/// A synchronous call waits for host job `id`. The main thread runs its other
/// tasks meanwhile; another guest thread (std::thread) just blocks on the job.
#[no_mangle]
pub extern "C" fn lacho_wait_job(id: i32) {
    if !on_main() {
        lacho_platform_host::job_wait(id);
        return;
    }
    drive();
    // A task that ran just now may have waited too and taken the host's one
    // "something finished" wake. Park only while this job is still running.
    if !lacho_platform_host::job_running(id) {
        return;
    }
    park::park();
    drive();
}
