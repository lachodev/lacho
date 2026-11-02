#![feature(wasi_ext)]

use std::os::wasi::fs::FileExt;

use axum::routing::get;
use axum::Router;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() {
    let app = Router::new()
        .route("/", get(|| async { "hello" }))
        .route("/fast", get(|| async { "ok" }))
        .route("/slow", get(slow))
        .route("/file", get(file))
        .route("/walk", get(walk))
        .route("/db", get(db))
        .route("/out", get(out))
        .route("/stat", get(stat_file))
        .route("/dir", get(dir_list))
        .route("/ren", get(rename_file))
        .route("/del", get(remove_file))
        .route("/at", get(read_at))
        .route("/sleep", get(sleeping))
        .route("/twice", get(twice));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000")
        .await
        .unwrap();
    axum::serve(listener, app).await.unwrap();
}

async fn slow() -> String {
    let mut stream = tokio::net::TcpStream::connect("slow.test:80").await.unwrap();
    let req = b"GET http://slow.test/ping HTTP/1.1\r\nhost: slow.test\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    stream.write_all(req).await.unwrap();
    stream.flush().await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

async fn file() -> String {
    match std::fs::read("/data/slow.txt") {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) => err.to_string(),
    }
}

async fn walk() -> String {
    let mut total = 0usize;
    for i in 0..60 {
        match std::fs::read(format!("/data/assets/f{i}.txt")) {
            Ok(bytes) => total += bytes.len(),
            Err(err) => return err.to_string(),
        }
    }
    total.to_string()
}

async fn db() -> String {
    unsafe {
        let mut handle = std::ptr::null_mut();
        let rc = libsqlite3_sys::sqlite3_open(c"lacho".as_ptr(), &mut handle);
        if rc != 0 {
            return format!("open {rc}");
        }
        let mut stmt = std::ptr::null_mut();
        let sql = c"SELECT 1";
        let rc = libsqlite3_sys::sqlite3_prepare_v2(
            handle,
            sql.as_ptr(),
            -1,
            &mut stmt,
            std::ptr::null_mut(),
        );
        if rc != 0 {
            return format!("prepare {rc}");
        }
        let rc = libsqlite3_sys::sqlite3_step(stmt);
        format!("step {rc}")
    }
}

async fn stat_file() -> String {
    match std::fs::metadata("/data/slow.txt") {
        Ok(meta) if meta.is_file() => "file".into(),
        Ok(_) => "dir".into(),
        Err(err) => err.to_string(),
    }
}

async fn dir_list() -> String {
    let entries = match std::fs::read_dir("/data") {
        Ok(entries) => entries,
        Err(err) => return err.to_string(),
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        if entry.file_name() == "slow.txt" {
            return "listed".into();
        }
    }
    "missing".into()
}

async fn rename_file() -> String {
    match std::fs::rename("/data/slow.txt", "/data/moved.txt") {
        Ok(()) => "renamed".into(),
        Err(err) => err.to_string(),
    }
}

async fn remove_file() -> String {
    if let Err(err) = std::fs::write("/data/doomed.txt", b"x") {
        return err.to_string();
    }
    match std::fs::remove_file("/data/doomed.txt") {
        Ok(()) => "removed".into(),
        Err(err) => err.to_string(),
    }
}

async fn read_at() -> String {
    let mut file = match std::fs::File::open("/data/slow.txt") {
        Ok(file) => file,
        Err(err) => return err.to_string(),
    };
    let mut buf = [0u8; 4];
    match file.read_at(&mut buf, 5) {
        Ok(4) => String::from_utf8_lossy(&buf).into_owned(),
        Ok(n) => format!("short {n}"),
        Err(err) => err.to_string(),
    }
}

async fn sleeping() -> String {
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    "slept".into()
}

async fn twice() -> String {
    let mut stream = match tokio::net::TcpStream::connect("one.test:80").await {
        Ok(stream) => stream,
        Err(err) => return err.to_string(),
    };
    let first = match round_trip(
        &mut stream,
        b"GET http://one.test/a HTTP/1.1\r\nhost: one.test\r\ncontent-length: 0\r\n\r\n",
    )
    .await
    {
        Ok(body) => body,
        Err(err) => return err,
    };
    let second = match round_trip(
        &mut stream,
        b"GET http://two.test/b HTTP/1.1\r\nhost: two.test\r\ncontent-length: 0\r\n\r\n",
    )
    .await
    {
        Ok(body) => body,
        Err(err) => return format!("{first}\n--\n{err}"),
    };
    format!("{first}\n--\n{second}")
}

async fn round_trip(stream: &mut tokio::net::TcpStream, req: &[u8]) -> Result<String, String> {
    stream.write_all(req).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 512];
    loop {
        let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err(format!("eof {}", String::from_utf8_lossy(&buf)));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(body) = http_body(&buf) {
            return Ok(body);
        }
    }
}

fn http_body(buf: &[u8]) -> Option<String> {
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&buf[..end]).ok()?;
    let mut len = None;
    for line in head.split("\r\n").skip(1) {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            len = rest.trim().parse().ok();
        }
    }
    let len = len?;
    let body = &buf[end + 4..];
    if body.len() < len {
        return None;
    }
    Some(String::from_utf8_lossy(&body[..len]).into_owned())
}

async fn out() -> String {
    let mut stream = tokio::net::TcpStream::connect("0.0.0.0:9").await.unwrap();
    let req = b"GET http://api.test/ping HTTP/1.1\r\nhost: api.test\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    stream.write_all(req).await.unwrap();
    stream.flush().await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}
