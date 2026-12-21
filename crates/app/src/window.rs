// SPDX-License-Identifier: GPL-3.0-or-later
//! The main window: the list of jobs on the left, the selected job on the
//! right with three tabs: «Обзор» (status, run/stop), «Настройки» and
//! «Восстановление».

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{AllocAnyThread, DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSBackingStoreType, NSBorderType, NSButton, NSColor, NSControlTextEditingDelegate, NSFont,
    NSLayoutAttribute, NSLayoutConstraintOrientation, NSLineBreakMode, NSProgressIndicator,
    NSProgressIndicatorStyle, NSScrollView, NSStackView, NSTabView, NSTabViewItem, NSTableCellView,
    NSTableColumn, NSTableColumnResizingOptions, NSTableView, NSTableViewColumnAutoresizingStyle,
    NSTableViewDataSource, NSTableViewDelegate, NSTextField, NSUserInterfaceLayoutOrientation,
    NSView, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{
    MainThreadMarker, NSEdgeInsets, NSIndexSet, NSInteger, NSObject, NSObjectProtocol, NSPoint,
    NSRect, NSSize, NSString,
};

use crate::restore::{RestoreUi, add_icon};
use crate::settings::SettingsUi;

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
    pub state: RowState,
}

#[derive(Default)]
pub struct JobListIvars {
    rows: RefCell<Vec<Row>>,
    /// Receives the row buttons' `rowAction:` (the app delegate).
    target: RefCell<Option<Retained<AnyObject>>>,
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
            column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<NSView>> {
            self.cell_view(column, row)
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

    /// A cell: its content vertically centred, with some room at the sides.
    fn cell_view(
        &self,
        column: Option<&NSTableColumn>,
        row: NSInteger,
    ) -> Option<Retained<NSView>> {
        let mtm = self.mtm();
        let rows = self.ivars().rows.borrow();
        let r = rows.get(usize::try_from(row).ok()?)?.clone();
        drop(rows);
        let col = column
            .map(|c| c.identifier().to_string())
            .unwrap_or_default();
        let cell = NSTableCellView::new(mtm);
        let content: Retained<NSView> = match col.as_str() {
            "action" => {
                let (symbol, tip) = match r.state {
                    RowState::Unconfigured => return Some(Retained::into_super(cell)),
                    RowState::Idle => ("play.fill", "Запустить"),
                    RowState::Queued => ("xmark.circle", "Убрать из очереди"),
                    RowState::Running => (
                        "stop.fill",
                        "Остановить (следующий запуск продолжит с того же места)",
                    ),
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
                Retained::into_super(Retained::into_super(b))
            }
            "status" => {
                let l = NSTextField::wrappingLabelWithString(&NSString::from_str(&r.status), mtm);
                l.setFont(Some(&NSFont::systemFontOfSize(11.0)));
                l.setTextColor(Some(&NSColor::secondaryLabelColor()));
                l.setMaximumNumberOfLines(2);
                l.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
                l.setPreferredMaxLayoutWidth(0.0);
                // SAFETY: the label is a subview of the cell for its lifetime.
                unsafe { cell.setTextField(Some(&l)) };
                Retained::into_super(Retained::into_super(l))
            }
            _ => {
                let l = label(mtm, &r.name);
                l.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
                // SAFETY: the label is a subview of the cell for its lifetime.
                unsafe { cell.setTextField(Some(&l)) };
                Retained::into_super(Retained::into_super(l))
            }
        };
        content.setTranslatesAutoresizingMaskIntoConstraints(false);
        cell.addSubview(&content);
        content
            .centerYAnchor()
            .constraintEqualToAnchor(&cell.centerYAnchor())
            .setActive(true);
        content
            .leadingAnchor()
            .constraintEqualToAnchor_constant(&cell.leadingAnchor(), 4.0)
            .setActive(true);
        content
            .trailingAnchor()
            .constraintLessThanOrEqualToAnchor_constant(&cell.trailingAnchor(), -4.0)
            .setActive(true);
        if col == "status" {
            content
                .trailingAnchor()
                .constraintEqualToAnchor_constant(&cell.trailingAnchor(), -4.0)
                .setActive(true);
        }
        Some(Retained::into_super(cell))
    }
}

pub struct Overview {
    pub title: Retained<NSTextField>,
    pub kind: Retained<NSTextField>,
    pub source: Retained<NSTextField>,
    pub dest: Retained<NSTextField>,
    pub last: Retained<NSTextField>,
    pub phase: Retained<NSTextField>,
    pub details: Retained<NSTextField>,
    pub progress: Retained<NSProgressIndicator>,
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

fn icon_button(
    mtm: MainThreadMarker,
    symbol: &str,
    tip: &str,
    target: &AnyObject,
    action: Sel,
) -> Retained<NSButton> {
    let b = button(mtm, "", target, action);
    add_icon(&b, symbol);
    b.setToolTip(Some(&NSString::from_str(tip)));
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
    let kind = secondary(mtm);
    let source = secondary(mtm);
    let dest = secondary(mtm);
    let last = label(mtm, "");
    last.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    let phase = label(mtm, "");
    phase.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
    let details = secondary(mtm);
    let progress = NSProgressIndicator::new(mtm);
    progress.setStyle(NSProgressIndicatorStyle::Bar);
    progress.setIndeterminate(false);
    progress.setMinValue(0.0);
    progress.setMaxValue(1.0);
    progress
        .widthAnchor()
        .constraintEqualToConstant(420.0)
        .setActive(true);

    let run = button(mtm, "Запустить", target, sel!(jobRun:));
    add_icon(&run, "play.fill");
    run.setKeyEquivalent(&NSString::from_str("\r"));
    let stop = button(mtm, "Остановить", target, sel!(stop:));
    add_icon(&stop, "stop.circle");
    let buttons = stack(mtm, false, &[&run, &stop], 8.0);

    let last_title = label(mtm, "Последний запуск");
    last_title.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
    let rename = button(mtm, "", target, sel!(jobRenamePrompt:));
    add_icon(&rename, "pencil");
    rename.setBordered(false);
    rename.setToolTip(Some(&NSString::from_str("Переименовать задание")));
    let title_row = stack(mtm, false, &[&title, &rename], 6.0);
    let views: [&NSView; 10] = [
        &title_row,
        &kind,
        &source,
        &dest,
        &last_title,
        &last,
        &phase,
        &details,
        &progress,
        &buttons,
    ];
    let content = stack(mtm, true, &views, 8.0);
    content.setCustomSpacing_afterView(24.0, &dest);
    content.setCustomSpacing_afterView(16.0, &details);
    content.setEdgeInsets(NSEdgeInsets {
        top: 16.0,
        left: 16.0,
        bottom: 16.0,
        right: 16.0,
    });
    for l in [&source, &dest, &last] {
        l.setContentCompressionResistancePriority_forOrientation(
            250.0,
            NSLayoutConstraintOrientation::Horizontal,
        );
    }
    (
        Retained::into_super(content),
        Overview {
            title,
            kind,
            source,
            dest,
            last,
            phase,
            details,
            progress,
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
    // --- left: the job list
    let table = NSTableView::initWithFrame(
        NSTableView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(340.0, 400.0)),
    );
    for (id, title, width) in [
        ("name", "Задание", 90.0),
        ("status", "Состояние", 220.0),
        ("action", "", 32.0),
    ] {
        let col =
            NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &NSString::from_str(id));
        col.setTitle(&NSString::from_str(title));
        col.setWidth(width);
        col.setEditable(false);
        // Only the status column takes up (or gives back) width.
        col.setResizingMask(if id == "status" {
            NSTableColumnResizingOptions::AutoresizingMask
        } else {
            NSTableColumnResizingOptions::NoResizing
        });
        table.addTableColumn(&col);
    }
    // Room for two lines of status, with air above and below.
    table.setRowHeight(44.0);
    table.setColumnAutoresizingStyle(
        NSTableViewColumnAutoresizingStyle::UniformColumnAutoresizingStyle,
    );
    table.setUsesAlternatingRowBackgroundColors(true);
    table.setFocusRingType(objc2_app_kit::NSFocusRingType::None);
    let list = JobList::new(mtm, target);
    // SAFETY: the data source / delegate is kept alive in MainUi as long as the table.
    unsafe {
        table.setDataSource(Some(objc2::runtime::ProtocolObject::from_ref(&*list)));
        table.setDelegate(Some(objc2::runtime::ProtocolObject::from_ref(&*list)));
    }
    let scroll = NSScrollView::initWithFrame(
        NSScrollView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(340.0, 400.0)),
    );
    scroll.setDocumentView(Some(&table));
    scroll.setHasVerticalScroller(true);
    // The scroll bar shows up only when the list does not fit.
    scroll.setAutohidesScrollers(true);
    scroll.setBorderType(NSBorderType::BezelBorder);
    scroll.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);
    scroll
        .widthAnchor()
        .constraintEqualToConstant(380.0)
        .setActive(true);

    let add = icon_button(mtm, "plus", "Новое задание", target, sel!(jobAdd:));
    let remove = icon_button(mtm, "minus", "Удалить задание", target, sel!(jobRemove:));
    let run_all = button(mtm, "Запустить все", target, sel!(runAll:));
    add_icon(&run_all, "play.circle");
    let left_buttons = stack(mtm, false, &[&add, &remove, &run_all], 6.0);
    let list_title = label(mtm, "Задания");
    list_title.setFont(Some(&NSFont::boldSystemFontOfSize(15.0)));
    let left = stack(mtm, true, &[&list_title, &scroll, &left_buttons], 8.0);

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
        "Обзор",
        &pinned(mtm, &overview_view, false),
    ));
    tabs.addTabViewItem(&tab(
        "settings",
        "Настройки",
        &pinned(mtm, &settings.view, false),
    ));
    tabs.addTabViewItem(&tab(
        "restore",
        "Восстановление",
        &pinned(mtm, &restore.view, true),
    ));

    let empty_text = NSTextField::wrappingLabelWithString(
        &NSString::from_str(
            "Заданий пока нет.\n\nНажмите «+» слева, чтобы добавить первое: \
             снапшоты (зашифрованный бэкап с историей версий) или зеркало \
             (обычная копия файлов, которую видно в Finder).",
        ),
        mtm,
    );
    empty_text.setFont(Some(&NSFont::systemFontOfSize(15.0)));
    empty_text.setPreferredMaxLayoutWidth(460.0);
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

    // Fixed geometry: the list keeps its width, the right side takes the
    // rest, whatever the selected tab contains.
    let content = NSView::new(mtm);
    for v in [&*left as &NSView, &right] {
        v.setTranslatesAutoresizingMaskIntoConstraints(false);
        content.addSubview(v);
        v.topAnchor()
            .constraintEqualToAnchor_constant(&content.topAnchor(), 12.0)
            .setActive(true);
        v.bottomAnchor()
            .constraintEqualToAnchor_constant(&content.bottomAnchor(), -12.0)
            .setActive(true);
    }
    left.leadingAnchor()
        .constraintEqualToAnchor_constant(&content.leadingAnchor(), 12.0)
        .setActive(true);
    right
        .leadingAnchor()
        .constraintEqualToAnchor_constant(&left.trailingAnchor(), 12.0)
        .setActive(true);
    right
        .trailingAnchor()
        .constraintEqualToAnchor_constant(&content.trailingAnchor(), -12.0)
        .setActive(true);

    // SAFETY: we keep the window alive ourselves (released-when-closed is off).
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1120.0, 700.0)),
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
    window.setContentMinSize(NSSize::new(1080.0, 600.0));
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
        self.fit_name_column(&rows);
        let selected = self.table.selectedRow();
        let len = rows.len() as isize;
        *self.list.ivars().rows.borrow_mut() = rows;
        self.table.reloadData();
        if selected >= 0 && selected < len {
            self.select_row(selected);
        }
    }

    /// The name column is as wide as the longest name; the status column
    /// gets the rest of the width (and wraps).
    fn fit_name_column(&self, rows: &[Row]) {
        let mtm = self.window.mtm();
        let widest = rows
            .iter()
            .map(|r| r.name.as_str())
            .chain(["Задание"])
            .map(|t| label(mtm, t).fittingSize().width)
            .fold(0.0, f64::max);
        let cols = self.table.tableColumns();
        let name_w = (widest + 12.0).min(200.0);
        let gap = self.table.intercellSpacing().width;
        let total = self.table.frame().size.width;
        for (i, col) in cols.iter().enumerate() {
            match i {
                0 => col.setWidth(name_w),
                1 => col.setWidth((total - name_w - 32.0 - 3.0 * gap).max(100.0)),
                _ => {}
            }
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
