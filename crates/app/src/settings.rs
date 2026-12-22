// SPDX-License-Identifier: GPL-3.0-or-later
//! The "Настройки" tab of a job: its name, what to protect, and either where
//! snapshots go (folder, SFTP, S3, WebDAV, REST) or the mirror folder with its
//! deleted-files policy.
//!
//! Built in code with stack views; rows for other storage kinds are hidden
//! (hidden views in an NSStackView take no space).

use crate::i18n::t;
use crate::schedule::{DAILY_STEP_MIN, HOUR_CHOICES, Schedule, hhmm};
use std::path::Path;

use anyhow::{Result, bail};
use ibindle_core::mirror;
use ibindle_core::{RepoSpec, Retention};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{MainThreadOnly, Message, sel};
use objc2_app_kit::{
    NSButton, NSColor, NSFont, NSLayoutAttribute, NSLayoutConstraintOrientation, NSLineBreakMode,
    NSPopUpButton, NSSecureTextField, NSStackView, NSTextField, NSUserInterfaceLayoutOrientation,
    NSView,
};
use objc2_foundation::{MainThreadMarker, NSEdgeInsets, NSPoint, NSRect, NSSize, NSString};

use crate::state::{JobCfg, JobKind, load_secrets};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Folder = 0,
    Sftp = 1,
    S3 = 2,
    Webdav = 3,
    Rest = 4,
}

/// Choices for "keep snapshots": title, rule.
const RETENTIONS: [(&str, Option<Retention>); 4] = [
    ("все", None),
    ("за месяц: по одному в день", keep(30, 0, 0, 0)),
    ("за год: 30 дней, 8 недель, 12 месяцев", keep(30, 8, 12, 0)),
    ("за 5 лет: 30 дней, 12 месяцев, 5 лет", keep(30, 0, 12, 5)),
];

const fn keep(daily: u16, weekly: u16, monthly: u16, yearly: u16) -> Option<Retention> {
    Some(Retention {
        daily,
        weekly,
        monthly,
        yearly,
    })
}

const KIND_TITLES: [&str; 5] = [
    "Папка или диск (в т.ч. сетевой)",
    "SFTP (NAS, свой сервер)",
    "S3 и совместимые (B2, R2, Wasabi, Yandex, MinIO)",
    "WebDAV (Яндекс Диск, Nextcloud, NAS)",
    "REST-сервер restic",
];

impl Kind {
    fn from_index(i: isize) -> Kind {
        match i {
            1 => Kind::Sftp,
            2 => Kind::S3,
            3 => Kind::Webdav,
            4 => Kind::Rest,
            _ => Kind::Folder,
        }
    }

    fn of(spec: &RepoSpec) -> Kind {
        match spec.location.as_str() {
            "opendal:sftp" => Kind::Sftp,
            "opendal:s3" => Kind::S3,
            "opendal:webdav" => Kind::Webdav,
            l if l.starts_with("rest:") => Kind::Rest,
            _ => Kind::Folder,
        }
    }
}

struct FieldDef {
    kind: Kind,
    /// Backend option name; "@path" / "@url" are the location itself.
    key: &'static str,
    label: &'static str,
    placeholder: &'static str,
    secure: bool,
}

