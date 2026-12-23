//! Enrollment from the MQTT catalogue. Imported records live beside the operator's file.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::backend::MQTT_TIMEOUT_MS;
use crate::kernel::Kernel;
use crate::registry::{self, Registry, VdpProfile, MAX_DEVICES};

fn imported_path(file: &Path) -> PathBuf {
    let mut path = file.as_os_str().to_owned();
    path.push(".imported");
    path.into()
}

pub(crate) fn load(file: &Path) -> Result<Registry, String> {
    let mut registry = Registry::load(file)?;
    let imported = Registry::load(&imported_path(file))?;
    for device in imported.devices {
        if !registry.devices.iter().any(|manual| manual.id == device.id) {
            registry.devices.push(device);
        }
    }
    if registry.devices.len() > MAX_DEVICES {
        return Err(format!(
            "more than {MAX_DEVICES} devices across Home registries"
        ));
    }
    Ok(registry)
}

fn bindings(catalogue: &Value) -> impl Iterator<Item = VdpProfile> + '_ {
    catalogue["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let profile = VdpProfile {
                id: entry["id"].as_str()?.into(),
                prefix: entry["prefix"].as_str()?.into(),
            };
            profile.home_mapping()?;
            Some(profile)
        })
}

fn mqtt_error(err: String) -> String {
    format!("ERR_HOME_MQTT: {err}")
}

pub(crate) async fn discover(kernel: &dyn Kernel, params: &Value) -> Result<Value, String> {
    let mut filter = json!({});
    if let Some(profile) = params.get("profile") {
        filter["profile"] = profile.clone();
    }
    let catalogue = kernel
        .call("mqtt_device_list", filter, MQTT_TIMEOUT_MS)
        .await
        .map_err(mqtt_error)?;
    let devices = catalogue["devices"]
        .as_array()
        .ok_or("ERR_HOME_MQTT: invalid device list")?;
    let candidates: Vec<_> = devices
        .iter()
        .filter(|device| device["online"] == true)
        .flat_map(|device| {
            bindings(device).filter_map(|profile| {
                if params.get("profile").is_some_and(|id| id != &profile.id) {
                    return None;
                }
                let (kind, member) = profile.home_mapping()?;
                Some(json!({
                    "device_id": device["device_id"],
                    "profile": profile.id, "prefix": profile.prefix,
                    "device_type": kind, "property": profile.member(member),
                }))
            })
        })
        .collect();
    Ok(json!({"candidates": candidates}))
}

pub(crate) async fn import(
    kernel: &dyn Kernel,
    file: &Path,
    params: &Value,
) -> Result<Value, String> {
    let required = |key: &str| {
        params[key]
            .as_str()
            .ok_or_else(|| format!("ERR_HOME_BAD_PARAMS: {key} must be a string"))
    };
    let id = required("id")?;
    let device_id = required("device_id")?;
    let profile = VdpProfile {
        id: required("profile")?.into(),
        prefix: required("prefix")?.into(),
    };
    let (device_type, member) = profile
        .home_mapping()
        .ok_or("ERR_HOME_UNSUPPORTED: unknown Home VDP profile")?;
    let property = profile.member(member);
    let mut record = json!({
        "id": id, "kind": "vdp", "device_id": device_id, "property": property,
        "device_type": device_type, "dimmable": device_type == "light",
        "profile": {"id":profile.id,"prefix":profile.prefix},
    });
    for key in ["name", "room", "aliases"] {
        if let Some(value) = params.get(key) {
            record[key] = value.clone();
        }
    }
    let parsed =
        registry::parse_device(&record).map_err(|e| format!("ERR_HOME_BAD_PARAMS: {e}"))?;
    let info = kernel
        .call(
            "mqtt_device_info",
            json!({"device_id":device_id}),
            MQTT_TIMEOUT_MS,
        )
        .await
        .map_err(mqtt_error)?;
    if info["device_id"] != device_id
        || info["online"] != true
        || !bindings(&info["capabilities"]).any(|binding| binding == profile)
    {
        return Err(
            "ERR_HOME_DEVICE: the selected online device no longer advertises that profile".into(),
        );
    }
    let created = save(file, &parsed, record).map_err(|e| format!("ERR_HOME_IMPORT: {e}"))?;
    Ok(json!({"created":created, "device":parsed.summary()}))
}

fn save(file: &Path, device: &registry::Device, record: Value) -> Result<bool, String> {
    let target = imported_path(file);
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let lock =
        private_file(&target.with_extension("import.lock"), false).map_err(|e| e.to_string())?;
    lock.try_lock()
        .map_err(|e| format!("could not lock imports: {e}"))?;

    let manual = Registry::load(file)?;
    if manual
        .devices
        .iter()
        .any(|entry| entry.id == device.id || entry.vdp_property() == device.vdp_property())
    {
        return Err("the ID or property is already configured in the operator's registry".into());
    }
    let existing = Registry::load(&target)?;
    if let Some(found) = existing
        .devices
        .iter()
        .find(|entry| entry.id == device.id || entry.vdp_property() == device.vdp_property())
    {
        return if found == device {
            Ok(false)
        } else {
            Err("the ID or property is already imported".into())
        };
    }
    if manual.devices.len() + existing.devices.len() >= MAX_DEVICES {
        return Err(format!("Home already has {MAX_DEVICES} devices"));
    }
    let mut document = match Registry::read_file(&target)? {
        Some(text) => serde_json::from_str(&text).map_err(|e| e.to_string())?,
        None => json!({"devices":[]}),
    };
    document["devices"]
        .as_array_mut()
        .ok_or("invalid import file")?
        .push(record);
    let data = serde_json::to_vec_pretty(&document).map_err(|e| e.to_string())?;
    if data.len() > 256 * 1024 {
        return Err("import file would exceed 256 KiB".into());
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|err| err.to_string())?
        .as_nanos();
    let temp = target.with_extension(format!("import-{}-{nonce}.tmp", std::process::id()));
    let mut output = private_file(&temp, true).map_err(|e| e.to_string())?;
    let result = output
        .write_all(&data)
        .and_then(|()| output.sync_all())
        .and_then(|()| fs::rename(&temp, &target));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|e| e.to_string())?;
    Ok(true)
}

fn private_file(path: &Path, exclusive: bool) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(!exclusive)
        .create_new(exclusive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}
