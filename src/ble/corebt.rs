//! CoreBluetooth transport (macOS, via btleplug) for the BLE setup protocol.
//!
//! Same surface as the BlueZ transport (`scan`, `Found`, `BluezLink`), so the
//! callers don't change. The differences come from CoreBluetooth itself:
//!
//! - A display is named by the UUID macOS gives the peripheral, not its MAC
//!   address (macOS never exposes Bluetooth addresses to apps).
//! - CoreBluetooth always connects over LE, so the dual-mode trap BlueZ needs
//!   `ConnectDevice` for doesn't exist here.
//! - Apps can't start, observe or remove pairing. macOS pairs by itself when a
//!   protected attribute is touched (or when the display asks), and shows its
//!   own dialog when a code is needed. So instead of waiting for `Paired`, this
//!   touches the protected characteristic and waits for the setup service to
//!   become usable.

use std::{pin::Pin, time::Duration};

use anyhow::{anyhow, bail, Context, Result};
use btleplug::{
    api::{
        Central, CentralState, CharPropFlags, Characteristic, Manager as _, Peripheral as _,
        ScanFilter, ValueNotification, WriteType,
    },
    platform::{Adapter, Manager, Peripheral},
};
use futures::{Stream, StreamExt};

use super::{
    proto::{self, Advert},
    session::Link,
};

/// How long to wait for the display's setup service to show up (and so for
/// pairing to finish) after connecting (the app allows 20 s).
const PAIR_WAIT: Duration = Duration::from_secs(30);
/// How long to look for a display's advert right before connecting (the app: 10 s)
const ADVERT_SCAN: Duration = Duration::from_secs(10);
/// MTU to assume when CoreBluetooth reports none (macOS usually negotiates 185+).
const FALLBACK_MTU: usize = 185;
/// How long a person has to answer the macOS pairing dialog.
const PASSKEY_WAIT: Duration = Duration::from_secs(90);

/// A display seen while scanning.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Found {
    /// The peripheral UUID macOS assigned (stable on this Mac).
    pub address: String,
    pub name: Option<String>,
    pub rssi: Option<i16>,
    /// `Some` when advertising in setup mode (connectable for setup).
    pub advert: Option<Advert>,
}

impl Found {
    pub fn in_setup_mode(&self) -> bool {
        self.advert.is_some_and(|a| a.setup_mode)
    }
}

fn looks_like_emdx(name: Option<&str>) -> bool {
    name.is_some_and(|n| {
        n.contains("EMDX") || n.contains("ePaper") || n.contains("EM32DX") || n.contains("EM13DX")
    })
}

