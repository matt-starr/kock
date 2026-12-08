# kock

A KDE Plasma-style taskbar for macOS.

The Dock is app-centric: one icon per app, however many windows it has. kock is
window-centric, like the taskbars on Plasma and Windows: a bar along the bottom of your
main display with one icon per running app, pinned apps that stay put, a window picker on
hover, a clock, and a Show Desktop button in the corner.

It's written in Rust against AppKit (via [`objc2`](https://github.com/madsmtm/objc2)) and
the Accessibility API. It's a personal project that I use every day. It works for me, but
expect rough edges, and treat it as a hobby project rather than a polished product.

## Features

- **Taskbar** with one icon per running app and a thin accent bar along the top of icons
  that have a window open. Icons with more than one window get a "+" badge.
- **Pinned apps** that stay in the order you pinned them. Right-click an icon to pin or
  unpin it. Two instances of one app (two Firefox profiles, say) each get their own icon.
- **Click behaviour like Plasma:** click to raise an app's window, or to launch it if it
  isn't running. Click the app you're already in to minimize it.
- **Window picker:** hover an icon to see its windows, as thumbnails or as a list of
  titles, and click one to raise it.
- **Applications menu** at the left of the bar, with search. It lists the apps in
  `/Applications`, `/System/Applications` and `~/Applications`.
- **Option+1–9** clicks the Nth icon on the bar, like Win+1–9 on Windows. A bare tap of
  Option opens the Applications menu. Both can be turned off.
- **Clock** with the date underneath. Click it for a calendar popup with a live clock.
- **Show Desktop** button in the bottom-right corner. Hover over it for a second to peek at
  the desktop. Click it to keep the windows minimized, and click again to bring them back.
- **Windows-style close:** closing an app's last window quits the app, instead of leaving
  it running with no windows. Finder is exempt. It's a normal quit, the same as Cmd-Q, so
  apps with unsaved work still get to ask. This is on by default; turn it off in Settings
  if you want apps that keep running in the background (Slack, Spotify) left alone.
- **Tiling that respects the bar:** windows tiled with macOS's own tiling (drag to an edge,
  or the green button's options) are shrunk to clear the bar. Windows you've merely dragged
  or resized are left alone.
- **Settings:** bar and popup opacity, light/dark/system appearance, highlight colour, and
  switches for the hotkeys, window previews, the Dock and quit-on-close. Open them from the right-click
  menu on the bar or on any icon.

The bar lives on your main display only.

## Requirements

- macOS 14 (Sonoma) or later. The window thumbnails use ScreenCaptureKit's
  `SCScreenshotManager`, which arrived in 14.
- Rust 1.85 or later (the crate uses edition 2024), and the Xcode command line tools
  (`xcode-select --install`).
- Developed and used on Apple Silicon. I haven't tried it on Intel.

## Install

There are no prebuilt binaries yet. Build and install it from source:

```bash
git clone https://github.com/matt-starr/kock.git
cd kock
scripts/bundle.sh
```

`bundle.sh` builds a release binary, makes an app icon, and installs a signed
`~/Applications/kock.app`. Then start it at login, and right now:

```bash
scripts/install-login-item.sh
```

That writes a LaunchAgent, `~/Library/LaunchAgents/com.starryware.kock.plist`, that
launches kock when you log in. There's no `KeepAlive`, so quitting kock leaves it quit.

You can also run it straight from the source tree with `cargo run --release`. That works,
but macOS then attributes the Accessibility permission to your terminal rather than to
kock.

### Permissions

kock needs two permissions, both in System Settings > Privacy & Security:

- **Accessibility** (required). kock uses it to list windows, raise and minimize them, and
  catch the Option hotkeys. Without it the bar has nothing to show. kock asks for it the
  first time it launches: click "Open System Settings" in the dialog and switch kock on.
- **Screen Recording** (optional). Only needed for window thumbnails in the hover picker.
  If you don't grant it, turn off "Show window previews" in Settings to get a plain list of
  titles instead.

### Code signing and the Accessibility grant

macOS ties the Accessibility grant to the app's code signature. `bundle.sh` signs ad-hoc
by default so it works without a certificate, but an ad-hoc signature changes with every
build. That means you have to re-approve kock after every rebuild.

To make the grant stick, create a self-signed code-signing certificate (Keychain Access >
Certificate Assistant > Create a Certificate, with the type "Code Signing") and build
with it:

```bash
KOCK_SIGNING_IDENTITY="my-kock-cert" scripts/bundle.sh
```

