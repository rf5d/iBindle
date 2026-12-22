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
    let err = spec.check_password("wrong").unwrap_err();
    assert!(err.is::<ibindle_core::WrongPassword>(), "{err:#}");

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
    let mut cfg = MirrorConfig::new(
        env.root.clone(),
        dest.to_path_buf(),
        env.dir.join("mirror-journal.txt"),
    );
    cfg.policy = policy;
    cfg.parallel = 4;
    cfg.batch_files = 2;
    cfg.min_free = 0;
    cfg.timeout = Duration::from_secs(60);
    cfg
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

// ------------------------------------------------------------------ hooks

type OnPath = Box<dyn Fn(&Path) -> anyhow::Result<()> + Send + Sync>;

/// The fake cloud with something going wrong (or happening) on the way.
struct Hooked {
    inner: Arc<dyn Cloud>,
    /// Runs before a download starts; an error makes the download fail.
    on_download: OnPath,
    /// Runs before an eviction; an error makes it fail.
    on_evict: OnPath,
    /// If set, this path looks cloud-only from the third look on (after the
    /// scan and the listing: that is, when it is opened to be read).
    vanishes: Option<(PathBuf, std::sync::atomic::AtomicU32)>,
}

impl Hooked {
    fn new(env: &Env) -> Self {
        Hooked {
            inner: env.cloud(),
            on_download: Box::new(|_| Ok(())),
            on_evict: Box::new(|_| Ok(())),
            vanishes: None,
        }
    }
}

impl Cloud for Hooked {
    fn name(&self) -> &'static str {
        "hooked"
    }
    fn is_dataless(&self, path: &Path, meta: &fs::Metadata) -> bool {
        if let Some((p, n)) = &self.vanishes
            && p == path
        {
            return n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 2;
        }
        self.inner.is_dataless(path, meta)
    }
    fn start_download(&self, path: &Path) -> anyhow::Result<()> {
        (self.on_download)(path)?;
        self.inner.start_download(path)
    }
    fn poll(&self, path: &Path) -> ibindle_core::cloud::Poll {
        self.inner.poll(path)
    }
    fn evict(&self, path: &Path) -> anyhow::Result<()> {
        (self.on_evict)(path)?;
        self.inner.evict(path)
    }
}

fn mirror(env: &Env, cfg: &MirrorConfig) -> ibindle_core::MirrorOutcome {
    run_mirror(env.cloud(), cfg, Arc::new(Quiet), &Cancel::default()).unwrap()
}

fn backup(env: &Env, spec: &RepoSpec, cloud: Arc<dyn Cloud>) -> ibindle_core::BackupOutcome {
    let mut cfg = BackupConfig::new(env.root.clone(), env.dir.join("journal.txt"));
    cfg.min_free = 0;
    run_backup(spec, "pw", cloud, &cfg, Arc::new(Quiet), &Cancel::default()).unwrap()
}

fn new_repo(env: &Env) -> RepoSpec {
    // A ':' in a folder name is legal (Finder shows it as "/").
    let spec = RepoSpec::new(env.dir.join("my:repo").to_string_lossy());
    spec.init("pw").unwrap();
    spec
}

// ------------------------------------------------------------------ mirror

#[test]
fn an_empty_icloud_does_not_empty_the_copy() {
    let env = Env::new("signed-out");
    let dest = env.dir.join("copy");
    fs::create_dir_all(&dest).unwrap();
    let cfg = mirror_cfg(&env, &dest, Some(DeletedPolicy::Delete));
    mirror(&env, &cfg);
    fs::remove_dir_all(&env.root).unwrap();
    fs::create_dir_all(&env.root).unwrap();
    let err = run_mirror(env.cloud(), &cfg, Arc::new(Quiet), &Cancel::default()).unwrap_err();
    assert!(format!("{err:#}").contains("no files at all"), "{err:#}");
    assert_same_tree(&env.store, &dest);
}

