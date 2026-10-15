//! The app's SQLite database (`sqlite` addon). Durable on disk, WAL mode.
//!
//! ```ignore
//! use lacho_sdk::sqlite;
//! sqlite::execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)", &[]).await?;
//! sqlite::execute("INSERT INTO notes (body) VALUES (?)", &["hi".into()]).await?;
//! let rows = sqlite::query("SELECT id, body FROM notes WHERE id > ?", &[0.into()]).await?;
//! for row in rows.iter() {
//!     let body: &str = row.get("body").and_then(|v| v.as_str()).unwrap_or("");
//! }
//! ```

use lacho_addon_protocol::Value as Wire;

use crate::addon::{self, field, AddonError};

const KIND: &str = "sqlite";

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Integer(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Real(n) => Some(*n),
            Value::Integer(n) => Some(*n as f64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Text(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Blob(b) => Some(b),
            Value::Text(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    fn to_wire(&self) -> Wire {
        match self {
            Value::Null => Wire::Null,
            Value::Integer(n) => Wire::Integer(*n),
            Value::Real(n) => Wire::Real(*n),
            Value::Text(s) => Wire::Text(s.as_bytes().to_vec()),
            Value::Blob(b) => Wire::Bytes(b.clone()),
        }
    }

    fn from_wire(w: &Wire) -> Self {
        match w {
            Wire::Null => Value::Null,
            Wire::Bool(b) => Value::Integer(*b as i64),
            Wire::Integer(n) => Value::Integer(*n),
            Wire::Real(n) => Value::Real(*n),
            Wire::Text(b) => Value::Text(String::from_utf8_lossy(b).into_owned()),
            Wire::Bytes(b) => Value::Blob(b.clone()),
            Wire::List(_) | Wire::Map(_) => Value::Null,
        }
    }
}

macro_rules! from_int {
    ($($t:ty),*) => {$(
        impl From<$t> for Value {
            fn from(n: $t) -> Self { Value::Integer(n as i64) }
        }
    )*};
}
from_int!(i8, i16, i32, i64, u8, u16, u32, bool);

impl From<f64> for Value {
    fn from(n: f64) -> Self {
        Value::Real(n)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::Text(s.to_string())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::Text(s)
    }
}

impl From<Vec<u8>> for Value {
    fn from(b: Vec<u8>) -> Self {
        Value::Blob(b)
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map(Into::into).unwrap_or(Value::Null)
    }
}

/// Result of one statement.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    /// Rows changed by an INSERT/UPDATE/DELETE.
    pub changes: i64,
    pub last_insert_rowid: i64,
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
}

#[derive(Clone, Copy, Debug)]
pub struct Row<'a> {
    columns: &'a [String],
    values: &'a [Value],
}

impl<'a> Row<'a> {
    pub fn get(&self, column: &str) -> Option<&'a Value> {
        let i = self.columns.iter().position(|c| c == column)?;
        self.values.get(i)
    }

    pub fn at(&self, index: usize) -> Option<&'a Value> {
        self.values.get(index)
    }

    pub fn values(&self) -> &'a [Value] {
        self.values
    }
}

/// Run one statement with `?` parameters. Works for reads and writes.
pub async fn query(sql: &str, params: &[Value]) -> Result<Rows, AddonError> {
    let reply = addon::call(
        KIND,
        "exec",
        addon::map(vec![
            ("sql", Wire::Text(sql.as_bytes().to_vec())),
            ("params", Wire::List(params.iter().map(Value::to_wire).collect())),
        ]),
    )
    .await?;
    decode_rows(&reply)
}

/// Same as [`query`]; reads better for writes.
pub async fn execute(sql: &str, params: &[Value]) -> Result<Rows, AddonError> {
    query(sql, params).await
}

/// Run several `;`-separated statements without parameters (migrations).
pub async fn execute_batch(sql: &str) -> Result<(), AddonError> {
    query(sql, &[]).await.map(|_| ())
}

fn decode_rows(v: &Wire) -> Result<Rows, AddonError> {
    let list = |name: &str| -> Result<&Vec<Wire>, AddonError> {
        match field(v, name) {
            Some(Wire::List(items)) => Ok(items),
            _ => Err(AddonError::Protocol(format!("sqlite reply has no `{name}` list"))),
        }
    };
    let int = |name: &str| match field(v, name) {
        Some(Wire::Integer(n)) => *n,
        _ => 0,
    };
    let columns = list("columns")?
        .iter()
        .map(|c| match c {
            Wire::Text(b) => String::from_utf8_lossy(b).into_owned(),
            _ => String::new(),
        })
        .collect();
    let rows = list("rows")?
        .iter()
        .map(|row| match row {
            Wire::List(cells) => cells.iter().map(Value::from_wire).collect(),
            _ => Vec::new(),
        })
        .collect();
    Ok(Rows {
        columns,
        rows,
        changes: int("changes"),
        last_insert_rowid: int("last_insert_rowid"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_addon_reply() {
        let reply = addon::map(vec![
            (
                "columns",
                Wire::List(vec![Wire::Text(b"id".to_vec()), Wire::Text(b"body".to_vec())]),
            ),
            (
                "rows",
                Wire::List(vec![Wire::List(vec![Wire::Integer(1), Wire::Text(b"hi".to_vec())])]),
            ),
            ("changes", Wire::Integer(0)),
            ("last_insert_rowid", Wire::Integer(0)),
        ]);
        let rows = decode_rows(&reply).unwrap();
        let row = rows.first().unwrap();
        assert_eq!(row.get("id").and_then(Value::as_i64), Some(1));
        assert_eq!(row.get("body").and_then(Value::as_str), Some("hi"));
        assert!(row.get("missing").is_none());
    }

    #[test]
    fn params_convert() {
        let p: Vec<Value> = vec![1.into(), "x".into(), None::<i64>.into(), 2.5.into(), true.into()];
        assert_eq!(p[2], Value::Null);
        assert_eq!(p[4], Value::Integer(1));
    }
}
