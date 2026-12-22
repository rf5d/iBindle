// SPDX-License-Identifier: GPL-3.0-or-later
//! The app: a menu bar icon with a short status menu, and the main window
//! (jobs on the left, the selected job's tabs on the right). A timer copies the
//! worker's status into both and starts scheduled and queued jobs one by one.
//!
//! All AppKit calls happen on the main thread (enforced by `MainThreadMarker`
//! and `MainThreadOnly`). Jobs run on a worker thread that only touches
//! `Shared` (a Mutex), never AppKit.

use crate::i18n::t;
use std::cell::{Cell, OnceCell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Result, anyhow, bail};
use ibindle_core::mirror::{self, MirrorSettings, POLICY_EXPLANATION, POLICY_EXPLANATION_EN};
use ibindle_core::repo::{SnapEntry, SnapshotFile, is_complete, snapshot_files};
use ibindle_core::util::{journal_path, timestamp};
use ibindle_core::{
    BackupConfig, Cancel, DeletedPolicy, MirrorConfig, RepoSpec, Reporter, WrongPassword,
    native_cloud, run_backup, run_mirror,
};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSImage, NSMenu, NSMenuItem, NSModalResponseOK, NSOpenPanel,
    NSSecureTextField, NSStatusBar, NSStatusItem, NSTabView, NSTabViewDelegate, NSTabViewItem,
    NSTableViewSelectionDidChangeNotification, NSTextField, NSVariableStatusItemLength, NSView,
    NSWindowDelegate, NSWorkspace,
};
use objc2_foundation::{
    MainThreadMarker, NSActivityOptions, NSArray, NSInteger, NSNotification, NSNotificationCenter,
    NSObject, NSObjectProtocol, NSPoint, NSProcessInfo, NSRect, NSSize, NSString, NSTimer, NSURL,
    ns_string,
};

use crate::settings::{SettingsUi, friendly_path};
use crate::state::{
    Activity, AppConfig, AppReporter, History, JobCfg, JobKind, Level, Shared, config_path,
    keychain_get, keychain_set, load_secrets, log_path, spec_key, store_secrets, without_secrets,
};
use crate::tree::Tree;
use crate::window::{
    MainUi, Row, RowState, TAB_OVERVIEW, TAB_RESTORE, TAB_SETTINGS, set_status_icon,
};

#[derive(Default)]
pub struct Ivars {
    shared: Shared,
    status_item: OnceCell<Retained<NSStatusItem>>,
    menu: OnceCell<Retained<NSMenu>>,
    /// The per-job status lines at the top of the status menu, and the
    /// job list they were built for (rebuilt when it changes).
    menu_lines: RefCell<Vec<Retained<NSMenuItem>>>,
    menu_sig: RefCell<String>,
    /// What the menu shows now (title, symbol), to touch only what changed.
    menu_shown: RefCell<Vec<(String, &'static str)>>,
    badge_shown: RefCell<String>,
    last_symbol: Cell<&'static str>,
    ticks: Cell<u32>,
    run_all_item: OnceCell<Retained<NSMenuItem>>,
    stop_item: OnceCell<Retained<NSMenuItem>>,
    timer: OnceCell<Retained<NSTimer>>,
    main: RefCell<Option<MainUi>>,
    /// Id of the job shown on the right of the main window.
    selected: RefCell<Option<String>>,
    restore: RefCell<Option<RestoreState>>,
    /// When the schedule was last checked (unix seconds).
    schedule_checked: RefCell<Option<i64>>,
    /// The scheduled time each job was last queued for.
    schedule_started: RefCell<std::collections::HashMap<String, i64>>,
    /// The app's settings window, built when first opened.
    prefs: RefCell<Option<crate::prefs::PrefsUi>>,
    /// Results of reading a backup in the background for the Restore tab.
    loaded: Arc<Mutex<Vec<Loaded>>>,
    /// Background reads whose results have not been shown yet; the timer
    /// `pollLoaded:` runs while there are any.
    loading: Cell<usize>,
}

/// What the background thread read for the Restore tab.
struct Loaded {
    job: String,
    /// The snapshot whose contents these are; None: the list was read as well.
    snapshot: Option<String>,
    result: Result<(Vec<SnapshotFile>, Vec<SnapEntry>)>,
}

/// The snapshot list loaded in the Restore tab, and what is needed to read it.
struct RestoreState {
    job: String,
    spec: RepoSpec,
    password: String,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; Delegate has no Drop impl.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    pub struct Delegate;

    // SAFETY: NSObjectProtocol has no safety requirements.
    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: NSApplicationDelegate has no safety requirements.
    unsafe impl NSApplicationDelegate for Delegate {
        // SAFETY: signature matches -applicationDidFinishLaunching:.
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _n: &NSNotification) {
            self.setup();
        }

        // Click on the Dock icon: show the main window.
        // SAFETY: signature matches -applicationShouldHandleReopen:hasVisibleWindows:.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn reopen(&self, _app: &NSApplication, _visible: bool) -> bool {
            self.show_main(None);
            true
        }
    }

    // SAFETY: NSWindowDelegate has no safety requirements.
    unsafe impl NSWindowDelegate for Delegate {
        // SAFETY: signature matches -windowWillClose:.
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _n: &NSNotification) {
            self.leave_job();
            NSApplication::sharedApplication(self.mtm())
                .setActivationPolicy(crate::prefs::idle_policy());
        }
    }

    // SAFETY: NSTabViewDelegate has no safety requirements.
    unsafe impl NSTabViewDelegate for Delegate {
        // SAFETY: signature matches -tabView:didSelectTabViewItem:.
        #[unsafe(method(tabView:didSelectTabViewItem:))]
        fn tab_selected(&self, _tv: &NSTabView, _item: Option<&NSTabViewItem>) {
            self.on_tab_selected();
        }
    }

    // Actions, notifications and the timer.
    // SAFETY (all): signatures are `-(void)name:(id)sender`.
    impl Delegate {
        #[unsafe(method(jobSelected:))]
        fn job_selected(&self, _n: Option<&AnyObject>) {
            self.on_job_selected();
        }

        #[unsafe(method(jobAdd:))]
        fn job_add(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.add_job());
        }

        #[unsafe(method(jobRemove:))]
        fn job_remove(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.remove_job());
        }

        #[unsafe(method(jobRun:))]
        fn job_run(&self, _sender: Option<&AnyObject>) {
            if let Some(id) = self.selected_id() {
                self.guard(|| self.enqueue(&[id], true));
            }
        }

        #[unsafe(method(jobStop:))]
        fn job_stop(&self, _sender: Option<&AnyObject>) {
            // The job shown in the Overview (not the list's selected row: the
            // two could differ, and then the button did nothing).
            let Some(id) = self.selected_id() else { return };
            self.guard(|| {
                let cfg = AppConfig::load()?;
                if let Some(row) = cfg.jobs.iter().position(|j| j.id == id) {
                    self.stop_or_dequeue(row as isize)?;
                }
                Ok(())
            });
        }

        #[unsafe(method(runAll:))]
        fn run_all(&self, _sender: Option<&AnyObject>) {
            self.guard(|| {
                let ids: Vec<String> = AppConfig::load()?
                    .jobs
                    .iter()
                    .filter(|j| j.configured())
                    .map(|j| j.id.clone())
                    .collect();
                self.enqueue(&ids, true)
            });
        }

        #[unsafe(method(stop:))]
        fn stop(&self, _sender: Option<&AnyObject>) {
            let shared = &self.ivars().shared;
            let n = shared.cancel.request();
            let mut s = shared.status.lock().unwrap();
            s.stop_requests = n;
            // "Stop" means stop everything, not "go on with the next job".
            s.queue.clear();
            drop(s);
            self.refresh();
        }

        /// The button at the end of a row in the job list (tag = row).
        #[unsafe(method(rowAction:))]
        fn row_action(&self, sender: Option<&AnyObject>) {
            let row = sender
                .and_then(|s| s.downcast_ref::<objc2_app_kit::NSControl>())
                .map(|c| c.tag());
            if let Some(row) = row {
                self.guard(|| self.row_action_at(row));
            }
        }

        #[unsafe(method(openMain:))]
        fn open_main(&self, _sender: Option<&AnyObject>) {
            self.show_main(None);
        }

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            self.show_prefs();
        }

        #[unsafe(method(prefLanguage:))]
        fn pref_language(&self, _sender: Option<&AnyObject>) {
            self.language_changed();
        }

        #[unsafe(method(prefLogin:))]
        fn pref_login(&self, _sender: Option<&AnyObject>) {
            self.login_changed();
        }

        #[unsafe(method(prefChanged:))]
        fn pref_changed(&self, _sender: Option<&AnyObject>) {
            self.prefs_changed();
        }

        #[unsafe(method(openLog:))]
        fn open_log(&self, _sender: Option<&AnyObject>) {
            self.guard(|| {
                let p = log_path()?;
                if !p.exists() {
                    std::fs::write(&p, "")?;
                }
                open_path(&p);
                Ok(())
            });
        }

        #[unsafe(method(openSettingsFile:))]
        fn open_settings_file(&self, _sender: Option<&AnyObject>) {
            self.guard(|| {
                let p = config_path()?;
                if !p.exists() {
                    AppConfig::default().save()?;
                }
                open_path(&p);
                Ok(())
            });
        }

        #[unsafe(method(jobRenamePrompt:))]
        fn job_rename_prompt(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.rename_prompt());
        }

        #[unsafe(method(settingsSave:))]
        fn settings_save(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.save_settings());
        }

        #[unsafe(method(settingsRename:))]
        fn settings_rename(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.rename_job());
        }

        #[unsafe(method(settingsKindChanged:))]
        fn settings_kind_changed(&self, _sender: Option<&AnyObject>) {
            self.with_settings(|ui| ui.apply_kind());
        }

        #[unsafe(method(settingsChooseSource:))]
        fn settings_choose_source(&self, _sender: Option<&AnyObject>) {
            self.guard(|| {
                let Some(dir) = self.choose_folder(t("Какую папку защищать? Обычно это папка внутри iCloud Drive."))
                else {
                    return Ok(());
                };
                self.set_source(Some(dir))
            });
        }

        #[unsafe(method(settingsResetSource:))]
        fn settings_reset_source(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.set_source(None));
        }

        #[unsafe(method(settingsChooseBackupFolder:))]
        fn settings_choose_backup_folder(&self, _sender: Option<&AnyObject>) {
            let Some(dir) = self.choose_folder(
                t("Выберите папку для бэкапа: на внешнем диске, NAS или в другом месте. \
                 Пустую папку или папку с существующим бэкапом iBindle."),
            ) else {
                return;
            };
            self.with_settings(|ui| ui.set_backup_folder(&dir));
            // Choosing the folder is the whole step: connect right away.
            self.guard(|| self.connect_backup());
        }

        #[unsafe(method(settingsConnect:))]
        fn settings_connect(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.connect_backup());
        }

        #[unsafe(method(settingsChooseMirror:))]
        fn settings_choose_mirror(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.choose_mirror());
            self.refill(|ui, job| ui.fill_mirror(job));
        }

        #[unsafe(method(settingsScheduleKind:))]
        fn settings_schedule_kind(&self, _sender: Option<&AnyObject>) {
            self.with_settings(|ui| ui.schedule_kind_changed());
            self.guard(|| self.save_schedule());
        }

        #[unsafe(method(settingsSchedule:))]
        fn settings_schedule(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.save_schedule());
        }

        #[unsafe(method(settingsRetention:))]
        fn settings_retention(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.save_retention());
        }

        #[unsafe(method(settingsChangePolicy:))]
        fn settings_change_policy(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.change_policy());
            self.refill(|ui, job| ui.fill_mirror(job));
        }

        #[unsafe(method(restoreLoad:))]
        fn restore_load(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.load_restore());
        }

        #[unsafe(method(restoreRevealMirror:))]
        fn restore_reveal_mirror(&self, _sender: Option<&AnyObject>) {
            if let Some(dest) = self.selected_job().and_then(|j| j.mirror) {
                reveal(&dest);
            }
        }

        #[unsafe(method(restoreSnapshotChanged:))]
        fn restore_snapshot_changed(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.load_restore_tree());
        }

        #[unsafe(method(restoreToggle:))]
        fn restore_toggle(&self, _sender: Option<&AnyObject>) {
            if let Some(ui) = self.ivars().main.borrow().as_ref() {
                ui.restore.toggle_clicked();
            }
        }

        #[unsafe(method(restoreRun:))]
        fn restore_run(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.run_restore());
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            let running = self.ivars().shared.status.lock().unwrap().running.is_some();
            if running {
                let answer = self.alert(
                    t("Идёт работа"),
                    t("Если выйти сейчас, текущая пачка не сохранится. Ничего не потеряется: при следующем запуске работа продолжится с последнего сохранённого места, а скачанные файлы вернутся в iCloud."),
                    &[t("Остановить и выйти"), t("Отмена")],
                    NSAlertStyle::Warning,
                    None,
                );
                if answer != 0 {
                    return;
                }
                self.ivars().shared.cancel.request();
                self.ivars().shared.cancel.request();
            }
            NSApplication::sharedApplication(self.mtm()).terminate(None);
        }

        #[unsafe(method(tick:))]
        fn tick(&self, _timer: &NSTimer) {
            self.run_scheduled();
            self.start_next_queued();
            // Nothing runs and nobody looks: leave the CPU asleep, and only
            // now and then renew what depends on the date ("today", "yesterday").
            let n = self.ivars().ticks.get().wrapping_add(1);
            self.ivars().ticks.set(n);
            let busy = {
                let mut s = self.ivars().shared.status.lock().unwrap();
                let changed = std::mem::take(&mut s.changed);
                changed || s.running.is_some() || !s.queue.is_empty()
            };
            if busy || self.main_visible() || n.is_multiple_of(60) {
                self.refresh();
            }
        }

        /// Runs a few times a second while the Restore tab is being filled.
        #[unsafe(method(pollLoaded:))]
        fn poll_loaded(&self, timer: &NSTimer) {
            let loaded = std::mem::take(&mut *self.ivars().loaded.lock().unwrap());
            let left = self.ivars().loading.get().saturating_sub(loaded.len());
            self.ivars().loading.set(left);
            if left == 0 {
                timer.invalidate();
            }
            for l in loaded {
                self.guard(|| self.show_loaded(l));
            }
        }
    }
);

