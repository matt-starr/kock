use objc2::rc::Retained;
use objc2::{define_class, msg_send, AnyThread};
use objc2_app_kit::{NSButton, NSMenuItem, NSUserInterfaceItemIdentification};
use objc2_foundation::{NSObject, NSString};

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and ButtonTarget doesn't implement
    // Drop, so no `dealloc` override is needed.
    #[unsafe(super(NSObject))]
    #[name = "BarProtoButtonTarget"]
    pub struct ButtonTarget;

    impl ButtonTarget {
        // NSButton's target/action requires a real Objective-C selector — there's no
        // block-based click API on NSButton the way there is for e.g. NSMenuItem, so this
        // tiny delegate class is the one bit of genuine Objective-C subclassing Phase 3
        // needs. One shared instance of this class serves every button and menu item; each
        // click reads its own context back from the sender rather than from any state held
        // here.
        //
        // The icon's identifier holds the app's bundle id (icons are grouped by app, and a
        // pinned app might not even be running — a pid wouldn't survive that or a relaunch),
        // so a plain click raises that app's first window if it has one, or launches it if
        // not. There's no way yet to click straight to a *specific* window when there's more
        // than one open — that's what `raiseWindow:` (via the hover menu) is for.
        //
        // The one exception is the app you're already working in: raising what's already
        // frontmost would be a click that visibly does nothing, so that case minimizes
        // instead, KDE-style. `taskbar::is_active` is the same test that decides whether the
        // icon draws its active shading, so the rule stays honest in both directions — a
        // shaded icon is exactly the one a click will put away.
        #[unsafe(method(buttonClicked:))]
        fn button_clicked(&self, sender: &NSButton) {
            let Some(bundle_id) = sender.identifier() else {
                return;
            };
            let bundle_id = bundle_id.to_string();
            match crate::taskbar::slots().into_iter().find(|s| s.bundle_id == bundle_id) {
                Some(slot) if crate::taskbar::is_active(&slot) => {
                    // `is_active` already implies an on-screen window, so this app is running
                    // and has a pid — the guard is just to avoid an unwrap.
                    if let Some(pid) = slot.pid {
                        crate::model::minimize_app(pid);
                    }
                }
                Some(slot) if !slot.windows.is_empty() => {
                    crate::model::raise(slot.windows[0].window_id);
                }
                _ => crate::taskbar::launch(&bundle_id),
            }
        }

        // Wired up per-row on the hover popup (see hover_view.rs) — the tag there is a
        // specific CGWindowID, not a bundle id, since each row picks one exact window.
        // Closing the popup here (rather than leaving it to the next mouseExited) is what
        // makes clicking a row feel immediate instead of leaving a now-irrelevant popup
        // hanging open.
        #[unsafe(method(raiseWindow:))]
        fn raise_window(&self, sender: &NSButton) {
            crate::model::raise(sender.tag() as u32);
            crate::hover_view::close_popup();
        }

        // Wired up on each icon's right-click menu (see main.rs's render_windows) — the
        // bundle id travels via `representedObject` rather than `tag`/`identifier` since
        // those belong to the icon button, not this menu item. Re-rendering immediately
        // rather than waiting for the next poll is what makes the pin state change feel like
        // it actually did something.
        #[unsafe(method(togglePin:))]
        fn toggle_pin(&self, sender: &NSMenuItem) {
            let Some(bundle_id) = sender.representedObject() else {
                return;
            };
            let Some(bundle_id) = bundle_id.downcast_ref::<NSString>() else {
                return;
            };
            crate::pins::toggle(&bundle_id.to_string());
            crate::render_windows();
        }

        // Wired up on the permanent Applications button (see main.rs) — pops the app list.
        #[unsafe(method(showApplicationsMenu:))]
        fn show_applications_menu(&self, sender: &NSButton) {
            crate::apps_menu::show(sender);
        }

        // Wired up per-cell on the Applications menu grid (see apps_menu.rs) — the bundle id
        // travels via `identifier`, same convention as the taskbar icons themselves, since
        // grid cells are plain `NSButton`s rather than `NSMenuItem`s. Closing the menu here
        // (rather than leaving it to the next resign-key) is what makes picking an app feel
        // immediate instead of leaving a now-irrelevant grid hanging open.
        //
        // Same "raise if it already has a window, launch otherwise" rule as `buttonClicked:`
        // above — without this, picking an already-running (but closed/minimized) app from
        // the grid would relaunch/reopen it via `taskbar::launch` instead of just bringing its
        // existing window forward.
        #[unsafe(method(launchGridApp:))]
        fn launch_grid_app(&self, sender: &NSButton) {
            let Some(bundle_id) = sender.identifier() else {
                return;
            };
            let bundle_id = bundle_id.to_string();
            crate::apps_menu::close_for_launch();
            match crate::taskbar::slots().into_iter().find(|s| s.bundle_id == bundle_id) {
                Some(slot) if !slot.windows.is_empty() => {
                    crate::model::raise(slot.windows[0].window_id);
                }
                _ => crate::taskbar::launch(&bundle_id),
            }
        }
    }
);

impl ButtonTarget {
    pub fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}
