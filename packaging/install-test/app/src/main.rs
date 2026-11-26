use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body = route(&path);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
    }
}

fn route(path: &str) -> String {
    match path {
        "/fast" => ask("SELECT 1"),
        "/slow" => ask("SELECT count(*) FROM generate_series(1, 30000000)"),
        "/setup" => ask("CREATE TABLE IF NOT EXISTS notes (id serial PRIMARY KEY, body text)"),
        "/write" => ask("INSERT INTO notes (body) VALUES ('row')"),
        "/count" => ask("SELECT count(*) FROM notes"),
        "/pid" => ask("SELECT pg_backend_pid()"),
        _ => "hello".into(),
    }
}

/// One simple query on a connection of its own; the reply's printable bytes.
fn ask(sql: &str) -> String {
    let mut body = sql.as_bytes().to_vec();
    body.push(b';');
    body.push(0);
    let mut msg = vec![b'Q'];
    msg.extend_from_slice(&((4 + body.len()) as u32).to_be_bytes());
    msg.extend_from_slice(&body);
    let socket = match socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, Some(socket2::Protocol::TCP)) {
        Ok(socket) => socket,
        Err(e) => return format!("socket: {e}"),
    };
    let addr: std::net::SocketAddr = "0.0.0.0:1".parse().unwrap();
    if let Err(e) = socket.connect(&addr.into()) {
        return format!("connect: {e}");
    }
    if let Err(e) = socket.send(&msg) {
        return format!("send: {e}");
    }
    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 8192];
    match socket.recv(&mut buf) {
        Ok(n) => buf[..n]
            .iter()
            .map(|b| unsafe { b.assume_init() })
            .map(|b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' })
            .collect(),
        Err(e) => format!("recv: {e}"),
    }
}
