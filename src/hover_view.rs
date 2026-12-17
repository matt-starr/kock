use std::cell::RefCell;
use std::time::Duration;

use dispatch2::DispatchQueue;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSBackingStoreType, NSButton, NSCellImagePosition, NSColor, NSEvent, NSImage, NSImageScaling,
    NSLineBreakMode, NSMainMenuWindowLevel, NSPanel, NSTextAlignment, NSTrackingArea,
    NSTrackingAreaOptions, NSUserInterfaceItemIdentification, NSView, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use crate::taskbar::Slot;
use crate::{
    APPS_BUTTON, APPS_HOVER_SHADE, BUTTON_TARGET, BUTTONS, HOVER_SHADES, PANEL,
    SHOW_DESKTOP_BUTTON, SHOW_DESKTOP_HOVER_SHADE, previews, settings, taskbar,
};

const ROW_HEIGHT: f64 = 22.0;
const ROW_WIDTH: f64 = 220.0;
const ROW_PADDING: f64 = 4.0;

// The preview popup: one tile per window, a thumbnail with the title underneath, laid out in a
// grid that wraps before it would run off the side of the screen.
const TILE_WIDTH: f64 = 200.0;
const THUMB_HEIGHT: f64 = 120.0;
const TILE_TITLE_HEIGHT: f64 = 20.0;
const TILE_GAP: f64 = 8.0;
const TILE_PADDING: f64 = 8.0;

// The force-quit ✕ shown on whichever tile/row the pointer is over.
const CLOSE_SIZE: f64 = 20.0;
const CLOSE_INSET: f64 = 2.0;

// How long the popup survives the pointer leaving both it and its icon. Without it, moving
// diagonally from the icon towards a tile that isn't straight above it crosses a sliver of
// bar first and the popup vanishes; KDE's tooltips have the same kind of grace period.
const CLOSE_GRACE: Duration = Duration::from_millis(400);

struct Popup {
    // The `Slot::key` of the icon this popup belongs to, not a bundle id — an app running twice
    // has an icon (and its own window list) per instance, so the popup has to know which one it
    // was opened from.
    slot_key: String,
    panel: Retained<NSPanel>,
    // Captured once at popup-creation time — used by `maybe_close_popup` to tell "still
    // hovering the icon that opened this" apart from "moved on entirely", without
    // re-deriving it.
    icon_frame_screen: NSRect,
    // The preview tiles, each tagged with its window id, so a thumbnail that finishes capturing
    // after the popup opened can find the tile it belongs to. Empty for the plain title list.
    tiles: Vec<Retained<NSButton>>,
    // One per tile/row: the area (in the popup view's coordinates) that reveals it, and the
    // ✕ button itself.
    close_buttons: Vec<(NSRect, Retained<NSButton>)>,
}

thread_local! {
    // Also a `Slot::key`, same reason as `Popup::slot_key` — it's read straight off the hovered
    // button's identifier, which is what `render_windows` puts there.
    static HOVERED_KEY: RefCell<Option<String>> = const { RefCell::new(None) };
    static POPUP: RefCell<Option<Popup>> = const { RefCell::new(None) };
}

fn rect_contains(rect: NSRect, point: NSPoint) -> bool {
    point.x >= rect.origin.x
        && point.x <= rect.origin.x + rect.size.width
        && point.y >= rect.origin.y
        && point.y <= rect.origin.y + rect.size.height
}

pub fn is_hovered(slot_key: &str) -> bool {
    HOVERED_KEY.with(|h| h.borrow().as_deref() == Some(slot_key))
}

/// Called after every `render_windows` rebuild. An app that quits (or gets unpinned) mid-hover
/// tears down its button and tracking area without the pointer ever actually crossing out of
/// them, so AppKit never sends a real `mouseExited:` — this is what catches that case instead.
/// Keys rather than bundle ids, so one instance of an app quitting while its sibling keeps
/// running still counts as the hovered icon going away.
pub fn reconcile(valid_slot_keys: &[String]) {
    let stale = HOVERED_KEY.with(|h| match h.borrow().as_deref() {
        Some(key) => !valid_slot_keys.iter().any(|valid| valid == key),
        None => false,
    });
    if stale {
        HOVERED_KEY.with(|h| *h.borrow_mut() = None);
        close_popup();
    }
}

