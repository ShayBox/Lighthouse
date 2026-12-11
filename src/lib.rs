pub mod ffi;

use std::{fmt, str::FromStr, sync::LazyLock, time::Duration};

use btleplug::{
    api::{CharPropFlags, Central, Manager as _, Peripheral, ScanFilter, WriteType},
    platform::{Adapter, PeripheralId},
};
use thiserror::Error;
use tokio::time;
use uuid::Uuid;

/// Parsed UUID for V1 base station characteristic
pub static V1_UUID: LazyLock<Uuid> = LazyLock::new(|| {
    Uuid::parse_str("0000cb01-0000-1000-8000-00805f9b34fb").expect("V1 UUID is a valid literal")
});

/// Parsed UUID for V2 base station power state characteristic
pub static V2_POWER_STATE_UUID: LazyLock<Uuid> = LazyLock::new(|| {
    Uuid::parse_str("00001525-1212-efde-1523-785feabcd124")
        .expect("V2 power state UUID is a valid literal")
});

/// Parsed UUID for V2 base station mode (channel) characteristic
pub static V2_MODE_UUID: LazyLock<Uuid> = LazyLock::new(|| {
    Uuid::parse_str("00001524-1212-efde-1523-785feabcd124")
        .expect("V2 mode UUID is a valid literal")
});

/// Base station version detection
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseStationVersion {
    Unknown = 0,
    V1      = 1,
    V2      = 2,
}

impl BaseStationVersion {
    /// Detect the base station version from the device name.
    /// - V2 devices start with "LHB-"
    /// - V1 devices start with "HTC BS"
    /// - Returns `Unknown` if the name doesn't match any known version
    #[must_use]
    pub fn detect(name: &str) -> Self {
        if name.starts_with("LHB-") {
            Self::V2
        } else if name.starts_with("HTC BS") {
            Self::V1
        } else {
            Self::Unknown
        }
    }

    /// Check if a peripheral matches the requested BSID inputs for this version.
    ///
    /// For V1, returns the matched BSID (needed for command generation).
    /// For V2, returns `Some(())` as an empty string marker if the peripheral matches,
    /// or `None` if it does not match.
    #[must_use]
    pub fn matches_bsid(
        &self,
        name: &str,
        peripheral_id: &str,
        bsids: &[String],
    ) -> Option<String> {
        match self {
            Self::V1 => matches_v1_bsid(name, bsids).map(String::from),
            Self::V2 => {
                if matches_v2_bsid(peripheral_id, Some(bsids)) {
                    Some(String::new())
                } else {
                    None
                }
            }
            Self::Unknown => None,
        }
    }

    /// Generates the command bytes and target characteristic UUID for this base station version.
    ///
    /// # Arguments
    /// * `action` - The action to perform
    /// * `bsid` - An 8-character hex BSID (required for V1, ignored for V2)
    ///
    /// # Errors
    /// Returns `Error::InvalidState` if STANDBY is used with V1.
    /// Returns `Error::Std` if the V1 BSID contains invalid hex characters.
    /// Returns `Error::InvalidChannel` if an out-of-range channel is used with V2.
    pub fn command(&self, action: &Action, bsid: Option<&str>) -> Result<(Vec<u8>, Uuid), Error> {
        match self {
            Self::V1 => {
                let Action::State(state) = action else {
                    return Err(Error::Message(
                        "V1 base stations do not support channel management".into(),
                    ));
                };
                let Some(bsid) = bsid else {
                    return Err(Error::Message("V1 requires a BSID".into()));
                };
                v1_command(state, bsid).map(|cmd| (cmd, *V1_UUID))
            }
            Self::V2 => match action {
                Action::State(state) => v2_command(state).map(|cmd| (cmd, *V2_POWER_STATE_UUID)),
                Action::Channel(channel) => {
                    v2_channel_command(*channel).map(|cmd| (cmd, *V2_MODE_UUID))
                }
            },
            Self::Unknown => Err(Error::Message("Unknown base station version".into())),
        }
    }
}

