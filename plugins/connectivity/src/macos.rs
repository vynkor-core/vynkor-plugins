//! Wi-Fi and Bluetooth on macOS.
//!
//! Wi-Fi: `networksetup` for the radio, the saved networks and joining, and
//! CoreWLAN for scanning and signal. macOS hides network names from programs
//! that may not use the location, so names can be missing.
//!
//! Bluetooth: `system_profiler` lists devices without any permission;
//! IOBluetooth connects, disconnects, forgets and switches the radio. New
//! devices are paired in System Settings, which shows the confirmation codes.

use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use vynkor_mac_native::objc2::rc::{autoreleasepool, Retained};
use vynkor_mac_native::objc2::runtime::{AnyObject, Bool};
use vynkor_mac_native::objc2::{class, msg_send, sel};

use crate::bluetooth::bluez::Bt;
use crate::bluetooth::model::{Adapter, BtError, Device};
use crate::macos_parse as parse;
use crate::wifi::model::{AccessPoint, SavedNetwork, Status, WifiError};
use crate::wifi::nm::Nm;

#[link(name = "CoreWLAN", kind = "framework")]
extern "C" {}
#[link(name = "CoreBluetooth", kind = "framework")]
extern "C" {}
#[link(name = "IOBluetooth", kind = "framework")]
extern "C" {
    // private, but exported since 10.2; there is no public switch
    fn IOBluetoothPreferenceSetControllerPowerState(on: i32);
}

type Object = Retained<AnyObject>;

const NAMES_HIDDEN: &str = "macOS hides Wi-Fi network names until Vynkor may use the location: \
     System Settings > Privacy & Security > Location Services";
const BLUETOOTH_HELP: &str = "macOS has not allowed Vynkor to use Bluetooth: open System Settings \
     > Privacy & Security > Bluetooth, switch Vynkor on and try again";
const PAIR_HELP: &str = "pair new devices in System Settings > Bluetooth; they can be used here \
     afterwards";
/// How long the name of a network joined here stands in for a hidden one.
const JOINED_FOR: Duration = Duration::from_secs(60);

fn text(s: Option<Object>) -> Option<String> {
    let s = s?;
    // SAFETY: `s` is an NSString and outlives the copy.
    unsafe {
        let c: *const std::ffi::c_char = msg_send![&*s, UTF8String];
        (!c.is_null()).then(|| std::ffi::CStr::from_ptr(c).to_string_lossy().into_owned())
    }
}

fn run(program: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let said = [out.stderr, out.stdout].concat();
    Err(format!(
        "{program}: {}",
        String::from_utf8_lossy(&said).trim()
    ))
}

fn networksetup(args: &[&str]) -> Result<String, WifiError> {
    run("/usr/sbin/networksetup", args)
        .map(|o| String::from_utf8_lossy(&o).into_owned())
        .map_err(WifiError::Backend)
}

// ---------------------------------------------------------------- Wi-Fi

pub struct MacWifi {
    device: String,
    joined: Mutex<Option<(String, Instant)>>,
}

impl MacWifi {
    pub fn connect(interface: Option<String>) -> Result<Self, WifiError> {
        let device = match interface {
            Some(i) => i,
            None => parse::wifi_device(&networksetup(&["-listallhardwareports"])?)
                .ok_or_else(|| WifiError::NoDevice("this Mac has no Wi-Fi".into()))?,
        };
        Ok(Self {
            device,
            joined: Mutex::new(None),
        })
    }

    fn joined_name(&self) -> Option<String> {
        let joined = self.joined.lock().expect("joined network poisoned");
        joined
            .as_ref()
            .filter(|(_, at)| at.elapsed() < JOINED_FOR)
            .map(|(name, _)| name.clone())
    }

    async fn join(&self, ssid: &str) -> Result<(), WifiError> {
        let (device, name) = (self.device.clone(), ssid.to_string());
        // the tool exits with 0 whatever happens and only prints on failure
        let said = blocking(move || networksetup(&["-setairportnetwork", &device, &name])).await?;
        let said = said.trim();
        if said.starts_with("Could not find") {
            return Err(WifiError::NotFound(said.into()));
        }
        if !said.is_empty() {
            return Err(WifiError::Backend(said.into()));
        }
        *self.joined.lock().expect("joined network poisoned") =
            Some((ssid.to_string(), Instant::now()));
        Ok(())
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, WifiError> + Send + 'static,
) -> Result<T, WifiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| WifiError::Backend(e.to_string()))?
}

