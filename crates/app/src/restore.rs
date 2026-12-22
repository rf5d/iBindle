// SPDX-License-Identifier: GPL-3.0-or-later
//! The "Восстановление" tab of a job: pick a snapshot, browse its files and
//! folders in a Finder-like tree, select what to bring back.

use crate::i18n::t;
use crate::tree::{Tree, name_of};
use std::cell::RefCell;
use std::collections::HashMap;

use ibindle_core::jiff::tz::TimeZone;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSBorderType, NSButton, NSCellImagePosition, NSColor, NSFont,
    NSImage, NSLayoutAttribute, NSLayoutConstraintOrientation, NSOutlineView,
    NSOutlineViewDataSource, NSPopUpButton, NSScrollView, NSStackView, NSTableColumn,
    NSTableViewColumnAutoresizingStyle, NSTextField, NSUserInterfaceLayoutOrientation, NSView,
};
use objc2_foundation::{
    MainThreadMarker, NSEdgeInsets, NSInteger, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize,
    NSString,
};

#[derive(Default)]
pub struct SourceIvars {
    tree: RefCell<Tree>,
    /// The objects handed to the outline view, by path. The view does not
    /// retain them, and knows a folder by its object: kept across snapshots,
    /// so open folders stay open when another snapshot is selected.
    items: RefCell<HashMap<String, Retained<NSString>>>,
}

fn key_of(item: Option<&AnyObject>) -> String {
    item.and_then(|o| o.downcast_ref::<NSString>())
        .map(|s| s.to_string())
        .unwrap_or_default()
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = SourceIvars]
    pub struct SnapshotSource;

    // SAFETY: NSObjectProtocol has no safety requirements.
    unsafe impl NSObjectProtocol for SnapshotSource {}

    // SAFETY: method signatures match NSOutlineViewDataSource.
    unsafe impl NSOutlineViewDataSource for SnapshotSource {
        #[unsafe(method(outlineView:numberOfChildrenOfItem:))]
        fn number_of_children(&self, _ov: &NSOutlineView, item: Option<&AnyObject>) -> NSInteger {
            self.ivars().tree.borrow().child_count(&key_of(item)) as NSInteger
        }

        #[unsafe(method_id(outlineView:child:ofItem:))]
        fn child(
            &self,
            _ov: &NSOutlineView,
            index: NSInteger,
            item: Option<&AnyObject>,
        ) -> Retained<AnyObject> {
            let tree = self.ivars().tree.borrow();
            let path = usize::try_from(index)
                .ok()
                .and_then(|i| tree.child(&key_of(item), i))
                .unwrap_or_default();
            let mut items = self.ivars().items.borrow_mut();
            let s = items
                .entry(path.to_string())
                .or_insert_with(|| NSString::from_str(path))
                .clone();
            // SAFETY: every Objective-C object is an AnyObject.
            unsafe { Retained::cast_unchecked::<AnyObject>(s) }
        }

        #[unsafe(method(outlineView:isItemExpandable:))]
        fn expandable(&self, _ov: &NSOutlineView, item: &AnyObject) -> bool {
            self.ivars().tree.borrow().child_count(&key_of(Some(item))) > 0
        }

        #[unsafe(method_id(outlineView:objectValueForTableColumn:byItem:))]
        fn value(
            &self,
            _ov: &NSOutlineView,
            column: Option<&NSTableColumn>,
            item: Option<&AnyObject>,
        ) -> Option<Retained<AnyObject>> {
            self.cell_text(column, item)
        }
    }
);