#[test]
fn names_are_compared_the_way_the_disk_does() {
    let env = Env::new("names");
    let dest = env.dir.join("copy");
    fs::create_dir_all(&dest).unwrap();
    fs::write(env.root.join("Мой файл.txt"), "x").unwrap();
    fs::write(env.root.join("Photo.JPG"), "y").unwrap();
    let mut cfg = mirror_cfg(&env, &dest, Some(DeletedPolicy::Keep));
    cfg.assume_fs = Some(FsKind::ExFat);
    mirror(&env, &cfg);
    // HFS+ and SMB list "й" as "и" + U+0306.
    fs::rename(
        dest.join("Мой файл.txt"),
        dest.join("Мои\u{306} фаи\u{306}л.txt"),
    )
    .unwrap();
    // Renamed in iCloud by letter case only.
    fs::rename(env.root.join("Photo.JPG"), env.root.join("photo.jpg")).unwrap();
    fs::rename(env.root.join("Проекты"), env.root.join("ПРОЕКТЫ")).unwrap();
    let out = mirror(&env, &cfg);
    assert_eq!((out.copied, out.archived), (0, 0));
    assert!(dest.join("ПРОЕКТЫ/Wi-Fi/план.key").exists());
    // (Listed rather than looked up: macOS finds a name in any case.)
    let names: Vec<String> = fs::read_dir(&dest)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    let has = |n: &str| names.iter().any(|x| x == n);
    assert!(has("photo.jpg") && !has("Photo.JPG"), "{names:?}");
    assert!(has("ПРОЕКТЫ") && !has("Проекты"), "{names:?}");
}

#[test]
fn leftovers_and_junk_do_not_reach_the_copy_or_the_archive() {
    let env = Env::new("junk");
    let dest = env.dir.join("copy");
    fs::create_dir_all(&dest).unwrap();
    fs::write(env.root.join(".DS_Store"), "finder").unwrap();
    fs::create_dir_all(env.root.join(".Trash")).unwrap();
    fs::write(env.root.join(".Trash/deleted.txt"), "x").unwrap();
    // The mirror's own folder names are taken: reported, not silently skipped.
    fs::create_dir_all(env.root.join("_archive")).unwrap();
    fs::write(env.root.join("_archive/a.txt"), "x").unwrap();
    std::os::unix::fs::symlink("small.txt", env.root.join("link")).unwrap();
    let cfg = mirror_cfg(&env, &dest, Some(DeletedPolicy::Keep));
    let out = mirror(&env, &cfg);
    let mut problems: Vec<_> = out
        .problems
        .iter()
        .map(|(p, _)| p.to_str().unwrap())
        .collect();
    problems.sort();
    assert_eq!(problems, ["_archive", "link"]);
    assert!(!dest.join(".DS_Store").exists() && !dest.join(".Trash").exists());

    // Half-copied files of a killed run, and Finder's file in the copy.
    fs::write(dest.join(".small.txt.ibindle-tmp"), "half").unwrap();
    fs::write(dest.join("Документы/.ibindle-tmp-123"), "half").unwrap();
    fs::write(dest.join("Документы/.DS_Store"), "finder").unwrap();
    let out = mirror(&env, &cfg);
    assert_eq!((out.copied, out.archived), (0, 0));
    assert!(!dest.join(".small.txt.ibindle-tmp").exists());
    assert!(!dest.join("Документы/.ibindle-tmp-123").exists());
}

#[test]
fn long_names_and_files_that_became_folders() {
    let env = Env::new("shapes");
    let dest = env.dir.join("copy");
    fs::create_dir_all(&dest).unwrap();
    let long = format!("{}.txt", "x".repeat(250));
    fs::write(env.root.join(&long), "long").unwrap();
    fs::write(env.root.join("thing"), "a file").unwrap();
    let mut cfg = mirror_cfg(&env, &dest, Some(DeletedPolicy::Keep));
    // One file per chunk also has to work when each is over the limit.
    cfg.batch_bytes = 1;
    let out = mirror(&env, &cfg);
    assert!(out.failed.is_empty(), "{:?}", out.failed);
    assert_eq!(fs::read_to_string(dest.join(&long)).unwrap(), "long");

    fs::remove_file(env.root.join("thing")).unwrap();
    fs::create_dir_all(env.root.join("thing")).unwrap();
    fs::write(env.root.join("thing/inside.txt"), "now a folder").unwrap();
    let out = mirror(&env, &cfg);
    assert!(out.failed.is_empty(), "{:?}", out.failed);
    assert_eq!((out.copied, out.archived), (1, 1));
    assert!(dest.join("thing/inside.txt").exists());
}

