mod apps;
mod apps_menu;
mod ax;
mod button_target;
mod calendar;
mod hotkeys;
mod hover_view;
mod model;
mod permissions;
mod pins;
mod previews;
mod quit_on_close;
mod settings;
mod show_desktop;
mod snap;
mod taskbar;

use std::cell::RefCell;
use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy,
    NSApplicationDidChangeScreenParametersNotification, NSAutoresizingMaskOptions,
    NSBackingStoreType, NSBezierPath, NSBox, NSBoxType, NSButton, NSCellImagePosition, NSColor,
    NSFont, NSFontAttributeName, NSForegroundColorAttributeName, NSImage, NSImageScaling,
    NSMainMenuWindowLevel, NSMenu, NSMenuItem, NSMutableParagraphStyle, NSPanel,
    NSParagraphStyleAttributeName, NSScreen, NSTextAlignment, NSTextField, NSTrackingArea,
    NSTrackingAreaOptions, NSUserInterfaceItemIdentification, NSVisualEffectBlendingMode,
    NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{
    NSData, NSDate, NSDateFormatter, NSDateFormatterStyle, NSMutableAttributedString,
    NSNotification, NSNotificationCenter, NSPoint, NSRange, NSRect, NSSize, NSString,
};

use button_target::ButtonTarget;

// `pub(crate)` so `snap.rs` can compute where the bar's reserved strip sits without
// duplicating the constant.
pub(crate) const BAR_HEIGHT: f64 = 44.0;
const ICON_BUTTON_WIDTH: f64 = 44.0;
const BUTTON_MARGIN: f64 = 2.0;
const CLOCK_WIDTH: f64 = 70.0;
const CLOCK_FONT_SIZE: f64 = 15.0;
// The date sits under the time, so it's kept small and dimmed to stay secondary.
const CLOCK_DATE_FONT_SIZE: f64 = 10.0;
// Square bottom-right corner button for KDE-style "Show Desktop" — runs flush to the
// screen's bottom-right pixel so throwing the pointer into the corner always hits it.
const SHOW_DESKTOP_WIDTH: f64 = BAR_HEIGHT;
const SHOW_DESKTOP_SEPARATOR_INSET: f64 = 6.0;
// The Show Desktop glyph: an outlined square with a line beneath it, like KDE Plasma's own
// show-desktop icon. Drawn rather than loaded from a file so it can be a template image and take
// the bar's text color.
const SHOW_DESKTOP_ICON_SIZE: f64 = 20.0;
const SHOW_DESKTOP_ICON_STROKE: f64 = 1.5;

// Baked into the binary rather than loaded from a Resources dir at runtime, so a plain
// `cargo run` works without a bundle. The .app's AppIcon.icns comes from kock-app.png, a
// black copy of this file (white doesn't show up on Finder's light background).
const APPS_ICON_BYTES: &[u8] = include_bytes!("../kock.png");
// kock.png is cropped tight to its artwork, whereas real app icons ship with transparent
// margin baked into their canvas (macOS's icon grid leaves roughly a tenth of each side
// empty). Fitting both to the same 40pt button frame therefore draws this one visibly larger
// than every icon beside it — so it gets an explicit drawn size instead, matching where a real
// icon's artwork actually lands inside its square. Only needed here because this is the one
// icon that isn't a genuine app icon.
const APPS_ICON_SIZE: f64 = 32.0;

fn apps_icon() -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(APPS_ICON_BYTES);
    NSImage::initWithData(NSImage::alloc(), &data)
}

fn show_desktop_icon() -> Retained<NSImage> {
    let size = SHOW_DESKTOP_ICON_SIZE;
    let stroke = SHOW_DESKTOP_ICON_STROKE;
    let draw = RcBlock::new(move |_rect: NSRect| -> Bool {
        // Drawn in black because it's a template image: AppKit tints it to the bar's text color
        // (and to the pressed state) itself.
        NSColor::blackColor().setStroke();
        // Bottom-left origin. Strokes are centered on their paths, so the square is inset by
        // half a stroke to keep its outline inside the icon's bounds.
        let inset = stroke / 2.0;
        let square = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
            NSRect::new(
                NSPoint::new(inset, 6.5),
                NSSize::new(size - inset * 2.0, 10.0),
            ),
            1.5,
            1.5,
        );
        square.setLineWidth(stroke);
        square.stroke();

        let line = NSBezierPath::bezierPath();
        line.moveToPoint(NSPoint::new(inset, 3.0));
        line.lineToPoint(NSPoint::new(size - inset, 3.0));
        line.setLineWidth(stroke);
        line.stroke();
        Bool::YES
    });
    let image =
        NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(size, size), false, &draw);
    image.setTemplate(true);
    image
}
// KDE-style "has a window" indicator: a thin bar along the top edge of the icon, drawn over
// the button rather than carved out of its height, so the icon itself stays full-height and
// vertically centered.
const INDICATOR_HEIGHT: f64 = 3.0;
// KDE-style "more than one window" badge, overlaid on the icon rather than occupying its own
// row.
const BADGE_SIZE: f64 = 13.0;
const BADGE_FONT_SIZE: f64 = 9.0;
// Nudges the badge up off the icon square's bottom edge — purely a visual tweak, no layout
// significance.
const BADGE_Y_OFFSET: f64 = 2.0;
// KDE-style "this is the app you're currently in" shading: a tinted rounded panel filling the
// icon's whole hit box, drawn *behind* the button. Highlight-tinted (the accent unless changed in
// settings) to match the running
// indicator above it, but kept faint — it has to read as a background wash at a glance, not
// compete with the icon sitting on top of it.
const ACTIVE_SHADE_ALPHA: f64 = 0.25;
const ACTIVE_SHADE_RADIUS: f64 = 6.0;
// The hover wash — same panel, same accent, deliberately much fainter than the active one.
// Hover is a "the pointer is here" hint, not a state worth remembering, so it has to stay
// clearly weaker than the active shading it sits next to on the same bar. Both can apply to
// the same icon at once (hovering the app you're already in), where they simply stack into a
// slightly stronger wash.
const HOVER_SHADE_ALPHA: f64 = 0.10;

