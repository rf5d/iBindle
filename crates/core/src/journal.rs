// SPDX-License-Identifier: GPL-3.0-or-later
//! The journal: files we downloaded (or started to) and have not returned to
//! iCloud yet. After a crash the next run reads it and evicts the leftovers.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::Result;

/// Files listed in the journal (empty if there is none). Entries end with a
/// NUL byte; journals written before v0.5 had one path per line.
pub fn read(path: &Path) -> Vec<PathBuf> {
    let data = std::fs::read(path).unwrap_or_default();
    let sep = if data.contains(&0) { 0 } else { b'\n' };
    data.split(|b| *b == sep)
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(OsStr::from_bytes(p)))
        .collect()
}

pub fn write(path: &Path, files: &[PathBuf]) -> Result<()> {
    let mut data = vec![];
    for p in files {
        data.extend_from_slice(p.as_os_str().as_bytes());
        data.push(0);
    }
    crate::util::write_atomic(path, &data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_odd_names_and_reads_the_old_format() {
        let p = std::env::temp_dir().join(format!("ibindle-journal-{}", std::process::id()));
        // "Icon\r" is what macOS calls a folder's custom icon.
        let files = [PathBuf::from("/a/Icon\r"), PathBuf::from("/a/two\nlines")];
        write(&p, &files).unwrap();
        assert_eq!(read(&p), files);
        std::fs::write(&p, "/a/x\n/b/й\n").unwrap();
        assert_eq!(read(&p), [PathBuf::from("/a/x"), PathBuf::from("/b/й")]);
        let _ = std::fs::remove_file(&p);
    }
}
