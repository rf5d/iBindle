// SPDX-License-Identifier: GPL-3.0-or-later
//! The Settings window: what to protect, where backups go (folder, SFTP, S3,
//! WebDAV, REST) and the mirror folder with its deleted-files policy.
//!
//! Built in code with stack views; rows for other storage kinds are hidden
//! (hidden views in an NSStackView take no space).

use std::path::Path;

use anyhow::{Result, bail};
use ibindle_core::RepoSpec;
use ibindle_core::mirror;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{MainThreadOnly, Message, sel};
use objc2_app_kit::{
    NSBackingStoreType, NSButton, NSColor, NSFont, NSLayoutAttribute,
    NSLayoutConstraintOrientation, NSLineBreakMode, NSPopUpButton, NSSecureTextField, NSStackView,
    NSStackViewDistribution, NSTextField, NSUserInterfaceLayoutOrientation, NSView, NSWindow,
    NSWindowStyleMask,
};
use objc2_foundation::{MainThreadMarker, NSEdgeInsets, NSPoint, NSRect, NSSize, NSString};

use crate::state::{AppConfig, load_secrets};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Folder = 0,
    Sftp = 1,
    S3 = 2,
    Webdav = 3,
    Rest = 4,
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
    pub window: Retained<NSWindow>,
    source_label: Retained<NSTextField>,
    kind: Retained<NSPopUpButton>,
    rows: Vec<(Retained<NSView>, Retained<NSTextField>)>,
    backup_status: Retained<NSTextField>,
    connect_button: Retained<NSButton>,
    backup_note: Retained<NSTextField>,
    mirror_label: Retained<NSTextField>,
    policy_label: Retained<NSTextField>,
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
fn friendly_path(p: &Path) -> String {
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
    // --- what to protect
    let source_label = path_label(mtm);
    let source_row = stack(
        mtm,
        false,
        &[
            &source_label,
            &with_icon(
                button(mtm, "Выбрать папку…", target, sel!(settingsChooseSource:)),
                "folder",
            ),
            &with_icon(
                button(mtm, "Весь iCloud Drive", target, sel!(settingsResetSource:)),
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
    for t in KIND_TITLES {
        kind.addItemWithTitle(&NSString::from_str(t));
    }
    // SAFETY: the delegate implements settingsKindChanged:.
    unsafe {
        kind.setTarget(Some(target));
        kind.setAction(Some(sel!(settingsKindChanged:)));
    }
    let kind_row = stack(
        mtm,
        false,
        &[
            &fixed(label(mtm, "Где будем хранить бэкап"), LABEL_W),
            &kind,
        ],
        8.0,
    );

    let mut rows = vec![];
    let mut row_views: Vec<Retained<NSView>> = vec![];
    for f in FIELDS {
        let input: Retained<NSTextField> = if f.secure {
            Retained::into_super(NSSecureTextField::initWithFrame(
                NSSecureTextField::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(270.0, 24.0)),
            ))
        } else {
            NSTextField::initWithFrame(
                NSTextField::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(270.0, 24.0)),
            )
        };
        input.setPlaceholderString(Some(&NSString::from_str(f.placeholder)));
        fixed_width(&input, 270.0);
        let lbl = fixed(label(mtm, f.label), LABEL_W);
        let row: Retained<NSView> = if f.key == "@path" {
            // Enter in a typed path connects right away, like choosing with "Выбрать…".
            // SAFETY: the delegate implements settingsConnect:.
            unsafe {
                input.setTarget(Some(target));
                input.setAction(Some(sel!(settingsConnect:)));
            }
            let b = with_icon(
                button(mtm, "Выбрать…", target, sel!(settingsChooseBackupFolder:)),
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
        "Проверить и подключить…",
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
                button(mtm, "Выбрать папку…", target, sel!(settingsChooseMirror:)),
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
            &button(mtm, "Изменить…", target, sel!(settingsChangePolicy:)),
        ],
        8.0,
    );

    // "Done": blue, with a check mark, pinned to the right edge.
    let done = button(mtm, "Готово", target, sel!(settingsClose:));
    // The window's default button: macOS draws it blue and it answers Enter.
    done.setKeyEquivalent(&NSString::from_str("\r"));
    crate::restore::add_icon(&done, "checkmark.circle");
    let spacer = NSView::new(mtm);
    spacer.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Horizontal);
    let bottom = stack(
        mtm,
        false,
        &[
            &button(mtm, "Файл настроек…", target, sel!(openSettingsFile:)),
            &spacer,
            &done,
        ],
        8.0,
    );

    let mut all: Vec<Retained<NSView>> = vec![
        v(&heading(mtm, "Что бэкапим")),
        v(&source_row),
        v(&note(
            mtm,
            "Можно выбрать одну папку внутри iCloud Drive, если весь он не нужен.",
        )),
        v(&heading(
            mtm,
            "Настройки бэкапа (снапшоты, шифрование, история версий)",
        )),
        v(&kind_row),
    ];
    all.extend(row_views);
    all.push(v(&connect_row));
    all.push(v(&backup_note));
    all.push(v(&heading(
        mtm,
        "Зеркало (обычная копия файлов, видна в Finder)",
    )));
    all.push(v(&mirror_row));
    all.push(v(&policy_row));
    all.push(v(&bottom));
    let refs: Vec<&NSView> = all.iter().map(|v| &**v).collect();
    let content = stack(mtm, true, &refs, 10.0);
    content.setEdgeInsets(NSEdgeInsets {
        top: 20.0,
        left: 20.0,
        bottom: 20.0,
        right: 20.0,
    });
    content.setDistribution(NSStackViewDistribution::Fill);
    // The bottom row spans the full width so "Done" sits at the right edge.
    bottom
        .widthAnchor()
        .constraintEqualToAnchor_constant(&content.widthAnchor(), -40.0)
        .setActive(true);

    // SAFETY: we keep the window alive ourselves (released-when-closed is off).
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(600.0, 560.0)),
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: the window is owned by the delegate's ivars for the app's lifetime.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str("Настройки iBindle"));
    window.setContentView(Some(&content));

    SettingsUi {
        window,
        source_label,
        kind,
        rows,
        backup_status,
        connect_button,
        backup_note,
        mirror_label,
        policy_label,
    }
}

