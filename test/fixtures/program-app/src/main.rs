use std::process::ExitCode;

use axum::routing::get;
use axum::Router;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

tokio::task_local! {
    static BASE: u32;
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let code = runtime.block_on(async move {
        match args.get(1).map(String::as_str) {
            Some("seed") => seed(&args[2..]).await,
            _ => serve().await,
        }
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    ExitCode::from(code)
}

/// A one-off command: `seed <value> [fail]`.
async fn seed(args: &[String]) -> u8 {
    tokio::fs::create_dir_all("seeded").await.unwrap();
    let mut file = tokio::fs::File::create("seeded/value.txt").await.unwrap();
    file.write_all(args[0].as_bytes()).await.unwrap();
    file.flush().await.unwrap();
    println!("seeded {}", args[0]);
    if args.get(1).map(String::as_str) == Some("fail") {
        3
    } else {
        0
    }
}

async fn serve() -> u8 {
    let app = Router::new()
        .route("/env", get(|| async { std::env::var("GREETING").unwrap_or_default() }))
        .route("/view", get(view))
        .route("/seeded", get(seeded))
        .route("/fs", get(files))
        .route("/remove-tree", get(remove_tree))
        .route("/process", get(process))
        .route("/tasks", get(tasks))
        .route("/std", get(std_roundtrip))
        .route("/lookup", get(lookup))
        .route("/thread-log", get(thread_log))
        .route("/crates", get(crates));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .unwrap();
    0
}

async fn view() -> String {
    std::fs::read_to_string("resources/views/page.html").unwrap_or_else(|e| e.to_string())
}

async fn seeded() -> String {
    tokio::fs::read_to_string("seeded/value.txt")
        .await
        .unwrap_or_else(|e| e.to_string())
}

async fn files() -> String {
    tokio::fs::create_dir_all("work/sub").await.unwrap();
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open("work/a.txt")
        .await
        .unwrap();
    file.write_all(b"hello world").await.unwrap();
    file.flush().await.unwrap();
    drop(file);
    let mut file = tokio::fs::File::open("work/a.txt").await.unwrap();
    file.seek(std::io::SeekFrom::Start(6)).await.unwrap();
    let mut rest = String::new();
    file.read_to_string(&mut rest).await.unwrap();
    let len = tokio::fs::metadata("work/a.txt").await.unwrap().len();
    tokio::fs::rename("work/a.txt", "work/sub/b.txt").await.unwrap();
    let mut names = Vec::new();
    let mut dir = tokio::fs::read_dir("work/sub").await.unwrap();
    while let Some(entry) = dir.next_entry().await.unwrap() {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    let before = tokio::fs::try_exists("work/sub/b.txt").await.unwrap();
    tokio::fs::remove_file("work/sub/b.txt").await.unwrap();
    let after = tokio::fs::try_exists("work/sub/b.txt").await.unwrap();
    format!("{rest} {len} {names:?} {before} {after}")
}

async fn process() -> String {
    match tokio::process::Command::new("ls").arg("-l").output().await {
        Ok(_) => "ran".into(),
        Err(e) => format!("{:?}", e.kind()),
    }
}

async fn tasks() -> String {
    BASE.scope(5, async {
        let (a, b) = tokio::join!(async { BASE.get() }, async { 2u32 });
        let sum: Result<u32, ()> =
            tokio::try_join!(async { Ok(a) }, async { Ok(b) }).map(|(a, b)| a + b);
        sum.unwrap().to_string()
    })
    .await
}

/// Through `std::net::TcpStream` and back, as `redis` sets socket options.
async fn std_roundtrip() -> String {
    let stream = tokio::net::TcpStream::connect("api.test:80").await.unwrap();
    let std = stream.into_std().unwrap();
    let mut stream = tokio::net::TcpStream::from_std(std).unwrap();
    let req = b"GET http://api.test/ping HTTP/1.1\r\nhost: api.test\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    stream.write_all(req).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

async fn crates() -> String {
    let size = crossterm::terminal::size()
        .map(|(c, r)| format!("{c}x{r}"))
        .unwrap_or_else(|e| e.to_string());
    let raw = crossterm::terminal::is_raw_mode_enabled().unwrap();
    let roots = rustls_native_certs::load_native_certs().certs.len();
    std::fs::write("target.txt", "linked").unwrap();
    let _ = symlink::remove_symlink_file("latest.txt");
    let link = symlink::symlink_file("target.txt", "latest.txt")
        .and_then(|()| std::fs::read_to_string("latest.txt"))
        .unwrap_or_else(|e| e.to_string());
    format!("{size} {raw} {} {link}", roots > 100)
}

/// `remove_dir_all` lists a folder by its descriptor, `read_dir` by its path.
async fn remove_tree() -> String {
    std::fs::create_dir_all("tree/a/b").unwrap();
    std::fs::create_dir_all("tree/empty").unwrap();
    for name in ["tree/one.txt", "tree/a/two.txt", "tree/a/b/three.txt"] {
        std::fs::write(name, name).unwrap();
    }
    let mut names: Vec<_> = std::fs::read_dir("tree")
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let removed = std::fs::remove_dir_all("tree").map_err(|e| e.to_string());
    let missing = std::fs::remove_dir_all("tree").map_err(|e| e.kind());
    format!("{names:?} {removed:?} {} {missing:?}", std::path::Path::new("tree").exists())
}

/// A name through `std::net`, as reqwest and hyper resolve one.
async fn lookup() -> String {
    use std::net::ToSocketAddrs;
    match ("api.test", 443).to_socket_addrs() {
        Ok(addrs) => addrs.map(|a| a.to_string()).collect::<Vec<_>>().join(","),
        Err(e) => e.to_string(),
    }
}

/// Another thread of the program prints while the request's own thread
/// blocks on it (as a logging worker's writes and a lock or join meet).
async fn thread_log() -> String {
    let worker = std::thread::spawn(|| {
        for i in 0..50 {
            println!("thread line {i}");
            eprintln!("thread err {i}");
        }
        50
    });
    format!("joined {}", worker.join().unwrap())
}
