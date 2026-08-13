mod ax;
mod button_target;
mod model;

use std::cell::RefCell;
use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDidChangeScreenParametersNotification,
    NSBackingStoreType, NSButton, NSCellImagePosition, NSFont, NSImageScaling,
    NSMainMenuWindowLevel, NSPanel, NSRunningApplication, NSScreen, NSTextAlignment, NSTextField,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    NSDate, NSDateFormatter, NSDateFormatterStyle, NSNotification, NSNotificationCenter, NSPoint,
    NSRect, NSSize, NSString,
};

use button_target::ButtonTarget;

// Easiest-possible config knob: flip and rebuild to bring titles back. Defaults off per
// request — a real runtime toggle needs a trigger mechanism (global hotkey or a bar button)
// that doesn't exist yet.
const SHOW_TITLES: bool = false;

const BAR_HEIGHT: f64 = 44.0;
const BUTTON_WIDTH: f64 = 180.0;
const ICON_BUTTON_WIDTH: f64 = 44.0;
const BUTTON_MARGIN: f64 = 2.0;
const MAX_TITLE_CHARS: usize = 24;
const CLOCK_WIDTH: f64 = 70.0;
const CLOCK_FONT_SIZE: f64 = 15.0;

thread_local! {
    // Set once in `main`; read by `render_windows`, which must be a plain `fn()` (no
    // captures) to satisfy `model::start`'s signature — see that function's doc comment.
    static PANEL: RefCell<Option<Retained<NSPanel>>> = const { RefCell::new(None) };
    // One shared target for every button — see button_target.rs for why a single instance
    // is enough (the window to raise is read from the sender's `tag`, not from any state
    // held here).
    static BUTTON_TARGET: RefCell<Option<Retained<ButtonTarget>>> = const { RefCell::new(None) };
    // The window buttons `render_windows` tears down and rebuilds every cycle. Tracked
    // explicitly (rather than clearing every subview of the content view) so permanent
    // corner widgets like `CLOCK` survive redraws instead of being wiped along with them.
    static BUTTONS: RefCell<Vec<Retained<NSButton>>> = RefCell::new(Vec::new());
    static CLOCK: RefCell<Option<Retained<NSTextField>>> = const { RefCell::new(None) };
}

fn clock_text() -> Retained<NSString> {
    NSDateFormatter::localizedStringFromDate_dateStyle_timeStyle(
        &NSDate::now(),
        NSDateFormatterStyle::NoStyle,
        NSDateFormatterStyle::ShortStyle,
    )
}

fn bar_frame(mtm: MainThreadMarker) -> NSRect {
    // Deliberately not `NSScreen::mainScreen` — that's documented as "the screen containing
    // the window with keyboard focus", and this panel never takes focus, so it tracked
    // whichever *other* app/display the user was actively using instead of staying put.
    // `screens()[0]` is guaranteed by Apple's docs to always be the display with the menu
    // bar — i.e. the actual primary display from System Settings > Displays — regardless of
    // where the user's attention currently is.
    let screen = NSScreen::screens(mtm)
        .iter()
        .next()
        .expect("no screens");
    let screen_frame = screen.frame();
    NSRect::new(
        NSPoint::new(screen_frame.origin.x, screen_frame.origin.y),
        NSSize::new(screen_frame.size.width, BAR_HEIGHT),
    )
}

// Re-applies the current main screen's frame to the panel and clock. Called once at startup
// and again on every `NSApplicationDidChangeScreenParametersNotification` — without this, the
// panel keeps whatever size/position it had at launch, so connecting/disconnecting a monitor
// (or just switching which display is "main") leaves it sized for a screen that's no longer
// the one it's sitting on.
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
            let height = field.frame().size.height;
            field.setFrameOrigin(NSPoint::new(
                frame.size.width - CLOCK_WIDTH - BUTTON_MARGIN,
                (BAR_HEIGHT - height) / 2.0,
            ));
        }
    });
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
    // barproto runs for the process lifetime and never tears this down.
    std::mem::forget(block);
}

fn update_clock() {
    CLOCK.with(|c| {
        if let Some(field) = c.borrow().as_ref() {
            field.setStringValue(&clock_text());
        }
    });
}

