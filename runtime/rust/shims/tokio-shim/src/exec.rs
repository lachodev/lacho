//! One queue for every task the program spawned, and one thread at a time
//! running them: the driver, normally the thread in `block_on` (the main
//! thread).
//!
//! A task that waits for the host inside a synchronous call (a blocking
//! socket, SQLite or file call) keeps its thread: the frame that waits is on
//! that thread's stack. The driver's part then goes to another thread, so the
//! other tasks run on stacks of their own and none of them has to finish
//! before the waiting call can return. (Polling them on top of the waiting
//! frame, as this did before, held a reply that had arrived until every task
//! started after it was done.)
//!
//! Task code runs on one thread at a time (the baton), as on the one thread
//! there was before. The main thread stays the one that hears from the host
//! and the only one that polls the program's main future.

use std::cell::Cell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use crate::park;

type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Helper threads one program may have. Past it, a helper that waits keeps
/// the driver's part and the other tasks wait for it.
const MAX_HELPERS: usize = 32;
/// An idle helper ends after this long: an idle program has only the threads
/// it started itself.
const HELPER_IDLE: Duration = Duration::from_secs(1);
const HELPER_STACK: usize = 1 << 20;

/// The thread that polls the tasks in the queue.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Driver {
    Main,
    Helper(usize),
    /// The driver waits inside a task and the main thread does too: the next
    /// task that is ready gets a helper.
    None,
}

struct Sched {
    tasks: Vec<Option<Task>>,
    ready: VecDeque<usize>,
    /// Tasks a thread is polling now. One woken meanwhile is polled after.
    polling: Vec<usize>,
    /// The program's main future. It need not be `Send`: the main thread
    /// alone polls it.
    main_task: Option<usize>,
    driver: Driver,
    /// The main thread is inside a task's synchronous wait this deep.
    main_waits: u32,
    /// Helper threads alive, the number the next one gets, and the idle ones.
    helpers: usize,
    next_helper: usize,
    idle: Vec<usize>,
    /// The baton: held by the thread that runs task code, taken in order.
    baton_held: bool,
    baton_next: u64,
    baton_serving: u64,
    baton_waiters: u32,
}

static SCHED: Mutex<Sched> = Mutex::new(Sched {
    tasks: Vec::new(),
    ready: VecDeque::new(),
    polling: Vec::new(),
    main_task: None,
    driver: Driver::Main,
    main_waits: 0,
    helpers: 0,
    next_helper: 0,
    idle: Vec::new(),
    baton_held: false,
    baton_next: 0,
    baton_serving: 0,
    baton_waiters: 0,
});
/// The driver changed: helpers look whether it is them.
static CHANGED: Condvar = Condvar::new();
/// The baton was given back.
static BATON: Condvar = Condvar::new();
/// The runtime a helper enters, so tasks find it there as on the main thread.
static HANDLE: OnceLock<tokio_real::runtime::Handle> = OnceLock::new();

thread_local! {
    /// This thread runs the program's executor (`block_on`).
    static ON_MAIN: Cell<bool> = const { Cell::new(false) };
    /// This thread is a helper, and which.
    static HELPER: Cell<Option<usize>> = const { Cell::new(None) };
    /// This thread holds the baton.
    static HOLDS: Cell<bool> = const { Cell::new(false) };
}

fn sched() -> MutexGuard<'static, Sched> {
    SCHED.lock().unwrap_or_else(|e| e.into_inner())
}

fn on_main() -> bool {
    ON_MAIN.with(|m| m.get())
}

fn take_baton() {
    let mut s = sched();
    let ticket = s.baton_next;
    s.baton_next += 1;
    while s.baton_held || s.baton_serving != ticket {
        s.baton_waiters += 1;
        s = BATON.wait(s).unwrap_or_else(|e| e.into_inner());
        s.baton_waiters -= 1;
    }
    s.baton_held = true;
    drop(s);
    HOLDS.with(|h| h.set(true));
}