impl SnapshotSource {
    fn cell_text(
        &self,
        column: Option<&NSTableColumn>,
        item: Option<&AnyObject>,
    ) -> Option<Retained<AnyObject>> {
        let tree = self.ivars().tree.borrow();
        let k = key_of(item);
        let entry = tree.get(&k)?;
        let col = column
            .map(|c| c.identifier().to_string())
            .unwrap_or_default();
        let text = match col.as_str() {
            "size" => crate::i18n::size(entry.size),
            "date" => entry.mtime.map_or(String::new(), |ts| {
                ts.to_zoned(TimeZone::system())
                    .strftime(crate::i18n::date_time_format())
                    .to_string()
            }),
            _ => {
                let name = name_of(&k);
                if entry.is_dir {
                    format!("📁 {name}")
                } else {
                    name.to_string()
                }
            }
        };
        // SAFETY: every Objective-C object is an AnyObject.
        Some(unsafe { Retained::cast_unchecked::<AnyObject>(NSString::from_str(&text)) })
    }

    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(SourceIvars::default());
        // SAFETY: NSObject's -init has this signature.
        unsafe { msg_send![super(this), init] }
    }
}

pub struct RestoreUi {
    pub view: Retained<NSView>,
    pub popup: Retained<NSPopUpButton>,
    pub outline: Retained<NSOutlineView>,
    pub source: Retained<SnapshotSource>,
    pub summary: Retained<NSTextField>,
    /// Snapshot ids in the popup's order (newest first).
    snapshot_ids: RefCell<Vec<String>>,
    /// The snapshot browser (hidden for mirror jobs and when nothing is loaded).
    browser: Retained<NSView>,
    /// The message layer shown instead of the browser.
    message_view: Retained<NSView>,
    /// Shown instead of the browser: what to do.
    message: Retained<NSTextField>,
    /// "Показать в Finder" for mirror jobs, "Открыть бэкап" for snapshot jobs.
    reveal: Retained<NSButton>,
    load: Retained<NSButton>,
}

fn button(
    mtm: MainThreadMarker,
    title: &str,
    target: &AnyObject,
    action: objc2::runtime::Sel,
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

/// Sets a button's title, keeping the gap after its icon (if it has one).
pub(crate) fn set_button_title(b: &NSButton, title: &str) {
    let t = if b.image().is_some() {
        format!("\u{a0}\u{a0}{title}")
    } else {
        title.to_string()
    };
    if b.title().to_string() != t {
        b.setTitle(&NSString::from_str(&t));
    }
}

/// Adds an SF Symbol icon in front of a button's title.
pub(crate) fn add_icon(b: &NSButton, symbol: &str) {
    if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(symbol),
        None,
    ) {
        b.setImage(Some(&img));
        let title = b.title().to_string();
        if title.is_empty() {
            // Icon-only buttons: keep the symbol centred.
            b.setImagePosition(NSCellImagePosition::ImageOnly);
        } else {
            b.setImagePosition(NSCellImagePosition::ImageLeading);
            // AppKit puts the symbol right against the text; give it air.
            // (Plain leading spaces are dropped by AppKit; no-break spaces are not.)
            if !title.starts_with('\u{a0}') {
                b.setTitle(&NSString::from_str(&format!(
                    "\u{a0}\u{a0}{}",
                    title.trim_start()
                )));
            }
        }
    }
}

fn hstack(mtm: MainThreadMarker, views: &[&NSView]) -> Retained<NSStackView> {
    let s = NSStackView::new(mtm);
    s.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
    s.setSpacing(8.0);
    for v in views {
        s.addArrangedSubview(v);
    }
    s
}

