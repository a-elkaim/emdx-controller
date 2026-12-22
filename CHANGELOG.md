# Changelog

What changed in each version of emdx-controller (`emdx`). The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [1.3.0] - 2026-12-22

### Added

- `--config-dir <folder>`, for every command: keeps the saved displays and what goes next to them (web accounts, history, thumbnails, slideshows, certificate) in that folder. It wins over `EMDX_CONFIG`, which names the settings file.
- The web page offers to create the admin account from **another computer** too, such as when `emdx serve` runs on a device without a screen. It then asks for the setup code `emdx serve` prints when it starts without any account; before, the offer only showed on the computer running it.

### Changed

- **Don't ask me again**, on the web page's offer to create an admin account, is kept in a cookie (for a year) instead of the browser's local storage: ticked in an earlier version, it is asked once more.

## [1.2.1] - 2026-12-22

### Fixed

- `emdx serve` no longer freezes while its console takes no output, such as when text is selected in the Windows console (one click in the window is enough) or after Ctrl+S on Linux: the log lines wait, and the web interface keeps answering.
- Bluetooth setup on Windows no longer gives up when Windows isn't done with the display's services after pairing ("subscribing to display notifications: Element not found", or "used by another process"): `emdx` looks the setup service up again until it opens, then reconnects once if it doesn't. It also closes what it opened before removing the pairing, so a failed setup doesn't get in the way of the next one.

## [1.2.0] - 2026-12-17

### Added