impl Delegate {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars::default());
        // SAFETY: NSObject's -init has this signature.
        unsafe { msg_send![super(this), init] }
    }

    fn target(&self) -> &AnyObject {
        self
    }

    fn item(&self, title: &str, action: Option<Sel>, symbol: &str) -> Retained<NSMenuItem> {
        let mtm = self.mtm();
        // SAFETY: `action` names a method this class implements (see define_class!).
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                action,
                ns_string!(""),
            )
        };
        if action.is_some() {
            // SAFETY: the delegate lives for the whole run of the app.
            unsafe { item.setTarget(Some(self.target())) };
        } else {
            item.setEnabled(false);
        }
        set_icon(&item, symbol);
        item
    }

    fn setup(&self) {
        let mtm = self.mtm();
        let app = NSApplication::sharedApplication(mtm);
        // Menu bar icon (and a Dock icon if the settings say so); the main window
        // turns the app into a regular one while open.
        app.setActivationPolicy(crate::prefs::idle_policy());
        crate::prefs::request_notification_permission();
        install_main_menu(mtm, self.target());

        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = item.button(mtm) {
            button.setTitle(ns_string!("☁︎"));
        }
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        let run_all = self.item(
            t("Запустить все задания"),
            Some(sel!(runAll:)),
            "play.circle",
        );
        let stop = self.item(t("Остановить"), Some(sel!(stop:)), "stop.circle");
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&run_all);
        menu.addItem(&stop);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&self.item(t("Открыть iBindle…"), Some(sel!(openMain:)), "macwindow"));
        menu.addItem(&self.item(t("Открыть журнал"), Some(sel!(openLog:)), "doc.text"));
        menu.addItem(&self.item(t("Настройки…"), Some(sel!(openSettings:)), "gearshape"));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&self.item(t("Выйти из iBindle"), Some(sel!(quit:)), "power"));
        item.setMenu(Some(&menu));

        let iv = self.ivars();
        let _ = iv.status_item.set(item);
        let _ = iv.menu.set(menu);
        let _ = iv.run_all_item.set(run_all);
        let _ = iv.stop_item.set(stop);

        // SAFETY: `tick:` is implemented above and takes the timer as argument.
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                1.0,
                self.target(),
                sel!(tick:),
                None,
                true,
            )
        };
        // Lets macOS bundle the wake-ups with others.
        timer.setTolerance(0.3);
        let _ = iv.timer.set(timer);
        History::note_interrupted();
        iv.shared.refresh_dest_info();
        self.refresh();

        // No jobs yet: open the window so the user sees where to start. Also
        // after a restart from the settings (`--show`, see `relaunch`).
        let no_jobs = AppConfig::load().map(|c| c.jobs.is_empty()).unwrap_or(true);
        if no_jobs || std::env::args().any(|a| a == "--show") {
            self.show_main(None);
        }
    }

    // ------------------------------------------------------------ refresh

    /// Copies the shared status into the status menu and the main window.
    fn refresh(&self) {
        let iv = self.ivars();
        let reveal_path = iv.shared.status.lock().unwrap().reveal.take();
        if let Some(p) = reveal_path {
            reveal(&p);
        }
        let cfg = AppConfig::load().unwrap_or_default();
        let hist = History::load();
        let shared = &iv.shared;
        let lines: Vec<(String, (String, &'static str))> = cfg
            .jobs
            .iter()
            .map(|j| (j.name.clone(), shared.job_line(j, &hist)))
            .collect();
        self.refresh_menu(&cfg, &lines);
        self.refresh_window(&cfg, &hist, &lines);
    }

    fn main_visible(&self) -> bool {
        let main = self.ivars().main.borrow();
        main.as_ref().is_some_and(|m| m.window.isVisible())
    }

    fn refresh_menu(&self, cfg: &AppConfig, lines: &[(String, (String, &'static str))]) {
        let iv = self.ivars();
        let mtm = self.mtm();
        let (running, stops) = {
            let s = iv.shared.status.lock().unwrap();
            (s.running.is_some() || !s.queue.is_empty(), s.stop_requests)
        };
        let Some(menu) = iv.menu.get() else { return };
        let sig: String = cfg.jobs.iter().map(|j| format!("{}\u{1}", j.id)).collect();
        if *iv.menu_sig.borrow() != sig {
            for old in iv.menu_lines.borrow_mut().drain(..) {
                menu.removeItem(&old);
            }
            let mut new = vec![];
            if cfg.jobs.is_empty() {
                new.push(self.item(t("Заданий пока нет"), None, "tray"));
            }
            for _ in &cfg.jobs {
                new.push(self.item("", None, ""));
            }
            for (i, it) in new.iter().enumerate() {
                menu.insertItem_atIndex(it, i as NSInteger);
            }
            *iv.menu_lines.borrow_mut() = new;
            iv.menu_shown.borrow_mut().clear();
            *iv.menu_sig.borrow_mut() = sig;
        }
        if !cfg.jobs.is_empty() {
            let mut shown = iv.menu_shown.borrow_mut();
            shown.resize(lines.len(), Default::default());
            let items = iv.menu_lines.borrow();
            for ((it, (name, (text, symbol))), was) in items.iter().zip(lines).zip(&mut *shown) {
                let title = format!("{name}: {text}");
                if was.0 != title {
                    it.setTitle(&NSString::from_str(&title));
                    was.0 = title;
                }
                if was.1 != *symbol {
                    set_icon(it, symbol);
                    was.1 = symbol;
                }
            }
        }
        if let Some(it) = iv.run_all_item.get() {
            it.setEnabled(cfg.jobs.iter().any(|j| j.configured()));
        }
        if let Some(it) = iv.stop_item.get() {
            it.setEnabled(running && stops < 2);
            it.setTitle(&NSString::from_str(if stops == 0 {
                t("Остановить")
            } else {
                t("Прервать немедленно")
            }));
        }
        let badge = format!("☁︎{}", iv.shared.badge());
        if *iv.badge_shown.borrow() != badge
            && let Some(item) = iv.status_item.get()
            && let Some(button) = item.button(mtm)
        {
            button.setTitle(&NSString::from_str(&badge));
            *iv.badge_shown.borrow_mut() = badge;
        }
    }

    fn refresh_window(
        &self,
        cfg: &AppConfig,
        hist: &History,
        lines: &[(String, (String, &'static str))],
    ) {
        let iv = self.ivars();
        let main = iv.main.borrow();
        let Some(ui) = main.as_ref() else { return };
        let (running, queue, stops) = {
            let s = iv.shared.status.lock().unwrap();
            (
                s.running_job().map(str::to_string),
                s.queue.clone(),
                s.stop_requests,
            )
        };
        ui.set_rows(
            lines
                .iter()
                .zip(&cfg.jobs)
                .map(|((name, (text, symbol)), job)| Row {
                    name: name.clone(),
                    status: text.clone(),
                    symbol,
                    state: if running.as_deref() == Some(job.id.as_str()) {
                        RowState::Running
                    } else if queue.contains(&job.id) {
                        RowState::Queued
                    } else if job.configured() {
                        RowState::Idle
                    } else {
                        RowState::Unconfigured
                    },
                })
                .collect(),
        );
        let Some(job) = self.selected_id().and_then(|id| cfg.job(&id).cloned()) else {
            return;
        };
        ui.settings.sync_name(&job.name);
        ui.settings.set_dirty(ui.settings.is_dirty(&job));
        let o = &ui.overview;
        o.title.setStringValue(&NSString::from_str(&job.name));
        o.kind.setStringValue(&NSString::from_str(job.kind_text()));
        let source = job
            .source
            .as_deref()
            .map_or(t("весь iCloud Drive").to_string(), friendly_path);
        o.source
            .setStringValue(&NSString::from_str(&tr!("Что: {}", source)));
        o.dest
            .setStringValue(&NSString::from_str(&tr!("Куда: {}", dest_text(&job))));
        o.schedule
            .setStringValue(&NSString::from_str(&schedule_text(&job, hist)));

        // Both sections are always shown (hiding views inside a stack view
        // drops their layout constraints and made the panel jump).
        let is_running = running.as_deref() == Some(job.id.as_str());
        let queued = queue.iter().position(|q| *q == job.id);
        let live = if is_running { iv.shared.live() } else { None };
        let (phase, details, fraction) = match (&live, queued) {
            (Some(l), _) => (l.phase.clone(), l.details.clone(), Some(l.fraction)),
            (None, Some(n)) => (
                tr!(
                    "В очереди ({}-е): запустится, когда закончится текущее задание",
                    n + 1
                ),
                String::new(),
                None,
            ),
            (None, None) => (t("Не выполняется").to_string(), String::new(), None),
        };
        o.phase.setStringValue(&NSString::from_str(&phase));
        o.details.setStringValue(&NSString::from_str(&details));
        // Safe to hide: the details label has no constraints outside its stack.
        o.details.setHidden(details.is_empty());
        match fraction {
            Some(Some(f)) => {
                o.progress.setHidden(false);
                o.progress_height.setConstant(20.0);
                o.progress.setIndeterminate(false);
                o.progress.setDoubleValue(f);
            }
            Some(None) => {
                o.progress.setHidden(false);
                o.progress_height.setConstant(20.0);
                o.progress.setIndeterminate(true);
                // SAFETY: the sender argument is unused by AppKit.
                unsafe { o.progress.startAnimation(None) };
            }
            None => {
                o.progress.setHidden(true);
                o.progress_height.setConstant(0.0);
            }
        }

        let (mut last, symbol) = {
            let s = iv.shared.status.lock().unwrap();
            crate::state::idle_line(&job, hist, s.dest_info.get(&job.id))
        };
        if (symbol == "clock") && (is_running || queued.is_some()) {
            last = t("ещё не было — это первый запуск").into();
        }
        o.last.setStringValue(&NSString::from_str(&last));
        // Long error texts do not fit on the line.
        o.last.setToolTip(Some(&NSString::from_str(&last)));
        if iv.last_symbol.replace(symbol) != symbol {
            set_status_icon(&o.last_icon, symbol);
        }

        o.run
            .setEnabled(job.configured() && !is_running && queued.is_none());
        crate::restore::set_button_title(
            &o.run,
            if job.configured() {
                t("Запустить")
            } else {
                t("Запустить (сначала настроить)")
            },
        );
        o.stop
            .setEnabled((is_running && stops < 2) || queued.is_some());
        crate::restore::set_button_title(
            &o.stop,
            if queued.is_some() {
                t("Убрать из очереди")
            } else if is_running && stops > 0 {
                t("Прервать немедленно")
            } else {
                t("Остановить")
            },
        );
    }

    /// Runs an action and shows any error in an alert.
    fn guard(&self, f: impl FnOnce() -> Result<()>) {
        if let Err(e) = f() {
            self.alert(
                t("Ошибка"),
                &format!("{e:#}"),
                &["OK"],
                NSAlertStyle::Critical,
                None,
            );
        }
        self.refresh();
    }

    /// Shows a modal alert; returns the index of the pressed button.
    fn alert(
        &self,
        title: &str,
        text: &str,
        buttons: &[&str],
        style: NSAlertStyle,
        accessory: Option<&NSView>,
    ) -> usize {
        let mtm = self.mtm();
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        let a = NSAlert::new(mtm);
        a.setMessageText(&NSString::from_str(title));
        a.setInformativeText(&NSString::from_str(text));
        a.setAlertStyle(style);
        for b in buttons {
            a.addButtonWithTitle(&NSString::from_str(b));
        }
        if let Some(v) = accessory {
            a.setAccessoryView(Some(v));
        }
        let r = a.runModal();
        (r - NSAlertFirstButtonReturn).max(0) as usize
    }

    /// Opens the app's settings window (building it the first time).
    fn show_prefs(&self) {
        let mtm = self.mtm();
        if self.ivars().prefs.borrow().is_none() {
            *self.ivars().prefs.borrow_mut() = Some(crate::prefs::build(mtm, self.target()));
        }
        let prefs = self.ivars().prefs.borrow();
        let ui = prefs.as_ref().unwrap();
        ui.sync();
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        ui.window.makeKeyAndOrderFront(None);
    }

    fn prefs_changed(&self) {
        match self.ivars().prefs.borrow().as_ref() {
            Some(u) => u.save_simple(),
            None => return,
        }
        // The Dock icon: change it now unless the main window is open
        // (an open main window always has one).
        if !self.main_visible() {
            NSApplication::sharedApplication(self.mtm())
                .setActivationPolicy(crate::prefs::idle_policy());
            // Switching to a menu bar app hides the app; keep the settings in front.
            self.show_prefs();
        }
        crate::prefs::request_notification_permission();
    }

    fn login_changed(&self) {
        let on = match self.ivars().prefs.borrow().as_ref() {
            Some(ui) => crate::prefs::is_on(&ui.login),
            None => return,
        };
        match crate::prefs::set_opens_at_login(on) {
            Ok(false) => {}
            Ok(true) => {
                let answer = self.alert(
                    t("Нужно разрешение macOS"),
                    t("Разрешите iBindle в «Системные настройки → Основные → Объекты входа»."),
                    &[t("Открыть Системные настройки"), t("Позже")],
                    NSAlertStyle::Informational,
                    None,
                );
                if answer == 0 {
                    crate::prefs::open_login_items_settings();
                }
            }
            Err(e) => {
                self.info(t("Не удалось изменить автозапуск"), &format!("{e:#}"));
            }
        }
        if let Some(ui) = self.ivars().prefs.borrow().as_ref() {
            ui.sync();
        }
    }

    fn language_changed(&self) {
        use crate::i18n::{save_choice, saved_choice};
        let Some(chosen) = self
            .ivars()
            .prefs
            .borrow()
            .as_ref()
            .map(|u| u.chosen_language())
        else {
            return;
        };
        if chosen == saved_choice() {
            return;
        }
        save_choice(chosen);
        // What the interface will be after a restart.
        let new_lang = chosen.unwrap_or_else(crate::i18n::system_lang);
        if new_lang == crate::i18n::lang() {
            return;
        }
        if self.ivars().shared.status.lock().unwrap().running.is_some() {
            self.info(
                t("Язык поменяется после перезапуска"),
                t("Сейчас идёт задание. Новый язык включится при следующем запуске iBindle."),
            );
            return;
        }
        let restart = self.alert(
            t("Язык поменяется после перезапуска"),
            t("Перезапустить iBindle сейчас?"),
            &[t("Перезапустить"), t("Позже")],
            NSAlertStyle::Informational,
            None,
        );
        if restart == 0 {
            relaunch();
            NSApplication::sharedApplication(self.mtm()).terminate(None);
        }
    }

    fn info(&self, title: &str, text: &str) {
        self.alert(title, text, &["OK"], NSAlertStyle::Informational, None);
    }

    /// Asks for a password (twice when `confirm`); None if cancelled.
    fn ask_password(&self, title: &str, text: &str, confirm: bool) -> Option<String> {
        let mtm = self.mtm();
        loop {
            let height = if confirm { 58.0 } else { 24.0 };
            let view = NSView::initWithFrame(
                NSView::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(280.0, height)),
            );
            let first = NSSecureTextField::initWithFrame(
                NSSecureTextField::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, height - 24.0), NSSize::new(280.0, 24.0)),
            );
            first.setPlaceholderString(Some(&*NSString::from_str(t("Пароль"))));
            view.addSubview(&first);
            let second = confirm.then(|| {
                let f = NSSecureTextField::initWithFrame(
                    NSSecureTextField::alloc(mtm),
                    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(280.0, 24.0)),
                );
                f.setPlaceholderString(Some(&*NSString::from_str(t("Ещё раз"))));
                view.addSubview(&f);
                f
            });
            if self.alert(
                title,
                text,
                &["OK", t("Отмена")],
                NSAlertStyle::Informational,
                Some(&view),
            ) != 0
            {
                return None;
            }
            let p1 = first.stringValue().to_string();
            if p1.is_empty() {
                self.info(t("Пустой пароль"), t("Введите пароль."));
                continue;
            }
            if let Some(f) = second
                && f.stringValue().to_string() != p1
            {
                self.info(
                    t("Пароли не совпадают"),
                    t("Введите одинаковый пароль в оба поля."),
                );
                continue;
            }
            return Some(p1);
        }
    }

    fn choose_folder(&self, message: &str) -> Option<PathBuf> {
        let mtm = self.mtm();
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseDirectories(true);
        panel.setCanChooseFiles(false);
        panel.setCanCreateDirectories(true);
        panel.setMessage(Some(&NSString::from_str(message)));
        panel.setPrompt(Some(&*NSString::from_str(t("Выбрать"))));
        if panel.runModal() != NSModalResponseOK {
            return None;
        }
        let url = panel.URLs().firstObject()?;
        url.path().map(|p| PathBuf::from(p.to_string()))
    }

    /// The mandatory, explicit choice of what happens to deleted files.
    fn ask_policy(&self) -> Option<DeletedPolicy> {
        let mtm = self.mtm();
        let explanation = if crate::i18n::is_ru() {
            POLICY_EXPLANATION
        } else {
            POLICY_EXPLANATION_EN
        };
        let (question, body) = explanation.split_once("\n\n").unwrap_or(("", explanation));
        loop {
            let days = NSTextField::initWithFrame(
                NSTextField::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(120.0, 24.0)),
            );
            days.setStringValue(ns_string!("30"));
            let text = tr!(
                "{}\n\nСрок хранения архива, дней (для первого варианта):",
                body
            );
            match self.alert(
                question,
                &text,
                &[
                    t("Архив на указанный срок"),
                    t("Хранить всегда"),
                    t("Удалять сразу…"),
                    t("Отмена"),
                ],
                NSAlertStyle::Warning,
                Some(&days),
            ) {
                0 => match days.stringValue().to_string().trim().parse::<u32>() {
                    Ok(d) if d >= 1 => return Some(DeletedPolicy::Archive { days: d }),
                    _ => self.info(
                        t("Неверный срок"),
                        t("Введите целое число дней, не меньше 1."),
                    ),
                },
                1 => return Some(DeletedPolicy::Keep),
                2 => {
                    let sure = self.alert(
                        t("Удалять сразу?"),
                        t("Если файл удалят в iCloud — случайно, по ошибке синхронизации или злонамеренно, — \
                         при следующем запуске он будет удалён и из копии. Восстановить его будет неоткуда."),
                        &[t("Отмена"), t("Да, удалять сразу")],
                        NSAlertStyle::Critical,
                        None,
                    );
                    if sure == 1 {
                        return Some(DeletedPolicy::Delete);
                    }
                }
                _ => return None,
            }
        }
    }

    // ------------------------------------------------------------ main window

    /// Opens the main window (building it the first time), optionally on a tab.
    fn show_main(&self, tab: Option<isize>) {
        let mtm = self.mtm();
        if self.ivars().main.borrow().is_none() {
            let ui = crate::window::build(mtm, self.target());
            ui.window.setDelegate(Some(ProtocolObject::from_ref(self)));
            ui.tabs.setDelegate(Some(ProtocolObject::from_ref(self)));
            // SAFETY: jobSelected: is implemented above; the observer (the app
            // delegate) and the table live as long as the app.
            unsafe {
                NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                    self.target(),
                    sel!(jobSelected:),
                    Some(NSTableViewSelectionDidChangeNotification),
                    Some(&ui.table),
                );
            }
            *self.ivars().main.borrow_mut() = Some(ui);
            self.refresh();
            let cfg = AppConfig::load().unwrap_or_default();
            if !cfg.jobs.is_empty() {
                self.select_job_row(0);
            }
        }
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        if let Some(ui) = self.ivars().main.borrow().as_ref() {
            if let Some(t) = tab {
                ui.show_tab(t);
            }
            ui.window.makeKeyAndOrderFront(None);
        }
        self.ivars().shared.refresh_dest_info();
        self.refresh();
    }

    fn select_job_row(&self, row: usize) {
        if let Some(ui) = self.ivars().main.borrow().as_ref() {
            ui.select_row(row as isize);
        }
        // Selecting programmatically also posts the notification, but only if
        // the selection changed; make sure the right side is filled.
        self.on_job_selected();
    }

    fn selected_id(&self) -> Option<String> {
        self.ivars().selected.borrow().clone()
    }

    fn selected_job(&self) -> Option<JobCfg> {
        let id = self.selected_id()?;
        AppConfig::load().ok()?.job(&id).cloned()
    }

    fn with_settings(&self, f: impl FnOnce(&SettingsUi)) {
        if let Some(ui) = self.ivars().main.borrow().as_ref() {
            f(&ui.settings);
        }
    }

    /// The list selection changed: show that job on the right.
    fn on_job_selected(&self) {
        let row = self
            .ivars()
            .main
            .borrow()
            .as_ref()
            .and_then(|ui| ui.selected_row());
        let cfg = AppConfig::load().unwrap_or_default();
        let new = row.and_then(|r| cfg.jobs.get(r)).map(|j| j.id.clone());
        if new == self.selected_id() {
            return;
        }
        // Nothing selected (e.g. while the list reloads) but the job still
        // exists: keep showing it and select its row again.
        if new.is_none()
            && let Some(id) = self.selected_id()
            && let Some(i) = cfg.jobs.iter().position(|j| j.id == id)
        {
            self.select_job_row(i);
            return;
        }
        self.leave_job();
        // The Restore tab shows one job's snapshots at a time.
        let other = self
            .ivars()
            .restore
            .borrow()
            .as_ref()
            .is_some_and(|st| Some(&st.job) != new.as_ref());
        if other {
            *self.ivars().restore.borrow_mut() = None;
        }
        *self.ivars().selected.borrow_mut() = new.clone();
        let Some(job) = new.and_then(|id| cfg.job(&id).cloned()) else {
            return;
        };
        self.with_settings(|ui| ui.fill(&job));
        self.reset_restore_tab(&job);
        self.refresh();
        if self.current_tab() == TAB_RESTORE {
            self.on_tab_selected();
        }
    }

    /// Before switching away from a job (or closing the window): offer to
    /// save what was typed in Settings and not saved.
    fn leave_job(&self) {
        let Some(job) = self.selected_job() else {
            return;
        };
        let dirty = self
            .ivars()
            .main
            .borrow()
            .as_ref()
            .is_some_and(|ui| ui.settings.is_dirty(&job));
        if !dirty {
            return;
        }
        let answer = self.alert(
            &tr!("Сохранить изменения в задании «{}»?", job.name),
            t("Изменения в настройках этого задания ещё не сохранены."),
            &[t("Сохранить"), t("Не сохранять")],
            NSAlertStyle::Warning,
            None,
        );
        if answer == 0 {
            self.guard(|| self.save_settings());
        }
    }

    /// "Save" in Settings: the name and the storage (connecting to it).
    fn save_settings(&self) -> Result<()> {
        let Some(job) = self.selected_job() else {
            return Ok(());
        };
        self.rename_job()?;
        let storage = self
            .ivars()
            .main
            .borrow()
            .as_ref()
            .is_some_and(|ui| ui.settings.backup_unsaved(&job));
        if storage {
            self.connect_backup()?;
        }
        self.refresh();
        Ok(())
    }

    /// The pencil next to the job name on the Overview tab.
    fn rename_prompt(&self) -> Result<()> {
        let Some(job) = self.selected_job() else {
            return Ok(());
        };
        let Some(name) = self.ask_text(t("Переименовать задание"), t("Новое название:"), &job.name)
        else {
            return Ok(());
        };
        let name = name.trim().to_string();
        if name.is_empty() || name == job.name {
            return Ok(());
        }
        self.update_job(&job.id, |j| j.name = name.clone())?;
        self.with_settings(|ui| ui.sync_name(&name));
        self.refresh();
        Ok(())
    }

    /// Asks for one line of text; None if cancelled.
    fn ask_text(&self, title: &str, text: &str, initial: &str) -> Option<String> {
        let mtm = self.mtm();
        let field = NSTextField::initWithFrame(
            NSTextField::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(280.0, 24.0)),
        );
        field.setStringValue(&NSString::from_str(initial));
        if self.alert(
            title,
            text,
            &[t("Сохранить"), t("Отмена")],
            NSAlertStyle::Informational,
            Some(&field),
        ) != 0
        {
            return None;
        }
        Some(field.stringValue().to_string())
    }

    fn current_tab(&self) -> isize {
        self.ivars()
            .main
            .borrow()
            .as_ref()
            .map_or(TAB_OVERVIEW, |ui| ui.current_tab())
    }

    fn on_tab_selected(&self) {
        if self.current_tab() != TAB_RESTORE {
            return;
        }
        let Some(job) = self.selected_job() else {
            return;
        };
        let loaded = self
            .ivars()
            .restore
            .borrow()
            .as_ref()
            .is_some_and(|st| st.job == job.id);
        if job.kind == JobKind::Snapshots && job.configured() && !loaded {
            self.guard(|| self.load_restore());
        }
    }

    // ------------------------------------------------------------ jobs

    fn add_job(&self) -> Result<()> {
        let kind = match self.alert(
            t("Новое задание"),
            t("Снапшоты — зашифрованный бэкап с историей версий: можно вернуть файл, каким он был \
             неделю или месяц назад. Хранится в папке, на NAS или в облаке (S3, WebDAV, SFTP).\n\n\
             Зеркало — обычная копия файлов, которую видно в Finder. Без шифрования и истории \
             версий; удалённые в iCloud файлы уходят в архив."),
            &[t("Снапшоты"), t("Зеркало"), t("Отмена")],
            NSAlertStyle::Informational,
            None,
        ) {
            0 => JobKind::Snapshots,
            1 => JobKind::Mirror,
            _ => return Ok(()),
        };
        let mut cfg = AppConfig::load()?;
        let base = match kind {
            JobKind::Snapshots => t("Снапшоты"),
            JobKind::Mirror => t("Зеркало"),
        };
        let n = cfg.jobs.iter().filter(|j| j.kind == kind).count() + 1;
        let name = if n == 1 {
            base.to_string()
        } else {
            format!("{base} {n}")
        };
        cfg.jobs.push(JobCfg::new(kind, &name));
        let row = cfg.jobs.len() - 1;
        cfg.save()?;
        self.refresh();
        self.select_job_row(row);
        if let Some(ui) = self.ivars().main.borrow().as_ref() {
            ui.show_tab(TAB_SETTINGS);
        }
        Ok(())
    }

    fn remove_job(&self) -> Result<()> {
        let Some(job) = self.selected_job() else {
            return Ok(());
        };
        if self.ivars().shared.status.lock().unwrap().is_busy(&job.id) {
            bail!(
                "{}",
                tr!(
                    "Задание «{}» сейчас выполняется или стоит в очереди. Сначала остановите его.",
                    job.name
                )
            );
        }
        let what = match job.kind {
            JobKind::Snapshots => t(
                "Сам бэкап в хранилище не удаляется: его можно снова подключить к новому заданию.",
            ),
            JobKind::Mirror => t("Папка зеркала и её файлы не удаляются."),
        };
        if self.alert(
            &tr!("Удалить задание «{}»?", job.name),
            what,
            &[t("Удалить"), t("Отмена")],
            NSAlertStyle::Warning,
            None,
        ) != 0
        {
            return Ok(());
        }
        let mut cfg = AppConfig::load()?;
        let row = cfg.jobs.iter().position(|j| j.id == job.id).unwrap_or(0);
        cfg.jobs.retain(|j| j.id != job.id);
        cfg.save()?;
        History::forget(&job.id);
        *self.ivars().selected.borrow_mut() = None;
        if self
            .ivars()
            .restore
            .borrow()
            .as_ref()
            .is_some_and(|st| st.job == job.id)
        {
            *self.ivars().restore.borrow_mut() = None;
        }
        self.refresh();
        if !cfg.jobs.is_empty() {
            self.select_job_row(row.min(cfg.jobs.len() - 1));
        }
        Ok(())
    }

    fn rename_job(&self) -> Result<()> {
        let Some(id) = self.selected_id() else {
            return Ok(());
        };
        let typed = match self.ivars().main.borrow().as_ref() {
            Some(ui) => ui.settings.typed_name(),
            None => return Ok(()),
        };
        let mut cfg = AppConfig::load()?;
        let Some(job) = cfg.job_mut(&id) else {
            return Ok(());
        };
        if typed.is_empty() || typed == job.name {
            return Ok(());
        }
        job.name = typed.clone();
        cfg.save()?;
        self.with_settings(|ui| ui.mark_name_saved(&typed));
        self.refresh();
        Ok(())
    }

    fn save_schedule(&self) -> Result<()> {
        let Some(id) = self.selected_id() else {
            return Ok(());
        };
        let mut schedule = None;
        self.with_settings(|ui| schedule = Some(ui.read_schedule()));
        let Some(schedule) = schedule else {
            return Ok(());
        };
        self.update_job(&id, |j| {
            if j.schedule != schedule {
                j.schedule = schedule;
                j.schedule_since = crate::state::unix_now();
            }
        })?;
        self.refresh();
        Ok(())
    }

    /// Queues the jobs whose scheduled time has come (checked every few
    /// seconds by the timer).
    fn run_scheduled(&self) {
        let now = ibindle_core::jiff::Timestamp::now();
        {
            let mut last = self.ivars().schedule_checked.borrow_mut();
            if last.is_some_and(|t| (0..15).contains(&(now.as_second() - t))) {
                return;
            }
            *last = Some(now.as_second());
        }
        let Ok(cfg) = AppConfig::load() else { return };
        let hist = History::load();
        let tz = ibindle_core::jiff::tz::TimeZone::system();
        let mut due = vec![];
        for job in cfg.jobs.iter().filter(|j| j.configured()) {
            let last = hist.last_finished(&job.id);
            let Some(at) = job.schedule.due(job.schedule_since, last, now, &tz) else {
                continue;
            };
            // Queue each scheduled run once (the run then updates `last`).
            let mut started = self.ivars().schedule_started.borrow_mut();
            if started.get(&job.id) == Some(&at.as_second()) {
                continue;
            }
            started.insert(job.id.clone(), at.as_second());
            due.push(job.id.clone());
        }
        if !due.is_empty() {
            let names: Vec<&str> = due
                .iter()
                .filter_map(|id| cfg.job(id).map(|j| j.name.as_str()))
                .collect();
            AppReporter {
                shared: self.ivars().shared.clone(),
            }
            .line(&format!("Scheduled run: {}", names.join(", ")));
            self.guard(|| self.enqueue(&due, false));
        }
    }

    /// "Keep snapshots" was changed. Anything but "all" deletes data later, so
    /// it is confirmed.
    fn save_retention(&self) -> Result<()> {
        let Some(job) = self.selected_job() else {
            return Ok(());
        };
        let mut keep = None;
        self.with_settings(|ui| keep = ui.read_retention());
        if keep == job.retention {
            return Ok(());
        }
        if keep.is_some()
            && self.alert(
                t("Удалять старые снапшоты?"),
                t(
                    "После каждого полного бэкапа iBindle будет удалять снапшоты этой папки, которые не попадают под выбранное правило. Вернуть их будет нельзя. Последний снапшот остаётся всегда.",
                ),
                &[t("Удалять по правилу"), t("Отмена")],
                NSAlertStyle::Warning,
                None,
            ) != 0
        {
            self.with_settings(|ui| ui.fill_retention(job.retention));
            return Ok(());
        }
        self.update_job(&job.id, |j| j.retention = keep)
    }

    /// Changes a job saved in the config.
    fn update_job(&self, id: &str, f: impl FnOnce(&mut JobCfg)) -> Result<()> {
        let mut cfg = AppConfig::load()?;
        let job = cfg
            .job_mut(id)
            .ok_or_else(|| anyhow!("{}", tr!("задание не найдено")))?;
        f(job);
        cfg.save()
    }

    /// Refreshes part of the Settings tab from the saved job.
    fn refill(&self, f: impl FnOnce(&SettingsUi, &JobCfg)) {
        if let Some(job) = self.selected_job() {
            self.with_settings(|ui| f(ui, &job));
        }
        self.refresh();
    }

    /// A destination must not be another job's destination, nor inside (or
    /// around) any folder that a job protects.
    fn check_dest(
        &self,
        cfg: &AppConfig,
        job: &JobCfg,
        local: Option<&Path>,
        key: &str,
    ) -> Result<()> {
        for other in cfg.jobs.iter().filter(|o| o.id != job.id) {
            if other.dest_key().as_deref() == Some(key) {
                bail!(
                    "{}",
                    tr!("Это место уже использует задание «{}».", other.name)
                );
            }
            if let (Some(a), Some(b)) = (local, other.local_dest())
                && overlaps(a, &b)
            {
                bail!(
                    "{}",
                    tr!(
                        "Это место пересекается с местом задания «{}» ({}): папки не должны быть вложены друг в друга.",
                        other.name,
                        b.display()
                    )
                );
            }
        }
        if let Some(a) = local {
            for j in &cfg.jobs {
                let src = if j.id == job.id {
                    job.source_root()
                } else {
                    j.source_root()
                };
                if let Ok(src) = src
                    && overlaps(a, &src)
                {
                    bail!(
                        "{}",
                        tr!(
                            "Это место не может быть внутри защищаемой папки iCloud{} (или содержать её).",
                            if j.id == job.id {
                                String::new()
                            } else {
                                tr!(" задания «{}»", j.name)
                            }
                        )
                    );
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ settings

    /// Changes what a job protects. A mirror made from another folder cannot
    /// be reused (it would look like everything was deleted), so it is unlinked.
    fn set_source(&self, dir: Option<PathBuf>) -> Result<()> {
        let Some(job) = self.selected_job() else {
            return Ok(());
        };
        if self.ivars().shared.status.lock().unwrap().is_busy(&job.id) {
            bail!(
                "{}",
                tr!(
                    "Задание выполняется или стоит в очереди: дождитесь окончания или остановите его."
                )
            );
        }
        let mut new = job.clone();
        new.source = dir;
        let source = new.source_root()?;
        let cfg = AppConfig::load()?;
        for j in &cfg.jobs {
            if let Some(d) = j.local_dest()
                && overlaps(&d, &source)
            {
                bail!(
                    "{}",
                    tr!(
                        "Эта папка пересекается с местом хранения задания «{}» ({}).",
                        j.name,
                        d.display()
                    )
                );
            }
        }
        if let Some(dest) = &new.mirror
            && let Ok(Some(s)) = mirror::load_settings(dest)
            && s.source != source
        {
            self.info(
                t("Папка зеркала отключена"),
                &tr!("Папка {} содержит копию другой папки. Для новой папки выберите новое место для зеркала.", dest.display()),
            );
            new.mirror = None;
        }
        self.update_job(&job.id, |j| *j = new)?;
        self.refill(|ui, job| {
            ui.fill_source(job);
            if job.kind == JobKind::Mirror {
                ui.fill_mirror(job);
            }
        });
        Ok(())
    }

    /// The repository password: from the Keychain if it opens the
    /// repository, otherwise asked until it does (then saved). Ok(None): the
    /// user cancelled. A wrong password is never saved.
    fn repo_password(&self, bare: &RepoSpec) -> Result<Option<String>> {
        let account = spec_key(bare);
        let spec = load_secrets(bare);
        let mut candidate = keychain_get(&account);
        let mut note = String::new();
        for _ in 0..5 {
            let pw = match candidate.take() {
                Some(p) => p,
                None => {
                    let text = tr!(
                        "{}Введите пароль от бэкапа в {}. Он будет сохранён в Связке ключей.",
                        note,
                        bare.display()
                    );
                    match self.ask_password(t("Пароль бэкапа"), &text, false) {
                        Some(p) => p,
                        None => return Ok(None),
                    }
                }
            };
            match spec.check_password(&pw) {
                Ok(_) => {
                    if keychain_get(&account).as_deref() != Some(pw.as_str()) {
                        keychain_set(&account, &pw)?;
                    }
                    let mut s = self.ivars().shared.status.lock().unwrap();
                    s.bad_passwords.remove(&account);
                    return Ok(Some(pw));
                }
                Err(e) if e.is::<WrongPassword>() => {
                    note = t("Пароль не подошёл. ").into();
                }
                Err(e) => {
                    return Err(anyhow!(
                        "{}",
                        tr!("Не удалось открыть бэкап: {}", format!("{:#}", e))
                    ));
                }
            }
        }
        bail!("{}", tr!("Пароль не подошёл."))
    }

    fn set_settings_status(&self, text: &str) {
        self.with_settings(|ui| ui.set_status(text));
    }

    /// "Connect" in Settings: open an existing repository or create a new one.
    fn connect_backup(&self) -> Result<()> {
        let Some(job) = self.selected_job() else {
            return Ok(());
        };
        let full = match self.ivars().main.borrow().as_ref() {
            Some(ui) => ui.settings.read_spec()?,
            None => return Ok(()),
        };
        let cfg = AppConfig::load()?;
        let local = full.local_path().map(PathBuf::from);
        let bare_key = spec_key(&without_secrets(&full));
        self.check_dest(&cfg, &job, local.as_deref(), &bare_key)?;
        self.set_settings_status(t("Проверяю доступ…"));
        let exists = full.exists().map_err(|e| {
            anyhow!(
                "{}",
                tr!("Не удалось связаться с хранилищем: {}", format!("{:#}", e))
            )
        })?;
        let pw = if exists {
            let Some(pw) = self.ask_password(
                t("Существующий бэкап"),
                t("Здесь уже есть бэкап. Введите его пароль."),
                false,
            ) else {
                self.set_settings_status(t("Отменено."));
                return Ok(());
            };
            full.check_password(&pw).map_err(|e| {
                if e.is::<WrongPassword>() {
                    anyhow!("{}", tr!("Пароль не подошёл."))
                } else {
                    anyhow!(
                        "{}",
                        tr!("Не удалось открыть бэкап: {}", format!("{:#}", e))
                    )
                }
            })?;
            pw
        } else {
            if let Some(dir) = &local
                && !is_empty_dir(dir)?
            {
                // A disk or a folder with other files: offer a subfolder for the backup.
                let sub = dir.join(BACKUP_SUBFOLDER);
                if sub.exists() && !is_empty_dir(&sub)? {
                    bail!(
                        "{}",
                        tr!(
                            "В папке {} уже есть непустая папка «{}», но бэкапа в ней нет. \
                         Выберите другую папку.",
                            dir.display(),
                            BACKUP_SUBFOLDER
                        )
                    );
                }
                let choice = self.alert(
                    t("В этой папке уже есть другие файлы"),
                    &tr!("Бэкап хранится в отдельной папке, чтобы не смешиваться с вашими файлами.\n\n\
                         Создать для него папку «{}» внутри {}?", BACKUP_SUBFOLDER, dir.display()),
                    &[t("Создать папку"), t("Выбрать другую…")],
                    NSAlertStyle::Informational,
                    None,
                );
                if choice != 0 {
                    self.set_settings_status(t("Выберите другую папку для бэкапа."));
                    return Ok(());
                }
                self.with_settings(|ui| ui.set_backup_folder(&sub));
                return self.connect_backup();
            }
            let Some(pw) = self.ask_password(
                t("Пароль для нового бэкапа"),
                t("Бэкап будет зашифрован этим паролем. Сохраните его в надёжном месте (например, в менеджере паролей): \
                 если пароль потерять, восстановить файлы не сможет никто, включая разработчиков. \
                 На этом Mac пароль будет храниться в Связке ключей."),
                true,
            ) else {
                self.set_settings_status(t("Отменено."));
                return Ok(());
            };
            full.init(&pw)?;
            pw
        };
        let bare = store_secrets(&full)?;
        keychain_set(&spec_key(&bare), &pw)?;
        {
            let mut s = self.ivars().shared.status.lock().unwrap();
            s.bad_passwords.remove(&spec_key(&bare));
        }
        self.update_job(&job.id, |j| j.repo = Some(bare))?;
        // The Restore tab showed the old storage (or nothing).
        *self.ivars().restore.borrow_mut() = None;
        if let Some(job) = self.selected_job() {
            self.reset_restore_tab(&job);
        }
        self.refill(|ui, job| ui.fill_backup(job));
        self.set_settings_status(if exists {
            t("Подключено к существующему бэкапу.")
        } else {
            t("Создан новый бэкап.")
        });
        Ok(())
    }

    fn choose_mirror(&self) -> Result<()> {
        let Some(job) = self.selected_job() else {
            return Ok(());
        };
        let Some(dir) = self.choose_folder(t(
            "Выберите папку для зеркала: на внешнем диске, флешке или сетевом диске. \
             В ней появится обычная копия выбранной папки iCloud.",
        )) else {
            return Ok(());
        };
        let mut dir = dir;
        if mirror::has_repository(&dir) {
            bail!(
                "{}",
                tr!(
                    "В папке {} лежит зашифрованный бэкап (снапшоты). Зеркало в ней его уничтожило бы: \
                 зеркало убирает всё, чего нет в iCloud. Выберите для зеркала другую, пустую папку.",
                    dir.display()
                )
            );
        }
        if mirror::load_settings(&dir)?.is_none() && !is_empty_dir(&dir)? {
            // Not a mirror yet, and other files are there: they would be moved
            // to the archive (or deleted) as "gone from iCloud". Use a subfolder.
            let sub = dir.join(MIRROR_SUBFOLDER);
            if sub.exists() && mirror::load_settings(&sub)?.is_none() && !is_empty_dir(&sub)? {
                bail!(
                    "{}",
                    tr!(
                        "В папке {} уже есть непустая папка «{}», и это не зеркало. \
                     Выберите другую папку.",
                        dir.display(),
                        MIRROR_SUBFOLDER
                    )
                );
            }
            let choice = self.alert(
                t("В этой папке уже есть другие файлы"),
                &tr!(
                    "Зеркало должно лежать в отдельной папке: всё, чего нет в iCloud, оно убирает \
                     в архив или удаляет — и ваши файлы тоже.\n\n\
                     Создать для зеркала папку «{}» внутри {}?",
                    MIRROR_SUBFOLDER,
                    dir.display()
                ),
                &[t("Создать папку"), t("Отмена")],
                NSAlertStyle::Warning,
                None,
            );
            if choice != 0 {
                return Ok(());
            }
            std::fs::create_dir_all(&sub)?;
            dir = sub;
        }
        let cfg = AppConfig::load()?;
        self.check_dest(&cfg, &job, Some(&dir), &dir.display().to_string())?;
        let source = job.source_root()?;
        match mirror::load_settings(&dir)? {
            Some(s) if s.source != source => {
                bail!(
                    "{}",
                    tr!(
                        "Эта папка уже используется как зеркало для {}.",
                        s.source.display()
                    )
                )
            }
            Some(_) => {}
            None => {
                let Some(policy) = self.ask_policy() else {
                    return Ok(());
                };
                mirror::save_settings(
                    &dir,
                    &MirrorSettings {
                        version: 1,
                        deleted: policy,
                        source,
                    },
                )?;
            }
        }
        self.update_job(&job.id, |j| j.mirror = Some(dir))?;
        if let Some(job) = self.selected_job() {
            self.reset_restore_tab(&job);
        }
        Ok(())
    }

    fn change_policy(&self) -> Result<()> {
        let Some(job) = self.selected_job() else {
            return Ok(());
        };
        let Some(dest) = job.mirror.clone() else {
            self.info(
                t("Папка не выбрана"),
                t("Сначала выберите папку для зеркала."),
            );
            return Ok(());
        };
        let Some(policy) = self.ask_policy() else {
            return Ok(());
        };
        mirror::save_settings(
            &dest,
            &MirrorSettings {
                version: 1,
                deleted: policy,
                source: job.source_root()?,
            },
        )?;
        Ok(())
    }

    /// Stops the job in that row if it runs, or takes it out of the queue.
    fn stop_or_dequeue(&self, row: isize) -> Result<()> {
        let cfg = AppConfig::load()?;
        let Some(job) = usize::try_from(row).ok().and_then(|r| cfg.jobs.get(r)) else {
            return Ok(());
        };
        let shared = &self.ivars().shared;
        let running = shared.status.lock().unwrap().running_job() == Some(job.id.as_str());
        if running {
            let n = shared.cancel.request();
            shared.status.lock().unwrap().stop_requests = n;
        } else {
            shared.status.lock().unwrap().queue.retain(|q| *q != job.id);
        }
        self.refresh();
        Ok(())
    }

    /// Start, take out of the queue, or stop the job in that list row.
    fn row_action_at(&self, row: isize) -> Result<()> {
        let cfg = AppConfig::load()?;
        let Some(job) = usize::try_from(row).ok().and_then(|r| cfg.jobs.get(r)) else {
            return Ok(());
        };
        let shared = &self.ivars().shared;
        let running = shared.status.lock().unwrap().running_job() == Some(job.id.as_str());
        if running {
            // Stop this job only; the queue goes on with the next one.
            let n = shared.cancel.request();
            shared.status.lock().unwrap().stop_requests = n;
        } else {
            let mut s = shared.status.lock().unwrap();
            if s.queue.contains(&job.id) {
                s.queue.retain(|q| *q != job.id);
            } else {
                drop(s);
                return self.enqueue(std::slice::from_ref(&job.id), true);
            }
        }
        self.refresh();
        Ok(())
    }

    // ------------------------------------------------------------ queue

    /// Puts jobs at the end of the queue (skipping ones already running or
    /// queued). `attended`: the user is here and can answer questions.
    fn enqueue(&self, ids: &[String], attended: bool) -> Result<()> {
        let cfg = AppConfig::load()?;
        let mut added = 0;
        {
            let mut s = self.ivars().shared.status.lock().unwrap();
            for id in ids {
                let Some(job) = cfg.job(id) else { continue };
                if !job.configured() || s.is_busy(id) {
                    continue;
                }
                s.queue.push_back(id.clone());
                if attended {
                    s.unattended.remove(id);
                } else {
                    s.unattended.insert(id.clone());
                }
                added += 1;
            }
        }
        if added == 0
            && let [id] = ids
            && let Some(job) = cfg.job(id)
            && !job.configured()
        {
            self.show_main(Some(TAB_SETTINGS));
        }
        self.start_next_queued();
        self.refresh();
        Ok(())
    }

    /// Starts the next queued job if nothing is running.
    fn start_next_queued(&self) {
        let next = {
            let mut s = self.ivars().shared.status.lock().unwrap();
            if s.running.is_some() {
                return;
            }
            s.queue.pop_front().map(|id| {
                let attended = !s.unattended.remove(&id);
                (id, attended)
            })
        };
        let Some((id, attended)) = next else { return };
        if attended {
            self.guard(|| self.start_job(&id, true));
        } else if let Err(e) = self.start_job(&id, false) {
            // Nobody is there to read an alert, and an open one would hold up
            // every later job: record it like any failed run.
            let name = AppConfig::load()
                .ok()
                .and_then(|c| c.job(&id).map(|j| j.name.clone()))
                .unwrap_or_default();
            let text = tr!("ошибка: {}", format!("{:#}", e));
            AppReporter {
                shared: self.ivars().shared.clone(),
            }
            .line(&format!("Could not start «{name}»: {e:#}"));
            History::record(&id, Level::Failed, &text);
            crate::prefs::job_finished(&name, Level::Failed, &text);
        }
    }

    /// Starts a job. Unless `attended`, it asks nothing: what is missing is an error.
    fn start_job(&self, id: &str, attended: bool) -> Result<()> {
        let cfg = AppConfig::load()?;
        let Some(job) = cfg.job(id).cloned() else {
            return Ok(());
        };
        let root = job.source_root()?;
        match job.kind {
            JobKind::Snapshots => {
                let Some(bare) = job.repo.clone() else {
                    return Ok(());
                };
                if bare.local_path().is_some_and(|p| !p.is_dir()) {
                    bail!(
                        "{}",
                        tr!(
                            "папка бэкапа недоступна (диск не подключён?): {}",
                            bare.location
                        )
                    );
                }
                // The run itself checks the saved password; asking (and
                // checking here, which takes a while) only without a good one.
                let account = spec_key(&bare);
                let known = keychain_get(&account).filter(|_| {
                    let s = self.ivars().shared.status.lock().unwrap();
                    !s.bad_passwords.contains(&account)
                });
                let pw = match known {
                    Some(pw) => pw,
                    None if !attended => bail!(
                        "{}",
                        tr!("нет пароля от бэкапа: запустите задание вручную, чтобы ввести его")
                    ),
                    None => match self.repo_password(&bare)? {
                        Some(pw) => pw,
                        None => return Ok(()),
                    },
                };
                let spec = load_secrets(&bare);
                let mut bcfg =
                    BackupConfig::new(root.clone(), journal_path("backup", &spec.location, &root)?);
                bcfg.retention = job.retention;
                let shared = self.ivars().shared.clone();
                self.spawn(
                    Activity::Backup,
                    Some(job.id.clone()),
                    move |rep, cancel| match run_backup(
                        &spec,
                        &pw,
                        native_cloud()?,
                        &bcfg,
                        rep,
                        cancel,
                    ) {
                        Ok(o) => Ok(backup_summary(&o, cancel.requested())),
                        Err(e) if e.is::<WrongPassword>() => {
                            shared.status.lock().unwrap().bad_passwords.insert(account);
                            bail!(
                                "{}",
                                tr!("пароль от бэкапа не подошёл: запустите задание вручную, чтобы ввести новый")
                            )
                        }
                        Err(e) => Err(e),
                    },
                );
            }
            JobKind::Mirror => {
                let Some(dest) = job.mirror.clone() else {
                    return Ok(());
                };
                if !dest.is_dir() {
                    bail!(
                        "{}",
                        tr!(
                            "папка зеркала недоступна (диск не подключён?): {}",
                            dest.display()
                        )
                    );
                }
                if mirror::load_settings(&dest)?.is_none() {
                    if !attended {
                        bail!(
                            "{}",
                            tr!(
                                "не выбрано, что делать с удалёнными файлами: запустите задание вручную"
                            )
                        );
                    }
                    // Settings missing (new disk, deleted file): ask again, never guess.
                    let Some(policy) = self.ask_policy() else {
                        return Ok(());
                    };
                    mirror::save_settings(
                        &dest,
                        &MirrorSettings {
                            version: 1,
                            deleted: policy,
                            source: root.clone(),
                        },
                    )?;
                }
                let journal = journal_path("mirror", &dest.to_string_lossy(), &root)?;
                let mcfg = MirrorConfig::new(root, dest, journal);
                self.spawn(
                    Activity::Mirror,
                    Some(job.id.clone()),
                    move |rep, cancel| {
                        let o = run_mirror(native_cloud()?, &mcfg, rep, cancel)?;
                        Ok(mirror_summary(&o))
                    },
                );
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ restore

    /// Puts the Restore tab into its initial state for a job.
    fn reset_restore_tab(&self, job: &JobCfg) {
        let loaded = self
            .ivars()
            .restore
            .borrow()
            .as_ref()
            .is_some_and(|st| st.job == job.id);
        if loaded {
            return;
        }
        if let Some(ui) = self.ivars().main.borrow().as_ref() {
            match (job.kind, job.configured()) {
                (JobKind::Mirror, true) => ui.restore.show_message(
                    t("Зеркало — это обычная копия файлов. Чтобы что-то восстановить, \
                     откройте папку зеркала и скопируйте нужное. Удалённые в iCloud файлы \
                     лежат там в папке архива («_Archive»)."),
                    true,
                    false,
                ),
                (_, false) => ui.restore.show_message(
                    t("Сначала настройте задание на вкладке «Настройки»."),
                    false,
                    false,
                ),
                (JobKind::Snapshots, true) => ui.restore.show_message(
                    t("Нажмите «Открыть бэкап», чтобы увидеть снапшоты и выбрать, что восстановить."),
                    false,
                    true,
                ),
            }
        }
    }

    /// Reads the snapshot list of the selected job into the Restore tab (in
    /// the background: remote storage can take many seconds).
    fn load_restore(&self) -> Result<()> {
        let Some(job) = self.selected_job() else {
            return Ok(());
        };
        let Some(bare) = job.repo.clone() else {
            return Ok(());
        };
        let account = spec_key(&bare);
        let known = keychain_get(&account).filter(|_| {
            let s = self.ivars().shared.status.lock().unwrap();
            !s.bad_passwords.contains(&account)
        });
        let password = match known {
            Some(p) => p,
            None => match self.repo_password(&bare)? {
                Some(p) => p,
                None => return Ok(()),
            },
        };
        let spec = load_secrets(&bare);
        *self.ivars().restore.borrow_mut() = Some(RestoreState {
            job: job.id.clone(),
            spec,
            password,
        });
        if let Some(ui) = self.ivars().main.borrow().as_ref() {
            ui.restore.show_message(t("Открываю бэкап…"), false, false);
        }
        self.load_in_background(None);
        Ok(())
    }

    /// (Re)loads the tree for the snapshot selected in the Restore tab.
    fn load_restore_tree(&self) -> Result<()> {
        let id = self
            .ivars()
            .main
            .borrow()
            .as_ref()
            .and_then(|ui| ui.restore.selected_snapshot());
        if let Some(id) = id {
            if let Some(ui) = self.ivars().main.borrow().as_ref() {
                ui.restore.set_loading();
            }
            self.load_in_background(Some(id));
        }
        Ok(())
    }

    fn load_in_background(&self, snapshot: Option<String>) {
        let (job, spec, password) = match self.ivars().restore.borrow().as_ref() {
            Some(st) => (st.job.clone(), st.spec.clone(), st.password.clone()),
            None => return,
        };
        let slot = self.ivars().loaded.clone();
        thread::spawn(move || {
            let result = match &snapshot {
                None => spec.browse(&password),
                Some(id) => spec.list_snapshot(&password, id).map(|e| (vec![], e)),
            };
            slot.lock().unwrap().push(Loaded {
                job,
                snapshot,
                result,
            });
        });
        let loading = &self.ivars().loading;
        loading.set(loading.get() + 1);
        if loading.get() > 1 {
            return; // the timer runs already
        }
        // SAFETY: `pollLoaded:` is implemented above and takes the timer.
        unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                0.15,
                self.target(),
                sel!(pollLoaded:),
                None,
                true,
            )
        };
    }

    /// Puts what the background thread read into the Restore tab.
    fn show_loaded(&self, l: Loaded) -> Result<()> {
        // Another job (or another snapshot) was selected meanwhile.
        let current = self
            .ivars()
            .restore
            .borrow()
            .as_ref()
            .is_some_and(|st| st.job == l.job);
        if !current {
            return Ok(());
        }
        let (snaps, entries) = match l.result {
            Ok(r) => r,
            Err(e) => {
                let state = self.ivars().restore.borrow_mut().take();
                if let Some(job) = self.selected_job() {
                    self.reset_restore_tab(&job);
                    if e.is::<WrongPassword>()
                        && state.is_some()
                        && let Some(bare) = &job.repo
                    {
                        let account = spec_key(bare);
                        let mut s = self.ivars().shared.status.lock().unwrap();
                        s.bad_passwords.insert(account);
                        drop(s);
                        // Asks for the right one.
                        return self.load_restore();
                    }
                }
                return Err(e);
            }
        };
        let main = self.ivars().main.borrow();
        let Some(ui) = main.as_ref() else {
            return Ok(());
        };
        match &l.snapshot {
            Some(id) => {
                if ui.restore.selected_snapshot().as_ref() != Some(id) {
                    return Ok(());
                }
            }
            None if snaps.is_empty() => {
                ui.restore.show_message(
                    t("В этом бэкапе ещё нет ни одного снапшота. Запустите задание на вкладке «Обзор»."),
                    false,
                    true,
                );
                drop(main);
                *self.ivars().restore.borrow_mut() = None;
                return Ok(());
            }
            None => {
                let labels: Vec<String> = snaps.iter().map(snapshot_label).collect();
                let ids: Vec<String> = snaps.iter().map(|s| s.id.to_string()).collect();
                ui.restore.set_snapshots(&labels, ids);
            }
        }
        ui.restore.set_tree(Tree::build(entries));
        Ok(())
    }

    fn run_restore(&self) -> Result<()> {
        let (job, spec, password) = match self.ivars().restore.borrow().as_ref() {
            Some(st) => (st.job.clone(), st.spec.clone(), st.password.clone()),
            None => return Ok(()),
        };
        let (snap, items) = match self.ivars().main.borrow().as_ref() {
            Some(ui) => (ui.restore.selected_snapshot(), ui.restore.selection()),
            None => return Ok(()),
        };
        let Some(snap_id) = snap else { return Ok(()) };
        if self.ivars().shared.status.lock().unwrap().running.is_some() {
            bail!(
                "{}",
                tr!(
                    "Сейчас выполняется другое задание. Восстановление можно запустить, когда оно закончится (или остановите его)."
                )
            );
        }
        let Some(parent) =
            self.choose_folder(t("Куда восстановить? Внутри будет создана новая папка."))
        else {
            return Ok(());
        };
        let stamp = timestamp().replace(':', "-");
        let dest = parent.join(tr!("iBindle — восстановлено {}", stamp));
        let what = if items.is_empty() {
            t("весь снапшот").to_string()
        } else {
            tr!("{} элем.", items.len())
        };
        let shared = self.ivars().shared.clone();
        if let Some(ui) = self.ivars().main.borrow().as_ref() {
            ui.show_tab(TAB_OVERVIEW);
        }
        self.spawn(Activity::Restore, Some(job), move |rep, _cancel| {
            rep.progress(&ibindle_core::Progress::new(
                ibindle_core::Phase::Restoring,
                t("Восстановление…"),
            ));
            spec.restore_items(&password, &snap_id, &items, &dest, Some(rep.clone()))?;
            rep.line(&format!("Restored {what} to {}", dest.display()));
            shared.status.lock().unwrap().reveal = Some(dest.clone());
            Ok((
                Level::Ok,
                tr!("Восстановлено ({}) в {}", what, dest.display()),
            ))
        });
        Ok(())
    }

    // ------------------------------------------------------------ worker

    fn spawn(
        &self,
        activity: Activity,
        job: Option<String>,
        work: impl FnOnce(Arc<dyn Reporter>, &Cancel) -> Result<(Level, String)> + Send + 'static,
    ) {
        let shared = self.ivars().shared.clone();
        {
            let mut s = shared.status.lock().unwrap();
            if s.running.is_some() {
                return;
            }
            shared.cancel.reset();
            s.running = Some((activity, job.clone()));
            s.started = Some(std::time::Instant::now());
            s.progress = None;
            s.stop_requests = 0;
        }
        let name = job
            .as_deref()
            .and_then(|id| AppConfig::load().ok()?.job(id).map(|j| j.name.clone()))
            .unwrap_or_default();
        thread::spawn(move || {
            let rep: Arc<dyn Reporter> = Arc::new(AppReporter {
                shared: shared.clone(),
            });
            crate::state::rotate_log();
            rep.line(&format!("=== {activity:?} «{name}» started"));
            if activity != Activity::Restore
                && let Some(id) = &job
            {
                History::mark_running(id);
            }
            // Keep the Mac awake while the job runs (the display may still sleep,
            // the screen may be locked). Released when the job ends.
            let info = NSProcessInfo::processInfo();
            let activity_token = crate::prefs::keep_awake().then(|| {
                info.beginActivityWithOptions_reason(
                    NSActivityOptions::UserInitiated,
                    &NSString::from_str(t("iBindle: идёт бэкап")),
                )
            });
            // A bug that panics must end this run, not leave the app "running"
            // until it is restarted.
            let result = catch_unwind(AssertUnwindSafe(|| work(rep.clone(), &shared.cancel)))
                .unwrap_or_else(|p| {
                    let what = p
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| p.downcast_ref::<&str>().copied())
                        .unwrap_or("?");
                    Err(anyhow!("internal error: {what}"))
                });
            if let Some(token) = activity_token {
                // SAFETY: the token is the one returned by beginActivity above.
                unsafe { info.endActivity(&token) };
            }
            let (level, summary) = match result {
                Ok(done) => done,
                Err(e)
                    if e.downcast_ref::<ibindle_core::util::AlreadyRunning>()
                        .is_some() =>
                {
                    rep.line(&format!("{e:#}"));
                    let text = t("уже выполняется в другом месте (например, в Терминале)");
                    (Level::Failed, text.to_string())
                }
                Err(e) => {
                    rep.line(&format!("error: {e:#}"));
                    // The whole chain: the reason comes last.
                    let mut m = tr!("ошибка: {}", format!("{:#}", e));
                    if m.chars().count() > 300 {
                        m = m.chars().take(300).collect::<String>() + "…";
                    }
                    (Level::Failed, m)
                }
            };
            rep.line(&format!("=== {activity:?} «{name}» finished: {summary}"));
            if activity != Activity::Restore
                && let Some(id) = &job
            {
                History::record(id, level, &summary);
                crate::prefs::job_finished(&name, level, &summary);
                shared.refresh_dest_info();
            }
            let mut s = shared.status.lock().unwrap();
            s.running = None;
            s.started = None;
            s.progress = None;
            s.stop_requests = 0;
            s.changed = true;
        });
        self.refresh();
    }
}

/// The menu bar shown while one of our windows is open: app menu (About,
/// Settings ⌘,, Hide ⌘H, Quit ⌘Q), Edit (⌘Z/X/C/V/A, also needed for text
/// fields to accept them) and Window (Close ⌘W, Minimize ⌘M).
fn install_main_menu(mtm: MainThreadMarker, delegate: &AnyObject) {
    fn submenu(
        mtm: MainThreadMarker,
        title: &str,
        items: &[(&str, Sel, &str, bool)],
        delegate: &AnyObject,
    ) -> Retained<NSMenuItem> {
        let menu = NSMenu::new(mtm);
        menu.setTitle(&NSString::from_str(title));
        for (title, action, key, ours) in items {
            if title.is_empty() {
                menu.addItem(&NSMenuItem::separatorItem(mtm));
                continue;
            }
            // SAFETY: standard responder-chain actions (nil target), or actions
            // implemented by the delegate when `ours`.
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(*action),
                    &NSString::from_str(key),
                )
            };
            if *ours {
                // SAFETY: the delegate lives as long as the app.
                unsafe { item.setTarget(Some(delegate)) };
            }
            menu.addItem(&item);
        }
        let holder = NSMenuItem::new(mtm);
        holder.setSubmenu(Some(&menu));
        holder
    }
    let sep = ("", sel!(self), "", false);
    let main = NSMenu::new(mtm);
    main.addItem(&submenu(
        mtm,
        "iBindle",
        &[
            (
                t("О программе iBindle"),
                sel!(orderFrontStandardAboutPanel:),
                "",
                false,
            ),
            sep,
            (t("Настройки…"), sel!(openSettings:), ",", true),
            sep,
            (t("Скрыть iBindle"), sel!(hide:), "h", false),
            sep,
            (t("Выйти из iBindle"), sel!(quit:), "q", true),
        ],
        delegate,
    ));
    main.addItem(&submenu(
        mtm,
        t("Правка"),
        &[
            (t("Отменить"), sel!(undo:), "z", false),
            sep,
            (t("Вырезать"), sel!(cut:), "x", false),
            (t("Копировать"), sel!(copy:), "c", false),
            (t("Вставить"), sel!(paste:), "v", false),
            (t("Выбрать все"), sel!(selectAll:), "a", false),
        ],
        delegate,
    ));
    let window = submenu(
        mtm,
        t("Окно"),
        &[
            (t("Главное окно"), sel!(openMain:), "0", true),
            (t("Закрыть окно"), sel!(performClose:), "w", false),
            (t("Свернуть"), sel!(performMiniaturize:), "m", false),
        ],
        delegate,
    );
    main.addItem(&window);
    let app = NSApplication::sharedApplication(mtm);
    app.setMainMenu(Some(&main));
    if let Some(m) = window.submenu() {
        app.setWindowsMenu(Some(&m));
    }
}

/// True if the two paths are the same folder or one contains the other.
fn overlaps(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let (a, b) = (norm(a), norm(b));
    a.starts_with(&b) || b.starts_with(&a)
}

fn open_path(p: &Path) {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy()));
    NSWorkspace::sharedWorkspace().openURL(&url);
}

