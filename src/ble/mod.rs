//! Bluetooth LE setup of new displays.
//!
//! The protocol ([`proto`], [`session`]) is the same everywhere; the transport is
//! the OS's: [`bluez`] on Linux (D-Bus), [`winrt`] on Windows. [`platform`] is the
//! one this build uses: its `scan`, and its `DisplayLink` to `connect` to a display.

#[cfg(all(feature = "ble", target_os = "linux"))]
pub mod bluez;
pub mod proto;
pub mod session;
#[cfg(all(feature = "ble", windows))]
pub mod winrt;

#[cfg(all(feature = "ble", target_os = "linux"))]
pub use bluez as platform;
#[cfg(all(feature = "ble", windows))]
pub use winrt as platform;

#[cfg(all(feature = "ble", not(any(target_os = "linux", windows))))]
compile_error!(
    "Bluetooth setup (the `ble` feature) needs Linux or Windows: build with --no-default-features"
);

/// A display seen while scanning.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Found {
    /// `AA:BB:CC:DD:EE:FF`
    pub address: String,
    pub name: Option<String>,
    pub rssi: Option<i16>,
    /// `Some` when advertising in setup mode (connectable for setup).
    pub advert: Option<proto::Advert>,
}

impl Found {
    pub fn in_setup_mode(&self) -> bool {
        self.advert.is_some_and(|a| a.setup_mode)
    }
}

/// Whether a device's name is an EMDX display's. Displays in setup mode are known
/// by their advert; already-set-up ones only by name (they send a generic beacon).
#[cfg_attr(not(feature = "ble"), allow(dead_code))]
pub(crate) fn looks_like_emdx(name: Option<&str>) -> bool {
    name.is_some_and(|n| {
        n.contains("EMDX") || n.contains("ePaper") || n.contains("EM32DX") || n.contains("EM13DX")
    })
}