/// The CoreWLAN interface called `device`.
fn wlan(device: &str) -> Option<Object> {
    let name = std::ffi::CString::new(device).ok()?;
    // SAFETY: documented CoreWLAN and Foundation getters.
    unsafe {
        let client: Option<Object> = msg_send![class!(CWWiFiClient), sharedWiFiClient];
        let name: Option<Object> = msg_send![class!(NSString), stringWithUTF8String: name.as_ptr()];
        msg_send![&*client?, interfaceWithName: &*name?]
    }
}

/// `CWSecurity` values, strongest first, to the plugin's labels.
const SECURITY: [(isize, &str); 14] = [
    (7, "enterprise"),
    (8, "enterprise"),
    (9, "enterprise"),
    (10, "enterprise"),
    (12, "enterprise"),
    (11, "wpa3"),
    (13, "wpa3"),
    (4, "wpa2"),
    (5, "wpa2"),
    (3, "wpa2"),
    (2, "wpa"),
    (14, "owe"),
    (15, "owe"),
    (1, "wep"),
];

/// Networks in range, and how many of them had no readable name.
fn scan_blocking(device: &str, rescan: bool) -> Result<(Vec<AccessPoint>, usize), WifiError> {
    autoreleasepool(|_| {
        let wifi =
            wlan(device).ok_or_else(|| WifiError::NoDevice(format!("no Wi-Fi device {device}")))?;
        // SAFETY: documented CoreWLAN getters; objects are retained in use.
        unsafe {
            let mut found: Option<Object> = msg_send![&*wifi, cachedScanResults];
            let cached: usize = match &found {
                Some(set) => msg_send![&**set, count],
                None => 0,
            };
            if rescan || cached == 0 {
                let mut error: *mut AnyObject = std::ptr::null_mut();
                let any: Option<&AnyObject> = None;
                found = msg_send![&*wifi, scanForNetworksWithName: any, error: &mut error];
                if found.is_none() {
                    let why = if error.is_null() {
                        None
                    } else {
                        text(msg_send![error, localizedDescription])
                    };
                    return Err(WifiError::Backend(format!(
                        "Wi-Fi scan failed: {}",
                        why.unwrap_or_else(|| "unknown error".into())
                    )));
                }
            }
            let Some(found) = found else {
                return Ok((Vec::new(), 0));
            };
            let list: Object = msg_send![&*found, allObjects];
            let count: usize = msg_send![&*list, count];
            let mut out = Vec::new();
            let mut hidden = 0;
            for i in 0..count {
                let n: Object = msg_send![&*list, objectAtIndex: i];
                let Some(ssid) = text(msg_send![&*n, ssid]).filter(|s| !s.is_empty()) else {
                    hidden += 1;
                    continue;
                };
                let rssi: isize = msg_send![&*n, rssiValue];
                let channel: Option<Object> = msg_send![&*n, wlanChannel];
                let (number, band): (isize, isize) = match &channel {
                    Some(c) => (msg_send![&**c, channelNumber], msg_send![&**c, channelBand]),
                    None => (0, 0),
                };
                let security = SECURITY
                    .iter()
                    .find(|(kind, _)| {
                        let yes: Bool = msg_send![&*n, supportsSecurity: *kind];
                        yes.as_bool()
                    })
                    .map_or("open", |(_, label)| label);
                out.push(AccessPoint {
                    ssid,
                    bssid: text(msg_send![&*n, bssid]).unwrap_or_default(),
                    strength: parse::strength(rssi as i64),
                    frequency_mhz: parse::frequency(number as i64, band as i64),
                    security: security.into(),
                    path: String::new(),
                });
            }
            Ok((out, hidden))
        }
    })
}

/// Name and signal of the current link. A signal without a name means that
/// macOS hides the name.
fn link(device: &str) -> (Option<String>, Option<i64>) {
    autoreleasepool(|_| {
        let Some(wifi) = wlan(device) else {
            return (None, None);
        };
        // SAFETY: documented CoreWLAN getters.
        unsafe {
            let rssi: isize = msg_send![&*wifi, rssiValue];
            (
                text(msg_send![&*wifi, ssid]),
                (rssi != 0).then_some(rssi as i64),
            )
        }
    })
}

