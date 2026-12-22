// SPDX-License-Identifier: GPL-3.0-or-later
//! `ibindle`: command-line interface to iBindle.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use ibindle_core::mirror::POLICY_EXPLANATION_EN;
use ibindle_core::util::{FsKind, default_icloud_root, human, journal_path};
use ibindle_core::{
    BackupConfig, Cancel, Cloud, DeletedPolicy, FakeCloud, MirrorConfig, PolicyRequired, RepoSpec,
    Retention, StdoutReporter, native_cloud,
};

#[derive(Parser)]
#[command(
    name = "ibindle",
    version,
    about = "iBindle: back up iCloud Drive, including cloud-only files"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Clone)]
struct RepoArgs {
    /// Repository: a folder, opendal:s3, opendal:sftp, opendal:webdav, rest:URL
    #[arg(long, env = "IBINDLE_REPO")]
    repo: String,
    /// Backend option key=value (repeatable), e.g. -o bucket=my-backups
    #[arg(short = 'o', long = "option", value_name = "KEY=VALUE")]
    options: Vec<String>,
    /// Repository password (or use --password-file)
    #[arg(long, env = "IBINDLE_PASSWORD", hide_env_values = true)]
    password: Option<String>,
    #[arg(long)]
    password_file: Option<PathBuf>,
}

impl RepoArgs {
    fn spec(&self) -> Result<RepoSpec> {
        RepoSpec::new(&self.repo).with_options(self.options.iter().map(String::as_str))
    }
    fn password(&self) -> Result<String> {
        if let Some(p) = &self.password {
            return Ok(p.clone());
        }
        if let Some(f) = &self.password_file {
            let s = std::fs::read_to_string(f).with_context(|| format!("read {}", f.display()))?;
            return Ok(s.trim_end_matches(['\n', '\r']).to_string());
        }
        bail!("no password: set IBINDLE_PASSWORD or use --password-file")
    }
}

#[derive(Args, Clone)]
struct CloudArgs {
    /// TESTING: use a fake cloud whose file contents live in this folder
    #[arg(long)]
    fake_cloud: Option<PathBuf>,
    /// TESTING: simulated download speed of the fake cloud, KB/s (0 = instant)
    #[arg(long, default_value_t = 0)]
    fake_speed_kbps: u64,
}

impl CloudArgs {
    fn cloud(&self, root: &std::path::Path) -> Result<Arc<dyn Cloud>> {
        match &self.fake_cloud {
            Some(store) => Ok(Arc::new(FakeCloud::new(
                root,
                store,
                self.fake_speed_kbps * 1024,
            )?)),
            None => native_cloud(),
        }
    }
}

#[derive(Args, Clone)]
struct TransferArgs {
    /// Files downloaded at once
    #[arg(long, default_value_t = 12)]
    parallel: usize,
    /// At most this many files per batch
    #[arg(long, default_value_t = 300)]
    batch_files: usize,
    /// Never let free space on this Mac drop below this many gigabytes
    #[arg(long, default_value_t = 5)]
    min_free_gb: u64,
    /// Per-file download timeout, seconds (big files get more, by size)
    #[arg(long, default_value_t = 900)]
    timeout: u64,
}

#[derive(Clone, Copy, ValueEnum)]
enum PolicyArg {
    /// Move to _Archive/<date>/, delete after --archive-days
    Archive,
    /// Move to _Archive/<date>/, never delete
    Keep,
    /// Delete immediately (the copy exactly follows iCloud)
    Delete,
}

