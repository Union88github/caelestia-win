//! On-demand Wi-Fi network list and paired Bluetooth device list service.
//!
//! Runs on a single COM MTA worker thread that stays completely blocked (0% CPU)
//! until the UI requests a refresh or action:
//! - Wi-Fi: Native WlanAPI (`WlanGetAvailableNetworkList`, `WlanScan` with ACM
//!   completion callback, `WlanConnect` by saved profile).
//! - Bluetooth: Win32 Device Query (`DevGetObjects` over paired Classic + LE
//!   Association Endpoints, battery from `{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2`,
//!   and Bluetooth audio toggle via `KSPROPSETID_BtAudio` on the Core Audio
//!   endpoint's `IDeviceTopology` / `IKsControl`).

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Devices::DeviceQuery::{
    DevFreeObjects, DevGetObjects, DevObjectTypeAEP, DevObjectTypeDevice,
    DEVPROP_FILTER_EXPRESSION, DEVPROP_OPERATOR_EQUALS, DEVPROP_OPERATOR_EXISTS, DEV_OBJECT,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_ContainerId, DEVPKEY_Device_IsPresent, DEVPKEY_NAME, DEVPROPCOMPKEY,
    DEVPROPERTY, DEVPROP_BOOLEAN, DEVPROP_STORE_SYSTEM, DEVPROP_TRUE,
    DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_BYTE, DEVPROP_TYPE_EMPTY, DEVPROP_TYPE_GUID,
    DEVPROP_TYPE_INT32, DEVPROP_TYPE_STRING, DEVPROP_TYPE_STRING_LIST, DEVPROP_TYPE_UINT16,
    DEVPROP_TYPE_UINT32,
};
use windows::Win32::Foundation::{
    DEVPROPKEY, ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, HANDLE, PROPERTYKEY,
};
use windows::Win32::Media::Audio::{
    eAll, IDeviceTopology, IMMDeviceCollection, IMMDeviceEnumerator, IPart, MMDeviceEnumerator,
    DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_UNPLUGGED,
};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, KSIDENTIFIER, KSIDENTIFIER_0, KSIDENTIFIER_0_0, KSPROPERTY_ONESHOT_DISCONNECT,
    KSPROPERTY_ONESHOT_RECONNECT, KSPROPERTY_TYPE_GET, KSPROPSETID_BtAudio,
};
use windows::Win32::NetworkManagement::WiFi::{
    dot11_BSS_type_any, wlan_connection_mode_profile,
    wlan_notification_acm_connection_complete, wlan_notification_acm_scan_complete,
    wlan_notification_acm_scan_fail, WlanCloseHandle, WlanConnect, WlanEnumInterfaces,
    WlanFreeMemory, WlanGetAvailableNetworkList, WlanOpenHandle,
    WlanRegisterNotification, WlanScan, L2_NOTIFICATION_DATA, WLAN_AVAILABLE_NETWORK_CONNECTED,
    WLAN_AVAILABLE_NETWORK_LIST,
    WLAN_CONNECTION_NOTIFICATION_DATA, WLAN_CONNECTION_PARAMETERS, WLAN_INTERFACE_INFO_LIST,
    WLAN_NOTIFICATION_SOURCE_ACM, WLAN_NOTIFICATION_SOURCE_NONE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToGUID;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};

// ============================================================================
// Public API
// ============================================================================

pub use caelestia_core::devices::{BluetoothDevice, DeviceKind, DeviceUpdate, WifiList, WifiNetwork};

#[derive(Clone)]
pub struct DeviceListController {
    tx: mpsc::Sender<Command>,
}

/// `deliver` runs on the worker thread.
pub fn spawn_device_lists(deliver: impl Fn(DeviceUpdate) + Send + 'static) -> DeviceListController {
    let (tx, rx) = mpsc::channel();
    let worker_tx = tx.clone();
    let _ = thread::Builder::new()
        .name("device-lists".into())
        .spawn(move || worker_loop(rx, worker_tx, deliver));
    DeviceListController { tx }
}

impl DeviceListController {
    pub fn refresh_wifi(&self) {
        let _ = self.tx.send(Command::RefreshWifi);
    }

    pub fn refresh_bluetooth(&self) {
        let _ = self.tx.send(Command::RefreshBluetooth);
    }

    pub fn connect_wifi(&self, ssid: String) {
        let _ = self.tx.send(Command::ConnectWifi(ssid));
    }

    pub fn toggle_bluetooth(&self, id: String) {
        let _ = self.tx.send(Command::ToggleBluetooth(id));
    }
}

// ============================================================================
// Worker Thread
// ============================================================================

enum Command {
    RefreshWifi,
    WifiScanCompleted,
    WifiConnectCompleted { ssid: String, reason_code: u32 },
    RefreshBluetooth,
    ConnectWifi(String),
    ToggleBluetooth(String),
}

const BT_TOGGLE_TIMEOUT: Duration = Duration::from_secs(6);
const BT_TOGGLE_INITIAL_POLL: Duration = Duration::from_millis(250);
const BT_TOGGLE_POLL_INTERVAL: Duration = Duration::from_millis(300);

struct BtToggleTarget {
    name: String,
    target_connected: bool,
}

struct PendingBtToggle {
    id: String,
    name: String,
    target_connected: bool,
    deadline: Instant,
    next_poll: Instant,
    last_devices: Option<Vec<BluetoothDevice>>,
}

#[derive(Debug, PartialEq, Eq)]
enum BtPollStatus {
    Completed,
    TimedOut,
    Pending,
}

fn evaluate_bt_poll(
    devices: &[BluetoothDevice],
    id: &str,
    target_connected: bool,
    timed_out: bool,
) -> BtPollStatus {
    let reached = match devices.iter().find(|d| d.id == id) {
        Some(dev) => dev.connected == target_connected,
        None => !target_connected,
    };
    if reached {
        BtPollStatus::Completed
    } else if timed_out {
        BtPollStatus::TimedOut
    } else {
        BtPollStatus::Pending
    }
}