#[async_trait]
impl Nm for MacWifi {
    async fn status(&self) -> Result<Status, WifiError> {
        let device = self.device.clone();
        let (radio, (name, rssi)) = blocking(move || {
            let power = networksetup(&["-getairportpower", &device])?;
            let radio = parse::radio_on(&power)
                .ok_or_else(|| WifiError::NoDevice(power.trim().to_string()))?;
            Ok((radio, link(&device)))
        })
        .await?;
        let connected = radio && (rssi.is_some() || name.is_some());
        Ok(Status {
            radio_enabled: radio,
            // Macs have no hardware switch
            hardware_enabled: true,
            interface: Some(self.device.clone()),
            state: match (radio, connected) {
                (false, _) => "unavailable",
                (true, true) => "connected",
                (true, false) => "disconnected",
            }
            .into(),
            ssid: if connected {
                name.or_else(|| self.joined_name())
            } else {
                None
            },
            strength: rssi.filter(|_| connected).map(parse::strength),
        })
    }

    async fn scan(&self, rescan: bool) -> Result<Vec<AccessPoint>, WifiError> {
        let device = self.device.clone();
        let (found, hidden) = blocking(move || scan_blocking(&device, rescan)).await?;
        if found.is_empty() && hidden > 0 {
            return Err(WifiError::Backend(format!(
                "{hidden} networks are in range, but {NAMES_HIDDEN}"
            )));
        }
        Ok(found)
    }

    async fn saved(&self) -> Result<Vec<SavedNetwork>, WifiError> {
        let device = self.device.clone();
        let list =
            blocking(move || networksetup(&["-listpreferredwirelessnetworks", &device])).await?;
        Ok(parse::preferred_networks(&list)
            .into_iter()
            .map(|ssid| SavedNetwork {
                name: ssid.clone(),
                // macOS identifies a saved network by its name
                uuid: ssid.clone(),
                autoconnect: true,
                last_used: 0,
                path: String::new(),
                ssid,
            })
            .collect())
    }

    async fn activate(&self, net: &SavedNetwork) -> Result<(), WifiError> {
        self.join(&net.ssid).await
    }

    async fn connect_open(&self, ap: &AccessPoint) -> Result<(), WifiError> {
        self.join(&ap.ssid).await
    }

    async fn disconnect(&self) -> Result<(), WifiError> {
        *self.joined.lock().expect("joined network poisoned") = None;
        let device = self.device.clone();
        blocking(move || {
            let wifi = wlan(&device)
                .ok_or_else(|| WifiError::NoDevice(format!("no Wi-Fi device {device}")))?;
            // SAFETY: documented, takes and returns nothing.
            let _: () = unsafe { msg_send![&*wifi, disassociate] };
            Ok(())
        })
        .await
    }

    async fn forget(&self, net: &SavedNetwork) -> Result<(), WifiError> {
        let (device, ssid) = (self.device.clone(), net.ssid.clone());
        let said =
            blocking(move || networksetup(&["-removepreferredwirelessnetwork", &device, &ssid]))
                .await?;
        if said.starts_with("Removed") {
            Ok(())
        } else {
            Err(WifiError::Backend(said.trim().to_string()))
        }
    }

    async fn set_radio(&self, on: bool) -> Result<(), WifiError> {
        let device = self.device.clone();
        let said = blocking(move || {
            networksetup(&["-setairportpower", &device, if on { "on" } else { "off" }])
        })
        .await?;
        if said.trim().is_empty() {
            Ok(())
        } else {
            Err(WifiError::Backend(said.trim().to_string()))
        }
    }
}

// ------------------------------------------------------------ Bluetooth

/// IOBluetooth is not safe to use from several threads at once.
static IO: Mutex<()> = Mutex::new(());

#[derive(Default)]
pub struct MacBluetooth;

async fn report() -> Result<(Adapter, Vec<Device>), BtError> {
    io(|| {
        run(
            "/usr/sbin/system_profiler",
            &["SPBluetoothDataType", "-json"],
        )
        .map_err(BtError::Backend)
        .and_then(|out| parse::bluetooth(&out))
    })
    .await
}

async fn io<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, BtError> + Send + 'static,
) -> Result<T, BtError> {
    tokio::task::spawn_blocking(move || {
        let _one = IO.lock().unwrap_or_else(|e| e.into_inner());
        f()
    })
    .await
    .map_err(|e| BtError::Backend(e.to_string()))?
}

/// Refused outright is an error; not asked yet makes macOS ask.
fn allowed() -> Result<(), BtError> {
    // SAFETY: a documented class property that shows no dialog.
    let status: isize = unsafe { msg_send![class!(CBCentralManager), authorization] };
    if matches!(status, 1 | 2) {
        return Err(BtError::Backend(BLUETOOTH_HELP.into()));
    }
    Ok(())
}

