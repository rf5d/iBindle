// SPDX-License-Identifier: GPL-3.0-or-later
//! The app's own settings (not a job's): language, opening at login, Dock icon,
//! keeping the Mac awake, notifications. Stored in the app's user defaults,
//! except "open at login", which macOS itself keeps (System Settings → General
//! → Login Items).

use crate::i18n::{Lang, saved_choice, t};
use crate::state::Level;
use anyhow::{Result, anyhow};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{MainThreadOnly, sel};
use objc2_app_kit::{
    NSApplicationActivationPolicy, NSBackingStoreType, NSButton, NSControlStateValueOff,
    NSControlStateValueOn, NSPopUpButton, NSTextAlignment, NSTextField, NSView, NSWindow,
    NSWindowStyleMask,
};
use objc2_foundation::{
    MainThreadMarker, NSBundle, NSInteger, NSPoint, NSRect, NSSize, NSString, NSUserDefaults,
};
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest,
    UNUserNotificationCenter,
};

const SHOW_IN_DOCK: &str = "ShowInDock";
const KEEP_AWAKE: &str = "KeepAwake";
const NOTIFY_ERRORS: &str = "NotifyErrors";
const NOTIFY_DONE: &str = "NotifyDone";

fn get(key: &str, default: bool) -> bool {
    let d = NSUserDefaults::standardUserDefaults();
    let k = NSString::from_str(key);
    if d.objectForKey(&k).is_none() {
        return default;
    }
    d.boolForKey(&k)
}

fn set(key: &str, value: bool) {
    NSUserDefaults::standardUserDefaults().setBool_forKey(value, &NSString::from_str(key));
}

pub fn show_in_dock() -> bool {
    get(SHOW_IN_DOCK, false)
}
pub fn keep_awake() -> bool {
    get(KEEP_AWAKE, true)
}
pub fn notify_errors() -> bool {
    get(NOTIFY_ERRORS, true)
}
pub fn notify_done() -> bool {
    get(NOTIFY_DONE, false)
}

/// How the app shows itself when the main window is closed.
pub fn idle_policy() -> NSApplicationActivationPolicy {
    if show_in_dock() {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    }
}

// ---------------------------------------------------------------- login item

fn login_service() -> Retained<SMAppService> {
    // SAFETY: plain class method, no arguments.
    unsafe { SMAppService::mainAppService() }
}

/// On, or waiting for the user's approval in System Settings.
pub fn opens_at_login() -> bool {
    // SAFETY: plain getter.
    let s = unsafe { login_service().status() };
    s == SMAppServiceStatus::Enabled || s == SMAppServiceStatus::RequiresApproval
}

/// Turns "open at login" on or off. Ok(true) means macOS wants the user to
/// approve it in System Settings first.
pub fn set_opens_at_login(on: bool) -> Result<bool> {
    let svc = login_service();
    // SAFETY: the SMAppService calls take no pointers; errors come back as NSError.
    unsafe {
        if on {
            svc.registerAndReturnError()
                .map_err(|e| anyhow!("{}", e.localizedDescription()))?;
            Ok(svc.status() == SMAppServiceStatus::RequiresApproval)
        } else {
            svc.unregisterAndReturnError()
                .map_err(|e| anyhow!("{}", e.localizedDescription()))?;
            Ok(false)
        }
    }
}

pub fn open_login_items_settings() {
    // SAFETY: plain class method, no arguments.
    unsafe { SMAppService::openSystemSettingsLoginItems() }
}

// ---------------------------------------------------------------- notifications

/// Notifications need a real app bundle: without one (e.g. `cargo run`) the
/// notification center throws.
fn notifications_available() -> bool {
    NSBundle::mainBundle().bundleIdentifier().is_some()
}

/// Asks macOS for permission to show notifications (once; macOS remembers).
pub fn request_notification_permission() {
    if !notifications_available() || !(notify_errors() || notify_done()) {
        return;
    }
    let center = UNUserNotificationCenter::currentNotificationCenter();
    let done = block2::RcBlock::new(|_granted: objc2::runtime::Bool, _err| {});
    center.requestAuthorizationWithOptions_completionHandler(
        UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
        &done,
    );
}

/// Shows a notification about a finished job, if the settings ask for it.
/// Safe to call from any thread.
pub fn job_finished(job_name: &str, level: Level, summary: &str) {
    let wanted = match level {
        Level::Ok => notify_done(),
        Level::Failed => notify_errors(),
        // The user stopped it and knows.
        Level::Stopped => false,
    };
    if !wanted || !notifications_available() {
        return;
    }
    let title = if level == Level::Ok {
        crate::tr!("Задание «{}» завершено", job_name)
    } else {
        crate::tr!("Ошибка в задании «{}»", job_name)
    };
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(&title));
    content.setBody(&NSString::from_str(summary));
    let id = NSString::from_str(&format!("job-{}", ibindle_core::util::timestamp()));
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
    UNUserNotificationCenter::currentNotificationCenter()
        .addNotificationRequest_withCompletionHandler(&request, None);
}

// ---------------------------------------------------------------- window

/// The settings window and its controls.
pub struct PrefsUi {
    pub window: Retained<NSWindow>,
    pub language: Retained<NSPopUpButton>,
    pub login: Retained<NSButton>,
    pub dock: Retained<NSButton>,
    pub awake: Retained<NSButton>,
    pub notify_errors: Retained<NSButton>,
    pub notify_done: Retained<NSButton>,
}

