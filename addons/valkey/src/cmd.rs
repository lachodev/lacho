use std::collections::{HashMap, VecDeque};

use crate::resp::{self, Resp};
use crate::store::{Store, Value};

fn upper(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|b| b.to_ascii_uppercase()).collect()
}

pub fn dispatch(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    if args.is_empty() {
        return resp::err("empty command");
    }
    let cmd = upper(&args[0]);
    match cmd.as_slice() {
        b"PING" => ping(&args[1..]),
        b"ECHO" => echo(&args[1..]),
        b"AUTH" | b"SELECT" | b"QUIT" => resp::ok(),
        b"HELLO" => hello(&args[1..]),
        b"CLIENT" => resp::ok(),
        b"COMMAND" => Resp::Array(Some(Vec::new())),
        b"CONFIG" => config(&args[1..]),
        b"INFO" => info(store, &args[1..]),
        b"GET" => get(store, &args[1..]),
        b"SET" => set(store, &args[1..]),
        b"SETEX" => setex(store, &args[1..], false),
        b"PSETEX" => setex(store, &args[1..], true),
        b"DEL" => del(store, &args[1..]),
        b"EXISTS" => exists(store, &args[1..]),
        b"TYPE" => type_of(store, &args[1..]),
        b"DBSIZE" => resp::integer(store.len() as i64),
        b"FLUSHDB" | b"FLUSHALL" => {
            store.clear();
            resp::ok()
        }
        b"KEYS" => keys(store, &args[1..]),
        b"INCR" => incr(store, &args[1..], 1),
        b"INCRBY" => {
            let n = args.get(2).and_then(|b| parse_i64(b)).unwrap_or(1);
            incr(store, &args[1..], n)
        }
        b"DECR" => incr(store, &args[1..], -1),
        b"DECRBY" => {
            let n = args.get(2).and_then(|b| parse_i64(b)).unwrap_or(1);
            incr(store, &args[1..], -n)
        }
        b"EXPIRE" => expire(store, &args[1..], false),
        b"PEXPIRE" => expire(store, &args[1..], true),
        b"TTL" => ttl(store, &args[1..], false),
        b"PTTL" => ttl(store, &args[1..], true),
        b"HSET" => hset(store, &args[1..]),
        b"HGET" => hget(store, &args[1..]),
        b"HGETALL" => hgetall(store, &args[1..]),
        b"HDEL" => hdel(store, &args[1..]),
        b"HEXISTS" => hexists(store, &args[1..]),
        b"HLEN" => hlen(store, &args[1..]),
        b"LPUSH" => lpush(store, &args[1..], true),
        b"RPUSH" => lpush(store, &args[1..], false),
        b"LPOP" => lpop(store, &args[1..], true),
        b"RPOP" => lpop(store, &args[1..], false),
        b"LLEN" => llen(store, &args[1..]),
        b"LRANGE" => lrange(store, &args[1..]),
        b"BLPOP" | b"BRPOP" => {
            // v1: timeout-0 is a non-blocking pop; any wait is a null array.
            let timeout_zero = args
                .last()
                .and_then(|b| parse_i64(b))
                .map(|n| n == 0)
                .unwrap_or(false);
            if timeout_zero {
                let is_left = cmd.as_slice() == b"BLPOP";
                blpop_now(store, &args[1..args.len().saturating_sub(1)], is_left)
            } else {
                Resp::Array(None)
            }
        }
        b"SUBSCRIBE" | b"PSUBSCRIBE" | b"PUBLISH" | b"UNSUBSCRIBE" => {
            resp::err("pubsub is not supported")
        }
        other => {
            let name = String::from_utf8_lossy(other);
            resp::err(format!("unknown command '{name}'").as_bytes())
        }
    }
}

fn ping(args: &[Vec<u8>]) -> Resp {
    if args.is_empty() {
        resp::pong()
    } else {
        resp::bulk(args[0].clone())
    }
}

