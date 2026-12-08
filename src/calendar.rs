use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSBackingStoreType, NSBox, NSBoxType, NSButton,
    NSColor, NSDatePicker, NSDatePickerElementFlags, NSDatePickerStyle, NSFocusRingType, NSFont,
    NSFontWeightLight, NSMainMenuWindowLevel, NSPanel, NSRunningApplication, NSTextAlignment,
    NSTextField, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState,
    NSVisualEffectView, NSWindowCollectionBehavior, NSWindowDidResignKeyNotification,
    NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{
    NSDate, NSDateFormatter, NSDateFormatterStyle, NSNotification, NSNotificationCenter,
    NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};

// KDE Plasma's digital-clock popup: a live clock with seconds and the full date over a
// spacious month calendar, styled with the same frosted-glass translucency as the bar itself.
// The month grid is AppKit's own graphical `NSDatePicker` — it already does month navigation,
// locale-aware weekday order, and today-highlighting.
const PANEL_PADDING: f64 = 24.0;
const MIN_CONTENT_WIDTH: f64 = 300.0;
const CLOCK_FONT_SIZE: f64 = 34.0;
const DATE_FONT_SIZE: f64 = 14.0;
const CLOCK_DATE_GAP: f64 = 4.0;
const DIVIDER_GAP: f64 = 14.0;
// The graphical picker draws much smaller than KDE's calendar at its natural size, and has no
// API to lay out bigger — scaling its bounds is the only way to enlarge it, and it renders
// sharply at that scale since it's all vector drawing.
const CALENDAR_SCALE: f64 = 2.0;

struct CalendarState {
    generation: u64,
    panel: Retained<CalendarPanel>,
    blur: Retained<NSVisualEffectView>,
    tint: Retained<NSBox>,
    clock_label: Retained<NSTextField>,
    date_label: Retained<NSTextField>,
    // Scoped to this exact panel instance, so each `show()` registers its own and `close()`
    // removes it — same reasoning as apps_menu.rs's observers.
    resign_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    // Restored on close for the same reason as apps_menu.rs's `previous_app`: we activate
    // ourselves to become key, and kock has nothing visible to hand focus back from.
    previous_app: Option<Retained<NSRunningApplication>>,
}

thread_local! {
    static CALENDAR: RefCell<Option<CalendarState>> = const { RefCell::new(None) };
    static CALENDAR_GENERATION: Cell<u64> = const { Cell::new(0) };
}

fn time_with_seconds_text() -> Retained<NSString> {
    NSDateFormatter::localizedStringFromDate_dateStyle_timeStyle(
        &NSDate::now(),
        NSDateFormatterStyle::NoStyle,
        NSDateFormatterStyle::MediumStyle,
    )
}

fn full_date_text() -> Retained<NSString> {
    NSDateFormatter::localizedStringFromDate_dateStyle_timeStyle(
        &NSDate::now(),
        NSDateFormatterStyle::FullStyle,
        NSDateFormatterStyle::NoStyle,
    )
}

fn schedule_clock_tick(generation: u64) {
    let _ = DispatchQueue::main().after(
        Duration::from_secs(1)
            .try_into()
            .expect("1s fits in a DispatchTime delta"),
        move || {
            let still_open = CALENDAR.with(|c| {
                let borrow = c.borrow();
                let Some(state) = borrow.as_ref() else {
                    return false;
                };
                if state.generation != generation {
                    return false;
                }
                state.clock_label.setStringValue(&time_with_seconds_text());
                state.date_label.setStringValue(&full_date_text());
                true
            });
            if still_open {
                schedule_clock_tick(generation);
            }
        },
    );
}

pub(crate) fn apply_opacity() {
    let opacity = crate::settings::current().calendar_opacity;
    CALENDAR.with(|c| {
        if let Some(state) = c.borrow().as_ref() {
            state.blur.setAlphaValue((opacity * 2.0).min(1.0));
            state.tint.setAlphaValue((opacity * 2.0 - 1.0).max(0.0));
        }
    });
}

pub fn close() {
    if let Some(state) = CALENDAR.with(|c| c.borrow_mut().take()) {
        unsafe {
            NSNotificationCenter::defaultCenter().removeObserver(state.resign_observer.as_ref())
        };
        state.panel.orderOut(None);
        if let Some(previous_app) = state.previous_app.filter(|app| !app.isTerminated()) {
            previous_app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
        }
    }
}