thread_local! {
    // Set once in `main`; read by `render_windows`, which must be a plain `fn()` (no
    // captures) to satisfy `model::start`'s signature — see that function's doc comment.
    // `pub(crate)` so hover_view.rs can convert an icon's frame to screen coordinates when
    // positioning the hover popup.
    pub(crate) static PANEL: RefCell<Option<Retained<NSPanel>>> = const { RefCell::new(None) };
    // One shared target for every button and hover-menu item — see button_target.rs for why
    // a single instance is enough (each click/selection reads its own context back from the
    // sender, not from any state held here). `pub(crate)` so hover_view.rs can wire the same
    // target onto the menu items it builds.
    pub(crate) static BUTTON_TARGET: RefCell<Option<Retained<ButtonTarget>>> = const { RefCell::new(None) };
    // The window buttons `render_windows` tears down and rebuilds every cycle. Tracked
    // explicitly (rather than clearing every subview of the content view) so permanent
    // corner widgets like `CLOCK` survive redraws instead of being wiped along with them.
    // `pub(crate)` so hover_view.rs can find and un/highlight a specific icon by pid.
    pub(crate) static BUTTONS: RefCell<Vec<Retained<NSButton>>> = const { RefCell::new(Vec::new()) };
    // The per-icon "has an open window" top bars — same teardown/rebuild treatment as BUTTONS.
    static INDICATOR_BARS: RefCell<Vec<Retained<NSBox>>> = const { RefCell::new(Vec::new()) };
    // The (at most one) active-app shading panel — same teardown/rebuild treatment as BUTTONS.
    static ACTIVE_SHADES: RefCell<Vec<Retained<NSBox>>> = const { RefCell::new(Vec::new()) };
    // The per-icon hover wash panels — one per button, built hidden and index-aligned with
    // BUTTONS, so hover_view can flip the right one straight from a button's position rather
    // than rebuilding anything. Same teardown/rebuild treatment as BUTTONS.
    pub(crate) static HOVER_SHADES: RefCell<Vec<Retained<NSBox>>> = const { RefCell::new(Vec::new()) };
    // The per-icon "multiple windows" plus badges — same teardown/rebuild treatment as
    // BUTTONS. Two views per badge: a round colored backdrop and the "+" text drawn over it.
    static BADGE_CIRCLES: RefCell<Vec<Retained<NSBox>>> = const { RefCell::new(Vec::new()) };
    static BADGES: RefCell<Vec<Retained<NSTextField>>> = const { RefCell::new(Vec::new()) };
    // The per-icon hover tracking areas that trigger `HoverContentView::mouseEntered:` — same
    // teardown/rebuild treatment as BUTTONS, since they're keyed to the icons' frames, which
    // move whenever the model changes.
    static TRACKING_AREAS: RefCell<Vec<Retained<NSTrackingArea>>> = const { RefCell::new(Vec::new()) };
    // A borderless button rather than a label so clicking it can pop the calendar (see
    // calendar.rs), KDE-style.
    static CLOCK: RefCell<Option<Retained<NSButton>>> = const { RefCell::new(None) };
    // Set once in `main`; read by `hotkeys.rs` so the Option-tap gesture can open the
    // Applications menu positioned exactly like a real click on this same button.
    pub(crate) static APPS_BUTTON: RefCell<Option<Retained<NSButton>>> = const { RefCell::new(None) };
    // The Applications button's own hover wash — permanent like the button it sits behind,
    // rather than living in HOVER_SHADES, which `render_windows` wipes every cycle.
    pub(crate) static APPS_HOVER_SHADE: RefCell<Option<Retained<NSBox>>> = const { RefCell::new(None) };
    // The permanent bottom-right Show Desktop button and its visual layers.
    pub(crate) static SHOW_DESKTOP_BUTTON: RefCell<Option<Retained<NSButton>>> = const { RefCell::new(None) };
    pub(crate) static SHOW_DESKTOP_HOVER_SHADE: RefCell<Option<Retained<NSBox>>> = const { RefCell::new(None) };
    static SHOW_DESKTOP_ACTIVE_SHADE: RefCell<Option<Retained<NSBox>>> = const { RefCell::new(None) };
    static SHOW_DESKTOP_SEPARATOR: RefCell<Option<Retained<NSBox>>> = const { RefCell::new(None) };
    static SHOW_DESKTOP_TRACKING_AREA: RefCell<Option<Retained<NSTrackingArea>>> = const { RefCell::new(None) };
    // The bar's two background layers, kept so the opacity setting can be re-applied live —
    // see `apply_opacity`.
    static BLUR: RefCell<Option<Retained<NSVisualEffectView>>> = const { RefCell::new(None) };
    static TINT: RefCell<Option<Retained<NSBox>>> = const { RefCell::new(None) };
}