fn echo(args: &[Vec<u8>]) -> Resp {
    match args.first() {
        Some(v) => resp::bulk(v.clone()),
        None => resp::err("wrong number of arguments for 'echo' command"),
    }
}

fn hello(args: &[Vec<u8>]) -> Resp {
    let proto = args
        .first()
        .and_then(|b| parse_i64(b))
        .unwrap_or(2);
    if proto >= 3 {
        return Resp::Error(b"NOPROTO sorry this protocol version is not supported".to_vec());
    }
    Resp::Array(Some(vec![
        resp::bulk("server"),
        resp::bulk("redis"),
        resp::bulk("version"),
        resp::bulk("7.2.4"),
        resp::bulk("proto"),
        resp::integer(2),
        resp::bulk("id"),
        resp::integer(1),
        resp::bulk("mode"),
        resp::bulk("standalone"),
        resp::bulk("role"),
        resp::bulk("master"),
        resp::bulk("modules"),
        Resp::Array(Some(Vec::new())),
    ]))
}

fn config(args: &[Vec<u8>]) -> Resp {
    if args.first().map(|a| upper(a)).as_deref() == Some(&b"GET"[..]) {
        return Resp::Array(Some(Vec::new()));
    }
    resp::ok()
}

fn info(store: &mut Store, _args: &[Vec<u8>]) -> Resp {
    let keys = store.len();
    let body = format!(
        "# Server\r\nredis_version:7.2.4\r\nredis_mode:standalone\r\nos:WASI\r\n\
         # Replication\r\nrole:master\r\n\
         # Persistence\r\nloading:0\r\n\
         # Cluster\r\ncluster_enabled:0\r\n\
         # Keyspace\r\ndb0:keys={keys},expires=0,avg_ttl=0\r\n"
    );
    resp::bulk(body.into_bytes())
}

fn get(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    let Some(key) = args.first() else {
        return resp::err("wrong number of arguments for 'get' command");
    };
    match store.get(key).map(|e| &e.value) {
        Some(Value::String(v)) => resp::bulk(v.clone()),
        Some(_) => resp::err("WRONGTYPE Operation against a key holding the wrong kind of value"),
        None => resp::nil(),
    }
}

fn set(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    if args.len() < 2 {
        return resp::err("wrong number of arguments for 'set' command");
    }
    let key = args[0].clone();
    let value = args[1].clone();
    let mut nx = false;
    let mut xx = false;
    let mut expire_at_ms = None;
    let mut i = 2;
    while i < args.len() {
        let opt = upper(&args[i]);
        match opt.as_slice() {
            b"NX" => nx = true,
            b"XX" => xx = true,
            b"EX" => {
                i += 1;
                let Some(sec) = args.get(i).and_then(|b| parse_i64(b)) else {
                    return resp::err("syntax error");
                };
                expire_at_ms = Some(Store::now_ms().saturating_add((sec.max(0) as u64) * 1000));
            }
            b"PX" => {
                i += 1;
                let Some(ms) = args.get(i).and_then(|b| parse_i64(b)) else {
                    return resp::err("syntax error");
                };
                expire_at_ms = Some(Store::now_ms().saturating_add(ms.max(0) as u64));
            }
            _ => return resp::err("syntax error"),
        }
        i += 1;
    }
    let exists = store.get(&key).is_some();
    if nx && exists {
        return resp::nil();
    }
    if xx && !exists {
        return resp::nil();
    }
    store.insert(key, Value::String(value), expire_at_ms);
    resp::ok()
}

fn setex(store: &mut Store, args: &[Vec<u8>], px: bool) -> Resp {
    if args.len() < 3 {
        return resp::err("wrong number of arguments");
    }
    let ttl = match parse_i64(&args[1]) {
        Some(n) if n > 0 => n as u64,
        _ => return resp::err("invalid expire time"),
    };
    let ms = if px { ttl } else { ttl.saturating_mul(1000) };
    store.insert(
        args[0].clone(),
        Value::String(args[2].clone()),
        Some(Store::now_ms().saturating_add(ms)),
    );
    resp::ok()
}

