use objc2::rc::Retained;
use objc2::{AnyThread, define_class, msg_send};
use objc2_app_kit::{
    NSButton, NSColorWell, NSMenuItem, NSSegmentedControl, NSSlider,
    NSUserInterfaceItemIdentification,
};
use objc2_foundation::{NSObject, NSString};

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and ButtonTarget doesn't implement
    // Drop, so no `dealloc` override is needed.
    #[unsafe(super(NSObject))]
    #[name = "KockButtonTarget"]
    pub struct ButtonTarget;

    impl ButtonTarget {
        // NSButton's target/action requires a real Objective-C selector — there's no
        // block-based click API on NSButton the way there is for e.g. NSMenuItem, so this
        // tiny delegate class is the one bit of genuine Objective-C subclassing the bar
        // needs. One shared instance of this class serves every button and menu item; each
        // click reads its own context back from the sender rather than from any state held
        // here.
        //
        // The icon's identifier holds its `Slot::key` — bundle id plus pid, so two instances of
        // one app (two Firefox profiles, say) resolve to their own icon rather than both
        // landing on whichever came first. A plain click raises that instance's first window if
        // it has one, or launches/reopens it if not. There's no way yet to click straight to a
        // *specific* window when there's more than one open — that's what `raiseWindow:` (via
        // the hover menu) is for.
        //
        // The one exception is the app you're already working in: raising what's already
        // frontmost would be a click that visibly does nothing, so that case minimizes
        // instead, KDE-style. `taskbar::is_active` is the same test that decides whether the
        // icon draws its active shading, so the rule stays honest in both directions — a
        // shaded icon is exactly the one a click will put away.
        #[unsafe(method(buttonClicked:))]
        fn button_clicked(&self, sender: &NSButton) {
            let Some(key) = sender.identifier() else {
                return;
            };
            match crate::taskbar::slot_for_key(&key.to_string()) {
                Some(slot) if crate::taskbar::is_active(&slot) => {
                    // `is_active` already implies an on-screen window, so this app is running
                    // and has a pid — the guard is just to avoid an unwrap.
                    if let Some(pid) = slot.pid {
                        crate::model::minimize_app(pid);
                    }
                }
                Some(slot) if !slot.windows.is_empty() => {
                    crate::show_desktop::clear();
                    crate::model::raise(slot.windows[0].window_id);
                }
                Some(slot) => {
                    crate::show_desktop::clear();
                    crate::taskbar::launch(&slot.bundle_id, slot.pid);
                }
                // The icon this click came from is no longer in the model — the app quit
                // between the render and the click. Deliberately nothing rather than falling
                // back to a launch: the key names an instance that's gone, and relaunching the
                // app isn't what a click on a stale icon asked for.
                None => {}
            }
        }

        // Wired up per-row on the hover popup (see hover_view.rs) — the tag there is a
        // specific CGWindowID, not a bundle id, since each row picks one exact window.
        // Closing the popup here (rather than leaving it to the next mouseExited) is what
        // makes clicking a row feel immediate instead of leaving a now-irrelevant popup
        // hanging open.
        #[unsafe(method(raiseWindow:))]
        fn raise_window(&self, sender: &NSButton) {
            crate::show_desktop::clear();
            crate::model::raise(sender.tag() as u32);
            crate::hover_view::close_popup();
        }

        // The ✕ on a hover-popup tile/row; the tag is the window id, same as `raiseWindow:`.
        #[unsafe(method(forceQuitWindow:))]
        fn force_quit_window(&self, sender: &NSButton) {
            crate::model::force_quit(sender.tag() as u32);
            crate::hover_view::close_popup();
        }

        // Wired up on each icon's right-click menu (see main.rs's render_windows) — the
        // bundle id travels via `representedObject` rather than `tag`/`identifier` since
        // those belong to the icon button, not this menu item. Re-rendering immediately
        // rather than waiting for the next poll is what makes the pin state change feel like
        // it actually did something.
        //
        // A bundle id here even though the button itself carries a per-instance key: pins
        // persist across relaunches, so they can only ever name an app, never one of its
        // processes. With an app running twice, both its icons' menus therefore toggle the same
        // single pin — which is why `Slot::pinned` is read from the pin list rather than from
        // which pass built the slot, so both read "Unpin" together.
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

        // Wired up on the clock (see main.rs) — pops the month calendar.
        #[unsafe(method(showCalendar:))]
        fn show_calendar(&self, sender: &NSButton) {
            crate::calendar::show(sender);
        }

        // Wired up on the bottom-right Show Desktop strip (see main.rs) — toggles minimizing
        // all visible windows vs restoring them, KDE-style.
        #[unsafe(method(toggleShowDesktop:))]
        fn toggle_show_desktop(&self, _sender: &NSButton) {
            crate::show_desktop::toggle();
        }

        // Wired up on the bar's right-click menu and each icon's (see main.rs).
        #[unsafe(method(showSettings:))]
        fn show_settings(&self, _sender: &NSMenuItem) {
            crate::settings::show();
        }

        // The settings window's controls (see settings.rs) — each just hands its sender over,
        // since reading the new value back off the control is all there is to do here.
        #[unsafe(method(opacityChanged:))]
        fn opacity_changed(&self, sender: &NSSlider) {
            crate::settings::opacity_changed(sender);
        }

        #[unsafe(method(calendarOpacityChanged:))]
        fn calendar_opacity_changed(&self, sender: &NSSlider) {
            crate::settings::calendar_opacity_changed(sender);
        }

        #[unsafe(method(appearanceChanged:))]
        fn appearance_changed(&self, sender: &NSSegmentedControl) {
            crate::settings::appearance_changed(sender);
        }

        #[unsafe(method(highlightChanged:))]
        fn highlight_changed(&self, sender: &NSColorWell) {
            crate::settings::highlight_changed(sender);
        }

        #[unsafe(method(useAccentChanged:))]
        fn use_accent_changed(&self, sender: &NSButton) {
            crate::settings::use_accent_changed(sender);
        }

        #[unsafe(method(digitHotkeysChanged:))]
        fn digit_hotkeys_changed(&self, sender: &NSButton) {
            crate::settings::digit_hotkeys_changed(sender);
        }

        #[unsafe(method(optionTapChanged:))]
        fn option_tap_changed(&self, sender: &NSButton) {
            crate::settings::option_tap_changed(sender);
        }

        #[unsafe(method(windowPreviewsChanged:))]
        fn window_previews_changed(&self, sender: &NSButton) {
            crate::settings::window_previews_changed(sender);
        }

        #[unsafe(method(disableDockChanged:))]
        fn disable_dock_changed(&self, sender: &NSButton) {
            crate::settings::disable_dock_changed(sender);
        }

        #[unsafe(method(quitOnCloseChanged:))]
        fn quit_on_close_changed(&self, sender: &NSButton) {
            crate::settings::quit_on_close_changed(sender);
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
        //
        // Looked up by bundle id, not a slot key: a grid cell stands for an installed app, and
        // has no instance in mind to name (see `taskbar::slot_for_bundle_id`). `launch`
        // likewise gets `None` for its pid, so "this app" stays the unit here throughout.
        #[unsafe(method(launchGridApp:))]
        fn launch_grid_app(&self, sender: &NSButton) {
            let Some(bundle_id) = sender.identifier() else {
                return;
            };
            let bundle_id = bundle_id.to_string();
            crate::apps_menu::close_for_launch();
            crate::show_desktop::clear();
            match crate::taskbar::slot_for_bundle_id(&bundle_id) {
                Some(slot) if !slot.windows.is_empty() => {
                    crate::model::raise(slot.windows[0].window_id);
                }
                _ => crate::taskbar::launch(&bundle_id, None),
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