- **Windows support** (Windows 10/11, x86_64 and arm64), with release archives `emdx-<version>-x86_64-windows.zip` and `emdx-<version>-aarch64-windows.zip` (`emdx.exe`, needing no Visual C++ runtime). Everything works as on Linux:
  - Bluetooth setup through the Windows Bluetooth APIs: scanning, pairing answered by `emdx` with the display's PIN (no Windows dialog), the pairing removed afterwards. The display's replies are read through the Win32 GATT API, as its setup characteristic indicates without a CCCD, which WinRT ignores.
  - The arrow-key lists in the Windows console, and colours and spinners in the classic console too.
  - Settings in `%APPDATA%\emdx\`; `emdx serve` stops cleanly on Ctrl+C, Ctrl+Break, the window closing, log-off and shutdown.
  - `thumbnail --open` opens the default image viewer; MAC addresses are read from `arp -a`.
- **Accounts for the web interface.** Optional: the page stays open until the first account exists, and on the computer running `emdx serve` offers to create an admin account when it opens (**Skip**, with **Don't ask me again**). Then a login is needed (with **Remember me** for 30 days, up to 20 sessions per account), and the server refuses every API call without a session.
- **Two types of account.** Admins manage the displays (add, set up, edit, remove), the history and the accounts; regular users work with the displays already saved. The server enforces it (`403`). The last admin can't be demoted, and the last remaining account can't be removed from the web page (`emdx users remove` can).
- **Admin panel** at `/admin`, a page with its categories: **Displays** (add, set up, the saved displays with EMDX Settings and Forget), **History** and **Accounts**. Clicking the top-left `emdx` header returns to the displays view.
- **History** of who did what in the web interface: every change, refused attempts, logins and logouts, without PINs or passwords. Kept two weeks by default (1 to 365 days, set in the admin panel).
- `emdx users add|list|role|passwd|remove` manages the accounts from the command line (sharing a file lock with `emdx serve`).
- `emdx serve --allowed-host` (`EMDX_ALLOWED_HOSTS`) and `--secure-cookie` (`EMDX_SECURE_COOKIE`) for running behind an HTTPS reverse proxy.
- **`emdx setup` lists the Wi-Fi networks** around this computer, to pick with the arrow keys (scrolling to fit the terminal, refusing WPA Enterprise networks, filtering control characters, restoring the terminal on signals/panics, and **Other network…** to type a name); without permission to scan, it asks for the name as before.
- The Wi-Fi list of the web setup shows each network's signal as an icon, its security and strength.

### Changed

- **Web API hardening:** `/api/*` requests must match this computer's host names/addresses or `--allowed-host` (blocking DNS rebinding), and all state-changing requests require same-origin checks and `X-Requested-With: emdx` (blocking cross-site requests even without accounts). Login requests are size-limited (4 KB), attempts are counted per account and client address before password verification (up to 4 concurrent checks), and the first account can only be created directly from the server's computer.
- The default thumbnails folder is created owner-only (`0700`; on Windows the user profile's permissions keep it private).
- The release workflow runs every test (on Linux and Windows, each on x86_64 and arm64, with and without Bluetooth), clippy and the minimum Rust version check before building anything; actions are pinned by commit SHA and run on Node.js 24, release builds don't reuse the test cache, and write permissions are limited to the release job.
- Tests listen on 127.0.0.1 only, so no firewall asks about the test programs.
- The accounts file lock uses the standard library's file locks (`flock` on Linux, as before).
- A failed TLS handshake with a display (content server, thumbnail receiver) says whether it gave up before its first TLS message or after receiving this computer's certificate.
- Files are checked out with LF line endings on every system (`.gitattributes`), Windows included.

### Fixed

- Builds without Bluetooth (`--no-default-features`) no longer fail clippy over the arrow-key list, which only the Bluetooth setup uses.

## [1.1.0] - 2026-12-16

### Added

- **Progress bars and spinners** during waits in the terminal (Bluetooth scan, network search, waking a display, downloads, thumbnails…): a bar when the length is known, a spinner otherwise.
- **Images sent from the command line appear at once in the web interface.** `emdx serve` shows the image just sent, darkened, until the display posts its own thumbnail after redrawing (a minute or more). Only this computer is contacted, never the display.
- **The web page follows changes made from the command line** (displays added, renamed or removed) without a reload.
- **PoE+ from Wi-Fi in one step:** `emdx poe-plus on` and the web switch put the display in pairing mode and set it up again with PoE+ themselves, like the ePaper app. Its name, display PIN, settings, terms and what it shows are kept.
- **Setting a display up again never saves it twice:** its Bluetooth address is saved, the setup suggests its saved name, and earlier entries for it (same MAC or Bluetooth address) are replaced, with their saved slideshow.
- `emdx -vv` logs every Bluetooth frame of the setup, except the PIN exchange, Wi-Fi credentials and certificates.
- `emdx identify` shows the network (Wi-Fi, wired, PoE+) on its card.
- `emdx sleep`, the web Sleep and Wake say what will wake the display (Wake-on-LAN, or only its power button) and ask first when only the power button will.

### Changed

- **One HTTPS certificate for every emdx process,** kept in `cms-server.pem` next to the saved displays (owner-only). A display trusts only the certificate it was last given, so thumbnails it posts by itself now reach `emdx serve` and `emdx thumbnail --listen-only` whichever command sent the image.
- **Wake-on-LAN** sends the magic packet three times, broadcast on every network of this computer (a broadcast to 255.255.255.255 leaves through one network only) and to the display's address, like the app.
- **Sending an image waits for the display's verdict:** once it says it is downloading, only its "Successful" or "Failed" report ends the wait.
- `emdx show-image` converts WebP, GIF and BMP to JPEG before sending (the display drew WebP slowly and never drew a BMP); JPEG and PNG are sent as they are.
- `emdx thumbnail` wakes the display and waits for it like the other commands; `--listen-only` has no time limit unless `--timeout` is given; `--open` uses a copy in the temporary folder.
- Setting commands report the value the display acknowledged (read back right away, it can still report the old one).
- The thumbnail receiver and the content server use ports 6870-6879 before a random one.
- Thumbnail timestamps (UTC on the display) are shown in local time.
- `emdx serve` warns at start when it is open to the network without a login, runs one Bluetooth setup at a time, and stops promptly on Ctrl+C, SIGTERM or SIGHUP, even with a page open.
- The display's status code (Contact Samsung) is labelled "Status code", not "Status".
- The pairing PIN of a display set up before (its display PIN) is typed hidden, and the PIN fields of the web page are hidden.

### Fixed

- **PoE+ setup:** the display refused the IP settings ("API error") while its wired network was still starting; they are now sent again for up to 30 s.
- Turning PoE+ off on the wired network is reported as done, with how to reach the display again, instead of an error when the display drops off the network before answering.
- A Bluetooth step could hang for minutes (a wrong PIN, a dropped link): every request now has a time limit, sending included.
- `emdx show-image` reported "Image sent" for an image the display never finished downloading.
- `emdx thumbnail` printed an empty line before the path on stdout.
- `emdx factory-reset` of a display that can't be reached now suggests `emdx displays remove`, and removes nothing.
- The web message for **Reset to default settings** no longer says "factory reset".
- The web page: the name pattern works in current browsers, no double full stop in messages, no thumbnail request for a display just renamed, and the factory reset shows its progress.
- A display set up again from the web page under its own name was refused ("already exists").

### Removed

- `emdx empty-storage --what network-certs|app-certs` (and the API's `what`): the app never sends them, and the display refuses them. `empty-storage` erases the stored images.

### Known limitations

- **Wake-on-LAN only works on Wi-Fi.** Seen on an EM32DX: asleep on the wired network (PoE+ or Ethernet dongle) it answers nothing, and neither emdx nor the ePaper app wakes it; only its power button does. The same goes for deep sleep mode.

## [1.0.0] - 2026-12-02

First release: the `emdx` command line and the `emdx serve` web interface for EMDX e-paper displays: setup over Bluetooth, images, slideshows and schedules, thumbnails, display settings, sleep and wake, resets, for Linux on x86_64 and arm64.

[Unreleased]: https://github.com/a-elkaim/emdx-controller/compare/v1.3.0...HEAD
[1.3.0]: https://github.com/a-elkaim/emdx-controller/compare/v1.2.1...v1.3.0
[1.2.1]: https://github.com/a-elkaim/emdx-controller/compare/v1.2.0...v1.2.1
[1.2.0]: https://github.com/a-elkaim/emdx-controller/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/a-elkaim/emdx-controller/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/a-elkaim/emdx-controller/releases/tag/v1.0.0