fn worker_loop(
    rx: mpsc::Receiver<Command>,
    worker_tx: mpsc::Sender<Command>,
    deliver: impl Fn(DeviceUpdate) + Send + 'static,
) {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let mut wlan = WlanSession::new(worker_tx);
    let mut audio_enum: Option<IMMDeviceEnumerator> = None;
    let mut pending_bt: Option<PendingBtToggle> = None;

    loop {
        let next_cmd = if let Some(ref pending) = pending_bt {
            let wait = pending.next_poll.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(cmd) => Some(cmd),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            }
        };

        let Some(cmd) = next_cmd else {
            if let Some(mut pending) = pending_bt.take() {
                let devices = query_bluetooth_devices(&mut audio_enum);
                let now = Instant::now();
                match evaluate_bt_poll(
                    &devices,
                    &pending.id,
                    pending.target_connected,
                    now >= pending.deadline,
                ) {
                    BtPollStatus::Completed => {
                        deliver(DeviceUpdate::Bluetooth(devices));
                    }
                    BtPollStatus::TimedOut => {
                        let verb = if pending.target_connected { "connect to" } else { "disconnect" };
                        deliver(DeviceUpdate::Bluetooth(devices));
                        deliver(DeviceUpdate::ConnectFailed(format!(
                            "Failed to {verb} \"{}\"",
                            pending.name
                        )));
                    }
                    BtPollStatus::Pending => {
                        if pending.last_devices.as_ref() != Some(&devices) {
                            deliver(DeviceUpdate::Bluetooth(devices.clone()));
                            pending.last_devices = Some(devices);
                        }
                        pending.next_poll = (now + BT_TOGGLE_POLL_INTERVAL).min(pending.deadline);
                        pending_bt = Some(pending);
                    }
                }
            }
            continue;
        };

        match cmd {
            Command::RefreshWifi => {
                let list = wlan.query_networks();
                let can_scan = matches!(list, WifiList::Networks(_));
                deliver(DeviceUpdate::Wifi(list));
                if can_scan && let Err(WifiScanError::NoLocationPermission) = wlan.start_scan() {
                    deliver(DeviceUpdate::Wifi(WifiList::NoLocationPermission));
                }
            }
            Command::WifiScanCompleted => deliver(DeviceUpdate::Wifi(wlan.query_networks())),
            Command::WifiConnectCompleted { ssid, reason_code } => {
                if reason_code != 0 {
                    deliver(DeviceUpdate::ConnectFailed(format!("Failed to connect to \"{ssid}\" (reason {reason_code})")));
                }
                deliver(DeviceUpdate::Wifi(wlan.query_networks()));
            }
            Command::ConnectWifi(ssid) => match wlan.connect_known_profile(&ssid) {
                Ok(()) => deliver(DeviceUpdate::Wifi(wlan.query_networks())),
                Err(msg) => deliver(DeviceUpdate::ConnectFailed(msg)),
            },
            Command::RefreshBluetooth => {
                let devices = query_bluetooth_devices(&mut audio_enum);
                if pending_bt.as_ref().is_some_and(|p| evaluate_bt_poll(&devices, &p.id, p.target_connected, false) == BtPollStatus::Completed) {
                    pending_bt = None;
                }
                deliver(DeviceUpdate::Bluetooth(devices));
            }
            Command::ToggleBluetooth(id) => match toggle_bluetooth_audio(&id, &mut audio_enum) {
                Ok(target) => {
                    let devices = query_bluetooth_devices(&mut audio_enum);
                    let reached = evaluate_bt_poll(&devices, &id, target.target_connected, false) == BtPollStatus::Completed;
                    deliver(DeviceUpdate::Bluetooth(devices.clone()));
                    pending_bt = (!reached).then(|| {
                        let now = Instant::now();
                        PendingBtToggle {
                            id, name: target.name, target_connected: target.target_connected,
                            deadline: now + BT_TOGGLE_TIMEOUT, next_poll: now + BT_TOGGLE_INITIAL_POLL,
                            last_devices: Some(devices),
                        }
                    });
                }
                Err(msg) => {
                    pending_bt = None;
                    deliver(DeviceUpdate::ConnectFailed(msg));
                    deliver(DeviceUpdate::Bluetooth(query_bluetooth_devices(&mut audio_enum)));
                }
            },
        }
    }

    drop(audio_enum);
    drop(wlan);
    if com_ok {
        unsafe { CoUninitialize() };
    }
}

// ============================================================================
// Wi-Fi (WlanAPI)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingWifiConnect {
    interface_guid: GUID,
    profile_name: String,
    ssid: String,
}

fn matches_pending_connect(
    pending: &PendingWifiConnect,
    interface_guid: GUID,
    profile_name: &str,
) -> bool {
    pending.interface_guid == interface_guid && pending.profile_name == profile_name
}

struct WlanCallbackState {
    tx: mpsc::Sender<Command>,
    awaiting_scan: AtomicBool,
    pending_connect: Mutex<Option<PendingWifiConnect>>,
}

struct WlanSession {
    handle: Option<HANDLE>,
    cb_state: Arc<WlanCallbackState>,
    cb_raw: *const WlanCallbackState,
    /// Maps SSID -> (interface GUID, saved profile name) from recent queries.
    profiles: HashMap<String, (GUID, String)>,
}

impl WlanSession {
    fn new(tx: mpsc::Sender<Command>) -> Self {
        Self {
            handle: None,
            cb_state: Arc::new(WlanCallbackState {
                tx,
                awaiting_scan: AtomicBool::new(false),
                pending_connect: Mutex::new(None),
            }),
            cb_raw: std::ptr::null(),
            profiles: HashMap::new(),
        }
    }

    fn ensure_handle(&mut self) -> Option<HANDLE> {
        if let Some(h) = self.handle {
            return Some(h);
        }
        unsafe {
            let mut neg_ver = 0u32;
            let mut h = HANDLE::default();
            if WlanOpenHandle(2, None, &mut neg_ver, &mut h) != 0 {
                return None;
            }
            let raw = Arc::into_raw(Arc::clone(&self.cb_state));
            let reg = WlanRegisterNotification(
                h,
                WLAN_NOTIFICATION_SOURCE_ACM,
                true,
                Some(wlan_acm_callback),
                Some(raw.cast()),
                None,
                None,
            );
            if reg == 0 {
                self.cb_raw = raw;
            } else {
                drop(Arc::from_raw(raw));
            }
            self.handle = Some(h);
            Some(h)
        }
    }

