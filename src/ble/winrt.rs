//! WinRT transport (Windows 10/11, `Windows.Devices.Bluetooth`) for the BLE setup
//! protocol. The same steps as [`super::bluez`], with Windows' own APIs:
//!
//! - scanning: an active advertisement watcher (names, signal, manufacturer data)
//! - pairing: `DeviceInformationCustomPairing`, which lets this program answer the
//!   pairing itself (the display's passkey, "Just Works", or a code to compare)
//!   instead of Windows' pairing dialog
//! - the link: a GATT session kept connected, the setup characteristic written with
//!   responses, its notifications read through a channel
//!
//! In BLE the computer always sends the pairing request; a display that "starts
//! pairing" only asks for one (an SMP Security Request). So pairing right after
//! connecting, as here, is the exchange the display would have asked for, whichever
//! Bluetooth stack it has (BlueZ has to wait for the request on older displays).

use std::{
    collections::HashMap,
    future::IntoFuture as _,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use tokio::sync::mpsc;
use windows::{
    core::{IInspectable, Ref, GUID, HSTRING},
    Devices::{
        Bluetooth::{
            Advertisement::{
                BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
                BluetoothLEScanningMode,
            },
            BluetoothAdapter, BluetoothAddressType, BluetoothCacheMode, BluetoothConnectionStatus,
            BluetoothLEDevice,
            GenericAttributeProfile::{
                GattCharacteristic, GattCharacteristicProperties,
                GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus,
                GattDescriptor, GattDescriptorUuids, GattDeviceService, GattOpenStatus,
                GattSession, GattSharingMode, GattWriteOption,
            },
        },
        Enumeration::{
            DeviceInformationCustomPairing, DevicePairingKinds, DevicePairingProtectionLevel,
            DevicePairingRequestedEventArgs, DevicePairingResultStatus,
        },
        Radios::RadioState,
    },
    Foundation::TypedEventHandler,
    Storage::Streams::{DataReader, DataWriter, IBuffer},
};

pub use super::Found;
use super::{
    looks_like_emdx,
    proto::{self, Advert},
    session::Link,
};

/// How long to look for a display's advert right before connecting (the app: 10 s)
const ADVERT_SCAN: Duration = Duration::from_secs(10);
/// How long pairing may take (the passkey is answered at once, without a person)
const PAIR_WAIT: Duration = Duration::from_secs(30);
/// How long to try to open the setup service once paired
const SERVICE_WAIT: Duration = Duration::from_secs(20);
/// Left to Windows to finish removing a pairing before connecting again
const UNPAIR_SETTLE: Duration = Duration::from_secs(2);

/// `AA:BB:CC:DD:EE:FF` → the 48-bit address WinRT takes
fn parse_address(address: &str) -> Result<u64> {
    let parts: Vec<&str> = address.split([':', '-']).collect();
    if parts.len() != 6 {
        bail!("invalid Bluetooth address {address:?}");
    }
    parts.iter().try_fold(0u64, |acc, p| {
        let byte = u8::from_str_radix(p, 16)
            .map_err(|_| anyhow!("invalid Bluetooth address {address:?}"))?;
        Ok((acc << 8) | u64::from(byte))
    })
}

/// The 48-bit address → `AA:BB:CC:DD:EE:FF`, as BlueZ writes it
fn format_address(address: u64) -> String {
    (0..6)
        .rev()
        .map(|i| format!("{:02X}", (address >> (i * 8)) & 0xFF))
        .collect::<Vec<_>>()
        .join(":")
}

fn guid(uuid: uuid::Uuid) -> GUID {
    GUID::from_u128(uuid.as_u128())
}

fn bytes_of(buffer: &IBuffer) -> windows::core::Result<Vec<u8>> {
    let reader = DataReader::FromBuffer(buffer)?;
    let mut bytes = vec![0u8; buffer.Length()? as usize];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

fn buffer_of(bytes: &[u8]) -> windows::core::Result<IBuffer> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(bytes)?;
    writer.DetachBuffer()
}

/// A Bluetooth LE adapter, switched on (Windows doesn't let a program turn it on)
async fn check_adapter() -> Result<()> {
    let adapter = BluetoothAdapter::GetDefaultAsync()?
        .await
        .map_err(|_| anyhow!("no Bluetooth adapter found (is one plugged in and enabled?)"))?;
    if !adapter.IsLowEnergySupported()? {
        bail!("this computer's Bluetooth adapter doesn't support Bluetooth LE");
    }
    let radio = adapter.GetRadioAsync()?.await?;
    if radio.State()? != RadioState::On {
        bail!("Bluetooth is turned off: turn it on in Settings → Bluetooth & devices");
    }
    Ok(())
}

/// What the scan has seen, by address
type Seen = Arc<Mutex<HashMap<u64, Found>>>;

fn record(
    seen: &Seen,
    args: &BluetoothLEAdvertisementReceivedEventArgs,
) -> windows::core::Result<()> {
    let address = args.BluetoothAddress()?;
    let rssi = args.RawSignalStrengthInDBm()?;
    let ad = args.Advertisement()?;
    let name = ad
        .LocalName()
        .ok()
        .map(|n| n.to_string_lossy())
        .filter(|n| !n.is_empty());
    let mut advert = None;
    let data = ad.ManufacturerData()?;
    for i in 0..data.Size()? {
        let m = data.GetAt(i)?;
        if m.CompanyId()? == proto::SAMSUNG_COMPANY_ID {
            advert = advert.or(proto::parse_advert(&bytes_of(&m.Data()?)?));
        }
    }
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    // The name often comes in the scan response, the manufacturer data in the
    // advert itself: keep what each brings
    let entry = seen.entry(address).or_insert_with(|| Found {
        address: format_address(address),
        name: None,
        rssi: None,
        advert: None,
    });
    if name.is_some() {
        entry.name = name;
    }
    if advert.is_some() {
        entry.advert = advert;
    }
    entry.rssi = Some(rssi);
    Ok(())
}

/// An active scan (asking for scan responses, where names are), filling `seen`
/// until the watcher is stopped
fn watch(seen: Seen) -> Result<BluetoothLEAdvertisementWatcher> {
    let watcher = BluetoothLEAdvertisementWatcher::new()?;
    watcher.SetScanningMode(BluetoothLEScanningMode::Active)?;
    watcher.Received(&TypedEventHandler::new(
        move |_, args: Ref<BluetoothLEAdvertisementReceivedEventArgs>| {
            if let Some(args) = args.as_ref() {
                if let Err(e) = record(&seen, args) {
                    tracing::debug!("unreadable Bluetooth advert: {e}");
                }
            }
            Ok(())
        },
    ))?;
    watcher.Start().context("starting a Bluetooth scan")?;
    Ok(watcher)
}

/// Scan for EMDX displays. Displays in setup mode are identified by their
/// advertisement; already-set-up ones only by name (they send a generic beacon).
pub async fn scan(duration: Duration) -> Result<Vec<Found>> {
    check_adapter().await?;
    let seen: Seen = Arc::default();
    let watcher = watch(seen.clone())?;
    tokio::time::sleep(duration).await;
    let _ = watcher.Stop();
    let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    let mut found: Vec<Found> = seen
        .values()
        .filter(|f| f.advert.is_some() || looks_like_emdx(f.name.as_deref()))
        .cloned()
        .collect();
    found.sort_by_key(|f| std::cmp::Reverse(f.rssi.unwrap_or(i16::MIN)));
    Ok(found)
}

/// The setup advert of `address`, from a scan of at most `wait` (`None` when the
/// display wasn't heard)
async fn advert_of(address: u64, wait: Duration) -> Option<Advert> {
    let seen: Seen = Arc::default();
    let watcher = watch(seen.clone()).ok()?;
    let deadline = tokio::time::Instant::now() + wait;
    let mut advert = None;
    while tokio::time::Instant::now() < deadline {
        advert = seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&address)
            .and_then(|f| f.advert);
        if advert.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let _ = watcher.Stop();
    advert
}

fn is_paired(device: &BluetoothLEDevice) -> bool {
    device
        .DeviceInformation()
        .and_then(|i| i.Pairing())
        .and_then(|p| p.IsPaired())
        .unwrap_or(false)
}

/// Forget this computer's bond with the display (the app removes it too)
async fn unpair(device: &BluetoothLEDevice) {
    if let Ok(op) = device
        .DeviceInformation()
        .and_then(|i| i.Pairing())
        .and_then(|p| p.UnpairAsync())
    {
        match tokio::time::timeout(Duration::from_secs(10), op.into_future()).await {
            Ok(r) => tracing::debug!("removing the pairing: {:?}", r.and_then(|r| r.Status())),
            Err(_) => tracing::debug!("removing the pairing didn't finish"),
        }
    }
}

/// Pair, answering the display's request in this program: with `passkey` (the
/// code on its screen) when asked for one, else accepting.
async fn pair(device: &BluetoothLEDevice, passkey: Option<u32>) -> Result<()> {
    let custom: DeviceInformationCustomPairing = device.DeviceInformation()?.Pairing()?.Custom()?;
    let token = custom.PairingRequested(&TypedEventHandler::new(
        move |_, args: Ref<DevicePairingRequestedEventArgs>| {
            let Some(args) = args.as_ref() else {
                return Ok(());
            };
            let kind = args.PairingKind()?;
            if kind == DevicePairingKinds::ProvidePin {
                // Not accepting refuses the pairing
                if let Some(p) = passkey {
                    args.AcceptWithPin(&HSTRING::from(format!("{p:06}")))?;
                }
            } else if kind == DevicePairingKinds::ConfirmPinMatch
                || kind == DevicePairingKinds::DisplayPin
            {
                // Show the code so it can be checked on the display
                crate::say!(
                    "🔑 Bluetooth pairing code {} (should match the display)",
                    args.Pin()?
                );
                args.Accept()?;
            } else {
                args.Accept()?;
            }
            Ok(())
        },
    ))?;
    let kinds = DevicePairingKinds::ConfirmOnly
        | DevicePairingKinds::ProvidePin
        | DevicePairingKinds::ConfirmPinMatch
        | DevicePairingKinds::DisplayPin;
    let result = async {
        let op =
            custom.PairWithProtectionLevelAsync(kinds, DevicePairingProtectionLevel::Encryption)?;
        tokio::time::timeout(PAIR_WAIT, op.into_future())
            .await
            .map_err(|_| {
                anyhow!(
                    "Bluetooth pairing didn't finish within {} s",
                    PAIR_WAIT.as_secs()
                )
            })?
            .map_err(anyhow::Error::from)
    }
    .await;
    let _ = custom.RemovePairingRequested(token);
    let status = result?.Status()?;
    match status {
        DevicePairingResultStatus::Paired | DevicePairingResultStatus::AlreadyPaired => Ok(()),
        DevicePairingResultStatus::AuthenticationFailure
        | DevicePairingResultStatus::RejectedByHandler
        | DevicePairingResultStatus::PairingCanceled => bail!(
            "the display refused Bluetooth pairing (is the PIN the one on its screen? After \
             repeated failed attempts it may refuse this computer until a factory reset)"
        ),
        DevicePairingResultStatus::AuthenticationTimeout
        | DevicePairingResultStatus::ConnectionRejected => {
            bail!(
                "Bluetooth pairing failed ({status:?}): is the display in setup mode and in range?"
            )
        }
        DevicePairingResultStatus::AccessDenied => {
            bail!("Windows refused the pairing (access denied): try again from a desktop session")
        }
        _ => bail!("Bluetooth pairing failed ({status:?})"),
    }
}

fn status_text(status: GattCommunicationStatus) -> &'static str {
    match status {
        GattCommunicationStatus::Unreachable => "unreachable: the display disconnected?",
        GattCommunicationStatus::ProtocolError => "refused by the display",
        GattCommunicationStatus::AccessDenied => "access denied",
        _ => "failed",
    }
}