fn del(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    let mut n = 0i64;
    for key in args {
        if store.remove(key).is_some() {
            n += 1;
        }
    }
    resp::integer(n)
}

fn exists(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    let mut n = 0i64;
    for key in args {
        if store.get(key).is_some() {
            n += 1;
        }
    }
    resp::integer(n)
}

fn type_of(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    let Some(key) = args.first() else {
        return resp::err("wrong number of arguments for 'type' command");
    };
    let name = match store.get(key).map(|e| &e.value) {
        Some(Value::String(_)) => "string",
        Some(Value::Hash(_)) => "hash",
        Some(Value::List(_)) => "list",
        None => "none",
    };
        Resp::Simple(name.as_bytes().to_vec())
}

fn keys(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    let pat = args.first().map(|s| s.as_slice()).unwrap_or(b"*");
    store.expire_due();
    let mut out = Vec::new();
    for key in store.entries.keys() {
        if glob_match(pat, key) {
            out.push(resp::bulk(key.clone()));
        }
    }
    Resp::Array(Some(out))
}

fn glob_match(pat: &[u8], key: &[u8]) -> bool {
    fn rec(p: &[u8], k: &[u8]) -> bool {
        match (p.first(), k.first()) {
            (None, None) => true,
            (Some(b'*'), _) => rec(&p[1..], k) || (!k.is_empty() && rec(p, &k[1..])),
            (Some(b'?'), Some(_)) => rec(&p[1..], &k[1..]),
            (Some(a), Some(b)) if a == b => rec(&p[1..], &k[1..]),
            _ => false,
        }
    }
    rec(pat, key)
}

fn incr(store: &mut Store, args: &[Vec<u8>], delta: i64) -> Resp {
    let Some(key) = args.first() else {
        return resp::err("wrong number of arguments");
    };
    let next = match store.get(key).map(|e| &e.value) {
        None => delta,
        Some(Value::String(v)) => match parse_i64(v) {
            Some(n) => n.saturating_add(delta),
            None => return resp::err("value is not an integer or out of range"),
        },
        Some(_) => return resp::err("WRONGTYPE Operation against a key holding the wrong kind of value"),
    };
    let body = next.to_string().into_bytes();
    store.insert(key.clone(), Value::String(body), None);
    resp::integer(next)
}

fn expire(store: &mut Store, args: &[Vec<u8>], px: bool) -> Resp {
    if args.len() < 2 {
        return resp::err("wrong number of arguments");
    }
    let Some(ttl) = parse_i64(&args[1]) else {
        return resp::err("value is not an integer or out of range");
    };
    if store.get(&args[0]).is_none() {
        return resp::integer(0);
    }
    let ms = if px {
        ttl.max(0) as u64
    } else {
        (ttl.max(0) as u64).saturating_mul(1000)
    };
    if let Some(entry) = store.entries.get_mut(&args[0]) {
        entry.expire_at_ms = Some(Store::now_ms().saturating_add(ms));
    }
    resp::integer(1)
}

fn ttl(store: &mut Store, args: &[Vec<u8>], px: bool) -> Resp {
    let Some(key) = args.first() else {
        return resp::err("wrong number of arguments");
    };
    match store.get(key) {
        None => resp::integer(-2),
        Some(e) => match e.expire_at_ms {
            None => resp::integer(-1),
            Some(at) => {
                let now = Store::now_ms();
                if at <= now {
                    resp::integer(-2)
                } else if px {
                    resp::integer((at - now) as i64)
                } else {
                    resp::integer(((at - now) / 1000) as i64)
                }
            }
        },
    }
}

fn hash_mut<'a>(store: &'a mut Store, key: &[u8]) -> Result<&'a mut HashMap<Vec<u8>, Vec<u8>>, Resp> {
    if store.get(key).is_none() {
        store.insert(key.to_vec(), Value::Hash(HashMap::new()), None);
    }
    match store.entries.get_mut(key).map(|e| &mut e.value) {
        Some(Value::Hash(map)) => Ok(map),
        Some(_) => Err(resp::err(
            "WRONGTYPE Operation against a key holding the wrong kind of value",
        )),
        None => Err(resp::err("internal error")),
    }
}

