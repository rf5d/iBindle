// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end tests on a fake iCloud: cloud-only files are sparse placeholders
//! whose content lives in a separate "store" folder.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ibindle_core::mirror::{ARCHIVE_DIR, load_settings};
use ibindle_core::util::{FsKind, ProcessLock};
use ibindle_core::{
    BackupConfig, Cancel, Cloud, DeletedPolicy, FakeCloud, MirrorConfig, PolicyRequired, RepoSpec,
    Reporter, run_backup, run_mirror,
};

struct Quiet;
impl Reporter for Quiet {
    fn line(&self, _msg: &str) {}
}

/// Remembers the largest byte progress seen while restoring.
#[derive(Default)]
struct Recorder {
    seen: std::sync::Mutex<(u64, u64)>,
}
impl Reporter for Recorder {
    fn line(&self, _msg: &str) {}
    fn progress(&self, p: &ibindle_core::Progress) {
        if p.phase == ibindle_core::Phase::Restoring && p.total_bytes > 0 {
            let mut s = self.seen.lock().unwrap();
            *s = (s.0.max(p.done_bytes), p.total_bytes);
        }
    }
}

struct Env {
    dir: PathBuf,
    root: PathBuf,
    store: PathBuf,
}

impl Env {
    /// A fake iCloud with local and cloud-only files in nested folders.
    fn new(name: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("ibindle-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("src");
        let files: &[(&str, usize)] = &[
            ("small.txt", 100),
            ("Документы/отчёт.pdf", 70_000),
            ("Документы/смета.xlsx", 5_000),
            ("Фото 2024/IMG_0001.heic", 300_000),
            ("Фото 2024/IMG_0002.heic", 250_000),
            ("Проекты/Wi-Fi/план.key", 1_500_000),
            ("Проекты/Wi-Fi/заметки.md", 900),
            ("Архив/старое/очень старое.zip", 2_000_000),
        ];
        for (i, (p, size)) in files.iter().enumerate() {
            let path = src.join(p);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let data: Vec<u8> = (0..*size).map(|j| ((i * 31 + j * 7) % 251) as u8).collect();
            fs::write(&path, data).unwrap();
            let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i as u64 * 1000);
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        let root = dir.join("icloud");
        let store = dir.join("store");
        let (cloud, local) = FakeCloud::setup(&src, &root, &store, 16 * 1024).unwrap();
        assert!(cloud >= 4 && local >= 3, "cloud {cloud}, local {local}");
        Env { dir, root, store }
    }

    fn cloud(&self) -> Arc<dyn Cloud> {
        Arc::new(FakeCloud::new(&self.root, &self.store, 0).unwrap())
    }

    fn allocated(&self) -> u64 {
        use std::os::unix::fs::MetadataExt;
        let mut total = 0;
        let mut stack = vec![self.root.clone()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(d).unwrap().flatten() {
                let m = fs::symlink_metadata(e.path()).unwrap();
                if m.is_dir() {
                    stack.push(e.path());
                } else {
                    total += m.blocks() * 512;
                }
            }
        }
        total
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Recursively compares two folders (content and mtime), ignoring our own
/// bookkeeping folders.
fn assert_same_tree(expected: &Path, actual: &Path) {
    let mut stack = vec![PathBuf::new()];
    let mut n = 0;
    while let Some(rel) = stack.pop() {
        for e in fs::read_dir(expected.join(&rel)).unwrap().flatten() {
            let r = rel.join(e.file_name());
            let a = actual.join(&r);
            if e.path().is_dir() {
                stack.push(r);
                continue;
            }
            n += 1;
            assert_eq!(
                fs::read(e.path()).unwrap(),
                fs::read(&a).unwrap(),
                "content of {}",
                r.display()
            );
            let (me, ma) = (fs::metadata(e.path()).unwrap(), fs::metadata(&a).unwrap());
            assert_eq!(
                me.modified().unwrap(),
                ma.modified().unwrap(),
                "mtime of {}",
                r.display()
            );
        }
    }
    assert!(n > 0);
}

#[test]
fn backup_in_batches_resumes_and_restores() {
    let env = Env::new("backup");
    let spec = RepoSpec::new(env.dir.join("repo").to_string_lossy());
    assert!(!spec.exists().unwrap());
    spec.init("pw").unwrap();
    assert!(spec.exists().unwrap());

    let mut cfg = BackupConfig::new(env.root.clone(), env.dir.join("journal.txt"));
    cfg.batch_files = 1;
    cfg.min_free = 0;
    cfg.max_batches = Some(2);
    let first = run_backup(
        &spec,
        "pw",
        env.cloud(),
        &cfg,
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap();
    assert!(!first.complete);
    assert_eq!(first.batches, 2);

    cfg.max_batches = None;
    cfg.batch_files = 100;
    let second = run_backup(
        &spec,
        "pw",
        env.cloud(),
        &cfg,
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap();
    assert!(second.complete);
    // Only the files not saved by the first run were downloaded again.
    assert!(second.files_downloaded >= 1);

    // Partial snapshots replace each other; one complete snapshot remains.
    let snaps = spec.snapshots("pw").unwrap();
    assert_eq!(snaps.len(), 1, "snapshots: {}", snaps.len());
    // Everything cloud-only was evicted again.
    assert!(env.allocated() < 64 * 1024, "allocated {}", env.allocated());

    let out = env.dir.join("restored");
    let rec = Arc::new(Recorder::default());
    spec.restore_part("pw", "latest", "", &out, Some(rec.clone()))
        .unwrap();
    // Restores report bytes done out of a known total.
    let (done, total) = *rec.seen.lock().unwrap();
    assert!(
        total > 1_000_000 && done == total,
        "restore progress {done}/{total}"
    );
    assert_same_tree(&env.store, &out);

    let one = env.dir.join("one");
    let file = spec
        .restore_part("pw", "latest", "Проекты/Wi-Fi/план.key", &one, None)
        .unwrap();
    assert_eq!(
        fs::read(file).unwrap(),
        fs::read(env.store.join("Проекты/Wi-Fi/план.key")).unwrap()
    );
    // Browsing and multi-item restore.
    let entries = spec.list_snapshot("pw", "latest").unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.is_dir && e.path == "Проекты/Wi-Fi")
    );
    assert!(
        entries
            .iter()
            .any(|e| !e.is_dir && e.path == "Документы/отчёт.pdf" && e.size == 70_000)
    );
    let many = env.dir.join("many");
    spec.restore_items(
        "pw",
        "latest",
        &[
            ("Проекты".to_string(), true),
            ("Проекты/Wi-Fi/план.key".to_string(), false),
            ("small.txt".to_string(), false),
        ],
        &many,
        None,
    )
    .unwrap();
    assert_same_tree(&env.store.join("Проекты"), &many.join("Проекты"));
    assert!(many.join("small.txt").is_file());
    assert!(
        !many.join("план.key").exists(),
        "covered by the selected parent folder"
    );

    assert!(
        spec.restore_part("pw", "latest", "нет такого", &one, None)
            .is_err()
    );
}

fn mirror_cfg(env: &Env, dest: &Path, policy: Option<DeletedPolicy>) -> MirrorConfig {
    MirrorConfig {
        source: env.root.clone(),
        dest: dest.to_path_buf(),
        policy,
        change_policy: false,
        parallel: 4,
        batch_files: 2,
        min_free: 0,
        timeout: Duration::from_secs(60),
        journal: env.dir.join("mirror-journal.txt"),
        dry_run: false,
        assume_fs: None,
    }
}

#[test]
fn mirror_requires_policy_and_archives_changes() {
    let env = Env::new("mirror");
    let dest = env.dir.join("copy");
    fs::create_dir_all(&dest).unwrap();

    let err = run_mirror(
        env.cloud(),
        &mirror_cfg(&env, &dest, None),
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap_err();
    assert!(err.downcast_ref::<PolicyRequired>().is_some());

    let policy = DeletedPolicy::Archive { days: 30 };
    let out = run_mirror(
        env.cloud(),
        &mirror_cfg(&env, &dest, Some(policy)),
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap();
    assert!(out.failed.is_empty() && out.problems.is_empty());
    assert_eq!(load_settings(&dest).unwrap().unwrap().deleted, policy);
    let last = ibindle_core::mirror::load_last_run(&dest).unwrap();
    assert_eq!(last.copied, out.copied);
    assert!(!last.stopped);
    // Settings saved under the old name (".icloud-backpack") are picked up and moved.
    fs::rename(dest.join(".ibindle"), dest.join(".icloud-backpack")).unwrap();
    assert_eq!(load_settings(&dest).unwrap().unwrap().deleted, policy);
    assert!(dest.join(".ibindle").is_dir() && !dest.join(".icloud-backpack").exists());
    assert_same_tree(&env.store, &dest);
    assert!(env.allocated() < 64 * 1024);

    // Another policy without explicit confirmation is refused.
    assert!(
        run_mirror(
            env.cloud(),
            &mirror_cfg(&env, &dest, Some(DeletedPolicy::Keep)),
            Arc::new(Quiet),
            &Cancel::default()
        )
        .is_err()
    );

    // Delete a file in the "cloud": it moves to the archive, not into oblivion.
    let gone = "Фото 2024/IMG_0001.heic";
    fs::remove_file(env.root.join(gone)).unwrap();
    fs::remove_file(env.store.join(gone)).unwrap();
    let out = run_mirror(
        env.cloud(),
        &mirror_cfg(&env, &dest, None),
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap();
    assert_eq!(out.archived, 1);
    assert!(!dest.join(gone).exists());
    let archived: Vec<_> = fs::read_dir(dest.join(ARCHIVE_DIR))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(archived.len(), 1);
    assert!(archived[0].path().join(gone).exists());
}

#[test]
fn mirror_skips_what_fat32_cannot_hold() {
    let env = Env::new("fat");
    fs::write(env.root.join("отчёт: итог.txt"), "x").unwrap();
    fs::write(env.store.join("отчёт: итог.txt"), "x").unwrap();
    let dest = env.dir.join("flash");
    fs::create_dir_all(&dest).unwrap();
    let mut cfg = mirror_cfg(&env, &dest, Some(DeletedPolicy::Keep));
    cfg.assume_fs = Some(FsKind::Fat32);
    let out = run_mirror(env.cloud(), &cfg, Arc::new(Quiet), &Cancel::default()).unwrap();
    assert_eq!(out.problems.len(), 1);
    assert!(!dest.join("отчёт: итог.txt").exists());
    assert!(dest.join("small.txt").exists());
}

#[test]
fn locks_are_exclusive() {
    let dir = std::env::temp_dir().join(format!("ibindle-lock-{}", std::process::id()));
    let path = dir.join("x.lock");
    let first = ProcessLock::try_acquire(&path, "test").unwrap();
    // flock locks are per open file description, so a second open in the same
    // process conflicts just like another process would.
    assert!(ProcessLock::try_acquire(&path, "test").is_err());
    drop(first);
    assert!(ProcessLock::try_acquire(&path, "test").is_ok());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn mirror_never_goes_over_foreign_files_or_a_repository() {
    let env = Env::new("guard");
    let policy = Some(DeletedPolicy::Delete);

    // A new mirror into a folder with other files: refused, nothing touched.
    let dest = env.dir.join("busy");
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("my-notes.txt"), "keep me").unwrap();
    let err = run_mirror(
        env.cloud(),
        &mirror_cfg(&env, &dest, policy),
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("not empty"), "{err:#}");
    assert_eq!(
        fs::read_to_string(dest.join("my-notes.txt")).unwrap(),
        "keep me"
    );

    // An existing mirror that has a snapshot repository inside: refused.
    let dest = env.dir.join("mirror");
    fs::create_dir_all(&dest).unwrap();
    run_mirror(
        env.cloud(),
        &mirror_cfg(&env, &dest, policy),
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap();
    let repo = dest.join("repo");
    fs::create_dir_all(repo.join("keys")).unwrap();
    fs::write(repo.join("config"), "x").unwrap();
    fs::write(repo.join("keys").join("abc123"), "x").unwrap();
    assert!(ibindle_core::mirror::has_repository(&dest));
    let err = run_mirror(
        env.cloud(),
        &mirror_cfg(&env, &dest, None),
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("snapshot backup"), "{err:#}");
    assert!(repo.join("config").exists());
}
