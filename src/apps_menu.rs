use std::cell::RefCell;
use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSBackingStoreType, NSBorderType, NSBox,
    NSBoxType, NSButton, NSCellImagePosition, NSColor, NSControl,
    NSControlTextDidChangeNotification, NSControlTextEditingDelegate, NSFont, NSImage,
    NSImageScaling, NSLineBreakMode, NSMainMenuWindowLevel, NSPanel, NSRunningApplication,
    NSScrollView, NSScrollerStyle, NSSearchField, NSSearchFieldDelegate, NSTextFieldDelegate,
    NSTextView, NSUserInterfaceItemIdentification, NSView, NSVisualEffectBlendingMode,
    NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView, NSWindowCollectionBehavior,
    NSWindowDidResignKeyNotification, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};

use crate::apps::{self, InstalledApp};
use crate::{BUTTON_TARGET, taskbar};

// KDE Kickoff-style: a search field pinned above a scrollable icon grid, instead of the flat
// alphabetical `NSMenu` this replaces — that couldn't host a live-filtered grid at all (menu
// items don't do arbitrary layout well, and embedding a text field in one is unreliable).
const PANEL_WIDTH: f64 = 440.0;
const PANEL_PADDING: f64 = 14.0;
const SEARCH_HEIGHT: f64 = 28.0;
const GRID_COLUMNS: usize = 5;
// Reserved on the right of the grid for the vertical scrollbar — without it, the rightmost
// column's cells (icon + title) sat right at the scroll view's edge and the scrollbar
// (legacy style now, so it's always visible rather than a transient overlay) drew straight
// over their titles.
const SCROLLBAR_GUTTER: f64 = 14.0;
const CELL_WIDTH: f64 =
    (PANEL_WIDTH - PANEL_PADDING * 2.0 - SCROLLBAR_GUTTER) / GRID_COLUMNS as f64;
const CELL_HEIGHT: f64 = 86.0;
const CELL_PADDING: f64 = 5.0;
const CELL_FONT_SIZE: f64 = 11.0;
const VISIBLE_ROWS: usize = 4;
const SCROLL_HEIGHT: f64 = CELL_HEIGHT * VISIBLE_ROWS as f64;
const PANEL_HEIGHT: f64 = PANEL_PADDING * 3.0 + SEARCH_HEIGHT + SCROLL_HEIGHT;

struct MenuState {
    panel: Retained<AppsMenuPanel>,
    blur: Retained<NSVisualEffectView>,
    tint: Retained<NSBox>,
    grid_view: Retained<AppsGridView>,
    scroll_view: Retained<NSScrollView>,
    search_field: Retained<AppsSearchField>,
    all_apps: Vec<InstalledApp>,
    cell_buttons: RefCell<Vec<Retained<NSButton>>>,
    // Both scoped to this exact panel/field instance (object-filtered on registration), so
    // each `show()` needs its own pair removed in `close()` — unlike the process-lifetime
    // observers elsewhere (screen params, workspace launch/terminate), these would otherwise
    // leak one registration per menu open/close cycle.
    search_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    resign_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    // Whatever app was frontmost right before we activated ourselves — restored on close so
    // keyboard focus lands back where the user actually was, instead of stranding it on
    // kock (which has no visible window or menu bar of its own to hand it back from).
    previous_app: Option<Retained<NSRunningApplication>>,
}

thread_local! {
    static MENU: RefCell<Option<MenuState>> = const { RefCell::new(None) };
}

pub(crate) fn apply_opacity() {
    let opacity = crate::settings::current().calendar_opacity;
    MENU.with(|m| {
        if let Some(state) = m.borrow().as_ref() {
            state.blur.setAlphaValue((opacity * 2.0).min(1.0));
            state.tint.setAlphaValue((opacity * 2.0 - 1.0).max(0.0));
        }
    });
}

pub fn is_open() -> bool {
    MENU.with(|m| m.borrow().is_some())
}

