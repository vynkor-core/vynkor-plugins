//! NetworkManager over the system D-Bus (dynamic zbus proxies, no codegen).

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use zbus::Connection;
use zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::wifi::model::{
    device_state, security_label, AccessPoint, SavedNetwork, Status, WifiError,
};

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const DEVICE_TYPE_WIFI: u32 = 2;

/// What the handler needs from NetworkManager.
#[async_trait]
pub trait Nm: Send + Sync {
    async fn status(&self) -> Result<Status, WifiError>;
    /// Visible APs; with `rescan`, ask for a fresh scan first and wait for it.
    async fn scan(&self, rescan: bool) -> Result<Vec<AccessPoint>, WifiError>;
    async fn saved(&self) -> Result<Vec<SavedNetwork>, WifiError>;
    async fn activate(&self, net: &SavedNetwork) -> Result<(), WifiError>;
    /// Add and activate a profile for an open (or OWE) network.
    async fn connect_open(&self, ap: &AccessPoint) -> Result<(), WifiError>;
    async fn disconnect(&self) -> Result<(), WifiError>;
    async fn forget(&self, net: &SavedNetwork) -> Result<(), WifiError>;
    async fn set_radio(&self, on: bool) -> Result<(), WifiError>;
}

fn be(e: impl std::fmt::Display) -> WifiError {
    WifiError::Backend(e.to_string())
}

pub struct DbusNm {
    conn: Connection,
    /// Pin an interface (WIFI_PLUGIN_INTERFACE); first Wi-Fi device otherwise.
    interface: Option<String>,
}

impl DbusNm {
    pub async fn connect(interface: Option<String>) -> Result<Self, WifiError> {
        let conn = vynkor_dbus_connect::system()
            .await
            .map_err(|e| WifiError::Backend(format!("system bus: {e}")))?;
        Ok(Self { conn, interface })
    }

    async fn proxy(&self, path: &str, iface: &str) -> Result<zbus::Proxy<'static>, WifiError> {
        zbus::Proxy::new(
            &self.conn,
            NM.to_string(),
            path.to_string(),
            iface.to_string(),
        )
        .await
        .map_err(be)
    }

    async fn prop<T>(&self, path: &str, iface: &str, name: &str) -> Result<T, WifiError>
    where
        T: TryFrom<OwnedValue>,
        <T as TryFrom<OwnedValue>>::Error: Into<zbus::Error>,
    {
        self.proxy(path, iface)
            .await?
            .get_property::<T>(name)
            .await
            .map_err(be)
    }

    /// (device path, interface name) of the Wi-Fi device.
    async fn device(&self) -> Result<(String, String), WifiError> {
        let nm = self.proxy(NM_PATH, NM).await?;
        let devices: Vec<OwnedObjectPath> = nm.call("GetDevices", &()).await.map_err(be)?;
        for d in devices {
            let path = d.as_str().to_string();
            let kind: u32 = self
                .prop(&path, "org.freedesktop.NetworkManager.Device", "DeviceType")
                .await?;
            if kind != DEVICE_TYPE_WIFI {
                continue;
            }
            let name: String = self
                .prop(&path, "org.freedesktop.NetworkManager.Device", "Interface")
                .await?;
            if self.interface.as_deref().is_none_or(|want| want == name) {
                return Ok((path, name));
            }
        }
        Err(WifiError::NoDevice(match &self.interface {
            Some(i) => format!("no Wi-Fi device named {i}"),
            None => "NetworkManager manages no Wi-Fi device".into(),
        }))
    }

    async fn access_point(&self, path: &str) -> Result<Option<AccessPoint>, WifiError> {
        const AP: &str = "org.freedesktop.NetworkManager.AccessPoint";
        let ssid: Vec<u8> = self.prop(path, AP, "Ssid").await?;
        if ssid.is_empty() {
            return Ok(None);
        }
        Ok(Some(AccessPoint {
            ssid: String::from_utf8_lossy(&ssid).into_owned(),
            bssid: self.prop(path, AP, "HwAddress").await?,
            strength: self.prop(path, AP, "Strength").await?,
            frequency_mhz: self.prop(path, AP, "Frequency").await?,
            security: security_label(
                self.prop(path, AP, "Flags").await?,
                self.prop(path, AP, "WpaFlags").await?,
                self.prop(path, AP, "RsnFlags").await?,
            ),
            path: path.to_string(),
        }))
    }

    async fn list_aps(&self, dev: &str) -> Result<Vec<AccessPoint>, WifiError> {
        let wl = self
            .proxy(dev, "org.freedesktop.NetworkManager.Device.Wireless")
            .await?;
        let paths: Vec<OwnedObjectPath> = wl.call("GetAllAccessPoints", &()).await.map_err(be)?;
        let mut out = Vec::new();
        for p in paths {
            // An AP can vanish between listing and reading it; skip it.
            if let Ok(Some(ap)) = self.access_point(p.as_str()).await {
                out.push(ap);
            }
        }
        Ok(out)
    }
}

