# Command line

[← Back to the README](../README.md)

## Set up a fresh display (new, or factory reset)

A display that has never been set up (or was factory reset) shows its setup screen: the **pairing PIN** is the 6-digit number under the bottom QR code (514395 here). It isn't on any network yet: `emdx` connects to it over Bluetooth, gives it your network, then finishes the setup over the network. See the Bluetooth requirements in [Requirements](build.md#requirements).

> [!TIP]
> If `emdx setup` finds no display, put it in **pairing mode**: press the Bluetooth button on the back of the screen; the LED blinks blue. If nothing happens, the display is asleep: press its power button first (the LED turns green while it wakes up), then the Bluetooth button; the LED should blink blue.

<p align="center"><img src="01%20-%20setup%20screen.jpeg" alt="Setup screen of a new display: QR codes, and the pairing PIN under the bottom one" width="320"></p>

> [!NOTE]
> The pairing PIN is temporary (a new one appears each time the display enters setup mode) and only serves for this setup. Afterwards, the display uses the **display PIN** you choose during the setup (`--display-pin`).
>
> A display that **was set up before** (put back in pairing mode with `emdx pairing-mode` or its Bluetooth button) shows no PIN: its pairing PIN is its **display PIN**.

```bash
emdx setup --list              # displays seen over Bluetooth (setup mode or not)
emdx setup lobby               # interactive: display, pairing PIN, network, name, settings, display PIN
emdx setup lobby --pairing-pin 123456 --wifi MyWifi       # asks for the Wi-Fi password and the rest
emdx setup lobby --pairing-pin 123456 --wifi MyWifi --wifi-password secret \
    --display-pin 654321 --decline-terms                  # non-interactive (scripts)
emdx setup lobby --pairing-pin 123456 --wifi MyWifi --orientation portrait \
    --sleep-time 20 --network-standby on --daily-refresh 03:00 --display-pin 654321
emdx setup lobby --pairing-pin 123456 --wired       # Ethernet dongle on the data USB port
emdx setup lobby --pairing-pin 123456 --poe-plus    # PoE+ dongle on the power USB port
emdx setup lobby --pairing-pin 123456 --wired --ip 192.168.1.50/24 --gateway 192.168.1.1   # fixed address
```

- **Network:** one of the phone app's three choices. The address comes from your router (DHCP), unless you give a fixed one (below).
  - **Wi-Fi** (`--wifi`): the display only joins **2.4 GHz** networks. In interactive mode, `emdx` lists the 2.4 GHz networks around this computer, strongest first, with their signal and security, to pick with the arrow keys (↑/↓, Enter; Ctrl+C cancels); **Other network…**, last, is for typing a name (a hidden network). Outside a real terminal the list is numbered instead: Enter takes the first, a number picks one, anything else is taken as the name. On Linux the scan needs root or the `CAP_NET_ADMIN` capability (`sudo setcap cap_net_admin+ep $(command -v emdx)`); without it, or when nothing is found, `emdx` says why and asks for the name instead.
  - **Wired network data** (`--wired`): a compatible Ethernet dongle on the display's **data** USB port.
  - **Wired network power and data, PoE+** (`--poe-plus`): power and data over one Ethernet cable, through a compatible PoE+ dongle on the display's **power** USB port (the data USB port is then unavailable). The app only offers it when the display says it has PoE+; on one that doesn't, `emdx` stops right after the Bluetooth login, before changing anything.

  For both wired choices the display itself checks the dongle: without a working one it refuses the wired network, and `emdx` stops there like the app: "the display refused the wired network: make sure a compatible Ethernet dongle is properly connected to its data USB port" for `--wired`, "Unable to control PoE+ on your device. Check your PoE+ settings and make sure the PoE+ dongle is properly connected (to the display's power USB port)" for `--poe-plus`. Fix the dongle and run the setup again.

  In interactive mode, `emdx` asks which one (Enter: Wi-Fi). For a wired display, the MAC saved for Wake-on-LAN is the dongle's.
