//! Uploaded project archives (`.tar.gz` or `.tar`).

use std::io::{Cursor, Read};
use std::path::{Component, Path};

use anyhow::Context;

pub const MAX_UNPACKED_BYTES: u64 = 2 << 30;
pub const MAX_ENTRIES: usize = 200_000;

/// Unpack into `dest` (created). Only regular files and directories; nothing
/// may land outside `dest`. Returns the number of files.
pub fn unpack(bytes: &[u8], dest: &Path) -> anyhow::Result<usize> {
    std::fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;
    let reader: Box<dyn Read> = if bytes.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::GzDecoder::new(Cursor::new(bytes)))
    } else {
        Box::new(Cursor::new(bytes))
    };
    let mut archive = tar::Archive::new(reader);
    let (mut files, mut entries, mut total) = (0usize, 0usize, 0u64);
    for entry in archive.entries().context("read archive")? {
        let mut entry = entry.context("read archive entry")?;
        entries += 1;
        if entries > MAX_ENTRIES {
            anyhow::bail!("archive has more than {MAX_ENTRIES} entries");
        }
        let path = entry.path().context("entry path")?.into_owned();
        if path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            anyhow::bail!("entry {} escapes the archive root", path.display());
        }
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            std::fs::create_dir_all(dest.join(&path))?;
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        total += entry.header().size().unwrap_or(0);
        if total > MAX_UNPACKED_BYTES {
            anyhow::bail!("archive unpacks to more than {} bytes", MAX_UNPACKED_BYTES);
        }
        if !entry
            .unpack_in(dest)
            .with_context(|| format!("unpack {}", path.display()))?
        {
            anyhow::bail!("entry {} escapes the archive root", path.display());
        }
        files += 1;
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (path, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            b.append_data(&mut h, path, *data).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn unpacks_files_and_rejects_escapes() {
        let dir = std::env::temp_dir().join(format!("lacho-archive-{}", uuid::Uuid::new_v4()));
        let ok = tar_gz(&[("dist/index.html", b"hi"), ("guest.wasm", b"\0asm")]);
        assert_eq!(unpack(&ok, &dir).unwrap(), 2);
        assert_eq!(std::fs::read(dir.join("dist/index.html")).unwrap(), b"hi");

        let mut raw = Vec::new();
        {
            let mut b = tar::Builder::new(&mut raw);
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_entry_type(tar::EntryType::Regular);
            h.as_old_mut().name[..9].copy_from_slice(b"../evil\0\0");
            h.set_cksum();
            b.append(&h, &b"x"[..]).unwrap();
            b.finish().unwrap();
        }
        let bad = dir.join("bad");
        assert!(unpack(&raw, &bad).is_err());
        assert!(!dir.join("evil").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
