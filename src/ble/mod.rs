//! Bluetooth LE setup of new displays.

#[cfg(all(feature = "ble", target_os = "linux"))]
pub mod bluez;
#[cfg(all(feature = "ble", target_os = "macos"))]
pub mod corebt;
/// On macOS the CoreBluetooth transport stands in for BlueZ, with the same API.
#[cfg(all(feature = "ble", target_os = "macos"))]
pub use corebt as bluez;
pub mod proto;
pub mod session;