fn button_identifier(button: &NSButton) -> Option<String> {
    button.identifier().map(|s| s.to_string())
}

/// Shows or hides the icon's hover wash — the faint panel `render_windows` already built and
/// parked behind every button (see `HOVER_SHADES` there, which is index-aligned with
/// `BUTTONS`). Toggling an existing view's visibility, rather than restyling the button or
/// re-rendering the bar, is what keeps hover feedback instant and geometry-free: the icon
/// itself never changes size, which is what a bezel-based highlight did.
fn set_icon_hovered(slot_key: &str, hovered: bool) {
    BUTTONS.with(|b| {
        HOVER_SHADES.with(|s| {
            for (button, shade) in b.borrow().iter().zip(s.borrow().iter()) {
                if button_identifier(button).as_deref() == Some(slot_key) {
                    shade.setHidden(!hovered);
                }
            }
        })
    });
}

/// The Applications button gets the same wash, but its own storage — it's permanent, so it
/// isn't in the per-render `HOVER_SHADES` list, and it has no slot key to be found by.
fn set_apps_hovered(hovered: bool) {
    APPS_HOVER_SHADE.with(|s| {
        if let Some(shade) = s.borrow().as_ref() {
            shade.setHidden(!hovered);
        }
    });
}

fn is_apps_button(button: &NSButton) -> bool {
    APPS_BUTTON.with(|b| b.borrow().as_deref().is_some_and(|apps| apps == button))
}

fn set_show_desktop_hovered(hovered: bool) {
    SHOW_DESKTOP_HOVER_SHADE.with(|s| {
        if let Some(shade) = s.borrow().as_ref() {
            shade.setHidden(!hovered);
        }
    });
}

fn is_show_desktop_button(button: &NSButton) -> bool {
    SHOW_DESKTOP_BUTTON.with(|b| b.borrow().as_deref().is_some_and(|btn| btn == button))
}

pub fn close_popup() {
    POPUP.with(|p| {
        if let Some(popup) = p.borrow_mut().take() {
            popup.panel.orderOut(None);
        }
    });
}

/// Shared by both the icon's and the popup's own `mouseExited:` — either can be the region
/// the pointer just left. Closes after `CLOSE_GRACE` unless by then the pointer is back over
/// the icon or the popup. Overlapping checks are harmless: each just re-reads the pointer.
fn maybe_close_popup() {
    let _ = DispatchQueue::main().after(
        CLOSE_GRACE
            .try_into()
            .expect("grace period fits in a DispatchTime delta"),
        close_popup_unless_hovered,
    );
}

fn close_popup_unless_hovered() {
    let should_close = POPUP.with(|p| match p.borrow().as_ref() {
        Some(popup) => {
            let location = NSEvent::mouseLocation();
            !(rect_contains(popup.panel.frame(), location)
                || rect_contains(popup.icon_frame_screen, location))
        }
        None => false,
    });
    if should_close {
        close_popup();
    }
}

define_class!(
    // SAFETY: NSView has no subclassing requirements beyond what's overridden here, and
    // HoverContentView doesn't implement Drop, so no `dealloc` override is needed.
    #[unsafe(super(NSView))]
    #[name = "KockHoverContentView"]
    pub struct HoverContentView;

    impl HoverContentView {
        // Fired by the per-icon tracking areas `render_windows` adds and removes every
        // redraw — all owned by this view regardless of which icon's rect triggered them,
        // so `hitTest` re-derives which one at the moment of the event rather than threading
        // per-icon identity through NSTrackingArea's userInfo.
        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            self.icon_entered(event);
        }

        // Icons don't overlap, so at any moment at most one is "entered" — the icon being
        // exited is whatever's in HOVERED_KEY, not something re-derived from `hitTest` (the
        // pointer is already outside the icon's rect by the time this fires, so hitTest
        // wouldn't find it anyway).
        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            if let Some(slot_key) = HOVERED_KEY.with(|h| h.borrow_mut().take()) {
                set_icon_hovered(&slot_key, false);
            }
            // Unconditional rather than tracked: the Applications button is the one region
            // whose hover state isn't a slot key, and clearing an already-clear wash costs a
            // single `setHidden`.
            set_apps_hovered(false);
            set_show_desktop_hovered(false);
            crate::show_desktop::peek_end();
            maybe_close_popup();
        }
    }
);

