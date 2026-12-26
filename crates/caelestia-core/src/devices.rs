//! Nearby Wi-Fi networks and paired Bluetooth devices, for the bar's popups.

#[derive(Clone, Debug, PartialEq)]
pub struct WifiNetwork {
    pub ssid: String,
    /// Signal strength, 0 to 100.
    pub signal: u8,
    pub secured: bool,
    pub connected: bool,
    /// Windows has a saved profile, so it connects without a password.
    pub known: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WifiList {
    Networks(Vec<WifiNetwork>),
    /// Windows only lists networks to apps with location access.
    NoLocationPermission,
    Unavailable,
}

impl Default for WifiList {
    fn default() -> Self {
        Self::Networks(Vec::new())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    Audio,
    Input,
    Phone,
    Computer,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BluetoothDevice {
    pub id: String,
    pub name: String,
    pub connected: bool,
    /// Charge in percent, when the device reports it.
    pub battery: Option<u8>,
    pub kind: DeviceKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DeviceUpdate {
    Wifi(WifiList),
    Bluetooth(Vec<BluetoothDevice>),
    /// The network or device that could not be connected.
    ConnectFailed(String),
}