fn setting<'a>(
    s: &'a HashMap<String, HashMap<String, OwnedValue>>,
    group: &str,
    key: &str,
) -> Option<&'a OwnedValue> {
    s.get(group).and_then(|g| g.get(key))
}

#[async_trait]
impl Nm for DbusNm {
    async fn status(&self) -> Result<Status, WifiError> {
        let radio_enabled: bool = self.prop(NM_PATH, NM, "WirelessEnabled").await?;
        let hardware_enabled: bool = self.prop(NM_PATH, NM, "WirelessHardwareEnabled").await?;
        let (dev, iface) = match self.device().await {
            Ok(d) => d,
            Err(WifiError::NoDevice(_)) => {
                return Ok(Status {
                    radio_enabled,
                    hardware_enabled,
                    interface: None,
                    state: "unavailable".into(),
                    ssid: None,
                    strength: None,
                })
            }
            Err(e) => return Err(e),
        };
        let state: u32 = self
            .prop(&dev, "org.freedesktop.NetworkManager.Device", "State")
            .await?;
        let active: OwnedObjectPath = self
            .prop(
                &dev,
                "org.freedesktop.NetworkManager.Device.Wireless",
                "ActiveAccessPoint",
            )
            .await?;
        let ap = if active.as_str() == "/" {
            None
        } else {
            self.access_point(active.as_str()).await.ok().flatten()
        };
        Ok(Status {
            radio_enabled,
            hardware_enabled,
            interface: Some(iface),
            state: device_state(state).into(),
            ssid: ap.as_ref().map(|a| a.ssid.clone()),
            strength: ap.map(|a| a.strength),
        })
    }

