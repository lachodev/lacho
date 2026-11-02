//! Host calls for a WASI 0.3 guest. The component imports `lacho:platform/host`.

wit_bindgen::generate!({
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

pub fn wait() -> i32 {
    lacho::platform::host::wait()
}

pub struct Accepted {
    pub rc: i32,
    pub id: i32,
    pub bytes: Vec<u8>,
}

pub fn try_accept() -> Accepted {
    let (rc, id, bytes) = lacho::platform::host::try_accept();
    Accepted { rc, id, bytes }
}

pub fn respond(id: i32, bytes: &[u8]) -> i32 {
    lacho::platform::host::respond(id, bytes)
}

pub fn dial() -> i32 {
    lacho::platform::host::dial()
}

pub enum Exchange {
    Ready(Vec<u8>),
    /// The host is still working. Poll again after `wait` or `wait_dial`.
    Pending,
}

pub fn exchange(id: i32, class: i32, bytes: &[u8]) -> Result<Exchange, ()> {
    let (rc, reply) = lacho::platform::host::exchange(id, class, bytes);
    match rc {
        0 => Ok(Exchange::Ready(reply)),
        1 | 3 => Ok(Exchange::Pending),
        _ => Err(()),
    }
}

pub fn wait_dial(id: i32) -> i32 {
    lacho::platform::host::wait_dial(id)
}

pub enum HostBytes {
    Ready(Vec<u8>),
    /// The host is still working. The `i32` is the job id.
    Pending(i32),
}

pub fn sqlite_exec(sql: &[u8], params: &[u8]) -> Result<HostBytes, ()> {
    let (rc, id, reply) = lacho::platform::host::sqlite_exec(sql, params);
    match rc {
        0 => Ok(HostBytes::Ready(reply)),
        3 => Ok(HostBytes::Pending(id)),
        _ => Err(()),
    }
}

pub fn io_poll(id: i32) -> Result<HostBytes, ()> {
    let (rc, reply) = lacho::platform::host::io_poll(id);
    match rc {
        0 => Ok(HostBytes::Ready(reply)),
        3 => Ok(HostBytes::Pending(id)),
        _ => Err(()),
    }
}

pub fn file_io(
    op: i32,
    path: &[u8],
    offset: i64,
    input: &[u8],
    read_len: i32,
) -> Result<(i32, i32, Vec<u8>), ()> {
    let (rc, id, bytes) = lacho::platform::host::file_io(op, path, offset, input, read_len);
    if rc < 0 {
        Err(())
    } else {
        Ok((rc, id, bytes))
    }
}

/// Starts a host timer. `Ok(id)` is polled with `io_poll` until it is ready.
pub fn timer(ms: i64) -> Result<i32, ()> {
    let (rc, id) = lacho::platform::host::timer(ms);
    if rc < 0 { Err(()) } else { Ok(id) }
}