- **Fixed IP address** (the app's manual IP settings, for any of the three networks): `--ip 192.168.1.50/24` (or `/255.255.255.0`), `--gateway 192.168.1.1` and optionally `--dns` (default: the gateway; the display takes one DNS server). `emdx` checks them before connecting (gateway on the same subnet, not the network or broadcast address), then checks that the display reports that address. In interactive mode it is asked after the network, when the network was asked too (Enter: automatic); with the network given as a flag (`--wifi`, `--wired`, `--poe-plus`), the address is automatic unless `--ip` is given. Pick an address no other device uses, outside the range your router hands out.
- **Terms & conditions:** the display offers Samsung's terms; `emdx` shows their URL and only accepts them if you say so (prompt or `--accept-terms`). `--decline-terms` refuses them without asking. Declining them doesn't stop `emdx` from showing images.
- **Display settings** (the ones the phone app asks at the end of its setup): orientation (`--orientation landscape|portrait`), sleep time (`--sleep-time`), network standby (`--network-standby on|off`) and screen protection time (`--daily-refresh HH:MM`). In interactive mode they are asked after the network and the name, just before `emdx` connects; Enter takes the default, shown in brackets. The terms come later, once the display is on the network. Anything not given gets the ePaper app's default: portrait, sleep after 20 minutes, network standby off, screen protection at 01:00. Like in the app, never sleeping (`--sleep-time off`) needs mains power: on battery, the setup uses 20 minutes instead and says so.
- **Display PIN** (required): the PIN the display asks from now on (`--display-pin`, or asked twice, hidden). The pairing PIN is only for the setup.
- **Name:** the display is named on the display itself like it is saved in emdx; `--device-name` sets another on-display name. `--no-placeholder` skips the identification image.
- **Which display:** `emdx setup` scans Bluetooth for 8 seconds (`--scan-time`) and lets you pick; `--address <Bluetooth address>` skips the choice. `--no-save` sets the display up without saving it in emdx.

What happens:
1. **Bluetooth:** `emdx` connects and pairs over Bluetooth LE (no code to confirm; started by the display on older firmware or by `emdx` on newer firmware). `emdx` authorizes with the pairing PIN, sends the network settings and waits for the display's address.
2. **Network:** it sets the clock, handles the terms, applies the display settings and the display PIN, selects the *mobile* content player (needed to show images sent by `emdx`) and marks the setup as complete.
3. **Saved:** the display is saved under the name you gave, so `emdx -d lobby status` works right away. Setting up a display that is already saved (to change its network, say) doesn't save it twice: its earlier entry (same MAC or Bluetooth address) is replaced, and it keeps its name unless you give another. emdx saves each display's Bluetooth address, so the next setup recognizes it from the scan and suggests that name.
4. **Identification:** the display shows its name, IP, network (the Wi-Fi network, or wired), MAC, serial and software version.

## Add a display that is already set up (needs its display PIN)

> [!NOTE]
> This needs the **display PIN**, the one chosen during the display's setup, not the temporary pairing PIN shown on a setup screen.

```bash
emdx add                        # interactive: scan the network, pick, name, display PIN
emdx add --scan                 # straight to scanning
emdx add lobby --manual         # prompts for IP and display PIN
emdx add office --host 192.168.1.35 --display-pin 123456              # no prompts (scripts)
emdx add office --host 192.168.1.35 --display-pin 123456 --default    # and make it the default
emdx discover                   # list the displays found on the network (and update moved ones)
```

**Displays that get a new IP address.** emdx remembers each display's MAC. When a saved display doesn't answer at its saved address (on settings, maintenance and `emdx serve` requests), emdx looks for it on the network (SSDP, 3 s); if the same MAC answers at another address, the address is updated and saved, then the command goes on. `emdx discover` and the network scan in **Add an already set up display** in `emdx serve` update moved displays the same way. The display has to be awake to answer; a display saved without a MAC (re-add it, or set it in EMDX Settings) can't be followed.

The interactive mode lists the displays it finds (marking ones already saved), suggests a name, asks for the display PIN and checks it by connecting before saving. The MAC address is detected automatically when the display is on the same local network; across a router, `add` asks for it (optional, but without it emdx can't wake a sleeping display with Wake-on-LAN before a command, nor find it again when it gets a new IP address). `--mac` always overrides it.

**A sleeping display.** With `--host`, `add` wakes the display with Wake-on-LAN before checking the PIN, when it knows the MAC: `--mac`, the one saved under that name or for a display at that address, or the ARP cache. It then keeps trying to connect for up to 45 seconds while the display wakes up. A display that doesn't answer gets "Try again?", not another PIN; only a refused PIN offers another one. A display in deep sleep only wakes with its power button.

`--no-verify` saves without checking the PIN on the display first (for a display that is off), and `emdx add --show` lists the saved displays (like `emdx displays`). `emdx discover` searches for 4 seconds (`--timeout`).

The first time you run a display command in a terminal with no display saved (and no `--host` or `-d`), `add` starts by itself.

## Show an image

```bash
emdx show-image --image photo.jpg                   # on the default display
emdx -d lobby identify                              # its name and details, on the display
emdx -d lobby identify -o card.jpg                  # …or save that image to a file (--output)
```

JPEG and PNG are sent as they are; WebP, GIF and BMP are converted to JPEG first (the display drew WebP slowly and never drew a BMP; the app re-encodes every image too). emdx reports the image sent only once the display says it has it: a display that starts downloading but never confirms ends in an error, not a false success. The display only shows images from emdx with the *mobile* content player, so emdx switches to it first when another one is selected.

An image that isn't the screen's shape is shown whole, centred, with the background colour around it. **`--fill`** (on `show-image`, `slideshow` and `schedule`) zooms in and crops the edges instead, keeping the centre, so the image fills the whole screen. emdx reads the display's orientation first, so a portrait screen gets a portrait crop:

```bash
emdx show-image --image panorama.jpg --fill
```

Images are sent the way the Android app sends them: over HTTPS on port 6869, with a certificate handed to the display first. When 6869 is taken (by `emdx serve`'s thumbnail receiver, or another send in progress), the first free port of **6870-6879** is used, so your firewall must let the displays reach TCP **6869-6879**. `--content-http` (or `EMDX_CONTENT_HTTP=1`) uses plain HTTP on port 6868 instead (then 6870-6879), like the app with its "Secure Mobile CMS" setting off; it applies to everything that sends content: `show-image`, `slideshow`, `schedule`, `identify`, the identification image after `setup`, the `factory-reset` notice and `emdx serve`.

Before sending, emdx wakes the display with Wake-on-LAN when it has its MAC. Sending content changes no setting except the content player (switched to *mobile* when needed, or the display wouldn't show it); network standby and the rest only change through their own commands. How long it stays awake afterwards is its own sleep time (`emdx sleep-time`), or `emdx sleep-after-update on` to sleep as soon as new content is shown.

A **slideshow** shows images in turn, each for the same time (5 minutes to 24 hours, as in the app's playlists), in the order given. The display downloads them all, then runs it on its own:

```bash
emdx -d lobby slideshow --image a.jpg --image b.png --image c.webp --every 30   # every 30 min
emdx -d lobby slideshow --image a.jpg --image b.jpg --every 4h                  # or 1:30, 1h30
```

A **schedule** changes the image at set times of day, every day (the app's schedules). Each `--at` is a start time and the image shown from then until the next one; as in the app, there is no duration to set. The display downloads everything, then runs it on its own:

```bash
emdx -d lobby schedule --at 08:00 morning.jpg --at 12:00 lunch.jpg --at 18:30 evening.jpg
```

`--name` sets the name the display records for a slideshow or a schedule (default "emdx slideshow" / "emdx schedule"). `show-image`, `slideshow`, `schedule` and `thumbnail` find this computer's address on the display's network by themselves; `--local-ip <address>` sets the one the display should connect to (for a computer with several networks).

A start time can be used once. What the display shows before the first start time of the day has not been checked on a real display yet: start one entry at `00:00` to be sure.

## Ask the display what it is showing

A display never sends its picture on request: it *uploads* it. `emdx` starts a small receiver, invites the display to post its thumbnail there (MDC command `0xC7`, sub-command `0x54`), and saves what arrives:

```bash
emdx thumbnail                     # ask, wait for it, save it, print the path (on stdout)
emdx -d lobby thumbnail --open     # …and open it
emdx thumbnail --watch             # keep listening: a display posts one whenever its screen changes
emdx thumbnail --listen-only       # only the receiver, no display contacted, no time limit
emdx thumbnail --rotate none --out /tmp/shots   # as sent (default: auto, upright from the orientation; or 90, 180, 270)
emdx thumbnail --plain-http        # plain HTTP on 6868 instead (the app with "Secure Mobile CMS" off)
```

`emdx thumbnail` waits up to 45 seconds for the upload (`--timeout`; with `--listen-only` there is no limit unless `--timeout` is given); `--json` prints the fields the display sent with it (serial, content ID and name, content type, timestamps) and the saved file (`saved`) as JSON instead of the bare path. The display sends its timestamps in UTC; they are given in this computer's local time, with the offset (`2026-12-15T15:21:54+01:00`). The receiver uses port 6869 (`--port` for another). The MDC session stays open until the upload arrives (the app keeps its socket open too); `--no-hold` closes it right after the display acknowledges.

Files land in `<config dir>/thumbnails/<serial>/thumbnail_<uuid>.jpg`, i.e. next to your saved displays (`~/.config/emdx/thumbnails/…`, on Windows `%APPDATA%\emdx\thumbnails\…`), or anywhere you choose with `--out <dir>`, where `<serial>` is the display's serial number from the upload (`device_id`). Only the current thumbnail of each display is kept: a new one replaces the previous ones (only files named `thumbnail_…` in that display's folder are deleted). Only uploads from the target display's IP are accepted (unless `--listen-only` is used); `--open` uses `xdg-open` (on Windows, the default app for JPEG images; or `EMDX_OPENER` on both) on a JPEG copy in the temporary folder. Like the Samsung app, the receiver uses HTTPS on port 6869 (a spare one when it is taken), with a certificate pushed to the display first (MDC `0xD2/0x20`). A display trusts only the last certificate it was given, so every emdx command and `emdx serve` share one, kept in `cms-server.pem` next to your saved displays (owner-only; delete it to get a new one). `--listen-only` and `emdx serve` receive the uploads a display posts by itself (after a send from another emdx command, a slide change) once any emdx command has given it that certificate; your firewall must let the display reach it. `--plain-http` uses plain HTTP on port 6868 instead, but a display set up normally ignores plain-HTTP callback URLs and never uploads there.

This is the same mechanism the Samsung app uses.

## Check the status, wake it up or put it to sleep

```bash
emdx status                 # battery, identity, network, current settings
emdx wake                   # Wake-on-LAN
emdx sleep                  # sleep now, like the app's Sleep (in deep sleep mode or on the wired network, only its power button wakes it)
emdx status --all           # every saved display, in parallel (also: wake --all, sleep --all)
```

A sleeping display drops off the network. Settings and maintenance commands wake it with Wake-on-LAN and retry when it doesn't answer, and image/slideshow/schedule/`thumbnail` commands wake it first and wait for it like the others (unless `--no-wake` on `thumbnail`), which needs its MAC address (found automatically in most cases). `status`, `sleep`, `content-player` and `identify` connect directly without waking it first.

Waking sends a Wake-on-LAN magic packet three times, as a missed packet leaves the display asleep: broadcast on every network of this computer (not only the default one) and sent to the display's address, like the app. Your firewall must let it out (UDP 9). It only works in sleep mode (network standby on), on Wi-Fi. **On the wired network, Wake-on-LAN doesn't work**, with the PoE+ dongle or the data-port Ethernet dongle: seen on an EM32DX, asleep there it answered nothing, to emdx or to the ePaper app, and only its power button woke it. `emdx sleep` says which applies (it reads the sleep mode and the network first), and `emdx wake` reminds it.

## Change the display settings

Each setting command shows its current value when called without a value (except `change-pin`, which prompts for a new PIN, and `reset`, which requires `settings` or `defaults`/`all`). When several displays are saved, commands target the **default** display; pass `-d <name>` (or `--display <name>`, anywhere on the command line, or set `EMDX_DISPLAY`) to pick another (unlike `status`/`wake`/`sleep`, settings commands don't take `--all`).

```bash
emdx content-player mobile      # mobile (images from emdx), usb, vxt, custom-app
emdx -d lobby orientation portrait  # landscape or portrait (targeting a specific display)
emdx background-color green     # the six the app offers: white, black, red, green, blue, yellow (no custom colour)
emdx sleep-time 20              # stay awake 20 min after new content: off (mains power only), minutes or 1:30 (5 min to 23:59)
emdx sleep-after-update on      # sleep as soon as new content is shown
emdx change-pin                 # change the display PIN on the display (asked twice), then save it
emdx change-pin --new-pin 654321   # without the prompt (scripts)
emdx reset defaults             # settings back to default and stored content deleted (the app's "Reset All")
emdx daily-refresh 23:00        # screen protection time: refresh at 23:00 (every 3 days per the app; `now`: refresh now)
emdx network-standby on         # stay reachable while asleep (uses more battery)
emdx sleep-mode deep-sleep      # as in the app: sleep, deep-sleep (only the power button wakes it) or off (mains power only)
emdx poe-plus on                # PoE+ on or off (also shows whether it is on the wired network or Wi-Fi)
```

**PoE+** can be switched later, like in the app's *Power and energy saving* settings: off at any time; on only while the display is on the **wired** network. Turning it **off** on the wired network is confirmed first (the app doesn't ask; `--yes` skips the question): the display may lose its connection, and emdx can't tell over the network whether a Wi-Fi network is saved on it to fall back to. It often drops off the network before it can answer (its wired network goes with PoE+): emdx then reports PoE+ as turned off, not as an error. To reach it again, press its Bluetooth button and run `emdx setup` again with its display PIN as the pairing PIN; no factory reset is needed. A display on Wi-Fi has to be set up again with the PoE+ network, as in the app: in a terminal, `emdx poe-plus on` reads its settings, puts it in pairing mode, asks you to plug the PoE+ dongle into its power USB port, then runs the setup with PoE+ by itself. Its name, display PIN, settings, terms and what it shows stay as they are. Outside a terminal it refuses and says how (`emdx setup --poe-plus` with its display PIN as the pairing PIN). A display without PoE+ refuses the command ("Unable to control PoE+ on your device…"); `emdx status` then shows no PoE+ line.

## Manage the saved displays

```bash
emdx displays                   # list them (* = default)
emdx displays default lobby
emdx displays rename office hall
emdx displays edit lobby --host 192.168.1.60 --pin 654321 --mac ""   # change the saved address/PIN/MAC (local only; use change-pin to change it on the display)
emdx displays remove hall       # forget it in emdx only; the display is unchanged
```

Each display is saved under a short name with its IP address, display PIN and MAC address. Commands use the **default** one (the first saved, or the one you choose), or another with `-d <name>` (or `EMDX_DISPLAY`). The list is stored in `~/.config/emdx/config.json` (or `$XDG_CONFIG_HOME/emdx/`, on Windows `%APPDATA%\emdx\`, or the file named by `EMDX_CONFIG`), readable only by you since it holds PINs, and is shared with the web interface.

`--config-dir <folder>` keeps everything in another folder instead, for any command (it wins over `EMDX_CONFIG`): `config.json` and what goes next to it (web accounts and history, thumbnails, slideshows, the certificate). The folder is created when something is first saved. Pass the same one to `emdx serve` and to the other commands for them to share their displays:

```bash
emdx --config-dir ./office serve
emdx --config-dir ./office displays
```

## Factory reset, re-pair or reset a display

```bash
emdx factory-reset -d lobby           # factory reset (back to the setup screen), then removed from emdx
emdx displays remove lobby            # remove from emdx only; the display is unchanged
emdx pairing-mode -d lobby            # back to Bluetooth pairing mode only (LED blinks blue)
emdx reset settings -d lobby          # the app's "Reset Settings"
emdx reset all -d lobby               # the app's "Reset All"
emdx empty-storage -d lobby           # the app's "Empty storage": stored images (the screen then shows the stock wallpaper)
```

`factory-reset`, `reset` and `empty-storage` ask for confirmation (`--yes` skips it); `pairing-mode` and `displays remove` run immediately. `pairing-mode` sends the value the app sends (`--value`, default 2000; its meaning is unconfirmed). `factory-reset` removes nothing if the display can't be reached (use `emdx displays remove <name>` to remove an unreachable display from emdx only).

**`factory-reset` is a full factory reset**, sent like the "Factory Reset" item of the ePaper app's hidden developer menu (the display's factory menu, MDC `0xD2/0x10`): the network, display PIN, content and settings are erased and the display goes back to its setup screen with a new pairing PIN. After the reset the e-paper keeps its last image until its **power button** is pressed, and only the setup screen shows the new pairing PIN. So `factory-reset`:

1. wakes the display (Wake-on-LAN) and shows a notice on it ("Factory reset … wait one minute, then press its power button once");
2. asks for thumbnails until one shows the display has switched to the notice, then waits for the thumbnail the display sends on its own once the notice is drawn (up to 60 s), and gives the e-paper 30 s more to finish refreshing;
3. only then resets it.

If the notice doesn't show within 2½ minutes, nothing is reset. A display that can't send thumbnails gets 30 s to draw it. The whole thing takes about a minute. (Seen on an EM32DX, software S-RSEDWWC-1130.7. A display whose factory menu has no such item gets "Reset All" instead, and is factory reset with its Bluetooth and Next buttons.)

What the other ones did on an EM32DX (software S-RSEDWWC-1050.1):

| | Settings | Content | Network, display PIN, "set up" state | Pairing mode |
| --- | --- | --- | --- | --- |
| `reset settings` | sleep time back to 20 min and background colour to white (about 30 s after the display acknowledges) | kept | kept | no |
| `empty-storage` | unchanged | erased (the stock wallpaper replaces the image on screen) | kept | no |
| `reset all` | content player back to **USB**, screen protection time 01:00, sleep time 20 min, orientation **portrait** | erased (stock wallpaper, after a while) | **kept** | no |
| `pairing-mode` | unchanged | kept | kept | yes (LED blinks blue, no PIN shown) |

So "Reset All" is not a full factory reset (`factory-reset` is). Sending an image afterwards switches the content player back to *mobile* by itself. `emdx reset defaults` is the same as `emdx reset all`, and is what **Reset to default settings** in `emdx serve` sends.

## One-off use without saving

Flags always win over saved values (except for `factory-reset`, which only works on a saved display, since it removes it afterwards):

```bash
emdx status --host 192.168.1.34 --display-pin 123456
emdx show-image --host 192.168.1.34 --display-pin 123456 --image photo.jpg [--mac …]
emdx wake --mac aa:bb:cc:dd:ee:ff
```

## Environment and short names

- `EMDX_CONFIG` is the path of the settings **file** (`--config-dir` takes its folder, and wins).
- `EMDX_DISPLAY`, `EMDX_CONTENT_HTTP`, `EMDX_LOG`, `EMDX_LOG_FILE` (and `EMDX_PORT`, `EMDX_BIND`, `EMDX_WIFI_SCAN_EVERY`, `EMDX_ALLOWED_HOSTS`, `EMDX_SECURE_COOKIE` for `emdx serve`) do what their flags do.
- `LOCAL_IP` sets the address of this computer that displays connect back to (like `--local-ip`), for a computer with several networks.
- A `.env` file in the current directory is read at start, so any of these can be set there.
- Short names: `enable-ble` for `pairing-mode`, `poe` for `poe-plus` (and `--poe` for `setup --poe-plus`), `defaults` for `reset all`.

## Accounts of the web interface

```bash
emdx users add alice              # the first account is an admin; password asked twice, hidden
emdx users add bob --admin        # another admin (or --password-stdin to read it from a pipe)
emdx users list
emdx users role bob user          # admin or user; there is always one admin
emdx users passwd bob             # its open web sessions end
emdx users remove bob
```

These accounts are for `emdx serve` only, and admins can manage them there too, from the **Admin panel**. Admins manage the displays, the history and the accounts; regular users work with the displays already saved. Once one exists, the web interface asks for a login, and its history records who did what (see [Web interface](web.md#accounts-and-history)). A running `emdx serve` picks the changes up at once. The command line itself never asks for one. They are kept in `users.json` next to the saved displays, readable by you only, with bcrypt password hashes (8 to 72 characters).

## Logs

Everything (progress lines and diagnostics) goes to **stderr**, so a command's own output stays on stdout. `-v` / `-vv` / `-vvv` raise the diagnostics to info / debug / trace, `-q` hides the progress lines, and `--log-file <path>` appends everything to a file you can attach to a bug report.

Lines are formatted like Android logcat's `threadtime`, on the console and in the file. Each one has the date, time, PID, thread, a one-letter level (V dim, D cyan, I green, W yellow, E red) and a tag (the module that logged the line, `emdx` for the progress lines):

```text
11-23 12:25:19.938  1234     1 I emdx: 🔄 Connecting to "em32dx-743d"…
11-23 12:25:20.033  1234     1 V mdc: MDC → command=11 frame=AA 11 00 00 11
11-23 12:25:20.037  1234     1 D mdc: MDC command failed command=11 error=NAK …
```

The thread column is a small number per thread (from 1, in the order threads first log), not the system's thread ID. In `emdx serve` one request can move between threads, so it doesn't group lines by request. A PIN change is never written to the log, and the log file is created readable by you only.

Each run starts the log file with a `--------- beginning of emdx log … ---------` line, which separates one run from the next in an appended file. `emdx serve` also prints it on the console.

The same settings work from the environment: `EMDX_LOG_FILE`, and `EMDX_LOG` for the filters (`EMDX_LOG=emdx_controller::mdc=trace` traces one module's frames).