pub fn build(mtm: MainThreadMarker, target: &AnyObject) -> RestoreUi {
    let popup = NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(460.0, 26.0)),
        false,
    );
    // SAFETY: the delegate implements restoreSnapshotChanged:.
    unsafe {
        popup.setTarget(Some(target));
        popup.setAction(Some(sel!(restoreSnapshotChanged:)));
    }
    let top_title =
        NSTextField::labelWithString(&NSString::from_str(t("Бэкап к восстановлению:")), mtm);
    top_title.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
    let top = hstack(mtm, &[&top_title, &popup]);

    let outline = NSOutlineView::initWithFrame(
        NSOutlineView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(720.0, 360.0)),
    );
    for (id, title, width) in [
        ("name", t("Имя"), 430.0),
        ("size", t("Размер"), 100.0),
        ("date", t("Изменён"), 140.0),
    ] {
        let col =
            NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &NSString::from_str(id));
        col.setTitle(&NSString::from_str(title));
        col.setWidth(width);
        col.setMinWidth(60.0);
        outline.addTableColumn(&col);
        if id == "name" {
            // SAFETY: the column belongs to this outline view.
            unsafe { outline.setOutlineTableColumn(Some(&col)) };
        }
    }
    outline.setAllowsMultipleSelection(true);
    outline.setUsesAlternatingRowBackgroundColors(true);
    outline.setColumnAutoresizingStyle(
        NSTableViewColumnAutoresizingStyle::FirstColumnOnlyAutoresizingStyle,
    );
    outline.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    let source = SnapshotSource::new(mtm);
    // SAFETY: the data source is kept alive in RestoreUi as long as the view.
    unsafe { outline.setDataSource(Some(ProtocolObject::from_ref(&*source))) };
    // Double click on a folder opens it.
    // SAFETY: the delegate implements restoreToggle:.
    unsafe {
        outline.setTarget(Some(target));
        outline.setDoubleAction(Some(sel!(restoreToggle:)));
    }

    let scroll = NSScrollView::initWithFrame(
        NSScrollView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(720.0, 360.0)),
    );
    scroll.setDocumentView(Some(&outline));
    scroll.setHasVerticalScroller(true);
    scroll.setBorderType(NSBorderType::BezelBorder);
    scroll.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);
    scroll
        .heightAnchor()
        .constraintGreaterThanOrEqualToConstant(300.0)
        .setActive(true);
    // The file tree takes all the height the tab has.
    scroll.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);

    let hint = NSTextField::wrappingLabelWithString(
        &NSString::from_str(t(
            "Выделите папки и файлы (несколько — с ⌘ или ⇧). Если ничего не выделено, \
             восстановится весь снапшот. Файлы попадут в новую отдельную папку; iCloud не меняется.",
        )),
        mtm,
    );
    hint.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
    hint.setPreferredMaxLayoutWidth(0.0);
    let summary = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    summary.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
    let hint_view: Retained<NSView> = Retained::into_super(Retained::into_super(hint));
    let contents_title =
        NSTextField::labelWithString(&NSString::from_str(t("Что содержится в этом бэкапе:")), mtm);
    contents_title.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));

    // Blue "Restore" with a restore icon (also the default button, Enter).
    let restore = button(mtm, t("Восстановить…"), target, sel!(restoreRun:));
    restore.setKeyEquivalent(&NSString::from_str("\r"));
    // Default button: macOS draws it blue (Enter presses it).
    add_icon(&restore, "clock.arrow.circlepath");
    let buttons = hstack(mtm, &[&restore]);

    let message = NSTextField::wrappingLabelWithString(&NSString::from_str(""), mtm);
    message.setFont(Some(&NSFont::systemFontOfSize(13.0)));
    message.setPreferredMaxLayoutWidth(0.0);
    let reveal = button(
        mtm,
        t("Показать в Finder"),
        target,
        sel!(restoreRevealMirror:),
    );
    add_icon(&reveal, "folder");
    let load = button(mtm, t("Открыть бэкап…"), target, sel!(restoreLoad:));
    add_icon(&load, "lock.open");

    let column = |views: &[&NSView]| {
        let c = NSStackView::new(mtm);
        c.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        c.setAlignment(NSLayoutAttribute::Leading);
        c.setSpacing(10.0);
        c.setEdgeInsets(NSEdgeInsets {
            top: 20.0,
            left: 20.0,
            bottom: 20.0,
            right: 20.0,
        });
        for v in views {
            c.addArrangedSubview(v);
        }
        c
    };
    // Two layers in the same place: a message (top-aligned) or the browser
    // (full height, the file tree stretches).
    let message_view = column(&[&message, &hstack(mtm, &[&reveal, &load])]);
    let browser = column(&[
        &top,
        &contents_title,
        &scroll,
        &hint_view,
        &summary,
        &buttons,
    ]);
    for (w, c) in [
        (&*message as &NSView, &message_view),
        (&*scroll as &NSView, &browser),
        (&hint_view, &browser),
    ] {
        w.widthAnchor()
            .constraintEqualToAnchor_constant(&c.widthAnchor(), -40.0)
            .setActive(true);
    }
    let holder = NSView::new(mtm);
    crate::window::fill(&holder, &browser);
    let message_view: Retained<NSView> = Retained::into_super(message_view);
    let pinned_message = crate::window::pinned(mtm, &message_view, false);
    crate::window::fill(&holder, &pinned_message);

    let ui = RestoreUi {
        view: holder,
        popup,
        outline,
        source,
        summary,
        snapshot_ids: RefCell::new(vec![]),
        browser: Retained::into_super(browser),
        message_view: pinned_message,
        message,
        reveal,
        load,
    };
    ui.show_message("", false, false);
    ui
}

