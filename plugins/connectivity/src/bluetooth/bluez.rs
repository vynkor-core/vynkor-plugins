//! BlueZ over the system bus (dynamic zbus proxies).

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use zbus::Connection;
use zvariant::{OwnedObjectPath, OwnedValue};

use crate::bluetooth::model::{Adapter, BtError, Device};

const BLUEZ: &str = "org.bluez";

#[async_trait]
pub trait Bt: Send + Sync {
    async fn adapter(&self) -> Result<Adapter, BtError>;
    async fn devices(&self) -> Result<Vec<Device>, BtError>;
    /// Discover for `secs`, then stop.
    async fn discover(&self, secs: u64) -> Result<(), BtError>;
    async fn set_powered(&self, on: bool) -> Result<(), BtError>;
    async fn connect(&self, d: &Device) -> Result<(), BtError>;
    async fn disconnect(&self, d: &Device) -> Result<(), BtError>;
    /// Pair and mark trusted.
    async fn pair(&self, d: &Device) -> Result<(), BtError>;
    async fn remove(&self, d: &Device) -> Result<(), BtError>;
}

fn be(e: impl std::fmt::Display) -> BtError {
    BtError::Backend(e.to_string())
}

type Props = HashMap<String, OwnedValue>;
type Managed = HashMap<OwnedObjectPath, HashMap<String, Props>>;

fn get<T: TryFrom<OwnedValue>>(p: &Props, k: &str) -> Option<T> {
    p.get(k).and_then(|v| T::try_from(v.clone()).ok())
}

pub struct DbusBt {
    conn: Connection,
    /// Pin an adapter (BLUETOOTH_PLUGIN_ADAPTER, e.g. hci1); first otherwise.
    adapter: Option<String>,
}

impl DbusBt {
    pub async fn connect(adapter: Option<String>) -> Result<Self, BtError> {
        let conn = vynkor_dbus_connect::system()
            .await
            .map_err(|e| BtError::Backend(format!("system bus: {e}")))?;
        Ok(Self { conn, adapter })
    }

    async fn proxy(&self, path: &str, iface: &str) -> Result<zbus::Proxy<'static>, BtError> {
        zbus::Proxy::new(
            &self.conn,
            BLUEZ.to_string(),
            path.to_string(),
            iface.to_string(),
        )
        .await
        .map_err(be)
    }

    async fn managed(&self) -> Result<Managed, BtError> {
        let om = self
            .proxy("/", "org.freedesktop.DBus.ObjectManager")
            .await?;
        om.call("GetManagedObjects", &()).await.map_err(|e| {
            BtError::NoAdapter(format!(
                "BlueZ is not reachable ({e}); is bluetoothd running?"
            ))
        })
    }

    async fn adapter_path(&self, m: &Managed) -> Result<String, BtError> {
        let mut paths: Vec<&str> = m
            .iter()
            .filter(|(_, ifs)| ifs.contains_key("org.bluez.Adapter1"))
            .map(|(p, _)| p.as_str())
            .collect();
        paths.sort();
        match &self.adapter {
            Some(want) => paths
                .into_iter()
                .find(|p| p.rsplit('/').next() == Some(want.as_str()))
                .map(str::to_string)
                .ok_or_else(|| BtError::NoAdapter(format!("no adapter named {want}"))),
            None => paths
                .first()
                .map(|p| p.to_string())
                .ok_or_else(|| BtError::NoAdapter("no Bluetooth adapter found".into())),
        }
    }

    async fn device_call(&self, d: &Device, method: &str) -> Result<(), BtError> {
        let p = self.proxy(&d.path, "org.bluez.Device1").await?;
        p.call_method(method, &()).await.map_err(be)?;
        Ok(())
    }
}

#[async_trait]
impl Bt for DbusBt {
    async fn adapter(&self) -> Result<Adapter, BtError> {
        let m = self.managed().await?;
        let path = self.adapter_path(&m).await?;
        let a = &m[&OwnedObjectPath::try_from(path).map_err(be)?]["org.bluez.Adapter1"];
        Ok(Adapter {
            name: get::<String>(a, "Alias")
                .or_else(|| get(a, "Name"))
                .unwrap_or_default(),
            address: get(a, "Address").unwrap_or_default(),
            powered: get(a, "Powered").unwrap_or(false),
            discovering: get(a, "Discovering").unwrap_or(false),
        })
    }

    async fn devices(&self) -> Result<Vec<Device>, BtError> {
        let m = self.managed().await?;
        let adapter = self.adapter_path(&m).await?;
        let prefix = format!("{adapter}/");
        let mut out: Vec<Device> = m
            .iter()
            .filter(|(p, _)| p.as_str().starts_with(&prefix))
            .filter_map(|(p, ifs)| {
                let d = ifs.get("org.bluez.Device1")?;
                let battery = ifs
                    .get("org.bluez.Battery1")
                    .and_then(|b| get::<u8>(b, "Percentage"));
                Some(Device {
                    address: get(d, "Address")?,
                    name: get::<String>(d, "Alias")
                        .or_else(|| get(d, "Name"))
                        .unwrap_or_default(),
                    kind: get(d, "Icon"),
                    paired: get(d, "Paired").unwrap_or(false),
                    trusted: get(d, "Trusted").unwrap_or(false),
                    connected: get(d, "Connected").unwrap_or(false),
                    battery,
                    rssi: get(d, "RSSI"),
                    path: p.as_str().to_string(),
                })
            })
            .collect();
        out.sort_by(|a, b| a.address.cmp(&b.address));
        Ok(out)
    }

    async fn discover(&self, secs: u64) -> Result<(), BtError> {
        let m = self.managed().await?;
        let a = self
            .proxy(&self.adapter_path(&m).await?, "org.bluez.Adapter1")
            .await?;
        a.call_method("StartDiscovery", &()).await.map_err(be)?;
        tokio::time::sleep(Duration::from_secs(secs)).await;
        // Another client (a desktop applet) may hold discovery too; a failed
        // stop is not worth failing the scan over.
        let _ = a.call_method("StopDiscovery", &()).await;
        Ok(())
    }

    async fn set_powered(&self, on: bool) -> Result<(), BtError> {
        let m = self.managed().await?;
        let a = self
            .proxy(&self.adapter_path(&m).await?, "org.bluez.Adapter1")
            .await?;
        a.set_property("Powered", on).await.map_err(be)
    }

    async fn connect(&self, d: &Device) -> Result<(), BtError> {
        self.device_call(d, "Connect").await
    }

    async fn disconnect(&self, d: &Device) -> Result<(), BtError> {
        self.device_call(d, "Disconnect").await
    }

    async fn pair(&self, d: &Device) -> Result<(), BtError> {
        if !d.paired {
            self.device_call(d, "Pair").await?;
        }
        let p = self.proxy(&d.path, "org.bluez.Device1").await?;
        p.set_property("Trusted", true).await.map_err(be)
    }

    async fn remove(&self, d: &Device) -> Result<(), BtError> {
        let adapter = d
            .path
            .rsplit_once('/')
            .map(|(a, _)| a.to_string())
            .ok_or_else(|| be("bad device path"))?;
        let a = self.proxy(&adapter, "org.bluez.Adapter1").await?;
        let dev = OwnedObjectPath::try_from(d.path.clone()).map_err(be)?;
        a.call_method("RemoveDevice", &(dev,)).await.map_err(be)?;
        Ok(())
    }
}
