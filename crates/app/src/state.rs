// SPDX-License-Identifier: GPL-3.0-or-later
//! App settings (JSON next to the journals), the status shared between the
//! worker thread and the menu, and the reporter that feeds it.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use ibindle_core::util::{human_duration, state_dir};
use ibindle_core::{Cancel, Phase, Progress, RepoSpec, Reporter};
use serde::{Deserialize, Serialize};

pub const KEYCHAIN_SERVICE: &str = "iBindle";
/// Keychain service used before the project was renamed.
const LEGACY_KEYCHAIN_SERVICE: &str = "iCloud Backpack";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AppConfig {
    /// Where snapshots go. For S3/SFTP/WebDAV edit this file by hand:
    /// {"backup": {"location": "opendal:s3", "options": {"bucket": "...", ...}}}
    #[serde(default)]
    pub backup: Option<RepoSpec>,
    /// Folder that receives the mirror.
    #[serde(default)]
    pub mirror: Option<PathBuf>,
    /// What to back up / mirror. Default: all of iCloud Drive. Set to a
    /// subfolder to protect only part of it.
    #[serde(default)]
    pub source: Option<PathBuf>,
}

pub fn config_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("config.json"))
}

pub fn log_path() -> Result<PathBuf> {
    Ok(ibindle_core::util::home()?.join("Library/Logs/iBindle.log"))
}

impl AppConfig {
    pub fn source_root(&self) -> Result<PathBuf> {
        let p = match &self.source {
            Some(p) => p.clone(),
            None => ibindle_core::util::default_icloud_root()?,
        };
        p.canonicalize()
            .with_context(|| format!("folder to protect: {}", p.display()))
    }

