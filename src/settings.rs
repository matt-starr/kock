use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
    NSApplicationActivationOptions, NSBackingStoreType, NSButton, NSColor, NSColorPanel,
    NSColorSpace, NSColorWell, NSColorWellStyle, NSControlStateValueOff, NSControlStateValueOn,
    NSRunningApplication, NSSegmentSwitchTracking, NSSegmentedControl, NSSlider, NSTextField,
    NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask, NSWindowWillCloseNotification,
    NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSNotification, NSNotificationCenter, NSObjectProtocol, NSPoint, NSRect, NSSize,
    NSString,
};

/// Whether the bar follows the system's light/dark setting or is pinned to one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appearance {
    System,
    Light,
    Dark,
}

impl Appearance {
    // Also the segment order in the settings window, so a segment index maps straight back.
    const ALL: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];

    fn key(self) -> &'static str {
        match self {
            Appearance::System => "system",
            Appearance::Light => "light",
            Appearance::Dark => "dark",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Appearance::System => "System",
            Appearance::Light => "Light",
            Appearance::Dark => "Dark",
        }
    }
}

#[derive(Clone)]
pub struct Settings {
    /// 0..1, where 0.5 is the plain frosted-glass bar — see `main::apply_opacity` for how the
    /// two halves of the range map onto the blur and the solid tint.
    pub opacity: f64,
    /// Same 0..1 curve for the calendar popup, defaulting much more opaque than the bar so the
    /// dates and live clock stay easy to read over busy windows.
    pub calendar_opacity: f64,
    pub appearance: Appearance,
    /// Option+1..9 clicks the Nth taskbar icon.
    pub digit_hotkeys: bool,
    /// A bare Option tap opens the Applications menu.
    pub option_tap: bool,
    /// sRGB components of the active/hover highlight, or `None` to follow the system accent.
    pub highlight: Option<(f64, f64, f64)>,
    /// Hovering an icon shows a thumbnail of each of its windows, rather than a list of titles.
    pub window_previews: bool,
    /// Keeps the native Dock from ever sliding in — see `apply_dock`.
    pub disable_dock: bool,
    /// Closing an app's last window quits the app — see `quit_on_close`. On by default.
    pub quit_on_close: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            opacity: 0.5,
            calendar_opacity: 0.85,
            appearance: Appearance::System,
            digit_hotkeys: true,
            option_tap: true,
            highlight: None,
            window_previews: true,
            disable_dock: false,
            quit_on_close: true,
        }
    }
}

thread_local! {
    // Same lazily-loaded single-source-of-truth arrangement as pins.rs: every mutation updates
    // this and persists it in the same call.
    static SETTINGS: RefCell<Option<Settings>> = const { RefCell::new(None) };
    static WINDOW: RefCell<Option<SettingsWindow>> = const { RefCell::new(None) };
}

// The two hotkey switches are read from the event tap's own thread (see hotkeys.rs), which
// can't reach the main thread's `SETTINGS`, so they're mirrored here on every update.
static DIGIT_HOTKEYS: AtomicBool = AtomicBool::new(true);
static OPTION_TAP: AtomicBool = AtomicBool::new(true);

pub fn digit_hotkeys_enabled() -> bool {
    DIGIT_HOTKEYS.load(Ordering::Relaxed)
}

pub fn option_tap_enabled() -> bool {
    OPTION_TAP.load(Ordering::Relaxed)
}

fn storage_path() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME must be set");
    PathBuf::from(home).join("Library/Application Support/kock/settings.txt")
}

/// `key=value` lines. Unknown keys and unparseable values are skipped rather than rejected, so
/// a hand-edited or older file still loads everything it can.
fn load() -> Settings {
    match fs::read_to_string(storage_path()) {
        Ok(contents) => parse(&contents),
        Err(_) => Settings::default(),
    }
}

