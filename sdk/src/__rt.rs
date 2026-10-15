//! Glue behind [`crate::app!`]. Not a public API.

use std::alloc::{self, Layout};
use std::cell::RefCell;
use std::fmt::Display;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::rc::Rc;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http_body_util::{BodyExt, Full};
use lacho_guest_io::{abi, encode_response, parse_request, ParsedRequest};
use tower_service::Service;

use crate::{host, op};

pub type LocalFut<T> = Pin<Box<dyn Future<Output = T>>>;

/// Serves one request; resolves to an encoded guest-io response.
pub type Handler = Rc<dyn Fn(http::Request<Full<Bytes>>) -> LocalFut<Vec<u8>>>;

pub struct App {
    pub service: fn() -> Handler,
    pub init: fn() -> LocalFut<Result<(), String>>,
    pub command: fn(Vec<String>) -> LocalFut<Result<String, String>>,
}

thread_local! {
    static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) };
}

pub fn handler<S, B>(svc: S) -> Handler
where
    S: Service<http::Request<Full<Bytes>>, Response = http::Response<B>> + Clone + 'static,
    S::Error: Display,
    S::Future: 'static,
    B: http_body::Body<Data = Bytes> + 'static,
    B::Error: Display,
{
    Rc::new(move |req| {
        let mut svc = svc.clone();
        Box::pin(async move {
            if let Err(e) = poll_fn(|cx| svc.poll_ready(cx)).await {
                return text(500, &e.to_string());
            }
            let resp = match svc.call(req).await {
                Ok(r) => r,
                Err(e) => return text(500, &e.to_string()),
            };
            let (parts, body) = resp.into_parts();
            let body = match body.collect().await {
                Ok(c) => c.to_bytes(),
                Err(e) => return text(500, &format!("response body: {e}")),
            };
            let headers: Vec<(String, String)> = parts
                .headers
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
                .collect();
            encode_response(parts.status.as_u16(), &headers, &body, "")
        })
    })
}

pub fn init_fut<F, E>(f: F) -> LocalFut<Result<(), String>>
where
    F: Future<Output = Result<(), E>> + 'static,
    E: Display,
{
    Box::pin(async move { f.await.map_err(|e| e.to_string()) })
}

pub fn command_fut<F, E>(f: F) -> LocalFut<Result<String, String>>
where
    F: Future<Output = Result<String, E>> + 'static,
    E: Display,
{
    Box::pin(async move { f.await.map_err(|e| e.to_string()) })
}

pub async fn no_init() -> Result<(), std::convert::Infallible> {
    Ok(())
}

pub async fn no_command(_args: Vec<String>) -> Result<String, &'static str> {
    Err("this app has no command handler")
}

fn text(status: u16, body: &str) -> Vec<u8> {
    encode_response(
        status,
        &[("content-type".into(), "text/plain; charset=utf-8".into())],
        body.as_bytes(),
        "",
    )
}

fn request(p: ParsedRequest) -> Result<http::Request<Full<Bytes>>, String> {
    let uri = if p.query_raw.is_empty() {
        p.path
    } else {
        format!("{}?{}", p.path, p.query_raw)
    };
    let mut req = http::Request::builder()
        .method(p.method.as_str())
        .uri(uri)
        .body(Full::new(Bytes::from(p.body)))
        .map_err(|e| e.to_string())?;
    let headers = req.headers_mut();
    for (k, v) in p.headers {
        if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(&v)) {
            headers.append(k, v);
        }
    }
    Ok(req)
}

fn app_handler(app: &App) -> Handler {
    if let Some(h) = HANDLER.with(|h| h.borrow().clone()) {
        return h;
    }
    let h = (app.service)();
    HANDLER.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&h)));
    h
}

/// # Safety
/// `ptr..ptr+len` is guest memory the host wrote for this call.
unsafe fn input(ptr: i32, len: i32) -> Vec<u8> {
    if len <= 0 || ptr == 0 {
        return Vec::new();
    }
    std::slice::from_raw_parts(ptr as usize as *const u8, len as usize).to_vec()
}

pub fn start(task: i32, kind: i32, ptr: i32, len: i32, app: &'static App) {
    // The host reuses this buffer on the next call. Copy first.
    let input = unsafe { input(ptr, len) };
    let task = task as u32;
    match kind {
        abi::TASK_INIT => op::spawn(task, async move {
            let result = match crate::env::install_json(&input) {
                Ok(()) => (app.init)().await,
                Err(e) => Err(format!("invalid env from host: {e}")),
            };
            match result {
                Ok(()) => host::finish_task(task, abi::STATUS_OK, &[]),
                Err(e) => host::finish_task(task, abi::STATUS_ERROR, e.as_bytes()),
            }
        }),
        abi::TASK_REQUEST => op::spawn(task, async move {
            let out = match parse_request(&input).map_err(|e| e.to_string()).and_then(request) {
                Ok(req) => app_handler(app)(req).await,
                Err(e) => text(400, &format!("bad request from host: {e}")),
            };
            host::finish_task(task, abi::STATUS_OK, &out);
        }),
        abi::TASK_COMMAND => op::spawn(task, async move {
            let out = match serde_json::from_slice::<Vec<String>>(&input) {
                Ok(args) => match (app.command)(args).await {
                    Ok(out) => text(200, &out),
                    Err(e) => text(500, &e),
                },
                Err(e) => text(400, &format!("command input must be a JSON array of strings: {e}")),
            };
            host::finish_task(task, abi::STATUS_OK, &out);
        }),
        _ => host::finish_task(task, abi::STATUS_ERROR, b"unknown task kind"),
    }
    op::run();
}

pub fn wake(op: i32, status: i32, ptr: i32, len: i32) {
    let payload = unsafe { input(ptr, len) };
    op::deliver(op as u32, status, payload);
    op::run();
}

pub fn cancel(task: i32) {
    op::cancel(task as u32);
    op::run();
}

/// Canonical ABI `cabi_realloc`.
///
/// # Safety
/// The host must pass back a pointer and size this function returned.
pub unsafe fn realloc(old_ptr: i32, old_size: i32, align: i32, new_size: i32) -> i32 {
    let align = (align.max(1)) as usize;
    let new_size = new_size.max(0) as usize;
    if new_size == 0 {
        if old_ptr != 0 && old_size > 0 {
            alloc::dealloc(
                old_ptr as usize as *mut u8,
                Layout::from_size_align_unchecked(old_size as usize, align),
            );
        }
        return align as i32;
    }
    let ptr = if old_ptr == 0 || old_size <= 0 {
        match Layout::from_size_align(new_size, align) {
            Ok(layout) => alloc::alloc(layout),
            Err(_) => return 0,
        }
    } else {
        alloc::realloc(
            old_ptr as usize as *mut u8,
            Layout::from_size_align_unchecked(old_size as usize, align),
            new_size,
        )
    };
    ptr as usize as i32
}
