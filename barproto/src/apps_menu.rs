use objc2::{sel, MainThreadMarker};
use objc2_app_kit::{NSButton, NSMenu, NSMenuItem};
use objc2_foundation::{NSPoint, NSString};

use crate::apps;
use crate::BUTTON_TARGET;

/// Pops up a plain alphabetical list of every discovered app, positioned above the
/// Applications button — a normal blocking menu is exactly right here (unlike the taskbar's
/// hover preview), since this is a deliberate click, not a hover.
pub fn show(button: &NSButton) {
    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    let menu = NSMenu::new(mtm);
    let target = BUTTON_TARGET.with(|t| t.borrow().clone());

    for app in apps::installed_apps() {
        let item = NSMenuItem::new(mtm);
        item.setTitle(&NSString::from_str(&app.name));
        unsafe {
            item.setRepresentedObject(Some(&NSString::from_str(&app.bundle_id)));
            item.setAction(Some(sel!(launchApp:)));
        }
        if let Some(target) = &target {
            unsafe { item.setTarget(Some(target)) };
        }
        menu.addItem(&item);
    }

    let location = NSPoint::new(0.0, button.frame().size.height);
    menu.popUpMenuPositioningItem_atLocation_inView(None, location, Some(button));
}