/// Run `f` on the IOBluetooth object of a known device.
fn with_device(
    address: &str,
    f: impl FnOnce(&AnyObject) -> Result<(), BtError>,
) -> Result<(), BtError> {
    allowed()?;
    let c =
        std::ffi::CString::new(address).map_err(|_| BtError::BadParams("bad address".into()))?;
    autoreleasepool(|_| {
        // SAFETY: documented calls with an NSString argument.
        let device: Option<Object> = unsafe {
            let name: Option<Object> =
                msg_send![class!(NSString), stringWithUTF8String: c.as_ptr()];
            let name = name.ok_or_else(|| BtError::BadParams("bad address".into()))?;
            msg_send![class!(IOBluetoothDevice), deviceWithAddressString: &*name]
        };
        f(&*device.ok_or_else(|| BtError::NotFound(format!("no device {address}")))?)
    })
}

fn status(what: &str, code: i32) -> Result<(), BtError> {
    match code {
        0 => Ok(()),
        c => Err(BtError::Backend(format!(
            "macOS could not {what} the device (error {:#x}); is it on and in range?",
            c as u32
        ))),
    }
}

#[async_trait]
impl Bt for MacBluetooth {
    async fn adapter(&self) -> Result<Adapter, BtError> {
        Ok(report().await?.0)
    }

    async fn devices(&self) -> Result<Vec<Device>, BtError> {
        Ok(report().await?.1)
    }

    async fn discover(&self, _secs: u64) -> Result<(), BtError> {
        Err(BtError::Backend(format!(
            "searching for new devices is not available on macOS: {PAIR_HELP}"
        )))
    }

    async fn set_powered(&self, on: bool) -> Result<(), BtError> {
        io(move || {
            allowed()?;
            // SAFETY: takes 0 or 1.
            unsafe { IOBluetoothPreferenceSetControllerPowerState(on.into()) };
            Ok(())
        })
        .await?;
        // the switch reports nothing, so look at what became of it
        for _ in 0..10 {
            if self.adapter().await?.powered == on {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Err(BtError::Backend(
            "macOS did not switch Bluetooth; use Control Center".into(),
        ))
    }

    async fn connect(&self, d: &Device) -> Result<(), BtError> {
        let address = d.address.clone();
        io(move || {
            with_device(&address, |d| {
                // SAFETY: documented; blocks until the link is up or fails.
                status("connect", unsafe { msg_send![d, openConnection] })
            })
        })
        .await
    }

    async fn disconnect(&self, d: &Device) -> Result<(), BtError> {
        let address = d.address.clone();
        io(move || {
            with_device(&address, |d| {
                // SAFETY: documented.
                status("disconnect", unsafe { msg_send![d, closeConnection] })
            })
        })
        .await
    }

    async fn pair(&self, _d: &Device) -> Result<(), BtError> {
        Err(BtError::Backend(PAIR_HELP.into()))
    }

    async fn remove(&self, d: &Device) -> Result<(), BtError> {
        let address = d.address.clone();
        io(move || {
            with_device(&address, |d| {
                // SAFETY: `remove` is private, hence the check; it takes and
                // returns nothing.
                unsafe {
                    let known: Bool = msg_send![d, respondsToSelector: sel!(remove)];
                    if !known.as_bool() {
                        return Err(BtError::Backend(
                            "remove the device in System Settings > Bluetooth".into(),
                        ));
                    }
                    let _: () = msg_send![d, remove];
                }
                Ok(())
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads only. Virtual Macs have neither radio and must say so cleanly.
    #[tokio::test]
    async fn this_mac_answers() {
        match MacWifi::connect(None) {
            Ok(wifi) => {
                println!("{:?}", wifi.status().await);
                println!("{:?}", wifi.saved().await);
                println!("{:?}", wifi.scan(false).await);
            }
            Err(e) => assert!(matches!(e, WifiError::NoDevice(_)), "{e}"),
        }
        match MacBluetooth.adapter().await {
            Ok(a) => println!("{a:?} {:?}", MacBluetooth.devices().await.unwrap()),
            Err(e) => assert!(matches!(e, BtError::NoAdapter(_)), "{e}"),
        }
    }

    #[test]
    fn frameworks_have_what_is_called() {
        for (class, selector) in [
            (class!(CWInterface), sel!(scanForNetworksWithName:error:)),
            (class!(CWInterface), sel!(disassociate)),
            (class!(CWNetwork), sel!(supportsSecurity:)),
            (class!(IOBluetoothDevice), sel!(openConnection)),
            (class!(IOBluetoothDevice), sel!(closeConnection)),
            (class!(IOBluetoothDevice), sel!(remove)),
        ] {
            assert!(class.instance_method(selector).is_some(), "{selector:?}");
        }
    }
}