fn parse(contents: &str) -> Settings {
    let mut settings = Settings::default();
    for line in contents.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "opacity" => {
                if let Ok(v) = value.parse::<f64>() {
                    settings.opacity = v.clamp(0.0, 1.0);
                }
            }
            "calendar_opacity" => {
                if let Ok(v) = value.parse::<f64>() {
                    settings.calendar_opacity = v.clamp(0.0, 1.0);
                }
            }
            "appearance" => {
                if let Some(a) = Appearance::ALL.iter().find(|a| a.key() == value) {
                    settings.appearance = *a;
                }
            }
            "digit_hotkeys" => settings.digit_hotkeys = value != "false",
            "option_tap" => settings.option_tap = value != "false",
            "window_previews" => settings.window_previews = value != "false",
            "disable_dock" => settings.disable_dock = value == "true",
            "quit_on_close" => settings.quit_on_close = value != "false",
            "highlight" => {
                let parts: Vec<f64> = value
                    .split(',')
                    .filter_map(|p| p.trim().parse().ok())
                    .collect();
                settings.highlight = match parts[..] {
                    [r, g, b] => Some((r, g, b)),
                    _ => None,
                };
            }
            _ => {}
        }
    }
    settings
}

fn serialize(settings: &Settings) -> String {
    let highlight = match settings.highlight {
        Some((r, g, b)) => format!("{r},{g},{b}"),
        None => "accent".to_string(),
    };
    format!(
        "opacity={}\ncalendar_opacity={}\nappearance={}\ndigit_hotkeys={}\noption_tap={}\nhighlight={}\nwindow_previews={}\ndisable_dock={}\nquit_on_close={}\n",
        settings.opacity,
        settings.calendar_opacity,
        settings.appearance.key(),
        settings.digit_hotkeys,
        settings.option_tap,
        highlight,
        settings.window_previews,
        settings.disable_dock,
        settings.quit_on_close,
    )
}

fn save(settings: &Settings) {
    let contents = serialize(settings);
    let path = storage_path();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, contents);
}

fn sync_atomics(settings: &Settings) {
    DIGIT_HOTKEYS.store(settings.digit_hotkeys, Ordering::Relaxed);
    OPTION_TAP.store(settings.option_tap, Ordering::Relaxed);
}

pub fn current() -> Settings {
    SETTINGS.with(|s| {
        s.borrow_mut()
            .get_or_insert_with(|| {
                let loaded = load();
                sync_atomics(&loaded);
                loaded
            })
            .clone()
    })
}

/// Applies `change` to the settings, persists them, and pushes the result out to the bar.
fn update(change: impl FnOnce(&mut Settings)) {
    let mut settings = current();
    change(&mut settings);
    save(&settings);
    sync_atomics(&settings);
    SETTINGS.with(|s| *s.borrow_mut() = Some(settings));
    crate::apply_settings();
}

/// The color the active-app shading, hover wash and running indicators are drawn in.
pub fn highlight_color() -> Retained<NSColor> {
    match current().highlight {
        Some((r, g, b)) => NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0),
        None => NSColor::controlAccentColor(),
    }
}

/// Set app-wide rather than on the bar's panel alone, so the popups that hang off the bar
/// (hover picker, Applications menu, calendar, this window) always match it.
pub fn apply_appearance(mtm: MainThreadMarker) {
    let appearance = match current().appearance {
        Appearance::System => None,
        Appearance::Light => NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua }),
        Appearance::Dark => NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }),
    };
    NSApplication::sharedApplication(mtm).setAppearance(appearance.as_deref());
}

// --- The native Dock. ---

/// The Dock can't actually be turned off — it's a launchd-managed system process that also
/// runs Mission Control, Spaces and the Cmd-Tab switcher — and auto-hide alone still lets it
/// slide in whenever the mouse touches the bottom edge. So it's left on auto-hide with a reveal
/// delay long enough (in seconds) that it never gets the chance.
const DOCK_HIDDEN_DELAY: &str = "1000";