/// A write action to perform on a base station.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Set the power state (V1 and V2)
    State(State),
    /// Set the channel frequency 1-16 (V2 only)
    Channel(u8),
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(state) => write!(f, "{state}"),
            Self::Channel(channel) => write!(f, "CHANNEL {channel}"),
        }
    }
}

/// Power state for base stations
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Off,
    On,
    Standby,
}

impl State {
    /// Parse a state from a string (case-insensitive).
    /// Returns `None` if the string doesn't match a known state.
    #[must_use]
    pub fn try_from_str(s: &str) -> Option<Self> {
        match s.to_uppercase().as_str() {
            "OFF" => Some(Self::Off),
            "ON" => Some(Self::On),
            "STANDBY" => Some(Self::Standby),
            _ => None,
        }
    }
}

impl FromStr for State {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from_str(s).ok_or_else(|| {
            Error::InvalidState(format!("Unknown state '{s}', available: [OFF|ON|STANDBY]"))
        })
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Off => f.write_str("OFF"),
            Self::On => f.write_str("ON"),
            Self::Standby => f.write_str("STANDBY"),
        }
    }
}

/// Normalizes a BSID input by lowercasing and replacing underscores with colons.
/// This allows user input in either format (e.g., `E2_5A_B0` or `e2:5a:b0`).
#[must_use]
pub fn normalize_bsid(input: &str) -> String {
    input.to_lowercase().replace('_', ":")
}

/// Normalizes a peripheral ID for comparison.
/// On Linux, peripheral IDs look like `hci0/dev_E2_5A_B0_E4_97_AD`.
/// This normalizes to lowercase with colons for consistent matching.
#[must_use]
pub fn normalize_peripheral_id(peripheral_id: &str) -> String {
    peripheral_id.to_lowercase().replace('_', ":")
}

/// Generates a V1 base station command.
///
/// # Arguments
/// * `state` - The desired power state
/// * `bsid` - An 8-character hex BSID (e.g., "aabbccdd")
///
/// # Errors
/// Returns `Error::Message` if the BSID is not 8 characters.
/// Returns `Error::Std` if the BSID contains invalid hex characters.
/// Returns `Error::InvalidState` if STANDBY is used with V1 (V1 only supports ON/OFF).
pub fn v1_command(state: &State, bsid: &str) -> Result<Vec<u8>, Error> {
    if matches!(state, State::Standby) {
        return Err(Error::InvalidState(
            "V1 base stations do not support STANDBY, use OFF or ON".into(),
        ));
    }

    match state {
        State::Off => v1_bytes(bsid, 0x02, 0x0001),
        State::On => v1_bytes(bsid, 0x00, 0x0000),
        State::Standby => unreachable!(),
    }
}

/// The 20 byte V1 power frame: `12 <mode> <timeout big-endian> <BSID little-endian> 00 * 12`.
///
/// The second byte is the mode (`0x00` wake and disable power management, `0x01` enable power
/// management, `0x02` sleep), the two after it the station's own sleep timeout in seconds.
fn v1_bytes(bsid: &str, mode: u8, timeout: u16) -> Result<Vec<u8>, Error> {
    if bsid.len() != 8 {
        return Err(Error::Message(format!(
            "V1 needs an 8 character BSID, got {bsid:?}"
        )));
    }

    let aa = u8::from_str_radix(&bsid[0..2], 16).map_err(Error::Std)?;
    let bb = u8::from_str_radix(&bsid[2..4], 16).map_err(Error::Std)?;
    let cc = u8::from_str_radix(&bsid[4..6], 16).map_err(Error::Std)?;
    let dd = u8::from_str_radix(&bsid[6..8], 16).map_err(Error::Std)?;
    let [hi, lo] = timeout.to_be_bytes();

    let mut cmd = vec![0x12, mode, hi, lo, dd, cc, bb, aa];
    cmd.resize(20, 0x00);
    Ok(cmd)
}

