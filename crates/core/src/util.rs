// SPDX-License-Identifier: GPL-3.0-or-later
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

pub fn human_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{:.1}s", d.as_secs_f64()),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        3600..86400 => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
        _ => format!("{}d{:02}h", s / 86400, (s % 86400) / 3600),
    }
}

pub fn free_space(path: &Path) -> Result<u64> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: zeroed POD out-struct.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid NUL-terminated path and a properly sized out-struct.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error()).context("statvfs");
    }
    #[allow(clippy::unnecessary_cast)]
    Ok(st.f_bavail as u64 * st.f_frsize as u64)
}

pub fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set"))
}

/// iCloud Drive's local folder on macOS.
pub fn default_icloud_root() -> Result<PathBuf> {
    Ok(home()?.join("Library/Mobile Documents/com~apple~CloudDocs"))
}

/// Where we keep journals and app settings. The folder of the old name
/// ("iCloud Backpack") is moved here on first use.
pub fn state_dir() -> Result<PathBuf> {
    let (new, old) = if cfg!(target_os = "macos") {
        let base = home()?.join("Library/Application Support");
        (base.join("iBindle"), base.join("iCloud Backpack"))
    } else {
        let base = home()?.join(".local/state");
        (base.join("ibindle"), base.join("icloud-backpack"))
    };
    if !new.exists() && old.is_dir() {
        let _ = std::fs::rename(&old, &new);
    }
    Ok(new)
}

/// FNV-1a; names journal files after (job kind, target, source).
pub fn short_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

pub fn journal_path(kind: &str, target: &str, source: &Path) -> Result<PathBuf> {
    Ok(state_dir()?.join(format!(
        "journal-{kind}-{}.txt",
        short_hash(&format!("{target}\n{}", source.display()))
    )))
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buffer and length are valid.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return "unknown".into();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// Kind of filesystem a destination folder lives on; decides which file
/// names and sizes it can hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsKind {
    Fat32,
    ExFat,
    Smb,
    Other,
}

impl FsKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "fat32" | "fat" | "msdos" | "vfat" => Some(Self::Fat32),
            "exfat" => Some(Self::ExFat),
            "smb" | "smbfs" | "cifs" => Some(Self::Smb),
            "other" | "apfs" | "hfs" | "ext4" => Some(Self::Other),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Fat32 => "FAT32",
            Self::ExFat => "exFAT",
            Self::Smb => "SMB share",
            Self::Other => "regular",
        }
    }
}

#[cfg(target_os = "macos")]
pub fn fs_kind(path: &Path) -> Result<FsKind> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: zeroed POD out-struct.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid NUL-terminated path and a properly sized out-struct.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error()).context("statfs");
    }
    let name: Vec<u8> = st
        .f_fstypename
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    Ok(match String::from_utf8_lossy(&name).as_ref() {
        "msdos" => FsKind::Fat32,
        "exfat" => FsKind::ExFat,
        "smbfs" => FsKind::Smb,
        _ => FsKind::Other,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn fs_kind(path: &Path) -> Result<FsKind> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: zeroed POD out-struct.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid NUL-terminated path and a properly sized out-struct.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error()).context("statfs");
    }
    #[allow(clippy::unnecessary_cast)]
    Ok(match st.f_type as i64 {
        0x4d44 => FsKind::Fat32,
        0x2011_BAB0 => FsKind::ExFat,
        0xFF53_4D42 | 0xFE53_4D42 | 0x517B => FsKind::Smb,
        _ => FsKind::Other,
    })
}

/// Local date and time for logs, e.g. "2026-12-19 22:46:01".
pub fn timestamp() -> String {
    rustic_core::jiff::Zoned::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// An exclusive lock held for as long as this value lives (flock on a file).
/// Released automatically when the process exits, even after a crash.
pub struct ProcessLock {
    _file: std::fs::File,
}

impl ProcessLock {
    /// Takes the lock or fails immediately if another process holds it.
    pub fn try_acquire(path: &Path, what: &str) -> Result<Self> {
        use std::os::fd::AsRawFd;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .with_context(|| format!("open lock file {}", path.display()))?;
        // SAFETY: valid open file descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Err(anyhow!(AlreadyRunning(what.to_string())));
            }
            return Err(err).context("flock");
        }
        Ok(Self { _file: file })
    }
}

/// Returned when a lock is held by another process.
#[derive(Debug)]
pub struct AlreadyRunning(pub String);

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is already running in another window or app", self.0)
    }
}

impl std::error::Error for AlreadyRunning {}
