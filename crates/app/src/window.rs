// SPDX-License-Identifier: GPL-3.0-or-later
//! The main window: a sidebar with the jobs on the left (icon, name, status
//! and a start/stop button per row), the selected job on the right with three
//! tabs: «Обзор» (status, run/stop), «Настройки» and «Восстановление».

use crate::i18n::t;
use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{AllocAnyThread, DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSBackingStoreType, NSBezelStyle, NSBorderType, NSButton, NSColor,
    NSControlTextEditingDelegate, NSFont, NSImage, NSImageView, NSLayoutAttribute,
    NSLayoutConstraintOrientation, NSLineBreakMode, NSProgressIndicator, NSProgressIndicatorStyle,
    NSScrollView, NSStackView, NSTabView, NSTabViewItem, NSTableCellView, NSTableColumn,
    NSTableColumnResizingOptions, NSTableView, NSTableViewColumnAutoresizingStyle,
    NSTableViewDataSource, NSTableViewDelegate, NSTableViewStyle, NSTextField,
    NSUserInterfaceLayoutOrientation, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{
    MainThreadMarker, NSEdgeInsets, NSIndexSet, NSInteger, NSObject, NSObjectProtocol, NSPoint,
    NSRect, NSSize, NSString,
};

use crate::restore::{RestoreUi, add_icon};
use crate::settings::SettingsUi;

/// Width of the job sidebar.
const SIDEBAR_W: f64 = 280.0;
/// Width of the status text in a list row (sidebar minus icon, button, gaps).
const STATUS_W: f64 = 190.0;
/// Outer margin of the window content.
const MARGIN: f64 = 16.0;
const WINDOW_W: f64 = 980.0;
const WINDOW_H: f64 = 600.0;

/// What the row's button does.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum RowState {
    /// Not set up yet: no button.
    #[default]
    Unconfigured,
    /// Can be started.
    Idle,
    /// Waiting in the queue (the button takes it out).
    Queued,
    /// Running now (the button stops it).
    Running,
}

/// One row of the job list.
#[derive(Clone, Default, PartialEq)]
pub struct Row {
    pub name: String,
    pub status: String,
    /// SF Symbol for the status.
    pub symbol: &'static str,
    pub state: RowState,
}

/// An SF Symbol image view, tinted by what the symbol means.
pub fn status_icon(mtm: MainThreadMarker, symbol: &str) -> Retained<NSImageView> {
    let v = NSImageView::new(mtm);
    set_status_icon(&v, symbol);
    v.widthAnchor()
        .constraintEqualToConstant(16.0)
        .setActive(true);
    v.heightAnchor()
        .constraintEqualToConstant(16.0)
        .setActive(true);
    v
}

/// Spins an SF Symbol image view continuously (macOS 15+; elsewhere nothing).
pub fn spin(v: &NSImageView) {
    // The effect classes live in the Symbols framework, which macOS 13 does
    // not have: linked normally, it would keep the app from starting there.
    let path = NSString::from_str("/System/Library/Frameworks/Symbols.framework");
    // SAFETY: a system framework; loading it runs no code of its own.
    let loaded =
        objc2_foundation::NSBundle::bundleWithPath(&path).is_some_and(|b| unsafe { b.load() });
    if !loaded {
        return;
    }
    let (Some(effect_class), Some(options_class)) = (
        objc2::runtime::AnyClass::get(c"NSSymbolRotateEffect"),
        objc2::runtime::AnyClass::get(c"NSSymbolEffectOptions"),
    ) else {
        return;
    };
    // SAFETY: class methods documented for these classes; addSymbolEffect is
    // available on NSImageView since macOS 14 (checked by respondsToSelector).
    unsafe {
        let ok: bool = msg_send![v, respondsToSelector: sel!(addSymbolEffect:options:animated:)];
        let ok_effect: bool =
            msg_send![effect_class, respondsToSelector: sel!(rotateClockwiseEffect)];
        let ok_options: bool =
            msg_send![options_class, respondsToSelector: sel!(optionsWithRepeating)];
        if !(ok && ok_effect && ok_options) {
            return;
        }
        let effect: Option<Retained<AnyObject>> = msg_send![effect_class, rotateClockwiseEffect];
        let options: Option<Retained<AnyObject>> = msg_send![options_class, optionsWithRepeating];
        if let (Some(effect), Some(options)) = (effect, options) {
            let _: () = msg_send![v, addSymbolEffect: &*effect, options: &*options, animated: true];
        }
    }
}