/// The result of a mirror run, about the whole copy (not only this run):
/// "зеркало актуально: 2 042 файла · за этот запуск скопировано 24, …" or
/// "в зеркале 1 050 из 2 042 файлов · осталось 992 файла, 30 GB · …".
fn mirror_summary(o: &ibindle_core::mirror::MirrorOutcome) -> (Level, String) {
    use crate::i18n::n_files;
    let mut skipped = if o.problems.is_empty() {
        String::new()
    } else {
        tr!(", пропущено {}", o.problems.len())
    };
    if !o.failed.is_empty() {
        skipped.push_str(&tr!(", ошибок {}", o.failed.len()));
    }
    let level = if o.stopped {
        Level::Stopped
    } else if !o.failed.is_empty() {
        Level::Failed
    } else {
        Level::Ok
    };
    let text = if o.not_copied == 0 && !o.stopped {
        tr!(
            "зеркало актуально: {} · за этот запуск скопировано {}, в архив {}, удалено {}{}",
            n_files(o.source_files),
            o.copied,
            o.archived,
            o.deleted,
            skipped
        )
    } else {
        tr!(
            "в зеркале {} из {} · осталось {}, {} · за этот запуск скопировано {}{}{}",
            o.source_files.saturating_sub(o.not_copied),
            n_files(o.source_files),
            n_files(o.not_copied),
            crate::i18n::size(o.not_copied_bytes),
            o.copied,
            skipped,
            if o.stopped {
                t(" (остановлено)")
            } else {
                ""
            }
        )
    };
    (level, text)
}