impl HoverContentView {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }

    fn icon_entered(&self, event: &NSEvent) {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        let Some(view) = self.hitTest(point) else {
            return;
        };
        let Some(button) = view.downcast_ref::<NSButton>() else {
            return;
        };
        // The Applications button shades like any other icon, but stops there — it stands for
        // the app list, not for a running app with windows to pick between, so there's no
        // hover popup to open and nothing to remember in HOVERED_KEY.
        if is_apps_button(button) {
            set_apps_hovered(true);
            return;
        }
        if is_show_desktop_button(button) {
            set_show_desktop_hovered(true);
            crate::show_desktop::peek_start();
            return;
        }
        let Some(slot_key) = button_identifier(button) else {
            return;
        };

        HOVERED_KEY.with(|h| *h.borrow_mut() = Some(slot_key.clone()));
        set_icon_hovered(&slot_key, true);
        show_or_update_popup(&slot_key, button);
    }
}

define_class!(
    // Exists purely to notice when the pointer leaves the popup — see `maybe_close_popup`.
    #[unsafe(super(NSView))]
    #[name = "KockHoverPopupView"]
    struct HoverPopupView;

    impl HoverPopupView {
        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            show_close_button_at(None);
            maybe_close_popup();
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            self.track(event);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.track(event);
        }
    }
);

impl HoverPopupView {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }

    fn track(&self, event: &NSEvent) {
        show_close_button_at(Some(
            self.convertPoint_fromView(event.locationInWindow(), None),
        ));
    }
}

/// Reveals the ✕ of the tile/row under `point` (popup view coordinates) and hides the rest.
fn show_close_button_at(point: Option<NSPoint>) {
    POPUP.with(|p| {
        if let Some(popup) = p.borrow().as_ref() {
            for (area, button) in &popup.close_buttons {
                let over = point.is_some_and(|point| rect_contains(*area, point));
                button.setHidden(!over);
            }
        }
    });
}

/// A hidden ✕ in the top-right corner of `area` that force quits the app owning `window_id`.
fn add_close_button(
    view: &NSView,
    area: NSRect,
    window_id: u32,
    target: Option<&AnyObject>,
    mtm: MainThreadMarker,
) -> (NSRect, Retained<NSButton>) {
    let rect = NSRect::new(
        NSPoint::new(
            area.origin.x + area.size.width - CLOSE_SIZE - CLOSE_INSET,
            area.origin.y + area.size.height - CLOSE_SIZE - CLOSE_INSET,
        ),
        NSSize::new(CLOSE_SIZE, CLOSE_SIZE),
    );
    let button = NSButton::initWithFrame(NSButton::alloc(mtm), rect);
    button.setBordered(false);
    button.setImagePosition(NSCellImagePosition::ImageOnly);
    button.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    let description = NSString::from_str("Force quit");
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str("xmark.circle.fill"),
        Some(&description),
    );
    button.setImage(image.as_deref());
    button.setContentTintColor(Some(&NSColor::systemRedColor()));
    button.setToolTip(Some(&NSString::from_str("Force quit this app")));
    button.setTag(window_id as isize);
    if let Some(target) = target {
        unsafe { button.setTarget(Some(target)) };
        unsafe { button.setAction(Some(sel!(forceQuitWindow:))) };
    }
    button.setHidden(true);
    view.addSubview(&button);
    (area, button)
}