/// The first Bluetooth adapter, once CoreBluetooth says it is powered on.
async fn adapter() -> Result<Adapter> {
    let manager = Manager::new().await.context("starting CoreBluetooth")?;
    let adapter = manager
        .adapters()
        .await
        .context("listing Bluetooth adapters")?
        .into_iter()
        .next()
        .context("no Bluetooth adapter found")?;
    // CoreBluetooth reports Unknown for a moment after start-up
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match adapter.adapter_state().await {
            Ok(CentralState::PoweredOn) => return Ok(adapter),
            Ok(CentralState::PoweredOff) => bail!("Bluetooth is turned off on this Mac"),
            _ if tokio::time::Instant::now() >= deadline => bail!(
                "Bluetooth isn't available. Turn it on, and allow this terminal app to use it \
                 (System Settings → Privacy & Security → Bluetooth)"
            ),
            _ => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

/// What a peripheral's latest advertisement says.
async fn describe(p: &Peripheral) -> Option<Found> {
    let props = p.properties().await.ok().flatten()?;
    let name = props.local_name.or(props.advertisement_name);
    let advert = props
        .manufacturer_data
        .get(&proto::SAMSUNG_COMPANY_ID)
        .and_then(|data| proto::parse_advert(data));
    if advert.is_none() && !looks_like_emdx(name.as_deref()) {
        return None;
    }
    Some(Found {
        address: p.id().to_string(),
        name,
        rssi: props.rssi,
        advert,
    })
}

/// Scan for EMDX displays. Displays in setup mode are identified by their
/// advertisement; already-set-up ones only by name (they send a generic beacon).
pub async fn scan(duration: Duration) -> Result<Vec<Found>> {
    let adapter = adapter().await?;
    adapter
        .start_scan(ScanFilter::default())
        .await
        .context("starting a Bluetooth scan")?;
    tokio::time::sleep(duration).await;
    let _ = adapter.stop_scan().await;
    let mut found = Vec::new();
    for p in adapter.peripherals().await.unwrap_or_default() {
        if let Some(f) = describe(&p).await {
            found.push(f);
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.rssi.unwrap_or(i16::MIN)));
    Ok(found)
}

/// Scan until the peripheral named `address` (its UUID, or its advertised
/// name) is seen, and return it with its advert.
async fn find(
    adapter: &Adapter,
    address: &str,
    wait: Duration,
) -> Result<(Peripheral, Option<Advert>)> {
    let wanted = address.trim().to_ascii_lowercase();
    adapter
        .start_scan(ScanFilter::default())
        .await
        .context("starting a Bluetooth scan")?;
    let deadline = tokio::time::Instant::now() + wait;
    let result = 'scan: loop {
        for p in adapter.peripherals().await.unwrap_or_default() {
            let id = p.id().to_string().to_ascii_lowercase();
            let found = describe(&p).await;
            let name = found
                .as_ref()
                .and_then(|f| f.name.as_deref())
                .map(str::to_ascii_lowercase);
            if id == wanted || name.as_deref() == Some(wanted.as_str()) {
                // Wait a little for the advert when only the name was seen so far
                if found.as_ref().is_some_and(|f| f.advert.is_some())
                    || tokio::time::Instant::now() + Duration::from_secs(2) >= deadline
                {
                    break 'scan Ok((p, found.and_then(|f| f.advert)));
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break Err(anyhow!(
                "the display {address} wasn't seen over Bluetooth within {} s; is it in setup \
                 (pairing) mode and in range? (`emdx setup` without --address scans for it)",
                wait.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let _ = adapter.stop_scan().await;
    result
}

/// The setup characteristic, if service discovery currently shows it.
fn setup_characteristic(p: &Peripheral) -> Option<Characteristic> {
    p.characteristics()
        .into_iter()
        .find(|c| c.service_uuid == proto::SERVICE_UUID && c.uuid == proto::COMMAND_UUID)
}

/// Connected GATT link to a display's setup characteristic.
pub struct CoreBluetoothLink {
    peripheral: Peripheral,
    characteristic: Characteristic,
    notifications: Pin<Box<dyn Stream<Item = ValueNotification> + Send>>,
    mtu: usize,
}

/// The name the callers use on every system.
pub type BluezLink = CoreBluetoothLink;

impl CoreBluetoothLink {
    /// Connect, let macOS pair, and subscribe to the command characteristic.
    /// `passkey` is the PIN on the display's screen: macOS asks for it in its
    /// own dialog when the display wants it, so it is only shown here.
    pub async fn connect(
        address: &str,
        passkey: Option<u32>,
        timeout: Duration,
    ) -> Result<CoreBluetoothLink> {
        let adapter = adapter().await?;
        if let Some(p) = passkey {
            crate::say!(
                "🔑 If macOS asks for a Bluetooth pairing code, enter {p:06} (the PIN on the display)"
            );
        }
        let mut last = anyhow!("could not connect");
        // A second connection, bonded by then, can see what the first one couldn't
        for attempt in 1..=2 {
            if attempt > 1 {
                crate::say!("🔄 Connecting again...");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let (peripheral, advert) = match find(&adapter, address, ADVERT_SCAN).await {
                Ok(found) => found,
                Err(e) => {
                    last = e;
                    continue;
                }
            };
            if attempt == 1 && advert.is_some_and(|a| !a.old_ble) {
                crate::say!(
                    "🤝 The display has the newer Bluetooth stack: macOS will pair with it"
                );
            }
            match tokio::time::timeout(timeout, peripheral.connect()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    last = anyhow!(e).context(format!("connecting to {address} over Bluetooth LE"));
                    continue;
                }
                Err(_) => {
                    last = anyhow!(
                        "connecting to {address} over Bluetooth LE timed out; is the display in \
                         setup (pairing) mode and in range?"
                    );
                    continue;
                }
            }
            match open(&peripheral).await {
                Ok((characteristic, notifications, mtu)) => {
                    let mut link = CoreBluetoothLink {
                        peripheral,
                        characteristic,
                        notifications,
                        mtu,
                    };
                    link.bond().await;
                    return Ok(link);
                }
                Err(e) => {
                    tracing::debug!("attempt {attempt} failed: {e:#}");
                    let _ = peripheral.disconnect().await;
                    last = e;
                }
            }
        }
        Err(last)
    }

    /// Like the app: the first START_AUTH write makes the OS bond (the setting
    /// characteristic is protected), then wait 1 s and drop the stale reply.
    /// macOS can't say whether the link is paired, so this always runs; the
    /// session's own START_AUTH then gets a fresh challenge.
    async fn bond(&mut self) {
        if let Ok(frames) = proto::encode_request(
            proto::cmd::START_AUTH,
            &[],
            proto::op::AUTHORIZATION,
            self.mtu,
        ) {
            for frame in &frames {
                if let Err(e) = self.write(frame).await {
                    crate::say_err!("⚠️  Bluetooth pairing may not have completed ({e:#})");
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        while tokio::time::timeout(Duration::from_millis(300), self.recv())
            .await
            .is_ok_and(|n| n.is_ok())
        {}
    }

    /// Disconnect. macOS keeps the bond (apps can't remove it): after a factory
    /// reset of the display, forget it in System Settings → Bluetooth.
    pub async fn close(self) {
        let _ = self.peripheral.unsubscribe(&self.characteristic).await;
        let _ = self.peripheral.disconnect().await;
    }
}

/// On a connected display: wait for the setup characteristic and subscribe.
/// CoreBluetooth keeps the GATT table it read before the link was encrypted,
/// where the display hides the setup characteristic's CCCD ("attribute could
/// not be found"); the caller then reconnects, bonded and so encrypted at once.
async fn open(
    p: &Peripheral,
) -> Result<(
    Characteristic,
    Pin<Box<dyn Stream<Item = ValueNotification> + Send>>,
    usize,
)> {
    // The display starts pairing ~110 ms after connecting: let that settle
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut characteristic = wait_for_setup_service(p).await?;
    dump_gatt(p);
    if characteristic.descriptors.is_empty() {
        // No CCCD: the link isn't encrypted yet. Reading the other characteristics
        // may hit a protected one, which makes macOS pair; then look again.
        tracing::debug!("setup characteristic has no CCCD; reading others to prompt pairing");
        for c in p.characteristics() {
            if c.properties.contains(CharPropFlags::READ) {
                let r = tokio::time::timeout(Duration::from_secs(10), p.read(&c)).await;
                tracing::debug!("read {}: {:?}", c.uuid, r.map(|r| r.map(|v| v.len())));
            }
        }
        // The display uses passkey pairing: macOS shows a dialog asking for the
        // code on the display's screen. Give a person time to answer it, then
        // the table (and the CCCD) appear on the now-encrypted link.
        crate::say!(
            "🔑 Waiting up to {} s for Bluetooth pairing: answer the macOS pairing dialog with the \
             code shown on the display",
            PASSKEY_WAIT.as_secs()
        );
        let deadline = tokio::time::Instant::now() + PASSKEY_WAIT;
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if !p.is_connected().await.unwrap_or(false) {
                bail!("the display disconnected while waiting for pairing");
            }
            let _ = p.discover_services().await;
            characteristic =
                setup_characteristic(p).context("the setup characteristic disappeared")?;
            if !characteristic.descriptors.is_empty() {
                crate::say!("🤝 Paired");
                dump_gatt(p);
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                dump_gatt(p);
                bail!(
                    "Bluetooth pairing didn't finish within {} s (the setup characteristic is \
                     still locked). If pairing was accepted and this persists, update the \
                     display's firmware: an EM32DX that did this on older firmware was fixed \
                     by S-RSEDWWC 1130.7, installed from a USB stick",
                    PASSKEY_WAIT.as_secs()
                );
            }
        }
    }
    p.subscribe(&characteristic)
        .await
        .context("subscribing to display notifications")?;
    let notifications = p
        .notifications()
        .await
        .context("listening for display notifications")?;
    let mtu = match p.mtu() as usize {
        m if m >= 23 => m,
        _ => FALLBACK_MTU,
    };
    Ok((characteristic, notifications, mtu))
}

/// Log the discovered GATT table (at debug level, `-vv`).
fn dump_gatt(p: &Peripheral) {
    for c in p.characteristics() {
        tracing::debug!(
            "GATT {} / {} {:?} descriptors: {:?}",
            c.service_uuid,
            c.uuid,
            c.properties,
            c.descriptors
                .iter()
                .map(|d| d.uuid.to_string())
                .collect::<Vec<_>>()
        );
    }
}

/// Discover services until the setup characteristic appears. Displays with the
/// newer Bluetooth stack hide the setup service until the link is encrypted, so
/// read the other characteristics (protected ones make macOS pair) and look again.
async fn wait_for_setup_service(p: &Peripheral) -> Result<Characteristic> {
    let deadline = tokio::time::Instant::now() + PAIR_WAIT;
    let mut nudged = false;
    let mut told = false;
    loop {
        let _ = p.discover_services().await;
        if let Some(c) = setup_characteristic(p) {
            return Ok(c);
        }
        if !nudged {
            nudged = true;
            // The pairing characteristic first, then anything else readable
            let mut readable: Vec<_> = p
                .characteristics()
                .into_iter()
                .filter(|c| c.properties.contains(CharPropFlags::READ))
                .collect();
            readable.sort_by_key(|c| c.uuid != proto::PAIRING_UUID);
            for c in readable {
                let _ = tokio::time::timeout(Duration::from_secs(5), p.read(&c)).await;
            }
            continue;
        }
        if !told {
            told = true;
            crate::say!(
                "⏳ Waiting for Bluetooth pairing (accept or answer any macOS Bluetooth dialog)..."
            );
        }
        let connected = p.is_connected().await.unwrap_or(false);
        if !connected || tokio::time::Instant::now() >= deadline {
            let seen: Vec<String> = p.services().iter().map(|s| s.uuid.to_string()).collect();
            bail!(
                "the display's setup characteristic was not found ({}; services seen: {}). If \
                 this Mac paired with the display before it was reset, forget it in System \
                 Settings → Bluetooth and try again",
                if connected {
                    "still connected"
                } else {
                    "the display disconnected"
                },
                if seen.is_empty() {
                    "none".to_string()
                } else {
                    seen.join(", ")
                }
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

impl Link for CoreBluetoothLink {
    fn mtu(&self) -> usize {
        self.mtu
    }

    async fn write(&mut self, frame: &[u8]) -> Result<()> {
        // CoreBluetooth refuses a write type the characteristic doesn't list
        // (on older firmware it lists only write-without-response)
        let kind = if self
            .characteristic
            .properties
            .contains(CharPropFlags::WRITE)
        {
            WriteType::WithResponse
        } else {
            WriteType::WithoutResponse
        };
        self.peripheral
            .write(&self.characteristic, frame, kind)
            .await
            .context("writing to the display over Bluetooth")
    }

    async fn recv(&mut self) -> Result<Vec<u8>> {
        loop {
            let n = self
                .notifications
                .next()
                .await
                .context("Bluetooth notifications stopped (display disconnected?)")?;
            if n.uuid == proto::COMMAND_UUID {
                return Ok(n.value);
            }
        }
    }
}
