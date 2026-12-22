# vTablet

Use your tablet or phone as an **osu!** digitizer. The Android/web client streams
pen position, pressure and tilt over WebSocket to a small Windows server, which
feeds them to Windows Ink as a virtual pen.

> 3.x is a preview. The wire protocol may change, so update the server and the
> client together.

This fork of [Teages/vTablet](https://github.com/Teages/vTablet) fixes several
bugs, adds an **English / 中文 language switch**, and reworks the UI.

## What's in this repo

| Folder    | What it is                                        |
|-----------|---------------------------------------------------|
| `client/` | Flutter app (Android, web, desktop)               |
| `server/` | Go server for Windows (tray app + virtual pen)    |

## Using it

1. Run the server (`vtablet.exe`) on your PC. It lives in the system tray.
2. Open the app on your tablet or phone.
   * **USB (recommended):** enable USB debugging. The server forwards port
     23052 with ADB and opens the app for you; it connects by itself.
   * **Wi-Fi:** enter `PC-IP:23052` on the Connection page and tap Connect.
3. Pick the target display, tune the active area on the Control page, press
   **Start**. Tap the faint latency button twice (or press back twice) to exit.

**Screen streaming:** the PC display is shown inside the active area so you can
see what you draw (Control → Screen streaming; needs the updated server).
**Drawing mode:** on the pen screen, the brush button switches between
controlling the PC and a local sketch layer (colors, undo, clear) that is never
sent to the PC.

Language, theme and accent color are under **Appearance**.

## Building

Client (Flutter 3.27+, Dart 3.6+):

```sh
cd client
flutter pub get
flutter gen-l10n       # generates lib/l10n/app_localizations*.dart
flutter run            # or: flutter build apk --release
```

Server (Go 1.20+, Windows target):

```sh
cd server
GOOS=windows GOARCH=amd64 go build -ldflags "-H=windowsgui -s -w" -o vtablet.exe .
```

GitHub Actions workflows for both are in `.github/workflows`.

## Adding a language

Copy `client/lib/l10n/app_en.arb` to `app_<code>.arb`, translate the values, and
add the code to the segmented button in
`client/lib/setting_screens/appearance.dart` and to `AppSettings.load`.

## Streaming protocol

`ws://host:23052/stream/<uid>?w=1280&q=60&fps=30` sends one binary WebSocket
message per frame, each a complete JPEG of that display. The server captures
with GDI (no extra dependencies); `w` is the width in pixels, `q` JPEG quality.

## Protocol

Each message is 8 bytes, big endian: `type(2) code(2) value(4)`. A pointer frame is
six messages: X, Y, pressure, tilt X, tilt Y, then a sync report. Coordinates are
`0..32767`; tilt is `-32767..32767` for `-90°..90°`; pressure is `0..8192`.
A ping carries the negated send time and is echoed back for latency.

## License

MIT. Original work © Teages.
