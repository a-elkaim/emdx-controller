# Web interface

[← Back to the README](../README.md)

```bash
emdx serve                       # http://127.0.0.1:3001 (scans Wi-Fi every 2 min: --wifi-scan-every)
emdx serve --port 8080 --bind 0.0.0.0    # expose on the network (or EMDX_PORT / EMDX_BIND / EMDX_WIFI_SCAN_EVERY)
```

By default, `emdx serve` only listens on `127.0.0.1` (this computer). The web interface and its `/api` endpoints have **no login**: if you expose them on your network with `--bind 0.0.0.0` (or a specific interface address), anyone who can reach the port can control your displays, so use a firewall or reverse proxy on a shared network (`emdx serve` warns at start when it isn't bound to this computer only). The displays connect back to this computer, so your firewall must let them reach TCP ports **6869-6879**: the thumbnail receiver holds 6869 (it only takes uploads from the saved displays' addresses), and images, slideshows and schedules are served from the first free port of 6870-6879 while they are sent.

![The emdx web interface: the saved displays on the left, the selected display's actions and cards on the right](screenshots/web-overview.png)

**About** (far right of the top bar) shows the version, the licence, a link to the project page and the disclaimer.

## Set up a fresh display (new, or factory reset)

**Set up a new display** (top right) opens the setup in five steps:
1. **The display:** (one setup at a time) scan Bluetooth and pick it (it must show its setup screen), enter the pairing PIN (under the QR code), and a display name, used both in emdx and on the display. A display emdx set up before is recognized from the scan and keeps its saved name; once set up, its earlier entry (same MAC or Bluetooth address) is replaced, so it is never saved twice.
2. **Network:** **Wi-Fi** (pick from nearby 2.4 GHz networks scanned from this computer, with **Rescan** and **Other network…**, or enter the name directly when scanning isn't permitted, plus the password; 2.4 GHz only), **Wired network data** (an Ethernet dongle on the data USB port) or **Wired network power and data, PoE+** (a PoE+ dongle on the power USB port: power and data over one cable). **IP settings**: automatic (DHCP), or manual with a fixed IP address, subnet mask (`255.255.255.0` or `24`), gateway and DNS server (default: the gateway). On a display without PoE+, a PoE+ setup stops before changing anything.
3. **Display settings:** orientation (landscape or portrait), sleep time, network standby and screen protection time, filled in with the ePaper app's defaults: portrait, 20 minutes, network standby off, 01:00.
4. **Finish:** the display PIN to use from now on (required, entered twice).
5. **Terms & conditions:** whether to accept Samsung's terms (optional; left unticked, they are declined).

**Set up** looks disabled until everything required is filled in; clicking it before then says what is still missing.

**Set up** opens the progress in a pop-up of its own, which follows the newest line. It turns green when the setup is done (the display then appears in the list and shows its identification image), or red when it failed: **Back to the setup** reopens the form as you filled it in, to fix it and try again. **Set up a new display** only appears when `emdx` is built with Bluetooth.

> [!NOTE]
> The pairing PIN only serves for this setup. Afterwards, the display uses the display PIN chosen in step 4. A display that was set up before shows no PIN (the scan list says so): its pairing PIN is its display PIN.

![The "Set up a new display" dialog: Bluetooth scan, network, display settings, display PIN and terms](screenshots/web-setup.png)

## Add a display that is already set up (needs its display PIN)

**Add an already set up display** (top right) searches your network as it opens and lists the displays that answer (marking ones already saved; **Search again** repeats it). Pick one to fill in its address and MAC, or type the IP address yourself, then give it a name and its display PIN. **Check the PIN with the display first** (ticked by default) connects to it before saving; **Make it the default display** makes it the one the command line uses. The MAC is read from the display when possible.

> [!NOTE]
> This needs the **display PIN**, the one chosen during the display's setup, not the temporary pairing PIN shown on a setup screen.

![The "Add an already set up display" dialog](screenshots/web-add.png)

## Show an image

Drop an image on **Show an image**, or click it to choose one. A preview shows it in a frame the shape of the screen, in the display's orientation and on its background colour, as the display will show it; **Fill the screen** switches the preview to the crop live. **Send to display** sends it (**Choose another**, or dropping another image, replaces it first). JPEG, PNG, WebP, GIF and BMP are supported; the image is converted to JPEG before being sent, and the content player is switched to *Mobile* if needed (no other setting changes). **Identify** (top of the page) shows the display's name and details on it.

**Slideshow** (below) has **Edit slideshow…** to open the editor: add images, drag them into order, set the time between images (5 min to 24 h), then **Send to display** (or **Send slideshow** directly from the card). The display keeps showing them in turn by itself. Each image has its own **Fill the screen** box: ticked, that image is cropped to fill the screen when sent, and its tile shows the crop. Each display's slideshow is saved as you edit it, in `slideshows/<display>/` next to the saved-displays file (`~/.config/emdx/` by default; `slideshow.json` and the images as JPEG), so it can be changed and sent again later; it follows a renamed display and goes away with a removed one.

**Schedule** changes the image at set times of day, every day: **Add a time**, set when it starts, choose its image, then **Send schedule**. An image stays until the next time. Each time has its own **Fill the screen** box, and its thumbnail shows the crop.

**Fill the screen (crop the edges)** zooms in on an image that isn't the screen's shape and crops its edges (keeping the centre), instead of showing it whole with the background colour around it. In **Show an image** the browser remembers it; in a slideshow and a schedule it is set per image (a slideshow saves it with each image, which itself is kept uncropped, so the choice can be changed later).

![Show an image, What is on the screen, Slideshow and Schedule cards](screenshots/web-image.png)

## See what is on the screen

Every display card has a **"What is on the screen"** card: the last thumbnail the display sent, with its content name, content type and timestamp (click it for full size), plus an **Ask the display** button.

`emdx serve` starts the thumbnail receiver (HTTPS on port 6869 like the ePaper app, or the first free one of 6870-6879) when it boots, so a display also posts a new thumbnail by itself whenever what it shows changes. It only does so once it has finished redrawing, which can take a minute or more: meanwhile the page shows the image just sent, darkened with a spinner, whether it was sent from the page or from the command line (`emdx show-image`, `identify` and `setup` tell a running `emdx serve` what they sent, through the `serve.url` file it keeps next to the saved displays; only this computer is contacted, never the display). Only the newest one per display is kept, in memory and on disk: the previous file is deleted. Uploads are only taken from the saved displays' addresses, and each one is matched to the display at the address it came from. Every thumbnail is turned upright from the display's orientation (a portrait screen arrives sideways), read from the display when it uploads:

```bash
curl localhost:3001/api/displays/lobby/thumbnail      # newest one, or 404
curl -X POST localhost:3001/api/displays/lobby/thumbnail   # ask, and wait up to 45 s
curl "localhost:3001/api/displays/lobby/thumbnail/image?file=SN123/thumbnail_x.jpg"
```

The image route only serves files `emdx` itself saved under its thumbnail directory.

## Check the status, wake it up or put it to sleep

The page reads the display when you select it: reachable or not, battery, and **About this display** (model, serial, software, MACs, orientation, background colour, clock, setup state, unique IDs). **Refresh status**, **Wake** and **Sleep** are at the top. **Sleep** puts the display to sleep now, like the app's Sleep, without changing any setting: whether the network can wake it again depends on its sleep mode and network. In **deep sleep** mode (network standby off), and on the **wired network**, it warns first, since only the display's power button wakes it then (the warning can be turned off). **Wake** sends Wake-on-LAN, which wakes a display on Wi-Fi in sleep mode only: not on the wired network, PoE+ or Ethernet dongle (seen on an EM32DX: neither emdx nor the ePaper app woke it). When the display can't be reached, the advice shown says so for a display last seen on the wired network.

![The display header (reachable, battery, actions) and About this display](screenshots/web-status.png)

## Change the display settings

**Display settings** has the content player, orientation (landscape or portrait), background colour (pick from the six the app offers: white, black, red, green, blue and yellow, shown as colour swatches with the current one highlighted; the display has no other colour, so a custom one has to be part of the image), sleep mode (sleep, deep sleep after a confirmation, or off, which requires mains power; it sets sleep time and network standby), sleep after (5 min to 23 h 59 min; above 20 min it warns about power use), **Sleep right after a content update**, and the screen protection time (when the screen is refreshed to prevent ghost images, every 3 days according to the app; **Now** refreshes at once). On a display with PoE+, a **PoE+** switch turns it on or off; it waits for the display to accept the change (a spinner meanwhile). On Wi-Fi, PoE+ needs a new network setup: like in the app, turning it on asks first (plug the PoE+ dongle in), then puts the display in pairing mode and sets it up again with PoE+ by itself, in the setup progress pop-up; its name, display PIN, settings, terms and what it shows stay as they are. Turning it off while on the wired network asks first, since the display may lose its connection; when it does drop off the network, that is reported as PoE+ turned off, not as an error. Changes apply as soon as you pick a value. **Display settings** also has **Reset to default settings** (sends the app's "Reset All": resets settings and deletes stored content while keeping the network and display PIN) and **Display PIN → Change…**. **About this display** shows the network in use (wired or Wi-Fi) and whether PoE+ is on.

<img src="screenshots/web-settings.png" width="480" alt="The Display settings card">

## Manage the saved displays

The list on the left shows the saved displays (the same as `emdx displays`). **EMDX Settings** (button at the top) changes a display's name, IP address, saved PIN or MAC address, or makes it the default; the saved PIN there only changes what emdx uses. **Display PIN → Change…** in Display settings sets a new PIN on the display itself (like the app's "Change PIN"); emdx checks that the display accepts it, then saves it.

![The EMDX Settings dialog: name, IP address, saved PIN and MAC address](screenshots/web-emdx-settings.png)

## Forget a display

**Forget display…** (in **EMDX Settings**) offers two choices, each with its own button:
- **Factory reset and forget** erases everything on the display (network, display PIN, content, settings), sends it back to its setup screen and removes it from the list. It first shows a notice on the display and resets it only once that is drawn (about a minute, like `emdx factory-reset`). A display whose factory menu has no "Factory Reset" item gets "Reset All" instead (network and display PIN kept) and is still removed; factory reset it with its Bluetooth and Next buttons. The e-paper keeps that notice after the reset: **press the display's power button once**, as it says, and the setup screen with the QR code and the new pairing PIN appears, for **Set up a new display**. The dialog then shows that last step, with only **Close**. This needs the display to answer: while emdx can't reach it (or is still trying), the choice is greyed out.
- **Remove from emdx only** removes it from the list at once and leaves the display as it is (its network, display PIN, settings and the content sent to it stay; add it back later with its display PIN). It also stops whatever was still trying to reach the display. To set such a display up again later, factory reset it on the display: hold its **Bluetooth** and **Next** buttons together for 5 seconds.

![The Forget confirmation](screenshots/web-forget.png)

Resetting only the settings, erasing only the stored images and pairing mode are in the command line (`emdx reset settings`, `emdx empty-storage`, `emdx pairing-mode`) and in the API below, not in the page.

## JSON API

The page uses a JSON API under `/api`, which scripts can use too (same lack of login: see the top of this page). `{name}` is a saved display's name. Errors come back as `{"error": "…"}` with an HTTP status; a request still running for a display that gets removed ends with `410 Gone` (`"reason": "removed"`).

| Route | What it does |
| --- | --- |
| `GET /api/displays`, `POST /api/displays` | list the saved displays; add one (`name`, `host`, `pin`, optional `mac`, `verify`, `make_default`) |
| `PATCH /api/displays/{name}`, `DELETE /api/displays/{name}` | change the saved name, IP, PIN or MAC; remove it from emdx only |
| `POST /api/displays/{name}/default` | make it the default |
| `GET /api/displays/{name}/status` | reachable, battery, identity and settings |
| `PUT /api/displays/{name}/settings` | change settings (the fields of the Display settings card) |
| `POST /api/displays/{name}/wake`, `…/sleep` | Wake-on-LAN; sleep now (`deepSleep`: in deep sleep mode; `powerButtonOnly`: `deep-sleep` or `wired` when only its power button wakes it, else null) |
| `POST /api/displays/{name}/image` | show an image (multipart form, the file in an `image` field; `?fill=true` to crop) |
| `POST /api/displays/{name}/slideshow`, `…/schedule` | send a slideshow or a schedule (multipart forms, like the page sends them) |
| `GET`/`PUT /api/displays/{name}/slideshow/saved`, `GET …/slideshow/image/{id}`, `POST …/slideshow/send` | the saved slideshow of the editor, its images, and sending it |
| `POST /api/displays/{name}/identify` | show the identification image |
| `POST /api/displays/{name}/poe-plus-setup` | a display on Wi-Fi: pairing mode, then set up again with PoE+, keeping its name, PIN and settings (streams like `/api/ble/provision`) |
| `POST /api/displays/{name}/sent` | an image just sent to it elsewhere (body: the image): open pages show it until the display's thumbnail comes |
| `GET /api/displays/{name}/sent/image` | a small JPEG of the image last sent to it |
| `POST /api/displays/{name}/refresh-now` | screen protection refresh now |
| `GET`/`POST /api/displays/{name}/thumbnail`, `GET …/thumbnail/image` | see [What is on the screen](#see-what-is-on-the-screen) |
| `POST /api/displays/{name}/change-pin` | set a new display PIN (`newPin`) on the display, then save it |
| `POST /api/displays/{name}/reset` | `kind`: `settings` (Reset Settings) or `all` (Reset All, not a factory reset) |
| `POST /api/displays/{name}/empty-storage` | erase the stored images (the app's "Empty storage") |
| `POST /api/displays/{name}/pairing-mode` | back to Bluetooth pairing mode |
| `POST /api/displays/{name}/forget` | factory reset and remove (see [Forget a display](#forget-a-display)) |
| `GET /api/discover` | displays answering on the network |
| `GET /api/features` | version, licence, project page, and whether Bluetooth setup is built in |
| `GET /api/wifi`, `POST /api/wifi/scan` | Wi-Fi networks around this computer; scan again |
| `GET /api/events` | server-sent events: `displays` (the saved list changed, here or from the command line: the settings file is checked every 2 seconds), `sent` (an image was just sent to a display), `thumbnail` (one was received), `wifi` (new scan) |
| `GET /api/ble/scan`, `POST /api/ble/provision` | Bluetooth scan and setup (only when built with Bluetooth) |
