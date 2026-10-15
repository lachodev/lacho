//! Read-only files shipped with the deploy (`vfs-chunks/`). Templates,
//! migrations, fixtures. Static assets for browsers go in `static/` and are
//! served by the edge without calling the app.

use lacho_guest_io::abi;

use crate::op;

async fn ask(mode: u8, path: &str) -> Option<Vec<u8>> {
    let mut payload = Vec::with_capacity(path.len() + 1);
    payload.push(mode);
    payload.extend_from_slice(path.as_bytes());
    let (status, bytes) = op::submit(abi::OP_VFS, &payload).await;
    (status == abi::STATUS_OK).then_some(bytes)
}

/// File contents, or `None` when `path` is missing or a directory.
pub async fn read(path: &str) -> Option<Vec<u8>> {
    ask(abi::VFS_READ, path).await
}

pub async fn read_to_string(path: &str) -> Option<String> {
    String::from_utf8(read(path).await?).ok()
}

/// True for files and directories.
pub async fn exists(path: &str) -> bool {
    ask(abi::VFS_EXISTS, path).await.is_some()
}

/// Names directly under `dir`, sorted. `None` when `dir` is not a directory.
pub async fn list(dir: &str) -> Option<Vec<String>> {
    let bytes = ask(abi::VFS_LIST, dir).await?;
    let text = String::from_utf8(bytes).ok()?;
    Some(text.split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect())
}