    fn close_handle(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = WlanRegisterNotification(
                    h,
                    WLAN_NOTIFICATION_SOURCE_NONE,
                    true,
                    None,
                    None,
                    None,
                    None,
                );
                let _ = WlanCloseHandle(h, None);
            }
        }
        // Safe after WlanCloseHandle returns (MSDN guarantees no callback is still running).
        if !self.cb_raw.is_null() {
            unsafe {
                drop(Arc::from_raw(self.cb_raw));
            }
            self.cb_raw = std::ptr::null();
        }
    }

    fn enum_interfaces(&mut self) -> Result<Vec<GUID>, WifiList> {
        for attempt in 0..2 {
            let Some(h) = self.ensure_handle() else {
                return Err(WifiList::Unavailable);
            };
            unsafe {
                let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
                let err = WlanEnumInterfaces(h, None, &mut list_ptr);
                if err == ERROR_INVALID_HANDLE.0 && attempt == 0 {
                    self.close_handle();
                    continue;
                }
                if err == ERROR_ACCESS_DENIED.0 {
                    return Err(WifiList::NoLocationPermission);
                }
                if err != 0 || list_ptr.is_null() {
                    return Err(WifiList::Unavailable);
                }
                let count = (*list_ptr).dwNumberOfItems as usize;
                let items =
                    std::slice::from_raw_parts((*list_ptr).InterfaceInfo.as_ptr(), count);
                let guids: Vec<GUID> = items.iter().map(|i| i.InterfaceGuid).collect();
                WlanFreeMemory(list_ptr.cast());
                return if guids.is_empty() {
                    Err(WifiList::Unavailable)
                } else {
                    Ok(guids)
                };
            }
        }
        Err(WifiList::Unavailable)
    }

    fn query_networks(&mut self) -> WifiList {
        let guids = match self.enum_interfaces() {
            Ok(g) => g,
            Err(status) => return status,
        };
        let Some(h) = self.handle else { return WifiList::Unavailable };
        let (mut raw_entries, mut new_profiles, mut any_ok, mut saw_denied) = (Vec::new(), HashMap::new(), false, false);
        for guid in guids {
            unsafe {
                let mut list_ptr: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
                let err = WlanGetAvailableNetworkList(h, &guid, 0, None, &mut list_ptr);
                if err == ERROR_ACCESS_DENIED.0 { saw_denied = true; continue; }
                if err != 0 || list_ptr.is_null() { continue; }
                any_ok = true;
                for net in std::slice::from_raw_parts((*list_ptr).Network.as_ptr(), (*list_ptr).dwNumberOfItems as usize) {
                    let Some(ssid) = decode_ssid(&net.dot11Ssid.ucSSID, net.dot11Ssid.uSSIDLength as usize) else { continue };
                    let profile = utf16_nul_to_string(&net.strProfileName);
                    // Only treat a network as saved when Windows reports an actual profile for this SSID.
                    let known = !profile.is_empty();
                    if known { new_profiles.insert(ssid.clone(), (guid, profile)); }
                    raw_entries.push(WifiNetwork {
                        ssid,
                        signal: net.wlanSignalQuality.min(100) as u8,
                        secured: net.bSecurityEnabled.as_bool(),
                        connected: (net.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED) != 0,
                        known,
                    });
                }
                WlanFreeMemory(list_ptr.cast());
            }
        }
        self.profiles = new_profiles;
        if any_ok { WifiList::Networks(merge_and_sort_wifi(raw_entries)) }
        else if saw_denied { WifiList::NoLocationPermission }
        else { WifiList::Unavailable }
    }

    fn start_scan(&mut self) -> Result<(), WifiScanError> {
        let guids = self.enum_interfaces().map_err(|s| match s {
            WifiList::NoLocationPermission => WifiScanError::NoLocationPermission,
            _ => WifiScanError::Failed,
        })?;
        let h = self.handle.ok_or(WifiScanError::Failed)?;
        self.cb_state.awaiting_scan.store(true, Ordering::Release);
        let (mut started, mut saw_denied) = (false, false);
        for guid in guids {
            match unsafe { WlanScan(h, &guid, None, None, None) } {
                0 => started = true,
                e if e == ERROR_ACCESS_DENIED.0 => saw_denied = true,
                _ => {}
            }
        }
        if started { return Ok(()); }
        self.cb_state.awaiting_scan.store(false, Ordering::Release);
        Err(if saw_denied { WifiScanError::NoLocationPermission } else { WifiScanError::Failed })
    }

    fn connect_known_profile(&mut self, ssid: &str) -> Result<(), String> {
        let target = if let Some(entry) = self.profiles.get(ssid).cloned() {
            entry
        } else {
            // Refresh profile map in case connect_wifi was called before refresh_wifi.
            let _ = self.query_networks();
            self.profiles
                .get(ssid)
                .cloned()
                .ok_or_else(|| format!("No saved Wi-Fi profile for \"{ssid}\""))?
        };
        let Some(h) = self.handle else {
            return Err("Wi-Fi service is unavailable".into());
        };

        let (guid, profile_name) = target;
        let wide_profile: Vec<u16> = profile_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let params = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: PCWSTR(wide_profile.as_ptr()),
            pDot11Ssid: std::ptr::null_mut(),
            pDesiredBssidList: std::ptr::null_mut(),
            dot11BssType: dot11_BSS_type_any,
            dwFlags: 0,
        };

        if let Ok(mut guard) = self.cb_state.pending_connect.lock() {
            *guard = Some(PendingWifiConnect {
                interface_guid: guid,
                profile_name: profile_name.clone(),
                ssid: ssid.to_string(),
            });
        }
        let err = unsafe { WlanConnect(h, &guid, &params, None) };
        if err != 0 {
            if let Ok(mut guard) = self.cb_state.pending_connect.lock() {
                *guard = None;
            }
            return Err(format!("Failed to connect to \"{ssid}\" (error {err})"));
        }
        Ok(())
    }
}

impl Drop for WlanSession {
    fn drop(&mut self) {
        self.close_handle();
    }
}

enum WifiScanError {
    NoLocationPermission,
    Failed,
}

unsafe extern "system" fn wlan_acm_callback(data: *mut L2_NOTIFICATION_DATA, ctx: *mut c_void) {
    if data.is_null() || ctx.is_null() {
        return;
    }
    let notif = unsafe { &*data };
    let state = unsafe { &*(ctx as *const WlanCallbackState) };

    if notif.NotificationSource != WLAN_NOTIFICATION_SOURCE_ACM {
        return;
    }

    let code = notif.NotificationCode as i32;
    if code == wlan_notification_acm_scan_complete.0 || code == wlan_notification_acm_scan_fail.0 {
        if state.awaiting_scan.swap(false, Ordering::AcqRel) {
            let _ = state.tx.send(Command::WifiScanCompleted);
        }
    } else if code == wlan_notification_acm_connection_complete.0 {
        if notif.pData.is_null()
            || (notif.dwDataSize as usize) < size_of::<WLAN_CONNECTION_NOTIFICATION_DATA>()
        {
            return;
        }
        let conn = unsafe { &*(notif.pData as *const WLAN_CONNECTION_NOTIFICATION_DATA) };
        let notif_profile = utf16_nul_to_string(&conn.strProfileName);
        let pending = state.pending_connect.lock().ok().and_then(|mut g| {
            if g.as_ref()
                .is_some_and(|p| matches_pending_connect(p, notif.InterfaceGuid, &notif_profile))
            {
                g.take()
            } else {
                None
            }
        });
        if let Some(pending) = pending {
            let _ = state.tx.send(Command::WifiConnectCompleted {
                ssid: pending.ssid,
                reason_code: conn.wlanReasonCode,
            });
        }
    }
}