pub fn set_status_icon(v: &NSImageView, symbol: &str) {
    let img = (!symbol.is_empty())
        .then(|| {
            NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str(symbol),
                None,
            )
        })
        .flatten();
    v.setImage(img.as_deref());
    let color = match symbol {
        "checkmark.circle" => NSColor::systemGreenColor(),
        "exclamationmark.triangle" => NSColor::systemOrangeColor(),
        "arrow.triangle.2.circlepath" | "hourglass" => NSColor::systemBlueColor(),
        _ => NSColor::secondaryLabelColor(),
    };
    v.setContentTintColor(Some(&color));
}

#[derive(Default)]
pub struct JobListIvars {
    rows: RefCell<Vec<Row>>,
    /// Receives the row buttons' `rowAction:` (the app delegate).
    target: RefCell<Option<Retained<AnyObject>>>,
    /// The status label of each row's cell, to update it in place (a reload
    /// would rebuild the cells and restart the spinning icon every second).
    status_labels: RefCell<std::collections::HashMap<NSInteger, Retained<NSTextField>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = JobListIvars]
    pub struct JobList;

    // SAFETY: NSObjectProtocol has no safety requirements.
    unsafe impl NSObjectProtocol for JobList {}

    // SAFETY: method signatures match NSTableViewDataSource.
    unsafe impl NSTableViewDataSource for JobList {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn rows(&self, _tv: &NSTableView) -> NSInteger {
            self.ivars().rows.borrow().len() as NSInteger
        }
    }

    // SAFETY: NSControlTextEditingDelegate has no required methods.
    unsafe impl NSControlTextEditingDelegate for JobList {}

    // SAFETY: method signatures match NSTableViewDelegate.
    unsafe impl NSTableViewDelegate for JobList {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn view_for(
            &self,
            _tv: &NSTableView,
            _column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<NSView>> {
            self.cell_view(row)
        }
    }
);

impl JobList {
    fn new(mtm: MainThreadMarker, target: &AnyObject) -> Retained<Self> {
        let iv = JobListIvars::default();
        // SAFETY: `target` is a valid object (the app delegate); retaining it is fine.
        *iv.target.borrow_mut() =
            unsafe { Retained::retain(target as *const AnyObject as *mut AnyObject) };
        let this = Self::alloc(mtm).set_ivars(iv);
        // SAFETY: NSObject's -init has this signature.
        unsafe { msg_send![super(this), init] }
    }