const FIELDS: &[FieldDef] = &[
    FieldDef {
        kind: Kind::Folder,
        key: "@path",
        label: "Папка",
        placeholder: "/Volumes/Диск/iBindle",
        secure: false,
    },
    FieldDef {
        kind: Kind::Sftp,
        key: "endpoint",
        label: "Сервер",
        placeholder: "nas.local:22",
        secure: false,
    },
    FieldDef {
        kind: Kind::Sftp,
        key: "user",
        label: "Пользователь",
        placeholder: "",
        secure: false,
    },
    FieldDef {
        kind: Kind::Sftp,
        key: "key",
        label: "SSH-ключ",
        placeholder: "~/.ssh/id_ed25519",
        secure: false,
    },
    FieldDef {
        kind: Kind::Sftp,
        key: "root",
        label: "Папка на сервере",
        placeholder: "/volume1/backup/icloud",
        secure: false,
    },
    FieldDef {
        kind: Kind::S3,
        key: "endpoint",
        label: "Адрес (endpoint)",
        placeholder: "https://s3.eu-central-003.backblazeb2.com",
        secure: false,
    },
    FieldDef {
        kind: Kind::S3,
        key: "bucket",
        label: "Bucket",
        placeholder: "",
        secure: false,
    },
    FieldDef {
        kind: Kind::S3,
        key: "region",
        label: "Регион",
        placeholder: "eu-central-003",
        secure: false,
    },
    FieldDef {
        kind: Kind::S3,
        key: "access_key_id",
        label: "Access key",
        placeholder: "",
        secure: false,
    },
    FieldDef {
        kind: Kind::S3,
        key: "secret_access_key",
        label: "Secret key",
        placeholder: "",
        secure: true,
    },
    FieldDef {
        kind: Kind::S3,
        key: "root",
        label: "Папка в bucket",
        placeholder: "/icloud",
        secure: false,
    },
    FieldDef {
        kind: Kind::Webdav,
        key: "endpoint",
        label: "Адрес",
        placeholder: "https://webdav.yandex.ru",
        secure: false,
    },
    FieldDef {
        kind: Kind::Webdav,
        key: "username",
        label: "Пользователь",
        placeholder: "",
        secure: false,
    },
    FieldDef {
        kind: Kind::Webdav,
        key: "password",
        label: "Пароль",
        placeholder: "пароль приложения",
        secure: true,
    },
    FieldDef {
        kind: Kind::Webdav,
        key: "root",
        label: "Папка",
        placeholder: "/Backups/icloud",
        secure: false,
    },
    FieldDef {
        kind: Kind::Rest,
        key: "@url",
        label: "Адрес",
        placeholder: "https://user:pass@host:8000/",
        secure: false,
    },
];

pub struct SettingsUi {
    pub view: Retained<NSView>,
    name: Retained<NSTextField>,
    kind_label: Retained<NSTextField>,
    /// Views shown only for snapshot jobs / only for mirror jobs.
    snapshot_views: Vec<Retained<NSView>>,
    mirror_views: Vec<Retained<NSView>>,
    source_label: Retained<NSTextField>,
    kind: Retained<NSPopUpButton>,
    rows: Vec<(Retained<NSView>, Retained<NSTextField>)>,
    backup_status: Retained<NSTextField>,
    connect_button: Retained<NSButton>,
    backup_note: Retained<NSTextField>,
    mirror_label: Retained<NSTextField>,
    policy_label: Retained<NSTextField>,
    save: Retained<NSButton>,
    saved_note: Retained<NSTextField>,
    /// "Только вручную" / "Каждый день в" / "Каждые", and the time or interval.
    schedule_kind: Retained<NSPopUpButton>,
    schedule_value: Retained<NSPopUpButton>,
    retention: Retained<NSPopUpButton>,
    /// The job name as last put into the name field.
    loaded_name: std::cell::RefCell<String>,
}

fn label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    NSTextField::labelWithString(&NSString::from_str(text), mtm)
}

/// A one-line label for a path: at most 330 pt wide, long paths are shortened
/// in the middle ("…"), the full path is in the tooltip.
fn path_label(mtm: MainThreadMarker) -> Retained<NSTextField> {
    let l = label(mtm, "");
    l.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
    l.setContentCompressionResistancePriority_forOrientation(
        250.0,
        NSLayoutConstraintOrientation::Horizontal,
    );
    l.widthAnchor()
        .constraintLessThanOrEqualToConstant(330.0)
        .setActive(true);
    l
}

/// "iCloud Drive › Папка" for iCloud paths, "~/…" for the home folder.
pub fn friendly_path(p: &Path) -> String {
    if let Ok(root) = ibindle_core::util::default_icloud_root()
        && let Ok(rel) = p.strip_prefix(&root)
    {
        let rel = rel.to_string_lossy();
        return if rel.is_empty() {
            "iCloud Drive".into()
        } else {
            format!("iCloud Drive › {}", rel.replace('/', " › "))
        };
    }
    if let Ok(home) = ibindle_core::util::home()
        && let Ok(rel) = p.strip_prefix(&home)
    {
        return format!("~/{}", rel.to_string_lossy());
    }
    p.to_string_lossy().into_owned()
}

fn set_path(l: &NSTextField, p: Option<&Path>, empty: &str) {
    let (text, tip) = match p {
        Some(p) => (
            friendly_path(p),
            Some(NSString::from_str(&p.to_string_lossy())),
        ),
        None => (empty.to_string(), None),
    };
    l.setStringValue(&NSString::from_str(&text));
    l.setToolTip(tip.as_deref());
}

