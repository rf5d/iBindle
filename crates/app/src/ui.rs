// SPDX-License-Identifier: GPL-3.0-or-later
//! The menu bar UI: an NSStatusItem with a menu, a 1-second timer that copies
//! the worker's status into the menu, and modal dialogs for setup.
//!
//! All AppKit calls happen on the main thread (enforced by `MainThreadMarker`
//! and `MainThreadOnly`). Backups and mirrors run on a worker thread that only
//! touches `Shared` (a Mutex), never AppKit.

use std::cell::{OnceCell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use anyhow::{Result, anyhow, bail};
use ibindle_core::mirror::{self, MirrorSettings, POLICY_EXPLANATION};
use ibindle_core::repo::snapshot_label;
use ibindle_core::util::{journal_path, timestamp};
use ibindle_core::{
    BackupConfig, Cancel, DeletedPolicy, MirrorConfig, RepoSpec, Reporter, native_cloud,
    run_backup, run_mirror,
};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::NSImage;
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSMenu, NSMenuItem, NSModalResponseOK, NSOpenPanel, NSSecureTextField,
    NSStatusBar, NSStatusItem, NSTextField, NSVariableStatusItemLength, NSView, NSWindow,
    NSWindowDelegate, NSWorkspace,
};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSInteger, NSNotification, NSObject, NSObjectProtocol, NSPoint,
    NSRect, NSSize, NSString, NSTimer, NSURL, ns_string,
};

use crate::restore::{RestoreUi, Tree};
use crate::settings::SettingsUi;
use crate::state::{
    AppConfig, AppReporter, History, Job, Shared, config_path, keychain_get, keychain_set,
    load_secrets, log_path, spec_key, store_secrets,
};

#[derive(Default)]
pub struct Ivars {
    shared: Shared,
    status_item: OnceCell<Retained<NSStatusItem>>,
    line1: OnceCell<Retained<NSMenuItem>>,
    line2: OnceCell<Retained<NSMenuItem>>,
    backup_item: OnceCell<Retained<NSMenuItem>>,
    mirror_item: OnceCell<Retained<NSMenuItem>>,
    stop_item: OnceCell<Retained<NSMenuItem>>,
    timer: OnceCell<Retained<NSTimer>>,
    settings: RefCell<Option<SettingsUi>>,
    restore: RefCell<Option<RestoreState>>,
}