/// Generates the V1 command that enables power management (`0x1201`, and with it a 60 s timeout).
///
/// A 1.0 station ignores the sleep command [`v1_command`] builds while its power management is
/// off, and that is exactly the state the wake command (`0x1200`) leaves it in: turning a station
/// on over Bluetooth and later telling it to sleep needs this command in between, or the station
/// reads the sleep command, keeps running, and reports nothing wrong.
///
/// # Errors
/// Returns `Error::Message` if the BSID is not 8 characters, `Error::Std` if it is not hex.
pub fn v1_enable_power_management(bsid: &str) -> Result<Vec<u8>, Error> {
    v1_bytes(bsid, 0x01, 0x0000)
}

/// Generates a V2 base station command.
///
/// # Errors
/// Returns `Error::InvalidState` if an unsupported state is provided.
pub fn v2_command(state: &State) -> Result<Vec<u8>, Error> {
    match state {
        State::Off => Ok(vec![0x00]),
        State::On => Ok(vec![0x01]),
        State::Standby => Ok(vec![0x02]),
    }
}

/// Generates a V2 base station channel (mode) command.
///
/// # Arguments
/// * `channel` - The desired channel frequency (1-16)
///
/// # Errors
/// Returns `Error::InvalidChannel` if the channel is not in range 1-16.
pub fn v2_channel_command(channel: u8) -> Result<Vec<u8>, Error> {
    if !matches!(channel, 1..=16) {
        return Err(Error::InvalidChannel(format!("V2 channels are 1-16, got {channel}")));
    }

    Ok(vec![channel])
}

/// Checks if a peripheral matches any of the provided V1 BSIDs.
/// Returns the matching BSID if found.
///
/// V1 matching compares the last 4 characters of the device name
/// against the last 4 characters of each BSID.
#[must_use]
pub fn matches_v1_bsid<'a>(name: &str, bsids: &'a [String]) -> Option<&'a str> {
    if bsids.is_empty() {
        return None;
    }

    if !name.starts_with("HTC BS") || name.len() < 4 {
        return None;
    }

    bsids.iter().find_map(|bsid| {
        let bsid = bsid.trim();
        if bsid.len() != 8 {
            return None;
        }
        if name[(name.len() - 4)..] != bsid[(bsid.len() - 4)..] {
            return None;
        }
        Some(bsid)
    })
}

/// Checks if a peripheral ID matches any of the normalized V2 BSID inputs.
///
/// If `normalized_inputs` is `None`, all V2 devices match.
#[must_use]
pub fn matches_v2_bsid<S: AsRef<str>>(
    peripheral_id: &str,
    normalized_inputs: Option<&[S]>,
) -> bool {
    let Some(normalized_inputs) = normalized_inputs else {
        return true;
    };

    let normalized_peripheral_id = normalize_peripheral_id(peripheral_id);
    normalized_inputs
        .iter()
        .any(|input| normalized_peripheral_id.contains(&normalize_bsid(input.as_ref())))
}