fn note(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let l = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    l.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    l.setPreferredMaxLayoutWidth(520.0);
    l
}

fn heading(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let l = label(mtm, text);
    l.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
    l
}

fn button(
    mtm: MainThreadMarker,
    title: &str,
    target: &AnyObject,
    action: Sel,
) -> Retained<NSButton> {
    // SAFETY: `action` is implemented by `target` (the app delegate).
    unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(title),
            Some(target),
            Some(action),
            mtm,
        )
    }
}

fn stack(
    mtm: MainThreadMarker,
    vertical: bool,
    views: &[&NSView],
    spacing: f64,
) -> Retained<NSStackView> {
    let s = NSStackView::new(mtm);
    s.setOrientation(if vertical {
        NSUserInterfaceLayoutOrientation::Vertical
    } else {
        NSUserInterfaceLayoutOrientation::Horizontal
    });
    s.setSpacing(spacing);
    if vertical {
        s.setAlignment(NSLayoutAttribute::Leading);
    }
    for v in views {
        s.addArrangedSubview(v);
    }
    s
}

fn fixed_width(v: &NSView, w: f64) {
    v.widthAnchor().constraintEqualToConstant(w).setActive(true);
}

pub fn build(mtm: MainThreadMarker, target: &AnyObject) -> SettingsUi {
    // --- name and type
    let name = NSTextField::initWithFrame(
        NSTextField::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(260.0, 24.0)),
    );
    fixed_width(&name, 260.0);
    name.setPlaceholderString(Some(&NSString::from_str(t("Например: Документы → NAS"))));
    // Enter (or leaving the field) saves the name.
    // SAFETY: the delegate implements settingsRename:.
    unsafe {
        name.setTarget(Some(target));
        name.setAction(Some(sel!(settingsRename:)));
    }
    let name_row = stack(
        mtm,
        false,
        &[&fixed(label(mtm, t("Название")), LABEL_W), &name],
        8.0,
    );
    let kind_label = label(mtm, "");
    let kind_title_row = stack(
        mtm,
        false,
        &[&fixed(label(mtm, t("Тип")), LABEL_W), &kind_label],
        8.0,
    );

    // --- what to protect
    let source_label = path_label(mtm);
    let source_row = stack(
        mtm,
        false,
        &[
            &source_label,
            &with_icon(
                button(
                    mtm,
                    t("Выбрать папку…"),
                    target,
                    sel!(settingsChooseSource:),
                ),
                "folder",
            ),
            &with_icon(
                button(
                    mtm,
                    t("Весь iCloud Drive"),
                    target,
                    sel!(settingsResetSource:),
                ),
                "icloud",
            ),
        ],
        8.0,
    );

    // --- backup destination
    let kind = NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(380.0, 26.0)),
        false,
    );
    for title in KIND_TITLES {
        kind.addItemWithTitle(&NSString::from_str(crate::i18n::t(title)));
    }
    // SAFETY: the delegate implements settingsKindChanged:.
    unsafe {
        kind.setTarget(Some(target));
        kind.setAction(Some(sel!(settingsKindChanged:)));
    }
    let kind_row = stack(
        mtm,
        false,
        &[&fixed(label(mtm, t("Тип хранилища")), LABEL_W), &kind],
        8.0,
    );

    let mut rows = vec![];
    let mut row_views: Vec<Retained<NSView>> = vec![];
    for f in FIELDS {
        let input: Retained<NSTextField> = if f.secure {
            Retained::into_super(NSSecureTextField::initWithFrame(
                NSSecureTextField::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(260.0, 24.0)),
            ))
        } else {
            NSTextField::initWithFrame(
                NSTextField::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(260.0, 24.0)),
            )
        };
        input.setPlaceholderString(Some(&NSString::from_str(crate::i18n::t(f.placeholder))));
        fixed_width(&input, 260.0);
        let lbl = fixed(label(mtm, crate::i18n::t(f.label)), LABEL_W);
        let row: Retained<NSView> = if f.key == "@path" {
            // Enter in a typed path connects right away, like choosing with "Выбрать…".
            // SAFETY: the delegate implements settingsConnect:.
            unsafe {
                input.setTarget(Some(target));
                input.setAction(Some(sel!(settingsConnect:)));
            }
            let b = with_icon(
                button(
                    mtm,
                    t("Выбрать…"),
                    target,
                    sel!(settingsChooseBackupFolder:),
                ),
                "folder",
            );
            Retained::into_super(stack(mtm, false, &[&lbl, &input, &b], 8.0))
        } else {
            Retained::into_super(stack(mtm, false, &[&lbl, &input], 8.0))
        };
        row_views.push(row.clone());
        rows.push((row, input));
    }
    let backup_status = note(mtm, "");
    let connect_button = button(
        mtm,
        t("Проверить и подключить…"),
        target,
        sel!(settingsConnect:),
    );
    let connect_row = stack(mtm, false, &[&connect_button, &backup_status], 8.0);
    let backup_note = note(mtm, "");

    // --- mirror
    let mirror_label = path_label(mtm);
    let policy_label = label(mtm, "");
    let mirror_row = stack(
        mtm,
        false,
        &[
            &mirror_label,
            &with_icon(
                button(
                    mtm,
                    t("Выбрать папку…"),
                    target,
                    sel!(settingsChooseMirror:),
                ),
                "folder",
            ),
        ],
        8.0,
    );
    let policy_row = stack(
        mtm,
        false,
        &[
            &policy_label,
            &button(mtm, t("Изменить…"), target, sel!(settingsChangePolicy:)),
        ],
        8.0,
    );

    // --- schedule (saved right away, like the folder choices)
    let popup = |w: f64, action: Sel| {
        let p = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, 26.0)),
            false,
        );
        // SAFETY: the delegate implements the action.
        unsafe {
            p.setTarget(Some(target));
            p.setAction(Some(action));
        }
        p
    };
    let schedule_kind = popup(180.0, sel!(settingsScheduleKind:));
    for title in [t("Только вручную"), t("Каждый день в"), t("Каждые")]
    {
        schedule_kind.addItemWithTitle(&NSString::from_str(title));
    }
    let schedule_value = popup(110.0, sel!(settingsSchedule:));
    let schedule_row = stack(mtm, false, &[&schedule_kind, &schedule_value], 8.0);
    let retention = popup(300.0, sel!(settingsRetention:));
    for (title, _) in RETENTIONS {
        retention.addItemWithTitle(&NSString::from_str(crate::i18n::t(title)));
    }
    let retention_row = stack(
        mtm,
        false,
        &[&label(mtm, t("Хранить снапшоты:")), &retention],
        8.0,
    );
    let schedule_note = note(
        mtm,
        t(
            "Расписание работает, пока iBindle запущен: включите «Открывать iBindle при входе в систему» в настройках приложения (⌘,). Если Mac спал или был выключен, пропущенный запуск начнётся, как только это станет возможным.",
        ),
    );

    // "Save": the default (blue) button, Enter presses it. Disabled while
    // nothing needs saving; folder choices are saved right away.
    let save = button(mtm, t("Сохранить"), target, sel!(settingsSave:));
    crate::restore::add_icon(&save, "checkmark");
    save.setKeyEquivalent(&NSString::from_str("\r"));
    let saved_note = label(mtm, "");
    saved_note.setTextColor(Some(&NSColor::secondaryLabelColor()));
    saved_note.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    let bottom = stack(
        mtm,
        false,
        &[
            &save,
            &saved_note,
            &button(mtm, t("Файл настроек…"), target, sel!(openSettingsFile:)),
        ],
        12.0,
    );

    let snapshot_head = v(&heading(mtm, t("Где будем хранить бэкап")));
    let mut snapshot_views: Vec<Retained<NSView>> = vec![snapshot_head, v(&kind_row)];
    snapshot_views.extend(row_views);
    snapshot_views.push(v(&connect_row));
    snapshot_views.push(v(&backup_note));
    snapshot_views.push(v(&retention_row));
    let mirror_views: Vec<Retained<NSView>> = vec![
        v(&heading(mtm, t("Куда будем копировать"))),
        v(&mirror_row),
        v(&policy_row),
    ];

    let mut all: Vec<Retained<NSView>> = vec![
        v(&name_row),
        v(&kind_title_row),
        v(&heading(mtm, t("Что бэкапим"))),
        v(&source_row),
        v(&note(
            mtm,
            t("Можно выбрать одну папку внутри iCloud Drive, если весь он не нужен."),
        )),
    ];
    all.extend(snapshot_views.iter().cloned());
    all.extend(mirror_views.iter().cloned());
    all.push(v(&heading(mtm, t("Когда запускать"))));
    all.push(v(&schedule_row));
    all.push(v(&schedule_note));
    all.push(v(&bottom));
    let refs: Vec<&NSView> = all.iter().map(|v| &**v).collect();
    let content = stack(mtm, true, &refs, 10.0);
    content.setEdgeInsets(NSEdgeInsets {
        top: 20.0,
        left: 20.0,
        bottom: 20.0,
        right: 20.0,
    });

    SettingsUi {
        view: Retained::into_super(content),
        name,
        kind_label,
        snapshot_views,
        mirror_views,
        source_label,
        kind,
        rows,
        backup_status,
        connect_button,
        backup_note,
        mirror_label,
        policy_label,
        save,
        saved_note,
        schedule_kind,
        schedule_value,
        retention,
        loaded_name: Default::default(),
    }
}