    /// A row: status icon, name over status, and the start/stop button.
    fn cell_view(&self, row: NSInteger) -> Option<Retained<NSView>> {
        let mtm = self.mtm();
        let r = self
            .ivars()
            .rows
            .borrow()
            .get(usize::try_from(row).ok()?)?
            .clone();
        let cell = NSTableCellView::new(mtm);

        let icon = status_icon(mtm, r.symbol);
        let name = label(mtm, &r.name);
        name.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        // The status is shown in full, on as many lines as it needs.
        let status = NSTextField::wrappingLabelWithString(&NSString::from_str(&r.status), mtm);
        status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        status.setTextColor(Some(&NSColor::secondaryLabelColor()));
        status.setPreferredMaxLayoutWidth(STATUS_W);
        status
            .widthAnchor()
            .constraintLessThanOrEqualToConstant(STATUS_W)
            .setActive(true);
        name.setContentCompressionResistancePriority_forOrientation(
            250.0,
            NSLayoutConstraintOrientation::Horizontal,
        );
        // SAFETY: the label is a subview of the cell for its lifetime.
        unsafe { cell.setTextField(Some(&name)) };
        self.ivars()
            .status_labels
            .borrow_mut()
            .insert(row, status.clone());
        if r.state == RowState::Running {
            spin(&icon);
        }
        let text = stack(mtm, true, &[&name, &status], 2.0);

        let button = match r.state {
            RowState::Unconfigured => None,
            state => {
                let (symbol, tip) = match state {
                    RowState::Queued => ("xmark.circle", t("Убрать из очереди")),
                    RowState::Running => (
                        "stop.fill",
                        t("Остановить (следующий запуск продолжит с того же места)"),
                    ),
                    _ => ("play.fill", t("Запустить")),
                };
                let target = self.ivars().target.borrow().clone();
                // SAFETY: the target (the app delegate) implements rowAction:.
                let b = unsafe {
                    NSButton::buttonWithTitle_target_action(
                        &NSString::from_str(""),
                        target.as_deref(),
                        Some(sel!(rowAction:)),
                        mtm,
                    )
                };
                add_icon(&b, symbol);
                b.setBordered(false);
                b.setTag(row);
                b.setToolTip(Some(&NSString::from_str(tip)));
                Some(b)
            }
        };

        // The text sets the row height (rows grow with the status); the icon
        // and the button are centred on it.
        for v in [&*icon as &NSView, &text] {
            v.setTranslatesAutoresizingMaskIntoConstraints(false);
            cell.addSubview(v);
        }
        text.topAnchor()
            .constraintEqualToAnchor_constant(&cell.topAnchor(), 7.0)
            .setActive(true);
        text.bottomAnchor()
            .constraintEqualToAnchor_constant(&cell.bottomAnchor(), -7.0)
            .setActive(true);
        icon.centerYAnchor()
            .constraintEqualToAnchor(&cell.centerYAnchor())
            .setActive(true);
        icon.leadingAnchor()
            .constraintEqualToAnchor_constant(&cell.leadingAnchor(), 6.0)
            .setActive(true);
        text.leadingAnchor()
            .constraintEqualToAnchor_constant(&icon.trailingAnchor(), 8.0)
            .setActive(true);
        match &button {
            Some(b) => {
                b.setTranslatesAutoresizingMaskIntoConstraints(false);
                cell.addSubview(b);
                b.centerYAnchor()
                    .constraintEqualToAnchor(&cell.centerYAnchor())
                    .setActive(true);
                b.trailingAnchor()
                    .constraintEqualToAnchor_constant(&cell.trailingAnchor(), -8.0)
                    .setActive(true);
                text.trailingAnchor()
                    .constraintLessThanOrEqualToAnchor_constant(&b.leadingAnchor(), -6.0)
                    .setActive(true);
            }
            None => {
                text.trailingAnchor()
                    .constraintLessThanOrEqualToAnchor_constant(&cell.trailingAnchor(), -8.0)
                    .setActive(true);
            }
        }
        Some(Retained::into_super(cell))
    }
}

pub struct Overview {
    pub title: Retained<NSTextField>,
    pub kind: Retained<NSTextField>,
    pub source: Retained<NSTextField>,
    pub dest: Retained<NSTextField>,
    pub schedule: Retained<NSTextField>,
    pub phase: Retained<NSTextField>,
    pub details: Retained<NSTextField>,
    pub progress: Retained<NSProgressIndicator>,
    /// Height of the bar's holder: 0 when idle, the bar's height when running.
    pub progress_height: Retained<objc2_app_kit::NSLayoutConstraint>,
    pub last_icon: Retained<NSImageView>,
    pub last: Retained<NSTextField>,
    pub run: Retained<NSButton>,
    pub stop: Retained<NSButton>,
}

pub struct MainUi {
    pub window: Retained<NSWindow>,
    pub table: Retained<NSTableView>,
    pub list: Retained<JobList>,
    pub tabs: Retained<NSTabView>,
    /// Shown instead of the tabs when there are no jobs.
    pub empty: Retained<NSView>,
    pub remove: Retained<NSButton>,
    pub overview: Overview,
    pub settings: SettingsUi,
    pub restore: RestoreUi,
}

pub const TAB_OVERVIEW: isize = 0;
pub const TAB_SETTINGS: isize = 1;
pub const TAB_RESTORE: isize = 2;

fn label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    NSTextField::labelWithString(&NSString::from_str(text), mtm)
}

