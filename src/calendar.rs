use std::cell::RefCell;
use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSBackingStoreType, NSButton, NSDatePicker,
    NSDatePickerElementFlags, NSDatePickerStyle, NSFocusRingType, NSFont, NSMainMenuWindowLevel, NSPanel,
    NSRunningApplication, NSTextAlignment, NSTextField, NSView, NSWindowCollectionBehavior,
    NSWindowDidResignKeyNotification, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{
    NSDate, NSDateFormatter, NSDateFormatterStyle, NSNotification, NSNotificationCenter,
    NSObjectProtocol, NSPoint, NSRect, NSSize,
};

// KDE Plasma's digital-clock popup: the full date as a header over a month calendar. The
// month grid itself is AppKit's own graphical `NSDatePicker` rather than a hand-built one — it
// already does month navigation, locale-aware weekday order and today-highlighting.
const PANEL_PADDING: f64 = 12.0;
const HEADER_FONT_SIZE: f64 = 15.0;
const HEADER_GAP: f64 = 8.0;
// The graphical picker draws much smaller than KDE's calendar at its natural size, and has no
// API to lay out bigger — scaling its bounds is the only way to enlarge it, and it renders
// sharply at that scale since it's all vector drawing.
const CALENDAR_SCALE: f64 = 1.5;

struct CalendarState {
    panel: Retained<CalendarPanel>,
    // Scoped to this exact panel instance, so each `show()` registers its own and `close()`
    // removes it — same reasoning as apps_menu.rs's observers.
    resign_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    // Restored on close for the same reason as apps_menu.rs's `previous_app`: we activate
    // ourselves to become key, and kock has nothing visible to hand focus back from.
    previous_app: Option<Retained<NSRunningApplication>>,
}

thread_local! {
    static CALENDAR: RefCell<Option<CalendarState>> = const { RefCell::new(None) };
}

pub fn close() {
    if let Some(state) = CALENDAR.with(|c| c.borrow_mut().take()) {
        unsafe { NSNotificationCenter::defaultCenter().removeObserver(state.resign_observer.as_ref()) };
        state.panel.orderOut(None);
        if let Some(previous_app) = state.previous_app.filter(|app| !app.isTerminated()) {
            previous_app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
        }
    }
}

/// A click on the clock — toggles, same convention as the Applications button.
pub fn show(clock: &NSButton) {
    if CALENDAR.with(|c| c.borrow().is_some()) {
        close();
        return;
    }

    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    let previous_app = NSWorkspace::sharedWorkspace().frontmostApplication();
    let Some(main_panel) = crate::PANEL.with(|p| p.borrow().clone()) else {
        return;
    };

    let picker = NSDatePicker::new(mtm);
    picker.setDatePickerStyle(NSDatePickerStyle::ClockAndCalendar);
    picker.setDatePickerElements(NSDatePickerElementFlags::YearMonthDay);
    picker.setBezeled(false);
    picker.setBordered(false);
    picker.setDrawsBackground(false);
    // The panel becoming key hands the picker first responder, and its focus ring would
    // otherwise outline the whole calendar the moment it opens.
    picker.setFocusRingType(NSFocusRingType::None);
    picker.setDateValue(&NSDate::now());
    picker.sizeToFit();
    let natural = picker.frame().size;
    let calendar_size = NSSize::new(natural.width * CALENDAR_SCALE, natural.height * CALENDAR_SCALE);

    let header = NSTextField::labelWithString(
        &NSDateFormatter::localizedStringFromDate_dateStyle_timeStyle(
            &NSDate::now(),
            NSDateFormatterStyle::FullStyle,
            NSDateFormatterStyle::NoStyle,
        ),
        mtm,
    );
    header.setFont(Some(&NSFont::boldSystemFontOfSize(HEADER_FONT_SIZE)));
    header.setAlignment(NSTextAlignment::Center);
    header.sizeToFit();
    let header_height = header.frame().size.height;

    let content_width = calendar_size.width.max(header.frame().size.width);
    let panel_size = NSSize::new(
        content_width + PANEL_PADDING * 2.0,
        PANEL_PADDING * 2.0 + header_height + HEADER_GAP + calendar_size.height,
    );

    // Sits on top of the bar, right-aligned with the clock's right edge — which is the
    // screen's, so this never spills off it the way left-aligning to the clock would.
    let clock_frame_screen = main_panel.convertRectToScreen(clock.frame());
    let panel_frame = NSRect::new(
        NSPoint::new(
            clock_frame_screen.origin.x + clock_frame_screen.size.width - panel_size.width,
            main_panel.frame().origin.y + crate::BAR_HEIGHT,
        ),
        panel_size,
    );

    // Not `NonactivatingPanel`: it has to become key so that clicking anywhere else resigns
    // it and closes the popup, exactly like the Applications menu.
    let panel = CalendarPanel::new(mtm, panel_frame, NSWindowStyleMask::Borderless);
    panel.setLevel(NSMainMenuWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    panel.setHidesOnDeactivate(false);
    unsafe { panel.setReleasedWhenClosed(false) };

    let content_view = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), panel_size),
    );
    panel.setContentView(Some(&content_view));

    header.setFrame(NSRect::new(
        NSPoint::new(PANEL_PADDING, panel_size.height - PANEL_PADDING - header_height),
        NSSize::new(content_width, header_height),
    ));
    content_view.addSubview(&header);

    // Frame at the scaled size, bounds at the natural size — that pairing is what makes the
    // picker draw (and hit-test) its natural layout scaled up to fill the frame.
    picker.setFrame(NSRect::new(
        NSPoint::new(
            PANEL_PADDING + (content_width - calendar_size.width) / 2.0,
            PANEL_PADDING,
        ),
        calendar_size,
    ));
    picker.setBoundsSize(natural);
    content_view.addSubview(&picker);

    // Same activation dance as apps_menu.rs (see the comment there): an Accessory app's panel
    // can't become key, and so can't resign key on an outside click, unless the app is active.
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    panel.orderFrontRegardless();
    panel.makeKeyWindow();

    let resign_observer = subscribe_resign_notifications(&panel);
    CALENDAR.with(|c| {
        *c.borrow_mut() = Some(CalendarState {
            panel,
            resign_observer,
            previous_app,
        })
    });
}

fn subscribe_resign_notifications(
    panel: &CalendarPanel,
) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    let block = RcBlock::new(move |_note: NonNull<NSNotification>| {
        close();
    });
    unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSWindowDidResignKeyNotification),
            Some(panel),
            None,
            &block,
        )
    }
}

define_class!(
    // SAFETY: NSPanel has no subclassing requirements beyond what's overridden here, and
    // CalendarPanel doesn't implement Drop, so no `dealloc` override is needed.
    #[unsafe(super(NSPanel))]
    #[name = "KockCalendarPanel"]
    struct CalendarPanel;

    impl CalendarPanel {
        // See apps_menu.rs's `AppsMenuPanel` — a borderless panel won't become key otherwise.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        // Escape with nothing else to handle it ends up here at the end of the responder chain.
        #[unsafe(method(cancelOperation:))]
        fn cancel_operation(&self, _sender: Option<&AnyObject>) {
            close();
        }
    }
);

impl CalendarPanel {
    fn new(mtm: MainThreadMarker, frame: NSRect, style: NSWindowStyleMask) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe {
            msg_send![
                super(this),
                initWithContentRect: frame,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        }
    }
}
