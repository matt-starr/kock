use objc2::rc::Retained;
use objc2::{define_class, msg_send, AnyThread};
use objc2_app_kit::NSButton;
use objc2_foundation::NSObject;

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
        // The icon's tag holds the app's pid (icons are grouped by app, not by window — see
        // model::current_grouped), so a plain click always raises that app's first window;
        // there's no way yet to click straight to a *specific* one when there's more than
        // one — that's what `raiseWindow:` (via the hover menu) is for.
        #[unsafe(method(buttonClicked:))]
        fn button_clicked(&self, sender: &NSButton) {
            let pid = sender.tag() as i32;
            if let Some(window) = crate::model::current_grouped()
                .into_iter()
                .find(|app| app.pid == pid)
                .and_then(|app| app.windows.into_iter().next())
            {
                crate::model::raise(window.window_id);
            }
        }

        // Wired up per-row on the hover popup (see hover_view.rs) — the tag there is a
        // specific CGWindowID, not a pid, since each row picks one exact window. Closing the
        // popup here (rather than leaving it to the next mouseExited) is what makes clicking
        // a row feel immediate instead of leaving a now-irrelevant popup hanging open.
        #[unsafe(method(raiseWindow:))]
        fn raise_window(&self, sender: &NSButton) {
            crate::model::raise(sender.tag() as u32);
            crate::hover_view::close_popup();
        }
    }
);

impl ButtonTarget {
    pub fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}
