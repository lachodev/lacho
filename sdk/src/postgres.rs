//! The app's Postgres database (`postgres` addon).
//!
//! Values travel in Postgres text format: every cell is `Option<String>`
//! (`None` is SQL NULL). Parameters are `$1, $2, ...`.
//!
//! ```ignore
//! use lacho_sdk::postgres;
//! postgres::execute("INSERT INTO notes (body) VALUES ($1)", &[Some("hi")]).await?;
//! let rows = postgres::query("SELECT id, body FROM notes WHERE id > $1", &[Some("0")]).await?;
//! let body = rows.first().and_then(|r| r.get("body"));
//! ```

use lacho_addon_protocol::Value as Wire;

use crate::addon::{self, AddonError};

const KIND: &str = "postgres";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// Command tag of the last statement, e.g. `INSERT 0 1`.
    pub command: String,
}

impl Rows {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = Row<'_>> {
        self.rows.iter().map(move |values| Row {
            columns: &self.columns,
            values,
        })
    }

    pub fn first(&self) -> Option<Row<'_>> {
        self.iter().next()
    }

    /// Rows affected, from the command tag (`UPDATE 3` → 3).
    pub fn affected(&self) -> u64 {
        self.command
            .rsplit(' ')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Row<'a> {
    columns: &'a [String],
    values: &'a [Option<String>],
}

impl<'a> Row<'a> {
    /// Text value of `column`. `None` for NULL or an unknown column.
    pub fn get(&self, column: &str) -> Option<&'a str> {
        let i = self.columns.iter().position(|c| c == column)?;
        self.values.get(i)?.as_deref()
    }

    pub fn at(&self, index: usize) -> Option<&'a str> {
        self.values.get(index)?.as_deref()
    }

    pub fn parse<T: std::str::FromStr>(&self, column: &str) -> Option<T> {
        self.get(column)?.parse().ok()
    }

    /// `t` / `f` booleans.
    pub fn bool(&self, column: &str) -> Option<bool> {
        match self.get(column)? {
            "t" | "true" => Some(true),
            "f" | "false" => Some(false),
            _ => None,
        }
    }
}

/// Run one statement with `$n` parameters.
pub async fn query(sql: &str, params: &[Option<&str>]) -> Result<Rows, AddonError> {
    let bytes = wire(&extended_query(sql, params)).await?;
    decode(&bytes)
}

pub async fn execute(sql: &str, params: &[Option<&str>]) -> Result<Rows, AddonError> {
    query(sql, params).await
}

/// Run `;`-separated statements without parameters (migrations).
/// Returns the rows of the last statement that produced any.
pub async fn execute_batch(sql: &str) -> Result<Rows, AddonError> {
    let reply = addon::call(
        KIND,
        "sql",
        addon::map(vec![("sql", Wire::Text(sql.as_bytes().to_vec()))]),
    )
    .await?;
    match reply {
        Wire::Bytes(bytes) => decode(&bytes),
        _ => Err(AddonError::Protocol("postgres reply is not bytes".into())),
    }
}

async fn wire(frontend: &[u8]) -> Result<Vec<u8>, AddonError> {
    match addon::call(
        KIND,
        "wire",
        addon::map(vec![("bytes", Wire::Bytes(frontend.to_vec()))]),
    )
    .await?
    {
        Wire::Bytes(bytes) => Ok(bytes),
        _ => Err(AddonError::Protocol("postgres reply is not bytes".into())),
    }
}

fn message(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(body);
}

/// Parse + Bind + Describe + Execute + Sync on the unnamed statement/portal.
fn extended_query(sql: &str, params: &[Option<&str>]) -> Vec<u8> {
    let mut out = Vec::new();

    let mut parse = Vec::new();
    parse.push(0); // unnamed statement
    parse.extend_from_slice(sql.as_bytes());
    parse.push(0);
    parse.extend_from_slice(&0u16.to_be_bytes()); // infer parameter types
    message(&mut out, b'P', &parse);

    let mut bind = Vec::new();
    bind.push(0); // unnamed portal
    bind.push(0); // unnamed statement
    bind.extend_from_slice(&0u16.to_be_bytes()); // all params text
    bind.extend_from_slice(&(params.len() as u16).to_be_bytes());
    for p in params {
        match p {
            None => bind.extend_from_slice(&(-1i32).to_be_bytes()),
            Some(v) => {
                bind.extend_from_slice(&(v.len() as i32).to_be_bytes());
                bind.extend_from_slice(v.as_bytes());
            }
        }
    }
    bind.extend_from_slice(&0u16.to_be_bytes()); // all results text
    message(&mut out, b'B', &bind);

    message(&mut out, b'D', b"P\0");
    let mut exec = vec![0u8];
    exec.extend_from_slice(&0u32.to_be_bytes()); // no row limit
    message(&mut out, b'E', &exec);
    message(&mut out, b'S', &[]);
    out
}

