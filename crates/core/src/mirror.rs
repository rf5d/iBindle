// SPDX-License-Identifier: GPL-3.0-or-later
//! One-way mirror: iCloud Drive -> an ordinary folder (external disk, flash
//! drive, SMB share) that can be browsed in Finder. Nothing is ever written to
//! the source.
//!
//! What happens to files that disappear from (or are overwritten in) iCloud is
//! decided by a `DeletedPolicy` the user MUST choose explicitly the first time
//! a destination is used; it is stored in the destination itself.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::cloud::Cloud;
use crate::fetch::{DlEvent, Eta, Evictor, download_each};
use crate::journal;
use crate::report::{Cancel, Phase, Progress, Reporter};
use crate::util::{
    FsKind, flush_ordered, free_space, fs_kind, human, human_duration, is_junk, nfc, write_atomic,
};

/// Folder inside the destination that holds removed and replaced files.
pub const ARCHIVE_DIR: &str = "_Archive";
/// The archive folder's name in mirrors made before v0.4 (kept if it exists).
pub const LEGACY_ARCHIVE_DIR: &str = "_Архив";

/// The archive folder of a mirror: the old-named one if the mirror has it.
pub fn archive_dir(dest: &Path) -> PathBuf {
    let old = dest.join(LEGACY_ARCHIVE_DIR);
    if old.is_dir() {
        old
    } else {
        dest.join(ARCHIVE_DIR)
    }
}

/// Folder inside the destination with our settings.
pub const META_DIR: &str = ".ibindle";
/// The same folder under the project's old name; renamed to META_DIR on first use.
const LEGACY_META_DIR: &str = ".icloud-backpack";

/// `dest/.ibindle`, moving the old-named folder there if needed.
fn meta_dir(dest: &Path) -> PathBuf {
    let new = dest.join(META_DIR);
    let old = dest.join(LEGACY_META_DIR);
    if !new.exists() && old.is_dir() {
        let _ = fs::rename(&old, &new);
    }
    new
}
const SETTINGS_FILE: &str = "mirror.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeletedPolicy {
    /// Move removed/replaced files to `_Archive/<date>/`, delete them after `days`.
    Archive { days: u32 },
    /// Move removed/replaced files to `_Archive/<date>/` and never delete them.
    Keep,
    /// Delete removed files and overwrite replaced ones immediately.
    Delete,
}

impl DeletedPolicy {
    pub fn describe(&self) -> String {
        match self {
            Self::Archive { days } => format!("archive for {days} days"),
            Self::Keep => "archive forever".into(),
            Self::Delete => "delete immediately".into(),
        }
    }
}

/// Shown before the user picks a policy (the command-line tool).
pub const POLICY_EXPLANATION_EN: &str = "\
What should happen to files that disappear from iCloud or are overwritten there?

The mirror follows iCloud. If you (or someone with access to your iCloud, or a sync
glitch) delete a file in iCloud, it disappears from the copy on the next run too. Then
the copy no longer protects against deletion, which is the main reason to back up.

Options:
  • Archive for N days (recommended). Deleted files and old versions of overwritten
    ones are moved to \"_Archive/<date>/\" inside the copy and removed for good after
    N days. You have N days to notice a mistake.
  • Keep forever. The same, but the archive is never cleaned up. The safest choice;
    the copy keeps growing.
  • Delete right away. The copy is exactly like iCloud. An accidental deletion in
    iCloud destroys the copy on the next run as well.";

/// The same in Russian (the app shows the one for the system language).
pub const POLICY_EXPLANATION: &str = "\
Что делать с файлами, которые исчезли из iCloud или были там перезаписаны?

Зеркало повторяет iCloud. Если вы (или кто-то с доступом к вашему iCloud, или сбой
синхронизации) удалите файл в iCloud, при следующем запуске зеркала он исчезнет и
из копии. Тогда копия перестаёт защищать от удаления — а это главная причина
делать бэкап.

Варианты:
  • Архив на N дней (рекомендуется). Удалённые и старые версии перезаписанных
    файлов переносятся в папку «_Archive/<дата>/» внутри копии и окончательно
    удаляются через N дней. У вас есть N дней, чтобы заметить ошибку.
  • Хранить всегда. То же, но архив никогда не очищается. Самый безопасный
    вариант; место на диске со временем растёт.
  • Удалять сразу. Копия в точности повторяет iCloud. Случайное удаление в iCloud
    при следующем запуске уничтожит и копию.";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MirrorSettings {
    pub version: u32,
    pub deleted: DeletedPolicy,
    pub source: PathBuf,
}

/// Returned (inside anyhow) when a destination has no policy yet and none was given.
#[derive(Debug)]
pub struct PolicyRequired;