/// "Расписание: каждый день в 03:00 · следующий запуск завтра в 03:00".
fn schedule_text(job: &JobCfg, hist: &History) -> String {
    let what = job.schedule.text();
    let tz = ibindle_core::jiff::tz::TimeZone::system();
    let now = ibindle_core::jiff::Timestamp::now();
    let last = hist.last_finished(&job.id);
    match job.schedule.next_run(job.schedule_since, last, now, &tz) {
        Some(at) if job.configured() => tr!(
            "Расписание: {} · следующий запуск {}",
            what,
            crate::schedule::when_future(at, &tz)
        ),
        _ => tr!("Расписание: {}", what),
    }
}

/// Opens the app again once this process has exited (for a restart).
fn relaunch() {
    let bundle = objc2_foundation::NSBundle::mainBundle()
        .bundlePath()
        .to_string();
    let pid = std::process::id().to_string();
    let _ = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "while kill -0 \"$0\" 2>/dev/null; do sleep 0.2; done; /usr/bin/open \"$1\" --args --show",
            &pid,
            &bundle,
        ])
        .spawn();
}

pub fn run() {
    // SAFETY: the first thing the app does; there are no other threads yet.
    unsafe { ibindle_core::ssh::init() };
    let mtm = MainThreadMarker::new().expect("must start on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    // One app instance per user: a second one would share journals and status.
    let lock = ibindle_core::util::state_dir()
        .and_then(|d| ibindle_core::util::ProcessLock::try_acquire(&d.join("app.lock"), "iBindle"));
    let _lock = match lock {
        Ok(l) => l,
        Err(e) => {
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            let a = NSAlert::new(mtm);
            if e.downcast_ref::<ibindle_core::util::AlreadyRunning>()
                .is_some()
            {
                a.setMessageText(&NSString::from_str(t("iBindle уже запущен")));
                a.setInformativeText(&NSString::from_str(t(
                    "Его значок ☁︎ находится в строке меню.",
                )));
            } else {
                a.setMessageText(&NSString::from_str(t("Не удалось запустить iBindle")));
                a.setInformativeText(&NSString::from_str(&format!("{e:#}")));
            }
            a.runModal();
            return;
        }
    };
    let delegate = Delegate::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
}

/// Sets (or clears, for "") the SF Symbol image of a menu item.
fn set_icon(item: &NSMenuItem, symbol: &str) {
    let img = if symbol.is_empty() {
        None
    } else {
        NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(symbol),
            None,
        )
    };
    item.setImage(img.as_deref());
    // macOS 27 hides menu item images unless asked: preferredImageVisibility =
    // NSMenuItemImageVisibilityVisible (1). Not in objc2-app-kit yet, and the
    // selector does not exist on older macOS, hence the check.
    let sel = sel!(setPreferredImageVisibility:);
    if item.respondsToSelector(sel) {
        // SAFETY: the property is an NSInteger enum (AppKit NSMenuItem.h, macOS 27).
        let _: () = unsafe { msg_send![item, setPreferredImageVisibility: 1 as NSInteger] };
    }
}

