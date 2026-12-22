// SPDX-License-Identifier: GPL-3.0-or-later
//! Closing SSH connections. The SFTP library starts a background `ssh` process
//! per connection and never ends it: they would pile up with every backup.
//! They are controlled through sockets, which we keep in a folder of our own,
//! so that we can end exactly the ones we started.

use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

const PREFIX: &str = "ibindle-ssh-";

static DIR: OnceLock<PathBuf> = OnceLock::new();
static IN_USE: AtomicUsize = AtomicUsize::new(0);

/// Call once at the start of `main`.
///
/// # Safety
///
/// No other thread may be running: this changes an environment variable.
pub unsafe fn init() {
    // Not in Application Support: a socket's path is limited to 104 bytes.
    let base = Path::new("/tmp");
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    // Connections of runs that were killed.
    for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let name = e.file_name();
        let pid = name
            .to_str()
            .and_then(|n| n.strip_prefix(PREFIX)?.parse::<i32>().ok());
        if let Some(pid) = pid
            && e.metadata().is_ok_and(|m| m.is_dir() && m.uid() == me)
            // SAFETY: signal 0 only checks whether the process exists.
            && unsafe { libc::kill(pid, 0) } != 0
        {
            close_all(&e.path());
            let _ = std::fs::remove_dir(e.path());
        }
    }
    let dir = base.join(format!("{PREFIX}{}", std::process::id()));
    // Fails if it exists: nobody else can have prepared it for us.
    if std::fs::DirBuilder::new().mode(0o700).create(&dir).is_ok() {
        // The library puts its sockets here.
        // SAFETY: the caller guarantees that this is the only thread.
        unsafe { std::env::set_var("XDG_STATE_HOME", &dir) };
        let _ = DIR.set(dir);
    }
}

/// Removes our folder; call at the end of `main`.
pub fn finish() {
    if let Some(dir) = DIR.get() {
        close_all(dir);
        let _ = std::fs::remove_dir(dir);
    }
}

/// While any of these exists the connections stay open; the last one closes them.
pub(crate) struct InUse;

impl InUse {
    pub fn new() -> Self {
        IN_USE.fetch_add(1, Ordering::SeqCst);
        InUse
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        if IN_USE.fetch_sub(1, Ordering::SeqCst) == 1
            && let Some(dir) = DIR.get()
        {
            close_all(dir);
        }
    }
}

fn close_all(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let _ = Command::new("ssh")
            .arg("-S")
            .arg(e.path().join("master"))
            .args(["-O", "exit", "ibindle"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(e.path());
    }
}
