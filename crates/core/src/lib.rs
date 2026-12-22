// SPDX-License-Identifier: GPL-3.0-or-later
//! iBindle core: back up iCloud Drive, including files that exist only
//! in the cloud, into restic repositories (snapshots) or into a plain folder
//! (mirror).

pub mod cloud;
pub mod engine;
pub mod fetch;
pub mod journal;
pub mod mirror;
pub mod repo;
pub mod report;
pub mod source;
pub mod ssh;
pub mod util;

pub use cloud::{Cloud, FakeCloud};
pub use engine::{BackupConfig, BackupOutcome, run_backup};
pub use mirror::{DeletedPolicy, MirrorConfig, MirrorOutcome, PolicyRequired, run_mirror};
pub use repo::{RepoSpec, Retention, WrongPassword};
pub use report::{Cancel, Phase, Progress, Reporter, StdoutReporter};
pub use rustic_core::jiff;

#[cfg(target_os = "macos")]
pub use cloud::ICloud;

/// The cloud implementation for this platform (iCloud on macOS).
pub fn native_cloud() -> anyhow::Result<std::sync::Arc<dyn Cloud>> {
    #[cfg(target_os = "macos")]
    {
        Ok(std::sync::Arc::new(cloud::ICloud))
    }
    #[cfg(not(target_os = "macos"))]
    {
        anyhow::bail!("real iCloud is only available on macOS; use a fake cloud for testing")
    }
}