fn defaults(args: &[&str]) -> Option<String> {
    let output = Command::new("/usr/bin/defaults").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Rewrites the Dock's preferences to match `disable`, then restarts it so they take effect
/// (launchd brings it straight back). Run off the main thread, since it shells out.
fn apply_dock(disable: bool) {
    std::thread::spawn(move || {
        if disable {
            defaults(&["write", "com.apple.dock", "autohide", "-bool", "true"]);
            defaults(&[
                "write",
                "com.apple.dock",
                "autohide-delay",
                "-float",
                DOCK_HIDDEN_DELAY,
            ]);
        } else {
            // Back to the stock reveal delay. Auto-hide itself stays on, since the bar still
            // covers the strip the Dock would otherwise sit in.
            defaults(&["delete", "com.apple.dock", "autohide-delay"]);
        }
        let _ = Command::new("/usr/bin/killall").arg("Dock").status();
    });
}

/// Called once at startup: re-disables the Dock if the setting is on but its preferences have
/// since been reset (a macOS update, or someone running `defaults delete`). Skipped when they
/// already match, so a normal launch doesn't restart the Dock for nothing.
pub fn reconcile_dock() {
    if !current().disable_dock {
        return;
    }
    std::thread::spawn(|| {
        let delay = defaults(&["read", "com.apple.dock", "autohide-delay"]);
        let delay_ok =
            delay.and_then(|d| d.parse::<f64>().ok()) == DOCK_HIDDEN_DELAY.parse::<f64>().ok();
        let autohide_ok = defaults(&["read", "com.apple.dock", "autohide"]).as_deref() == Some("1");
        if !(delay_ok && autohide_ok) {
            apply_dock(true);
        }
    });
}

// --- Control actions, forwarded from `ButtonTarget` (see button_target.rs). ---

pub fn opacity_changed(slider: &NSSlider) {
    let opacity = slider.doubleValue().clamp(0.0, 1.0);
    update(|s| s.opacity = opacity);
}

pub fn calendar_opacity_changed(slider: &NSSlider) {
    let opacity = slider.doubleValue().clamp(0.0, 1.0);
    update(|s| s.calendar_opacity = opacity);
}

pub fn appearance_changed(control: &NSSegmentedControl) {
    let Some(&appearance) = Appearance::ALL.get(control.selectedSegment() as usize) else {
        return;
    };
    update(|s| s.appearance = appearance);
}

pub fn digit_hotkeys_changed(checkbox: &NSButton) {
    let on = checkbox.state() == NSControlStateValueOn;
    update(|s| s.digit_hotkeys = on);
}

pub fn option_tap_changed(checkbox: &NSButton) {
    let on = checkbox.state() == NSControlStateValueOn;
    update(|s| s.option_tap = on);
}

pub fn window_previews_changed(checkbox: &NSButton) {
    let on = checkbox.state() == NSControlStateValueOn;
    update(|s| s.window_previews = on);
}

pub fn disable_dock_changed(checkbox: &NSButton) {
    let on = checkbox.state() == NSControlStateValueOn;
    // Applied here rather than from `apply_settings`, which runs on every settings change and
    // would otherwise restart the Dock each time the opacity slider moves.
    update(|s| s.disable_dock = on);
    apply_dock(on);
}

pub fn quit_on_close_changed(checkbox: &NSButton) {
    let on = checkbox.state() == NSControlStateValueOn;
    update(|s| s.quit_on_close = on);
}

pub fn highlight_changed(well: &NSColorWell) {
    let Some(color) = well
        .color()
        .colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())
    else {
        return;
    };
    let rgb = (
        color.redComponent(),
        color.greenComponent(),
        color.blueComponent(),
    );
    update(|s| s.highlight = Some(rgb));
    // Picking a color is an explicit choice to stop following the accent.
    WINDOW.with(|w| {
        if let Some(window) = w.borrow().as_ref() {
            window.use_accent.setState(NSControlStateValueOff);
        }
    });
}

pub fn use_accent_changed(checkbox: &NSButton) {
    if checkbox.state() == NSControlStateValueOn {
        update(|s| s.highlight = None);
        WINDOW.with(|w| {
            if let Some(window) = w.borrow().as_ref() {
                window.color_well.setColor(&NSColor::controlAccentColor());
            }
        });
    } else {
        // Unticking with nothing picked yet keeps the same color on screen, just pinned so a
        // later system accent change no longer moves it.
        let well = WINDOW.with(|w| w.borrow().as_ref().map(|window| window.color_well.clone()));
        if let Some(well) = well {
            highlight_changed(&well);
        }
    }
}

