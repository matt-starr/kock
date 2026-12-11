use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use accessibility_sys::AXUIElementRef;
use core_foundation_sys::base::{CFRetain, CFTypeRef};
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplicationActivationPolicy, NSScreen, NSWorkspace};
use objc2_core_foundation::{CGPoint, CGSize};
use objc2_core_graphics::{CGDisplayBounds, CGMainDisplayID};

use crate::{ax, model};

// `AXUIElementRef` is a raw pointer, so it isn't `Send` by default — but the whole point of
// `model::run_on_ax_queue` is that only one queue ever touches AX elements at a time, so
// handing one across to it is exactly as safe as the existing pattern of moving a
// `pid`/`window_id` over to that same queue elsewhere in this codebase.
struct SendableElement(AXUIElementRef);
unsafe impl Send for SendableElement {}

/// Corrects a *tiled* window whose frame overlaps the bar's strip at the bottom of the
/// screen — macOS's native edge-tiling gesture (drag to the top/side to fill the screen/half
/// the screen), the green button's tile options, and the Window menu's Fill all run down to
/// the screen's bottom edge, since the auto-hidden Dock reserves nothing there. A window that
/// was merely dragged or resized partly under the bar is left alone: AX reports the same
/// notification either way, so it's told apart by its frame (see `is_tiled`) instead.
///
/// Can't do better than "react after the fact": the native tiling gesture's own size
/// calculation happens inside WindowServer, entirely private and not observable mid-drag, so
/// there's an unavoidable brief flash — the window fills the full height, then immediately
/// shrinks to clear the bar — rather than the instant, seamless clip the real Dock gets.
pub fn maybe_correct(element: AXUIElementRef) {
    // Only valid for the calling observer callback's duration; this retain is what lets the
    // correction run asynchronously on the AX queue instead of blocking that callback (which
    // fires on the main thread) on IPC into another process.
    unsafe { CFRetain(element as CFTypeRef) };
    let element = SendableElement(element);
    model::run_on_ax_queue(move || {
        // `let element = element;` forces capturing the whole `SendableElement` (and its
        // `unsafe impl Send`) rather than 2021-edition disjoint closure capture reaching
        // straight through to the non-`Send` raw pointer field, which is what happens if
        // only `element.0` ever appears in this body.
        let element = element;
        correct(element.0);
        ax::release_window(element.0);
    });
}

/// Re-checks every open window against the bar's current position, rather than waiting for
/// the next AX move/resize notification on each one. `maybe_correct` alone only fires from
/// per-window AX notifications, but switching which display is main — connecting/disconnecting
/// a monitor, or just toggling the laptop screen vs. an external one — moves the bar without
/// necessarily moving any window from the app's own point of view, so no such notification
/// ever fires for windows that were already sitting still. Call this alongside `relayout()`
/// whenever the screen configuration changes so previously-correct windows don't stay stuck
/// under the bar's new position.
pub fn recheck_all() {
    model::run_on_ax_queue(|| {
        for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
            if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
                continue;
            }
            for window in ax::windows_for_pid(app.processIdentifier()) {
                correct(window);
                ax::release_window(window);
            }
        }
    });
}

// The bar only exists on the main display, so a window that's actually sitting on a secondary
// monitor must never be corrected — even though every display shares one global CG coordinate
// space, and a secondary monitor's own top-half-tile position can easily fall inside the same
// y-range the main display's bar strip occupies. Judged by center point rather than the
// top-left corner, so a window that's mostly on one display but overlaps the seam still reads
// as belonging to it.
fn on_main_display(position: CGPoint, size: CGSize) -> bool {
    let main_bounds = CGDisplayBounds(CGMainDisplayID());
    let center_x = position.x + size.width / 2.0;
    let center_y = position.y + size.height / 2.0;
    center_x >= main_bounds.origin.x
        && center_x <= main_bounds.origin.x + main_bounds.size.width
        && center_y >= main_bounds.origin.y
        && center_y <= main_bounds.origin.y + main_bounds.size.height
}

// macOS's tiles sit inset by a few points when "Tiled windows have margins" is on, and edges
// shared between two tiles split the margin, so every edge is matched with this much slack.
const TILE_TOLERANCE: f64 = 24.0;