#[test]
fn stop_does_not_wait_for_evictions_that_fail() {
    let env = Env::new("stop");
    let dest = env.dir.join("copy");
    fs::create_dir_all(&dest).unwrap();
    let cancel = Cancel::default();
    let mut cloud = Hooked::new(&env);
    cloud.on_evict = Box::new(|_| anyhow::bail!("couldn't be locked"));
    let (c, asked) = (cancel.clone(), Arc::new(std::sync::Mutex::new(None)));
    let when = asked.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        *when.lock().unwrap() = Some(std::time::Instant::now());
        c.request();
    });
    let cfg = mirror_cfg(&env, &dest, Some(DeletedPolicy::Keep));
    run_mirror(Arc::new(cloud), &cfg, Arc::new(Quiet), &cancel).unwrap();
    let took = asked.lock().unwrap().unwrap().elapsed();
    assert!(took < Duration::from_secs(3), "stopping took {took:?}");
    // They are remembered, and the next run returns them to iCloud.
    assert!(!ibindle_core::journal::read(&cfg.journal).is_empty());
    mirror(&env, &cfg);
    assert!(env.allocated() < 64 * 1024, "allocated {}", env.allocated());
    assert!(ibindle_core::journal::read(&cfg.journal).is_empty());
}

#[test]
fn an_aborted_download_stays_in_the_journal() {
    let env = Env::new("abort");
    let dest = env.dir.join("copy");
    fs::create_dir_all(&dest).unwrap();
    let cancel = Cancel::default();
    // Never finishes, like a big video when the user presses "abort".
    struct Stuck(Arc<dyn Cloud>, Cancel);
    impl Cloud for Stuck {
        fn name(&self) -> &'static str {
            "stuck"
        }
        fn is_dataless(&self, p: &Path, m: &fs::Metadata) -> bool {
            self.0.is_dataless(p, m)
        }
        fn start_download(&self, _: &Path) -> anyhow::Result<()> {
            self.1.request();
            self.1.request();
            Ok(())
        }
        fn poll(&self, _: &Path) -> ibindle_core::cloud::Poll {
            ibindle_core::cloud::Poll::Pending
        }
        fn evict(&self, p: &Path) -> anyhow::Result<()> {
            self.0.evict(p)
        }
    }
    let cfg = mirror_cfg(&env, &dest, Some(DeletedPolicy::Keep));
    let cloud = Arc::new(Stuck(env.cloud(), cancel.clone()));
    run_mirror(cloud, &cfg, Arc::new(Quiet), &cancel).unwrap();
    assert_eq!(ibindle_core::journal::read(&cfg.journal).len(), 1);
}

// ------------------------------------------------------------------ backup

#[test]
fn same_names_from_different_folders_are_all_restored() {
    let env = Env::new("collide");
    for (dir, text) in [("a", "one"), ("b", "two")] {
        fs::create_dir_all(env.root.join(dir)).unwrap();
        fs::write(env.root.join(dir).join("photo.jpg"), text).unwrap();
    }
    let spec = new_repo(&env);
    assert!(backup(&env, &spec, env.cloud()).complete);
    let out = env.dir.join("out");
    let items = [
        ("a/photo.jpg".to_string(), false),
        ("b/photo.jpg".to_string(), false),
    ];
    spec.restore_items("pw", "latest", &items, &out, None)
        .unwrap();
    assert_eq!(fs::read_to_string(out.join("photo.jpg")).unwrap(), "one");
    assert_eq!(
        fs::read_to_string(out.join("photo (2).jpg")).unwrap(),
        "two"
    );
}

#[test]
fn files_that_cannot_be_read_are_counted() {
    let env = Env::new("unreadable");
    let spec = new_repo(&env);
    let mut cloud = Hooked::new(&env);
    let victim = env.root.canonicalize().unwrap().join("small.txt");
    cloud.vanishes = Some((victim.clone(), Default::default()));
    cloud.on_download = Box::new(move |p| {
        anyhow::ensure!(p != victim, "offline");
        Ok(())
    });
    let out = backup(&env, &spec, Arc::new(cloud));
    assert_eq!(out.unreadable, 1);
}