/// Processes a single peripheral: detects version, matches BSID, builds command, and writes.
///
/// Returns `Ok(Some(desc))` with a description string on success, `Ok(None)` if the peripheral
/// was skipped (unknown version or no BSID match), or `Err` if the write failed.
///
/// # Arguments
/// * `adapter` - The Bluetooth adapter
/// * `peripheral` - The discovered peripheral to process
/// * `action` - The action to perform
/// * `bsids` - The raw (unnormalized) BSID inputs from the user
/// * `retries` - Number of write attempts (minimum 1)
/// * `retry_delay` - Delay between failed attempts
///
/// # Errors
/// Returns `Error` if command generation or writing fails.
pub async fn process_peripheral(
    adapter: &Adapter,
    peripheral: &DiscoveredPeripheral,
    action: &Action,
    bsids: &[String],
    retries: u32,
    retry_delay: Duration,
) -> Result<Option<String>, Error> {
    let peripheral_id_str = peripheral.id.to_string();

    let version = BaseStationVersion::detect(&peripheral.name);
    if version == BaseStationVersion::Unknown {
        return Ok(None);
    }

    // When no BSIDs provided: V2 matches all, V1 matches none
    let bsid = if bsids.is_empty() {
        match version {
            BaseStationVersion::V2 => Some(String::new()),
            BaseStationVersion::V1 | BaseStationVersion::Unknown => None,
        }
    } else {
        version.matches_bsid(&peripheral.name, &peripheral_id_str, bsids)
    };

    let Some(bsid) = bsid else {
        return Ok(None);
    };

    // V2 returns empty string (no BSID needed), V1 returns the actual BSID
    let bsid_for_cmd = if bsid.is_empty() {
        None
    } else {
        Some(bsid.as_str())
    };
    let (cmd, uuid) = version.command(action, bsid_for_cmd)?;

    // A 1.0 station only honours the sleep command while its power management is on, and the wake
    // command leaves it off: without enabling it here, "off" reads as success and the station keeps
    // running.
    if version == BaseStationVersion::V1
        && matches!(action, Action::State(State::Off))
        && let Some(bsid) = bsid_for_cmd
    {
        let enable = v1_enable_power_management(bsid)?;
        write_with_retries(
            adapter,
            peripheral,
            &enable,
            uuid,
            retries.max(1),
            retry_delay,
        )
        .await?;
    }

    write_with_retries(adapter, peripheral, &cmd, uuid, retries.max(1), retry_delay).await?;

    Ok(Some(format!(
        "{} [{}]: {action}",
        peripheral.name, peripheral_id_str
    )))
}

/// Checks if all requested targets have been found in the discovered peripherals.
#[must_use]
pub fn all_requested_targets_found(peripherals: &[DiscoveredPeripheral], bsids: &[String]) -> bool {
    if bsids.is_empty() {
        return false;
    }

    bsids.iter().all(|bsid| {
        peripherals.iter().any(|peripheral| {
            let peripheral_id_str = peripheral.id.to_string();
            let version = BaseStationVersion::detect(&peripheral.name);
            if version == BaseStationVersion::Unknown {
                return false;
            }

            version
                .matches_bsid(
                    &peripheral.name,
                    &peripheral_id_str,
                    std::slice::from_ref(bsid),
                )
                .is_some()
        })
    })
}

/// How long a discovery refresh keeps scanning for a peripheral to come back to the adapter's list.
pub const DISCOVERY_REFRESH: Duration = Duration::from_secs(6);

/// The shortest a refresh scans even when the peripheral is still listed: what has to come back is
/// not the adapter's entry (that stays) but the stack's ability to resolve the address, which only
/// fresh advertisements restore.
const DISCOVERY_MIN: Duration = Duration::from_secs(2);

/// How often a refresh asks whether the peripheral is back, before the scan is stopped.
const DISCOVERY_POLL: Duration = Duration::from_millis(250);


/// Whether a failure is about the peripheral's address rather than about the peripheral itself.
///
/// Windows resolves a Bluetooth LE device by address only while its stack still has that device
/// from a recent advertisement. A peripheral discovered minutes ago, and one that went to sleep and
/// came back, stays listed by `Adapter::peripheral` while `connect` fails with `DeviceNotFound`, and
/// a link that drops mid-connect reports `NotConnected`. Both are worth a fresh scan and another
/// attempt; a write the device refused is not.
#[must_use]
pub fn address_level_failure(error: &Error) -> bool {
    matches!(
        error,
        Error::Btle(btleplug::Error::DeviceNotFound | btleplug::Error::NotConnected)
    )
}