fn secondary(mtm: MainThreadMarker) -> Retained<NSTextField> {
    let l = label(mtm, "");
    l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    l.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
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

/// A small square button for the bar under the list (+, −, …).
fn bar_button(
    mtm: MainThreadMarker,
    symbol: &str,
    title: &str,
    tip: &str,
    target: &AnyObject,
    action: Sel,
) -> Retained<NSButton> {
    let b = button(mtm, title, target, action);
    add_icon(&b, symbol);
    b.setBezelStyle(NSBezelStyle::SmallSquare);
    b.setToolTip(Some(&NSString::from_str(tip)));
    if title.is_empty() {
        b.widthAnchor()
            .constraintEqualToConstant(28.0)
            .setActive(true);
    }
    b.heightAnchor()
        .constraintEqualToConstant(24.0)
        .setActive(true);
    b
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

fn filler(mtm: MainThreadMarker) -> Retained<NSView> {
    let f = NSView::new(mtm);
    f.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);
    f
}

fn build_overview(mtm: MainThreadMarker, target: &AnyObject) -> (Retained<NSView>, Overview) {
    let title = label(mtm, "");
    title.setFont(Some(&NSFont::boldSystemFontOfSize(20.0)));
    let rename = button(mtm, "", target, sel!(jobRenamePrompt:));
    add_icon(&rename, "pencil");
    rename.setBordered(false);
    rename.setToolTip(Some(&NSString::from_str(t("Переименовать задание"))));
    let title_row = stack(mtm, false, &[&title, &rename], 6.0);
    let kind = secondary(mtm);
    let source = secondary(mtm);
    let dest = secondary(mtm);
    let schedule = secondary(mtm);

    // "Сейчас"
    let phase = label(mtm, "");
    let details = secondary(mtm);
    let progress = NSProgressIndicator::new(mtm);
    progress.setStyle(NSProgressIndicatorStyle::Bar);
    progress.setIndeterminate(false);
    progress.setMinValue(0.0);
    progress.setMaxValue(1.0);
    let progress_box = NSView::new(mtm);
    fill(&progress_box, &progress);
    let now = stack(
        mtm,
        true,
        &[&heading(mtm, t("Сейчас")), &phase, &progress_box, &details],
        6.0,
    );

    // "Последний запуск"
    let last_icon = status_icon(mtm, "");
    // Shown in full: the result of a mirror takes two lines.
    let last = NSTextField::wrappingLabelWithString(&NSString::from_str(""), mtm);
    last.setPreferredMaxLayoutWidth(560.0);
    last.widthAnchor()
        .constraintLessThanOrEqualToConstant(560.0)
        .setActive(true);
    let last_row = stack(mtm, false, &[&last_icon, &last], 6.0);
    let last_section = stack(
        mtm,
        true,
        &[&heading(mtm, t("Последний запуск")), &last_row],
        6.0,
    );

    let run = button(mtm, t("Запустить"), target, sel!(jobRun:));
    add_icon(&run, "play.fill");
    run.setKeyEquivalent(&NSString::from_str("\r"));
    let stop = button(mtm, t("Остановить"), target, sel!(jobStop:));
    add_icon(&stop, "stop.fill");
    let buttons = stack(mtm, false, &[&run, &stop], 8.0);

    let views: [&NSView; 9] = [
        &title_row,
        &kind,
        &source,
        &dest,
        &schedule,
        &now,
        &last_section,
        &buttons,
        &filler(mtm),
    ];
    let content = stack(mtm, true, &views, 6.0);
    content.setCustomSpacing_afterView(4.0, &title_row);
    content.setCustomSpacing_afterView(24.0, &schedule);
    content.setCustomSpacing_afterView(24.0, &now);
    content.setCustomSpacing_afterView(24.0, &last_section);
    content.setEdgeInsets(NSEdgeInsets {
        top: 20.0,
        left: 20.0,
        bottom: 20.0,
        right: 20.0,
    });
    for l in [&source, &dest, &schedule] {
        l.setContentCompressionResistancePriority_forOrientation(
            250.0,
            NSLayoutConstraintOrientation::Horizontal,
        );
    }
    // The progress bar and the "now" block span the full width.
    for v in [&*now as &NSView, &last_section] {
        v.widthAnchor()
            .constraintEqualToAnchor_constant(&content.widthAnchor(), -40.0)
            .setActive(true);
    }
    // The bar lives in a holder that is never hidden (a hidden view in a stack
    // loses its constraints); the holder is as wide as "now", and its height
    // collapses to 0 while nothing runs.
    progress_box
        .widthAnchor()
        .constraintEqualToAnchor(&now.widthAnchor())
        .setActive(true);
    let progress_height = progress_box.heightAnchor().constraintEqualToConstant(0.0);
    progress_height.setActive(true);
    (
        Retained::into_super(content),
        Overview {
            title,
            kind,
            source,
            dest,
            schedule,
            phase,
            details,
            progress,
            progress_height,
            last_icon,
            last,
            run,
            stop,
        },
    )
}

/// Puts `content` into a plain view, pinned to its top, left and right (and
/// to its bottom if `fill_height`), so every tab's content starts at the same
/// place and spans the full width, whatever is shown.
pub(crate) fn pinned(
    mtm: MainThreadMarker,
    content: &NSView,
    fill_height: bool,
) -> Retained<NSView> {
    let holder = NSView::new(mtm);
    let_stretch(content);
    content.setTranslatesAutoresizingMaskIntoConstraints(false);
    holder.addSubview(content);
    content
        .topAnchor()
        .constraintEqualToAnchor(&holder.topAnchor())
        .setActive(true);
    content
        .leadingAnchor()
        .constraintEqualToAnchor(&holder.leadingAnchor())
        .setActive(true);
    content
        .trailingAnchor()
        .constraintEqualToAnchor(&holder.trailingAnchor())
        .setActive(true);
    if fill_height {
        content
            .bottomAnchor()
            .constraintEqualToAnchor(&holder.bottomAnchor())
            .setActive(true);
    } else {
        content
            .bottomAnchor()
            .constraintLessThanOrEqualToAnchor(&holder.bottomAnchor())
            .setActive(true);
    }
    holder
}

/// A stack view hugs its content tightly by default, which made each tab as
/// wide as its widest line (and the right side "jump" between tabs). Let it
/// be stretched to the space it is given instead.
fn let_stretch(view: &NSView) {
    for o in [
        NSLayoutConstraintOrientation::Horizontal,
        NSLayoutConstraintOrientation::Vertical,
    ] {
        if let Some(stack) = view.downcast_ref::<NSStackView>() {
            stack.setHuggingPriority_forOrientation(1.0, o);
        }
        view.setContentHuggingPriority_forOrientation(1.0, o);
    }
}

/// Pins `view` to all four edges of `holder`.
pub(crate) fn fill(holder: &NSView, view: &NSView) {
    let_stretch(view);
    view.setTranslatesAutoresizingMaskIntoConstraints(false);
    holder.addSubview(view);
    view.topAnchor()
        .constraintEqualToAnchor(&holder.topAnchor())
        .setActive(true);
    view.bottomAnchor()
        .constraintEqualToAnchor(&holder.bottomAnchor())
        .setActive(true);
    view.leadingAnchor()
        .constraintEqualToAnchor(&holder.leadingAnchor())
        .setActive(true);
    view.trailingAnchor()
        .constraintEqualToAnchor(&holder.trailingAnchor())
        .setActive(true);
}

fn tab(id: &str, title: &str, view: &NSView) -> Retained<NSTabViewItem> {
    // SAFETY: the identifier is an NSString.
    let item = unsafe {
        NSTabViewItem::initWithIdentifier(NSTabViewItem::alloc(), Some(&*NSString::from_str(id)))
    };
    item.setLabel(&NSString::from_str(title));
    item.setView(Some(view));
    item
}

pub fn build(mtm: MainThreadMarker, target: &AnyObject) -> MainUi {
    // --- left: the job sidebar
    let table = NSTableView::initWithFrame(
        NSTableView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(SIDEBAR_W, 400.0)),
    );
    let col =
        NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &NSString::from_str("job"));
    col.setEditable(false);
    col.setResizingMask(NSTableColumnResizingOptions::AutoresizingMask);
    table.addTableColumn(&col);
    table.setHeaderView(None);
    // A click on the empty part of the list must not leave the right side
    // showing a job that is no longer selected (it then stops updating).
    table.setAllowsEmptySelection(false);
    // Inset: white background, rounded selection (the source-list style
    // shows a grey sidebar background outside a split view).
    table.setStyle(NSTableViewStyle::Inset);
    table.setBackgroundColor(&NSColor::controlBackgroundColor());
    table.setRowHeight(44.0);
    // Each row as tall as its content (long statuses wrap).
    table.setUsesAutomaticRowHeights(true);
    table.setColumnAutoresizingStyle(
        NSTableViewColumnAutoresizingStyle::LastColumnOnlyAutoresizingStyle,
    );
    table.setFocusRingType(objc2_app_kit::NSFocusRingType::None);
    let list = JobList::new(mtm, target);
    // SAFETY: the data source / delegate is kept alive in MainUi as long as the table.
    unsafe {
        table.setDataSource(Some(objc2::runtime::ProtocolObject::from_ref(&*list)));
        table.setDelegate(Some(objc2::runtime::ProtocolObject::from_ref(&*list)));
    }
    let scroll = NSScrollView::initWithFrame(
        NSScrollView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(SIDEBAR_W, 400.0)),
    );
    scroll.setDocumentView(Some(&table));
    scroll.setHasVerticalScroller(true);
    // The scroll bar shows up only when the list does not fit.
    scroll.setAutohidesScrollers(true);
    scroll.setBorderType(NSBorderType::BezelBorder);
    scroll.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);
    scroll
        .widthAnchor()
        .constraintEqualToConstant(SIDEBAR_W)
        .setActive(true);
    table.sizeLastColumnToFit();

    // The bar right under the list: + and − on the left, "run all" on the right.
    let add = bar_button(mtm, "plus", "", t("Новое задание"), target, sel!(jobAdd:));
    let remove = bar_button(
        mtm,
        "minus",
        "",
        t("Удалить задание"),
        target,
        sel!(jobRemove:),
    );
    let run_all = bar_button(
        mtm,
        // A plain triangle: the same weight and size as + and − next to it.
        "play.fill",
        t("Запустить все"),
        t("Запустить все задания по очереди"),
        target,
        sel!(runAll:),
    );
    let bar_space = NSView::new(mtm);
    bar_space
        .setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Horizontal);
    let bar = stack(mtm, false, &[&add, &remove, &bar_space, &run_all], 0.0);
    // + and − share one border line instead of a double one.
    bar.setCustomSpacing_afterView(-1.0, &add);
    bar.widthAnchor()
        .constraintEqualToConstant(SIDEBAR_W)
        .setActive(true);
    let list_title = heading(mtm, t("Задания"));
    let left = stack(mtm, true, &[&list_title, &scroll, &bar], 0.0);
    left.setCustomSpacing_afterView(8.0, &list_title);

    // --- right: tabs for the selected job
    let (overview_view, overview) = build_overview(mtm, target);
    let settings = crate::settings::build(mtm, target);
    let restore = crate::restore::build(mtm, target);
    let tabs = NSTabView::new(mtm);
    for o in [
        NSLayoutConstraintOrientation::Horizontal,
        NSLayoutConstraintOrientation::Vertical,
    ] {
        tabs.setContentHuggingPriority_forOrientation(1.0, o);
        tabs.setContentCompressionResistancePriority_forOrientation(250.0, o);
    }
    tabs.addTabViewItem(&tab(
        "overview",
        t("Обзор"),
        &pinned(mtm, &overview_view, false),
    ));
    tabs.addTabViewItem(&tab(
        "settings",
        t("Настройки"),
        &pinned(mtm, &settings.view, false),
    ));
    tabs.addTabViewItem(&tab(
        "restore",
        t("Восстановление"),
        &pinned(mtm, &restore.view, true),
    ));

    let empty_text = NSTextField::wrappingLabelWithString(
        &NSString::from_str(t(
            "Заданий пока нет.\n\nНажмите «+» под списком, чтобы добавить первое: \
             снапшоты (зашифрованный бэкап с историей версий) или зеркало \
             (обычная копия файлов, которую видно в Finder).",
        )),
        mtm,
    );
    empty_text.setPreferredMaxLayoutWidth(420.0);
    let empty = stack(mtm, true, &[&empty_text, &filler(mtm)], 8.0);
    empty.setEdgeInsets(NSEdgeInsets {
        top: 40.0,
        left: 20.0,
        bottom: 20.0,
        right: 20.0,
    });

    // The right side: the tabs, or the "no jobs yet" text, in one fixed frame.
    let right = NSView::new(mtm);
    fill(&right, &tabs);
    fill(&right, &empty);
    right.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Horizontal);

    // Fixed geometry with frames, not constraints: the list keeps its width
    // and the right side takes the rest, whatever a tab's content would like.
    // (With constraints, a tab's content could pull the right side narrower.)
    let (w, h) = (WINDOW_W, WINDOW_H);
    let content = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)),
    );
    left.setFrame(NSRect::new(
        NSPoint::new(MARGIN, MARGIN),
        NSSize::new(SIDEBAR_W, h - 2.0 * MARGIN),
    ));
    left.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewHeightSizable | NSAutoresizingMaskOptions::ViewMaxXMargin,
    );
    let right_x = MARGIN + SIDEBAR_W + MARGIN;
    right.setFrame(NSRect::new(
        NSPoint::new(right_x, MARGIN),
        NSSize::new(w - right_x - MARGIN, h - 2.0 * MARGIN),
    ));
    right.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    content.addSubview(&left);
    content.addSubview(&right);

    // SAFETY: we keep the window alive ourselves (released-when-closed is off).
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WINDOW_W, WINDOW_H)),
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: the window is owned by the delegate's ivars for the app's lifetime.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str("iBindle"));
    window.setContentView(Some(&content));
    window.setContentMinSize(NSSize::new(960.0, 540.0));
    window.center();

    MainUi {
        window,
        table,
        list,
        tabs,
        empty: Retained::into_super(empty),
        remove,
        overview,
        settings,
        restore,
    }
}