fn give_baton() {
    let wake = {
        let mut s = sched();
        s.baton_held = false;
        s.baton_serving += 1;
        s.baton_waiters > 0
    };
    HOLDS.with(|h| h.set(false));
    if wake {
        BATON.notify_all();
    }
}

struct TaskWaker(usize);

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        announce(|s| {
            if !s.ready.contains(&self.0) {
                s.ready.push_back(self.0);
            }
            s.main_task == Some(self.0)
        });
    }
}

fn waker(id: usize) -> Waker {
    Waker::from(Arc::new(TaskWaker(id)))
}

/// Put a task in the queue with `add` (it says whether the task is the main
/// future) and see that a thread will poll it.
fn announce(add: impl FnOnce(&mut Sched) -> bool) {
    let (start, helpers, poke) = {
        let mut s = sched();
        let main_only = add(&mut s);
        let start = appoint(&mut s);
        let for_main = main_only || s.driver == Driver::Main;
        (start, s.helpers > 0, for_main && !on_main())
    };
    start_helper(start);
    if helpers {
        CHANGED.notify_all();
    }
    if poke {
        // The main thread may be asleep in the host.
        lacho_platform_host::notify_main();
    }
}

/// With no driver and a task that is ready, make a thread the driver: an
/// idle helper, or a new one, which the caller starts.
fn appoint(s: &mut Sched) -> Option<usize> {
    if s.driver != Driver::None {
        return None;
    }
    if !s.ready.iter().any(|id| s.main_task != Some(*id) && !s.polling.contains(id)) {
        return None;
    }
    if let Some(h) = s.idle.pop() {
        s.driver = Driver::Helper(h);
        return None;
    }
    if s.helpers >= MAX_HELPERS {
        return None;
    }
    let h = s.next_helper;
    s.next_helper += 1;
    s.helpers += 1;
    s.driver = Driver::Helper(h);
    Some(h)
}

fn start_helper(h: Option<usize>) {
    let Some(h) = h else { return };
    let started = std::thread::Builder::new()
        .name("lacho-tasks".into())
        .stack_size(HELPER_STACK)
        .spawn(move || helper(h));
    if started.is_err() {
        let mut s = sched();
        s.helpers -= 1;
        if s.driver == Driver::Helper(h) {
            s.driver = Driver::None;
        }
    }
}

/// The driver is about to wait inside a task: it is the driver no more.
fn leave_driving(s: &mut Sched, me: Driver) {
    if s.driver == me {
        s.driver = if s.main_waits == 0 && me != Driver::Main { Driver::Main } else { Driver::None };
    }
}

/// The next task this thread may poll: the main future on the main thread,
/// any other on the driver.
fn next_task(s: &mut Sched, on_main: bool, driver: bool) -> Option<usize> {
    let mut i = 0;
    while i < s.ready.len() {
        let id = s.ready[i];
        if s.polling.contains(&id) {
            i += 1;
            continue;
        }
        if !s.tasks.get(id).is_some_and(Option::is_some) {
            // It finished.
            s.ready.remove(i);
            continue;
        }
        let main_only = s.main_task == Some(id);
        if (main_only && !on_main) || (!main_only && !driver) {
            i += 1;
            continue;
        }
        s.ready.remove(i);
        return Some(id);
    }
    None
}

/// Poll task `id`. The caller holds the baton.
fn poll_task(id: usize) {
    let task = {
        let mut s = sched();
        let task = s.tasks.get_mut(id).and_then(Option::take);
        if task.is_some() {
            s.polling.push(id);
        }
        task
    };
    let Some(mut task) = task else { return };
    let waker = waker(id);
    let mut cx = Context::from_waker(&waker);
    let pending = matches!(task.as_mut().poll(&mut cx), Poll::Pending);
    let mut s = sched();
    s.polling.retain(|p| *p != id);
    if pending {
        s.tasks[id] = Some(task);
    } else {
        // Dropped outside the lock: what it owns may wake or spawn.
        drop(s);
        drop(task);
    }
}