impl RestoreUi {
    /// Hides the browser and shows a message (with the given buttons).
    pub fn show_message(&self, text: &str, reveal: bool, load: bool) {
        self.browser.setHidden(true);
        self.message_view.setHidden(false);
        self.message.setStringValue(&NSString::from_str(text));
        // Not hidden (a hidden view in a stack loses its width constraint).
        self.reveal.setHidden(!reveal);
        self.load.setHidden(!load);
    }

    /// Fills the snapshot list (newest first) and shows the browser.
    pub fn set_snapshots(&self, labels: &[String], ids: Vec<String>) {
        self.popup.removeAllItems();
        for l in labels {
            self.popup.addItemWithTitle(&NSString::from_str(l));
        }
        *self.snapshot_ids.borrow_mut() = ids;
        self.show_tree(Tree::default());
        self.message_view.setHidden(true);
        self.browser.setHidden(false);
    }

    fn show_tree(&self, tree: Tree) {
        self.source.ivars().tree.replace(tree);
        self.outline.reloadData();
    }

    /// Empties the tree while another snapshot is being read.
    pub fn set_loading(&self) {
        self.show_tree(Tree::default());
        self.summary
            .setStringValue(&NSString::from_str(t("Открываю бэкап…")));
    }

    pub fn set_tree(&self, tree: Tree) {
        let (files, bytes) = tree.total();
        self.show_tree(tree);
        self.summary.setStringValue(&NSString::from_str(&tr!(
            "В бэкапе: {}, {}",
            crate::i18n::n_files(files),
            crate::i18n::size(bytes)
        )));
    }

    pub fn selected_snapshot(&self) -> Option<String> {
        let i = self.popup.indexOfSelectedItem();
        (i >= 0)
            .then(|| self.snapshot_ids.borrow().get(i as usize).cloned())
            .flatten()
    }

    /// Selected (path, is_dir) pairs, in display order.
    pub fn selection(&self) -> Vec<(String, bool)> {
        let set = self.outline.selectedRowIndexes();
        let tree = self.source.ivars().tree.borrow();
        let mut out = vec![];
        let mut i = set.firstIndex();
        while i < (isize::MAX as usize) {
            if let Some(item) = self.outline.itemAtRow(i as NSInteger) {
                let k = key_of(Some(&item));
                out.push((k.clone(), tree.is_dir(&k)));
            }
            i = set.indexGreaterThanIndex(i);
        }
        out
    }

    /// Expands or collapses the folder in the clicked row.
    pub fn toggle_clicked(&self) {
        let row = self.outline.clickedRow();
        if row < 0 {
            return;
        }
        if let Some(item) = self.outline.itemAtRow(row) {
            // SAFETY: `item` came from this outline view.
            unsafe {
                if self.outline.isItemExpanded(Some(&item)) {
                    self.outline.collapseItem(Some(&item));
                } else {
                    self.outline.expandItem(Some(&item));
                }
            }
        }
    }
}