fn decode_ssid(bytes: &[u8; 32], len: usize) -> Option<String> {
    let n = len.min(bytes.len());
    if n == 0 {
        return None;
    }
    let slice = &bytes[..n];
    if slice.iter().all(|&b| b == 0) {
        return None;
    }
    let s = String::from_utf8_lossy(slice);
    let trimmed = s.trim_end_matches('\0');
    if trimmed.trim().is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

fn merge_and_sort_wifi(entries: Vec<WifiNetwork>) -> Vec<WifiNetwork> {
    let mut by_ssid: HashMap<String, WifiNetwork> = HashMap::new();
    for mut entry in entries {
        if entry.ssid.trim().is_empty() {
            continue;
        }
        entry.signal = entry.signal.min(100);
        match by_ssid.get_mut(&entry.ssid) {
            Some(existing) => {
                if entry.signal > existing.signal {
                    existing.signal = entry.signal;
                    existing.secured = entry.secured;
                } else if entry.signal == existing.signal {
                    existing.secured |= entry.secured;
                }
                existing.connected |= entry.connected;
                existing.known |= entry.known;
            }
            None => {
                by_ssid.insert(entry.ssid.clone(), entry);
            }
        }
    }
    let mut out: Vec<WifiNetwork> = by_ssid.into_values().collect();
    out.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| b.known.cmp(&a.known))
            .then_with(|| b.signal.cmp(&a.signal))
            .then_with(|| a.ssid.to_lowercase().cmp(&b.ssid.to_lowercase()))
            .then_with(|| a.ssid.cmp(&b.ssid))
    });
    out
}

// ============================================================================
// Bluetooth (Win32 DevGetObjects + Core Audio KSPROPSETID_BtAudio)
// ============================================================================

/// Classic Bluetooth AEP protocol GUID: `{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}`
const BT_CLASSIC_PROTOCOL: GUID = GUID::from_u128(0xe0cbf06c_cd8b_4647_bb8a_263b43f0f974);
/// Bluetooth LE AEP protocol GUID: `{BB7BB05E-5972-42B5-94FC-76EAA7084D49}`
const BT_LE_PROTOCOL: GUID = GUID::from_u128(0xbb7bb05e_5972_42b5_94fc_76eaa7084d49);

/// `PKEY_Devices_Aep_ProtocolId`
const PKEY_AEP_PROTOCOL_ID: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x3b2ce006_5e61_4fde_bab8_9b8aac9b26df),
    pid: 5,
};
/// `PKEY_Devices_Aep_IsPaired`
const PKEY_AEP_IS_PAIRED: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0xa35996ab_11cf_4935_8b61_a6761081ecdf),
    pid: 16,
};
/// `PKEY_Devices_Aep_IsConnected`
const PKEY_AEP_IS_CONNECTED: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0xa35996ab_11cf_4935_8b61_a6761081ecdf),
    pid: 7,
};
/// `PKEY_Devices_Aep_DeviceAddress`
const PKEY_AEP_DEVICE_ADDRESS: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0xa35996ab_11cf_4935_8b61_a6761081ecdf),
    pid: 12,
};
/// `PKEY_Devices_Aep_Category`
const PKEY_AEP_CATEGORY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0xa35996ab_11cf_4935_8b61_a6761081ecdf),
    pid: 17,
};
/// `PKEY_Devices_Aep_ContainerId`
const PKEY_AEP_CONTAINER_ID: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0xe7c3fb29_caa7_4f47_8c8b_be59b330d4c5),
    pid: 2,
};
/// `PKEY_Devices_Aep_Bluetooth_Cod_Major`
const PKEY_AEP_BT_COD_MAJOR: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x5fbd34cd_561a_412e_ba98_478a6b0fef1d),
    pid: 2,
};
/// `PKEY_Devices_Aep_Bluetooth_Cod_Services_Audio`
const PKEY_AEP_BT_COD_AUDIO_SVC: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x5fbd34cd_561a_412e_ba98_478a6b0fef1d),
    pid: 10,
};
/// `PKEY_Devices_Aep_Bluetooth_Cod_Services_Rendering`
const PKEY_AEP_BT_COD_RENDERING_SVC: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x5fbd34cd_561a_412e_ba98_478a6b0fef1d),
    pid: 7,
};
/// `PKEY_Devices_Aep_Bluetooth_Le_Appearance_Category`
const PKEY_AEP_BLE_APPEARANCE_CATEGORY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x995ef0b0_7eb3_4a8b_b9ce_068bb3f4af69),
    pid: 5,
};
/// `PKEY_Devices_Aep_Bluetooth_Le_Appearance`
const PKEY_AEP_BLE_APPEARANCE: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x995ef0b0_7eb3_4a8b_b9ce_068bb3f4af69),
    pid: 1,
};
/// Bluetooth battery percentage property: `{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2`
const DEVPKEY_BLUETOOTH_BATTERY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x104ea319_6ee2_4701_bd47_8ddbf425bbe5),
    pid: 2,
};
/// `PKEY_Device_ContainerId` for Core Audio `IPropertyStore`
const PKEY_AUDIO_CONTAINER_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: DEVPKEY_Device_ContainerId.fmtid,
    pid: DEVPKEY_Device_ContainerId.pid,
};

struct RawBluetoothEntry {
    id: String,
    container_id: Option<GUID>,
    is_classic: bool,
    name: String,
    connected: bool,
    battery: Option<u8>,
    kind: DeviceKind,
}

fn comp_key(key: DEVPROPKEY) -> DEVPROPCOMPKEY {
    DEVPROPCOMPKEY {
        Key: key,
        Store: DEVPROP_STORE_SYSTEM,
        LocaleName: PCWSTR::null(),
    }
}

fn for_each_dev_object(
    object_type: windows::Win32::Devices::DeviceQuery::DEV_OBJECT_TYPE,
    requested: &[DEVPROPCOMPKEY],
    filter: &[DEVPROP_FILTER_EXPRESSION],
    mut visit: impl FnMut(PCWSTR, &[DEVPROPERTY]),
) -> windows::core::Result<()> {
    unsafe {
        let mut count = 0u32;
        let mut objects: *mut DEV_OBJECT = std::ptr::null_mut();
        DevGetObjects(
            object_type,
            0,
            Some(requested),
            Some(filter),
            &mut count,
            &mut objects,
        )?;
        if !objects.is_null() {
            let slice = std::slice::from_raw_parts(objects, count as usize);
            for obj in slice {
                let props = if obj.pProperties.is_null() || obj.cPropertyCount == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(obj.pProperties, obj.cPropertyCount as usize)
                };
                visit(obj.pszObjectId, props);
            }
            DevFreeObjects(slice);
        }
    }
    Ok(())
}

fn query_bluetooth_devices(audio_enum: &mut Option<IMMDeviceEnumerator>) -> Vec<BluetoothDevice> {
    let collection = audio_endpoints(audio_enum);
    let audio_containers = collect_audio_endpoint_containers(collection.as_ref());
    merge_and_sort_bluetooth(query_bluetooth_entries(&audio_containers))
}