/// Width of the label column in the backup form.
const LABEL_W: f64 = 150.0;

fn with_icon(b: Retained<NSButton>, symbol: &str) -> Retained<NSButton> {
    crate::restore::add_icon(&b, symbol);
    b
}

fn v(x: &NSView) -> Retained<NSView> {
    x.retain()
}

fn fixed(l: Retained<NSTextField>, w: f64) -> Retained<NSTextField> {
    fixed_width(&l, w);
    l
}

impl SettingsUi {
    fn current_kind(&self) -> Kind {
        Kind::from_index(self.kind.indexOfSelectedItem())
    }

    pub fn apply_kind(&self) {
        let k = self.current_kind();
        for (f, (row, _)) in FIELDS.iter().zip(&self.rows) {
            row.setHidden(f.kind != k);
        }
        // A local folder connects as soon as it is chosen; remote storage is
        // filled in first and then checked with the button.
        self.connect_button.setHidden(k == Kind::Folder);
        self.backup_note.setStringValue(&NSString::from_str(if k == Kind::Folder {
            t("Выберите папку (или впишите путь и нажмите Enter): приложение спросит пароль и \
             создаст новый бэкап или откроет уже существующий. Пароль хранится в Связке ключей этого Mac.")
        } else {
            t("Заполните поля и нажмите «Проверить и подключить»: приложение проверит доступ, \
             спросит пароль и создаст новый бэкап или откроет существующий. Пароли и ключи \
             хранятся в Связке ключей этого Mac.")
        }));
    }