impl std::fmt::Display for PolicyRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("choose what happens to deleted files before the first mirror run")
    }
}

impl std::error::Error for PolicyRequired {}

pub fn load_settings(dest: &Path) -> Result<Option<MirrorSettings>> {
    let p = meta_dir(dest).join(SETTINGS_FILE);
    match fs::read_to_string(&p) {
        Ok(s) => Ok(Some(
            serde_json::from_str(&s).with_context(|| format!("parse {}", p.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

pub fn save_settings(dest: &Path, s: &MirrorSettings) -> Result<()> {
    let dir = meta_dir(dest);
    write_atomic(
        &dir.join(SETTINGS_FILE),
        serde_json::to_string_pretty(s)?.as_bytes(),
    )
}

#[derive(Clone, Debug)]
pub struct MirrorConfig {
    pub source: PathBuf,
    pub dest: PathBuf,
    /// Policy chosen now (required on first use of a destination; must match
    /// the stored one later unless `change_policy` is set).
    pub policy: Option<DeletedPolicy>,
    pub change_policy: bool,
    pub parallel: usize,
    pub batch_files: usize,
    /// Downloads are planned in chunks of at most this many bytes (or one
    /// bigger file), each needing that much free space on this Mac.
    pub batch_bytes: u64,
    pub min_free: u64,
    pub timeout: Duration,
    pub journal: PathBuf,
    pub dry_run: bool,
    /// Pretend the destination is this filesystem (testing).
    pub assume_fs: Option<FsKind>,
}

impl MirrorConfig {
    pub fn new(source: PathBuf, dest: PathBuf, journal: PathBuf) -> Self {
        Self {
            source,
            dest,
            policy: None,
            change_policy: false,
            parallel: 12,
            batch_files: 300,
            batch_bytes: 2 * 1024 * 1024 * 1024,
            min_free: 5 * 1024 * 1024 * 1024,
            timeout: Duration::from_secs(900),
            journal,
            dry_run: false,
            assume_fs: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct MirrorOutcome {
    pub copied: u64,
    pub copied_bytes: u64,
    pub archived: u64,
    pub deleted: u64,
    pub purged_archive_days: u64,
    pub problems: Vec<(PathBuf, String)>,
    pub failed: Vec<(PathBuf, String)>,
    pub stopped: bool,
    /// Files (and their bytes) of this run not copied: left after a stop, or
    /// failed to download.
    pub not_copied: u64,
    pub not_copied_bytes: u64,
    /// Files the copy should hold (the source minus skipped items): with
    /// `not_copied`, how complete the copy is after this run.
    pub source_files: u64,
}

#[derive(Clone, Copy, Debug)]
struct SrcFile {
    size: u64,
    mtime: SystemTime,
    dataless: bool,
}

/// What a folder contains, by path relative to it.
#[derive(Default)]
struct Listing {
    files: HashMap<PathBuf, SrcFile>,
    dirs: Vec<PathBuf>,
    /// Symbolic links and other things that are neither files nor folders.
    other: Vec<PathBuf>,
}

/// Temporary files of a copy in progress: hidden, short (a long file name
/// plus a suffix would exceed the 255 character limit), recognizable.
const TMP_PREFIX: &str = ".ibindle-tmp-";
/// How they were named before v0.5: ".<name>.ibindle-tmp".
const LEGACY_TMP_SUFFIX: &str = ".ibindle-tmp";

/// Two names that the destination cannot tell apart have the same key: macOS
/// disks and shares usually ignore letter case and Unicode composition ("й"
/// written as one character or as "и" plus a mark). HFS+ and SMB even list a
/// name in another composition than it was written in; compared byte by byte,
/// such a file would look new in iCloud and gone from it at the same time.
fn key_of(rel: &Path, exact: bool) -> PathBuf {
    if exact {
        return rel.to_path_buf();
    }
    match rel.to_str() {
        Some(s) => PathBuf::from(nfc(s).to_lowercase()),
        None => rel.to_path_buf(),
    }
}

/// Characters FAT32 and exFAT cannot store in names.
fn bad_name_reason(name: &str, fs: FsKind) -> Option<String> {
    if !matches!(fs, FsKind::Fat32 | FsKind::ExFat | FsKind::Smb) {
        return None;
    }
    if let Some(c) = name
        .chars()
        .find(|c| "\"*:<>?\\|".contains(*c) || (*c as u32) < 0x20)
    {
        return Some(format!("name contains {c:?}, not allowed on {}", fs.name()));
    }
    if matches!(fs, FsKind::Fat32 | FsKind::Smb) && (name.ends_with('.') || name.ends_with(' ')) {
        return Some(format!(
            "name ends with a dot or space, not allowed on {}",
            fs.name()
        ));
    }
    None
}

fn same_mtime(a: SystemTime, b: SystemTime, fs: FsKind) -> bool {
    let d = match a.duration_since(b) {
        Ok(d) => d,
        Err(e) => e.duration(),
    };
    // FAT stores times with 2 s precision, exFAT/SMB with ~10 ms; leave margin.
    let tol = match fs {
        FsKind::Fat32 => Duration::from_secs(2),
        FsKind::ExFat | FsKind::Smb => Duration::from_secs(1),
        FsKind::Other => Duration::from_millis(1),
    };
    d <= tol
}

fn today() -> String {
    rustic_core::jiff::Zoned::now()
        .strftime("%Y-%m-%d")
        .to_string()
}

/// Our own folders at the top of the destination (in any letter case).
fn is_ours(rel: &Path) -> bool {
    let Some(first) = rel.components().next() else {
        return false;
    };
    let first = first.as_os_str().to_string_lossy();
    let first = nfc(&first).to_lowercase();
    [ARCHIVE_DIR, LEGACY_ARCHIVE_DIR, META_DIR, LEGACY_META_DIR]
        .iter()
        .any(|n| n.to_lowercase() == first)
}

/// Lists everything under `root` (lstat only, never downloads).
fn walk_files(root: &Path, cloud: Option<&dyn Cloud>) -> Result<Listing> {
    let mut out = Listing::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = fs::read_dir(&dir).with_context(|| format!("list {}", dir.display()))?;
        for entry in rd {
            let entry = entry?;
            let path = entry.path();
            if is_junk(root, &path) {
                continue;
            }
            let rel = path.strip_prefix(root)?.to_path_buf();
            // Our folders in the copy; the same names in iCloud are reported
            // by the caller.
            if cloud.is_none() && is_ours(&rel) {
                continue;
            }
            let meta = entry.metadata()?;
            if meta.is_dir() {
                out.dirs.push(rel);
                stack.push(path);
            } else if meta.is_file() {
                let file = SrcFile {
                    size: meta.len(),
                    mtime: meta.modified()?,
                    dataless: cloud.is_some_and(|c| c.is_dataless(&path, &meta)),
                };
                out.files.insert(rel, file);
            } else {
                out.other.push(rel);
            }
        }
    }
    Ok(out)
}

/// Half-copied files left by a run that was killed.
fn is_stale_tmp(rel: &Path) -> bool {
    rel.file_name().is_some_and(|n| {
        let n = n.to_string_lossy();
        n.starts_with(TMP_PREFIX) || (n.starts_with('.') && n.ends_with(LEGACY_TMP_SUFFIX))
    })
}

/// Moves `dest/rel` into the archive (keeping its folder structure).
fn archive_file(dest: &Path, rel: &Path, day: &str) -> Result<()> {
    let target = archive_dir(dest).join(day).join(rel);
    fs::create_dir_all(target.parent().unwrap())?;
    let target = if target.exists() {
        // Same file archived twice on one day: keep both.
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_secs();
        let name = format!(
            "{} ({stamp})",
            target.file_name().unwrap().to_string_lossy()
        );
        target.with_file_name(name)
    } else {
        target
    };
    fs::rename(dest.join(rel), &target)
        .with_context(|| format!("move {} to the archive", rel.display()))
}

/// Copies one file next to its final place, with the given modification time.
/// Returns the temporary file and the bytes copied; the caller renames it.
fn copy_to_tmp(
    src: &Path,
    dst: &Path,
    mtime: SystemTime,
    buf: &mut [u8],
    cancel: &Cancel,
) -> Result<(PathBuf, u64)> {
    let dir = dst.parent().context("destination has no parent folder")?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{TMP_PREFIX}{}", std::process::id()));
    let r = (|| -> Result<u64> {
        let mut from = File::open(src).with_context(|| format!("open {}", src.display()))?;
        let mut to = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        let mut n = 0;
        loop {
            if cancel.abort() {
                bail!("aborted");
            }
            let got = match from.read(buf) {
                Ok(0) => break,
                Ok(got) => got,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e).with_context(|| format!("read {}", src.display())),
            };
            to.write_all(&buf[..got])
                .with_context(|| format!("write {}", tmp.display()))?;
            n += got as u64;
        }
        to.set_modified(mtime)?;
        flush_ordered(&to)?;
        Ok(n)
    })();
    match r {
        Ok(n) => Ok((tmp, n)),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

pub fn run_mirror(
    cloud: Arc<dyn Cloud>,
    cfg: &MirrorConfig,
    reporter: Arc<dyn Reporter>,
    cancel: &Cancel,
) -> Result<MirrorOutcome> {
    let rep = reporter.as_ref();
    let _lock = crate::util::ProcessLock::try_acquire(
        &cfg.journal.with_extension("lock"),
        "A mirror of this folder to this destination",
    )?;
    let started = Instant::now();
    let source = cfg
        .source
        .canonicalize()
        .with_context(|| format!("source {}", cfg.source.display()))?;
    if !cfg.dest.is_dir() {
        bail!(
            "destination {} does not exist or is not a folder (is the disk connected?)",
            cfg.dest.display()
        );
    }
    let dest = cfg.dest.canonicalize()?;
    if dest.starts_with(&source) || source.starts_with(&dest) {
        bail!("source and destination must not contain each other");
    }

    // ---- policy: must be an explicit, stored choice
    let stored = load_settings(&dest)?;
    // A new mirror only goes into an empty folder: files already there are
    // not in iCloud and would be archived or deleted as "gone".
    if stored.is_none() {
        let foreign = fs::read_dir(&dest)?
            .flatten()
            .any(|e| e.file_name() != ".DS_Store" && e.file_name() != META_DIR);
        if foreign {
            bail!(
                "{} is not empty and is not a mirror yet; choose an empty folder (or a new subfolder) \
                 so that files already there are not archived or deleted",
                dest.display()
            );
        }
    }
    let policy = match (&stored, cfg.policy) {
        (None, None) => return Err(anyhow!(PolicyRequired)),
        (None, Some(p)) => p,
        (Some(s), None) => s.deleted,
        (Some(s), Some(p)) if s.deleted == p => p,
        (Some(s), Some(p)) if cfg.change_policy => {
            rep.line(&format!(
                "Changing deleted-files policy: {} -> {}",
                s.deleted.describe(),
                p.describe()
            ));
            p
        }
        (Some(s), Some(p)) => bail!(
            "this destination is set to \"{}\"; to switch to \"{}\" confirm the change explicitly",
            s.deleted.describe(),
            p.describe()
        ),
    };
    if let Some(s) = &stored
        && s.source != source
    {
        bail!(
            "this destination mirrors {}, not {}; use another folder",
            s.source.display(),
            source.display()
        );
    }
    if !cfg.dry_run && stored.as_ref().map(|s| s.deleted) != Some(policy) {
        save_settings(
            &dest,
            &MirrorSettings {
                version: 1,
                deleted: policy,
                source: source.clone(),
            },
        )?;
    }

    let fs = match cfg.assume_fs {
        Some(f) => f,
        None => fs_kind(&dest)?,
    };
    rep.line(&format!(
        "Mirror {} -> {} ({} filesystem); deleted files: {}{}",
        source.display(),
        dest.display(),
        fs.name(),
        policy.describe(),
        if cfg.dry_run {
            "; DRY RUN, nothing will be changed"
        } else {
            ""
        }
    ));

    let leftovers = journal::read(&cfg.journal);
    if !leftovers.is_empty() {
        rep.line(&format!(
            "Journal: {} files from an interrupted run will be evicted.",
            leftovers.len()
        ));
    }

    // ---- scan both sides
    rep.progress(&Progress::new(
        Phase::Scanning,
        "Comparing iCloud with the copy",
    ));
    let Listing {
        files: src_files,
        dirs: src_dirs,
        other: src_other,
    } = walk_files(&source, Some(cloud.as_ref()))?;
    let Listing {
        files: mut dst_files,
        dirs: dst_dirs,
        ..
    } = walk_files(&dest, None)?;
    // Never mirror over a snapshot repository (restic format): its files are
    // not in iCloud, so the mirror would archive/delete them and destroy it.
    // (A repository that is itself kept in iCloud is copied like any files.)
    if let Some(repo) = find_repository(&dst_files)
        && !src_files.contains_key(&repo.join("config"))
    {
        bail!(
            "the destination contains a snapshot backup (repository at {}); \
             a mirror there would archive or delete it. Choose another (empty) folder for the mirror.",
            dest.join(repo).display()
        );
    }
    // Signing out of iCloud leaves an empty folder. That is not a request to
    // empty the copy.
    if src_files.is_empty() && !dst_files.is_empty() {
        bail!(
            "{} has no files at all, but the copy has {}; nothing was changed. \
             Is iCloud Drive turned on and signed in?",
            source.display(),
            dst_files.len()
        );
    }
    dst_files.retain(|rel, _| {
        let stale = is_stale_tmp(rel);
        if stale && !cfg.dry_run {
            let _ = fs::remove_file(dest.join(rel));
        }
        !stale
    });

    let mut out = MirrorOutcome::default();

    // ---- preflight: what the destination cannot hold
    let mut skip: HashSet<PathBuf> = HashSet::new();
    // Whether names that differ only in case or composition are different files.
    let exact = matches!(fs, FsKind::Other) && !cfg!(target_os = "macos");
    let mut seen: HashMap<PathBuf, &Path> = HashMap::new();
    for rel in &src_other {
        out.problems
            .push((rel.clone(), "a symbolic link or special file".into()));
    }
    let mut rels: Vec<&PathBuf> = src_files.keys().chain(src_dirs.iter()).collect();
    rels.sort();
    for rel in rels {
        // Inside a folder that is skipped already: reported once, for the folder.
        if rel.ancestors().skip(1).any(|a| skip.contains(a)) {
            continue;
        }
        if rel.components().count() == 1 && is_ours(rel) {
            out.problems.push((
                rel.clone(),
                "this name is reserved for the mirror's own folders".into(),
            ));
            skip.insert(rel.clone());
            continue;
        }
        let name = rel.file_name().unwrap_or_default().to_string_lossy();
        if let Some(reason) = bad_name_reason(&name, fs) {
            out.problems.push((rel.clone(), reason));
            skip.insert(rel.clone());
            continue;
        }
        if let Some(f) = src_files.get(rel)
            && fs == FsKind::Fat32
            && f.size > 0xFFFF_FFFF
        {
            out.problems.push((
                rel.clone(),
                format!("{} is larger than FAT32's 4 GB limit", human(f.size)),
            ));
            skip.insert(rel.clone());
        }
        if !exact && let Some(other) = seen.insert(key_of(rel, exact), rel) {
            out.problems.push((
                rel.clone(),
                format!(
                    "has the same name as {} except for letter case; the copy cannot hold both",
                    other.display()
                ),
            ));
            skip.insert(rel.clone());
        }
    }
    drop(seen);
    let skipped = |rel: &Path| rel.ancestors().any(|a| skip.contains(a));
    if !out.problems.is_empty() {
        rep.line(&format!(
            "{} items cannot be stored on this destination and will be skipped:",
            out.problems.len()
        ));
        for (p, why) in out.problems.iter().take(20) {
            rep.line(&format!("  {}: {why}", p.display()));
        }
        if out.problems.len() > 20 {
            rep.line(&format!("  … and {} more", out.problems.len() - 20));
        }
    }

    // ---- plan
    // The copy's files by key, with the name they have there now.
    let in_copy: HashMap<PathBuf, (&Path, SrcFile)> = dst_files
        .iter()
        .map(|(rel, f)| (key_of(rel, exact), (rel.as_path(), *f)))
        .collect();
    let mut to_copy: Vec<(&Path, SrcFile)> = vec![];
    for (rel, f) in &src_files {
        if skipped(rel) {
            continue;
        }
        out.source_files += 1;
        let same = in_copy
            .get(&key_of(rel, exact))
            .is_some_and(|(_, d)| d.size == f.size && same_mtime(d.mtime, f.mtime, fs));
        if !same {
            to_copy.push((rel, *f));
        }
    }
    to_copy.sort_by(|a, b| a.1.size.cmp(&b.1.size).then_with(|| a.0.cmp(b.0)));
    // Everything iCloud has, including what is skipped: an older copy of a
    // file that cannot be stored any more is not "gone from iCloud".
    let src_file_keys: HashSet<PathBuf> = src_files.keys().map(|r| key_of(r, exact)).collect();
    let src_dir_keys: HashSet<PathBuf> = src_dirs.iter().map(|r| key_of(r, exact)).collect();
    // A file where iCloud now has a folder must go before the folder is made.
    let (mut in_the_way, mut to_remove): (Vec<&Path>, Vec<&Path>) = (vec![], vec![]);
    for (key, (rel, _)) in &in_copy {
        if src_dir_keys.contains(key) {
            in_the_way.push(rel);
        } else if !src_file_keys.contains(key) {
            to_remove.push(rel);
        }
    }
    to_remove.sort();
    let copy_bytes: u64 = to_copy.iter().map(|(_, f)| f.size).sum();
    let cloud_count = to_copy.iter().filter(|(_, f)| f.dataless).count();
    let replaced = to_copy
        .iter()
        .filter(|(r, _)| in_copy.contains_key(&key_of(r, exact)))
        .count();
    rep.line(&format!(
        "Plan: copy {} files ({}; {} of them only in iCloud, {} replace older copies); {} files gone from iCloud",
        to_copy.len(),
        human(copy_bytes),
        cloud_count,
        replaced,
        to_remove.len() + in_the_way.len()
    ));

    let dest_free = free_space(&dest)?;
    if copy_bytes > dest_free {
        bail!(
            "the destination needs about {} but has {} free",
            human(copy_bytes),
            human(dest_free)
        );
    }
    if cfg.dry_run {
        for (rel, _) in to_copy.iter().take(30) {
            rep.line(&format!("  would copy   {}", rel.display()));
        }
        for rel in in_the_way.iter().chain(&to_remove).take(30) {
            let verb = if policy == DeletedPolicy::Delete {
                "delete"
            } else {
                "archive"
            };
            rep.line(&format!("  would {verb} {}", rel.display()));
        }
        return Ok(out);
    }

    let day = today();
    let remove_one = |rel: &Path, out: &mut MirrorOutcome| {
        let r = match policy {
            DeletedPolicy::Delete => {
                fs::remove_file(dest.join(rel)).context("delete from the copy")
            }
            _ => archive_file(&dest, rel, &day),
        };
        match r {
            Ok(()) if policy == DeletedPolicy::Delete => out.deleted += 1,
            Ok(()) => out.archived += 1,
            Err(e) => out.failed.push((rel.to_path_buf(), format!("{e:#}"))),
        }
    };
    for rel in &in_the_way {
        remove_one(rel, &mut out);
    }

    // ---- folders first (also empty ones)
    if !exact {
        // Renamed in iCloud only by letter case: rename in the copy as well
        // (parents first, so that the paths of what is inside stay valid).
        let mut have: Vec<&PathBuf> = dst_dirs.iter().collect();
        have.sort();
        let want: HashMap<PathBuf, &PathBuf> =
            src_dirs.iter().map(|d| (key_of(d, exact), d)).collect();
        for d in have {
            if let Some(w) = want.get(&key_of(d, exact)) {
                rename_case(&dest, w, d);
            }
        }
    }
    for rel in &src_dirs {
        if !skipped(rel) {
            fs::create_dir_all(dest.join(rel))?;
        }
    }
    if !exact {
        for rel in src_files.keys().filter(|r| !skipped(r)) {
            if let Some((d, _)) = in_copy.get(&key_of(rel, exact)) {
                rename_case(&dest, rel, d);
            }
        }
    }

    let total_files = to_copy.len() as u64;
    let mut eta = Eta::default();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut copy_one = |rel: &Path, f: &SrcFile, out: &mut MirrorOutcome| -> bool {
        let r = (|| -> Result<u64> {
            let target = dest.join(rel);
            let (tmp, n) = copy_to_tmp(&source.join(rel), &target, f.mtime, &mut buf, cancel)?;
            // The old version leaves only when the new one is complete.
            if policy != DeletedPolicy::Delete && target.symlink_metadata().is_ok() {
                archive_file(&dest, rel, &day)?;
                out.archived += 1;
            }
            fs::rename(&tmp, &target).with_context(|| format!("put {} in place", rel.display()))?;
            Ok(n)
        })();
        match r {
            Ok(n) => {
                out.copied += 1;
                out.copied_bytes += n;
                true
            }
            // "Abort" in the middle of a file is not a failure of that file.
            Err(_) if cancel.abort() => false,
            Err(e) => {
                out.failed.push((rel.to_path_buf(), format!("{e:#}")));
                false
            }
        }
    };
    let progress = |out: &MirrorOutcome, msg: &str, eta: &Eta| {
        let mut p = Progress::new(Phase::Copying, msg);
        p.total_files = total_files;
        p.total_bytes = copy_bytes;
        p.done_files = out.copied + out.failed.len() as u64;
        p.done_bytes = out.copied_bytes;
        p.eta = eta
            .estimate(
                total_files.saturating_sub(p.done_files),
                copy_bytes.saturating_sub(p.done_bytes),
            )
            .map(|(d, _)| d);
        rep.progress(&p);
    };

    // ---- local files: plain copies
    let local_n = to_copy.iter().filter(|(_, f)| !f.dataless).count();
    if local_n > 0 {
        rep.line(&format!(
            "Copying {local_n} files that are already on this Mac…"
        ));
    }
    for (rel, f) in to_copy.iter().filter(|(_, f)| !f.dataless) {
        if cancel.requested() {
            break;
        }
        copy_one(rel, f, &mut out);
        progress(&out, "Copying local files", &eta);
    }

    // ---- cloud-only files: download in chunks, copy, evict in the background
    let evictor = Evictor::new(cloud.clone(), cfg.parallel, reporter.clone(), cancel);
    // Files a crashed earlier run downloaded: they were just copied above as
    // ordinary local files (or were already in the copy), so put them back.
    // Those that could not be copied stay in the journal.
    let failed_now: HashSet<PathBuf> = out.failed.iter().map(|(p, _)| source.join(p)).collect();
    let (mut keep, leftovers): (Vec<PathBuf>, Vec<PathBuf>) =
        leftovers.into_iter().partition(|p| failed_now.contains(p));
    evictor.submit(leftovers);
    let cloud_files: Vec<(PathBuf, u64)> = to_copy
        .iter()
        .filter(|(_, f)| f.dataless)
        .map(|(r, f)| (source.join(r), f.size))
        .collect();
    let by_rel: HashMap<&Path, SrcFile> = to_copy.iter().copied().collect();
    let mut rest = &cloud_files[..];
    let mut n = 0;
    let mut no_space = None;
    while !rest.is_empty() && !cancel.requested() {
        // Limited by size as well: a chunk of big videos would otherwise need
        // hundreds of gigabytes free on this Mac at once.
        let mut bytes = 0;
        let len = rest
            .iter()
            .take(cfg.batch_files.max(1))
            .take_while(|(_, size)| {
                let first = bytes == 0;
                bytes += size;
                first || bytes <= cfg.batch_bytes
            })
            .count()
            .max(1);
        let list;
        (list, rest) = rest.split_at(len);
        let bytes: u64 = list.iter().map(|(_, s)| s).sum();
        let need = bytes + cfg.min_free;
        let free = evictor.wait_for_space(&source, need)?;
        if free < need && !cancel.requested() {
            no_space = Some(bytes);
            break;
        }
        let mut files = evictor.queued();
        files.extend(keep.iter().cloned());
        files.extend(list.iter().map(|(p, _)| p.clone()));
        journal::write(&cfg.journal, &files)?;
        n += 1;
        let msg = format!(
            "Chunk {n}: downloading {} files ({})",
            list.len(),
            human(bytes)
        );
        rep.line(&format!("{msg}…"));
        let t = Instant::now();
        let (mut got, mut got_bytes) = (0usize, 0u64);
        let given_up = download_each(
            cloud.as_ref(),
            list,
            cfg.parallel,
            cfg.timeout,
            cancel,
            |ev| match ev {
                DlEvent::Done(abs, size, r) => {
                    let rel = abs.strip_prefix(&source).unwrap_or(abs);
                    match r {
                        Ok(_) => {
                            // Evicted even if copying failed: the next run
                            // downloads it again.
                            if copy_one(rel, &by_rel[rel], &mut out) {
                                got += 1;
                                got_bytes += size;
                            }
                            evictor.submit([abs.to_path_buf()]);
                        }
                        Err(e) => out
                            .failed
                            .push((rel.to_path_buf(), format!("download: {e}"))),
                    }
                    progress(&out, &msg, &eta.with_partial(got, got_bytes, t.elapsed()));
                }
                DlEvent::Waiting { in_flight, elapsed } => {
                    let text = format!(
                        "{msg} · {in_flight} in flight · {}",
                        human_duration(elapsed)
                    );
                    progress(&out, &text, &eta.with_partial(got, got_bytes, elapsed));
                }
            },
        );
        keep.extend(given_up);
        eta.observe(got, got_bytes, t.elapsed());
        rep.line(&format!(
            "{msg}… {got} copied in {}; {}",
            human_duration(t.elapsed()),
            eta.describe(
                total_files.saturating_sub(out.copied + out.failed.len() as u64),
                copy_bytes.saturating_sub(out.copied_bytes)
            )
        ));
    }
    out.stopped = cancel.requested();
    out.not_copied = total_files.saturating_sub(out.copied);
    out.not_copied_bytes = copy_bytes.saturating_sub(out.copied_bytes);

    // ---- files gone from iCloud (only after a full, uninterrupted pass)
    if !out.stopped && no_space.is_none() {
        for rel in &to_remove {
            remove_one(rel, &mut out);
        }
        // Folders gone from iCloud: remove them from the copy once empty.
        let mut gone: Vec<&PathBuf> = dst_dirs
            .iter()
            .filter(|d| !src_dir_keys.contains(&key_of(d, exact)))
            .collect();
        gone.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for d in gone {
            let d = dest.join(d);
            // Finder's view settings do not make a folder worth keeping.
            let only_junk = fs::read_dir(&d)
                .is_ok_and(|mut it| it.all(|e| e.is_ok_and(|e| e.file_name() == ".DS_Store")));
            if only_junk {
                let _ = fs::remove_file(d.join(".DS_Store"));
                let _ = fs::remove_dir(&d); // only succeeds when empty
            }
        }
        if let DeletedPolicy::Archive { days } = policy {
            out.purged_archive_days = purge_archive(&dest, days)?;
        }
    }

    rep.progress(&Progress::new(
        Phase::Finishing,
        "Returning downloaded files to iCloud",
    ));
    let not_evicted = evictor.finish();
    let evict_failures = not_evicted.len();
    // Files still downloaded stay in the journal: the next run evicts them.
    keep.extend(not_evicted);
    journal::write(&cfg.journal, &keep)?;
    // One full flush of the drive's own cache for the whole run.
    let _ = File::open(&dest).and_then(|d| d.sync_all());
    let _ = save_last_run(
        &dest,
        &LastRun {
            finished_unix: unix_now(),
            copied: out.copied,
            archived: out.archived,
            deleted: out.deleted,
            problems: out.problems.len() as u64,
            failed: out.failed.len() as u64,
            stopped: out.stopped || no_space.is_some(),
        },
    );

    rep.line(&format!(
        "Copied {} files ({}), moved {} to {}, deleted {}, purged {} old archive days; {} problems, {} failed{}. Took {}.",
        out.copied,
        human(out.copied_bytes),
        out.archived,
        archive_dir(&dest).file_name().unwrap_or_default().display(),
        out.deleted,
        out.purged_archive_days,
        out.problems.len(),
        out.failed.len(),
        if evict_failures > 0 { format!(", {evict_failures} not evicted") } else { String::new() },
        human_duration(started.elapsed())
    ));
    for (p, e) in out.failed.iter().take(20) {
        rep.line(&format!("  failed: {}: {e}", p.display()));
    }
    if let Some(bytes) = no_space {
        bail!(
            "not enough free space on this Mac to download the next {}; {} files are left",
            human(bytes),
            out.not_copied
        );
    }
    if out.stopped {
        rep.line("Stopped before the end; removed files were not processed. Run the mirror again to finish.");
    }
    Ok(out)
}

/// Gives `dest/have` the spelling `want` if they differ only in letter case.
fn rename_case(dest: &Path, want: &Path, have: &Path) {
    let (Some(w), Some(h)) = (want.file_name(), have.file_name()) else {
        return;
    };
    let (w, h) = (w.to_string_lossy(), h.to_string_lossy());
    if nfc(&w) != nfc(&h) {
        let old = dest.join(want).with_file_name(h.as_ref());
        let _ = fs::rename(old, dest.join(want));
    }
}

/// A restic repository inside a folder listing: a `config` file next to a
/// `keys` folder holding key files. Returns the repository's relative path.
pub fn find_repository<V>(files: &HashMap<PathBuf, V>) -> Option<PathBuf> {
    files.keys().find_map(|rel| {
        let keys = rel.parent()?;
        if keys.file_name()? != "keys" {
            return None;
        }
        let repo = keys.parent()?;
        files
            .contains_key(&repo.join("config"))
            .then(|| repo.to_path_buf())
    })
}

/// True if `dir` (on disk) is or contains a restic repository at its top level
/// or one level down.
pub fn has_repository(dir: &Path) -> bool {
    let is_repo = |d: &Path| d.join("config").is_file() && d.join("keys").is_dir();
    if is_repo(dir) {
        return true;
    }
    fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .any(|e| e.path().is_dir() && is_repo(&e.path()))
        })
        .unwrap_or(false)
}

/// What the last mirror run into a destination did (stored in the destination,
/// so the app can show it whether the run came from the app or the terminal).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LastRun {
    pub finished_unix: i64,
    pub copied: u64,
    pub archived: u64,
    pub deleted: u64,
    pub problems: u64,
    pub failed: u64,
    pub stopped: bool,
}

const LAST_RUN_FILE: &str = "last-run.json";

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn save_last_run(dest: &Path, r: &LastRun) -> Result<()> {
    let dir = meta_dir(dest);
    write_atomic(
        &dir.join(LAST_RUN_FILE),
        serde_json::to_string_pretty(r)?.as_bytes(),
    )
}

pub fn load_last_run(dest: &Path) -> Option<LastRun> {
    let s = fs::read_to_string(meta_dir(dest).join(LAST_RUN_FILE)).ok()?;
    serde_json::from_str(&s).ok()
}

/// Deletes archive day folders older than `days`. Returns how many.
fn purge_archive(dest: &Path, days: u32) -> Result<u64> {
    let dir = archive_dir(dest);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Ok(0);
    };
    let cutoff = rustic_core::jiff::Zoned::now()
        .checked_sub(rustic_core::jiff::Span::new().days(i64::from(days)))?
        .strftime("%Y-%m-%d")
        .to_string();
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let looks_like_day =
            name.len() == 10 && name.as_bytes()[4] == b'-' && name.as_bytes()[7] == b'-';
        if looks_like_day && name < cutoff && e.path().is_dir() {
            fs::remove_dir_all(e.path())?;
            n += 1;
        }
    }
    Ok(n)
}