pub fn close() {
    close_internal(true);
}

/// Same teardown as `close`, but skips restoring `previous_app` — used when the menu is
/// closing because the user picked an app to raise/launch, which activates its own target
/// right after this returns. Restoring `previous_app` first was a real bug, not just wasted
/// work: two `activateWithOptions` calls in the same instant, one right after the other, can
/// have the second one silently ignored by the system, which is exactly why picking an
/// already-running app from the grid sometimes failed to actually bring it forward.
pub(crate) fn close_for_launch() {
    close_internal(false);
}

fn close_internal(restore_previous_app: bool) {
    if let Some(state) = MENU.with(|m| m.borrow_mut().take()) {
        let center = NSNotificationCenter::defaultCenter();
        unsafe {
            center.removeObserver(state.search_observer.as_ref());
            center.removeObserver(state.resign_observer.as_ref());
        }
        state.panel.orderOut(None);
        if !restore_previous_app {
            return;
        }
        if let Some(previous_app) = state.previous_app.filter(|app| !app.isTerminated()) {
            previous_app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
        }
    }
}

/// A deliberate click on the permanent Applications button — same toggle convention as any
/// other menu button (click again to dismiss) rather than requiring Escape or a stray click.
pub fn show(_button: &NSButton) {
    if is_open() {
        close();
        return;
    }

    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    // Captured before we activate ourselves below, while it still reflects whichever real app
    // the user was in — the main bar's own panel is a `NonactivatingPanel`, so the click that
    // triggers this never changes it first.
    let previous_app = NSWorkspace::sharedWorkspace().frontmostApplication();
    let Some(main_panel) = crate::PANEL.with(|p| p.borrow().clone()) else {
        return;
    };
    let bar_frame = main_panel.frame();

    // Flush with the screen's bottom-left corner, sitting directly on top of the bar.
    let panel_frame = NSRect::new(
        NSPoint::new(bar_frame.origin.x, bar_frame.origin.y + crate::BAR_HEIGHT),
        NSSize::new(PANEL_WIDTH, PANEL_HEIGHT),
    );

    // Borderless but *not* `NonactivatingPanel` (unlike the main bar and the hover popup) —
    // this one needs to actually become key so the search field can take keyboard input.
    let style = NSWindowStyleMask::Borderless;
    let panel = AppsMenuPanel::new(mtm, panel_frame, style);
    panel.setLevel(NSMainMenuWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    panel.setHidesOnDeactivate(false);
    unsafe { panel.setReleasedWhenClosed(false) };

    // Same frosted-glass translucency as the bar and calendar popup.
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(false);

    let bounds = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(PANEL_WIDTH, PANEL_HEIGHT),
    );
    let content_view = NSView::initWithFrame(NSView::alloc(mtm), bounds);
    panel.setContentView(Some(&content_view));

    let opacity = crate::settings::current().calendar_opacity;

    let blur = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), bounds);
    blur.setMaterial(NSVisualEffectMaterial::HUDWindow);
    blur.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    blur.setState(NSVisualEffectState::Active);
    blur.setAlphaValue((opacity * 2.0).min(1.0));
    content_view.addSubview(&blur);

    let tint = NSBox::initWithFrame(NSBox::alloc(mtm), bounds);
    tint.setBoxType(NSBoxType::Custom);
    tint.setBorderWidth(0.0);
    tint.setCornerRadius(0.0);
    tint.setFillColor(&NSColor::windowBackgroundColor());
    tint.setAlphaValue((opacity * 2.0 - 1.0).max(0.0));
    content_view.addSubview(&tint);

    let search_field = AppsSearchField::new(mtm);
    search_field.setFrame(NSRect::new(
        NSPoint::new(PANEL_PADDING, PANEL_HEIGHT - PANEL_PADDING - SEARCH_HEIGHT),
        NSSize::new(PANEL_WIDTH - PANEL_PADDING * 2.0, SEARCH_HEIGHT),
    ));
    search_field.setPlaceholderString(Some(&NSString::from_str("Search apps…")));
    // `NSSearchField`'s own action-sending (via target/action, even with
    // `sendsWholeSearchString` set) turned out to still fire on its own in some editing states
    // — notably backspacing the field back to empty — not just on an actual Return press. The
    // delegate hook below intercepts Return directly at the editing-command level instead,
    // sidestepping the field's own action semantics entirely.
    let delegate = ProtocolObject::from_ref(&*search_field);
    unsafe { search_field.setDelegate(Some(delegate)) };
    content_view.addSubview(&search_field);

    let scroll_rect = NSRect::new(
        NSPoint::new(PANEL_PADDING, PANEL_PADDING),
        NSSize::new(PANEL_WIDTH - PANEL_PADDING * 2.0, SCROLL_HEIGHT),
    );
    let scroll_view = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), scroll_rect);
    scroll_view.setHasVerticalScroller(true);
    scroll_view.setHasHorizontalScroller(false);
    scroll_view.setDrawsBackground(false);
    scroll_view.setBorderType(NSBorderType::NoBorder);
    // Legacy (not overlay) so the scrollbar always occupies its own space rather than floating
    // transiently over content — paired with `SCROLLBAR_GUTTER` above so that space is to the
    // right of every column, not on top of the last one.
    scroll_view.setScrollerStyle(NSScrollerStyle::Legacy);

    let grid_view = AppsGridView::new(mtm);
    grid_view.setFrame(NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(scroll_rect.size.width - SCROLLBAR_GUTTER, SCROLL_HEIGHT),
    ));
    scroll_view.setDocumentView(Some(&grid_view));
    content_view.addSubview(&scroll_view);

    // A panel being "key" isn't enough on its own for the search field to actually receive
    // keystrokes — kock runs with `NSApplicationActivationPolicy::Accessory` and is never
    // the active application otherwise (that's what keeps the main bar from stealing focus),
    // so without this, keyboard input kept going to whichever app really was active.
    //
    // Deliberately the older `activateIgnoringOtherApps`, not the modern `activate` — `activate`
    // is documented to allow the system to decline the request, and that's exactly what was
    // happening when this was opened via the Option-tap global hotkey (routed through a
    // `CGEventTap` callback dispatched onto the main queue) even though a real button click,
    // landing here through completely normal AppKit event dispatch, worked fine every time.
    // `activateIgnoringOtherApps` has no such opt-out, so it activates unconditionally
    // regardless of how this code path was reached.
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    panel.orderFrontRegardless();
    panel.makeKeyWindow();
    panel.makeFirstResponder(Some(&search_field));

    let search_observer = subscribe_search_notifications(&search_field);
    let resign_observer = subscribe_resign_notifications(&panel);

    let state = MenuState {
        panel,
        blur,
        tint,
        grid_view,
        scroll_view,
        search_field,
        all_apps: apps::installed_apps(),
        cell_buttons: RefCell::new(Vec::new()),
        search_observer,
        resign_observer,
        previous_app,
    };
    rebuild_grid(mtm, &state);

    MENU.with(|m| *m.borrow_mut() = Some(state));
}