fn query_bluetooth_entries(audio_containers: &HashSet<GUID>) -> Vec<RawBluetoothEntry> {
    let battery_by_container = query_bluetooth_batteries().unwrap_or_default();

    let requested = [
        comp_key(DEVPKEY_NAME),
        comp_key(PKEY_AEP_PROTOCOL_ID),
        comp_key(PKEY_AEP_IS_CONNECTED),
        comp_key(PKEY_AEP_CONTAINER_ID),
        comp_key(DEVPKEY_Device_ContainerId),
        comp_key(PKEY_AEP_DEVICE_ADDRESS),
        comp_key(PKEY_AEP_CATEGORY),
        comp_key(PKEY_AEP_BT_COD_MAJOR),
        comp_key(PKEY_AEP_BT_COD_AUDIO_SVC),
        comp_key(PKEY_AEP_BT_COD_RENDERING_SVC),
        comp_key(PKEY_AEP_BLE_APPEARANCE_CATEGORY),
        comp_key(PKEY_AEP_BLE_APPEARANCE),
        comp_key(DEVPKEY_BLUETOOTH_BATTERY),
    ];

    let mut out = Vec::new();
    for protocol_guid in [BT_CLASSIC_PROTOCOL, BT_LE_PROTOCOL] {
        query_bluetooth_protocol_aeps(
            protocol_guid,
            &requested,
            audio_containers,
            &battery_by_container,
            &mut out,
        );
    }
    out
}

fn eq_filter<T>(
    key: DEVPROPKEY,
    ty: windows::Win32::Devices::Properties::DEVPROPTYPE,
    val: &mut T,
) -> DEVPROP_FILTER_EXPRESSION {
    DEVPROP_FILTER_EXPRESSION {
        Operator: DEVPROP_OPERATOR_EQUALS,
        Property: DEVPROPERTY {
            CompKey: comp_key(key),
            Type: ty,
            BufferSize: size_of::<T>() as u32,
            Buffer: (val as *mut T).cast(),
        },
    }
}

fn query_bluetooth_protocol_aeps(
    mut protocol_guid: GUID,
    requested: &[DEVPROPCOMPKEY],
    audio_containers: &HashSet<GUID>,
    battery_by_container: &HashMap<GUID, (u8, bool)>,
    out: &mut Vec<RawBluetoothEntry>,
) {
    let mut is_paired_val: DEVPROP_BOOLEAN = DEVPROP_TRUE;
    let filter = [
        eq_filter(PKEY_AEP_PROTOCOL_ID, DEVPROP_TYPE_GUID, &mut protocol_guid),
        eq_filter(PKEY_AEP_IS_PAIRED, DEVPROP_TYPE_BOOLEAN, &mut is_paired_val),
    ];
    let is_classic = protocol_guid == BT_CLASSIC_PROTOCOL;

    let _ = for_each_dev_object(DevObjectTypeAEP, requested, &filter, |obj_id, props| {
        let connected = find_bool(props, PKEY_AEP_IS_CONNECTED).unwrap_or(false);
        let container_id = find_guid(props, PKEY_AEP_CONTAINER_ID)
            .or_else(|| find_guid(props, DEVPKEY_Device_ContainerId))
            .filter(|&g| is_device_container_id(g));
        let name = find_string(props, DEVPKEY_NAME)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| find_string(props, PKEY_AEP_DEVICE_ADDRESS))
            .filter(|s| !s.trim().is_empty());
        let Some(name) = name else { return };

        let kind = classify_device_kind_resolved(
            container_id.is_some_and(|cid| audio_containers.contains(&cid)),
            find_category_kind(props, PKEY_AEP_CATEGORY),
            find_u16(props, PKEY_AEP_BT_COD_MAJOR),
            find_bool(props, PKEY_AEP_BT_COD_AUDIO_SVC).unwrap_or(false)
                || find_bool(props, PKEY_AEP_BT_COD_RENDERING_SVC).unwrap_or(false),
            find_u16(props, PKEY_AEP_BLE_APPEARANCE_CATEGORY)
                .or_else(|| find_u16(props, PKEY_AEP_BLE_APPEARANCE).map(|a| a >> 6)),
        );

        // Prefer live battery from present PnP devnodes; avoid stale offline values.
        let pnp_battery = container_id.and_then(|cid| {
            battery_by_container
                .get(&cid)
                .and_then(|&(pct, present)| (connected || present).then_some(pct))
        });
        let battery = pnp_battery.or_else(|| connected.then(|| find_battery_pct(props, DEVPKEY_BLUETOOTH_BATTERY)).flatten());
        let id = container_id.map(format_guid_braced).unwrap_or_else(|| pcwstr_to_string(obj_id));
        out.push(RawBluetoothEntry { id, container_id, is_classic, name, connected, battery, kind });
    });
}

/// Queries all PnP device nodes that expose `{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2`,
/// returning `ContainerId -> (battery_pct, is_present)`.
fn query_bluetooth_batteries() -> windows::core::Result<HashMap<GUID, (u8, bool)>> {
    let requested = [
        comp_key(DEVPKEY_Device_ContainerId),
        comp_key(DEVPKEY_BLUETOOTH_BATTERY),
        comp_key(DEVPKEY_Device_IsPresent),
    ];
    let filter = [DEVPROP_FILTER_EXPRESSION {
        Operator: DEVPROP_OPERATOR_EXISTS,
        Property: DEVPROPERTY {
            CompKey: comp_key(DEVPKEY_BLUETOOTH_BATTERY),
            Type: DEVPROP_TYPE_EMPTY,
            BufferSize: 0,
            Buffer: std::ptr::null_mut(),
        },
    }];

    let mut map: HashMap<GUID, (u8, bool)> = HashMap::new();
    for_each_dev_object(DevObjectTypeDevice, &requested, &filter, |_, props| {
        let Some(cid) = find_guid(props, DEVPKEY_Device_ContainerId)
            .filter(|&g| is_device_container_id(g))
        else {
            return;
        };
        let Some(pct) = find_battery_pct(props, DEVPKEY_BLUETOOTH_BATTERY) else {
            return;
        };
        let present = find_bool(props, DEVPKEY_Device_IsPresent).unwrap_or(false);
        match map.get_mut(&cid) {
            Some(existing) => {
                if present && !existing.1 {
                    *existing = (pct, true);
                }
            }
            None => {
                map.insert(cid, (pct, present));
            }
        }
    })?;
    Ok(map)
}

fn utf16_starts_with_ascii_ci(hay: &[u16], needle: &str) -> bool {
    let nb = needle.as_bytes();
    hay.len() >= nb.len()
        && hay[..nb.len()]
            .iter()
            .zip(nb)
            .all(|(&w, &b)| w < 128 && (w as u8).to_ascii_lowercase() == b)
}

fn utf16_contains_ascii_ci(hay: &[u16], needle: &str) -> bool {
    let nb = needle.as_bytes();
    !nb.is_empty()
        && hay.len() >= nb.len()
        && hay.windows(nb.len()).any(|win| {
            win.iter()
                .zip(nb)
                .all(|(&w, &b)| w < 128 && (w as u8).to_ascii_lowercase() == b)
        })
}

fn category_kind_utf16(cat: &[u16]) -> Option<DeviceKind> {
    if utf16_starts_with_ascii_ci(cat, "audio")
        || utf16_contains_ascii_ci(cat, "headset")
        || utf16_contains_ascii_ci(cat, "headphone")
    {
        Some(DeviceKind::Audio)
    } else if utf16_starts_with_ascii_ci(cat, "input") || utf16_starts_with_ascii_ci(cat, "gaming") {
        Some(DeviceKind::Input)
    } else if utf16_starts_with_ascii_ci(cat, "phone") {
        Some(DeviceKind::Phone)
    } else if utf16_starts_with_ascii_ci(cat, "computer") {
        Some(DeviceKind::Computer)
    } else {
        None
    }
}