// The menu bar's height on the main display, as f64 bits. Read on the AX queue, but it can
// only be measured through `NSScreen` on the main thread — see `update_menu_bar_height`.
static MENU_BAR_HEIGHT: AtomicU64 = AtomicU64::new(0);

/// Re-measures the menu bar for `is_tiled`. Call at startup and whenever the screen
/// configuration changes, before the `recheck_all` that follows.
pub fn update_menu_bar_height(mtm: MainThreadMarker) {
    // Not `NSScreen::mainScreen`: that's the screen with the keyboard-focused window, which can
    // be a secondary display with no menu bar. `screens()[0]` is always the primary display,
    // the one `CGMainDisplayID` (used by `is_tiled`) refers to.
    let Some(screen) = NSScreen::screens(mtm).iter().next() else {
        return;
    };
    let frame = screen.frame();
    let visible = screen.visibleFrame();
    let height = (frame.origin.y + frame.size.height) - (visible.origin.y + visible.size.height);
    MENU_BAR_HEIGHT.store(height.max(0.0).to_bits(), Ordering::Relaxed);
}

fn near(value: f64, targets: &[f64]) -> bool {
    targets.iter().any(|t| (value - t).abs() <= TILE_TOLERANCE)
}

/// Whether the frame lines up with one of the tiles macOS offers that reaches the bottom of
/// the screen — full height or a bottom quarter, in a full-width or half-width column. Every
/// edge has to match, so a window being dragged around doesn't pass for one just because its
/// bottom edge sweeps past the screen's on the way down.
fn is_tiled(position: CGPoint, size: CGSize) -> bool {
    let main_bounds = CGDisplayBounds(CGMainDisplayID());
    let left = main_bounds.origin.x;
    let width = main_bounds.size.width;
    let screen_bottom = main_bounds.origin.y + main_bounds.size.height;
    let top = main_bounds.origin.y + f64::from_bits(MENU_BAR_HEIGHT.load(Ordering::Relaxed));
    let center_x = left + width / 2.0;
    let center_y = top + (screen_bottom - top) / 2.0;

    near(position.x, &[left, center_x])
        && near(position.x + size.width, &[center_x, left + width])
        && near(position.y, &[top, center_y])
        && near(position.y + size.height, &[screen_bottom])
}

// `pub(crate)` so `model.rs`'s poll can run this on every window it already has an element
// handle for, rather than `recheck_all` doing a second, separate full AX enumeration every
// cycle — see the call site in `poll_once` for why this is the periodic self-heal and
// `recheck_all`/`maybe_correct` are just the "don't wait for the next poll tick" fast paths.
pub(crate) fn correct(element: AXUIElementRef) {
    let Some((position, size)) = ax::frame(element) else {
        return;
    };

    if !on_main_display(position, size) || !is_tiled(position, size) {
        return;
    }

    // Pure CoreGraphics, not AppKit's `NSScreen` — this runs on the AX queue, a background
    // thread, and `NSScreen` requires the main thread. Its coordinate origin is the top-left
    // of the main display, matching AX's position/size attributes (see the note on
    // `ax::frame`), so no conversion is needed against `screen_height` below.
    let screen_height = CGDisplayBounds(CGMainDisplayID()).size.height;

    // The bar sits at the physical bottom of the screen in AppKit's own (bottom-left-origin)
    // coordinates; flipped into AX's top-left-origin space, that's the *last* `BAR_HEIGHT`
    // points of `screen_height` — i.e. everything from `screen_height - BAR_HEIGHT` downward.
    let bar_top = screen_height - crate::BAR_HEIGHT;
    let bottom_edge = position.y + size.height;
    if bottom_edge <= bar_top {
        return;
    }

    let corrected_height = bar_top - position.y;
    if corrected_height <= 0.0 {
        return;
    }

    ax::set_frame(
        element,
        position,
        objc2_core_foundation::CGSize {
            width: size.width,
            height: corrected_height,
        },
    );
}

static FRONT_FULLSCREEN: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_front_fullscreen(value: bool) {
    FRONT_FULLSCREEN.store(value, Ordering::Relaxed);
}

pub(crate) fn front_fullscreen() -> bool {
    FRONT_FULLSCREEN.load(Ordering::Relaxed)
}