// --- The window itself. ---

struct SettingsWindow {
    window: Retained<NSWindow>,
    color_well: Retained<NSColorWell>,
    use_accent: Retained<NSButton>,
    close_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    // Same reason as calendar.rs's `previous_app`: we activate ourselves to take keyboard
    // focus, and kock has nothing of its own to hand focus back to once this closes.
    previous_app: Option<Retained<NSRunningApplication>>,
}

const WINDOW_WIDTH: f64 = 420.0;
const PADDING: f64 = 20.0;
const ROW_HEIGHT: f64 = 34.0;
const LABEL_WIDTH: f64 = 130.0;
const CONTROL_X: f64 = PADDING + LABEL_WIDTH;
const CONTROL_WIDTH: f64 = WINDOW_WIDTH - CONTROL_X - PADDING;
const COLOR_WELL_WIDTH: f64 = 44.0;
const ROWS: usize = 9;

fn label(text: &str, y: f64, mtm: MainThreadMarker) -> Retained<NSTextField> {
    let field = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    field.sizeToFit();
    let height = field.frame().size.height;
    field.setFrame(NSRect::new(
        NSPoint::new(PADDING, y + (ROW_HEIGHT - height) / 2.0),
        NSSize::new(LABEL_WIDTH, height),
    ));
    field
}

/// Vertically centers an already-sized control in its row, at the control column.
fn place(view: &NSView, y: f64, width: f64) {
    let height = view.fittingSize().height;
    view.setFrame(NSRect::new(
        NSPoint::new(CONTROL_X, y + (ROW_HEIGHT - height) / 2.0),
        NSSize::new(width, height),
    ));
}