fn show_or_update_popup(slot_key: &str, button: &NSButton) {
    let already_showing =
        POPUP.with(|p| p.borrow().as_ref().map(|popup| popup.slot_key.as_str()) == Some(slot_key));
    if already_showing {
        return;
    }
    close_popup();

    // Resolved by key, so an app running twice lists only the windows of the instance being
    // hovered.
    let Some(slot) = taskbar::slot_for_key(slot_key) else {
        return;
    };
    let previews = settings::current().window_previews;
    // A pinned app that isn't running has no windows to show either way. As a plain title
    // list, a single window has nothing to choose between either — a click on the icon
    // already does the right thing — but its preview is still worth seeing.
    if slot.windows.len() < if previews { 1 } else { 2 } {
        return;
    }

    let Some(main_panel) = PANEL.with(|p| p.borrow().clone()) else {
        return;
    };
    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    let icon_frame_screen = main_panel.convertRectToScreen(button.frame());
    let bar_frame = main_panel.frame();

    let (columns, rows) = preview_grid(slot.windows.len(), bar_frame.size.width);
    let size = if previews {
        NSSize::new(
            columns as f64 * (TILE_WIDTH + TILE_GAP) - TILE_GAP + TILE_PADDING * 2.0,
            rows as f64 * (THUMB_HEIGHT + TILE_TITLE_HEIGHT + TILE_GAP) - TILE_GAP
                + TILE_PADDING * 2.0,
        )
    } else {
        NSSize::new(
            ROW_WIDTH,
            slot.windows.len() as f64 * ROW_HEIGHT + ROW_PADDING * 2.0,
        )
    };
    // Lined up with the icon, but pulled back left where that would run past the screen's
    // right edge — which a wide preview grid easily does from an icon near the clock.
    let bar_right = bar_frame.origin.x + bar_frame.size.width;
    let x = icon_frame_screen
        .origin
        .x
        .min(bar_right - size.width)
        .max(bar_frame.origin.x);
    let panel_frame = NSRect::new(
        NSPoint::new(
            x,
            icon_frame_screen.origin.y + icon_frame_screen.size.height,
        ),
        size,
    );

    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let popup_panel: Retained<NSPanel> = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        panel_frame,
        style,
        NSBackingStoreType::Buffered,
        false,
    );
    popup_panel.setLevel(NSMainMenuWindowLevel);
    popup_panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    popup_panel.setHidesOnDeactivate(false);
    unsafe { popup_panel.setReleasedWhenClosed(false) };

    let popup_view = HoverPopupView::new(mtm);
    popup_panel.setContentView(Some(&popup_view));

    let target = BUTTON_TARGET.with(|t| t.borrow().clone());
    let target: Option<&AnyObject> = target.as_deref().map(|t| t.as_ref());
    let (tiles, close_buttons) = if previews {
        add_preview_tiles(&popup_view, &slot, columns, target, mtm)
    } else {
        (Vec::new(), add_title_rows(&popup_view, &slot, target, mtm))
    };

    let tracking_area = unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            popup_view.bounds(),
            NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::MouseMoved
                | NSTrackingAreaOptions::ActiveAlways,
            Some(&popup_view),
            None,
        )
    };
    popup_view.addTrackingArea(&tracking_area);

    popup_panel.orderFrontRegardless();

    POPUP.with(|p| {
        *p.borrow_mut() = Some(Popup {
            slot_key: slot_key.to_string(),
            panel: popup_panel,
            icon_frame_screen,
            tiles,
            close_buttons,
        })
    });

    if previews {
        let window_ids = slot.windows.iter().map(|w| w.window_id).collect();
        previews::capture(
            window_ids,
            NSSize::new(TILE_WIDTH, THUMB_HEIGHT),
            thumbnail_ready,
        );
    }
}

/// As many columns as fit across the screen, then as many rows as that takes.
fn preview_grid(tile_count: usize, screen_width: f64) -> (usize, usize) {
    let fit = ((screen_width - TILE_PADDING * 2.0 + TILE_GAP) / (TILE_WIDTH + TILE_GAP)) as usize;
    let columns = tile_count.min(fit.max(1));
    (columns, tile_count.div_ceil(columns))
}

