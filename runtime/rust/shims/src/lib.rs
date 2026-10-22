//! Shims for the Rust runtime.
//!
//! A program keeps its own calls. The address on a connection is irrelevant:
//! the bytes say whether this is Postgres, Valkey, or HTTP, and the host
//! answers with that addon or with fetch. Files and SQLite are ordinary
//! files in the directory the host keeps for the app.

/// What a connection is, read from the bytes the program wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Postgres,
    Valkey,
    Http,
    /// The bytes so far do not decide it yet.
    More,
    /// Enough bytes arrived and they are none of the three.
    Unknown,
}

const PG_SSL: u32 = 80877103;
const PG_CANCEL: u32 = 80877102;
const PG_3: u32 = 196608;

/// Classify a connection from the bytes written on it.
pub fn classify(bytes: &[u8]) -> Class {
    if bytes.is_empty() {
        return Class::More;
    }
    if bytes[0] == 0x16 {
        return Class::Http;
    }
    if bytes[0] == b'*' {
        return Class::Valkey;
    }
    if is_http(bytes) {
        return Class::Http;
    }
    if http_prefix(bytes) {
        return Class::More;
    }
    if bytes[0] == 0 {
        return classify_postgres(bytes);
    }
    if let Some(class) = classify_frontend(bytes) {
        return class;
    }
    if bytes[0].is_ascii_alphabetic() {
        return classify_inline(bytes);
    }
    if bytes.len() < 8 {
        Class::More
    } else {
        Class::Unknown
    }
}

const HTTP: [&[u8]; 9] = [
    b"GET ",
    b"POST ",
    b"PUT ",
    b"HEAD ",
    b"DELETE ",
    b"OPTIONS ",
    b"PATCH ",
    b"CONNECT ",
    b"TRACE ",
];

fn is_http(bytes: &[u8]) -> bool {
    HTTP.iter().any(|m| bytes.starts_with(m))
}

fn http_prefix(bytes: &[u8]) -> bool {
    HTTP.iter().any(|m| m.starts_with(bytes))
}

fn classify_postgres(bytes: &[u8]) -> Class {
    if bytes.len() < 8 {
        return Class::More;
    }
    let len = u32::from_be_bytes(bytes[0..4].try_into().unwrap()) as usize;
    if !(8..=16 * 1024 * 1024).contains(&len) {
        return Class::Unknown;
    }
    if bytes.len() < len {
        return Class::More;
    }
    let proto = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
    if matches!(proto, PG_SSL | PG_CANCEL | PG_3) {
        Class::Postgres
    } else {
        Class::Unknown
    }
}

/// A frontend message after startup: one type byte, then a big-endian length.
/// The length's high byte is 0 for any message a client actually sends, which
/// is how this stays distinct from an inline Valkey command such as `SET`.
fn classify_frontend(bytes: &[u8]) -> Option<Class> {
    const TYPES: &[u8] = b"BCcDEFHPdfpQSX";
    if !TYPES.contains(&bytes[0]) {
        return None;
    }
    if bytes.len() < 5 {
        return Some(Class::More);
    }
    if bytes[1] != 0 {
        return None;
    }
    let len = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
    if !(4..=16 * 1024 * 1024).contains(&len) {
        return None;
    }
    if bytes.len() < 1 + len {
        Some(Class::More)
    } else {
        Some(Class::Postgres)
    }
}

fn classify_inline(bytes: &[u8]) -> Class {
    if bytes.contains(&b'\n') || bytes.len() >= 8 {
        Class::Valkey
    } else {
        Class::More
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn be(n: u32) -> [u8; 4] {
        n.to_be_bytes()
    }

    #[test]
    fn postgres_ignores_any_address() {
        let mut ssl = Vec::new();
        ssl.extend(be(8));
        ssl.extend(be(PG_SSL));
        assert_eq!(classify(&ssl), Class::Postgres);

        let mut startup = Vec::new();
        startup.extend(be(13));
        startup.extend(be(PG_3));
        startup.extend(b"\0");
        assert_eq!(classify(&startup), Class::More);
        startup.resize(13, 0);
        assert_eq!(classify(&startup), Class::Postgres);
        assert_eq!(classify(&ssl[..4]), Class::More);
    }

    #[test]
    fn a_simple_query_is_postgres() {
        let sql = b"SELECT 1;";
        let mut body = sql.to_vec();
        body.push(0);
        let mut q = vec![b'Q'];
        q.extend_from_slice(&((4 + body.len()) as u32).to_be_bytes());
        assert_eq!(classify(&q), Class::More);
        q.extend_from_slice(&body);
        assert_eq!(classify(&q), Class::Postgres);
        assert_eq!(classify(b"SET k v\r\n"), Class::Valkey);
    }

    #[test]
    fn valkey_is_resp_or_an_inline_command() {
        assert_eq!(classify(b"*1\r\n$4\r\nPING\r\n"), Class::Valkey);
        assert_eq!(classify(b"PING\r\n"), Class::Valkey);
        assert_eq!(classify(b"PI"), Class::More);
    }

    #[test]
    fn http_is_a_request() {
        assert_eq!(classify(b"GET / HTTP/1.1\r\n"), Class::Http);
        assert_eq!(classify(b"POST /v1 HTTP/1.1\r\n"), Class::Http);
        assert_eq!(classify(&[0x16, 0x03, 0x01]), Class::Http);
        assert_eq!(classify(b"GE"), Class::More);
    }

    #[test]
    fn noise_is_unknown() {
        assert_eq!(classify(&[1, 2, 3, 4, 5, 6, 7, 8]), Class::Unknown);
    }
}
