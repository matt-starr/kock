mod ax;
mod button_target;
mod model;

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::{sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSButton, NSCellImagePosition,
    NSImageScaling, NSMainMenuWindowLevel, NSPanel, NSRunningApplication, NSScreen,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use button_target::ButtonTarget;

const BAR_HEIGHT: f64 = 44.0;
const BUTTON_WIDTH: f64 = 180.0;
const BUTTON_MARGIN: f64 = 2.0;
const MAX_TITLE_CHARS: usize = 24;

thread_local! {
    // Set once in `main`; read by `render_windows`, which must be a plain `fn()` (no
    // captures) to satisfy `model::start`'s signature — see that function's doc comment.
    static PANEL: RefCell<Option<Retained<NSPanel>>> = const { RefCell::new(None) };
    // One shared target for every button — see button_target.rs for why a single instance
    // is enough (the window to raise is read from the sender's `tag`, not from any state
    // held here).
    static BUTTON_TARGET: RefCell<Option<Retained<ButtonTarget>>> = const { RefCell::new(None) };
}

fn render_windows() {
    PANEL.with(|p| {
        let Some(panel) = p.borrow().clone() else {
            return;
        };
        let mtm = MainThreadMarker::new().expect("must run on the main thread");
        let content_view = panel.contentView().expect("panel has no content view");

        for view in content_view.subviews().iter() {
            view.removeFromSuperview();
        }

        for (i, window) in model::current().iter().enumerate() {
            let x = i as f64 * BUTTON_WIDTH;
            let rect = NSRect::new(
                NSPoint::new(x + BUTTON_MARGIN, BUTTON_MARGIN),
                NSSize::new(BUTTON_WIDTH - BUTTON_MARGIN * 2.0, BAR_HEIGHT - BUTTON_MARGIN * 2.0),
            );

            let button = NSButton::initWithFrame(NSButton::alloc(mtm), rect);
            button.setBordered(false);
            button.setTitle(&NSString::from_str(&truncate(&window.title, MAX_TITLE_CHARS)));
            button.setImagePosition(NSCellImagePosition::ImageLeft);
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
        }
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

    let screen = NSScreen::mainScreen(mtm).expect("no main screen");
    let screen_frame = screen.frame();

    let panel_frame = NSRect::new(
        NSPoint::new(screen_frame.origin.x, screen_frame.origin.y),
        NSSize::new(screen_frame.size.width, BAR_HEIGHT),
    );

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

    PANEL.with(|p| *p.borrow_mut() = Some(panel.clone()));
    BUTTON_TARGET.with(|t| *t.borrow_mut() = Some(ButtonTarget::new()));

    // `orderFrontRegardless`, not `makeKeyAndOrderFront` — this is the whole point of the
    // spike: showing the panel must not steal key/focus from whatever the user was doing.
    panel.orderFrontRegardless();

    model::start(render_windows);

    app.run();
}