fn hset(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    if args.len() < 3 || args.len() % 2 == 0 {
        return resp::err("wrong number of arguments for 'hset' command");
    }
    let key = args[0].clone();
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = args[1..]
        .chunks(2)
        .map(|c| (c[0].clone(), c[1].clone()))
        .collect();
    let map = match hash_mut(store, &key) {
        Ok(m) => m,
        Err(e) => return e,
    };
    let mut added = 0i64;
    for (field, value) in pairs {
        if map.insert(field, value).is_none() {
            added += 1;
        }
    }
    resp::integer(added)
}

fn hget(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    if args.len() < 2 {
        return resp::err("wrong number of arguments for 'hget' command");
    }
    match store.get(&args[0]).map(|e| &e.value) {
        Some(Value::Hash(map)) => match map.get(&args[1]) {
            Some(v) => resp::bulk(v.clone()),
            None => resp::nil(),
        },
        Some(_) => resp::err("WRONGTYPE Operation against a key holding the wrong kind of value"),
        None => resp::nil(),
    }
}

fn hgetall(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    let Some(key) = args.first() else {
        return resp::err("wrong number of arguments for 'hgetall' command");
    };
    match store.get(key).map(|e| &e.value) {
        Some(Value::Hash(map)) => {
            let mut out = Vec::new();
            for (k, v) in map {
                out.push(resp::bulk(k.clone()));
                out.push(resp::bulk(v.clone()));
            }
            Resp::Array(Some(out))
        }
        Some(_) => resp::err("WRONGTYPE Operation against a key holding the wrong kind of value"),
        None => Resp::Array(Some(Vec::new())),
    }
}

fn hdel(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    if args.len() < 2 {
        return resp::err("wrong number of arguments for 'hdel' command");
    }
    let key = args[0].clone();
    let fields: Vec<Vec<u8>> = args[1..].to_vec();
    match store.get_mut(&key).map(|e| &mut e.value) {
        Some(Value::Hash(map)) => {
            let mut n = 0i64;
            for f in fields {
                if map.remove(&f).is_some() {
                    n += 1;
                }
            }
            resp::integer(n)
        }
        Some(_) => resp::err("WRONGTYPE Operation against a key holding the wrong kind of value"),
        None => resp::integer(0),
    }
}

fn hexists(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    if args.len() < 2 {
        return resp::err("wrong number of arguments");
    }
    match store.get(&args[0]).map(|e| &e.value) {
        Some(Value::Hash(map)) => resp::integer(i64::from(map.contains_key(&args[1]))),
        Some(_) => resp::err("WRONGTYPE Operation against a key holding the wrong kind of value"),
        None => resp::integer(0),
    }
}

fn hlen(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    let Some(key) = args.first() else {
        return resp::err("wrong number of arguments");
    };
    match store.get(key).map(|e| &e.value) {
        Some(Value::Hash(map)) => resp::integer(map.len() as i64),
        Some(_) => resp::err("WRONGTYPE Operation against a key holding the wrong kind of value"),
        None => resp::integer(0),
    }
}

fn list_mut<'a>(
    store: &'a mut Store,
    key: &[u8],
    create: bool,
) -> Result<Option<&'a mut VecDeque<Vec<u8>>>, Resp> {
    if store.get(key).is_none() {
        if !create {
            return Ok(None);
        }
        store.insert(key.to_vec(), Value::List(VecDeque::new()), None);
    }
    match store.entries.get_mut(key).map(|e| &mut e.value) {
        Some(Value::List(list)) => Ok(Some(list)),
        Some(_) => Err(resp::err(
            "WRONGTYPE Operation against a key holding the wrong kind of value",
        )),
        None => Ok(None),
    }
}