/// Subfolder created for the mirror when the chosen folder already has other files.
const MIRROR_SUBFOLDER: &str = "iBindle Mirror";

/// Subfolder created for the backup when the chosen folder already has other files.
const BACKUP_SUBFOLDER: &str = "iBindle Backup";

/// True if the folder is missing or holds nothing but Finder's .DS_Store.
fn is_empty_dir(dir: &Path) -> Result<bool> {
    if !dir.exists() {
        return Ok(true);
    }
    Ok(!std::fs::read_dir(dir)?
        .flatten()
        .any(|e| e.file_name() != ".DS_Store"))
}

/// Shows a file or folder selected in Finder.
fn reveal(p: &Path) {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy()));
    NSWorkspace::sharedWorkspace()
        .activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
}

/// Where a job's data goes, for people.
fn dest_text(job: &JobCfg) -> String {
    match job.kind {
        JobKind::Snapshots => job
            .repo
            .as_ref()
            .map_or(t("не настроено").into(), |r| r.display()),
        JobKind::Mirror => job.mirror.as_deref().map_or(t("не настроено").into(), |p| {
            p.display().to_string()
        }),
    }
}

/// One line about a finished backup, for the menu and the job list.
fn backup_summary(o: &ibindle_core::BackupOutcome, stopped: bool) -> (Level, String) {
    use crate::i18n::n_files;
    let mut text = if o.complete {
        t("завершён").to_string()
    } else if o.failed > 0 {
        let mut s = tr!(
            "почти готово: не скачалось из iCloud файлов: {}, повторим при следующем запуске",
            o.failed
        );
        if o.remaining_files > 0 {
            s.push_str(&tr!("; ещё осталось {}", n_files(o.remaining_files)));
        }
        s
    } else if o.remaining_files > 0 {
        tr!("сохранён частично, осталось {}", n_files(o.remaining_files))
    } else {
        t("сохранён частично (остановлено)").to_string()
    };
    if o.unreadable > 0 {
        text.push_str(&tr!(
            "; не удалось прочитать: {} (подробности в журнале)",
            o.unreadable
        ));
    }
    if o.forgotten > 0 {
        text.push_str(&tr!("; удалено старых снапшотов: {}", o.forgotten));
    }
    let level = if stopped && !o.complete {
        Level::Stopped
    } else if o.failed > 0 || o.unreadable > 0 {
        Level::Failed
    } else {
        Level::Ok
    };
    (level, text)
}

/// One line describing a snapshot, in the interface language.
fn snapshot_label(s: &ibindle_core::repo::SnapshotFile) -> String {
    let kind = if is_complete(s) {
        t("полный")
    } else {
        t("частичный")
    };
    format!(
        "{} · {kind} · {} · {}",
        s.time.strftime(crate::i18n::date_time_format()),
        crate::i18n::n_files(snapshot_files(s)),
        &s.id.to_string()[..8]
    )
}