/// The language choices in the popup, in order (None = as in macOS).
pub const LANG_CHOICES: [Option<Lang>; 3] = [None, Some(Lang::En), Some(Lang::Ru)];

const W: f64 = 500.0;
const LABEL_W: f64 = 150.0;
const MARGIN: f64 = 20.0;
const ROW: f64 = 26.0;
const SECTION_GAP: f64 = 14.0;

fn state(on: bool) -> isize {
    if on {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    }
}

pub fn is_on(b: &NSButton) -> bool {
    b.state() == NSControlStateValueOn
}

fn checkbox(
    mtm: MainThreadMarker,
    title: &str,
    target: &AnyObject,
    action: Sel,
) -> Retained<NSButton> {
    // SAFETY: `action` is implemented by the target (the app delegate).
    unsafe {
        NSButton::checkboxWithTitle_target_action(
            &NSString::from_str(title),
            Some(target),
            Some(action),
            mtm,
        )
    }
}

fn section_label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    l.setAlignment(NSTextAlignment::Right);
    l
}

pub fn build(mtm: MainThreadMarker, target: &AnyObject) -> PrefsUi {
    let language = NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(220.0, ROW)),
        false,
    );
    for title in [t("Как в системе"), "English", "Русский"] {
        language.addItemWithTitle(&NSString::from_str(title));
    }
    let before = saved_choice();
    let index = LANG_CHOICES.iter().position(|c| *c == before).unwrap_or(0);
    language.selectItemAtIndex(index as NSInteger);
    // SAFETY: prefLanguage: is implemented by the target.
    unsafe {
        language.setTarget(Some(target));
        language.setAction(Some(sel!(prefLanguage:)));
    }

    let login = checkbox(
        mtm,
        t("Открывать iBindle при входе в систему"),
        target,
        sel!(prefLogin:),
    );
    let dock = checkbox(
        mtm,
        t("Показывать значок в Dock"),
        target,
        sel!(prefChanged:),
    );
    let awake = checkbox(
        mtm,
        t("Не давать Mac засыпать, пока идёт задание"),
        target,
        sel!(prefChanged:),
    );
    let notify_errors = checkbox(mtm, t("Об ошибках"), target, sel!(prefChanged:));
    let notify_done = checkbox(mtm, t("О завершении заданий"), target, sel!(prefChanged:));
    login.setState(state(opens_at_login()));
    dock.setState(state(show_in_dock()));
    awake.setState(state(keep_awake()));
    notify_errors.setState(state(self::notify_errors()));
    notify_done.setState(state(self::notify_done()));

    // Rows from the top: (section label, control).
    let rows: [(Option<&str>, &NSView, bool); 6] = [
        (Some(t("Язык интерфейса:")), &language, false),
        (Some(t("Общие:")), &login, true),
        (None, &dock, false),
        (None, &awake, false),
        (Some(t("Уведомления:")), &notify_errors, true),
        (None, &notify_done, false),
    ];
    let gaps = rows.iter().filter(|r| r.2).count() as f64;
    let h = MARGIN * 2.0 + ROW * rows.len() as f64 + SECTION_GAP * gaps;

    let content = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(W, h)),
    );
    let control_x = MARGIN + LABEL_W + 8.0;
    let mut top = h - MARGIN;
    for (section, control, gap_before) in rows {
        if gap_before {
            top -= SECTION_GAP;
        }
        let y = top - ROW;
        let size = control.fittingSize();
        let ch = size.height.min(ROW);
        control.setFrame(NSRect::new(
            NSPoint::new(control_x, y + (ROW - ch) / 2.0),
            NSSize::new(size.width.max(220.0).min(W - control_x - MARGIN), ch),
        ));
        content.addSubview(control);
        if let Some(text) = section {
            let l = section_label(mtm, text);
            let lh = l.fittingSize().height;
            l.setFrame(NSRect::new(
                NSPoint::new(MARGIN, y + (ROW - lh) / 2.0),
                NSSize::new(LABEL_W, lh),
            ));
            content.addSubview(&l);
        }
        top = y;
    }

    // SAFETY: standard initializer; the window is kept by the delegate.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(W, h)),
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: the delegate keeps the window; AppKit must not free it on close.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str(t("Настройки iBindle")));
    window.setContentView(Some(&content));
    window.center();

    PrefsUi {
        window,
        language,
        login,
        dock,
        awake,
        notify_errors,
        notify_done,
    }
}

impl PrefsUi {
    /// Saves the checkboxes that need nothing but saving.
    pub fn save_simple(&self) {
        set(SHOW_IN_DOCK, is_on(&self.dock));
        set(KEEP_AWAKE, is_on(&self.awake));
        set(NOTIFY_ERRORS, is_on(&self.notify_errors));
        set(NOTIFY_DONE, is_on(&self.notify_done));
    }

    /// Re-reads "open at login" (the user may change it in System Settings).
    pub fn sync(&self) {
        self.login.setState(state(opens_at_login()));
    }

    pub fn chosen_language(&self) -> Option<Lang> {
        LANG_CHOICES[(self.language.indexOfSelectedItem().max(0) as usize).min(2)]
    }
}