/// The main thread polls what it may until nothing is ready: every task when
/// it is the driver, else the main future.
fn drive() {
    loop {
        let id = {
            let mut s = sched();
            if s.driver == Driver::None && s.main_waits == 0 {
                s.driver = Driver::Main;
            }
            let driver = s.driver == Driver::Main;
            next_task(&mut s, true, driver)
        };
        let Some(id) = id else { return };
        take_baton();
        poll_task(id);
        give_baton();
    }
}

/// A helper thread: it drives while it is the driver, which it becomes when
/// the driver before it waits inside a task.
fn helper(me: usize) {
    HELPER.with(|h| h.set(Some(me)));
    let _enter = HANDLE.get().map(|handle| handle.enter());
    loop {
        {
            let mut s = sched();
            while s.driver != Driver::Helper(me) {
                let (guard, timeout) =
                    CHANGED.wait_timeout(s, HELPER_IDLE).unwrap_or_else(|e| e.into_inner());
                s = guard;
                if timeout.timed_out() && s.driver != Driver::Helper(me) {
                    s.idle.retain(|h| *h != me);
                    s.helpers -= 1;
                    return;
                }
            }
        }
        loop {
            let id = {
                let mut s = sched();
                if s.driver != Driver::Helper(me) {
                    // It waited inside a task, and another thread drives now.
                    s.idle.push(me);
                    break;
                }
                match next_task(&mut s, false, true) {
                    Some(id) => id,
                    None => {
                        // Nothing to run: the main thread drives when it is free.
                        s.driver = if s.main_waits == 0 { Driver::Main } else { Driver::None };
                        let poke = s.driver == Driver::Main && !s.ready.is_empty();
                        s.idle.push(me);
                        drop(s);
                        if poke {
                            lacho_platform_host::notify_main();
                        }
                        break;
                    }
                }
            };
            take_baton();
            poll_task(id);
            give_baton();
        }
    }
}

/// The main thread waits for the host inside a task's synchronous call.
/// It lets go of the tasks (a helper runs them) and of the baton. It stays
/// the thread that hears from the host: it wakes what the host has news
/// for, and polls the main future, which no other thread may. Returns after
/// one wait; the caller asks the host again.
fn main_wait(still_waiting: impl Fn() -> bool) {
    let held = HOLDS.with(|h| h.get());
    let (start, helpers) = {
        let mut s = sched();
        s.main_waits += 1;
        leave_driving(&mut s, Driver::Main);
        (appoint(&mut s), s.helpers > 0)
    };
    start_helper(start);
    if helpers {
        CHANGED.notify_all();
    }
    if held {
        give_baton();
    }
    if still_waiting() {
        park::park();
    }
    // The main future, when the host had something for it (a new request).
    loop {
        let id = next_task(&mut sched(), true, false);
        let Some(id) = id else { break };
        take_baton();
        poll_task(id);
        give_baton();
    }
    if held {
        take_baton();
    }
    let mut s = sched();
    s.main_waits -= 1;
    if s.main_waits == 0 && s.driver == Driver::None {
        s.driver = Driver::Main;
    }
}

/// A thread other than the main one blocks in the host (`block`). One that
/// was running a task lets the others run meanwhile.
fn off_main_wait(block: impl FnOnce()) {
    if !HOLDS.with(|h| h.get()) {
        // A thread of the program's own: it runs no task of the queue.
        return block();
    }
    let me = HELPER.with(|h| h.get()).map(Driver::Helper);
    if let Some(me) = me {
        let (start, helpers, poke) = {
            let mut s = sched();
            leave_driving(&mut s, me);
            (appoint(&mut s), s.helpers > 0, s.driver == Driver::Main && !s.ready.is_empty())
        };
        start_helper(start);
        if helpers {
            CHANGED.notify_all();
        }
        if poke {
            lacho_platform_host::notify_main();
        }
    }
    give_baton();
    block();
    take_baton();
    if let Some(me) = me {
        // It drives again when no thread took over.
        let mut s = sched();
        if s.driver == Driver::None {
            s.driver = me;
        }
    }
}