#[derive(Clone, Copy, ValueEnum)]
enum FsArg {
    Fat32,
    Exfat,
    Smb,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a new repository
    Init {
        #[command(flatten)]
        repo: RepoArgs,
    },
    /// Back up iCloud Drive into the repository, in resumable batches
    Backup {
        #[command(flatten)]
        repo: RepoArgs,
        /// Folder to back up. Default: iCloud Drive
        #[arg(long)]
        root: Option<PathBuf>,
        /// At most this many megabytes per batch
        #[arg(long, default_value_t = 200)]
        batch_mb: u64,
        /// Stop after N batches
        #[arg(long)]
        max_batches: Option<usize>,
        /// After a finished backup, delete old snapshots except the newest one
        /// of each of the last N days
        #[arg(long, value_name = "N", default_value_t = 0)]
        keep_daily: u16,
        /// … weeks
        #[arg(long, value_name = "N", default_value_t = 0)]
        keep_weekly: u16,
        /// … months
        #[arg(long, value_name = "N", default_value_t = 0)]
        keep_monthly: u16,
        /// … years. Without any --keep option all snapshots are kept
        #[arg(long, value_name = "N", default_value_t = 0)]
        keep_yearly: u16,
        #[command(flatten)]
        transfer: TransferArgs,
        #[command(flatten)]
        cloud: CloudArgs,
    },
    /// List snapshots
    Snapshots {
        #[command(flatten)]
        repo: RepoArgs,
    },
    /// Restore a snapshot into a folder
    Restore {
        #[command(flatten)]
        repo: RepoArgs,
        dest: PathBuf,
        #[arg(long, default_value = "latest")]
        snapshot: String,
        /// Restore only this file or folder (path inside the backed-up folder);
        /// its contents go straight into DEST
        #[arg(long)]
        path: Option<String>,
    },
    /// Mirror iCloud Drive into an ordinary folder (disk, flash drive, SMB share)
    Mirror {
        /// Destination folder
        #[arg(long)]
        dest: PathBuf,
        /// Source folder. Default: iCloud Drive
        #[arg(long)]
        source: Option<PathBuf>,
        /// What to do with files deleted or replaced in iCloud (asked once per destination)
        #[arg(long, value_enum)]
        deleted: Option<PolicyArg>,
        /// With --deleted archive: keep archived files this many days
        #[arg(long, default_value_t = 30)]
        archive_days: u32,
        /// Required together with --deleted delete
        #[arg(long)]
        i_understand_deletions_propagate: bool,
        /// Confirm changing the policy of a destination that already has one
        #[arg(long)]
        change_policy: bool,
        /// Show what would happen without changing anything
        #[arg(long)]
        dry_run: bool,
        /// TESTING: treat the destination as this filesystem
        #[arg(long, value_enum)]
        assume_fs: Option<FsArg>,
        #[command(flatten)]
        transfer: TransferArgs,
        #[command(flatten)]
        cloud: CloudArgs,
    },
    /// TESTING: build a fake iCloud from an ordinary folder
    FakeSetup {
        source: PathBuf,
        root: PathBuf,
        store: PathBuf,
        /// Files at least this big (KB) become cloud-only
        #[arg(long, default_value_t = 16)]
        min_cloud_kb: u64,
    },
}