#[cfg(test)]
fn classify_device_kind(
    has_audio_endpoint: bool,
    categories: &[String],
    cod_major: Option<u16>,
    cod_audio_service: bool,
    ble_appearance_category: Option<u16>,
) -> DeviceKind {
    let cat_kind = categories.iter().find_map(|cat| {
        let lower = cat.to_ascii_lowercase();
        if lower.starts_with("audio") || lower.contains("headset") || lower.contains("headphone") {
            Some(DeviceKind::Audio)
        } else if lower.starts_with("input") || lower.starts_with("gaming") {
            Some(DeviceKind::Input)
        } else if lower.starts_with("phone") {
            Some(DeviceKind::Phone)
        } else if lower.starts_with("computer") {
            Some(DeviceKind::Computer)
        } else {
            None
        }
    });
    classify_device_kind_resolved(
        has_audio_endpoint,
        cat_kind,
        cod_major,
        cod_audio_service,
        ble_appearance_category,
    )
}

fn classify_device_kind_resolved(
    has_audio_endpoint: bool,
    category_kind: Option<DeviceKind>,
    cod_major: Option<u16>,
    cod_audio_service: bool,
    ble_appearance_category: Option<u16>,
) -> DeviceKind {
    if has_audio_endpoint {
        return DeviceKind::Audio;
    }
    if let Some(kind) = category_kind {
        return kind;
    }
    if let Some(major) = cod_major {
        match major {
            1 => return DeviceKind::Computer,
            2 => return DeviceKind::Phone,
            4 => return DeviceKind::Audio,
            5 => return DeviceKind::Input,
            _ => {}
        }
    }
    if cod_audio_service {
        return DeviceKind::Audio;
    }
    if let Some(cat) = ble_appearance_category {
        match cat {
            1 => return DeviceKind::Phone,
            2 => return DeviceKind::Computer,
            15 => return DeviceKind::Input,         // HID (keyboard/mouse/gamepad)
            33 | 34 | 40 => return DeviceKind::Audio, // Audio Sink / Audio Source / Hearing Aid
            _ => {}
        }
    }
    DeviceKind::Other
}

fn kind_priority(kind: DeviceKind) -> u8 {
    match kind {
        DeviceKind::Audio => 4,
        DeviceKind::Input | DeviceKind::Phone | DeviceKind::Computer => 2,
        DeviceKind::Other => 0,
    }
}

fn merge_and_sort_bluetooth(entries: Vec<RawBluetoothEntry>) -> Vec<BluetoothDevice> {
    let mut merged: HashMap<String, (BluetoothDevice, bool)> = HashMap::new();
    for entry in entries {
        match merged.get_mut(&entry.id) {
            Some((existing, existing_is_classic)) => {
                // Prefer Classic Bluetooth friendly name when merging dual-mode Classic+LE entries.
                if entry.is_classic && !*existing_is_classic && !entry.name.trim().is_empty() {
                    existing.name = entry.name;
                    *existing_is_classic = true;
                }
                existing.connected |= entry.connected;
                if existing.battery.is_none() {
                    existing.battery = entry.battery;
                }
                if kind_priority(entry.kind) > kind_priority(existing.kind) {
                    existing.kind = entry.kind;
                }
            }
            None => {
                let dev = BluetoothDevice {
                    id: entry.id.clone(),
                    name: entry.name,
                    connected: entry.connected,
                    battery: entry.battery,
                    kind: entry.kind,
                };
                merged.insert(entry.id, (dev, entry.is_classic));
            }
        }
    }

    let mut out: Vec<BluetoothDevice> = merged.into_values().map(|(d, _)| d).collect();
    out.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

// ============================================================================
// Core Audio Endpoint Discovery & KSPROPSETID_BtAudio Toggle
// ============================================================================

fn audio_endpoints(slot: &mut Option<IMMDeviceEnumerator>) -> Option<IMMDeviceCollection> {
    unsafe {
        if slot.is_none() {
            *slot = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL).ok();
        }
        let enumerator = slot.as_ref()?;
        match enumerator.EnumAudioEndpoints(
            eAll,
            DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_UNPLUGGED.0),
        ) {
            Ok(col) => Some(col),
            Err(_) => {
                *slot = None;
                None
            }
        }
    }
}

fn collect_audio_endpoint_containers(collection: Option<&IMMDeviceCollection>) -> HashSet<GUID> {
    let mut containers = HashSet::new();
    let Some(collection) = collection else {
        return containers;
    };
    unsafe {
        let count = collection.GetCount().unwrap_or(0);
        for idx in 0..count {
            if let Ok(dev) = collection.Item(idx)
                && let Some(cid) = read_audio_device_container_id(&dev)
            {
                containers.insert(cid);
            }
        }
    }
    containers
}

/// Local PC's base container GUID (`{00000000-0000-0000-ffff-ffffffffffff}`), never a remote BT device.
const BASE_CONTAINER_ID: GUID = GUID::from_u128(0x00000000_0000_0000_ffff_ffffffffffff);

fn is_device_container_id(g: GUID) -> bool {
    g != GUID::zeroed() && g != BASE_CONTAINER_ID
}

fn read_audio_device_container_id(
    dev: &windows::Win32::Media::Audio::IMMDevice,
) -> Option<GUID> {
    unsafe {
        let store = dev.OpenPropertyStore(STGM_READ).ok()?;
        let val = store.GetValue(&PKEY_AUDIO_CONTAINER_ID).ok()?;
        let guid = PropVariantToGUID(&val).ok()?;
        is_device_container_id(guid).then_some(guid)
    }
}

/// Finds unique Bluetooth audio adapter `IKsControl` interfaces for `container_id`
/// by walking each matching Core Audio endpoint's `IDeviceTopology`.
fn find_bt_audio_ks_controls(
    enumerator: &IMMDeviceEnumerator,
    collection: &IMMDeviceCollection,
    container_id: GUID,
) -> Vec<IKsControl> {
    let mut controls = Vec::new();
    let mut seen_adapter_ids = HashSet::new();
    unsafe {
        for idx in 0..collection.GetCount().unwrap_or(0) {
            let Ok(dev) = collection.Item(idx) else { continue };
            if read_audio_device_container_id(&dev) != Some(container_id) { continue; }
            let Some(adapter_id) = dev
                .Activate::<IDeviceTopology>(CLSCTX_ALL, None)
                .and_then(|topo| topo.GetConnector(0))
                .and_then(|conn| conn.GetConnectedTo())
                .and_then(|remote| remote.cast::<IPart>())
                .and_then(|part| part.GetTopologyObject())
                .and_then(|topo| topo.GetDeviceId())
                .ok()
                .and_then(|pwstr| super::audio::take_co_task_pwstr(pwstr))
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            if !seen_adapter_ids.insert(adapter_id.clone()) { continue; }
            let wide: Vec<u16> = adapter_id.encode_utf16().chain(Some(0)).collect();
            if let Ok(ks) = enumerator
                .GetDevice(PCWSTR(wide.as_ptr()))
                .and_then(|d| d.Activate::<IKsControl>(CLSCTX_ALL, None))
            {
                controls.push(ks);
            }
        }
    }
    controls
}