fn checkbox(
    title: &str,
    on: bool,
    action: Sel,
    target: Option<&AnyObject>,
    mtm: MainThreadMarker,
) -> Retained<NSButton> {
    let checkbox = unsafe {
        NSButton::checkboxWithTitle_target_action(
            &NSString::from_str(title),
            target,
            Some(action),
            mtm,
        )
    };
    checkbox.setState(if on {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    checkbox
}

pub fn show() {
    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    let app = NSApplication::sharedApplication(mtm);

    // Already open: just bring it back to the front.
    if let Some(window) = WINDOW.with(|w| w.borrow().as_ref().map(|s| s.window.clone())) {
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        window.makeKeyAndOrderFront(None);
        return;
    }

    let previous_app = NSWorkspace::sharedWorkspace().frontmostApplication();
    let settings = current();
    let target = crate::BUTTON_TARGET.with(|t| t.borrow().clone());
    let target: Option<&AnyObject> = target.as_deref().map(|t| t.as_ref());

    let height = PADDING * 2.0 + ROWS as f64 * ROW_HEIGHT;
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WINDOW_WIDTH, height)),
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setTitle(&NSString::from_str("kock Settings"));
    // Opens on whichever Space the user is on, rather than yanking them back to the Space it
    // was first created on.
    window.setCollectionBehavior(NSWindowCollectionBehavior::MoveToActiveSpace);
    unsafe { window.setReleasedWhenClosed(false) };
    let content = window.contentView().expect("window has no content view");

    // Rows top to bottom; AppKit's y runs bottom-up, so row 0 sits highest.
    let row_y = |row: usize| PADDING + (ROWS - 1 - row) as f64 * ROW_HEIGHT;

    content.addSubview(&label("Bar opacity", row_y(0), mtm));
    let slider = unsafe {
        NSSlider::sliderWithValue_minValue_maxValue_target_action(
            settings.opacity,
            0.0,
            1.0,
            target,
            Some(sel!(opacityChanged:)),
            mtm,
        )
    };
    slider.setContinuous(true);
    place(&slider, row_y(0), CONTROL_WIDTH);
    content.addSubview(&slider);

    content.addSubview(&label("Popup opacity", row_y(1), mtm));
    let calendar_slider = unsafe {
        NSSlider::sliderWithValue_minValue_maxValue_target_action(
            settings.calendar_opacity,
            0.0,
            1.0,
            target,
            Some(sel!(calendarOpacityChanged:)),
            mtm,
        )
    };
    calendar_slider.setContinuous(true);
    place(&calendar_slider, row_y(1), CONTROL_WIDTH);
    content.addSubview(&calendar_slider);

    content.addSubview(&label("Appearance", row_y(2), mtm));
    let labels: Vec<Retained<NSString>> = Appearance::ALL
        .iter()
        .map(|a| NSString::from_str(a.label()))
        .collect();
    let segments = unsafe {
        NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
            &NSArray::from_retained_slice(&labels),
            NSSegmentSwitchTracking::SelectOne,
            target,
            Some(sel!(appearanceChanged:)),
            mtm,
        )
    };
    let selected = Appearance::ALL
        .iter()
        .position(|a| *a == settings.appearance)
        .unwrap_or(0);
    segments.setSelectedSegment(selected as isize);
    place(&segments, row_y(2), CONTROL_WIDTH);
    content.addSubview(&segments);

    content.addSubview(&label("Highlight colour", row_y(3), mtm));
    let color_well = NSColorWell::colorWellWithStyle(NSColorWellStyle::Default, mtm);
    color_well.setColor(&highlight_color());
    unsafe {
        color_well.setTarget(target);
        color_well.setAction(Some(sel!(highlightChanged:)));
    }
    color_well.setContinuous(true);
    place(&color_well, row_y(3), COLOR_WELL_WIDTH);
    content.addSubview(&color_well);
    let use_accent = checkbox(
        "Use system accent",
        settings.highlight.is_none(),
        sel!(useAccentChanged:),
        target,
        mtm,
    );
    place(
        &use_accent,
        row_y(3),
        CONTROL_WIDTH - COLOR_WELL_WIDTH - 12.0,
    );
    let mut frame = use_accent.frame();
    frame.origin.x += COLOR_WELL_WIDTH + 12.0;
    use_accent.setFrame(frame);
    content.addSubview(&use_accent);

    content.addSubview(&label("Option key", row_y(4), mtm));
    let digit_hotkeys = checkbox(
        "Option+1–9 clicks taskbar icons",
        settings.digit_hotkeys,
        sel!(digitHotkeysChanged:),
        target,
        mtm,
    );
    place(&digit_hotkeys, row_y(4), CONTROL_WIDTH);
    content.addSubview(&digit_hotkeys);

    let option_tap = checkbox(
        "Tap Option to open Applications",
        settings.option_tap,
        sel!(optionTapChanged:),
        target,
        mtm,
    );
    place(&option_tap, row_y(5), CONTROL_WIDTH);
    content.addSubview(&option_tap);

    content.addSubview(&label("Hover", row_y(6), mtm));
    let window_previews = checkbox(
        "Show window previews",
        settings.window_previews,
        sel!(windowPreviewsChanged:),
        target,
        mtm,
    );
    place(&window_previews, row_y(6), CONTROL_WIDTH);
    content.addSubview(&window_previews);

    content.addSubview(&label("Dock", row_y(7), mtm));
    let disable_dock = checkbox(
        "Never show the macOS Dock",
        settings.disable_dock,
        sel!(disableDockChanged:),
        target,
        mtm,
    );
    place(&disable_dock, row_y(7), CONTROL_WIDTH);
    content.addSubview(&disable_dock);

    content.addSubview(&label("Windows", row_y(8), mtm));
    let quit_on_close = checkbox(
        "Quit apps when their last window closes",
        settings.quit_on_close,
        sel!(quitOnCloseChanged:),
        target,
        mtm,
    );
    place(&quit_on_close, row_y(8), CONTROL_WIDTH);
    content.addSubview(&quit_on_close);

    window.center();
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    window.makeKeyAndOrderFront(None);

    let close_observer = subscribe_close_notification(&window);
    WINDOW.with(|w| {
        *w.borrow_mut() = Some(SettingsWindow {
            window,
            color_well,
            use_accent,
            close_observer,
            previous_app,
        })
    });
}

