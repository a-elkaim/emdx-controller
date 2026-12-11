# emdx-controller

An unofficial, independent tool to control EMDX e-paper displays from a computer.

## 1. Introduction

I wanted to control my 32" e-paper display (EM32DX) from my own computer and my own network, without the clunky phone app.

This project does what the app does, and a bit more:

- Set up a new (or factory-reset) display over Bluetooth and put it on your network;
- Show images, slideshows and daily schedules on it, and an identification card to tell displays apart;
- ask the display what it is showing: it uploads a thumbnail of its own screen, which `emdx` saves and shows (in the web interface too);
- Read its status (battery, network, identity) and change its settings (content player, orientation, background colour, sleep mode and sleep time, sleep after update, screen protection time, network standby, PoE+, display PIN);
- Factory reset it over the network (back to its setup screen) and remove it from `emdx`.

Everything is in one small binary, `emdx`, with two ways to use it:

- a **command line** (`emdx --help`);
- a **web interface** with the same features (`emdx serve`).

Both share the same list of saved displays, so a display added in one shows up in the other. Tested with an EM32DX on Linux, and on macOS (where the Bluetooth setup is still experimental).

## 2. Compatibility

**Linux and macOS.** Windows is not supported at the moment.

- **Linux:** the Bluetooth setup uses BlueZ, the Wi-Fi list in the web setup uses the Linux wireless interface (nl80211), and a display's MAC address comes from the system's ARP table.
- **macOS:** builds from source (see [How to compile](docs/build.md#macos)). Everything over the network (adding a display, images, settings, Wake-on-LAN) has been tested on an EM32DX. The Bluetooth setup uses CoreBluetooth: scanning, connecting and pairing have been tested, but a complete first-time setup over Bluetooth hasn't been yet (the test display was set up with the app after a firmware update), so treat it as experimental. Some differences come from macOS itself:
  - Bluetooth addresses are hidden from apps, so a display is named by the UUID macOS gives it (`emdx setup --list` shows it).
  - Pairing is done by macOS: when the display asks for it, macOS shows a pairing dialog; answer it with the code on the display. Apps can't remove a pairing, so after a factory reset forget the display in System Settings → Bluetooth.
  - macOS shows the ARP table only to programs signed with a Developer ID, which an `emdx` built from source isn't (even the `arp` it starts sees no entries). So `add` asks the display for its own MAC address instead (with its PIN). `discover`, which has no PIN, shows the MAC as unknown.

### Display firmware

**Update the display's firmware first** if its Bluetooth setup fails. On older firmware, an EM32DX paired over Bluetooth but kept its setup service locked, with Samsung's app on Android and iOS as with `emdx` on macOS. Updating it to **S-RSEDWWC 1130.7** fixed it.

- **Which version it runs:** `emdx status` shows it (`Software: S-RSEDWWC-1130.7`) once the display is on the network; before that, the Samsung E-Paper app or the display's own information screen.
- **Where to get it:** the **Upgrade File (USB type)**, e.g. `S-RSEDWWC_1130.7_USB_Common.zip` (about 860 MB), under *Manuals & Downloads* on Samsung's support page for your model (search your model code from the label on the back, e.g. [LH32EMDIBGBXEN](https://www.samsung.com/uk/support/model/LH32EMDIBGBXEN/)). Regions don't all list the latest version: the UK page had 1130.7 when others still listed 1040–1100. Samsung's [ePaper configurator](https://epaper-setup.samsungedo.com/) also links the latest package and describes the steps below.
- **How to install it:**
  1. Format a USB-C stick of **16 GB or less** as **FAT32** (on macOS: Disk Utility → Erase → MS-DOS (FAT), Master Boot Record).
  2. Unzip the package to the **root** of the stick, keeping its folders: the stick must hold `S-RSEDWWC/image/upgrade.msd` (and `info.txt`), not nested in another folder.
  3. With the display **on and plugged into power**, insert the stick into its **USB-data port** (the one with the USB icon, not the power port). The update starts by itself when the stick holds a newer version.
  4. Wait a few minutes for it to finish and restart. Don't unplug the power or the stick meanwhile.

## 3. Installation

**Download a release:** each [release](https://github.com/a-elkaim/emdx-controller/releases) has ready-made binaries for Linux on **x86_64** (`emdx-<version>-x86_64-linux.tar.gz`) and **arm64** (`emdx-<version>-aarch64-linux.tar.gz`, e.g. a Raspberry Pi with a 64-bit OS), with this README and the docs. They need glibc 2.35 or newer (e.g. Ubuntu 22.04+, Debian 12+, Raspberry Pi OS 12+) and the system's D-Bus library, present on any desktop Linux:

```bash
tar xzf emdx-*-linux.tar.gz
sudo install emdx-*-linux/emdx /usr/local/bin/
```

**Or build it from source**, with Rust 1.89 or newer and the D-Bus development files (for the Bluetooth setup; `sudo apt install libdbus-1-dev pkg-config` on Debian/Ubuntu):

```bash
cargo build --release
sudo install target/release/emdx /usr/local/bin/
```

See [How to compile](docs/build.md) for the details, building without Bluetooth, and running the tests.

## 4. Quick start

```bash
emdx setup lobby                    # set up a new display over Bluetooth
emdx show-image --image photo.jpg   # show an image on it
emdx serve                          # or use the web interface: http://localhost:3001
```

On Linux, Bluetooth setup needs BlueZ's experimental API turned on: see [Requirements](docs/build.md#requirements). On macOS, allow your terminal app to use Bluetooth when asked (System Settings → Privacy & Security → Bluetooth).

![The emdx web interface](docs/screenshots/web-overview.png)

## 5. Documentation

- [How to compile](docs/build.md): requirements (Bluetooth / BlueZ), building, publishing a release, running the tests.
- [Command line](docs/cli.md): setting up and adding displays, showing images, thumbnails, status, settings, managing and resetting displays, logs.
- [Web interface](docs/web.md): the same features from `emdx serve`, with screenshots.
- [Development](docs/development.md): how it works (MDC, content, thumbnails, Bluetooth setup), code map, adding a display command, tests.

## 6. Disclaimer

This is an independent, personal project. It is **not affiliated with, endorsed, sponsored or supported by Samsung Electronics Co., Ltd.** or any of its subsidiaries.

- Samsung, EMDX, ePaper and all related names, logos, product names and trademarks are   the property of Samsung Electronics Co., Ltd. They are used here only to identify the hardware this tool works with. All rights to Samsung's products, software, firmware, documentation and trademarks remain with Samsung; I don't own or claim any of them.
- This repository contains no Samsung software, firmware, source code or other assets. The only images of Samsung's interface are photos of my own display, taken to show how to use this tool. It talks to the display the way it was observed to communicate, for interoperability with hardware I own.
- The software is provided "as is", without warranty of any kind. Using it may affect your display, its warranty or your support options; you use it at your own risk. The author is not liable for any damage or loss resulting from its use.
