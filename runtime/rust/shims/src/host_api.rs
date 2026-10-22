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
            sqlite-exec: func(sql: list<u8>, params: list<u8>) -> tuple<s32, list<u8>>;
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

pub fn exchange(id: i32, class: i32, bytes: &[u8]) -> Result<Vec<u8>, ()> {
    let (rc, reply) = lacho::platform::host::exchange(id, class, bytes);
    if rc != 0 {
        return Err(());
    }
    Ok(reply)
}

pub fn sqlite_exec(sql: &[u8], params: &[u8]) -> Result<Vec<u8>, ()> {
    let (rc, reply) = lacho::platform::host::sqlite_exec(sql, params);
    if rc != 0 {
        return Err(());
    }
    Ok(reply)
}