fn toggle_bluetooth_audio(
    id: &str,
    audio_enum: &mut Option<IMMDeviceEnumerator>,
) -> Result<BtToggleTarget, String> {
    let collection = audio_endpoints(audio_enum);
    let audio_containers = collect_audio_endpoint_containers(collection.as_ref());
    let (mut container_id, mut connected, mut name, mut found) = (None, false, String::new(), false);
    for entry in query_bluetooth_entries(&audio_containers) {
        if entry.id == id {
            found = true;
            connected |= entry.connected;
            container_id = container_id.or(entry.container_id);
            if name.is_empty() || entry.is_classic { name = entry.name; }
        }
    }
    if !found { return Err("Bluetooth device not found".into()); }
    let cid = container_id.ok_or_else(|| format!("Bluetooth toggle is not supported for \"{name}\""))?;
    let controls = audio_enum.as_ref().zip(collection.as_ref())
        .map(|(e, c)| find_bt_audio_ks_controls(e, c, cid))
        .unwrap_or_default();
    if controls.is_empty() {
        return Err(format!("Bluetooth toggle is only supported for audio devices (\"{name}\")"));
    }
    // Both KSPROPERTY_ONESHOT_RECONNECT and KSPROPERTY_ONESHOT_DISCONNECT use KSPROPERTY_TYPE_GET.
    let prop_id = if connected { KSPROPERTY_ONESHOT_DISCONNECT.0 } else { KSPROPERTY_ONESHOT_RECONNECT.0 } as u32;
    let prop = KSIDENTIFIER {
        Anonymous: KSIDENTIFIER_0 {
            Anonymous: KSIDENTIFIER_0_0 { Set: KSPROPSETID_BtAudio, Id: prop_id, Flags: KSPROPERTY_TYPE_GET },
        },
    };
    let ok = controls.iter().any(|ks| {
        let mut bytes_returned = 0u32;
        unsafe { ks.KsProperty(&prop, size_of::<KSIDENTIFIER>() as u32, std::ptr::null_mut(), 0, &mut bytes_returned) }.is_ok()
    });
    if ok {
        Ok(BtToggleTarget { name, target_connected: !connected })
    } else {
        Err(format!("Failed to {} \"{name}\"", if connected { "disconnect" } else { "connect" }))
    }
}

// ============================================================================
// DEVPROPERTY & String Decoding Helpers
// ============================================================================

fn find_prop(props: &[DEVPROPERTY], key: DEVPROPKEY) -> Option<&DEVPROPERTY> {
    props.iter().find(|p| p.CompKey.Key == key && !p.Buffer.is_null())
}

fn read_prop_val<T: Copy>(p: &DEVPROPERTY) -> Option<T> {
    ((p.BufferSize as usize) >= size_of::<T>())
        .then(|| unsafe { (p.Buffer as *const T).read_unaligned() })
}

fn find_bool(props: &[DEVPROPERTY], key: DEVPROPKEY) -> Option<bool> {
    let p = find_prop(props, key)?;
    (p.Type == DEVPROP_TYPE_BOOLEAN).then(|| read_prop_val::<u8>(p)).flatten().map(|v| v != 0)
}

fn find_guid(props: &[DEVPROPERTY], key: DEVPROPKEY) -> Option<GUID> {
    let p = find_prop(props, key)?;
    (p.Type == DEVPROP_TYPE_GUID).then(|| read_prop_val::<GUID>(p)).flatten()
}

fn find_u32_like(props: &[DEVPROPERTY], key: DEVPROPKEY) -> Option<u32> {
    let p = find_prop(props, key)?;
    match p.Type {
        DEVPROP_TYPE_BYTE => read_prop_val::<u8>(p).map(u32::from),
        DEVPROP_TYPE_UINT16 => read_prop_val::<u16>(p).map(u32::from),
        DEVPROP_TYPE_UINT32 => read_prop_val::<u32>(p),
        DEVPROP_TYPE_INT32 => read_prop_val::<i32>(p).and_then(|v| u32::try_from(v).ok()),
        _ => None,
    }
}

fn find_u16(props: &[DEVPROPERTY], key: DEVPROPKEY) -> Option<u16> {
    find_u32_like(props, key).and_then(|v| u16::try_from(v).ok())
}

fn find_battery_pct(props: &[DEVPROPERTY], key: DEVPROPKEY) -> Option<u8> {
    find_u32_like(props, key).filter(|&v| v <= 100).map(|v| v as u8)
}

fn find_string(props: &[DEVPROPERTY], key: DEVPROPKEY) -> Option<String> {
    let p = find_prop(props, key)?;
    if p.Type != DEVPROP_TYPE_STRING || p.BufferSize < 2 {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(p.Buffer as *const u16, p.BufferSize as usize / 2) };
    Some(utf16_nul_to_string(slice))
}

fn find_category_kind(props: &[DEVPROPERTY], key: DEVPROPKEY) -> Option<DeviceKind> {
    let p = find_prop(props, key)?;
    if p.Type != DEVPROP_TYPE_STRING_LIST || p.BufferSize < 2 {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(p.Buffer as *const u16, p.BufferSize as usize / 2) };
    slice
        .split(|&c| c == 0)
        .filter(|part| !part.is_empty())
        .find_map(category_kind_utf16)
}

fn utf16_nul_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn pcwstr_to_string(ptr: PCWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { ptr.to_string().unwrap_or_default() }
}