fn subscribe_close_notification(
    window: &NSWindow,
) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    let block = RcBlock::new(move |_note: NonNull<NSNotification>| {
        // Deferred: this fires from inside the window's own `close`, and dropping our last
        // reference to it mid-call isn't something to lean on.
        DispatchQueue::main().exec_async(closed);
    });
    unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSWindowWillCloseNotification),
            Some(window),
            None,
            &block,
        )
    }
}

fn closed() {
    let Some(state) = WINDOW.with(|w| w.borrow_mut().take()) else {
        return;
    };
    unsafe { NSNotificationCenter::defaultCenter().removeObserver(state.close_observer.as_ref()) };
    // The color panel is app-wide and outlives the window; left open, it would keep driving a
    // color well that no longer exists.
    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    if NSColorPanel::sharedColorPanelExists(mtm) {
        NSColorPanel::sharedColorPanel(mtm).orderOut(None);
    }
    if let Some(previous_app) = state.previous_app.filter(|app| !app.isTerminated()) {
        previous_app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_defaults() {
        let s = parse("");
        let d = Settings::default();
        assert_eq!(s.opacity, d.opacity);
        assert_eq!(s.appearance, d.appearance);
        assert_eq!(s.digit_hotkeys, d.digit_hotkeys);
        assert_eq!(s.highlight, None);
    }

    #[test]
    fn quit_on_close_defaults_on_and_only_false_turns_it_off() {
        assert!(Settings::default().quit_on_close);
        assert!(parse("").quit_on_close);
        assert!(parse("quit_on_close=maybe").quit_on_close);
        assert!(!parse("quit_on_close=false").quit_on_close);
    }

    #[test]
    fn opacity_is_clamped_to_the_unit_range() {
        assert_eq!(parse("opacity=7").opacity, 1.0);
        assert_eq!(parse("opacity=-3").opacity, 0.0);
        assert_eq!(parse("calendar_opacity=2").calendar_opacity, 1.0);
    }

    #[test]
    fn unknown_keys_and_bad_values_are_skipped() {
        let s = parse("nonsense\nfuture_setting=1\nopacity=lots\nappearance=sepia\nopacity_x=1");
        let d = Settings::default();
        assert_eq!(s.opacity, d.opacity);
        assert_eq!(s.appearance, d.appearance);
    }

    #[test]
    fn good_lines_survive_bad_ones() {
        let s = parse("opacity=oops\nappearance=dark\ndigit_hotkeys=false");
        assert_eq!(s.appearance, Appearance::Dark);
        assert!(!s.digit_hotkeys);
    }

    #[test]
    fn accent_highlight_means_none_and_rgb_parses() {
        assert_eq!(parse("highlight=accent").highlight, None);
        assert_eq!(
            parse("highlight=0.1, 0.2,0.3").highlight,
            Some((0.1, 0.2, 0.3))
        );
        assert_eq!(parse("highlight=0.1,0.2").highlight, None);
    }

    #[test]
    fn serialize_then_parse_round_trips() {
        let original = Settings {
            opacity: 0.25,
            calendar_opacity: 0.6,
            appearance: Appearance::Light,
            digit_hotkeys: false,
            option_tap: false,
            highlight: Some((0.5, 0.25, 1.0)),
            window_previews: false,
            disable_dock: true,
            quit_on_close: false,
        };
        let back = parse(&serialize(&original));
        assert_eq!(back.opacity, original.opacity);
        assert_eq!(back.calendar_opacity, original.calendar_opacity);
        assert_eq!(back.appearance, original.appearance);
        assert_eq!(back.digit_hotkeys, original.digit_hotkeys);
        assert_eq!(back.option_tap, original.option_tap);
        assert_eq!(back.highlight, original.highlight);
        assert_eq!(back.window_previews, original.window_previews);
        assert_eq!(back.disable_dock, original.disable_dock);
        assert_eq!(back.quit_on_close, original.quit_on_close);
    }
}