/// Width of the label column in the backup form.
const LABEL_W: f64 = 190.0;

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
            "Выберите папку (или впишите путь и нажмите Enter): приложение спросит пароль и \
             создаст новый бэкап или откроет уже существующий. Пароль хранится в Связке ключей этого Mac."
        } else {
            "Заполните поля и нажмите «Проверить и подключить»: приложение проверит доступ, \
             спросит пароль и создаст новый бэкап или откроет существующий. Пароли и ключи \
             хранятся в Связке ключей этого Mac."
        }));
        self.fit();
    }

    /// Grows or shrinks the window to fit what is shown.
    fn fit(&self) {
        if let Some(content) = self.window.contentView() {
            content.layoutSubtreeIfNeeded();
            let size = content.fittingSize();
            self.window
                .setContentSize(NSSize::new(size.width.max(700.0), size.height));
        }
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

    /// Fills every section from the saved configuration (when the window opens).
    pub fn fill(&self, cfg: &AppConfig) {
        self.fill_source(cfg);
        self.fill_backup(cfg);
        self.fill_mirror(cfg);
    }

    pub fn fill_source(&self, cfg: &AppConfig) {
        set_path(
            &self.source_label,
            cfg.source.as_deref(),
            "Весь iCloud Drive",
        );
        self.fit();
    }

    /// Replaces the backup form with the saved storage. Only call this when the
    /// window opens or right after "Connect": it discards unsaved typing.
    pub fn fill_backup(&self, cfg: &AppConfig) {
        let spec = cfg.backup.as_ref().map(load_secrets).unwrap_or_default();
        let kind = Kind::of(&spec);
        self.kind.selectItemAtIndex(kind as isize);
        for (f, (_, input)) in FIELDS.iter().zip(&self.rows) {
            let v = if f.kind != kind || cfg.backup.is_none() {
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
        self.set_status(if cfg.backup.is_some() {
            "Подключено."
        } else {
            "Не настроено."
        });
        self.apply_kind();
    }

    pub fn fill_mirror(&self, cfg: &AppConfig) {
        match &cfg.mirror {
            Some(dest) => {
                set_path(&self.mirror_label, Some(dest), "");
                let policy = match mirror::load_settings(dest) {
                    Ok(Some(s)) => format!("Удалённые в iCloud файлы: {}", policy_text(&s.deleted)),
                    Ok(None) => "Политика не выбрана (спросим при запуске)".into(),
                    Err(_) => "Папка недоступна (диск не подключён?)".into(),
                };
                self.policy_label
                    .setStringValue(&NSString::from_str(&policy));
            }
            None => {
                set_path(&self.mirror_label, None, "Не настроено");
                self.policy_label.setStringValue(&NSString::from_str(""));
            }
        }
        self.fit();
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

    /// True if the backup form holds something that was not connected (saved).
    pub fn backup_unsaved(&self, cfg: &AppConfig) -> bool {
        let form = self.form_spec();
        match &cfg.backup {
            Some(saved) => form != load_secrets(saved),
            None => {
                !(form.location.is_empty()
                    || form.location.starts_with("opendal:") && form.options.is_empty())
            }
        }
    }

    /// The local folder typed in the backup form, if that storage kind is selected.
    pub fn typed_backup_folder(&self) -> Option<std::path::PathBuf> {
        let spec = self.form_spec();
        (self.current_kind() == Kind::Folder && !spec.location.is_empty())
            .then(|| std::path::PathBuf::from(spec.location))
    }

    /// The storage location described by the form (with secrets).
    pub fn read_spec(&self) -> Result<RepoSpec> {
        let kind = self.current_kind();
        let mut spec = RepoSpec::default();
        for (f, (_, input)) in FIELDS.iter().zip(&self.rows) {
            if f.kind != kind {
                continue;
            }
            let v = input.stringValue().to_string().trim().to_string();
            match f.key {
                "@path" => spec.location = v,
                "@url" => spec.location = format!("rest:{v}"),
                k if !v.is_empty() => {
                    spec.options.insert(k.to_string(), v);
                }
                _ => {}
            }
        }
        match kind {
            Kind::Folder if spec.location.is_empty() => bail!("Выберите папку для бэкапа."),
            Kind::Rest if spec.location == "rest:" => bail!("Укажите адрес REST-сервера."),
            Kind::Sftp => spec.location = "opendal:sftp".into(),
            Kind::S3 => spec.location = "opendal:s3".into(),
            Kind::Webdav => spec.location = "opendal:webdav".into(),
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
                    .map_or(*r, |f| f.label);
                bail!("Заполните поле «{name}».");
            }
        }
        Ok(spec)
    }
}

pub fn policy_text(p: &ibindle_core::DeletedPolicy) -> String {
    match p {
        ibindle_core::DeletedPolicy::Archive { days } => format!("в архив на {days} дн."),
        ibindle_core::DeletedPolicy::Keep => "в архив навсегда".into(),
        ibindle_core::DeletedPolicy::Delete => "удаляются сразу".into(),
    }
}