    pub fn set_backup_folder(&self, p: &Path) {
        for (f, (_, input)) in FIELDS.iter().zip(&self.rows) {
            if f.key == "@path" {
                input.setStringValue(&NSString::from_str(&p.to_string_lossy()));
            }
        }
    }

    pub fn set_status(&self, text: &str) {
        self.backup_status.setStringValue(&NSString::from_str(text));
    }

    /// Fills every section from the job (when it is selected).
    pub fn fill(&self, job: &JobCfg) {
        self.name.setStringValue(&NSString::from_str(&job.name));
        *self.loaded_name.borrow_mut() = job.name.clone();
        self.kind_label
            .setStringValue(&NSString::from_str(job.kind_text()));
        for v in &self.snapshot_views {
            v.setHidden(job.kind != JobKind::Snapshots);
        }
        for v in &self.mirror_views {
            v.setHidden(job.kind != JobKind::Mirror);
        }
        self.fill_source(job);
        self.fill_schedule(&job.schedule);
        self.fill_retention(job.retention);
        if job.kind == JobKind::Snapshots {
            self.fill_backup(job);
        } else {
            self.fill_mirror(job);
        }
    }

    /// Shows the saved rule (nothing selected if it was edited by hand).
    pub fn fill_retention(&self, r: Option<Retention>) {
        let i = RETENTIONS.iter().position(|(_, x)| *x == r);
        self.retention
            .selectItemAtIndex(i.map_or(-1, |i| i as isize));
    }

    pub fn read_retention(&self) -> Option<Retention> {
        let i = usize::try_from(self.retention.indexOfSelectedItem()).unwrap_or(0);
        RETENTIONS.get(i).and_then(|(_, r)| *r)
    }