If the grant gets stuck on a stale entry, remove kock from the Accessibility list, then add
it again.

### Updating

Run `scripts/bundle.sh` again. If the LaunchAgent is loaded it stops the running bar,
replaces the app, and restarts it.

### The macOS Dock

kock draws over the strip where the Dock would sit, so turn on Dock auto-hide in System
Settings > Desktop & Dock. Auto-hide alone still lets the Dock slide in when the pointer
touches the bottom edge. To stop that, enable "Never show the macOS Dock" in kock's
Settings. It leaves auto-hide on and sets a very long reveal delay, since the Dock itself
can't be switched off (it also runs Mission Control, Spaces and Cmd-Tab). Switching the
option off restores the default delay.

### Uninstall

```bash
launchctl bootout "gui/$(id -u)/com.starryware.kock"
rm ~/Library/LaunchAgents/com.starryware.kock.plist
rm -rf ~/Applications/kock.app
rm -rf ~/Library/Application\ Support/kock   # optional: your pins and settings
```

If you enabled "Never show the macOS Dock", switch it off in Settings first, or run
`defaults delete com.apple.dock autohide-delay && killall Dock` afterwards.

## Privacy

kock asks for powerful permissions, so here is exactly what it does with them. You can check
all of it in the source.

- **No network access.** kock makes no network connections. It has no telemetry, analytics,
  crash reporting or auto-updater.
- **Keyboard.** kock installs a keyboard event tap, so it sees every key press and modifier
  change system-wide. It looks at the key code only while Option is held, and only to spot
  Option+1–9. Otherwise it reads just the modifier flags, to spot a bare Option tap. It
  never reads what you type, and it doesn't record or store keys. Every event passes through
  unchanged except an Option+1–9 press, which kock consumes while that hotkey is on.
- **Windows.** It reads window titles, positions and sizes of other apps through the
  Accessibility API to draw the bar and tooltips. These stay in memory.
- **Screen Recording.** Used only for the hover thumbnails. The images are held in memory
  while the popup is showing and are never written to disk. Turn off "Show window previews"
  and kock doesn't capture anything.
- **Files and commands.** The only files kock writes are the two in the next section. The
  only other commands it runs are `defaults` (to read and write the Dock's own preferences)
  and `killall Dock`, and only when "Never show the macOS Dock" is switched on or off, or is
  on at launch and needs re-applying because macOS has reset it.

## Where kock keeps its data

| File | Contents |
| --- | --- |
| `~/Library/Application Support/kock/pinned.txt` | Pinned apps, one per line, in pin order |
| `~/Library/Application Support/kock/settings.txt` | Settings as `key=value` lines. It's safe to edit by hand, and unknown keys are ignored. |

## How it works, and its limits

- It reads and drives other apps' windows through the Accessibility API, and it polls every
  couple of seconds in addition to listening for AX notifications, because those can be
  silently dropped. Some phantom windows (Finder's desktop, kitty's empty one) are
  filtered out.
- **It uses private macOS APIs:** `_AXUIElementGetWindow` and the `CGS*` Space functions
  (for telling a closed window from one on another Space). They need no changes to System
  Integrity Protection, but they're undocumented, so a macOS update can break them, and
  kock can't go on the Mac App Store.
- The AX window list only covers the current Space, which is the reason the quit-on-close
  logic double-checks with the window server before it quits anything.
- When you tile a window with the native macOS gesture, you'll see it fill the screen for a
  moment and then shrink to clear the bar. That correction happens after the fact, because
  the tiling is calculated inside WindowServer.
- Apps installed outside `/Applications`, `/System/Applications` and `~/Applications` don't
  show up in the Applications menu.
- Not done yet: drag-to-reorder for pinned icons, and a Control Centre button.

### Troubleshooting

- **The bar is up but shows no windows:** Accessibility isn't granted, or the grant is
  stale. See [Code signing and the Accessibility grant](#code-signing-and-the-accessibility-grant).
- **Thumbnails are blank or missing:** grant Screen Recording, then restart kock. macOS
  only re-reads that permission at launch.
- **kock doesn't come back after `bundle.sh`:** a launch straight after re-signing is
  sometimes killed (`OS_REASON_CODESIGNING` in `launchctl print`). `bundle.sh` retries,
  and if it still fails, `launchctl kickstart -k "gui/$(id -u)/com.starryware.kock"` starts
  it.

## License

Copyright (C) 2026 Matt Starr

kock is free software, released under the [GNU General Public License v3.0 or
later](LICENSE). It comes with no warranty.