    async fn scan(&self, rescan: bool) -> Result<Vec<AccessPoint>, WifiError> {
        let (dev, _) = self.device().await?;
        if rescan {
            const WL: &str = "org.freedesktop.NetworkManager.Device.Wireless";
            let before: i64 = self.prop(&dev, WL, "LastScan").await.unwrap_or(0);
            let wl = self.proxy(&dev, WL).await?;
            let opts: HashMap<&str, Value> = HashMap::new();
            // NM rate-limits scans; a refused request still leaves a recent
            // list to return, so the error is not fatal.
            if wl.call_method("RequestScan", &(opts,)).await.is_ok() {
                for _ in 0..40 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let now: i64 = self.prop(&dev, WL, "LastScan").await.unwrap_or(before);
                    if now != before {
                        break;
                    }
                }
            }
        }
        self.list_aps(&dev).await
    }

    async fn saved(&self) -> Result<Vec<SavedNetwork>, WifiError> {
        let settings = self
            .proxy(
                "/org/freedesktop/NetworkManager/Settings",
                "org.freedesktop.NetworkManager.Settings",
            )
            .await?;
        let paths: Vec<OwnedObjectPath> =
            settings.call("ListConnections", &()).await.map_err(be)?;
        let mut out = Vec::new();
        for p in paths {
            let c = self
                .proxy(
                    p.as_str(),
                    "org.freedesktop.NetworkManager.Settings.Connection",
                )
                .await?;
            // GetSettings never includes secrets.
            let Ok(s) = c
                .call::<_, _, HashMap<String, HashMap<String, OwnedValue>>>("GetSettings", &())
                .await
            else {
                continue;
            };
            let kind =
                setting(&s, "connection", "type").and_then(|v| String::try_from(v.clone()).ok());
            if kind.as_deref() != Some("802-11-wireless") {
                continue;
            }
            let Some(ssid) = setting(&s, "802-11-wireless", "ssid")
                .and_then(|v| Vec::<u8>::try_from(v.clone()).ok())
            else {
                continue;
            };
            let s_str = |g: &str, k: &str| {
                setting(&s, g, k)
                    .and_then(|v| String::try_from(v.clone()).ok())
                    .unwrap_or_default()
            };
            out.push(SavedNetwork {
                ssid: String::from_utf8_lossy(&ssid).into_owned(),
                name: s_str("connection", "id"),
                uuid: s_str("connection", "uuid"),
                autoconnect: setting(&s, "connection", "autoconnect")
                    .and_then(|v| bool::try_from(v.clone()).ok())
                    .unwrap_or(true),
                last_used: setting(&s, "connection", "timestamp")
                    .and_then(|v| u64::try_from(v.clone()).ok())
                    .unwrap_or(0),
                path: p.as_str().to_string(),
            });
        }
        Ok(out)
    }

    async fn activate(&self, net: &SavedNetwork) -> Result<(), WifiError> {
        let (dev, _) = self.device().await?;
        let nm = self.proxy(NM_PATH, NM).await?;
        let conn = OwnedObjectPath::try_from(net.path.clone()).map_err(be)?;
        let dev = OwnedObjectPath::try_from(dev).map_err(be)?;
        let any = OwnedObjectPath::try_from("/").map_err(be)?;
        let _: OwnedObjectPath = nm
            .call("ActivateConnection", &(conn, dev, any))
            .await
            .map_err(be)?;
        Ok(())
    }

    async fn connect_open(&self, ap: &AccessPoint) -> Result<(), WifiError> {
        let (dev, _) = self.device().await?;
        let nm = self.proxy(NM_PATH, NM).await?;
        let mut wireless: HashMap<&str, Value> = HashMap::new();
        wireless.insert("ssid", Value::from(ap.ssid.as_bytes().to_vec()));
        let mut conn: HashMap<&str, HashMap<&str, Value>> = HashMap::new();
        conn.insert("802-11-wireless", wireless);
        let dev = OwnedObjectPath::try_from(dev).map_err(be)?;
        let ap_path = OwnedObjectPath::try_from(ap.path.clone()).map_err(be)?;
        let _: (OwnedObjectPath, OwnedObjectPath) = nm
            .call("AddAndActivateConnection", &(conn, dev, ap_path))
            .await
            .map_err(be)?;
        Ok(())
    }

    async fn disconnect(&self) -> Result<(), WifiError> {
        let (dev, _) = self.device().await?;
        let d = self
            .proxy(&dev, "org.freedesktop.NetworkManager.Device")
            .await?;
        d.call_method("Disconnect", &()).await.map_err(be)?;
        Ok(())
    }

    async fn forget(&self, net: &SavedNetwork) -> Result<(), WifiError> {
        let c = self
            .proxy(
                &net.path,
                "org.freedesktop.NetworkManager.Settings.Connection",
            )
            .await?;
        c.call_method("Delete", &()).await.map_err(be)?;
        Ok(())
    }

    async fn set_radio(&self, on: bool) -> Result<(), WifiError> {
        self.proxy(NM_PATH, NM)
            .await?
            .set_property("WirelessEnabled", on)
            .await
            .map_err(be)
    }
}
