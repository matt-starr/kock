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
        // needs. The window to raise comes from the button's `tag` (set to its CGWindowID
        // in `render_windows`), so one shared instance of this class serves every button.
        #[unsafe(method(buttonClicked:))]
        fn button_clicked(&self, sender: &NSButton) {
            crate::model::raise(sender.tag() as u32);
        }
    }
);

impl ButtonTarget {
    pub fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}