/// Starts a scan so the Bluetooth stack can resolve a peripheral's address again, and keeps it
/// running until the peripheral is back in the adapter's list (or [`DISCOVERY_REFRESH`] passes)
/// while its advertisements arrive.
///
/// Returns `true` when this call started the scan, so the caller stops it afterwards; `false` when
/// a scan was already running (a caller's own, which is left alone).
async fn start_discovery_refresh(adapter: &Adapter, id: &PeripheralId) -> bool {
    if adapter.start_scan(ScanFilter::default()).await.is_err() {
        return false;
    }
    let started = time::Instant::now();
    let deadline = started + DISCOVERY_REFRESH;
    while time::Instant::now() < deadline {
        if started.elapsed() >= DISCOVERY_MIN && adapter.peripheral(id).await.is_ok() {
            break;
        }
        time::sleep(DISCOVERY_POLL).await;
    }
    true
}

/// Writes data to a peripheral with retry logic.
///
/// An attempt that fails because the stack lost the peripheral (`DeviceNotFound`, `NotConnected`)
/// refreshes discovery before the next one: on Windows that is what turns a stale address into a
/// connectable one again, which is why `reconnect`ing alone, without scanning, keeps failing.
///
/// # Arguments
/// * `adapter` - The Bluetooth adapter
/// * `peripheral` - The discovered peripheral
/// * `cmd` - The command bytes to write
/// * `uuid` - The characteristic UUID to write to
/// * `retries` - Number of write attempts (minimum 1)
/// * `retry_delay` - Delay between failed attempts
///
/// # Errors
/// Returns the last attempt's error if all retry attempts fail.
pub async fn write_with_retries(
    adapter: &Adapter,
    peripheral: &DiscoveredPeripheral,
    cmd: &[u8],
    uuid: Uuid,
    retries: u32,
    retry_delay: Duration,
) -> Result<(), Error> {
    let attempts = retries.max(1);
    let mut scanning = false;
    for attempt in 1..=attempts {
        match write(adapter, &peripheral.id, cmd, uuid).await {
            Ok(()) => {
                if scanning {
                    let _ = adapter.stop_scan().await;
                }
                return Ok(());
            }
            Err(error) => {
                if attempt == attempts {
                    if scanning {
                        let _ = adapter.stop_scan().await;
                    }
                    return Err(error);
                }
                #[cfg(feature = "log")]
                tracing::warn!(
                    attempt,
                    retries = attempts,
                    name = %peripheral.name,
                    id = %peripheral.id,
                    %error,
                    "Write attempt failed"
                );
                if address_level_failure(&error) {
                    scanning |= start_discovery_refresh(adapter, &peripheral.id).await;
                }
                time::sleep(retry_delay).await;
            }
        }
    }

    Err(Error::Message(String::from("No write attempts were made")))
}