fn format_guid_braced(g: GUID) -> String {
    format!("{{{g:?}}}").to_ascii_lowercase()
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn net(ssid: &str, signal: u8, secured: bool, connected: bool, known: bool) -> WifiNetwork {
        WifiNetwork {
            ssid: ssid.to_string(),
            signal,
            secured,
            connected,
            known,
        }
    }

    #[test]
    fn wifi_merges_duplicates_keeps_strongest_and_preserves_flags() {
        let merged = merge_and_sort_wifi(vec![
            net("Home", 62, true, true, true),
            net("Home", 88, true, false, false),
            net("Cafe", 40, false, false, false),
            net("Cafe", 75, true, false, true),
            net("", 99, true, false, false),
            net("   ", 95, true, false, false),
        ]);
        assert_eq!(merged, vec![net("Home", 88, true, true, true), net("Cafe", 75, true, false, true)]);
    }

    #[test]
    fn wifi_sorts_connected_then_known_then_signal() {
        let sorted = merge_and_sort_wifi(vec![
            net("UnknownStrong", 95, true, false, false),
            net("KnownWeak", 30, true, false, true),
            net("ConnectedWeak", 20, true, true, true),
            net("KnownStrong", 85, true, false, true),
            net("UnknownWeak", 50, false, false, false),
        ]);
        let ssids: Vec<&str> = sorted.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(ssids, ["ConnectedWeak", "KnownStrong", "KnownWeak", "UnknownStrong", "UnknownWeak"]);
    }

    #[test]
    fn wifi_decode_ssid_skips_empty_and_hidden() {
        let mut buf = [0u8; 32];
        assert_eq!(decode_ssid(&buf, 0), None);
        assert_eq!(decode_ssid(&buf, 8), None); // hidden all-NUL SSID

        buf[..3].copy_from_slice(b"   ");
        assert_eq!(decode_ssid(&buf, 3), None);

        buf[..6].copy_from_slice(b"Office");
        assert_eq!(decode_ssid(&buf, 6), Some("Office".into()));
    }

    #[test]
    fn bluetooth_merges_dual_mode_and_sorts_connected_first() {
        let cid = GUID::from_u128(0x11111111_2222_3333_4444_555555555555);
        let id = format_guid_braced(cid);
        let raw = |id: &str, container_id, is_classic, name: &str, connected, battery, kind| RawBluetoothEntry {
            id: id.into(), container_id, is_classic, name: name.into(), connected, battery, kind,
        };
        let dev = |id: &str, name: &str, connected, battery, kind| BluetoothDevice {
            id: id.into(), name: name.into(), connected, battery, kind,
        };
        let sorted = merge_and_sort_bluetooth(vec![
            raw("dev-mouse", None, false, "Zeta Mouse", false, None, DeviceKind::Input),
            raw(&id, Some(cid), false, "LE_Headset", false, Some(80), DeviceKind::Other),
            raw(&id, Some(cid), true, "Studio Headphones", true, None, DeviceKind::Audio),
            raw("dev-phone", None, true, "Alpha Phone", true, None, DeviceKind::Phone),
        ]);
        assert_eq!(sorted, vec![
            dev("dev-phone", "Alpha Phone", true, None, DeviceKind::Phone),
            dev(&id, "Studio Headphones", true, Some(80), DeviceKind::Audio),
            dev("dev-mouse", "Zeta Mouse", false, None, DeviceKind::Input),
        ]);
    }

    #[test]
    fn bluetooth_classifies_device_kinds() {
        assert_eq!(classify_device_kind(true, &[], None, false, None), DeviceKind::Audio);
        assert_eq!(classify_device_kind(false, &["Audio.Headphones".into()], None, false, None), DeviceKind::Audio);
        assert_eq!(classify_device_kind(false, &["Input.Mouse".into()], None, false, None), DeviceKind::Input);
        assert_eq!(classify_device_kind(false, &[], Some(2), false, None), DeviceKind::Phone);
        assert_eq!(classify_device_kind(false, &[], Some(1), false, None), DeviceKind::Computer);
        assert_eq!(classify_device_kind(false, &[], None, false, Some(15)), DeviceKind::Input);
        assert_eq!(classify_device_kind(false, &[], None, false, None), DeviceKind::Other);
    }

    #[test]
    fn pending_wifi_connect_requires_matching_interface_and_profile() {
        let iface_a = GUID::from_u128(0x11111111_1111_1111_1111_111111111111);
        let iface_b = GUID::from_u128(0x22222222_2222_2222_2222_222222222222);
        let pending = PendingWifiConnect { interface_guid: iface_a, profile_name: "OfficeProfile".into(), ssid: "Office".into() };
        assert!(matches_pending_connect(&pending, iface_a, "OfficeProfile"));
        assert!(!matches_pending_connect(&pending, iface_b, "OfficeProfile"));
        assert!(!matches_pending_connect(&pending, iface_a, "OtherProfile"));
        assert!(!matches_pending_connect(&pending, iface_b, "OtherProfile"));
    }

    #[test]
    fn bluetooth_toggle_completion_poll_detects_state_and_timeout() {
        let mk = |connected, battery| vec![BluetoothDevice {
            id: "dev-1".into(), name: "Headset".into(), connected, battery, kind: DeviceKind::Audio,
        }];
        let (disconnected, connected) = (mk(false, None), mk(true, Some(90)));
        assert_eq!(evaluate_bt_poll(&disconnected, "dev-1", true, false), BtPollStatus::Pending);
        assert_eq!(evaluate_bt_poll(&connected, "dev-1", true, false), BtPollStatus::Completed);
        assert_eq!(evaluate_bt_poll(&disconnected, "dev-1", true, true), BtPollStatus::TimedOut);
        assert_eq!(evaluate_bt_poll(&[], "dev-1", false, false), BtPollStatus::Completed);
    }

    /// Live smoke test: reads Wi-Fi and Bluetooth state and prints ONLY counts.
    /// Never prints SSIDs or device names, and never connects or disconnects anything.
    #[test]
    #[ignore]
    fn live_counts_only() {
        let (tx, rx) = mpsc::channel();
        let ctrl = spawn_device_lists(move |update| {
            let _ = tx.send(update);
        });

        ctrl.refresh_wifi();
        ctrl.refresh_bluetooth();

        let mut wifi_result: Option<WifiList> = None;
        let mut bt_result: Option<Vec<BluetoothDevice>> = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);

        while (wifi_result.is_none() || bt_result.is_none())
            && std::time::Instant::now() < deadline
        {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            match rx.recv_timeout(rem) {
                Ok(DeviceUpdate::Wifi(list)) => wifi_result = Some(list),
                Ok(DeviceUpdate::Bluetooth(devs)) => bt_result = Some(devs),
                Ok(DeviceUpdate::ConnectFailed(_)) => {}
                Err(_) => break,
            }
        }

        // Wait briefly for the async scan completion update if Wi-Fi networks were available.
        if matches!(wifi_result, Some(WifiList::Networks(_)))
            && let Ok(DeviceUpdate::Wifi(updated)) =
                rx.recv_timeout(std::time::Duration::from_secs(5))
        {
            wifi_result = Some(updated);
        }

        match wifi_result {
            Some(WifiList::Networks(nets)) => {
                let known = nets.iter().filter(|n| n.known).count();
                let connected = nets.iter().filter(|n| n.connected).count();
                println!(
                    "wifi: permission=ok networks={} known={} connected={}",
                    nets.len(),
                    known,
                    connected
                );
            }
            Some(WifiList::NoLocationPermission) => {
                println!("wifi: permission=denied networks=0 known=0 connected=0");
            }
            Some(WifiList::Unavailable) => {
                println!("wifi: permission=unavailable networks=0 known=0 connected=0");
            }
            None => {
                println!("wifi: permission=timeout networks=0 known=0 connected=0");
            }
        }

        if let Some(devs) = bt_result {
            let connected = devs.iter().filter(|d| d.connected).count();
            let with_battery = devs.iter().filter(|d| d.battery.is_some()).count();
            println!(
                "bluetooth: paired={} connected={} with_battery={}",
                devs.len(),
                connected,
                with_battery
            );
        } else {
            println!("bluetooth: timeout");
        }
    }
}