fn lpush(store: &mut Store, args: &[Vec<u8>], left: bool) -> Resp {
    if args.len() < 2 {
        return resp::err("wrong number of arguments");
    }
    let key = args[0].clone();
    let values: Vec<Vec<u8>> = args[1..].to_vec();
    let list = match list_mut(store, &key, true) {
        Ok(Some(l)) => l,
        Ok(None) => return resp::integer(0),
        Err(e) => return e,
    };
    for v in values {
        if left {
            list.push_front(v);
        } else {
            list.push_back(v);
        }
    }
    resp::integer(list.len() as i64)
}

fn lpop(store: &mut Store, args: &[Vec<u8>], left: bool) -> Resp {
    let Some(key) = args.first() else {
        return resp::err("wrong number of arguments");
    };
    let count = args.get(1).and_then(|b| parse_i64(b));
    let (reply, empty) = {
        let list = match list_mut(store, key, false) {
            Ok(Some(l)) => l,
            Ok(None) => return if count.is_some() { Resp::Array(None) } else { resp::nil() },
            Err(e) => return e,
        };
        if let Some(n) = count {
            let n = n.max(0) as usize;
            let mut out = Vec::new();
            for _ in 0..n {
                let item = if left { list.pop_front() } else { list.pop_back() };
                match item {
                    Some(v) => out.push(resp::bulk(v)),
                    None => break,
                }
            }
            (Resp::Array(Some(out)), list.is_empty())
        } else {
            let item = if left { list.pop_front() } else { list.pop_back() };
            let empty = list.is_empty();
            let reply = match item {
                Some(v) => resp::bulk(v),
                None => resp::nil(),
            };
            (reply, empty)
        }
    };
    if empty {
        store.remove(key);
    }
    reply
}

fn llen(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    let Some(key) = args.first() else {
        return resp::err("wrong number of arguments");
    };
    match store.get(key).map(|e| &e.value) {
        Some(Value::List(list)) => resp::integer(list.len() as i64),
        Some(_) => resp::err("WRONGTYPE Operation against a key holding the wrong kind of value"),
        None => resp::integer(0),
    }
}

fn lrange(store: &mut Store, args: &[Vec<u8>]) -> Resp {
    if args.len() < 3 {
        return resp::err("wrong number of arguments for 'lrange' command");
    }
    let Some(start) = parse_i64(&args[1]) else {
        return resp::err("value is not an integer or out of range");
    };
    let Some(stop) = parse_i64(&args[2]) else {
        return resp::err("value is not an integer or out of range");
    };
    match store.get(&args[0]).map(|e| &e.value) {
        Some(Value::List(list)) => {
            let len = list.len() as i64;
            let start = if start < 0 { (len + start).max(0) } else { start } as usize;
            let stop = if stop < 0 { (len + stop).max(0) } else { stop } as usize;
            let mut out = Vec::new();
            for (i, v) in list.iter().enumerate() {
                if i >= start && i <= stop {
                    out.push(resp::bulk(v.clone()));
                }
            }
            Resp::Array(Some(out))
        }
        Some(_) => resp::err("WRONGTYPE Operation against a key holding the wrong kind of value"),
        None => Resp::Array(Some(Vec::new())),
    }
}

fn blpop_now(store: &mut Store, keys: &[Vec<u8>], left: bool) -> Resp {
    for key in keys {
        let ready = match store.get(key).map(|e| &e.value) {
            Some(Value::List(list)) if !list.is_empty() => true,
            Some(Value::List(_)) => false,
            Some(_) => {
                return resp::err("WRONGTYPE Operation against a key holding the wrong kind of value");
            }
            None => false,
        };
        if ready {
            let popped = lpop(store, &[key.clone()], left);
            return match popped {
                Resp::Bulk(Some(v)) => Resp::Array(Some(vec![resp::bulk(key.clone()), resp::bulk(v)])),
                other => other,
            };
        }
    }
    Resp::Array(None)
}

fn parse_i64(bytes: &[u8]) -> Option<i64> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}
