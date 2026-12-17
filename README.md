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

Both share the same list of saved displays, so a display added in one shows up in the other. Tested with an EM32DX on Linux and Windows.

## 2. Compatibility

**Linux and Windows**, on x86_64 and arm64, tested with an EM32DX (on Linux, and on Windows x86_64).

Each uses its own system services: the Bluetooth setup uses BlueZ on Linux and the Windows Bluetooth APIs on Windows 10/11; the Wi-Fi list in the setup uses the Linux wireless interface (nl80211) or the Windows WLAN service; finding a display's MAC address reads the system's ARP table.

macOS is not supported at the moment.

## 3. Installation

**Download a release:** each [release](https://github.com/a-elkaim/emdx-controller/releases) has ready-made binaries for Linux on **x86_64** (`emdx-<version>-x86_64-linux.tar.gz`) and **arm64** (`emdx-<version>-aarch64-linux.tar.gz`, e.g. a Raspberry Pi with a 64-bit OS), with this README and the docs. They need glibc 2.35 or newer (e.g. Ubuntu 22.04+, Debian 12+, Raspberry Pi OS 12+) and the system's D-Bus library, present on any desktop Linux:

```bash
tar xzf emdx-*-linux.tar.gz
sudo install emdx-*-linux/emdx /usr/local/bin/
```

For **Windows 10/11** there is `emdx-<version>-x86_64-windows.zip`, and `emdx-<version>-aarch64-windows.zip` for Windows on Arm (e.g. Snapdragon laptops): unzip it and run `emdx.exe` from a terminal (Windows Terminal, PowerShell or `cmd`), or put its folder on your `PATH`. Nothing else is needed. The first time `emdx` sends an image or runs `emdx serve`, Windows Firewall asks whether to let it on the network: allow it on **private** networks, or the displays can't fetch the images (see [Web interface](docs/web.md)).

**Or build it from source**, with Rust 1.89 or newer; on Linux also the D-Bus development files (for the Bluetooth setup; `sudo apt install libdbus-1-dev pkg-config` on Debian/Ubuntu):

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

On Linux, Bluetooth setup needs BlueZ's experimental API turned on: see [Requirements](docs/build.md#requirements). On Windows it only needs Bluetooth turned on.

![The emdx web interface](docs/screenshots/web-overview.png)

## 5. Documentation

- [How to compile](docs/build.md): requirements (Linux and Windows, Bluetooth), building, publishing a release, running the tests.
- [Command line](docs/cli.md): setting up and adding displays, showing images, thumbnails, status, settings, managing and resetting displays, web accounts, logs.
- [Web interface](docs/web.md): the same features from `emdx serve`, with screenshots; optional accounts, and a history of who did what.
- [Changelog](CHANGELOG.md): what changed in each version.
- [Development](docs/development.md): how it works (MDC, content, thumbnails, Bluetooth setup), code map, adding a display command, tests.

## 6. Disclaimer

This is an independent, personal project. It is **not affiliated with, endorsed, sponsored or supported by Samsung Electronics Co., Ltd.** or any of its subsidiaries.

- Samsung, EMDX, ePaper and all related names, logos, product names and trademarks are   the property of Samsung Electronics Co., Ltd. They are used here only to identify the hardware this tool works with. All rights to Samsung's products, software, firmware, documentation and trademarks remain with Samsung; I don't own or claim any of them.
- This repository contains no Samsung software, firmware, source code or other assets. The only images of Samsung's interface are photos of my own display, taken to show how to use this tool. It talks to the display the way it was observed to communicate, for interoperability with hardware I own.
- The software is provided "as is", without warranty of any kind. Using it may affect your display, its warranty or your support options; you use it at your own risk. The author is not liable for any damage or loss resulting from its use.
