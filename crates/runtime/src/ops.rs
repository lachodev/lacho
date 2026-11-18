//! Host operations a guest submits (`lacho_guest_io::abi::OP_*`). They run
//! off the guest; the result goes back with `lacho_wake`.

use std::sync::Arc;
use std::time::Duration;

use lacho_guest_io::abi;

use crate::addons::AddonBundle;
use crate::egress::{self, FetchCallContext};
use crate::vfs::{self, VfsStore};

/// Longest `OP_SLEEP` a guest may ask for.
const MAX_SLEEP: Duration = Duration::from_secs(24 * 60 * 60);

/// What a submitted operation needs from its app.
pub(crate) struct OpEnv {
    pub app_id: String,
    pub fetch: FetchCallContext,
    pub addons: Arc<AddonBundle>,
    pub vfs: Option<Arc<VfsStore>>,
}

/// `OP_SLEEP` payload: milliseconds as a little-endian u64.
pub(crate) fn sleep_for(kind: i32, payload: &[u8]) -> Option<Duration> {
    if kind != abi::OP_SLEEP {
        return None;
    }
    let ms = payload
        .get(..8)
        .and_then(|b| b.try_into().ok())
        .map(u64::from_le_bytes)
        .unwrap_or(0);
    Some(Duration::from_millis(ms).min(MAX_SLEEP))
}

/// Run one operation to completion. Blocks; never call it with a guest lock held.
pub(crate) fn run(env: &OpEnv, kind: i32, payload: &[u8]) -> (i32, Vec<u8>) {
    match kind {
        abi::OP_FETCH => match egress::run_fetch(&env.fetch, payload) {
            Ok(bytes) => (abi::STATUS_OK, bytes),
            Err(reason) => (abi::STATUS_ERROR, reason.into_bytes()),
        },
        abi::OP_ADDON => {
            if env
                .fetch
                .orgs
                .as_ref()
                .is_some_and(|orgs| orgs.disk_over_limit(&env.app_id))
                && addon_mutates(payload)
            {
                let line = "disk limit reached";
                let _ = crate::app_logs::append(&env.fetch.durable_dir, "warn", "host", line);
                return (abi::STATUS_ERROR, line.as_bytes().to_vec());
            }
            let (result, ran_ns) = env.addons.run_op(payload);
            if let Some(orgs) = &env.fetch.orgs {
                orgs.add_cpu(&env.app_id, ran_ns);
            }
            match result {
                Ok(reply) => (abi::STATUS_OK, reply),
                Err(reason) => {
                    let line = format!("addon call failed: {reason}");
                    let _ = crate::app_logs::append(&env.fetch.durable_dir, "error", "host", &line);
                    (abi::STATUS_ERROR, reason.into_bytes())
                }
            }
        }
        abi::OP_VFS => vfs::run_vfs(env.vfs.as_deref(), payload),
        abi::OP_SLEEP => {
            std::thread::sleep(sleep_for(kind, payload).unwrap_or_default());
            (abi::STATUS_OK, Vec::new())
        }
        other => (
            abi::STATUS_ERROR,
            format!("unknown host operation {other}").into_bytes(),
        ),
    }
}

/// A call that can grow addon data. Unknown methods fail closed.
fn addon_mutates(payload: &[u8]) -> bool {
    let Some((_, packet)) = abi::parse_addon_op(payload) else {
        return true;
    };
    let Ok(call) = lacho_addon_protocol::decode_call(packet) else {
        return true;
    };
    match call.method.as_str() {
        "exec" | "sql" => call
            .args
            .map_get("sql")
            .and_then(lacho_addon_protocol::Value::as_text_str)
            .is_none_or(|sql| sql_mutates(&sql)),
        "wire" => match arg_bytes(&call.args, "bytes") {
            Some(bytes) if bytes.first() == Some(&b'*') => resp_mutates(bytes),
            Some(bytes) => pg_mutates(bytes),
            None => true,
        },
        _ => true,
    }
}

fn arg_bytes<'a>(args: &'a lacho_addon_protocol::Value, key: &str) -> Option<&'a [u8]> {
    match args.map_get(key) {
        Some(lacho_addon_protocol::Value::Bytes(b) | lacho_addon_protocol::Value::Text(b)) => {
            Some(b)
        }
        _ => None,
    }
}

fn sql_mutates(sql: &str) -> bool {
    let bare = strip_sql_noise(sql).to_ascii_lowercase();
    match first_word(&bare) {
        "select" | "explain" | "pragma" | "show" | "values" => false,
        "with" => has_write_keyword(&bare),
        "" => false,
        _ => true,
    }
}