fn subscribe_search_notifications(
    search_field: &AppsSearchField,
) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    let center = NSNotificationCenter::defaultCenter();
    let block = RcBlock::new(move |_note: NonNull<NSNotification>| {
        let mtm = MainThreadMarker::new().expect("must run on the main thread");
        MENU.with(|m| {
            if let Some(state) = m.borrow().as_ref() {
                rebuild_grid(mtm, state);
            }
        });
    });
    unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSControlTextDidChangeNotification),
            Some(search_field),
            None,
            &block,
        )
    }
}

fn subscribe_resign_notifications(
    panel: &AppsMenuPanel,
) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    let center = NSNotificationCenter::defaultCenter();
    // Covers "clicked somewhere else entirely" — the menu's own buttons never trigger this,
    // since clicking inside the still-key panel doesn't resign it.
    let block = RcBlock::new(move |_note: NonNull<NSNotification>| {
        close();
    });
    unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSWindowDidResignKeyNotification),
            Some(panel),
            None,
            &block,
        )
    }
}

// Deliberately delegated rather than re-deriving the icon here: `taskbar` is where the
// legacy-.icns-vs-system-icon decision lives (see `bundle_icon` there), and a second lookup
// path in this file would silently reintroduce the white-plated icons here even after the bar
// itself stopped drawing them.
fn icon_for(bundle_id: &str) -> Option<Retained<NSImage>> {
    taskbar::icon_for_bundle_id(bundle_id)
}