fn render_windows() {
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

        let button_width = if SHOW_TITLES { BUTTON_WIDTH } else { ICON_BUTTON_WIDTH };

        let mut buttons = Vec::new();
        for (i, window) in model::current().iter().enumerate() {
            let x = i as f64 * button_width;
            let rect = NSRect::new(
                NSPoint::new(x + BUTTON_MARGIN, BUTTON_MARGIN),
                NSSize::new(button_width - BUTTON_MARGIN * 2.0, BAR_HEIGHT - BUTTON_MARGIN * 2.0),
            );

            let button = NSButton::initWithFrame(NSButton::alloc(mtm), rect);
            button.setBordered(false);
            if SHOW_TITLES {
                button.setTitle(&NSString::from_str(&truncate(&window.title, MAX_TITLE_CHARS)));
                button.setImagePosition(NSCellImagePosition::ImageLeft);
            } else {
                button.setImagePosition(NSCellImagePosition::ImageOnly);
            }
            button.setImageScaling(NSImageScaling::ScaleProportionallyDown);
            if let Some(icon) = NSRunningApplication::runningApplicationWithProcessIdentifier(
                window.pid,
            )
            .and_then(|app| app.icon())
            {
                button.setImage(Some(&icon));
            }

            // CGWindowID fits comfortably in NSInteger; `buttonClicked:` reads it back via
            // `sender.tag()` to know which window to raise.
            button.setTag(window.window_id as isize);
            let target = BUTTON_TARGET.with(|t| t.borrow().clone());
            if let Some(target) = &target {
                unsafe { button.setTarget(Some(target)) };
                unsafe { button.setAction(Some(sel!(buttonClicked:))) };
            }

            content_view.addSubview(&button);
            buttons.push(button);
        }
        BUTTONS.with(|b| *b.borrow_mut() = buttons);

        // `addSubview:` on a view already in the hierarchy just reorders it to the front
        // rather than adding a duplicate, so this keeps the clock above the window buttons
        // even once enough of them are open to reach the right edge of the bar.
        CLOCK.with(|c| {
            if let Some(field) = c.borrow().as_ref() {
                content_view.addSubview(field);
            }
        });
    });
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut truncated: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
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
    // this it would free itself the moment anything ordered it out — nothing else in this
    // spike holds a strong reference beyond `panel` itself living on main()'s stack.
    unsafe { panel.setReleasedWhenClosed(false) };

    let content_view = panel.contentView().expect("panel has no content view");
    let clock_field = NSTextField::labelWithString(&clock_text(), mtm);
    clock_field.setFont(Some(&NSFont::systemFontOfSize(CLOCK_FONT_SIZE)));
    clock_field.setAlignment(NSTextAlignment::Right);
    // `labelWithString` sizes the field to its default (small) font; `sizeToFit` recomputes
    // that to match the font we just set, and its height is what we vertically center in the
    // bar. Its width/origin get overwritten by the `setFrame` below, since we want a fixed
    // column pinned to the right edge, not one that grows/shrinks with the current text.
    clock_field.sizeToFit();
    let clock_height = clock_field.frame().size.height;
    let clock_rect = NSRect::new(
        NSPoint::new(
            panel_frame.size.width - CLOCK_WIDTH - BUTTON_MARGIN,
            (BAR_HEIGHT - clock_height) / 2.0,
        ),
        NSSize::new(CLOCK_WIDTH - BUTTON_MARGIN, clock_height),
    );
    clock_field.setFrame(clock_rect);
    content_view.addSubview(&clock_field);
    CLOCK.with(|c| *c.borrow_mut() = Some(clock_field));

    PANEL.with(|p| *p.borrow_mut() = Some(panel.clone()));
    BUTTON_TARGET.with(|t| *t.borrow_mut() = Some(ButtonTarget::new()));

    // `orderFrontRegardless`, not `makeKeyAndOrderFront` — this is the whole point of the
    // spike: showing the panel must not steal key/focus from whatever the user was doing.
    panel.orderFrontRegardless();

    subscribe_screen_notifications();
    model::start(render_windows);

    app.run();
}