// The clock's two-line title: the time, then a short date ("Tue Dec 8") below it. It's one
// attributed string rather than two views so the button's click area can cover both lines.
fn clock_title() -> Retained<NSMutableAttributedString> {
    let now = NSDate::now();
    let time = NSDateFormatter::localizedStringFromDate_dateStyle_timeStyle(
        &now,
        NSDateFormatterStyle::NoStyle,
        NSDateFormatterStyle::ShortStyle,
    );
    // A localized template rather than a fixed format, so the weekday/day/month order follows
    // the user's region the same way the rest of the system does.
    let date_formatter = NSDateFormatter::new();
    date_formatter.setLocalizedDateFormatFromTemplate(&NSString::from_str("EEEMMMd"));
    let date = date_formatter.stringFromDate(&now);

    let time_len = time.length();
    let text = NSString::from_str(&format!("{}\n{}", time, date));
    let title =
        NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &text);

    let paragraph = NSMutableParagraphStyle::new();
    paragraph.setAlignment(NSTextAlignment::Center);
    let whole = NSRange::new(0, text.length());
    let date_range = NSRange::new(time_len + 1, date.length());
    let time_font = NSFont::systemFontOfSize(CLOCK_FONT_SIZE);
    let date_font = NSFont::systemFontOfSize(CLOCK_DATE_FONT_SIZE);
    let date_color = NSColor::secondaryLabelColor();
    unsafe {
        title.addAttribute_value_range(NSParagraphStyleAttributeName, &paragraph, whole);
        title.addAttribute_value_range(NSFontAttributeName, &time_font, whole);
        title.addAttribute_value_range(NSFontAttributeName, &date_font, date_range);
        title.addAttribute_value_range(NSForegroundColorAttributeName, &date_color, date_range);
    }
    title
}

fn bar_frame(mtm: MainThreadMarker) -> NSRect {
    // Deliberately not `NSScreen::mainScreen` — that's documented as "the screen containing
    // the window with keyboard focus", and this panel never takes focus, so it tracked
    // whichever *other* app/display the user was actively using instead of staying put.
    // `screens()[0]` is guaranteed by Apple's docs to always be the display with the menu
    // bar — i.e. the actual primary display from System Settings > Displays — regardless of
    // where the user's attention currently is.
    let screen = NSScreen::screens(mtm).iter().next().expect("no screens");
    let screen_frame = screen.frame();
    NSRect::new(
        NSPoint::new(screen_frame.origin.x, screen_frame.origin.y),
        NSSize::new(screen_frame.size.width, BAR_HEIGHT),
    )
}

fn show_desktop_rects(bar_width: f64) -> (NSRect, NSRect, NSRect) {
    let x = bar_width - SHOW_DESKTOP_WIDTH;
    let button_rect = NSRect::new(
        NSPoint::new(x, 0.0),
        NSSize::new(SHOW_DESKTOP_WIDTH, BAR_HEIGHT),
    );
    let shade_rect = NSRect::new(
        NSPoint::new(x + BUTTON_MARGIN, BUTTON_MARGIN),
        NSSize::new(
            SHOW_DESKTOP_WIDTH - BUTTON_MARGIN * 2.0,
            BAR_HEIGHT - BUTTON_MARGIN * 2.0,
        ),
    );
    let separator_rect = NSRect::new(
        NSPoint::new(x, SHOW_DESKTOP_SEPARATOR_INSET),
        NSSize::new(1.0, BAR_HEIGHT - SHOW_DESKTOP_SEPARATOR_INSET * 2.0),
    );
    (button_rect, shade_rect, separator_rect)
}

fn clock_x(bar_width: f64) -> f64 {
    bar_width - SHOW_DESKTOP_WIDTH - CLOCK_WIDTH - BUTTON_MARGIN * 2.0
}

// Spans the full bar height, so the whole column the clock occupies is clickable — not just the
// text's own bounding box. Shared by the initial build and `relayout`.
fn clock_rect(bar_width: f64) -> NSRect {
    NSRect::new(
        NSPoint::new(clock_x(bar_width), 0.0),
        NSSize::new(CLOCK_WIDTH - BUTTON_MARGIN, BAR_HEIGHT),
    )
}

pub(crate) fn update_show_desktop_visual() {
    let active = show_desktop::is_active();
    SHOW_DESKTOP_ACTIVE_SHADE.with(|s| {
        if let Some(shade) = s.borrow().as_ref() {
            shade.setHidden(!active);
        }
    });
    SHOW_DESKTOP_BUTTON.with(|b| {
        if let Some(button) = b.borrow().as_ref() {
            let tip = if active {
                "Restore Windows"
            } else {
                "Show Desktop"
            };
            button.setToolTip(Some(&NSString::from_str(tip)));
        }
    });
}

// Re-applies the current main screen's frame to the panel and clock. Called on every
// `NSApplicationDidChangeScreenParametersNotification` (not at startup — `main()` sets the
// panel/clock frames directly while building them, then does its own explicit
// `snap::recheck_all()` once `model::start` exists to run it on) — without this, the panel
// keeps whatever size/position it had at launch, so connecting/disconnecting a monitor (or
// just switching which display is "main") leaves it sized for a screen that's no longer the
// one it's sitting on.
fn relayout() {
    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    let frame = bar_frame(mtm);

    PANEL.with(|p| {
        if let Some(panel) = p.borrow().as_ref() {
            panel.setFrame_display(frame, true);
        }
    });
    CLOCK.with(|c| {
        if let Some(field) = c.borrow().as_ref() {
            field.setFrame(clock_rect(frame.size.width));
        }
    });
    let (sd_button_rect, sd_shade_rect, sd_sep_rect) = show_desktop_rects(frame.size.width);
    SHOW_DESKTOP_ACTIVE_SHADE.with(|s| {
        if let Some(shade) = s.borrow().as_ref() {
            shade.setFrame(sd_shade_rect);
        }
    });
    SHOW_DESKTOP_HOVER_SHADE.with(|s| {
        if let Some(shade) = s.borrow().as_ref() {
            shade.setFrame(sd_shade_rect);
        }
    });
    SHOW_DESKTOP_SEPARATOR.with(|s| {
        if let Some(sep) = s.borrow().as_ref() {
            sep.setFrame(sd_sep_rect);
        }
    });
    SHOW_DESKTOP_BUTTON.with(|b| {
        if let Some(button) = b.borrow().as_ref() {
            button.setFrame(sd_button_rect);
        }
    });
    PANEL.with(|p| {
        if let Some(content_view) = p.borrow().as_ref().and_then(|panel| panel.contentView()) {
            SHOW_DESKTOP_TRACKING_AREA.with(|t| {
                let mut slot = t.borrow_mut();
                if let Some(old) = slot.take() {
                    content_view.removeTrackingArea(&old);
                }
                let area = unsafe {
                    NSTrackingArea::initWithRect_options_owner_userInfo(
                        NSTrackingArea::alloc(),
                        sd_button_rect,
                        NSTrackingAreaOptions::MouseEnteredAndExited
                            | NSTrackingAreaOptions::ActiveAlways,
                        Some(&content_view),
                        None,
                    )
                };
                content_view.addTrackingArea(&area);
                *slot = Some(area);
            });
        }
    });

    // The bar just moved to a (possibly) new main display, but windows that were already
    // sitting still don't get an AX move/resize notification just because the *screen*
    // changed under them — without this, snap-to-edge silently stops correcting any window
    // that isn't dragged or resized again after a monitor switch.
    snap::update_menu_bar_height(mtm);
    snap::recheck_all();
}