fn add_task(fut: Task, main: bool) {
    announce(|s| {
        let id = s.tasks.len();
        s.tasks.push(Some(fut));
        if main {
            s.main_task = Some(id);
        }
        s.ready.push_back(id);
        main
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
    add_task(
        Box::pin(async move {
            let value = fut.await;
            let mut guard = mine.lock().expect("join");
            guard.value = Some(value);
            if let Some(waker) = guard.waker.take() {
                waker.wake();
            }
        }),
        false,
    );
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

impl<T> std::fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinHandle")
            .field("finished", &self.is_finished())
            .finish()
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

/// Run blocking work on a thread of Tokio's blocking pool. The handle is
/// this executor's, as `spawn`'s is.
pub fn spawn_blocking<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    spawn(async move {
        tokio_real::task::spawn_blocking(f)
            .await
            .expect("blocking task")
    })
}

/// `tokio::runtime::Handle`. Tasks spawned through it run on this executor:
/// Tokio's own scheduler is never turned here, so a task given to Tokio's
/// handle would not run.
#[derive(Clone, Debug)]
pub struct Handle {
    inner: tokio_real::runtime::Handle,
}

impl Handle {
    pub fn current() -> Handle {
        Handle {
            inner: tokio_real::runtime::Handle::current(),
        }
    }

    pub fn try_current() -> Result<Handle, tokio_real::runtime::TryCurrentError> {
        tokio_real::runtime::Handle::try_current().map(|inner| Handle { inner })
    }

    pub fn enter(&self) -> tokio_real::runtime::EnterGuard<'_> {
        self.inner.enter()
    }

    pub fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        spawn(fut)
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let _enter = self.inner.enter();
        spawn_blocking(f)
    }

    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        let _enter = self.inner.enter();
        block_on_here(fut)
    }

    pub fn runtime_flavor(&self) -> tokio_real::runtime::RuntimeFlavor {
        tokio_real::runtime::RuntimeFlavor::MultiThread
    }
}

pub struct JoinError;

impl JoinError {
    /// Tasks are not cancelled here, and a panic ends the program.
    pub fn is_cancelled(&self) -> bool {
        false
    }

    pub fn is_panic(&self) -> bool {
        false
    }

    /// Never called: `is_panic` is false. Tokio's signature, for code that
    /// resumes a task's panic.
    pub fn into_panic(self) -> Box<dyn std::any::Any + Send + 'static> {
        Box::new("task failed")
    }

    pub fn try_into_panic(self) -> Result<Box<dyn std::any::Any + Send + 'static>, JoinError> {
        Err(self)
    }

}

impl From<JoinError> for std::io::Error {
    fn from(_: JoinError) -> std::io::Error {
        std::io::Error::other("task failed")
    }
}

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
    handle: Handle,
}

impl Runtime {
    pub(crate) fn from_inner(inner: tokio_real::runtime::Runtime) -> Self {
        let handle = Handle {
            inner: inner.handle().clone(),
        };
        Self { inner, handle }
    }

    /// Tokio's `Runtime::new`: the multi-thread runtime with everything on,
    /// which is this one executor here.
    pub fn new() -> std::io::Result<Self> {
        crate::builder::Builder::new_multi_thread().enable_all().build()
    }

    /// Nothing is left to wait for once `block_on` returned: tasks run on
    /// this executor only while something polls them.
    pub fn shutdown_timeout(self, _timeout: std::time::Duration) {}