fn make_cell(
    mtm: MainThreadMarker,
    app: &InstalledApp,
    frame: NSRect,
    target: Option<&Retained<crate::button_target::ButtonTarget>>,
) -> Retained<NSButton> {
    let button = NSButton::initWithFrame(NSButton::alloc(mtm), frame);
    button.setBordered(false);
    button.setImagePosition(NSCellImagePosition::ImageAbove);
    button.setImageScaling(NSImageScaling::ScaleProportionallyDown);
    // Keep titles on one truncated line so long app names don't wrap onto multiple lines and
    // squeeze the icon smaller to make room.
    button.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    button.setFont(Some(&NSFont::systemFontOfSize(CELL_FONT_SIZE)));
    button.setTitle(&NSString::from_str(&app.name));
    button.setToolTip(Some(&NSString::from_str(&app.name)));
    if let Some(icon) = icon_for(&app.bundle_id) {
        button.setImage(Some(&icon));
    }
    button.setIdentifier(Some(&NSString::from_str(&app.bundle_id)));
    if let Some(target) = target {
        unsafe { button.setTarget(Some(target)) };
        unsafe { button.setAction(Some(sel!(launchGridApp:))) };
    }
    button
}

fn rebuild_grid(mtm: MainThreadMarker, state: &MenuState) {
    for button in state.cell_buttons.borrow_mut().drain(..) {
        button.removeFromSuperview();
    }

    let query = state.search_field.stringValue().to_string().to_lowercase();
    let filtered: Vec<&InstalledApp> = state
        .all_apps
        .iter()
        .filter(|app| query.is_empty() || app.name.to_lowercase().contains(&query))
        .collect();

    let target = BUTTON_TARGET.with(|t| t.borrow().clone());
    for (i, app) in filtered.iter().enumerate() {
        let col = i % GRID_COLUMNS;
        let row = i / GRID_COLUMNS;
        let cell_rect = NSRect::new(
            NSPoint::new(
                col as f64 * CELL_WIDTH + CELL_PADDING,
                row as f64 * CELL_HEIGHT + CELL_PADDING,
            ),
            NSSize::new(
                CELL_WIDTH - CELL_PADDING * 2.0,
                CELL_HEIGHT - CELL_PADDING * 2.0,
            ),
        );
        let button = make_cell(mtm, app, cell_rect, target.as_ref());
        state.grid_view.addSubview(&button);
        state.cell_buttons.borrow_mut().push(button);
    }

    let rows = filtered.len().div_ceil(GRID_COLUMNS).max(VISIBLE_ROWS);
    let mut doc_frame = state.grid_view.frame();
    doc_frame.size.height = rows as f64 * CELL_HEIGHT;
    state.grid_view.setFrame(doc_frame);

    let clip_view = state.scroll_view.contentView();
    clip_view.scrollToPoint(NSPoint::new(0.0, 0.0));
    state.scroll_view.reflectScrolledClipView(&clip_view);
}