/// The setup service, opened: its characteristic, and its values being received
type SetupService = (GattDeviceService, GattCharacteristic, win32::ValueEvents);

/// Open the setup service and receive its values into `values`. Right after pairing,
/// Windows is still (re)creating the device's services: one may be missing, vanish
/// once found ("element not found") or be in use, so each try starts over from a
/// service just looked up, with the previous one closed.
async fn open_setup_service(
    device: &BluetoothLEDevice,
    values: &win32::Values,
) -> Result<SetupService> {
    let deadline = tokio::time::Instant::now() + SERVICE_WAIT;
    loop {
        let problem = match try_setup_service(device, values).await {
            Ok(opened) => return Ok(opened),
            Err(e) => e,
        };
        tracing::debug!("opening the setup service: {problem:#}");
        let connected = device.ConnectionStatus()? == BluetoothConnectionStatus::Connected;
        if !connected || tokio::time::Instant::now() >= deadline {
            return Err(problem.context(if connected {
                "opening the display's setup service (still connected)"
            } else {
                "opening the display's setup service (the display disconnected)"
            }));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// One try of [`open_setup_service`], asking the display itself for its services (not
/// Windows' cache, which may hold those seen before pairing)
async fn try_setup_service(
    device: &BluetoothLEDevice,
    values: &win32::Values,
) -> Result<SetupService> {
    let services = device
        .GetGattServicesForUuidWithCacheModeAsync(
            guid(proto::SERVICE_UUID),
            BluetoothCacheMode::Uncached,
        )?
        .await
        .context("reading its services")?;
    if services.Status()? != GattCommunicationStatus::Success {
        bail!("reading its services {}", status_text(services.Status()?));
    }
    let services = services.Services()?;
    let mut problem = anyhow!("the setup service is missing");
    for i in 0..services.Size()? {
        let service = services.GetAt(i)?;
        match use_service(&service, values).await {
            Ok((characteristic, events)) => return Ok((service, characteristic, events)),
            Err(e) => {
                // Left open, it could be what keeps the next try from opening it
                let _ = service.Close();
                problem = e;
            }
        }
    }
    Err(problem)
}

async fn use_service(
    service: &GattDeviceService,
    values: &win32::Values,
) -> Result<(GattCharacteristic, win32::ValueEvents)> {
    // Shared, before anything opens it otherwise: the Win32 GATT API opens it too,
    // for the values ([`win32::ValueEvents`])
    let opened = service
        .OpenAsync(GattSharingMode::SharedReadAndWrite)?
        .await
        .context("opening it shared")?;
    if opened != GattOpenStatus::Success && opened != GattOpenStatus::AlreadyOpened {
        bail!("Windows didn't open it shared ({})", open_status_text(opened));
    }
    let chars = service
        .GetCharacteristicsForUuidWithCacheModeAsync(
            guid(proto::COMMAND_UUID),
            BluetoothCacheMode::Uncached,
        )?
        .await
        .context("reading its characteristics")?;
    if chars.Status()? != GattCommunicationStatus::Success {
        bail!("reading its characteristics {}", status_text(chars.Status()?));
    }
    let chars = chars.Characteristics()?;
    if chars.Size()? == 0 {
        bail!("the setup characteristic is missing");
    }
    let characteristic = chars.GetAt(0)?;
    let events =
        win32::ValueEvents::register(service, characteristic.AttributeHandle()?, values.clone())
            .await
            .context("subscribing to display notifications")?;
    Ok((characteristic, events))
}

fn open_status_text(status: GattOpenStatus) -> &'static str {
    match status {
        GattOpenStatus::NotFound => "not found",
        GattOpenStatus::SharingViolation => "in use by another program",
        GattOpenStatus::AccessDenied => "access denied",
        _ => "unspecified error",
    }
}

/// The CCCD of a characteristic, read from the display (not Windows' cache)
async fn cccd_of(ch: &GattCharacteristic) -> Option<GattDescriptor> {
    let uuid = GattDescriptorUuids::ClientCharacteristicConfiguration().ok()?;
    let found = ch
        .GetDescriptorsForUuidWithCacheModeAsync(uuid, BluetoothCacheMode::Uncached)
        .ok()?
        .await
        .ok()?;
    if found.Status().ok()? != GattCommunicationStatus::Success {
        return None;
    }
    found.Descriptors().ok()?.GetAt(0).ok()
}

/// The link [`super::platform`] connects with
pub type DisplayLink = WinrtLink;

/// Connected GATT link to a display's setup characteristic.
pub struct WinrtLink {
    device: BluetoothLEDevice,
    session: GattSession,
    service: GattDeviceService,
    characteristic: GattCharacteristic,
    notifications: mpsc::UnboundedReceiver<Vec<u8>>,
    /// Where the values come from (see [`win32`])
    events: Option<win32::ValueEvents>,
    status_token: Option<i64>,
}

impl WinrtLink {
    /// Connect, pair if needed, and subscribe to the command characteristic.
    /// `passkey` answers the display's pairing request (the PIN on its screen).
    ///
    /// Failing after the display accepted the pairing, it starts over once, from a new
    /// connection. A refused pairing is never tried again: the display counts them.
    pub async fn connect(
        address: &str,
        passkey: Option<u32>,
        timeout: Duration,
    ) -> Result<WinrtLink> {
        let addr = parse_address(address)?;
        check_adapter().await?;
        let device = Self::pair_anew(addr, address, passkey, timeout).await?;
        let first = match Self::open(device).await {
            Ok(link) => return Ok(link),
            Err(e) => e,
        };
        tracing::debug!("first Bluetooth connection: {first:#}");
        crate::say!("🔄 Windows couldn't use the Bluetooth connection, connecting again...");
        tokio::time::sleep(UNPAIR_SETTLE).await;
        let device = Self::pair_anew(addr, address, passkey, timeout)
            .await
            .with_context(|| format!("trying again after a first failure ({first:#})"))?;
        Self::open(device).await
    }

    /// Find the display and pair with it, without any earlier bond. A failure leaves
    /// no connection or pairing behind.
    async fn pair_anew(
        addr: u64,
        address: &str,
        passkey: Option<u32>,
        timeout: Duration,
    ) -> Result<BluetoothLEDevice> {
        // Like the app, look for the display right before connecting
        match advert_of(addr, ADVERT_SCAN).await {
            Some(a) => tracing::debug!("setup advert of {address}: {a:?}"),
            None => tracing::debug!(
                "no setup advert from {address} in {} s",
                ADVERT_SCAN.as_secs()
            ),
        }
        let mut device = Self::find(addr, address, timeout).await?;
        // A bond from an earlier attempt: the display has forgotten it (it pairs anew
        // every time), and stale keys would make the encryption fail
        if is_paired(&device) {
            unpair(&device).await;
            // Its services go with the bond: start from a new device
            let _ = device.Close();
            tokio::time::sleep(UNPAIR_SETTLE).await;
            device = Self::find(addr, address, timeout).await?;
        }
        crate::say!("🤝 Pairing with the display...");
        if let Err(e) = pair(&device, passkey).await {
            unpair(&device).await;
            let _ = device.Close();
            return Err(e.context(format!("pairing with {address}")));
        }
        crate::say!("🤝 Paired");
        Ok(device)
    }

    async fn find(addr: u64, address: &str, timeout: Duration) -> Result<BluetoothLEDevice> {
        tokio::time::timeout(timeout, async {
            BluetoothLEDevice::FromBluetoothAddressWithBluetoothAddressTypeAsync(
                addr,
                BluetoothAddressType::Public,
            )?
            .await
        })
        .await
        .map_err(|_| anyhow!("timed out; is the display in setup (pairing) mode and in range?"))
        .and_then(|r| {
            r.map_err(|_| {
                anyhow!("the display wasn't found; is it in setup (pairing) mode and in range?")
            })
        })
        .with_context(|| format!("connecting to {address} over Bluetooth LE"))
    }

    /// The link over a device just paired. A failure leaves no connection or pairing
    /// behind.
    async fn open(device: BluetoothLEDevice) -> Result<WinrtLink> {
        let (tx, rx) = mpsc::unbounded_channel();
        let tx: win32::Values = Arc::new(Mutex::new(Some(tx)));
        let ready = async {
            let session = GattSession::FromDeviceIdAsync(&device.BluetoothDeviceId()?)?.await?;
            let opened = async {
                session.SetMaintainConnection(true)?;
                open_setup_service(&device, &tx).await
            }
            .await;
            match opened {
                Ok(opened) => Ok((session, opened)),
                Err(e) => {
                    let _ = session.Close();
                    Err(e)
                }
            }
        }
        .await;
        let (session, (service, characteristic, events)) = match ready {
            Ok(parts) => parts,
            Err(e) => {
                unpair(&device).await;
                let _ = device.Close();
                return Err(e);
            }
        };
        let mut link = WinrtLink {
            device,
            session,
            service,
            characteristic,
            notifications: rx,
            events: Some(events),
            status_token: None,
        };
        if let Err(e) = link.watch_disconnection(tx) {
            link.close().await;
            return Err(e);
        }
        link.enable_notifications().await;
        // Let the display settle after pairing, like the BlueZ transport
        tokio::time::sleep(Duration::from_secs(1)).await;
        Ok(link)
    }

    /// End the channel of the values when the display disconnects.
    ///
    /// The values themselves are read through the Win32 GATT API, not WinRT's
    /// `ValueChanged`: this display's setup characteristic indicates without a CCCD
    /// (nothing to switch on, as BlueZ and Android see it), and WinRT then drops every
    /// value, while the Win32 event gets them (both seen on an EM32DX).
    fn watch_disconnection(&mut self, values: win32::Values) -> Result<()> {
        self.status_token = Some(self.device.ConnectionStatusChanged(&TypedEventHandler::new(
            move |device: Ref<BluetoothLEDevice>, _: Ref<IInspectable>| {
                if let Some(device) = device.as_ref() {
                    if device.ConnectionStatus()? == BluetoothConnectionStatus::Disconnected {
                        values.lock().unwrap_or_else(|e| e.into_inner()).take();
                    }
                }
                Ok(())
            },
        ))?);
        Ok(())
    }

    /// Switch indications (or notifications) on through the characteristic's CCCD,
    /// when it has one. The setup characteristic of an EM32DX has none and indicates
    /// anyway (BlueZ and Android then write nothing either). Never fatal: if no
    /// values come, the first request times out and says so.
    async fn enable_notifications(&self) {
        let ch = &self.characteristic;
        let props = ch.CharacteristicProperties().unwrap_or_default();
        let (wanted, bits) = if props.contains(GattCharacteristicProperties::Indicate)
            || !props.contains(GattCharacteristicProperties::Notify)
        {
            (
                GattClientCharacteristicConfigurationDescriptorValue::Indicate,
                0x0002u16,
            )
        } else {
            (
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
                0x0001u16,
            )
        };
        let Some(cccd) = cccd_of(ch).await else {
            tracing::debug!(
                "setup characteristic (handle {:?}, properties {:#06x}): no CCCD, it indicates \
                 without one",
                ch.AttributeHandle().ok(),
                props.0
            );
            return;
        };
        // Windows' way first, else the descriptor itself
        let windows_way = match ch.WriteClientCharacteristicConfigurationDescriptorAsync(wanted) {
            Ok(op) => op.await.map_err(|e| e.message()).and_then(|status| {
                (status == GattCommunicationStatus::Success)
                    .then_some(())
                    .ok_or_else(|| status_text(status).to_string())
            }),
            Err(e) => Err(e.message()),
        };
        let direct = match &windows_way {
            Ok(()) => Ok(()),
            Err(_) => match buffer_of(&bits.to_le_bytes())
                .and_then(|b| cccd.WriteValueWithResultAsync(&b))
            {
                Ok(op) => match op.await {
                    Ok(r) if r.Status().ok() == Some(GattCommunicationStatus::Success) => Ok(()),
                    Ok(r) => Err(format!("{:?}", r.Status())),
                    Err(e) => Err(e.message()),
                },
                Err(e) => Err(e.message()),
            },
        };
        match (windows_way, direct) {
            (Ok(()), _) | (_, Ok(())) => tracing::debug!("{wanted:?} switched on"),
            (Err(a), Err(b)) => tracing::debug!(
                "switching {wanted:?} on failed ({a}; directly: {b}); going on, the display may \
                 send them anyway"
            ),
        }
    }

    /// Disconnect and forget the bond (the app removes it too).
    pub async fn close(mut self) {
        // First: Windows can't fully remove a device whose service is still open, and
        // the next connection would find what is left of it
        self.release();
        unpair(&self.device).await;
        // Drop closes the device
    }

    /// Close everything opened on the device (again is harmless)
    fn release(&mut self) {
        // Before the service closes
        drop(self.events.take());
        if let Some(t) = self.status_token.take() {
            let _ = self.device.RemoveConnectionStatusChanged(t);
        }
        let _ = self.service.Close();
        let _ = self.session.SetMaintainConnection(false);
        let _ = self.session.Close();
    }
}

impl Drop for WinrtLink {
    fn drop(&mut self) {
        self.release();
        let _ = self.device.Close();
    }
}

impl Link for WinrtLink {
    fn mtu(&self) -> usize {
        // The ATT MTU, as negotiated so far (it can grow after connecting)
        self.session.MaxPduSize().map(usize::from).unwrap_or(23)
    }

    async fn write(&mut self, frame: &[u8]) -> Result<()> {
        let result = self
            .characteristic
            .WriteValueWithResultAndOptionAsync(
                &buffer_of(frame)?,
                GattWriteOption::WriteWithResponse,
            )?
            .await
            .context("writing to the display over Bluetooth")?;
        let status = result.Status()?;
        if status != GattCommunicationStatus::Success {
            bail!(
                "writing to the display over Bluetooth {}",
                status_text(status)
            );
        }
        Ok(())
    }

    async fn recv(&mut self) -> Result<Vec<u8>> {
        self.notifications
            .recv()
            .await
            .context("Bluetooth notifications stopped (display disconnected?)")
    }
}

/// The values a characteristic indicates or notifies, through the Win32 GATT API
/// (`BluetoothGATTRegisterEvent`), which delivers them whether or not a CCCD was
/// written, unlike WinRT's `ValueChanged`.
mod win32 {
    use std::{
        ffi::c_void,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use anyhow::{bail, Context, Result};
    use tokio::sync::mpsc;
    use windows::Devices::Bluetooth::GenericAttributeProfile::GattDeviceService;
    use windows_sys::Win32::{
        Devices::Bluetooth::{
            BluetoothGATTGetCharacteristics, BluetoothGATTRegisterEvent,
            BluetoothGATTUnregisterEvent, CharacteristicValueChangedEvent,
            BLUETOOTH_GATT_FLAG_NONE, BLUETOOTH_GATT_VALUE_CHANGED_EVENT,
            BLUETOOTH_GATT_VALUE_CHANGED_EVENT_REGISTRATION, BTH_LE_GATT_CHARACTERISTIC,
        },
        Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
    };

    /// Where the values go; `None` once the display has disconnected
    pub(super) type Values = Arc<Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>>;

    /// How long to try to open one service found (then the caller looks it up anew)
    const OPEN_WAIT: Duration = Duration::from_secs(3);

    /// A registration, undone when dropped
    pub(super) struct ValueEvents {
        /// The service's device interface (a HANDLE, kept as a number to be `Send`)
        file: isize,
        event: isize,
    }

    impl ValueEvents {
        /// Send every value of the characteristic declared at `handle` (WinRT's
        /// `AttributeHandle`) in `service` to `values`
        pub(super) async fn register(
            service: &GattDeviceService,
            handle: u16,
            values: Values,
        ) -> Result<ValueEvents> {
            let path: Vec<u16> = service
                .DeviceId()
                .context("the setup service is gone")?
                .to_string()
                .encode_utf16()
                .chain([0])
                .collect();
            // Right after pairing, Windows is still adding the service's interface
            let deadline = tokio::time::Instant::now() + OPEN_WAIT;
            let file = loop {
                // SAFETY: a NUL-terminated path; the handle is closed in Drop
                let file = unsafe {
                    CreateFileW(
                        path.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        std::ptr::null(),
                        OPEN_EXISTING,
                        0,
                        std::ptr::null_mut(),
                    )
                };
                if file != INVALID_HANDLE_VALUE {
                    break file;
                }
                let e = std::io::Error::last_os_error();
                if tokio::time::Instant::now() >= deadline {
                    bail!("Windows didn't open the display's setup service ({e})");
                }
                tracing::debug!("opening the setup service for its values: {e}");
                tokio::time::sleep(Duration::from_millis(250)).await;
            };
            // From here on, Drop closes what was opened
            let mut events = ValueEvents {
                file: file as isize,
                event: 0,
            };
            let mut chars = [BTH_LE_GATT_CHARACTERISTIC::default(); 16];
            let mut count = 0u16;
            // SAFETY: fills at most `chars.len()` entries, their number in `count`
            let hr = unsafe {
                BluetoothGATTGetCharacteristics(
                    file,
                    std::ptr::null(),
                    chars.len() as u16,
                    chars.as_mut_ptr(),
                    &mut count,
                    BLUETOOTH_GATT_FLAG_NONE,
                )
            };
            if hr < 0 {
                bail!("reading the setup service's characteristics (HRESULT {hr:#010x})");
            }
            let found = chars[..usize::from(count).min(chars.len())]
                .iter()
                .find(|c| c.AttributeHandle == handle)
                .copied();
            let Some(characteristic) = found else {
                bail!("the setup characteristic (handle {handle}) isn't in the setup service");
            };
            tracing::debug!(
                "setup characteristic: declaration {}, value {}, indicates {}, notifies {}",
                characteristic.AttributeHandle,
                characteristic.CharacteristicValueHandle,
                characteristic.IsIndicatable,
                characteristic.IsNotifiable
            );
            let registration = BLUETOOTH_GATT_VALUE_CHANGED_EVENT_REGISTRATION {
                NumCharacteristics: 1,
                Characteristics: [characteristic],
            };
            // Deliberately never freed: a callback may still be running when the
            // registration ends, and it is a few bytes per setup
            let context = Box::into_raw(Box::new(values));
            // SAFETY: the registration is read during the call; `context` stays valid
            // for the life of the process
            let hr = unsafe {
                BluetoothGATTRegisterEvent(
                    file,
                    CharacteristicValueChangedEvent,
                    (&registration as *const BLUETOOTH_GATT_VALUE_CHANGED_EVENT_REGISTRATION)
                        .cast(),
                    Some(on_value),
                    context as *const c_void,
                    &mut events.event,
                    BLUETOOTH_GATT_FLAG_NONE,
                )
            };
            if hr < 0 {
                bail!("registering for the display's notifications (HRESULT {hr:#010x})");
            }
            Ok(events)
        }
    }

    /// A value from the display (called on a Windows thread)
    unsafe extern "system" fn on_value(_kind: i32, event: *const c_void, context: *const c_void) {
        if event.is_null() || context.is_null() {
            return;
        }
        // SAFETY: for CharacteristicValueChangedEvent, `event` points to a
        // BLUETOOTH_GATT_VALUE_CHANGED_EVENT whose value holds `DataSize` bytes from
        // `Data` (a variable-length array), valid during the call; `context` is the
        // `Values` boxed in `register`, never freed
        let (bytes, values) = unsafe {
            let event = &*(event as *const BLUETOOTH_GATT_VALUE_CHANGED_EVENT);
            let value = event.CharacteristicValue;
            if value.is_null() {
                return;
            }
            let len = (*value).DataSize as usize;
            let data = std::ptr::addr_of!((*value).Data).cast::<u8>();
            (
                std::slice::from_raw_parts(data, len).to_vec(),
                &*(context as *const Values),
            )
        };
        if let Some(tx) = &*values.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = tx.send(bytes);
        }
    }

    impl Drop for ValueEvents {
        fn drop(&mut self) {
            // SAFETY: undoes the registration and closes the handle made in `register`
            unsafe {
                if self.event != 0 {
                    BluetoothGATTUnregisterEvent(self.event, BLUETOOTH_GATT_FLAG_NONE);
                }
                CloseHandle(self.file as *mut c_void);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_round_trip() {
        let a = parse_address("B0:F2:F6:55:0D:0B").unwrap();
        assert_eq!(a, 0xB0F2_F655_0D0B);
        assert_eq!(format_address(a), "B0:F2:F6:55:0D:0B");
        assert_eq!(format_address(0x0102), "00:00:00:00:01:02");
        assert!(parse_address("B0:F2:F6:55:0D").is_err());
        assert!(parse_address("B0:F2:F6:55:0D:ZZ").is_err());
    }

    #[test]
    fn uuids_become_the_same_guids() {
        assert_eq!(
            format!("{:?}", guid(proto::SERVICE_UUID)).to_lowercase(),
            proto::SERVICE_UUID.to_string()
        );
    }
}