fn subscribe_screen_notifications() {
    let center = NSNotificationCenter::defaultCenter();
    let block = RcBlock::new(move |_note: NonNull<NSNotification>| {
        relayout();
    });
    let _ = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSApplicationDidChangeScreenParametersNotification),
            None,
            None,
            &block,
        )
    };
    // Leaked deliberately, same as the workspace launch/terminate observers in model.rs:
    // kock runs for the process lifetime and never tears this down.
    std::mem::forget(block);

    // Entering/leaving a fullscreen Space switches the active Space; react right away rather
    // than waiting for the next poll tick.
    let space_block = RcBlock::new(move |_note: NonNull<NSNotification>| {
        update_fullscreen_visibility();
    });
    let ws_center = objc2_app_kit::NSWorkspace::sharedWorkspace().notificationCenter();
    let _ = unsafe {
        ws_center.addObserverForName_object_queue_usingBlock(
            Some(objc2_app_kit::NSWorkspaceActiveSpaceDidChangeNotification),
            None,
            None,
            &space_block,
        )
    };
    std::mem::forget(space_block);
}

/// A rounded accent-tinted panel filling an icon's whole hit box, drawn *behind* the button
/// itself. Both shadings on the bar — active-app and hover — are this same shape at different
/// alphas, so they read as one family rather than two unrelated effects, and neither one
/// touches the button's own bezel (which would inset and visibly shrink the icon).
fn shade_box(mtm: MainThreadMarker, rect: NSRect, alpha: f64) -> Retained<NSBox> {
    let shade = NSBox::initWithFrame(NSBox::alloc(mtm), rect);
    shade.setBoxType(NSBoxType::Custom);
    shade.setBorderWidth(0.0);
    shade.setCornerRadius(ACTIVE_SHADE_RADIUS);
    shade.setFillColor(&settings::highlight_color().colorWithAlphaComponent(alpha));
    shade
}

/// One slider covers the whole range from invisible to solid: the bottom half fades the blur
/// in, the top half fades a solid window-colored tint in over it. The midpoint, 0.5, is the
/// plain frosted-glass bar.
fn apply_opacity() {
    let opacity = settings::current().opacity;
    BLUR.with(|b| {
        if let Some(blur) = b.borrow().as_ref() {
            blur.setAlphaValue((opacity * 2.0).min(1.0));
        }
    });
    TINT.with(|t| {
        if let Some(tint) = t.borrow().as_ref() {
            tint.setAlphaValue((opacity * 2.0 - 1.0).max(0.0));
        }
    });
}

/// Pushes the current settings out to everything they affect. Called once at startup and again
/// after every change in the settings window.
pub(crate) fn apply_settings() {
    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    settings::apply_appearance(mtm);
    apply_opacity();
    calendar::apply_opacity();
    apps_menu::apply_opacity();
    // The icons' shading and indicators pick the highlight color up as they're rebuilt; the
    // Applications button's wash is permanent, so it's recolored in place.
    APPS_HOVER_SHADE.with(|s| {
        if let Some(shade) = s.borrow().as_ref() {
            shade.setFillColor(
                &settings::highlight_color().colorWithAlphaComponent(HOVER_SHADE_ALPHA),
            );
        }
    });
    SHOW_DESKTOP_HOVER_SHADE.with(|s| {
        if let Some(shade) = s.borrow().as_ref() {
            shade.setFillColor(
                &settings::highlight_color().colorWithAlphaComponent(HOVER_SHADE_ALPHA),
            );
        }
    });
    SHOW_DESKTOP_ACTIVE_SHADE.with(|s| {
        if let Some(shade) = s.borrow().as_ref() {
            shade.setFillColor(
                &settings::highlight_color().colorWithAlphaComponent(ACTIVE_SHADE_ALPHA),
            );
        }
    });
    render_windows();
}

/// "Settings…", for the bar's own right-click menu and every icon's.
fn settings_menu_item(mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    let item = NSMenuItem::new(mtm);
    item.setTitle(&NSString::from_str("Settings…"));
    unsafe { item.setAction(Some(sel!(showSettings:))) };
    if let Some(target) = BUTTON_TARGET.with(|t| t.borrow().clone()) {
        unsafe { item.setTarget(Some(&target)) };
    }
    item
}

fn update_clock() {
    CLOCK.with(|c| {
        if let Some(field) = c.borrow().as_ref() {
            field.setAttributedTitle(&clock_title());
        }
    });
}