    /// Shows the saved schedule.
    pub fn fill_schedule(&self, s: &Schedule) {
        let (kind, value) = match *s {
            Schedule::Manual => (0, 0),
            Schedule::Daily { minutes } => (1, (minutes / DAILY_STEP_MIN) as isize),
            Schedule::Hours { hours } => (
                2,
                HOUR_CHOICES.iter().position(|h| *h == hours).unwrap_or(0) as isize,
            ),
        };
        self.schedule_kind.selectItemAtIndex(kind);
        self.schedule_values_for(kind);
        self.schedule_value.selectItemAtIndex(value);
    }

    /// Puts the choices for the selected kind into the second popup.
    pub fn schedule_values_for(&self, kind: isize) {
        self.schedule_value.removeAllItems();
        match kind {
            1 => {
                for m in (0..24 * 60).step_by(DAILY_STEP_MIN as usize) {
                    self.schedule_value
                        .addItemWithTitle(&NSString::from_str(&hhmm(m as u16)));
                }
            }
            2 => {
                for h in HOUR_CHOICES {
                    self.schedule_value
                        .addItemWithTitle(&NSString::from_str(&crate::tr!("{} ч", h)));
                }
            }
            _ => {}
        }
        self.schedule_value.setHidden(kind == 0);
    }

    /// The kind popup changed: offer its values (03:00 / 6 h by default).
    pub fn schedule_kind_changed(&self) {
        let kind = self.schedule_kind.indexOfSelectedItem();
        self.schedule_values_for(kind);
        let default = match kind {
            1 => (3 * 60 / DAILY_STEP_MIN) as isize,
            2 => HOUR_CHOICES.iter().position(|h| *h == 6).unwrap_or(0) as isize,
            _ => 0,
        };
        self.schedule_value.selectItemAtIndex(default);
    }

    /// The schedule chosen in the popups.
    pub fn read_schedule(&self) -> Schedule {
        let value = self.schedule_value.indexOfSelectedItem().max(0) as usize;
        match self.schedule_kind.indexOfSelectedItem() {
            1 => Schedule::Daily {
                minutes: (value as u16 * DAILY_STEP_MIN).min(24 * 60 - DAILY_STEP_MIN),
            },
            2 => Schedule::Hours {
                hours: HOUR_CHOICES[value.min(HOUR_CHOICES.len() - 1)],
            },
            _ => Schedule::Manual,
        }
    }

    /// Shows a name changed elsewhere (the job list, the pencil on the
    /// Overview tab), unless the user has typed another one here.
    pub fn sync_name(&self, name: &str) {
        let loaded = self.loaded_name.borrow().clone();
        if name != loaded && self.typed_name() == loaded {
            self.name.setStringValue(&NSString::from_str(name));
            *self.loaded_name.borrow_mut() = name.to_string();
        }
    }

    pub fn mark_name_saved(&self, name: &str) {
        *self.loaded_name.borrow_mut() = name.to_string();
    }

    /// Enables "Save" when something typed is not saved yet.
    pub fn set_dirty(&self, dirty: bool) {
        self.save.setEnabled(dirty);
        self.saved_note
            .setStringValue(&NSString::from_str(if dirty {
                t("Есть несохранённые изменения")
            } else {
                t("Все изменения сохранены")
            }));
    }

    /// True if the name field or the storage form differ from the saved job.
    pub fn is_dirty(&self, job: &JobCfg) -> bool {
        let name = self.typed_name();
        (!name.is_empty() && name != job.name) || self.backup_unsaved(job)
    }

    pub fn typed_name(&self) -> String {
        self.name.stringValue().to_string().trim().to_string()
    }

    pub fn fill_source(&self, job: &JobCfg) {
        set_path(
            &self.source_label,
            job.source.as_deref(),
            t("Весь iCloud Drive"),
        );
    }

    /// Replaces the storage form with the saved storage. Only call this when
    /// the job is selected or right after "Connect": it discards unsaved typing.
    pub fn fill_backup(&self, job: &JobCfg) {
        let spec = job.repo.as_ref().map(load_secrets).unwrap_or_default();
        let kind = Kind::of(&spec);
        self.kind.selectItemAtIndex(kind as isize);
        for (f, (_, input)) in FIELDS.iter().zip(&self.rows) {
            let v = if f.kind != kind || job.repo.is_none() {
                String::new()
            } else {
                match f.key {
                    "@path" => spec.location.clone(),
                    "@url" => spec.location.trim_start_matches("rest:").to_string(),
                    k => spec.options.get(k).cloned().unwrap_or_default(),
                }
            };
            input.setStringValue(&NSString::from_str(&v));
        }
        self.set_status(if job.repo.is_some() {
            t("Подключено.")
        } else {
            t("Не настроено.")
        });
        self.apply_kind();
        // apply_kind shows the rows of the selected storage kind: hide them
        // again if this is not a snapshot job.
        if job.kind != JobKind::Snapshots {
            for v in &self.snapshot_views {
                v.setHidden(true);
            }
        }
    }