    pub fn shutdown_background(self) {}

    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    pub fn enter(&self) -> tokio_real::runtime::EnterGuard<'_> {
        self.inner.enter()
    }

    pub fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        spawn(fut)
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.handle.spawn_blocking(f)
    }

    /// Tokio's signature: the future need not be `Send` or `'static`.
    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        let _enter = self.inner.enter();
        let _ = HANDLE.set(self.inner.handle().clone());
        if MAIN_RUNNING.swap(true, Ordering::SeqCst) {
            // A second `block_on` (inside a task, or on another thread): the
            // program's executor is the first one's.
            return block_on_here(fut);
        }
        ON_MAIN.with(|m| m.set(true));
        let out = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&out);
        MAIN_DONE.store(false, Ordering::SeqCst);
        let main: Pin<Box<dyn Future<Output = ()> + '_>> = Box::pin(async move {
            let value = fut.await;
            *slot.lock().expect("main") = Some(value);
            MAIN_DONE.store(true, Ordering::SeqCst);
        });
        // SAFETY: only this thread polls the main future (`next_task`), so
        // it never changes thread. It outlives nothing it borrows: this call
        // returns only after the task finished and was dropped, and after an
        // idle pause the host resumes below this frame (`resume_sp`), so the
        // borrowed frames stay.
        let main: Task = unsafe { std::mem::transmute(main) };
        add_task(main, true);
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

struct Signal {
    woken: Mutex<bool>,
    changed: Condvar,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        *self.woken.lock().expect("signal") = true;
        self.changed.notify_all();
        if !on_main() {
            // The main thread may be the one waiting for it, in the host.
            lacho_platform_host::notify_main();
        }
    }
}

/// Run `fut` to its end on this thread, beside the program's executor.
fn block_on_here<F: Future>(fut: F) -> F::Output {
    let signal = Arc::new(Signal {
        woken: Mutex::new(false),
        changed: Condvar::new(),
    });
    let waker = Waker::from(Arc::clone(&signal));
    let mut cx = Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    loop {
        if let Poll::Ready(value) = fut.as_mut().poll(&mut cx) {
            return value;
        }
        if on_main() {
            while !std::mem::take(&mut *signal.woken.lock().expect("signal")) {
                main_wait(|| !*signal.woken.lock().expect("signal"));
            }
        } else {
            off_main_wait(|| {
                let mut woken = signal.woken.lock().expect("signal");
                while !*woken {
                    woken = signal.changed.wait(woken).expect("signal");
                }
                *woken = false;
            });
        }
    }
}

/// Entered by the host after a pause (idle image or not). Continues
/// `block_on`'s loop: every task is in the queue, nothing lived on the stack.
/// When the program's main future finishes, the process exits like `main`
/// returning.
#[no_mangle]
pub extern "C" fn lacho_resume() {
    ON_MAIN.with(|m| m.set(true));
    HOLDS.with(|h| h.set(false));
    loop {
        drive();
        let done = !MAIN_RUNNING.load(Ordering::SeqCst) || MAIN_DONE.load(Ordering::SeqCst);
        if done {
            std::process::exit(0);
        }
        park::park_top();
    }
}

/// Inside a task, wait until the host has a request or a finished job.
#[no_mangle]
pub extern "C" fn lacho_drive() {
    if on_main() {
        main_wait(|| true);
    }
}

/// A synchronous socket call waits for the host's reply on connection `id`
/// (the `socket2` shim). The caller asked the host just before and asks
/// again after. Not 0: the program is stopping.
#[no_mangle]
pub extern "C" fn lacho_wait_reply(id: i32) -> i32 {
    if on_main() {
        // What arrived since the caller asked makes the host's wait return
        // at once: only this thread takes the host's news.
        main_wait(|| true);
        return 0;
    }
    let mut rc = 0;
    off_main_wait(|| rc = lacho_platform_host::wait_dial(id));
    rc
}

/// A synchronous call waits for host job `id` (SQLite, a file). The caller
/// asks for the job's result after.
#[no_mangle]
pub extern "C" fn lacho_wait_job(id: i32) {
    if on_main() {
        main_wait(|| lacho_platform_host::job_running(id));
    } else {
        off_main_wait(|| lacho_platform_host::job_wait(id));
    }
}