/// Hides the bar while the frontmost app is in a fullscreen Space (YouTube's fullscreen
/// button, the green button), and brings it back afterwards. `canJoinAllSpaces` panels
/// otherwise stay drawn over fullscreen content.
pub(crate) fn update_fullscreen_visibility() {
    thread_local! {
        // Tracked here rather than read from `isVisible`, which doesn't reliably reflect
        // an all-Spaces panel while a fullscreen Space is active.
        static HIDDEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    let fullscreen = snap::front_fullscreen();
    if HIDDEN.get() == fullscreen {
        return;
    }
    PANEL.with(|p| {
        if let Some(panel) = p.borrow().as_ref() {
            if fullscreen {
                panel.setAlphaValue(0.0);
                panel.setIgnoresMouseEvents(true);
                panel.orderOut(None);
            } else {
                panel.setAlphaValue(1.0);
                panel.setIgnoresMouseEvents(false);
                panel.orderFrontRegardless();
            }
            HIDDEN.set(fullscreen);
        }
    });
}

pub(crate) fn render_windows() {
    update_fullscreen_visibility();
    update_clock();
    PANEL.with(|p| {
        let Some(panel) = p.borrow().clone() else {
            return;
        };
        let mtm = MainThreadMarker::new().expect("must run on the main thread");
        let content_view = panel.contentView().expect("panel has no content view");

        BUTTONS.with(|b| {
            for button in b.borrow_mut().drain(..) {
                button.removeFromSuperview();
            }
        });
        INDICATOR_BARS.with(|d| {
            for bar in d.borrow_mut().drain(..) {
                bar.removeFromSuperview();
            }
        });
        ACTIVE_SHADES.with(|d| {
            for shade in d.borrow_mut().drain(..) {
                shade.removeFromSuperview();
            }
        });
        HOVER_SHADES.with(|d| {
            for shade in d.borrow_mut().drain(..) {
                shade.removeFromSuperview();
            }
        });
        BADGE_CIRCLES.with(|d| {
            for circle in d.borrow_mut().drain(..) {
                circle.removeFromSuperview();
            }
        });
        BADGES.with(|d| {
            for badge in d.borrow_mut().drain(..) {
                badge.removeFromSuperview();
            }
        });
        TRACKING_AREAS.with(|t| {
            for area in t.borrow_mut().drain(..) {
                content_view.removeTrackingArea(&area);
            }
        });

        let slots = taskbar::slots();

        let mut buttons = Vec::new();
        let mut indicator_bars = Vec::new();
        let mut active_shades = Vec::new();
        let mut hover_shades = Vec::new();
        let mut badge_circles = Vec::new();
        let mut badges = Vec::new();
        let mut tracking_areas = Vec::new();
        // Reserves one icon-width at the left edge for the permanent Applications button,
        // which `main()` creates once and never rebuilds here.
        for (i, slot) in slots.iter().enumerate() {
            let x = ICON_BUTTON_WIDTH + i as f64 * ICON_BUTTON_WIDTH;
            // The full icon-plus-padding square — both the icon's home and the entire
            // clickable/hoverable hit box, not just the icon's own visual bounds.
            let rect = NSRect::new(
                NSPoint::new(x + BUTTON_MARGIN, BUTTON_MARGIN),
                NSSize::new(
                    ICON_BUTTON_WIDTH - BUTTON_MARGIN * 2.0,
                    BAR_HEIGHT - BUTTON_MARGIN * 2.0,
                ),
            );

            let button = NSButton::initWithFrame(NSButton::alloc(mtm), rect);
            // Never bordered, hover included: a bezel insets the image inside the button's
            // frame, so borrowing it as the hover highlight made the icon visibly shrink at
            // exactly the moment the pointer arrived. The hover wash below marks the icon
            // without touching its geometry.
            button.setBordered(false);
            button.setImagePosition(NSCellImagePosition::ImageOnly);
            button.setImageScaling(NSImageScaling::ScaleProportionallyDown);
            if let Some(icon) = taskbar::icon_for(slot) {
                button.setImage(Some(&icon));
            }

            // Belt-and-suspenders with the hover menu below: a plain tooltip listing every
            // window's title, in case the pointer lingers without triggering (or on a
            // single-window icon, where the menu never appears at all).
            let titles: Vec<&str> = slot.windows.iter().map(|w| w.title.as_str()).collect();
            button.setToolTip(Some(&NSString::from_str(&titles.join("\n"))));

            // The slot's key, not a bundle id or CGWindowID — icons are grouped per running
            // instance, and the same app can be running twice (two Firefox profiles, say), so
            // `buttonClicked:` and the hover menu in hover_view.rs need something that tells
            // those two icons apart while still resolving a not-yet-running pinned app.
            button.setIdentifier(Some(&NSString::from_str(&slot.key)));
            let target = BUTTON_TARGET.with(|t| t.borrow().clone());
            if let Some(target) = &target {
                unsafe { button.setTarget(Some(target)) };
                unsafe { button.setAction(Some(sel!(buttonClicked:))) };
            }

            let menu = NSMenu::new(mtm);
            let pin_item = NSMenuItem::new(mtm);
            pin_item.setTitle(&NSString::from_str(if slot.pinned {
                "Unpin"
            } else {
                "Pin"
            }));
            unsafe {
                pin_item.setRepresentedObject(Some(&NSString::from_str(&slot.bundle_id)));
                pin_item.setAction(Some(sel!(togglePin:)));
            }
            if let Some(target) = &target {
                unsafe { pin_item.setTarget(Some(target)) };
            }
            menu.addItem(&pin_item);
            // Icons cover most of the bar, so the settings entry rides along on their menus
            // too rather than only being reachable from the gaps between them.
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            menu.addItem(&settings_menu_item(mtm));
            unsafe { button.setMenu(Some(&menu)) };

            // Added *before* the button, since `addSubview:` stacks front-to-back in call
            // order and this has to sit behind the icon rather than over it. Only the icon's
            // own hit box is shaded, not the full-height bar column, so the wash lines up with
            // the thing it's marking. `taskbar::is_active` is also what `buttonClicked:` tests
            // to decide between raise and minimize — one definition, so the shading always
            // means "clicking this puts it away".
            if taskbar::is_active(slot) {
                let shade = shade_box(mtm, rect, ACTIVE_SHADE_ALPHA);
                content_view.addSubview(&shade);
                active_shades.push(shade);
            }

            // Built for every icon, not just the hovered one, and simply kept hidden: hover
            // then costs `hover_view` one `setHidden` on an existing view instead of a
            // teardown-and-rebuild of the whole bar, which is what keeps it feeling instant.
            // Seeding `hidden` from `is_hovered` is what stops the wash blinking off whenever
            // a poll rebuilds the buttons mid-hover.
            let hover_shade = shade_box(mtm, rect, HOVER_SHADE_ALPHA);
            hover_shade.setHidden(!hover_view::is_hovered(&slot.key));
            content_view.addSubview(&hover_shade);
            hover_shades.push(hover_shade);

            content_view.addSubview(&button);

            // Owned by `content_view` (a `HoverContentView`), not the button itself — see
            // hover_view.rs for why: mouseEntered/mouseExited need a real subclass to
            // override, and re-deriving which icon via `hitTest` at event time means one
            // shared handler works for every icon without threading identity through here.
            let tracking_area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    rect,
                    NSTrackingAreaOptions::MouseEnteredAndExited
                        | NSTrackingAreaOptions::ActiveAlways,
                    Some(&content_view),
                    None,
                )
            };
            content_view.addTrackingArea(&tracking_area);
            tracking_areas.push(tracking_area);

            buttons.push(button);

            // Thin accent-colored bar along the icon's top edge — only for apps that
            // actually have a window open, so a pinned-but-not-running app's icon reads as
            // visually distinct (KDE's own "running indicator" convention).
            if !slot.windows.is_empty() {
                let indicator_rect = NSRect::new(
                    NSPoint::new(
                        x + BUTTON_MARGIN,
                        BAR_HEIGHT - BUTTON_MARGIN - INDICATOR_HEIGHT,
                    ),
                    NSSize::new(ICON_BUTTON_WIDTH - BUTTON_MARGIN * 2.0, INDICATOR_HEIGHT),
                );
                let indicator_bar = NSBox::initWithFrame(NSBox::alloc(mtm), indicator_rect);
                indicator_bar.setBoxType(NSBoxType::Custom);
                indicator_bar.setBorderWidth(0.0);
                indicator_bar.setCornerRadius(0.0);
                indicator_bar.setFillColor(&settings::highlight_color());
                content_view.addSubview(&indicator_bar);
                indicator_bars.push(indicator_bar);
            }

            // Small blue "+" badge over the icon when there's more than one window to choose
            // between (see hover_view.rs for the picker that opens on hover) — KDE's own
            // convention for "this icon actually represents a group". Horizontally centered
            // on the icon column; two views stacked at the same frame, a round colored
            // backdrop plus the "+" text drawn over it, since NSTextField alone has no
            // built-in way to paint a circle behind its glyph.
            if slot.windows.len() > 1 {
                let badge_rect = NSRect::new(
                    NSPoint::new(
                        x + (ICON_BUTTON_WIDTH - BADGE_SIZE) / 2.0,
                        BUTTON_MARGIN + BADGE_Y_OFFSET,
                    ),
                    NSSize::new(BADGE_SIZE, BADGE_SIZE),
                );

                let badge_circle = NSBox::initWithFrame(NSBox::alloc(mtm), badge_rect);
                badge_circle.setBoxType(NSBoxType::Custom);
                badge_circle.setBorderWidth(0.0);
                badge_circle.setCornerRadius(BADGE_SIZE / 2.0);
                badge_circle.setFillColor(&NSColor::systemBlueColor());
                content_view.addSubview(&badge_circle);
                badge_circles.push(badge_circle);

                let badge = NSTextField::labelWithString(&NSString::from_str("+"), mtm);
                badge.setFont(Some(&NSFont::boldSystemFontOfSize(BADGE_FONT_SIZE)));
                badge.setAlignment(NSTextAlignment::Center);
                badge.setTextColor(Some(&NSColor::whiteColor()));
                badge.setFrame(badge_rect);
                content_view.addSubview(&badge);
                badges.push(badge);
            }
        }
        BUTTONS.with(|b| *b.borrow_mut() = buttons);
        INDICATOR_BARS.with(|d| *d.borrow_mut() = indicator_bars);
        ACTIVE_SHADES.with(|d| *d.borrow_mut() = active_shades);
        HOVER_SHADES.with(|d| *d.borrow_mut() = hover_shades);
        BADGE_CIRCLES.with(|d| *d.borrow_mut() = badge_circles);
        BADGES.with(|d| *d.borrow_mut() = badges);
        TRACKING_AREAS.with(|t| *t.borrow_mut() = tracking_areas);

        // An app that quit (or got unpinned) mid-hover won't get a real mouseExited (its
        // button and tracking area were just torn down above, not crossed by an actual
        // pointer movement), so hover state needs to be reconciled against reality here
        // rather than left to AppKit.
        let slot_keys: Vec<String> = slots.iter().map(|s| s.key.clone()).collect();
        hover_view::reconcile(&slot_keys);
        let window_ids: Vec<u32> = slots
            .iter()
            .flat_map(|s| s.windows.iter().map(|w| w.window_id))
            .collect();
        previews::retain_only(&window_ids);

        // `addSubview:` on a view already in the hierarchy just reorders it to the front
        // rather than adding a duplicate, so this keeps the clock above the window buttons
        // even once enough of them are open to reach the right edge of the bar.
        CLOCK.with(|c| {
            if let Some(field) = c.borrow().as_ref() {
                content_view.addSubview(field);
            }
        });
        SHOW_DESKTOP_ACTIVE_SHADE.with(|s| {
            if let Some(shade) = s.borrow().as_ref() {
                content_view.addSubview(shade);
            }
        });
        SHOW_DESKTOP_HOVER_SHADE.with(|s| {
            if let Some(shade) = s.borrow().as_ref() {
                content_view.addSubview(shade);
            }
        });
        SHOW_DESKTOP_SEPARATOR.with(|s| {
            if let Some(sep) = s.borrow().as_ref() {
                content_view.addSubview(sep);
            }
        });
        SHOW_DESKTOP_BUTTON.with(|b| {
            if let Some(button) = b.borrow().as_ref() {
                content_view.addSubview(button);
            }
        });
    });
}