// `cell_buttons` is populated in the same order as the filtered results `rebuild_grid` just
// laid out, so the first one *is* the top search result — no separate bundle-id lookup needed.
// Going through `performClick` (rather than reading its identifier and launching directly)
// means Enter launches exactly the way clicking that same cell would, including closing the
// menu via `launchGridApp:`.
pub(crate) fn launch_first_result() {
    // `performClick` below ends up calling back into `close()`, which needs its own mutable
    // borrow of `MENU` — so the button has to be cloned (a cheap `Retained` refcount bump) and
    // this borrow dropped *before* clicking it, not held across the call. Holding it here was
    // an instant `BorrowMutError` panic the moment Enter was pressed.
    let button = MENU.with(|m| {
        m.borrow()
            .as_ref()
            .and_then(|state| state.cell_buttons.borrow().first().cloned())
    });
    if let Some(button) = button {
        unsafe { button.performClick(None) };
    }
}

define_class!(
    // SAFETY: NSPanel has no subclassing requirements beyond what's overridden here, and
    // AppsMenuPanel doesn't implement Drop, so no `dealloc` override is needed.
    #[unsafe(super(NSPanel))]
    #[name = "BarProtoAppsMenuPanel"]
    struct AppsMenuPanel;

    impl AppsMenuPanel {
        // A plain borderless `NSPanel` doesn't reliably return YES from this on its own — and
        // without it, the panel never actually becomes key, which silently breaks both the
        // search field (no real keyboard input reaches it) and the click-outside dismissal
        // (it never resigns key because it was never key to begin with).
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }
    }
);

impl AppsMenuPanel {
    fn new(mtm: MainThreadMarker, frame: NSRect, style: NSWindowStyleMask) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe {
            msg_send![
                super(this),
                initWithContentRect: frame,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        }
    }
}

define_class!(
    // SAFETY: NSSearchField has no subclassing requirements beyond what's overridden here, and
    // AppsSearchField doesn't implement Drop, so no `dealloc` override is needed.
    #[unsafe(super(NSSearchField))]
    #[name = "BarProtoAppsSearchField"]
    struct AppsSearchField;

    impl AppsSearchField {
        // Escape, while the field is being edited, reaches the responder chain as
        // `cancelOperation:` (standard `DefaultKeyBinding.dict` behavior) rather than a raw
        // key event on this field itself — overriding it here is what lets Escape close the
        // menu instead of just clearing the field or doing nothing.
        #[unsafe(method(cancelOperation:))]
        fn cancel_operation(&self, _sender: &AnyObject) {
            close();
        }
    }

    // Set as its own field editor delegate in `show()` — this is the actual, precise hook for
    // "the user pressed Return", unlike `NSSearchField`'s built-in action-sending (which also
    // fires on its own while merely editing/deleting text, not just on Return; see the comment
    // where `setDelegate` is called).
    unsafe impl NSControlTextEditingDelegate for AppsSearchField {
        #[unsafe(method(control:textView:doCommandBySelector:))]
        unsafe fn control_text_view_do_command_by_selector(
            &self,
            _control: &NSControl,
            _text_view: &NSTextView,
            command_selector: Sel,
        ) -> bool {
            if command_selector == sel!(insertNewline:) {
                launch_first_result();
                true
            } else {
                false
            }
        }
    }

    unsafe impl NSTextFieldDelegate for AppsSearchField {}

    unsafe impl NSSearchFieldDelegate for AppsSearchField {}

    unsafe impl NSObjectProtocol for AppsSearchField {}
);

impl AppsSearchField {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    // SAFETY: NSView has no subclassing requirements beyond what's overridden here, and
    // AppsGridView doesn't implement Drop, so no `dealloc` override is needed.
    #[unsafe(super(NSView))]
    #[name = "BarProtoAppsGridView"]
    struct AppsGridView;

    impl AppsGridView {
        // Flipped so row 0 sits at the top of the scroll view and later rows grow downward —
        // matches how the search results read, and means `rebuild_grid` never has to know the
        // total document height up front to place a row correctly.
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl AppsGridView {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}