impl MainUi {
    /// Replaces the list rows (keeping the selection where possible).
    pub fn set_rows(&self, rows: Vec<Row>) {
        let none = rows.is_empty();
        self.tabs.setHidden(none);
        self.empty.setHidden(!none);
        self.remove.setEnabled(!none);
        if *self.list.ivars().rows.borrow() == rows {
            return;
        }
        let len = rows.len() as isize;
        // Only the status texts changed: update them in place.
        let same_shape = {
            let old = self.list.ivars().rows.borrow();
            old.len() == rows.len()
                && old
                    .iter()
                    .zip(&rows)
                    .all(|(a, b)| a.name == b.name && a.symbol == b.symbol && a.state == b.state)
        };
        if same_shape {
            let labels = self.list.ivars().status_labels.borrow();
            let all_there = (0..len).all(|i| labels.contains_key(&i));
            if all_there {
                for (i, r) in rows.iter().enumerate() {
                    labels[&(i as NSInteger)].setStringValue(&NSString::from_str(&r.status));
                }
                drop(labels);
                *self.list.ivars().rows.borrow_mut() = rows;
                // The status may now take more or fewer lines.
                self.table.noteHeightOfRowsWithIndexesChanged(
                    &NSIndexSet::indexSetWithIndexesInRange(objc2_foundation::NSRange::new(
                        0,
                        len as usize,
                    )),
                );
                return;
            }
        }
        let selected = self.table.selectedRow();
        *self.list.ivars().rows.borrow_mut() = rows;
        self.list.ivars().status_labels.borrow_mut().clear();
        self.table.reloadData();
        if selected >= 0 && selected < len {
            self.select_row(selected);
        }
    }

    pub fn select_row(&self, row: isize) {
        if row < 0 {
            return;
        }
        let set = NSIndexSet::indexSetWithIndex(row as usize);
        self.table
            .selectRowIndexes_byExtendingSelection(&set, false);
    }

    pub fn selected_row(&self) -> Option<usize> {
        usize::try_from(self.table.selectedRow()).ok()
    }

    pub fn current_tab(&self) -> isize {
        self.tabs
            .selectedTabViewItem()
            .map_or(TAB_OVERVIEW, |t| self.tabs.indexOfTabViewItem(&t))
    }

    pub fn show_tab(&self, index: isize) {
        self.tabs.selectTabViewItemAtIndex(index);
    }
}