#[test]
fn a_file_added_during_the_run_is_in_the_complete_snapshot() {
    let env = Env::new("late");
    fs::write(env.root.join(".DS_Store"), "finder").unwrap();
    let spec = new_repo(&env);
    let mut cloud = Hooked::new(&env);
    let (root, store) = (env.root.clone(), env.store.clone());
    cloud.on_download = Box::new(move |p| {
        // While the first (smallest) cloud file is downloaded, another appears.
        if p.ends_with("отчёт.pdf") {
            fs::write(store.join("late.bin"), vec![7u8; 900_000])?;
            let f = fs::File::create(root.join("late.bin"))?;
            f.set_len(900_000)?;
        }
        Ok(())
    });
    let mut cfg = BackupConfig::new(env.root.clone(), env.dir.join("journal.txt"));
    cfg.min_free = 0;
    cfg.batch_files = 1;
    let out = run_backup(
        &spec,
        "pw",
        Arc::new(cloud),
        &cfg,
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap();
    assert!(out.complete);
    let entries = spec.list_snapshot("pw", "latest").unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.path == "late.bin" && e.size == 900_000)
    );
    assert!(entries.iter().all(|e| e.path != ".DS_Store"));
    assert_eq!(spec.snapshots("pw").unwrap().len(), 1);
    let restored = env.dir.join("out");
    spec.restore_part("pw", "latest", "", &restored, None)
        .unwrap();
    // (Its mtime differs from the store's: the placeholder was made here.)
    fs::remove_file(env.store.join("late.bin")).unwrap();
    assert_same_tree(&env.store, &restored);
    // Nothing left to do: no downloads the second time.
    assert_eq!(backup(&env, &spec, env.cloud()).files_downloaded, 0);
}

#[test]
fn retention_removes_old_snapshots_but_no_needed_data() {
    let env = Env::new("retention");
    let spec = new_repo(&env);
    for i in 0..3 {
        fs::write(env.root.join("note.txt"), format!("version {i}")).unwrap();
        assert!(backup(&env, &spec, env.cloud()).complete);
    }
    assert_eq!(spec.snapshots("pw").unwrap().len(), 3);
    let mut cfg = BackupConfig::new(env.root.clone(), env.dir.join("journal.txt"));
    cfg.min_free = 0;
    cfg.retention = Some(ibindle_core::Retention {
        daily: 1,
        weekly: 0,
        monthly: 0,
        yearly: 0,
    });
    let out = run_backup(
        &spec,
        "pw",
        env.cloud(),
        &cfg,
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap();
    assert_eq!(out.forgotten, 3);
    assert_eq!(spec.snapshots("pw").unwrap().len(), 1);
    let restored = env.dir.join("out");
    spec.restore_part("pw", "latest", "", &restored, None)
        .unwrap();
    assert_same_tree(&env.store, &restored);
    assert_eq!(
        fs::read_to_string(restored.join("note.txt")).unwrap(),
        "version 2"
    );
}

/// What we write must be readable without us. Needs restic in PATH (CI
/// installs it); skipped otherwise.
#[test]
fn the_official_restic_accepts_our_repository() {
    let restic = |args: &[&str]| {
        std::process::Command::new("restic")
            .args(args)
            .env("RESTIC_PASSWORD", "pw")
            .output()
    };
    if restic(&["version"]).is_err() {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI must run this test: install restic"
        );
        eprintln!("restic is not installed: skipped");
        return;
    }
    let env = Env::new("restic");
    let spec = new_repo(&env);
    // Two snapshots, one removed again: what pruning leaves is checked too.
    backup(&env, &spec, env.cloud());
    fs::write(env.root.join("new.txt"), "new").unwrap();
    fs::write(env.store.join("new.txt"), "new").unwrap();
    let mut cfg = BackupConfig::new(env.root.clone(), env.dir.join("journal.txt"));
    cfg.min_free = 0;
    cfg.retention = Some(ibindle_core::Retention {
        daily: 1,
        weekly: 0,
        monthly: 0,
        yearly: 0,
    });
    let out = run_backup(
        &spec,
        "pw",
        env.cloud(),
        &cfg,
        Arc::new(Quiet),
        &Cancel::default(),
    )
    .unwrap();
    assert_eq!(out.forgotten, 1);
    let ok = |args: &[&str]| {
        let o = restic(args).unwrap();
        let text = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "restic {args:?}: {text}");
    };
    let repo = spec.location.as_str();
    ok(&["--no-cache", "-r", repo, "check", "--read-data"]);
    let out = env.dir.join("out");
    let target = out.to_str().unwrap();
    ok(&[
        "--no-cache",
        "-r",
        repo,
        "restore",
        "latest",
        "--target",
        target,
    ]);
    let root = env.root.canonicalize().unwrap();
    let restored = out.join(root.strip_prefix("/").unwrap());
    for f in ["new.txt", "Проекты/Wi-Fi/план.key", "Документы/отчёт.pdf"] {
        assert_eq!(
            fs::read(env.store.join(f)).unwrap(),
            fs::read(restored.join(f)).unwrap(),
            "{f}"
        );
    }
}
