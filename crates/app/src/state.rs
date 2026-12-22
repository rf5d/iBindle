// SPDX-License-Identifier: GPL-3.0-or-later
//! App settings (JSON next to the journals), the status shared between the
//! worker thread and the menu, and the reporter that feeds it.

use crate::i18n::t;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use ibindle_core::util::state_dir;
use ibindle_core::{Cancel, Phase, Progress, RepoSpec, Reporter};
use serde::{Deserialize, Serialize};

pub const KEYCHAIN_SERVICE: &str = "iBindle";
/// Keychain service used before the project was renamed.
const LEGACY_KEYCHAIN_SERVICE: &str = "iCloud Backpack";

/// What a job does with its source folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    /// Encrypted, versioned snapshots (restic repository).
    Snapshots,
    /// Plain one-way copy of the files.
    Mirror,
}

/// One configured job: a source folder and where it goes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobCfg {
    /// Stable id (history and the UI refer to jobs by it).
    pub id: String,
    pub name: String,
    pub kind: JobKind,
    /// What to protect. None: all of iCloud Drive.
    #[serde(default)]
    pub source: Option<PathBuf>,
    /// Snapshots: the storage, without secrets (those are in the Keychain).
    #[serde(default)]
    pub repo: Option<RepoSpec>,
    /// Mirror: the destination folder.
    #[serde(default)]
    pub mirror: Option<PathBuf>,
    /// When it runs by itself.
    #[serde(default)]
    pub schedule: crate::schedule::Schedule,
    /// When the schedule was set (unix seconds): the first run is the first
    /// scheduled time after it, not right away.
    #[serde(default)]
    pub schedule_since: i64,
}

impl JobCfg {
    pub fn new(kind: JobKind, name: &str) -> JobCfg {
        JobCfg {
            id: new_id(),
            name: name.to_string(),
            kind,
            source: None,
            repo: None,
            mirror: None,
            schedule: Default::default(),
            schedule_since: 0,
        }
    }

    pub fn source_root(&self) -> Result<PathBuf> {
        source_root_of(self.source.as_deref())
    }

    /// True once the destination is set.
    pub fn configured(&self) -> bool {
        match self.kind {
            JobKind::Snapshots => self.repo.is_some(),
            JobKind::Mirror => self.mirror.is_some(),
        }
    }

    /// The destination as a local folder, if it is one.
    pub fn local_dest(&self) -> Option<PathBuf> {
        match self.kind {
            JobKind::Snapshots => self
                .repo
                .as_ref()
                .filter(|r| !r.location.contains(':'))
                .map(|r| PathBuf::from(&r.location)),
            JobKind::Mirror => self.mirror.clone(),
        }
    }

    /// Identifies the destination, local or remote (for "same place" checks).
    pub fn dest_key(&self) -> Option<String> {
        match self.kind {
            JobKind::Snapshots => self.repo.as_ref().map(spec_key),
            JobKind::Mirror => self.mirror.as_ref().map(|p| p.display().to_string()),
        }
    }

    pub fn kind_text(&self) -> &'static str {
        match self.kind {
            JobKind::Snapshots => t("Снапшоты (шифрование, история версий)"),
            JobKind::Mirror => t("Зеркало (обычная копия файлов)"),
        }
    }
}

fn new_id() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("j{n:x}")
}

fn source_root_of(source: Option<&std::path::Path>) -> Result<PathBuf> {
    let p = match source {
        Some(p) => p.to_path_buf(),
        None => ibindle_core::util::default_icloud_root()?,
    };
    p.canonicalize()
        .with_context(|| format!("folder to protect: {}", p.display()))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub jobs: Vec<JobCfg>,
    // Before jobs existed (v0.3): one backup and one mirror of one source.
    // Read once and turned into jobs; never written back.
    #[serde(default, skip_serializing)]
    backup: Option<RepoSpec>,
    #[serde(default, skip_serializing)]
    mirror: Option<PathBuf>,
    #[serde(default, skip_serializing)]
    source: Option<PathBuf>,
}

pub fn config_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("config.json"))
}