/// The open Restore window plus what it needs to read the repository.
struct RestoreState {
    ui: RestoreUi,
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
    }

    // SAFETY: NSWindowDelegate has no safety requirements.
    unsafe impl NSWindowDelegate for Delegate {
        // SAFETY: signature matches -windowWillClose:.
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, n: &NSNotification) {
            self.after_window_hidden(n.object().as_deref());
        }
    }

    // Menu actions and the timer. SAFETY (all): signatures are `-(void)name:(id)sender`.
    impl Delegate {
        #[unsafe(method(backupNow:))]
        fn backup_now(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.start_backup());
        }

        #[unsafe(method(mirrorNow:))]
        fn mirror_now(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.start_mirror());
        }

        #[unsafe(method(stop:))]
        fn stop(&self, _sender: Option<&AnyObject>) {
            let n = self.ivars().shared.cancel.request();
            self.ivars().shared.status.lock().unwrap().stop_requests = n;
            self.refresh();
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

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            self.show_settings();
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

        #[unsafe(method(settingsKindChanged:))]
        fn settings_kind_changed(&self, _sender: Option<&AnyObject>) {
            if let Some(ui) = self.ivars().settings.borrow().as_ref() {
                ui.apply_kind();
            }
        }

        #[unsafe(method(settingsChooseSource:))]
        fn settings_choose_source(&self, _sender: Option<&AnyObject>) {
            self.guard(|| {
                let Some(dir) = self.choose_folder("Какую папку защищать? Обычно это папка внутри iCloud Drive.")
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
                "Выберите папку для бэкапа: на внешнем диске, NAS или в другом месте. \
                 Пустую папку или папку с существующим бэкапом iBindle.",
            ) else {
                return;
            };
            if let Some(ui) = self.ivars().settings.borrow().as_ref() {
                ui.set_backup_folder(&dir);
            }
            // Choosing the folder is the whole step: connect right away.
            self.guard(|| self.connect_backup());
        }

        #[unsafe(method(settingsConnect:))]
        fn settings_connect(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.connect_backup());
        }

        #[unsafe(method(settingsChooseMirror:))]
        fn settings_choose_mirror(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.choose_mirror().map(|_| ()));
            self.refill_part(|ui, cfg| ui.fill_mirror(cfg));
        }

        #[unsafe(method(settingsChangePolicy:))]
        fn settings_change_policy(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.change_policy());
            self.refill_part(|ui, cfg| ui.fill_mirror(cfg));
        }

        #[unsafe(method(settingsClose:))]
        fn settings_close(&self, _sender: Option<&AnyObject>) {
            let cfg = AppConfig::load().unwrap_or_default();
            let unsaved = self
                .ivars()
                .settings
                .borrow()
                .as_ref()
                .is_some_and(|ui| ui.backup_unsaved(&cfg));
            if unsaved {
                match self.alert(
                    "Настройки бэкапа не сохранены",
                    "Хранилище бэкапа изменено, но ещё не подключено: без этого настройки не сохранятся.",
                    &["Подключить сейчас…", "Закрыть без сохранения", "Отмена"],
                    NSAlertStyle::Warning,
                    None,
                ) {
                    0 => {
                        self.guard(|| self.connect_backup());
                        return;
                    }
                    1 => {}
                    _ => return,
                }
            }
            if let Some(ui) = self.ivars().settings.borrow().as_ref() {
                self.hide_window(&ui.window);
            }
        }

        #[unsafe(method(restore:))]
        fn restore(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.open_restore());
        }

        #[unsafe(method(restoreSnapshotChanged:))]
        fn restore_snapshot_changed(&self, _sender: Option<&AnyObject>) {
            self.guard(|| self.load_restore_tree());
        }

        #[unsafe(method(restoreToggle:))]
        fn restore_toggle(&self, _sender: Option<&AnyObject>) {
            if let Some(st) = self.ivars().restore.borrow().as_ref() {
                st.ui.toggle_clicked();
            }
        }

        #[unsafe(method(restoreCancel:))]
        fn restore_cancel(&self, _sender: Option<&AnyObject>) {
            if let Some(st) = self.ivars().restore.borrow().as_ref() {
                self.hide_window(&st.ui.window);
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
                    "Идёт работа",
                    "Если выйти сейчас, текущая пачка не сохранится. Ничего не потеряется: при следующем запуске работа продолжится с последнего сохранённого места, а скачанные файлы вернутся в iCloud.",
                    &["Остановить и выйти", "Отмена"],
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
            self.refresh();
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

    fn item(&self, title: &str, action: Option<Sel>) -> Retained<NSMenuItem> {
        self.item_with_icon(title, action, "")
    }

    fn item_with_icon(
        &self,
        title: &str,
        action: Option<Sel>,
        symbol: &str,
    ) -> Retained<NSMenuItem> {
        let item = self.item_plain(title, action);
        set_icon(&item, symbol);
        item
    }

    fn item_plain(&self, title: &str, action: Option<Sel>) -> Retained<NSMenuItem> {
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
        item
    }

    fn setup(&self) {
        let mtm = self.mtm();
        let app = NSApplication::sharedApplication(mtm);
        // Menu bar only: no Dock icon, no main window.
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        install_main_menu(mtm, self.target());
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = item.button(mtm) {
            button.setTitle(ns_string!("☁︎"));
        }

        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        let iv = self.ivars();
        let line1 = self.item("", None);
        let line2 = self.item("", None);
        let backup =
            self.item_with_icon("Сделать бэкап сейчас", Some(sel!(backupNow:)), "archivebox");
        let mirror = self.item_with_icon(
            "Обновить зеркало сейчас",
            Some(sel!(mirrorNow:)),
            "externaldrive",
        );
        let stop = self.item_with_icon("Остановить", Some(sel!(stop:)), "stop.circle");
        for it in [&line1, &line2] {
            menu.addItem(it);
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        for it in [&backup, &mirror, &stop] {
            menu.addItem(it);
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&self.item_with_icon(
            "Восстановить из бэкапа…",
            Some(sel!(restore:)),
            "clock.arrow.circlepath",
        ));
        menu.addItem(&self.item_with_icon("Настройки…", Some(sel!(openSettings:)), "gearshape"));
        menu.addItem(&self.item_with_icon("Открыть журнал", Some(sel!(openLog:)), "doc.text"));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&self.item_with_icon("Выйти из iBindle", Some(sel!(quit:)), "power"));
        item.setMenu(Some(&menu));

        let _ = iv.status_item.set(item);
        let _ = iv.line1.set(line1);
        let _ = iv.line2.set(line2);
        let _ = iv.backup_item.set(backup);
        let _ = iv.mirror_item.set(mirror);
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
        let _ = iv.timer.set(timer);
        self.refresh();

        let cfg = AppConfig::load().unwrap_or_default();
        if cfg.backup.is_none() && cfg.mirror.is_none() {
            self.alert(
                "iBindle",
                "Приложение живёт в строке меню (значок ☁︎).\n\nСейчас откроются настройки: выберите, куда делать бэкап (снапшоты с историей версий и шифрованием) и/или куда класть зеркало (обычная копия файлов, которую видно в Finder). Можно и то и другое.",
                &["Понятно"],
                NSAlertStyle::Informational,
                None,
            );
            self.show_settings();
        }
    }

    /// Copies the shared status into the menu.
    fn refresh(&self) {
        let iv = self.ivars();
        let reveal = iv.shared.status.lock().unwrap().reveal.take();
        if let Some(p) = reveal {
            let url = NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy()));
            NSWorkspace::sharedWorkspace()
                .activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
        }
        let shared = &iv.shared;
        let (running, stops) = {
            let s = shared.status.lock().unwrap();
            (s.running.is_some(), s.stop_requests)
        };
        let cfg = AppConfig::load().unwrap_or_default();
        let [l1, l2] = shared.lines(&cfg);
        for (item, (text, symbol)) in [(iv.line1.get(), l1), (iv.line2.get(), l2)] {
            if let Some(it) = item {
                it.setTitle(&NSString::from_str(&text));
                it.setHidden(text.is_empty());
                set_icon(it, symbol);
            }
        }
        if let Some(it) = iv.backup_item.get() {
            it.setEnabled(!running);
            it.setTitle(&NSString::from_str(if cfg.backup.is_some() {
                "Сделать бэкап сейчас"
            } else {
                "Сделать бэкап… (сначала настроить)"
            }));
        }
        if let Some(it) = iv.mirror_item.get() {
            it.setEnabled(!running);
            it.setTitle(&NSString::from_str(if cfg.mirror.is_some() {
                "Обновить зеркало сейчас"
            } else {
                "Обновить зеркало… (сначала настроить)"
            }));
        }
        if let Some(it) = iv.stop_item.get() {
            it.setEnabled(running && stops < 2);
            it.setTitle(&NSString::from_str(if stops == 0 {
                "Остановить"
            } else {
                "Прервать немедленно"
            }));
        }
        if let Some(item) = iv.status_item.get()
            && let Some(button) = item.button(self.mtm())
        {
            button.setTitle(&NSString::from_str(&format!("☁︎{}", shared.badge())));
        }
    }

    /// Runs an action and shows any error in an alert.
    fn guard(&self, f: impl FnOnce() -> Result<()>) {
        if let Err(e) = f() {
            self.alert(
                "Ошибка",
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
            first.setPlaceholderString(Some(ns_string!("Пароль")));
            view.addSubview(&first);
            let second = confirm.then(|| {
                let f = NSSecureTextField::initWithFrame(
                    NSSecureTextField::alloc(mtm),
                    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(280.0, 24.0)),
                );
                f.setPlaceholderString(Some(ns_string!("Ещё раз")));
                view.addSubview(&f);
                f
            });
            if self.alert(
                title,
                text,
                &["OK", "Отмена"],
                NSAlertStyle::Informational,
                Some(&view),
            ) != 0
            {
                return None;
            }
            let p1 = first.stringValue().to_string();
            if p1.is_empty() {
                self.info("Пустой пароль", "Введите пароль.");
                continue;
            }
            if let Some(f) = second
                && f.stringValue().to_string() != p1
            {
                self.info(
                    "Пароли не совпадают",
                    "Введите одинаковый пароль в оба поля.",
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
        panel.setPrompt(Some(ns_string!("Выбрать")));
        if panel.runModal() != NSModalResponseOK {
            return None;
        }
        let url = panel.URLs().firstObject()?;
        url.path().map(|p| PathBuf::from(p.to_string()))
    }

    // ------------------------------------------------------------ backup

    /// Repository password from the Keychain, or asked (and then saved).
    fn password_for(&self, bare: &RepoSpec) -> Option<String> {
        let account = spec_key(bare);
        if let Some(p) = keychain_get(&account) {
            return Some(p);
        }
        let pw = self.ask_password(
            "Пароль бэкапа",
            &format!("Введите пароль от бэкапа в {}.", bare.display()),
            false,
        )?;
        let _ = keychain_set(&account, &pw);
        Some(pw)
    }

    /// "Connect" in Settings: open an existing repository or create a new one.
    fn connect_backup(&self) -> Result<()> {
        let full = match self.ivars().settings.borrow().as_ref() {
            Some(ui) => ui.read_spec()?,
            None => return Ok(()),
        };
        if !full.location.contains(':') {
            let cfg = AppConfig::load()?;
            let folder = Path::new(&full.location);
            if let Some(m) = &cfg.mirror
                && overlaps(folder, m)
            {
                bail!(
                    "Бэкап и зеркало должны лежать в разных папках, не вложенных друг в друга. \
                     Сейчас зеркало в {}.",
                    m.display()
                );
            }
            if overlaps(folder, &cfg.source_root()?) {
                bail!(
                    "Папка бэкапа не может быть внутри защищаемой папки iCloud (или содержать её)."
                );
            }
        }
        self.set_settings_status("Проверяю доступ…");
        let exists = full
            .exists()
            .map_err(|e| anyhow!("Не удалось связаться с хранилищем: {e:#}"))?;
        let pw = if exists {
            let Some(pw) = self.ask_password(
                "Существующий бэкап",
                "Здесь уже есть бэкап. Введите его пароль.",
                false,
            ) else {
                self.set_settings_status("Отменено.");
                return Ok(());
            };
            full.open(&pw)
                .map_err(|e| anyhow!("Не удалось открыть бэкап (неверный пароль?): {e:#}"))?;
            pw
        } else {
            if !full.location.contains(':') {
                let dir = Path::new(&full.location);
                if dir.exists()
                    && std::fs::read_dir(dir)?
                        .flatten()
                        .any(|e| e.file_name() != ".DS_Store")
                {
                    bail!(
                        "Папка {} не пуста. Выберите пустую папку или папку с уже существующим бэкапом.",
                        dir.display()
                    );
                }
            }
            let Some(pw) = self.ask_password(
                "Пароль для нового бэкапа",
                "Бэкап будет зашифрован этим паролем. Сохраните его в надёжном месте (например, в менеджере паролей): \
                 если пароль потерять, восстановить файлы не сможет никто, включая разработчиков. \
                 На этом Mac пароль будет храниться в Связке ключей.",
                true,
            ) else {
                self.set_settings_status("Отменено.");
                return Ok(());
            };
            full.init(&pw)?;
            pw
        };
        let bare = store_secrets(&full)?;
        keychain_set(&spec_key(&bare), &pw)?;
        let mut cfg = AppConfig::load()?;
        cfg.backup = Some(bare);
        cfg.save()?;
        self.refill_part(|ui, cfg| ui.fill_backup(cfg));
        self.set_settings_status(if exists {
            "Подключено к существующему бэкапу."
        } else {
            "Создан новый бэкап."
        });
        Ok(())
    }

    fn set_settings_status(&self, text: &str) {
        if let Some(ui) = self.ivars().settings.borrow().as_ref() {
            ui.set_status(text);
        }
    }

    fn show_settings(&self) {
        let mtm = self.mtm();
        if self.ivars().settings.borrow().is_none() {
            let ui = crate::settings::build(mtm, self.target());
            *self.ivars().settings.borrow_mut() = Some(ui);
        }
        let visible = self
            .ivars()
            .settings
            .borrow()
            .as_ref()
            .is_some_and(|ui| ui.window.isVisible());
        if !visible {
            self.refill_settings();
        }
        if let Some(ui) = self.ivars().settings.borrow().as_ref() {
            self.present(&ui.window);
        }
    }

    /// Shows one of our windows. While a window is open the app behaves like a
    /// regular app (own menu bar with ⌘Q/⌘W, Dock icon); see `after_window_hidden`.
    fn present(&self, window: &NSWindow) {
        let mtm = self.mtm();
        let app = NSApplication::sharedApplication(mtm);
        window.setDelegate(Some(ProtocolObject::from_ref(self)));
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        if !window.isVisible() {
            window.center();
        }
        window.makeKeyAndOrderFront(None);
    }

    fn hide_window(&self, window: &NSWindow) {
        window.orderOut(None);
        self.after_window_hidden(None);
    }

    /// Back to a menu-bar-only app once none of our windows is on screen.
    /// `closing` is a window that is about to close but still reports visible.
    fn after_window_hidden(&self, closing: Option<&AnyObject>) {
        let is_closing = |w: &NSWindow| {
            closing.is_some_and(|c| std::ptr::eq(c, w as *const NSWindow as *const AnyObject))
        };
        let iv = self.ivars();
        let mut visible = false;
        if let Some(ui) = iv.settings.borrow().as_ref() {
            visible |= ui.window.isVisible() && !is_closing(&ui.window);
        }
        if let Some(st) = iv.restore.borrow().as_ref() {
            visible |= st.ui.window.isVisible() && !is_closing(&st.ui.window);
        }
        if !visible {
            NSApplication::sharedApplication(self.mtm())
                .setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        }
    }

    /// Refreshes one part of the Settings window, keeping unsaved typing elsewhere.
    fn refill_part(&self, f: impl FnOnce(&SettingsUi, &AppConfig)) {
        let cfg = AppConfig::load().unwrap_or_default();
        if let Some(ui) = self.ivars().settings.borrow().as_ref() {
            f(ui, &cfg);
        }
        self.refresh();
    }

    fn refill_settings(&self) {
        let cfg = AppConfig::load().unwrap_or_default();
        if let Some(ui) = self.ivars().settings.borrow().as_ref() {
            ui.fill(&cfg);
        }
        self.refresh();
    }

    /// Changes what is protected. A mirror made from another folder cannot be
    /// reused (it would look like everything was deleted), so it is unlinked.
    fn set_source(&self, dir: Option<PathBuf>) -> Result<()> {
        let mut cfg = AppConfig::load()?;
        cfg.source = dir;
        let source = cfg.source_root()?;
        if let Some(dest) = &cfg.mirror
            && let Ok(Some(s)) = mirror::load_settings(dest)
            && s.source != source
        {
            self.info(
                "Зеркало отключено",
                &format!(
                    "Папка зеркала {} содержит копию другой папки. Для новой папки выберите в настройках новое место для зеркала.",
                    dest.display()
                ),
            );
            cfg.mirror = None;
        }
        cfg.save()?;
        self.refill_part(|ui, cfg| {
            ui.fill_source(cfg);
            ui.fill_mirror(cfg);
        });
        Ok(())
    }

    fn start_backup(&self) -> Result<()> {
        let cfg = AppConfig::load()?;
        let Some(bare) = cfg.backup.clone() else {
            self.show_settings();
            return Ok(());
        };
        let Some(pw) = self.password_for(&bare) else {
            return Ok(());
        };
        let spec = load_secrets(&bare);
        let root = AppConfig::load()?.source_root()?;
        let bcfg = BackupConfig::new(root.clone(), journal_path("backup", &spec.location, &root)?);
        self.start_job(Job::Backup, move |rep, cancel| {
            let o = run_backup(&spec, &pw, native_cloud()?, &bcfg, rep, cancel)?;
            Ok(if o.complete {
                "завершён".to_string()
            } else {
                format!("сохранён частично, осталось {} файлов", o.remaining_files)
            })
        });
        Ok(())
    }

    // ------------------------------------------------------------ mirror

    /// The mandatory, explicit choice of what happens to deleted files.
    fn ask_policy(&self) -> Option<DeletedPolicy> {
        let mtm = self.mtm();
        let (question, body) = POLICY_EXPLANATION
            .split_once("\n\n")
            .unwrap_or(("", POLICY_EXPLANATION));
        loop {
            let days = NSTextField::initWithFrame(
                NSTextField::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(120.0, 24.0)),
            );
            days.setStringValue(ns_string!("30"));
            let text = format!("{body}\n\nСрок хранения архива, дней (для первого варианта):");
            match self.alert(
                question,
                &text,
                &[
                    "Архив на указанный срок",
                    "Хранить всегда",
                    "Удалять сразу…",
                    "Отмена",
                ],
                NSAlertStyle::Warning,
                Some(&days),
            ) {
                0 => match days.stringValue().to_string().trim().parse::<u32>() {
                    Ok(d) if d >= 1 => return Some(DeletedPolicy::Archive { days: d }),
                    _ => self.info("Неверный срок", "Введите целое число дней, не меньше 1."),
                },
                1 => return Some(DeletedPolicy::Keep),
                2 => {
                    let sure = self.alert(
                        "Удалять сразу?",
                        "Если файл удалят в iCloud — случайно, по ошибке синхронизации или злонамеренно, — \
                         при следующем запуске он будет удалён и из копии. Восстановить его будет неоткуда.",
                        &["Отмена", "Да, удалять сразу"],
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

    fn choose_mirror(&self) -> Result<bool> {
        let Some(dir) = self.choose_folder(
            "Выберите папку для зеркала: на внешнем диске, флешке или сетевом диске. \
             В ней появится обычная копия iCloud Drive.",
        ) else {
            return Ok(false);
        };
        let cfg = AppConfig::load()?;
        let source = cfg.source_root()?;
        let typed = self
            .ivars()
            .settings
            .borrow()
            .as_ref()
            .and_then(|ui| ui.typed_backup_folder());
        let saved = cfg
            .backup
            .as_ref()
            .filter(|b| !b.location.contains(':'))
            .map(|b| PathBuf::from(&b.location));
        for b in [saved, typed].into_iter().flatten() {
            if overlaps(&dir, &b) {
                bail!(
                    "Бэкап и зеркало должны лежать в разных папках, не вложенных друг в друга. \
                     Папка бэкапа: {}.",
                    b.display()
                );
            }
        }
        if overlaps(&dir, &source) {
            bail!("Папка зеркала не может быть внутри защищаемой папки iCloud (или содержать её).");
        }
        match mirror::load_settings(&dir)? {
            Some(s) if s.source != source => {
                bail!(
                    "Эта папка уже используется как зеркало для {}.",
                    s.source.display()
                )
            }
            Some(_) => {}
            None => {
                let Some(policy) = self.ask_policy() else {
                    return Ok(false);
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
        let mut cfg = AppConfig::load()?;
        cfg.mirror = Some(dir);
        cfg.save()?;
        Ok(true)
    }

    fn start_mirror(&self) -> Result<()> {
        let cfg = AppConfig::load()?;
        let Some(dest) = cfg.mirror.clone() else {
            self.show_settings();
            return Ok(());
        };
        if mirror::load_settings(&dest)?.is_none() {
            // Settings missing (new disk, deleted file): ask again, never guess.
            let Some(policy) = self.ask_policy() else {
                return Ok(());
            };
            let source = AppConfig::load()?.source_root()?;
            mirror::save_settings(
                &dest,
                &MirrorSettings {
                    version: 1,
                    deleted: policy,
                    source,
                },
            )?;
        }
        let source = AppConfig::load()?.source_root()?;
        let mcfg = MirrorConfig {
            journal: journal_path("mirror", &dest.to_string_lossy(), &source)?,
            source,
            dest,
            policy: None,
            change_policy: false,
            parallel: 12,
            batch_files: 300,
            min_free: 5 * 1024 * 1024 * 1024,
            timeout: std::time::Duration::from_secs(900),
            dry_run: false,
            assume_fs: None,
        };
        self.start_job(Job::Mirror, move |rep, cancel| {
            let o = run_mirror(native_cloud()?, &mcfg, rep, cancel)?;
            Ok(format!(
                "скопировано {}, в архив {}, удалено {}{}{}",
                o.copied,
                o.archived,
                o.deleted,
                if o.problems.is_empty() {
                    String::new()
                } else {
                    format!(", пропущено {}", o.problems.len())
                },
                if o.stopped {
                    " (остановлено)"
                } else {
                    ""
                }
            ))
        });
        Ok(())
    }

    fn change_policy(&self) -> Result<()> {
        let cfg = AppConfig::load()?;
        let Some(dest) = cfg.mirror.clone() else {
            self.info(
                "Зеркало не настроено",
                "Сначала выберите папку для зеркала.",
            );
            return Ok(());
        };
        let Some(policy) = self.ask_policy() else {
            return Ok(());
        };
        let source = cfg.source_root()?;
        mirror::save_settings(
            &dest,
            &MirrorSettings {
                version: 1,
                deleted: policy,
                source,
            },
        )?;
        Ok(())
    }

    // ------------------------------------------------------------ restore

    fn open_restore(&self) -> Result<()> {
        let mtm = self.mtm();
        let cfg = AppConfig::load()?;
        let Some(bare) = cfg.backup.clone() else {
            self.info(
                "Бэкап не настроен",
                "Сначала подключите хранилище в настройках.",
            );
            self.show_settings();
            return Ok(());
        };
        let Some(password) = self.password_for(&bare) else {
            return Ok(());
        };
        let spec = load_secrets(&bare);
        let mut snaps: Vec<_> = spec
            .snapshots(&password)?
            .into_iter()
            .filter(|s| s.tags.contains(ibindle_core::engine::TAG))
            .collect();
        snaps.reverse();
        if snaps.is_empty() {
            self.info("Нет снапшотов", "В этом бэкапе ещё нет ни одного снапшота.");
            return Ok(());
        }
        let labels: Vec<String> = snaps.iter().map(snapshot_label).collect();
        let ids: Vec<String> = snaps.iter().map(|s| s.id.to_string()).collect();
        if let Some(old) = self.ivars().restore.borrow_mut().take() {
            old.ui.window.orderOut(None);
        }
        let ui = crate::restore::build(mtm, self.target(), &labels, ids);
        *self.ivars().restore.borrow_mut() = Some(RestoreState { ui, spec, password });
        self.load_restore_tree()?;
        if let Some(st) = self.ivars().restore.borrow().as_ref() {
            self.present(&st.ui.window);
        }
        Ok(())
    }

    /// (Re)loads the tree for the snapshot selected in the Restore window.
    fn load_restore_tree(&self) -> Result<()> {
        let (spec, password, id) = match self.ivars().restore.borrow().as_ref() {
            Some(st) => (
                st.spec.clone(),
                st.password.clone(),
                st.ui.selected_snapshot(),
            ),
            None => return Ok(()),
        };
        let Some(id) = id else { return Ok(()) };
        let entries = spec.list_snapshot(&password, &id)?;
        if let Some(st) = self.ivars().restore.borrow().as_ref() {
            st.ui.set_tree(Tree::build(&entries));
        }
        Ok(())
    }

    fn run_restore(&self) -> Result<()> {
        let (spec, password, id, items) = match self.ivars().restore.borrow().as_ref() {
            Some(st) => (
                st.spec.clone(),
                st.password.clone(),
                st.ui.selected_snapshot(),
                st.ui.selection(),
            ),
            None => return Ok(()),
        };
        let Some(snap_id) = id else { return Ok(()) };
        let Some(parent) =
            self.choose_folder("Куда восстановить? Внутри будет создана новая папка.")
        else {
            return Ok(());
        };
        if let Some(st) = self.ivars().restore.borrow().as_ref() {
            self.hide_window(&st.ui.window);
        }
        let stamp = timestamp().replace(':', "-");
        let dest = parent.join(format!("iBindle — восстановлено {stamp}"));
        let what = if items.is_empty() {
            "весь снапшот".to_string()
        } else {
            format!("{} элем.", items.len())
        };
        let shared = self.ivars().shared.clone();
        self.start_job(Job::Restore, move |rep, _cancel| {
            rep.progress(&ibindle_core::Progress::new(
                ibindle_core::Phase::Restoring,
                "Восстановление…",
            ));
            spec.restore_items(&password, &snap_id, &items, &dest, Some(rep.clone()))?;
            rep.line(&format!("Restored {what} to {}", dest.display()));
            shared.status.lock().unwrap().reveal = Some(dest.clone());
            Ok(format!("Восстановлено ({what}) в {}", dest.display()))
        });
        Ok(())
    }

    // ------------------------------------------------------------ worker

    fn start_job(
        &self,
        job: Job,
        work: impl FnOnce(Arc<dyn Reporter>, &Cancel) -> Result<String> + Send + 'static,
    ) {
        let shared = self.ivars().shared.clone();
        shared.cancel.reset();
        {
            let mut s = shared.status.lock().unwrap();
            if s.running.is_some() {
                return;
            }
            s.running = Some(job);
            s.progress = None;
            s.stop_requests = 0;
        }
        thread::spawn(move || {
            let rep: Arc<dyn Reporter> = Arc::new(AppReporter {
                shared: shared.clone(),
            });
            rep.line(&format!("=== {job:?} started"));
            let result = work(rep.clone(), &shared.cancel);
            let ok = result.is_ok();
            let summary = match result {
                Ok(s) => s,
                Err(e)
                    if e.downcast_ref::<ibindle_core::util::AlreadyRunning>()
                        .is_some() =>
                {
                    rep.line(&format!("{e:#}"));
                    "уже выполняется в другом месте (например, в Терминале)".to_string()
                }
                Err(e) => {
                    rep.line(&format!("error: {e:#}"));
                    let mut m = format!("ошибка: {e}");
                    if m.chars().count() > 90 {
                        m = m.chars().take(90).collect::<String>() + "…";
                    }
                    m
                }
            };
            rep.line(&format!("=== {job:?} finished: {summary}"));
            let mut s = shared.status.lock().unwrap();
            s.running = None;
            s.progress = None;
            s.stop_requests = 0;
            if job != Job::Restore {
                History::record(job, ok, &summary);
            }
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
                "О программе iBindle",
                sel!(orderFrontStandardAboutPanel:),
                "",
                false,
            ),
            sep,
            ("Настройки…", sel!(openSettings:), ",", true),
            sep,
            ("Скрыть iBindle", sel!(hide:), "h", false),
            sep,
            ("Выйти из iBindle", sel!(quit:), "q", true),
        ],
        delegate,
    ));
    main.addItem(&submenu(
        mtm,
        "Правка",
        &[
            ("Отменить", sel!(undo:), "z", false),
            sep,
            ("Вырезать", sel!(cut:), "x", false),
            ("Копировать", sel!(copy:), "c", false),
            ("Вставить", sel!(paste:), "v", false),
            ("Выбрать все", sel!(selectAll:), "a", false),
        ],
        delegate,
    ));
    let window = submenu(
        mtm,
        "Окно",
        &[
            ("Закрыть окно", sel!(performClose:), "w", false),
            ("Свернуть", sel!(performMiniaturize:), "m", false),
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

pub fn run() {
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
                a.setMessageText(ns_string!("iBindle уже запущен"));
                a.setInformativeText(ns_string!("Его значок ☁︎ находится в строке меню."));
            } else {
                a.setMessageText(ns_string!("Не удалось запустить iBindle"));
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