/// A click on the clock — toggles, same convention as the Applications button.
pub fn show(_clock: &NSButton) {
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
    let calendar_size = NSSize::new(
        natural.width * CALENDAR_SCALE,
        natural.height * CALENDAR_SCALE,
    );

    let clock_label = NSTextField::labelWithString(&time_with_seconds_text(), mtm);
    clock_label.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(
        CLOCK_FONT_SIZE,
        unsafe { NSFontWeightLight },
    )));
    clock_label.setAlignment(NSTextAlignment::Center);
    clock_label.sizeToFit();
    let clock_height = clock_label.frame().size.height;

    let date_label = NSTextField::labelWithString(&full_date_text(), mtm);
    date_label.setFont(Some(&NSFont::systemFontOfSize(DATE_FONT_SIZE)));
    date_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
    date_label.setAlignment(NSTextAlignment::Center);
    date_label.sizeToFit();
    let date_height = date_label.frame().size.height;

    let content_width = calendar_size
        .width
        .max(clock_label.frame().size.width)
        .max(date_label.frame().size.width)
        .max(MIN_CONTENT_WIDTH);
    let panel_size = NSSize::new(
        content_width + PANEL_PADDING * 2.0,
        PANEL_PADDING * 2.0
            + clock_height
            + CLOCK_DATE_GAP
            + date_height
            + DIVIDER_GAP
            + 1.0
            + DIVIDER_GAP
            + calendar_size.height,
    );

    // Sits on top of the bar, flush with the screen's bottom-right corner even though the
    // Show Desktop button sits to the right of the clock.
    let bar_frame = main_panel.frame();
    let panel_frame = NSRect::new(
        NSPoint::new(
            bar_frame.origin.x + bar_frame.size.width - panel_size.width,
            bar_frame.origin.y + crate::BAR_HEIGHT,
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

    // Same translucent frosted-glass recipe and opacity curve as the bar itself (see
    // `main::apply_opacity`).
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(false);

    let bounds = NSRect::new(NSPoint::new(0.0, 0.0), panel_size);
    let content_view = NSView::initWithFrame(NSView::alloc(mtm), bounds);
    panel.setContentView(Some(&content_view));

    let opacity = crate::settings::current().calendar_opacity;

    let blur = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), bounds);
    blur.setMaterial(NSVisualEffectMaterial::HUDWindow);
    blur.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    blur.setState(NSVisualEffectState::Active);
    blur.setAlphaValue((opacity * 2.0).min(1.0));
    content_view.addSubview(&blur);

    let tint = NSBox::initWithFrame(NSBox::alloc(mtm), bounds);
    tint.setBoxType(NSBoxType::Custom);
    tint.setBorderWidth(0.0);
    tint.setCornerRadius(0.0);
    tint.setFillColor(&NSColor::windowBackgroundColor());
    tint.setAlphaValue((opacity * 2.0 - 1.0).max(0.0));
    content_view.addSubview(&tint);

    let clock_y = panel_size.height - PANEL_PADDING - clock_height;
    clock_label.setFrame(NSRect::new(
        NSPoint::new(PANEL_PADDING, clock_y),
        NSSize::new(content_width, clock_height),
    ));
    content_view.addSubview(&clock_label);

    let date_y = clock_y - CLOCK_DATE_GAP - date_height;
    date_label.setFrame(NSRect::new(
        NSPoint::new(PANEL_PADDING, date_y),
        NSSize::new(content_width, date_height),
    ));
    content_view.addSubview(&date_label);

    let divider_y = date_y - DIVIDER_GAP - 1.0;
    let divider = NSBox::initWithFrame(
        NSBox::alloc(mtm),
        NSRect::new(
            NSPoint::new(PANEL_PADDING, divider_y),
            NSSize::new(content_width, 1.0),
        ),
    );
    divider.setBoxType(NSBoxType::Custom);
    divider.setBorderWidth(0.0);
    divider.setCornerRadius(0.0);
    divider.setFillColor(&NSColor::separatorColor());
    content_view.addSubview(&divider);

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

    let generation = CALENDAR_GENERATION.with(|g| {
        let next = g.get().wrapping_add(1);
        g.set(next);
        next
    });
    let resign_observer = subscribe_resign_notifications(&panel);
    CALENDAR.with(|c| {
        *c.borrow_mut() = Some(CalendarState {
            generation,
            panel,
            blur,
            tint,
            clock_label,
            date_label,
            resign_observer,
            previous_app,
        })
    });
    schedule_clock_tick(generation);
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