pub fn log_path() -> Result<PathBuf> {
    Ok(ibindle_core::util::home()?.join("Library/Logs/iBindle.log"))
}

impl AppConfig {
    pub fn load() -> Result<Self> {
        let p = config_path()?;
        let mut cfg: AppConfig = match fs::read_to_string(&p) {
            Ok(s) => serde_json::from_str(&s).with_context(|| format!("parse {}", p.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("read {}", p.display())),
        };
        if cfg.migrate_legacy() {
            cfg.save()?;
        }
        Ok(cfg)
    }

    /// Turns a v0.3 config (one backup + one mirror) into jobs. Returns true
    /// if anything changed.
    fn migrate_legacy(&mut self) -> bool {
        if !self.jobs.is_empty() || (self.backup.is_none() && self.mirror.is_none()) {
            return false;
        }
        let mut backup_id = None;
        let mut mirror_id = None;
        if let Some(repo) = self.backup.take() {
            let mut j = JobCfg::new(JobKind::Snapshots, t("Бэкап"));
            j.source = self.source.clone();
            j.repo = Some(repo);
            backup_id = Some(j.id.clone());
            self.jobs.push(j);
        }
        if let Some(dest) = self.mirror.take() {
            let mut j = JobCfg::new(JobKind::Mirror, t("Зеркало"));
            // Distinct id even when created in the same nanosecond as the backup.
            j.id.push('m');
            j.source = self.source.clone();
            j.mirror = Some(dest);
            mirror_id = Some(j.id.clone());
            self.jobs.push(j);
        }
        self.source = None;
        History::migrate_legacy(backup_id.as_deref(), mirror_id.as_deref());
        true
    }

    pub fn save(&self) -> Result<()> {
        let p = config_path()?;
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(&p, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }

    pub fn job(&self, id: &str) -> Option<&JobCfg> {
        self.jobs.iter().find(|j| j.id == id)
    }

    pub fn job_mut(&mut self, id: &str) -> Option<&mut JobCfg> {
        self.jobs.iter_mut().find(|j| j.id == id)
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
    .map_err(|e| anyhow::anyhow!("{}", tr!("не удалось сохранить в Связке ключей: {}", e)))?;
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

/// What the worker thread is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Backup,
    Mirror,
    Restore,
}

#[derive(Default)]
pub struct Status {
    /// The running activity and, for backup/mirror, the job's id.
    pub running: Option<(Activity, Option<String>)>,
    /// Jobs waiting to run, in order.
    pub queue: std::collections::VecDeque<String>,
    pub progress: Option<Progress>,
    /// When the running activity started: the UI shows the time elapsed.
    pub started: Option<std::time::Instant>,
    pub last_line: String,
    pub stop_requests: u8,
    /// Set by a finished restore: the UI shows it in Finder.
    pub reveal: Option<PathBuf>,
}

impl Status {
    pub fn running_job(&self) -> Option<&str> {
        self.running.as_ref().and_then(|(_, id)| id.as_deref())
    }

    pub fn is_busy(&self, job: &str) -> bool {
        self.running_job() == Some(job) || self.queue.iter().any(|q| q == job)
    }
}

#[derive(Clone, Default)]
pub struct Shared {
    pub status: Arc<Mutex<Status>>,
    pub cancel: Cancel,
}

/// The outcome of a job's last run started from the app
/// (kept across launches in history.json).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRecord {
    pub finished_unix: i64,
    pub ok: bool,
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct History {
    /// Last run of each job, by job id.
    #[serde(default)]
    pub jobs: HashMap<String, RunRecord>,
    // v0.3 records, moved into `jobs` by migrate_legacy.
    #[serde(default, skip_serializing)]
    backup: Option<RunRecord>,
    #[serde(default, skip_serializing)]
    mirror: Option<RunRecord>,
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

    fn save(&self) {
        if let Ok(p) = Self::path() {
            let _ = fs::create_dir_all(p.parent().unwrap());
            let _ = fs::write(p, serde_json::to_string_pretty(self).unwrap_or_default());
        }
    }

    pub fn record(job: &str, ok: bool, text: &str) {
        let mut h = Self::load();
        h.jobs.insert(
            job.to_string(),
            RunRecord {
                finished_unix: unix_now(),
                ok,
                text: text.to_string(),
            },
        );
        h.save();
    }

    pub fn forget(job: &str) {
        let mut h = Self::load();
        if h.jobs.remove(job).is_some() {
            h.save();
        }
    }

    fn migrate_legacy(backup_id: Option<&str>, mirror_id: Option<&str>) {
        let mut h = Self::load();
        if let (Some(id), Some(r)) = (backup_id, h.backup.take()) {
            h.jobs.insert(id.to_string(), r);
        }
        if let (Some(id), Some(r)) = (mirror_id, h.mirror.take()) {
            h.jobs.insert(id.to_string(), r);
        }
        h.save();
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
        0 => tr!("сегодня в {}", hm),
        1 => tr!("вчера в {}", hm),
        _ if t.year() == now.year() => {
            tr!("{} в {}", t.strftime(crate::i18n::day_format()), hm)
        }
        _ => tr!("{} в {}", t.strftime(crate::i18n::date_format()), hm),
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

/// A status line: text and an SF Symbol name.
pub type Line = (String, &'static str);

const OK: &str = "checkmark.circle";
const WARN: &str = "exclamationmark.triangle";

/// Last result of a job when idle: "сегодня в 15:04 — завершён".
pub fn idle_line(job: &JobCfg, h: &History) -> Line {
    if !job.configured() {
        return (t("не настроено").into(), "gearshape");
    }
    let rec = h.jobs.get(&job.id);
    match job.kind {
        JobKind::Snapshots => {
            let snap = job.repo.as_ref().and_then(local_snapshot_time);
            match (rec, snap) {
                (Some(r), s) if s.is_none_or(|s| r.finished_unix + 120 >= s) => (
                    format!("{} — {}", when(r.finished_unix), r.text),
                    if r.ok { OK } else { WARN },
                ),
                (_, Some(s)) => (tr!("последний снапшот {}", when(s)), OK),
                _ => (t("ещё не запускалось").into(), "clock"),
            }
        }
        JobKind::Mirror => {
            let last = job
                .mirror
                .as_deref()
                .and_then(ibindle_core::mirror::load_last_run);
            match (rec, last) {
                (Some(r), l)
                    if l.as_ref()
                        .is_none_or(|l| r.finished_unix + 120 >= l.finished_unix) =>
                {
                    (
                        format!("{} — {}", when(r.finished_unix), r.text),
                        if r.ok { OK } else { WARN },
                    )
                }
                (_, Some(l)) => (
                    format!("{} — {}", when(l.finished_unix), mirror_summary(&l)),
                    if l.failed > 0 || l.stopped { WARN } else { OK },
                ),
                _ => (t("ещё не запускалось").into(), "clock"),
            }
        }
    }
}

pub fn mirror_summary(l: &ibindle_core::mirror::LastRun) -> String {
    let mut s = tr!("скопировано {}, в архив {}", l.copied, l.archived);
    if l.deleted > 0 {
        s.push_str(&tr!(", удалено {}", l.deleted));
    }
    if l.problems > 0 {
        s.push_str(&tr!(", пропущено {}", l.problems));
    }
    if l.failed > 0 {
        s.push_str(&tr!(", ошибок {}", l.failed));
    }
    if l.stopped {
        s.push_str(t(" (остановлено)"));
    }
    s
}

/// Progress of the running activity: (phase line, details line, fraction 0..1).
pub struct Live {
    pub phase: String,
    /// The phase without the leading "Running", for the job list.
    pub short: String,
    pub details: String,
    pub fraction: Option<f64>,
}

impl Shared {
    /// What the worker is doing right now, if anything.
    pub fn live(&self) -> Option<Live> {
        let s = self.status.lock().unwrap();
        let (activity, _) = s.running.as_ref()?;
        let what = match activity {
            Activity::Backup => t("бэкап"),
            Activity::Mirror => t("зеркало"),
            Activity::Restore => t("восстановление"),
        };
        let stopping = if s.stop_requests > 0 {
            t(" (останавливается…)")
        } else {
            ""
        };
        let Some(p) = &s.progress else {
            return Some(Live {
                phase: tr!("Идёт {}: запуск…{}", what, stopping),
                short: format!("{what}: {}{stopping}", t("запуск…")),
                details: s
                    .started
                    .map(|t0| tr!("прошло {}", elapsed(t0.elapsed())))
                    .unwrap_or_default(),
                fraction: None,
            });
        };
        let phase = match p.phase {
            Phase::Scanning => t("проверка"),
            Phase::Downloading => t("скачивание из iCloud"),
            Phase::Snapshot => t("сохранение снапшота"),
            Phase::Copying => t("копирование"),
            Phase::Restoring => t("запись файлов"),
            Phase::Finishing => t("возврат файлов в iCloud"),
            Phase::Done => t("готово"),
            Phase::Stopped => t("остановлено"),
            Phase::Failed => t("ошибка"),
        };
        let mut details = String::new();
        let mut fraction = None;
        if p.total_files == 0 && p.total_bytes > 0 {
            details = tr!(
                "{} из {}",
                ibindle_core::util::human(p.done_bytes),
                ibindle_core::util::human(p.total_bytes)
            );
            fraction = Some(p.done_bytes as f64 / p.total_bytes as f64);
        } else if p.total_files > 0 {
            details = tr!("{} из {} файлов", p.done_files, p.total_files);
            fraction = Some(p.done_files as f64 / p.total_files as f64);
        }
        if let Some(t0) = s.started
            && !details.is_empty()
        {
            details.push_str(&tr!(" · прошло {}", elapsed(t0.elapsed())));
        }
        if let Some(eta) = p.eta
            && !details.is_empty()
        {
            details.push_str(&tr!(" · осталось ≈ {}", duration_ru(eta)));
        }
        Some(Live {
            phase: tr!("Идёт {}: {}{}", what, phase, stopping),
            short: format!("{what}: {phase}{stopping}"),
            details,
            fraction: fraction.map(|f| f.clamp(0.0, 1.0)),
        })
    }

    /// One status line for a job: running, queued or its last result.
    pub fn job_line(&self, job: &JobCfg, h: &History) -> Line {
        let (running, queued) = {
            let s = self.status.lock().unwrap();
            (
                s.running_job() == Some(job.id.as_str()),
                s.queue.iter().position(|q| *q == job.id),
            )
        };
        if running {
            let live = self.live();
            let text = match live {
                Some(l) if !l.details.is_empty() => format!("{} · {}", l.short, l.details),
                Some(l) => l.short,
                None => t("запуск…").into(),
            };
            return (text, "arrow.triangle.2.circlepath");
        }
        if let Some(n) = queued {
            return (tr!("в очереди ({})", n + 1), "hourglass");
        }
        idle_line(job, h)
    }

    /// Short text next to the menu bar icon.
    pub fn badge(&self) -> String {
        match self.live() {
            None => String::new(),
            Some(Live {
                fraction: Some(f), ..
            }) => format!(" {}%", (f * 100.0) as u32),
            Some(_) => " …".into(),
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

/// Time since the start: "0 мин", "14 мин", "2 ч 5 мин".
pub fn elapsed(d: std::time::Duration) -> String {
    let m = d.as_secs() / 60;
    match m {
        0..60 => tr!("{} мин", m),
        60..1440 => tr!("{} ч {} мин", m / 60, m % 60),
        _ => tr!("{} д {} ч", m / 1440, (m % 1440) / 60),
    }
}

/// "2 ч 23 мин", "14 мин", "меньше минуты": remaining time in the UI.
pub fn duration_ru(d: std::time::Duration) -> String {
    let m = d.as_secs() / 60;
    match m {
        0 => t("меньше минуты").into(),
        1..60 => tr!("{} мин", m),
        60..1440 => tr!("{} ч {} мин", m / 60, m % 60),
        _ => tr!("{} д {} ч", m / 1440, (m % 1440) / 60),
    }
}