    pub fn fill_mirror(&self, job: &JobCfg) {
        match &job.mirror {
            Some(dest) => {
                set_path(&self.mirror_label, Some(dest), "");
                let policy = match mirror::load_settings(dest) {
                    Ok(Some(s)) => tr!("Удалённые в iCloud файлы: {}", policy_text(&s.deleted)),
                    // The settings are kept on the disk itself: without it, "not
                    // chosen" would be wrong.
                    Ok(None) if dest.is_dir() => {
                        t("Политика не выбрана (спросим при запуске)").into()
                    }
                    _ => t("Папка недоступна (диск не подключён?)").into(),
                };
                self.policy_label
                    .setStringValue(&NSString::from_str(&policy));
            }
            None => {
                set_path(&self.mirror_label, None, t("Не настроено"));
                self.policy_label.setStringValue(&NSString::from_str(""));
            }
        }
    }

    /// The form as typed, without validation.
    fn form_spec(&self) -> RepoSpec {
        let kind = self.current_kind();
        let mut spec = RepoSpec::default();
        for (f, (_, input)) in FIELDS.iter().zip(&self.rows) {
            if f.kind != kind {
                continue;
            }
            let v = input.stringValue().to_string().trim().to_string();
            match f.key {
                "@path" => spec.location = v,
                "@url" if !v.is_empty() => spec.location = format!("rest:{v}"),
                k if !v.is_empty() => {
                    spec.options.insert(k.to_string(), v);
                }
                _ => {}
            }
        }
        match kind {
            Kind::Sftp => spec.location = "opendal:sftp".into(),
            Kind::S3 => spec.location = "opendal:s3".into(),
            Kind::Webdav => spec.location = "opendal:webdav".into(),
            _ => {}
        }
        spec
    }

    /// True if the storage form holds something that was not connected (saved).
    pub fn backup_unsaved(&self, job: &JobCfg) -> bool {
        if job.kind != JobKind::Snapshots {
            return false;
        }
        let form = self.form_spec();
        match &job.repo {
            Some(saved) => form != load_secrets(saved),
            None => {
                !(form.location.is_empty()
                    || form.location.starts_with("opendal:") && form.options.is_empty())
            }
        }
    }

    /// The storage location described by the form (with secrets).
    pub fn read_spec(&self) -> Result<RepoSpec> {
        let kind = self.current_kind();
        let spec = self.form_spec();
        match kind {
            Kind::Folder if spec.location.is_empty() => {
                bail!("{}", tr!("Выберите папку для бэкапа."))
            }
            Kind::Folder if spec.local_path().is_none() => {
                bail!(
                    "{}",
                    tr!("Укажите полный путь к папке: он начинается с «/».")
                )
            }
            Kind::Rest if spec.location.is_empty() => {
                bail!("{}", tr!("Укажите адрес REST-сервера."))
            }
            _ => {}
        }
        let required: &[&str] = match kind {
            Kind::Sftp => &["endpoint", "user", "root"],
            Kind::S3 => &["bucket", "access_key_id", "secret_access_key"],
            Kind::Webdav => &["endpoint", "root"],
            _ => &[],
        };
        for r in required {
            if !spec.options.contains_key(*r) {
                let name = FIELDS
                    .iter()
                    .find(|f| f.kind == kind && f.key == *r)
                    .map_or(*r, |f| crate::i18n::t(f.label));
                bail!("{}", tr!("Заполните поле «{}».", name));
            }
        }
        Ok(spec)
    }
}

pub fn policy_text(p: &ibindle_core::DeletedPolicy) -> String {
    match p {
        ibindle_core::DeletedPolicy::Archive { days } => tr!("в архив на {} дн.", days),
        ibindle_core::DeletedPolicy::Keep => t("в архив навсегда").into(),
        ibindle_core::DeletedPolicy::Delete => t("удаляются сразу").into(),
    }
}