#[derive(Debug, Clone)]
pub struct DiscoveredPeripheral {
    pub id:   PeripheralId,
    pub name: String,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("Bluetooth error: {0}")]
    Btle(#[from] btleplug::Error),


    #[error("Parse error: {0}")]
    Std(#[from] std::num::ParseIntError),

    #[error("UUID error: {0}")]
    Uuid(#[from] uuid::Error),

    #[error("Invalid state: {0}")]
    InvalidState(String),

    #[error("Invalid channel: {0}")]
    InvalidChannel(String),

    #[error("{0}")]
    Message(String),
}

/// # Errors
/// Returns `Err` if the bluetooth manager or adapter list fails.
pub async fn adapters() -> Result<Vec<Adapter>, Error> {
    let manager = btleplug::platform::Manager::new()
        .await
        .map_err(Error::Btle)?;
    manager.adapters().await.map_err(Error::Btle)
}

/// # Errors
/// Returns `Err` if the adapter info cannot be read.
pub async fn adapter_info(adapter: &Adapter) -> Result<String, Error> {
    adapter.adapter_info().await.map_err(Error::Btle)
}

/// # Errors
/// Returns `Err` if scanning or peripheral enumeration fails.
pub async fn scan_peripherals(
    adapter: &Adapter,
    timeout: Duration,
) -> Result<Vec<DiscoveredPeripheral>, Error> {
    scan_peripherals_until(adapter, timeout, |_| false).await
}

/// # Errors
/// Returns `Err` if scanning or peripheral enumeration fails.
pub async fn scan_peripherals_until(
    adapter: &Adapter,
    timeout: Duration,
    mut is_complete: impl FnMut(&[DiscoveredPeripheral]) -> bool,
) -> Result<Vec<DiscoveredPeripheral>, Error> {
    adapter
        .start_scan(ScanFilter::default())
        .await
        .map_err(Error::Btle)?;

    let scan_started = time::Instant::now();
    let mut discovered = Vec::new();
    while scan_started.elapsed() < timeout {
        time::sleep(Duration::from_millis(250)).await;
        discovered = discovered_peripherals(adapter).await?;
        if is_complete(&discovered) {
            break;
        }
    }

    #[allow(unused_variables)]
    if let Err(error) = adapter.stop_scan().await {
        #[cfg(feature = "log")]
        tracing::debug!(%error, "Failed to stop scan");
    }

    if discovered.is_empty() {
        discovered = discovered_peripherals(adapter).await?;
    }

    Ok(discovered)
}

async fn discovered_peripherals(adapter: &Adapter) -> Result<Vec<DiscoveredPeripheral>, Error> {
    let peripherals = adapter.peripherals().await.map_err(Error::Btle)?;
    let mut discovered = Vec::new();
    for peripheral in peripherals {
        let Ok(Some(properties)) = peripheral.properties().await else {
            continue;
        };
        let Some(name) = properties.local_name else {
            continue;
        };

        discovered.push(DiscoveredPeripheral {
            id: peripheral.id(),
            name,
        });
    }

    Ok(discovered)
}

/// # Write to a device
///
/// # Errors
/// Will return `Err` if connection, service discovery, or write fails. The Bluetooth stack's own
/// error is kept rather than replaced by a generic message: a peripheral the stack has lost reports
/// `Bluetooth error: Device not found`, which is what callers show to users, and what
/// [`address_level_failure`] looks at to decide whether a discovery refresh can help.
pub async fn write(
    adapter: &Adapter,
    id: &PeripheralId,
    data: &[u8],
    uuid: Uuid,
) -> Result<(), Error> {
    let peripheral = adapter.peripheral(id).await.map_err(Error::Btle)?;

    peripheral.connect().await.map_err(Error::Btle)?;

    if let Err(error) = peripheral.discover_services().await {
        let _ = peripheral.disconnect().await;
        return Err(Error::Btle(error));
    }

    let Some(characteristic) = peripheral
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == uuid)
    else {
        let _ = peripheral.disconnect().await;
        return Err(Error::Message(format!("Characteristic not found: {uuid}")));
    };

    // The connection is given back in every case: a station serves one connection at a time, so a
    // failed write would otherwise leave it held until this process ends.
    let written = peripheral
        .write(&characteristic, data, WriteType::WithoutResponse)
        .await;
    time::sleep(Duration::from_secs(1)).await;
    let disconnected = peripheral.disconnect().await;

    written.map_err(Error::Btle)?;
    disconnected.map_err(Error::Btle)?;

    Ok(())
}

/// # Read from a device
///
/// # Errors
/// Will return `Err` if connection, service discovery, or read fails.
pub async fn read(adapter: &Adapter, id: &PeripheralId, uuid: Uuid) -> Result<Vec<u8>, Error> {
    let peripheral = adapter.peripheral(id).await.map_err(Error::Btle)?;

    if peripheral.connect().await.map_err(Error::Btle).is_err() {
        return Err(Error::Message(String::from("Failed to connect")));
    }

    if peripheral
        .discover_services()
        .await
        .map_err(Error::Btle)
        .is_err()
    {
        peripheral.disconnect().await.map_err(Error::Btle)?;
        return Err(Error::Message(String::from("Failed to scan")));
    }

    let Some(characteristic) = peripheral
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == uuid)
    else {
        peripheral.disconnect().await.map_err(Error::Btle)?;
        return Err(Error::Message(format!("Characteristic not found: {uuid}")));
    };

    if !characteristic.properties.contains(CharPropFlags::READ) {
        peripheral.disconnect().await.map_err(Error::Btle)?;
        return Err(Error::Message(String::from("Read not supported by characteristic")));
    }

    let Ok(value) = peripheral.read(&characteristic).await else {
        peripheral.disconnect().await.map_err(Error::Btle)?;
        return Err(Error::Message(String::from("Failed to read")));
    };

    peripheral.disconnect().await.map_err(Error::Btle)?;

    Ok(value)
}