/// Redoes the startup work that needs Accessibility, for when it's granted after launch. The
/// poll and everything else that uses AX recover by themselves on their next cycle; these are
/// the pieces that only run once.
fn on_accessibility_granted() {
    hotkeys::install();
    model::observe_running_apps();
    snap::recheck_all();
}

fn main() {
    // Most AppKit classes assert they're only touched from the main thread; this marker is
    // the proof objc2 requires before it'll hand out `NSApplication`/`NSScreen` etc. A plain
    // `cargo run` binary's `main()` runs on the main thread, so this always succeeds here.
    let mtm = MainThreadMarker::new().expect("must run on the main thread");

    let app = NSApplication::sharedApplication(mtm);
    // Matches the eventual LSUIElement=true bundle setting: no Dock icon, no menu bar.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let panel_frame = bar_frame(mtm);

    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let panel: Retained<NSPanel> = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        panel_frame,
        style,
        NSBackingStoreType::Buffered,
        false,
    );

    panel.setLevel(NSMainMenuWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle
            // Without this, canJoinAllSpaces also joins fullscreen Spaces, but as an equal
            // layer at our window level — it draws over the fullscreen app instead of
            // being tucked alongside it the way Spotlight/notification-style panels are.
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    panel.setHidesOnDeactivate(false);
    // We're constructing this window directly (no NSWindowController owns it), so without
    // this it would free itself the moment anything ordered it out — nothing else
    // holds a strong reference beyond `panel` itself living on main()'s stack.
    unsafe { panel.setReleasedWhenClosed(false) };

    // A custom subclass, not the panel's default content view — it overrides
    // `mouseEntered:` to drive the per-icon hover menu (see hover_view.rs).
    let content_view = hover_view::HoverContentView::new(mtm);
    panel.setContentView(Some(&content_view));

    // Translucent bar: a clear, non-opaque window with a blur of whatever's behind it as the
    // bottom-most subview. The shadow goes too — on a borderless window it's what draws the
    // light rim around the bar's edge.
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(false);
    let blur =
        NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), content_view.bounds());
    blur.setMaterial(NSVisualEffectMaterial::HUDWindow);
    blur.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    // `Active` rather than the default follows-window-state: as an accessory app kock is almost
    // never the active app, and an inactive effect view drops the blur for a flat fill.
    blur.setState(NSVisualEffectState::Active);
    // Tracks the content view through `setFrame_display` when the screen layout changes.
    blur.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    content_view.addSubview(&blur);
    // The solid half of the opacity range — see `apply_opacity`. `windowBackgroundColor` is a
    // dynamic color, so it follows the light/dark setting without being rebuilt.
    let tint = NSBox::initWithFrame(NSBox::alloc(mtm), content_view.bounds());
    tint.setBoxType(NSBoxType::Custom);
    tint.setBorderWidth(0.0);
    tint.setCornerRadius(0.0);
    tint.setFillColor(&NSColor::windowBackgroundColor());
    tint.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    content_view.addSubview(&tint);
    BLUR.with(|b| *b.borrow_mut() = Some(blur));
    TINT.with(|t| *t.borrow_mut() = Some(tint));

    // Set before building any button below, since they all need it for target/action wiring.
    PANEL.with(|p| *p.borrow_mut() = Some(panel.clone()));
    BUTTON_TARGET.with(|t| *t.borrow_mut() = Some(ButtonTarget::new()));
    let target = BUTTON_TARGET.with(|t| t.borrow().clone());

    // Right-clicking anywhere on the bar that doesn't have a menu of its own (the gaps, the
    // clock, the Applications button) bubbles up to this one.
    let bar_menu = NSMenu::new(mtm);
    bar_menu.addItem(&settings_menu_item(mtm));
    unsafe { content_view.setMenu(Some(&bar_menu)) };

    // The Applications button — permanent, left edge, like CLOCK never torn down/rebuilt by
    // `render_windows`. Reserves its own icon-width slot via the offset in that function.
    let apps_rect = NSRect::new(
        NSPoint::new(BUTTON_MARGIN, BUTTON_MARGIN),
        NSSize::new(
            ICON_BUTTON_WIDTH - BUTTON_MARGIN * 2.0,
            BAR_HEIGHT - BUTTON_MARGIN * 2.0,
        ),
    );
    // Its hover wash, added first so it sits behind the button — same treatment, and the same
    // reason, as the taskbar icons' in `render_windows`. Permanent rather than rebuilt, since
    // the button it belongs to is.
    let apps_hover_shade = shade_box(mtm, apps_rect, HOVER_SHADE_ALPHA);
    apps_hover_shade.setHidden(true);
    content_view.addSubview(&apps_hover_shade);
    APPS_HOVER_SHADE.with(|s| *s.borrow_mut() = Some(apps_hover_shade));

    let apps_button = NSButton::initWithFrame(NSButton::alloc(mtm), apps_rect);
    // Unbordered like the app icons — the wash above is this button's hover feedback now, and
    // a permanent bezel would leave it the one icon on the bar drawn inset from its frame.
    apps_button.setBordered(false);
    apps_button.setImagePosition(NSCellImagePosition::ImageOnly);
    // `ScaleNone` plus an explicit image size, rather than any of the fit-to-frame modes: with
    // the button's bezel gone there's no longer an inset to sit inside, so a scaling mode
    // would run the artwork to the frame's very edge (see `APPS_ICON_SIZE`). Setting the size
    // on the image and telling the button not to rescale it centers it at exactly that size.
    apps_button.setImageScaling(NSImageScaling::ScaleNone);
    if let Some(icon) = apps_icon() {
        icon.setSize(NSSize::new(APPS_ICON_SIZE, APPS_ICON_SIZE));
        apps_button.setImage(Some(&icon));
    }
    if let Some(target) = &target {
        unsafe { apps_button.setTarget(Some(target)) };
        unsafe { apps_button.setAction(Some(sel!(showApplicationsMenu:))) };
    }
    content_view.addSubview(&apps_button);
    APPS_BUTTON.with(|b| *b.borrow_mut() = Some(apps_button.clone()));

    // Deliberately not pushed into TRACKING_AREAS: that list exists so `render_windows` can
    // remove the areas it rebuilds each cycle, and this one belongs to a button that's never
    // rebuilt. `addTrackingArea:` retains it, so letting our own reference drop is fine.
    let apps_tracking_area = unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            apps_rect,
            NSTrackingAreaOptions::MouseEnteredAndExited | NSTrackingAreaOptions::ActiveAlways,
            Some(&content_view),
            None,
        )
    };
    content_view.addTrackingArea(&apps_tracking_area);

    let clock_field =
        NSButton::initWithFrame(NSButton::alloc(mtm), clock_rect(panel_frame.size.width));
    clock_field.setBordered(false);
    clock_field.setAttributedTitle(&clock_title());
    if let Some(target) = &target {
        unsafe { clock_field.setTarget(Some(target)) };
        unsafe { clock_field.setAction(Some(sel!(showCalendar:))) };
    }
    content_view.addSubview(&clock_field);
    CLOCK.with(|c| *c.borrow_mut() = Some(clock_field));

    // The permanent bottom-right Show Desktop strip — flush against the screen's right edge
    // so slamming the pointer into the corner hits it, with a thin divider separating it from
    // the clock and active/hover shades matching the rest of the bar.
    let (sd_button_rect, sd_shade_rect, sd_sep_rect) = show_desktop_rects(panel_frame.size.width);

    let sd_active_shade = shade_box(mtm, sd_shade_rect, ACTIVE_SHADE_ALPHA);
    sd_active_shade.setHidden(true);
    content_view.addSubview(&sd_active_shade);
    SHOW_DESKTOP_ACTIVE_SHADE.with(|s| *s.borrow_mut() = Some(sd_active_shade));

    let sd_hover_shade = shade_box(mtm, sd_shade_rect, HOVER_SHADE_ALPHA);
    sd_hover_shade.setHidden(true);
    content_view.addSubview(&sd_hover_shade);
    SHOW_DESKTOP_HOVER_SHADE.with(|s| *s.borrow_mut() = Some(sd_hover_shade));

    let sd_separator = NSBox::initWithFrame(NSBox::alloc(mtm), sd_sep_rect);
    sd_separator.setBoxType(NSBoxType::Custom);
    sd_separator.setBorderWidth(0.0);
    sd_separator.setCornerRadius(0.0);
    sd_separator.setFillColor(&NSColor::separatorColor());
    content_view.addSubview(&sd_separator);
    SHOW_DESKTOP_SEPARATOR.with(|s| *s.borrow_mut() = Some(sd_separator));

    let sd_button = NSButton::initWithFrame(NSButton::alloc(mtm), sd_button_rect);
    sd_button.setBordered(false);
    sd_button.setTitle(&NSString::from_str(""));
    sd_button.setImage(Some(&show_desktop_icon()));
    sd_button.setImagePosition(NSCellImagePosition::ImageOnly);
    sd_button.setImageScaling(NSImageScaling::ScaleNone);
    sd_button.setToolTip(Some(&NSString::from_str("Show Desktop")));
    if let Some(target) = &target {
        unsafe { sd_button.setTarget(Some(target)) };
        unsafe { sd_button.setAction(Some(sel!(toggleShowDesktop:))) };
    }
    content_view.addSubview(&sd_button);
    SHOW_DESKTOP_BUTTON.with(|b| *b.borrow_mut() = Some(sd_button));

    let sd_tracking_area = unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            sd_button_rect,
            NSTrackingAreaOptions::MouseEnteredAndExited | NSTrackingAreaOptions::ActiveAlways,
            Some(&content_view),
            None,
        )
    };
    content_view.addTrackingArea(&sd_tracking_area);
    SHOW_DESKTOP_TRACKING_AREA.with(|t| *t.borrow_mut() = Some(sd_tracking_area));

    // `orderFrontRegardless`, not `makeKeyAndOrderFront` — showing the bar must not steal
    // key/focus from whatever the user was doing.
    panel.orderFrontRegardless();

    subscribe_screen_notifications();
    // Before the hotkeys go live, so the tap never sees a gesture that's switched off. Its
    // `render_windows` runs against an empty model here; `model::start` fills it in.
    apply_settings();
    settings::reconcile_dock();
    // Before the hotkeys: without Accessibility their event tap can't be created, and this is
    // what recreates it (and the AX observers) once the permission arrives.
    permissions::request_accessibility(on_accessibility_granted);
    hotkeys::install();
    // Before `model::start`, whose first poll already runs `snap::correct` on every window.
    snap::update_menu_bar_height(mtm);
    model::start(render_windows);
    // Catches any window that was already mistiled under the bar before kock started
    // (or was last restarted) — nothing else would ever correct it, since the periodic poll's
    // own self-heal (see `snap::correct`'s call site in `model.rs`) only runs from here on,
    // and the notification-driven paths only fire on a future move/resize/screen-change, not
    // for a window that's already been sitting still. Must come after `model::start`: it
    // dispatches onto the AX queue that call sets up, and no-ops silently if run before it.
    snap::recheck_all();

    app.run();
}