fn decode(bytes: &[u8]) -> Result<Rows, AddonError> {
    let mut out = Rows::default();
    let mut error: Option<String> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 5 > bytes.len() {
            return Err(AddonError::Protocol("truncated backend message".into()));
        }
        let tag = bytes[i];
        let len = u32::from_be_bytes(bytes[i + 1..i + 5].try_into().unwrap()) as usize;
        if len < 4 || i + 1 + len > bytes.len() {
            return Err(AddonError::Protocol("truncated backend message".into()));
        }
        let body = &bytes[i + 5..i + 1 + len];
        match tag {
            b'T' => {
                out.columns = row_description(body)?;
                out.rows.clear();
            }
            b'D' => out.rows.push(data_row(body)?),
            b'C' => out.command = cstr(body),
            b'E' => error = Some(error_text(body)),
            _ => {}
        }
        i += 1 + len;
    }
    match error {
        Some(e) => Err(AddonError::Failed(e)),
        None => Ok(out),
    }
}

fn row_description(body: &[u8]) -> Result<Vec<String>, AddonError> {
    let short = || AddonError::Protocol("short RowDescription".into());
    let n = u16::from_be_bytes(body.get(0..2).ok_or_else(short)?.try_into().unwrap()) as usize;
    let mut i = 2;
    let mut names = Vec::with_capacity(n);
    for _ in 0..n {
        let end = body.get(i..).and_then(|r| r.iter().position(|&b| b == 0)).ok_or_else(short)?;
        names.push(String::from_utf8_lossy(&body[i..i + end]).into_owned());
        i += end + 1 + 18;
        if i > body.len() {
            return Err(short());
        }
    }
    Ok(names)
}

fn data_row(body: &[u8]) -> Result<Vec<Option<String>>, AddonError> {
    let short = || AddonError::Protocol("short DataRow".into());
    let n = u16::from_be_bytes(body.get(0..2).ok_or_else(short)?.try_into().unwrap()) as usize;
    let mut i = 2;
    let mut cells = Vec::with_capacity(n);
    for _ in 0..n {
        let len = i32::from_be_bytes(body.get(i..i + 4).ok_or_else(short)?.try_into().unwrap());
        i += 4;
        if len < 0 {
            cells.push(None);
            continue;
        }
        let cell = body.get(i..i + len as usize).ok_or_else(short)?;
        cells.push(Some(String::from_utf8_lossy(cell).into_owned()));
        i += len as usize;
    }
    Ok(cells)
}

fn error_text(body: &[u8]) -> String {
    let mut message = String::new();
    let mut code = String::new();
    let mut i = 0;
    while i < body.len() && body[i] != 0 {
        let typ = body[i];
        i += 1;
        let Some(end) = body[i..].iter().position(|&b| b == 0) else {
            break;
        };
        let value = String::from_utf8_lossy(&body[i..i + end]).into_owned();
        i += end + 1;
        match typ {
            b'M' => message = value,
            b'C' => code = value,
            _ => {}
        }
    }
    match (code.is_empty(), message.is_empty()) {
        (true, _) => message,
        (false, true) => code,
        (false, false) => format!("{code}: {message}"),
    }
}

fn cstr(body: &[u8]) -> String {
    let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
    String::from_utf8_lossy(&body[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        message(&mut out, tag, body);
        out
    }

    fn field(name: &str) -> Vec<u8> {
        let mut f = name.as_bytes().to_vec();
        f.push(0);
        f.extend_from_slice(&[0u8; 18]);
        f
    }

    #[test]
    fn decodes_rows_nulls_and_tag() {
        let mut t = 2u16.to_be_bytes().to_vec();
        t.extend(field("id"));
        t.extend(field("note"));
        let mut d = 2u16.to_be_bytes().to_vec();
        d.extend(1i32.to_be_bytes());
        d.push(b'7');
        d.extend((-1i32).to_be_bytes());
        let mut stream = msg(b'1', &[]);
        stream.extend(msg(b'2', &[]));
        stream.extend(msg(b'T', &t));
        stream.extend(msg(b'D', &d));
        stream.extend(msg(b'C', b"SELECT 1\0"));
        stream.extend(msg(b'Z', b"I"));
        let rows = decode(&stream).unwrap();
        assert_eq!(rows.columns, vec!["id", "note"]);
        let row = rows.first().unwrap();
        assert_eq!(row.parse::<i64>("id"), Some(7));
        assert_eq!(row.get("note"), None);
        assert_eq!(rows.affected(), 1);
    }

    #[test]
    fn error_response_is_failed() {
        let stream = msg(b'E', b"SERROR\0C42P01\0Mrelation \"x\" does not exist\0\0");
        assert_eq!(
            decode(&stream),
            Err(AddonError::Failed("42P01: relation \"x\" does not exist".into()))
        );
    }

    #[test]
    fn extended_query_frames_params() {
        let q = extended_query("SELECT $1, $2", &[Some("a"), None]);
        let tags: Vec<u8> = {
            let mut tags = Vec::new();
            let mut i = 0;
            while i < q.len() {
                tags.push(q[i]);
                let len = u32::from_be_bytes(q[i + 1..i + 5].try_into().unwrap()) as usize;
                i += 1 + len;
            }
            tags
        };
        assert_eq!(tags, b"PBDES");
    }
}