fn main() {
    // Exit quietly when the output pipe closes (e.g. `| head`).
    // SAFETY: a signal disposition and an environment variable, set at
    // startup, before any threads.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        ibindle_core::ssh::init();
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn,opendal=off"))
        .init();
    let cancel = Cancel::default();
    let c = cancel.clone();
    ctrlc::set_handler(move || {
        if c.request() == 1 {
            eprintln!("\n^C: finishing the current step cleanly. Press ^C again to abort now.");
        } else {
            eprintln!("\nAborting. Downloaded files will be evicted by the next run.");
            std::process::exit(130);
        }
    })
    .expect("install Ctrl-C handler");

    let result = run(Cli::parse(), &cancel);
    ibindle_core::ssh::finish();
    if let Ok(all_saved) = result {
        // Like restic: 3 = finished, but some files could not be read or copied.
        std::process::exit(if all_saved { 0 } else { 3 });
    }
    if let Err(e) = result {
        if e.downcast_ref::<PolicyRequired>().is_some() {
            eprintln!("{POLICY_EXPLANATION_EN}\n");
            eprintln!("Run the mirror again with one of:");
            eprintln!(
                "  --deleted archive --archive-days 30     (recommended; pick your number of days)"
            );
            eprintln!("  --deleted keep");
            eprintln!("  --deleted delete --i-understand-deletions-propagate");
            std::process::exit(2);
        }
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

/// Runs the command. Ok(false): done, but some files were left out.
fn run(cli: Cli, cancel: &Cancel) -> Result<bool> {
    let reporter = Arc::new(StdoutReporter::default());
    match cli.cmd {
        Cmd::FakeSetup {
            source,
            root,
            store,
            min_cloud_kb,
        } => {
            let (cloud, local) = FakeCloud::setup(&source, &root, &store, min_cloud_kb * 1024)?;
            println!(
                "Fake iCloud ready: {cloud} cloud-only files, {local} local files in {}",
                root.display()
            );
        }
        Cmd::Init { repo } => {
            let spec = repo.spec()?;
            let id = spec.init(&repo.password()?)?;
            println!(
                "Created repository {} (id {})",
                spec.display(),
                &id[..8.min(id.len())]
            );
            println!("Keep the password safe: without it the backup cannot be read by anyone.");
        }
        Cmd::Backup {
            repo,
            root,
            batch_mb,
            max_batches,
            keep_daily,
            keep_weekly,
            keep_monthly,
            keep_yearly,
            transfer,
            cloud,
        } => {
            let spec = repo.spec()?;
            let root = match root {
                Some(r) => r,
                None => default_icloud_root()?,
            }
            .canonicalize()
            .context("folder to back up")?;
            let cloud_impl = cloud.cloud(&root)?;
            let mut cfg =
                BackupConfig::new(root.clone(), journal_path("backup", &spec.location, &root)?);
            cfg.batch_bytes = batch_mb * 1024 * 1024;
            cfg.batch_files = transfer.batch_files.max(1);
            cfg.parallel = transfer.parallel.max(1);
            cfg.min_free = transfer.min_free_gb * 1024 * 1024 * 1024;
            cfg.timeout = Duration::from_secs(transfer.timeout);
            cfg.max_batches = max_batches;
            let keep = Retention {
                daily: keep_daily,
                weekly: keep_weekly,
                monthly: keep_monthly,
                yearly: keep_yearly,
            };
            cfg.retention = [keep_daily, keep_weekly, keep_monthly, keep_yearly]
                .iter()
                .any(|n| *n > 0)
                .then_some(keep);
            println!(
                "Cloud: {}   repository: {}",
                cloud_impl.name(),
                spec.display()
            );
            let out = ibindle_core::run_backup(
                &spec,
                &repo.password()?,
                cloud_impl,
                &cfg,
                reporter,
                cancel,
            )?;
            if out.unreadable > 0 {
                eprintln!(
                    "warning: {} files or folders could not be read",
                    out.unreadable
                );
            }
            return Ok(out.failed == 0 && out.unreadable == 0);
        }
        Cmd::Snapshots { repo } => {
            let spec = repo.spec()?;
            let snapshots = spec.snapshots(&repo.password()?)?;
            println!(
                "{:<10} {:<20} {:<20} {:>8} {:>10}  paths",
                "id", "time", "tags", "files", "added"
            );
            for s in snapshots {
                let (files, added) = s
                    .summary
                    .as_ref()
                    .map_or((0, 0), |m| (m.total_files_processed, m.data_added));
                let tags: Vec<&str> = [
                    ibindle_core::engine::TAG,
                    ibindle_core::engine::LEGACY_TAG,
                    "partial",
                    "complete",
                ]
                .into_iter()
                .filter(|t| s.tags.contains(t))
                .collect();
                println!(
                    "{:<10} {:<20} {:<20} {:>8} {:>10}  {}",
                    &s.id.to_string()[..8],
                    s.time.strftime("%Y-%m-%d %H:%M:%S").to_string(),
                    tags.join(","),
                    files,
                    human(added),
                    s.paths.iter().cloned().collect::<Vec<_>>().join(" ")
                );
            }
        }
        Cmd::Restore {
            repo,
            dest,
            snapshot,
            path,
        } => match path {
            Some(sub) => {
                let out = repo.spec()?.restore_part(
                    &repo.password()?,
                    &snapshot,
                    &sub,
                    &dest,
                    Some(reporter.clone()),
                )?;
                println!("Restored to {}", out.display());
            }
            None => {
                repo.spec()?.restore(
                    &repo.password()?,
                    &snapshot,
                    &dest,
                    Some(reporter.clone()),
                )?;
                println!("Restored to {}", dest.display());
            }
        },
        Cmd::Mirror {
            dest,
            source,
            deleted,
            archive_days,
            i_understand_deletions_propagate,
            change_policy,
            dry_run,
            assume_fs,
            transfer,
            cloud,
        } => {
            let policy = match deleted {
                None => None,
                Some(PolicyArg::Archive) if archive_days == 0 => {
                    bail!("--archive-days must be at least 1")
                }
                Some(PolicyArg::Archive) => Some(DeletedPolicy::Archive { days: archive_days }),
                Some(PolicyArg::Keep) => Some(DeletedPolicy::Keep),
                Some(PolicyArg::Delete) if !i_understand_deletions_propagate => {
                    return Err(anyhow!(
                        "--deleted delete means a file deleted in iCloud is also deleted from the copy at the next run.\n\
                         If that is really what you want, add --i-understand-deletions-propagate"
                    ));
                }
                Some(PolicyArg::Delete) => Some(DeletedPolicy::Delete),
            };
            let source = match source {
                Some(s) => s,
                None => default_icloud_root()?,
            }
            .canonicalize()
            .context("source folder")?;
            let cloud_impl = cloud.cloud(&source)?;
            let journal = journal_path("mirror", &dest.to_string_lossy(), &source)?;
            let mut cfg = MirrorConfig::new(source, dest, journal);
            cfg.policy = policy;
            cfg.change_policy = change_policy;
            cfg.parallel = transfer.parallel.max(1);
            cfg.batch_files = transfer.batch_files.max(1);
            cfg.min_free = transfer.min_free_gb * 1024 * 1024 * 1024;
            cfg.timeout = Duration::from_secs(transfer.timeout);
            cfg.dry_run = dry_run;
            cfg.assume_fs = assume_fs.map(|f| match f {
                FsArg::Fat32 => FsKind::Fat32,
                FsArg::Exfat => FsKind::ExFat,
                FsArg::Smb => FsKind::Smb,
            });
            let out = ibindle_core::run_mirror(cloud_impl, &cfg, reporter, cancel)?;
            return Ok(out.failed.is_empty());
        }
    }
    Ok(true)
}