/// Raises this exact window, unlike the icon's own identifier which holds a bundle id — see
/// button_target.rs's `raiseWindow:`.
fn wire_raise(button: &NSButton, window_id: u32, target: Option<&AnyObject>) {
    button.setTag(window_id as isize);
    if let Some(target) = target {
        unsafe { button.setTarget(Some(target)) };
        unsafe { button.setAction(Some(sel!(raiseWindow:))) };
    }
}

fn add_title_rows(
    view: &NSView,
    slot: &Slot,
    target: Option<&AnyObject>,
    mtm: MainThreadMarker,
) -> Vec<(NSRect, Retained<NSButton>)> {
    let row_count = slot.windows.len();
    let mut close_buttons = Vec::new();
    for (i, window) in slot.windows.iter().enumerate() {
        let y = (row_count - 1 - i) as f64 * ROW_HEIGHT + ROW_PADDING;
        let area = NSRect::new(
            NSPoint::new(ROW_PADDING, y),
            NSSize::new(ROW_WIDTH - ROW_PADDING * 2.0, ROW_HEIGHT),
        );
        // The title stops short of the ✕ so the two never overlap.
        let mut rect = area;
        rect.size.width -= CLOSE_SIZE + CLOSE_INSET;
        let row = NSButton::initWithFrame(NSButton::alloc(mtm), rect);
        row.setBordered(false);
        row.setAlignment(NSTextAlignment::Left);
        row.setTitle(&NSString::from_str(&window.title));
        wire_raise(&row, window.window_id, target);
        view.addSubview(&row);
        close_buttons.push(add_close_button(view, area, window.window_id, target, mtm));
    }
    close_buttons
}

fn add_preview_tiles(
    view: &NSView,
    slot: &Slot,
    columns: usize,
    target: Option<&AnyObject>,
    mtm: MainThreadMarker,
) -> (Vec<Retained<NSButton>>, Vec<(NSRect, Retained<NSButton>)>) {
    let rows = slot.windows.len().div_ceil(columns);
    let tile_height = THUMB_HEIGHT + TILE_TITLE_HEIGHT;
    // Shown until a fresh capture lands: the last thumbnail if there is one, else the app's
    // icon — which is also all a window gets when Screen Recording hasn't been granted.
    let icon = taskbar::icon_for(slot);
    let mut tiles = Vec::new();
    let mut close_buttons = Vec::new();
    for (i, window) in slot.windows.iter().enumerate() {
        let (row, column) = (i / columns, i % columns);
        let rect = NSRect::new(
            NSPoint::new(
                TILE_PADDING + column as f64 * (TILE_WIDTH + TILE_GAP),
                TILE_PADDING + (rows - 1 - row) as f64 * (tile_height + TILE_GAP),
            ),
            NSSize::new(TILE_WIDTH, tile_height),
        );
        let tile = NSButton::initWithFrame(NSButton::alloc(mtm), rect);
        tile.setBordered(false);
        tile.setImagePosition(NSCellImagePosition::ImageAbove);
        tile.setImageScaling(NSImageScaling::ScaleProportionallyDown);
        tile.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        tile.setTitle(&NSString::from_str(&window.title));
        tile.setToolTip(Some(&NSString::from_str(&window.title)));
        let image: Option<Retained<NSImage>> =
            previews::cached(window.window_id).or_else(|| icon.clone());
        tile.setImage(image.as_deref());
        wire_raise(&tile, window.window_id, target);
        view.addSubview(&tile);
        tiles.push(tile);
        close_buttons.push(add_close_button(view, rect, window.window_id, target, mtm));
    }
    (tiles, close_buttons)
}

/// Where `previews::capture` delivers each thumbnail. The popup may have closed, or moved on to
/// another icon, by the time one arrives — then there's no tile with that id, and it's simply
/// dropped (it's in the cache for next time regardless).
fn thumbnail_ready(window_id: u32, image: Retained<NSImage>) {
    POPUP.with(|p| {
        let popup = p.borrow();
        let Some(popup) = popup.as_ref() else {
            return;
        };
        for tile in &popup.tiles {
            if tile.tag() as u32 == window_id {
                tile.setImage(Some(&image));
            }
        }
    });
}