/// Status information read from a V2 base station.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2Status {
    /// Raw power state value, if readable (older firmware may not support reads)
    pub power_state: Option<u8>,
    /// Current channel/mode value, if readable
    pub channel: Option<u8>,
}

/// Reads the power state and current channel from a V2 base station in a single connection.
///
/// Fields are `None` when the corresponding characteristic is missing or does not support reads.
///
/// # Errors
/// Will return `Err` if connection or service discovery fails.
pub async fn v2_status(adapter: &Adapter, id: &PeripheralId) -> Result<V2Status, Error> {
    let peripheral = adapter.peripheral(id).await.map_err(Error::Btle)?;

    if peripheral.connect().await.map_err(Error::Btle).is_err() {
        return Err(Error::Message(String::from("Failed to connect")));
    }

    if peripheral
        .discover_services()
        .await
        .map_err(Error::Btle)
        .is_err()
    {
        peripheral.disconnect().await.map_err(Error::Btle)?;
        return Err(Error::Message(String::from("Failed to scan")));
    }

    let characteristics = peripheral.characteristics();
    let mut status = V2Status {
        power_state: None,
        channel: None,
    };

    if let Some(characteristic) = characteristics
        .iter()
        .find(|c| c.uuid == *V2_POWER_STATE_UUID)
        && characteristic.properties.contains(CharPropFlags::READ)
    {
        match peripheral.read(characteristic).await {
            Ok(value) => status.power_state = value.first().copied(),
            Err(error) => {
                #[cfg(feature = "log")]
                tracing::debug!(%error, "Failed to read power state");
            }
        }
    }

    if let Some(characteristic) = characteristics.iter().find(|c| c.uuid == *V2_MODE_UUID)
        && characteristic.properties.contains(CharPropFlags::READ)
    {
        match peripheral.read(characteristic).await {
            Ok(value) => status.channel = value.first().copied(),
            Err(error) => {
                #[cfg(feature = "log")]
                tracing::debug!(%error, "Failed to read channel");
            }
        }
    }

    peripheral.disconnect().await.map_err(Error::Btle)?;

    Ok(status)
}

/// Formats a raw V2 power state value for display.
#[must_use]
pub fn v2_power_state_name(value: u8) -> String {
    match value {
        0x00 => String::from("OFF"),
        0x02 => String::from("STANDBY"),
        0x01 | 0x09 | 0x0B => String::from("ON"),
        other => format!("UNKNOWN(0x{other:02X})"),
    }
}

/// Formats a raw V2 channel/mode value for display.
#[must_use]
pub fn v2_channel_name(value: u8) -> String {
    if matches!(value, 1..=16) {
        value.to_string()
    } else {
        format!("UNKNOWN(0x{value:02X})")
    }
}


#[cfg(test)]
mod tests {
    use super::{Error, address_level_failure};

    #[test]
    fn address_level_failure_only_for_a_lost_peripheral() {
        // the stack lost the address, or dropped the link while connecting: a scan can fix these
        assert!(address_level_failure(&Error::Btle(btleplug::Error::DeviceNotFound)));
        assert!(address_level_failure(&Error::Btle(btleplug::Error::NotConnected)));

        // the device answered and refused, or the command was wrong: retrying the same way will not help
        assert!(!address_level_failure(&Error::Btle(btleplug::Error::PermissionDenied)));
        assert!(!address_level_failure(&Error::Message(
            "Characteristic not found: 0000cb01-0000-1000-8000-00805f9b34fb".into()
        )));
        assert!(!address_level_failure(&Error::InvalidState("x".into())));
    }
}
