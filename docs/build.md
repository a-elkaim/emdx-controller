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

## Build

```bash
cargo build --release
./target/release/emdx --help
```

To build without Bluetooth (no first-time setup, everything else works): `cargo build --release --no-default-features`.

## Releases

Pushing a version tag such as `v1.2.3` (matching `version` in `Cargo.toml`) runs [`.github/workflows/release.yml`](../.github/workflows/release.yml) in three steps, each only if the one before passed:

```bash
# first set the same version in Cargo.toml (here 1.2.0) and commit it
git tag v1.2.0
git push origin v1.2.0
```

1. **Tests**, on an x86_64 and an arm64 runner: every unit and integration test, with all features and again without Bluetooth (`--no-default-features`); on x86_64 also clippy with warnings as errors (both builds), and the minimum Rust version (`rust-version`, 1.89) building it. A failure stops everything: nothing is built or published.
2. **Builds**: the release binary on each runner (Ubuntu 22.04, so they run on glibc 2.35 and newer), packaged as `emdx-<version>-<arch>-linux.tar.gz` (`x86_64` and `aarch64`) with the README, the changelog and these docs, plus a `.sha256` checksum each.
3. **Release**: a GitHub release with those four files.

Started by hand (*Actions → Release → Run workflow*), it tests and builds both and keeps the archives as the run's artifacts, but publishes nothing.

## Run the tests

```bash
cargo test --all-features                # everything (what the release runs, with the next three)
cargo test --no-default-features         # without Bluetooth
cargo clippy --all-features --all-targets -- -D warnings
cargo clippy --no-default-features --all-targets -- -D warnings
```

The tests need no display (see [Tests](development.md#tests)).