    pub fn load() -> Result<Self> {
        let p = config_path()?;
        match fs::read_to_string(&p) {
            Ok(s) => serde_json::from_str(&s).with_context(|| format!("parse {}", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
        }
    }

    pub fn save(&self) -> Result<()> {
        let p = config_path()?;
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(&p, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

/// Backend options that are secrets: kept in the Keychain, never in config.json.
pub const SECRET_KEYS: &[&str] = &["secret_access_key", "password", "key_passphrase"];

/// Identifies one storage location (without secrets): used as Keychain account.
pub fn spec_key(spec: &RepoSpec) -> String {
    let opts: Vec<String> = spec
        .options
        .iter()
        .filter(|(k, _)| !SECRET_KEYS.contains(&k.as_str()))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    if opts.is_empty() {
        spec.location.clone()
    } else {
        format!("{}|{}", spec.location, opts.join("&"))
    }
}

/// Keychain values read during this launch. macOS may ask the user to allow
/// each read, so every item is read at most once per launch.
fn keychain_cache() -> &'static Mutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn keychain_get(account: &str) -> Option<String> {
    if let Some(v) = keychain_cache().lock().unwrap().get(account) {
        return v.clone();
    }
    let read = |service| {
        security_framework::passwords::get_generic_password(service, account)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
    };
    let v = read(KEYCHAIN_SERVICE).or_else(|| {
        // Saved under the project's old name: copy it to the new one.
        let v = read(LEGACY_KEYCHAIN_SERVICE)?;
        let _ = security_framework::passwords::set_generic_password(
            KEYCHAIN_SERVICE,
            account,
            v.as_bytes(),
        );
        Some(v)
    });
    keychain_cache()
        .lock()
        .unwrap()
        .insert(account.to_string(), v.clone());
    v
}

pub fn keychain_set(account: &str, secret: &str) -> Result<()> {
    security_framework::passwords::set_generic_password(
        KEYCHAIN_SERVICE,
        account,
        secret.as_bytes(),
    )
    .map_err(|e| anyhow::anyhow!("не удалось сохранить в Связке ключей: {e}"))?;
    keychain_cache()
        .lock()
        .unwrap()
        .insert(account.to_string(), Some(secret.to_string()));
    Ok(())
}

/// Moves secret options into the Keychain; returns the spec without them.
pub fn store_secrets(full: &RepoSpec) -> Result<RepoSpec> {
    let mut bare = full.clone();
    bare.options
        .retain(|k, _| !SECRET_KEYS.contains(&k.as_str()));
    let key = spec_key(&bare);
    for k in SECRET_KEYS {
        if let Some(v) = full.options.get(*k) {
            keychain_set(&format!("{key}#{k}"), v)?;
        }
    }
    Ok(bare)
}

/// Adds the secret options back from the Keychain.
pub fn load_secrets(bare: &RepoSpec) -> RepoSpec {
    let mut full = bare.clone();
    let key = spec_key(bare);
    for k in SECRET_KEYS {
        if let Some(v) = keychain_get(&format!("{key}#{k}")) {
            full.options.insert((*k).to_string(), v);
        }
    }
    full
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Job {
    Backup,
    Mirror,
    Restore,
}

#[derive(Default)]
pub struct Status {
    pub running: Option<Job>,
    pub progress: Option<Progress>,
    pub last_line: String,
    pub stop_requests: u8,
    /// Set by a finished restore: the UI shows it in Finder.
    pub reveal: Option<PathBuf>,
}

#[derive(Clone, Default)]
pub struct Shared {
    pub status: Arc<Mutex<Status>>,
    pub cancel: Cancel,
}

/// The outcome of the last backup / mirror run started from the app
/// (kept across launches in history.json).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRecord {
    pub finished_unix: i64,
    pub ok: bool,
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct History {
    #[serde(default)]
    pub backup: Option<RunRecord>,
    #[serde(default)]
    pub mirror: Option<RunRecord>,
}

impl History {
    fn path() -> Result<PathBuf> {
        Ok(state_dir()?.join("history.json"))
    }

    pub fn load() -> History {
        Self::path()
            .ok()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn record(job: Job, ok: bool, text: &str) {
        let mut h = Self::load();
        let r = Some(RunRecord {
            finished_unix: unix_now(),
            ok,
            text: text.to_string(),
        });
        match job {
            Job::Backup => h.backup = r,
            Job::Mirror => h.mirror = r,
            Job::Restore => return,
        }
        if let Ok(p) = Self::path() {
            let _ = fs::create_dir_all(p.parent().unwrap());
            let _ = fs::write(p, serde_json::to_string_pretty(&h).unwrap_or_default());
        }
    }
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// "сегодня в 15:04", "вчера в 22:10", "18.12 в 09:12", "18.12.2025 в 09:12".
pub fn when(unix: i64) -> String {
    use ibindle_core::jiff::{Timestamp, tz::TimeZone};
    let Ok(ts) = Timestamp::from_second(unix) else {
        return "?".into();
    };
    let t = ts.to_zoned(TimeZone::system());
    let now = Timestamp::now().to_zoned(TimeZone::system());
    let days = (now.date() - t.date()).get_days();
    let hm = t.strftime("%H:%M");
    match days {
        0 => format!("сегодня в {hm}"),
        1 => format!("вчера в {hm}"),
        _ if t.year() == now.year() => format!("{} в {hm}", t.strftime("%d.%m")),
        _ => format!("{} в {hm}", t.strftime("%d.%m.%Y")),
    }
}

/// Time of the newest snapshot file of a local-folder repository.
fn local_snapshot_time(spec: &RepoSpec) -> Option<i64> {
    if spec.location.contains(':') {
        return None;
    }
    fs::read_dir(PathBuf::from(&spec.location).join("snapshots"))
        .ok()?
        .flatten()
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
}

/// One menu line: text and an SF Symbol name.
pub type Line = (String, &'static str);

fn backup_line(cfg: &AppConfig, h: &History) -> Line {
    let Some(spec) = &cfg.backup else {
        return ("Бэкап не настроен".into(), "archivebox");
    };
    let snap = local_snapshot_time(spec);
    match (&h.backup, snap) {
        (Some(r), s) if s.is_none_or(|s| r.finished_unix + 120 >= s) => (
            format!("Бэкап: {} — {}", when(r.finished_unix), r.text),
            if r.ok {
                "checkmark.circle"
            } else {
                "exclamationmark.triangle"
            },
        ),
        (_, Some(s)) => (
            format!("Бэкап: последний снапшот {}", when(s)),
            "checkmark.circle",
        ),
        _ => ("Бэкап ещё не делался".into(), "clock"),
    }
}

fn mirror_line(cfg: &AppConfig, h: &History) -> Line {
    let Some(dest) = &cfg.mirror else {
        return ("Зеркало не настроено".into(), "externaldrive");
    };
    let last = ibindle_core::mirror::load_last_run(dest);
    match (&h.mirror, last) {
        (Some(r), l)
            if l.as_ref()
                .is_none_or(|l| r.finished_unix + 120 >= l.finished_unix) =>
        {
            (
                format!("Зеркало: {} — {}", when(r.finished_unix), r.text),
                if r.ok {
                    "checkmark.circle"
                } else {
                    "exclamationmark.triangle"
                },
            )
        }
        (_, Some(l)) => (
            format!(
                "Зеркало: {} — {}",
                when(l.finished_unix),
                mirror_summary(&l)
            ),
            if l.failed > 0 || l.stopped {
                "exclamationmark.triangle"
            } else {
                "checkmark.circle"
            },
        ),
        _ => ("Зеркало ещё не обновлялось".into(), "clock"),
    }
}

pub fn mirror_summary(l: &ibindle_core::mirror::LastRun) -> String {
    let mut s = format!("скопировано {}, в архив {}", l.copied, l.archived);
    if l.deleted > 0 {
        s.push_str(&format!(", удалено {}", l.deleted));
    }
    if l.problems > 0 {
        s.push_str(&format!(", пропущено {}", l.problems));
    }
    if l.failed > 0 {
        s.push_str(&format!(", ошибок {}", l.failed));
    }
    if l.stopped {
        s.push_str(" (остановлено)");
    }
    s
}

impl Shared {
    /// The two status lines at the top of the menu. Idle: last backup and last
    /// mirror. Running: what is going on, and the progress.
    pub fn lines(&self, cfg: &AppConfig) -> [Line; 2] {
        let s = self.status.lock().unwrap();
        let Some(job) = s.running else {
            drop(s);
            let h = History::load();
            return [backup_line(cfg, &h), mirror_line(cfg, &h)];
        };
        let what = match job {
            Job::Backup => "Идёт бэкап",
            Job::Mirror => "Обновляется зеркало",
            Job::Restore => "Идёт восстановление",
        };
        let stopping = if s.stop_requests > 0 {
            " (останавливается…)"
        } else {
            ""
        };
        let Some(p) = &s.progress else {
            return [
                (
                    format!("{what}: запуск…{stopping}"),
                    "arrow.triangle.2.circlepath",
                ),
                (String::new(), ""),
            ];
        };
        let phase = match p.phase {
            Phase::Scanning => "проверка",
            Phase::Downloading => "скачивание из iCloud",
            Phase::Snapshot => "сохранение снапшота",
            Phase::Copying => "копирование",
            Phase::Restoring => "запись файлов",
            Phase::Finishing => "возврат файлов в iCloud",
            Phase::Done => "готово",
            Phase::Stopped => "остановлено",
            Phase::Failed => "ошибка",
        };
        let mut details = String::new();
        if p.total_files == 0 && p.total_bytes > 0 {
            details = format!(
                "{} из {}",
                ibindle_core::util::human(p.done_bytes),
                ibindle_core::util::human(p.total_bytes)
            );
        } else if p.total_files > 0 {
            details = format!("{} из {} файлов", p.done_files, p.total_files);
        }
        if let Some(eta) = p.eta
            && !details.is_empty()
        {
            details.push_str(&format!(" · осталось ≈ {}", human_duration(eta)));
        }
        [
            (
                format!("{what}: {phase}{stopping}"),
                "arrow.triangle.2.circlepath",
            ),
            (details, "hourglass"),
        ]
    }

    /// Short text next to the menu bar icon.
    pub fn badge(&self) -> String {
        let s = self.status.lock().unwrap();
        match (&s.running, &s.progress) {
            (None, _) => String::new(),
            (Some(_), Some(p)) if p.total_files > 0 => {
                format!(" {}%", p.done_files * 100 / p.total_files.max(1))
            }
            (Some(_), Some(p)) if p.total_bytes > 0 && p.done_bytes > 0 => {
                format!(" {}%", p.done_bytes * 100 / p.total_bytes)
            }
            (Some(_), _) => " …".into(),
        }
    }
}

/// Feeds the shared status and appends every line to the log file.
pub struct AppReporter {
    pub shared: Shared,
}

impl Reporter for AppReporter {
    fn line(&self, msg: &str) {
        if let Ok(p) = log_path()
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p)
        {
            let now = ibindle_core::util::timestamp();
            for l in msg.lines() {
                let _ = writeln!(f, "{now}  {l}");
            }
        }
        self.shared.status.lock().unwrap().last_line = msg.lines().last().unwrap_or("").to_string();
    }

    fn progress(&self, p: &Progress) {
        self.shared.status.lock().unwrap().progress = Some(p.clone());
    }
}