fn strip_sql_noise(sql: &str) -> String {
    let mut out = String::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '-' && chars.peek() == Some(&'-') {
            chars.next();
            while chars.next().is_some_and(|n| n != '\n') {}
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while chars
                .next()
                .is_some_and(|n| !(n == '*' && chars.peek() == Some(&'/')))
            {}
            chars.next();
            continue;
        }
        if c == '\'' {
            while let Some(n) = chars.next() {
                if n == '\'' {
                    if chars.peek() == Some(&'\'') {
                        chars.next();
                        continue;
                    }
                    break;
                }
            }
            out.push(' ');
            continue;
        }
        if c == '"' || c == '`' {
            while chars.next().is_some_and(|n| n != c) {}
            out.push(' ');
            continue;
        }
        out.push(c);
    }
    out
}

fn first_word(sql: &str) -> &str {
    sql.split(|c: char| !c.is_ascii_alphabetic())
        .find(|w| !w.is_empty())
        .unwrap_or("")
}

fn has_write_keyword(sql: &str) -> bool {
    sql.split(|c: char| !c.is_ascii_alphabetic()).any(|w| {
        matches!(
            w,
            "insert"
                | "update"
                | "delete"
                | "replace"
                | "create"
                | "drop"
                | "alter"
                | "truncate"
                | "vacuum"
                | "reindex"
                | "attach"
                | "detach"
        )
    })
}

const RESP_READS: &[&str] = &[
    "GET",
    "MGET",
    "EXISTS",
    "TTL",
    "PTTL",
    "TYPE",
    "KEYS",
    "SCAN",
    "HGET",
    "HGETALL",
    "HMGET",
    "HLEN",
    "LLEN",
    "LRANGE",
    "SMEMBERS",
    "SISMEMBER",
    "ZRANGE",
    "ZSCORE",
    "PING",
    "INFO",
    "DBSIZE",
    "ECHO",
    "STRLEN",
    "GETRANGE",
];

fn resp_mutates(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return true;
    };
    let mut lines = text.split("\r\n");
    if !lines.next().unwrap_or("").starts_with('*') {
        return true;
    }
    if !lines.next().unwrap_or("").starts_with('$') {
        return true;
    }
    let cmd = lines.next().unwrap_or("").to_ascii_uppercase();
    !RESP_READS.iter().any(|read| *read == cmd)
}

fn pg_mutates(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i + 5 <= bytes.len() {
        let tag = bytes[i];
        let len = u32::from_be_bytes(bytes[i + 1..i + 5].try_into().unwrap_or([0; 4])) as usize;
        if len < 4 || i + 1 + len > bytes.len() {
            return true;
        }
        let body = &bytes[i + 5..i + 1 + len];
        let sql = if tag == b'Q' {
            Some(String::from_utf8_lossy(body).into_owned())
        } else if tag == b'P' {
            cstring_after_first(body)
        } else {
            None
        };
        if sql.as_deref().is_some_and(sql_mutates) {
            return true;
        }
        i += 1 + len;
    }
    false
}

fn cstring_after_first(body: &[u8]) -> Option<String> {
    let end = body.iter().position(|b| *b == 0)?;
    let rest = &body[end + 1..];
    let end2 = rest.iter().position(|b| *b == 0)?;
    Some(String::from_utf8_lossy(&rest[..end2]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lacho_addon_protocol::{encode_call, Call, Value};

    fn op(kind: &str, method: &str, args: Value) -> Vec<u8> {
        let packet = encode_call(&Call {
            method: method.into(),
            args,
        })
        .unwrap();
        abi::encode_addon_op(kind, &packet)
    }

    #[test]
    fn disk_guard_allows_reads_and_blocks_writes() {
        let select = op(
            "sqlite",
            "exec",
            Value::Map(vec![("sql".into(), Value::Text(b"SELECT 1".to_vec()))]),
        );
        let insert = op(
            "sqlite",
            "exec",
            Value::Map(vec![(
                "sql".into(),
                Value::Text(b"INSERT INTO t VALUES (1)".to_vec()),
            )]),
        );
        let commented = op(
            "sqlite",
            "exec",
            Value::Map(vec![(
                "sql".into(),
                Value::Text(b"-- note\nSELECT 'INSERT'".to_vec()),
            )]),
        );
        let cte = op(
            "sqlite",
            "exec",
            Value::Map(vec![(
                "sql".into(),
                Value::Text(b"WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x".to_vec()),
            )]),
        );
        let get = op(
            "valkey",
            "wire",
            Value::Map(vec![(
                "bytes".into(),
                Value::Bytes(b"*2\r\n$3\r\nGET\r\n$1\r\na\r\n".to_vec()),
            )]),
        );
        let set = op(
            "valkey",
            "wire",
            Value::Map(vec![(
                "bytes".into(),
                Value::Bytes(b"*3\r\n$3\r\nSET\r\n$1\r\na\r\n$1\r\nb\r\n".to_vec()),
            )]),
        );
        assert!(!addon_mutates(&select));
        assert!(addon_mutates(&insert));
        assert!(!addon_mutates(&commented));
        assert!(addon_mutates(&cte));
        assert!(!addon_mutates(&get));
        assert!(addon_mutates(&set));
        assert!(addon_mutates(b"not a packet"));
    }
}
