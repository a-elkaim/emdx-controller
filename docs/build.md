# How to compile

[← Back to the README](../README.md)

## Requirements

- **Linux** and **Rust 1.89** or newer (`rustup` is the easiest way to get it).
- To build the Bluetooth setup (the default): the **D-Bus development files** and `pkg-config` (`sudo apt install libdbus-1-dev pkg-config` on Debian/Ubuntu, `sudo dnf install dbus-devel pkgconf-pkg-config` on Fedora).
- For first-time setup over Bluetooth only: a Bluetooth adapter and **BlueZ**, with its experimental API turned on (**required**). The display supports both Bluetooth LE and Classic, and without this API BlueZ connects to it over Classic, where the setup service doesn't exist; `emdx setup` then stops and tells you to enable it:

  ```bash
  sudo sed -i 's/^#Experimental = false/Experimental = true/' /etc/bluetooth/main.conf
  sudo systemctl restart bluetooth
  ```

## macOS

- **Rust 1.89** or newer (`rustup`, or Homebrew's `rustup`); nothing else to install. The Bluetooth setup uses CoreBluetooth through [btleplug](https://github.com/deviceplug/btleplug).
- The first Bluetooth scan makes macOS ask whether your terminal app may use Bluetooth: allow it (System Settings → Privacy & Security → Bluetooth).
- During `emdx setup`, macOS shows its own pairing dialog when the display asks for pairing: answer it with the code on the display, within 90 s.
- `-vv` logs the display's Bluetooth services and characteristics, useful when setup stops before authorization.

The build and the tests are the same as on Linux (below).

## Build

```bash
cargo build --release
./target/release/emdx --help
```

To build without Bluetooth (no first-time setup, everything else works): `cargo build --release --no-default-features`.

## Releases

Pushing a version tag builds and publishes a release (`.github/workflows/release.yml`):

```bash
# first set the same version in Cargo.toml (here 1.1.0) and commit it
git tag v1.1.0
git push origin v1.1.0
```

The workflow checks that the tag matches the version in `Cargo.toml`, then on Ubuntu 22.04 for **x86_64** and for **arm64** (GitHub's native arm64 runner, so the binaries run on glibc 2.35 and newer) runs the tests and builds the binary. It checks the minimum Rust version once, then attaches `emdx-<version>-x86_64-linux.tar.gz` and `emdx-<version>-aarch64-linux.tar.gz` (each with the binary, the README and the docs) and their SHA-256 checksums to the GitHub release.

To try the builds without releasing, run it by hand (**Actions → Release → Run workflow**): it builds and tests both, keeps the archives as the run's artifacts, and publishes nothing.

## Run the tests

```bash
cargo test
```

The tests need no display (see [Tests](development.md#tests)).
