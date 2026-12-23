use crate::error::MqttError;
use crate::MqttPlugin;
use rumqttc::QoS;
use serde_json::{json, Value};
use std::time::Duration;

pub async fn handle_connect(
    plugin: &mut MqttPlugin,
    params_json: &[u8],
) -> Result<Value, MqttError> {
    let params: Value =
        serde_json::from_slice(params_json).map_err(|e| MqttError::InvalidParams(e.to_string()))?;

    let broker_host = params["broker_host"]
        .as_str()
        .ok_or_else(|| MqttError::InvalidParams("broker_host is required".into()))?;
    let broker_port = params["broker_port"].as_u64().unwrap_or(1883) as u16;
    let client_id = params["client_id"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| {
            // A fixed id makes two plugin instances fight over one broker session.
            format!("vynkor-mqtt-{}", uuid::Uuid::new_v4().simple())
        });
    let username = params["username"].as_str();
    let mut password = params["password"].as_str().map(String::from);
    if let Some(name) = params["password_secret"].as_str() {
        if password.is_some() {
            return Err(MqttError::InvalidParams(
                "give password or password_secret, not both".into(),
            ));
        }
        let rpc = plugin.rpc.as_ref().ok_or_else(|| {
            MqttError::InvalidParams("password_secret needs the kernel (secrets plugin)".into())
        })?;
        password = Some(
            crate::credentials::named_secret(rpc, name)
                .await
                .map_err(MqttError::InvalidParams)?,
        );
    }
    let keepalive = params["keepalive_secs"].as_u64().unwrap_or(60) as u16;
    let tls = tls_config(&params)?;

    // Close the previous session first: with an explicit client_id the old
    // and new connection would otherwise keep kicking each other off.
    plugin.disconnect().await;
    for device in plugin.registry().devices.values_mut() {
        device.capabilities = None;
    }

    let (client, messages) = crate::client::MqttClient::connect(
        broker_host,
        broker_port,
        &client_id,
        username,
        password.as_deref(),
        keepalive,
        tls,
    )
    .await?;

    let (host, port) = client.broker_info();
    plugin.start_consumer(messages);

    for topic in [
        "vynkor/+/status",
        "vynkor/+/telemetry",
        "vynkor/+/capabilities",
    ] {
        if let Err(e) = client.subscribe(topic, QoS::AtMostOnce).await {
            tracing::warn!("failed to subscribe to {topic}: {e}");
        }
    }
    for (topic, qos, _) in plugin.stream_manager.subscriptions().await {
        if let Err(e) = client.subscribe(&topic, qos).await {
            tracing::warn!("failed to restore subscription to {topic}: {e}");
        }
    }

    let connected = client.is_connected();
    let last_error = client.last_error();
    plugin.client = Some(client);
    if connected {
        tracing::info!("Connected to MQTT broker {host}:{port}");
    } else {
        tracing::warn!("MQTT broker {host}:{port} not reachable yet; retrying in background");
    }

    Ok(json!({
        "connected": connected,
        "broker": format!("{host}:{port}"),
        "last_error": last_error,
    }))
}

/// TLS from the top-level `tls` / `ca_cert_path` / `client_cert_path` /
/// `client_key_path` fields (the manifest's shape), or the older nested
/// `tls: {...}` object. Any path implies TLS; `tls: true` alone uses the
/// public web PKI roots. A client cert needs its key and vice versa.
pub(crate) fn tls_config(params: &Value) -> Result<Option<crate::client::TlsConfig>, MqttError> {
    let src = if params["tls"].is_object() {
        &params["tls"]
    } else {
        params
    };
    let path = |k: &str| -> Result<Option<String>, MqttError> {
        match &src[k] {
            Value::Null => Ok(None),
            Value::String(s) if !s.trim().is_empty() => Ok(Some(s.clone())),
            _ => Err(MqttError::InvalidParams(format!(
                "{k} must be a non-empty path"
            ))),
        }
    };
    let cfg = crate::client::TlsConfig {
        ca_cert_path: path("ca_cert_path")?,
        client_cert_path: path("client_cert_path")?,
        client_key_path: path("client_key_path")?,
    };
    if cfg.client_cert_path.is_some() != cfg.client_key_path.is_some() {
        return Err(MqttError::InvalidParams(
            "client_cert_path and client_key_path go together".into(),
        ));
    }
    let flag = match &params["tls"] {
        Value::Bool(b) => *b,
        Value::Object(_) => true,
        Value::Null => false,
        _ => return Err(MqttError::InvalidParams("tls must be a boolean".into())),
    };
    let any_path = cfg.ca_cert_path.is_some()
        || cfg.client_cert_path.is_some()
        || cfg.client_key_path.is_some();
    Ok((flag || any_path).then_some(cfg))
}

pub async fn handle_disconnect(
    plugin: &mut MqttPlugin,
    _params_json: &[u8],
) -> Result<Value, MqttError> {
    if plugin.client.is_some() {
        plugin.disconnect().await;
        tracing::info!("Disconnected from MQTT broker");
    }
    Ok(json!({ "disconnected": true }))
}

pub async fn handle_publish(
    plugin: &mut MqttPlugin,
    params_json: &[u8],
) -> Result<Value, MqttError> {
    let params: Value =
        serde_json::from_slice(params_json).map_err(|e| MqttError::InvalidParams(e.to_string()))?;

    let topic = params["topic"]
        .as_str()
        .ok_or_else(|| MqttError::InvalidParams("topic is required".into()))?;
    let payload_str = params["payload"]
        .as_str()
        .ok_or_else(|| MqttError::InvalidParams("payload is required".into()))?;

    let qos = match params["qos"].as_u64().unwrap_or(0) {
        0 => QoS::AtMostOnce,
        1 => QoS::AtLeastOnce,
        2 => QoS::ExactlyOnce,
        _ => QoS::AtMostOnce,
    };
    let retain = params["retain"].as_bool().unwrap_or(false);
    let encoding = params["encoding"].as_str().unwrap_or("utf8");

    let payload = match encoding {
        "utf8" => payload_str.as_bytes().to_vec(),
        "base64" => base64::Engine::decode(&base64::engine::general_purpose::STANDARD, payload_str)
            .map_err(|e| MqttError::InvalidParams(format!("invalid base64: {e}")))?,
        other => {
            return Err(MqttError::InvalidParams(format!(
                "unsupported encoding '{other}': expected utf8 or base64"
            )))
        }
    };

    let client = plugin.client.as_ref().ok_or(MqttError::NotConnected)?;

    client.publish(topic, payload, qos, retain).await?;
    plugin.messages_sent += 1;

    Ok(json!({
        "published": true,
        "message_id": plugin.messages_sent
    }))
}

pub async fn handle_subscribe(
    plugin: &mut MqttPlugin,
    params_json: &[u8],
) -> Result<Value, MqttError> {
    let params: Value =
        serde_json::from_slice(params_json).map_err(|e| MqttError::InvalidParams(e.to_string()))?;

    let topic = params["topic"]
        .as_str()
        .ok_or_else(|| MqttError::InvalidParams("topic is required".into()))?;
    let qos = match params["qos"].as_u64().unwrap_or(0) {
        0 => QoS::AtMostOnce,
        1 => QoS::AtLeastOnce,
        2 => QoS::ExactlyOnce,
        _ => QoS::AtMostOnce,
    };

    let client = plugin.client.as_ref().ok_or(MqttError::NotConnected)?;

    let stream = params["stream"].as_bool().unwrap_or(true);
    let mut rx = plugin
        .stream_manager
        .add_subscription(topic, qos, stream)
        .await;
    if let Err(error) = client.subscribe(topic, qos).await {
        plugin.stream_manager.remove_subscription(topic).await;
        return Err(error);
    }
    let events = plugin.events.clone();
    let filter = topic.to_string();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let size = msg.payload.len();
            let mut ev = json!({
                "topic": msg.topic,
                "subscription": filter,
                "size": size,
                "retained": msg.retained,
                "received_at_ms": msg.received_at_ms,
            });
            if size <= crate::MAX_LAST_PAYLOAD {
                let (payload, encoding) = crate::encode_payload(&msg.payload);
                ev["payload"] = json!(payload);
                ev["encoding"] = json!(encoding);
            } else {
                ev["truncated"] = json!(true);
            }
            events.emit("message", ev);
        }
    });

    Ok(json!({
        "subscribed": true,
        "subscription_id": topic,
        "stream": stream,
    }))
}

pub async fn handle_unsubscribe(
    plugin: &mut MqttPlugin,
    params_json: &[u8],
) -> Result<Value, MqttError> {
    let params: Value =
        serde_json::from_slice(params_json).map_err(|e| MqttError::InvalidParams(e.to_string()))?;

    let topic = params["topic"]
        .as_str()
        .ok_or_else(|| MqttError::InvalidParams("topic is required".into()))?;

    let client = plugin.client.as_ref().ok_or(MqttError::NotConnected)?;

    client.unsubscribe(topic).await?;
    plugin.stream_manager.remove_subscription(topic).await;

    Ok(json!({ "unsubscribed": true }))
}

pub async fn handle_status(plugin: &MqttPlugin, _params_json: &[u8]) -> Result<Value, MqttError> {
    let connected = plugin.client.as_ref().is_some_and(|c| c.is_connected());
    let broker = plugin
        .client
        .as_ref()
        .map(|c| {
            let (host, port) = c.broker_info();
            format!("{host}:{port}")
        })
        .unwrap_or_default();
    let uptime_ms = plugin.start_instant.elapsed().as_millis() as u64;
    let (subscriptions, streaming_topics) = {
        let configured = plugin.stream_manager.subscriptions().await;
        let all: Vec<_> = configured
            .iter()
            .map(|(topic, _, _)| topic.clone())
            .collect();
        let streaming: Vec<_> = configured
            .into_iter()
            .filter_map(|(topic, _, enabled)| enabled.then_some(topic))
            .collect();
        (all, streaming)
    };
    let last_error = plugin.client.as_ref().and_then(|c| c.last_error());

    Ok(json!({
        "connected": connected,
        "broker": broker,
        "last_error": last_error,
        "uptime_ms": uptime_ms,
        "subscriptions": subscriptions,
        "streaming_topics": streaming_topics,
        "messages_sent": plugin.messages_sent,
        "messages_received": plugin.registry().messages_received,
        "events_enabled": plugin.events.enabled(),
        "events_sent": plugin.events.counters().0,
        "events_dropped": plugin.events.counters().1,
    }))
}

/// The last message seen on one exact topic (any topic this plugin is
/// subscribed to), optionally only if newer than `newer_than_ms`.
pub async fn handle_last_message(
    plugin: &MqttPlugin,
    params_json: &[u8],
) -> Result<Value, MqttError> {
    let params: Value =
        serde_json::from_slice(params_json).map_err(|e| MqttError::InvalidParams(e.to_string()))?;
    let topic = params["topic"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| MqttError::InvalidParams("topic is required".into()))?;
    if topic.contains(['+', '#']) {
        return Err(MqttError::InvalidParams(
            "topic must be exact, without + or # wildcards".into(),
        ));
    }
    let newer_than = match &params["newer_than_ms"] {
        Value::Null => 0,
        v => v
            .as_u64()
            .ok_or_else(|| MqttError::InvalidParams("newer_than_ms must be an integer".into()))?,
    };
    let reg = plugin.registry();
    let Some(m) = reg
        .last
        .get(topic)
        .filter(|m| m.received_at_ms > newer_than)
    else {
        return Ok(json!({ "found": false, "topic": topic }));
    };
    let mut out = json!({
        "found": true,
        "topic": topic,
        "received_at_ms": m.received_at_ms,
        "retained": m.retained,
        "size": m.size,
    });
    match &m.payload {
        Some(bytes) => {
            let (payload, encoding) = crate::encode_payload(bytes);
            out["payload"] = json!(payload);
            out["encoding"] = json!(encoding);
        }
        None => out["truncated"] = json!(true),
    }
    Ok(out)
}

pub async fn handle_device_list(
    plugin: &MqttPlugin,
    params_json: &[u8],
) -> Result<Value, MqttError> {
    let params: Value = if params_json.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(params_json).map_err(|e| MqttError::InvalidParams(e.to_string()))?
    };
    let profile = params
        .get("profile")
        .map(|value| {
            value
                .as_str()
                .filter(|id| crate::vdp::valid_name(id))
                .ok_or_else(|| MqttError::InvalidParams("profile must be a VDP profile ID".into()))
        })
        .transpose()?;
    let registry = plugin.registry();
    let devices: Vec<Value> = registry
        .devices
        .iter()
        .filter_map(|(id, info)| {
            let profiles = info
                .capabilities
                .as_ref()
                .map_or(&[][..], |d| d.profiles.as_slice());
            if profile.is_some_and(|id| !profiles.iter().any(|profile| profile.id == id)) {
                return None;
            }
            Some(json!({
                "device_id": id,
                "device_type": info.device_type,
                "online": info.online,
                "last_seen": info.last_seen,
                "firmware": info.firmware,
                "has_descriptor": info.capabilities.is_some(),
                "profiles": profiles,
            }))
        })
        .collect();

    Ok(json!({ "devices": devices }))
}

pub async fn handle_device_info(
    plugin: &MqttPlugin,
    params_json: &[u8],
) -> Result<Value, MqttError> {
    let params: Value =
        serde_json::from_slice(params_json).map_err(|e| MqttError::InvalidParams(e.to_string()))?;

    let device_id = params["device_id"]
        .as_str()
        .ok_or_else(|| MqttError::InvalidParams("device_id is required".into()))?;

    let registry = plugin.registry();
    let info = registry
        .devices
        .get(device_id)
        .ok_or_else(|| MqttError::DeviceNotFound(device_id.to_string()))?;

    Ok(json!({
        "device_id": device_id,
        "device_type": info.device_type,
        "online": info.online,
        "last_seen": info.last_seen,
        "firmware": info.firmware,
        "ip": info.ip,
        "wifi_rssi": info.wifi_rssi,
        "uptime_s": info.uptime_s,
        "capabilities": info.capabilities,
    }))
}

pub async fn handle_property(
    plugin: &mut MqttPlugin,
    raw: &[u8],
    write: bool,
) -> Result<Value, MqttError> {
    let request: Value =
        serde_json::from_slice(raw).map_err(|e| MqttError::InvalidParams(e.to_string()))?;
    let timeout_ms = request["timeout_ms"].as_u64().unwrap_or(5000);
    let device_id = topic_device_id(&request)?;
    let command = if write {
        "set_property"
    } else {
        "get_property"
    };
    property_command(plugin, device_id, command, &request, timeout_ms, !write).await
}

async fn property_command(
    plugin: &mut MqttPlugin,
    device_id: &str,
    command: &str,
    request: &Value,
    timeout_ms: u64,
    enforce_allowlist: bool,
) -> Result<Value, MqttError> {
    let write = command == "set_property";
    let toggle = command == "toggle_property";
    let name = request["name"]
        .as_str()
        .filter(|name| crate::vdp::valid_name(name))
        .ok_or_else(|| MqttError::InvalidParams("a valid VDP property name is required".into()))?;
    let property = {
        let registry = plugin.registry();
        let device = registry
            .devices
            .get(device_id)
            .ok_or_else(|| MqttError::DeviceNotFound(device_id.into()))?;
        let descriptor = device.capabilities.as_ref().ok_or_else(|| {
            MqttError::NotAllowed("device has no VDP capabilities descriptor".into())
        })?;
        if !descriptor.advertises(command) {
            return Err(MqttError::NotAllowed(format!(
                "device does not advertise {command}"
            )));
        }
        descriptor.property(name).cloned().ok_or_else(|| {
            MqttError::InvalidParams("property is not advertised by the device".into())
        })?
    };
    if (write || toggle) && property.access != crate::vdp::Access::ReadWrite {
        return Err(MqttError::NotAllowed("VDP property is read-only".into()));
    }
    if toggle
        && (property.value_type != crate::vdp::ValueType::Boolean || request.get("value").is_some())
    {
        return Err(MqttError::InvalidParams(
            "toggle_property requires a writable boolean and no value".into(),
        ));
    }
    let params = if write {
        let value = &request["value"];
        if !property.accepts(value) || value.to_string().len() > 2048 {
            return Err(MqttError::InvalidParams(
                "value does not match the advertised property type, range or size".into(),
            ));
        }
        json!({"name": name, "value": value})
    } else {
        json!({"name":name})
    };
    let outcome = send_device_command(
        plugin,
        device_id,
        command,
        params,
        timeout_ms,
        enforce_allowlist,
    )
    .await?;
    if outcome["success"] != true {
        return Ok(outcome);
    }
    let data = &outcome["data"];
    if data["name"] != name
        || !property.accepts(&data["value"])
        || data["value"].to_string().len() > 2048
    {
        return Err(MqttError::Deserialization(
            "device returned a different property or a value outside its descriptor".into(),
        ));
    }
    Ok(outcome)
}

/// `enforce_allowlist` is true for `mqtt_device_command`, which runs without
/// confirmation and so may only send what the allowlist admits; false for
/// `mqtt_device_command_confirmed`, which the agent gates on the user.
/// `device_id` for actions that build `vynkor/{device_id}/...` topics.
///
/// Only `[A-Za-z0-9_.-]{1,64}`: a `/` would address another device's topic
/// (the allowlist matched one id, the command lands under another), and
/// `+`/`#` would turn the response subscription into a wildcard.
fn topic_device_id(params: &Value) -> Result<&str, MqttError> {
    let id = params["device_id"]
        .as_str()
        .ok_or_else(|| MqttError::InvalidParams("device_id is required".into()))?;
    if !crate::vdp::valid_name(id) {
        return Err(MqttError::InvalidParams(format!(
            "device_id {id:?} must be 1-64 chars of A-Z a-z 0-9 _ . -"
        )));
    }
    Ok(id)
}

pub async fn handle_device_command(
    plugin: &mut MqttPlugin,
    params_json: &[u8],
    enforce_allowlist: bool,
) -> Result<Value, MqttError> {
    let params: Value =
        serde_json::from_slice(params_json).map_err(|e| MqttError::InvalidParams(e.to_string()))?;

    let device_id = topic_device_id(&params)?;
    let command = params["command"]
        .as_str()
        .ok_or_else(|| MqttError::InvalidParams("command is required".into()))?;
    let cmd_params = params.get("params").cloned().unwrap_or(json!({}));
    let timeout_ms = params["timeout_ms"].as_u64().unwrap_or(5000);

    if matches!(command, "get_property" | "set_property" | "toggle_property") {
        return property_command(
            plugin,
            device_id,
            command,
            &cmd_params,
            timeout_ms,
            enforce_allowlist,
        )
        .await;
    }
    send_device_command(
        plugin,
        device_id,
        command,
        cmd_params,
        timeout_ms,
        enforce_allowlist,
    )
    .await
}

async fn send_device_command(
    plugin: &mut MqttPlugin,
    device_id: &str,
    command: &str,
    cmd_params: Value,
    timeout_ms: u64,
    enforce_allowlist: bool,
) -> Result<Value, MqttError> {
    if enforce_allowlist
        && !plugin
            .command_policy
            .allows(device_id, command, &cmd_params)
    {
        return Err(MqttError::NotAllowed(format!(
            "'{command}' on '{device_id}' is not in {}; \
             use mqtt_device_command_confirmed, which asks the user first",
            crate::policy::ENV
        )));
    }

    let client = plugin.client.as_ref().ok_or(MqttError::NotConnected)?;
    {
        let registry = plugin.registry();
        let descriptor = registry
            .devices
            .get(device_id)
            .and_then(|device| device.capabilities.as_ref())
            .filter(|descriptor| descriptor.advertises(command))
            .ok_or_else(|| {
                MqttError::NotAllowed(format!("device {device_id} does not advertise {command}"))
            })?;
        if descriptor.is_profile_command(command)
            && !cmd_params
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
        {
            return Err(MqttError::InvalidParams(format!(
                "profile command {command} takes no parameters"
            )));
        }
    }

    let msg_id = uuid::Uuid::new_v4().to_string();
    let request_topic = format!("vynkor/{device_id}/command");
    let response_topic = format!("vynkor/{device_id}/response");

    let command_msg = json!({
        "v": 1,
        "command": command,
        "msg_id": msg_id,
        "params": cmd_params,
        "timeout_ms": timeout_ms
    });

    let payload =
        serde_json::to_vec(&command_msg).map_err(|e| MqttError::Serialization(e.to_string()))?;

    let timeout = Duration::from_millis(timeout_ms);
    match client
        .request(
            &request_topic,
            &response_topic,
            payload,
            timeout,
            Some(&msg_id),
        )
        .await
    {
        Ok(response) => {
            plugin.messages_sent += 1;
            plugin.registry().messages_received += 1;

            let (resp_json, error_code) = parse_device_response(&response.payload)?;
            let error_message = resp_json["error"].as_str().unwrap_or_default();

            Ok(json!({
                "success": error_code == 0,
                "msg_id": msg_id,
                "data": resp_json.get("data").cloned().unwrap_or(json!({})),
                "error_code": error_code,
                "error_message": error_message,
                "execution_ms": resp_json.get("execution_ms").cloned().unwrap_or(json!(null)),
            }))
        }
        Err(MqttError::Timeout) => {
            plugin.messages_sent += 1;
            Ok(json!({
                "success": false,
                "msg_id": msg_id,
                "error": "timeout waiting for device response",
                "timeout_ms": timeout_ms,
            }))
        }
        Err(e) => Err(e),
    }
}

fn parse_device_response(payload: &[u8]) -> Result<(Value, i64), MqttError> {
    let response: Value = serde_json::from_slice(payload)
        .map_err(|e| MqttError::Deserialization(format!("device response: {e}")))?;
    if response["v"].as_u64() != Some(1) {
        return Err(MqttError::Deserialization(
            "device response requires VDP version 1".into(),
        ));
    }
    let code = response["error_code"].as_i64().ok_or_else(|| {
        MqttError::Deserialization("device response requires an integer error_code".into())
    })?;
    Ok((response, code))
}

pub async fn handle_device_telemetry(
    plugin: &MqttPlugin,
    params_json: &[u8],
) -> Result<Value, MqttError> {
    let params: Value =
        serde_json::from_slice(params_json).map_err(|e| MqttError::InvalidParams(e.to_string()))?;

    let device_id = params["device_id"]
        .as_str()
        .ok_or_else(|| MqttError::InvalidParams("device_id is required".into()))?;

    let stream = params["stream"].as_str();
    let since = params["since"].as_u64().unwrap_or(0);
    let until = params["until"].as_u64().unwrap_or(u64::MAX);
    if since > until {
        return Err(MqttError::InvalidParams(
            "since must be no later than until".into(),
        ));
    }
    let limit = params["limit"].as_u64().unwrap_or(100).clamp(1, 1000) as usize;
    let reg = plugin.registry();
    let property = match params["property"].as_str() {
        Some(name) => Some(
            reg.devices
                .get(device_id)
                .and_then(|dev| dev.capabilities.as_ref())
                .and_then(|d| d.property(name))
                .filter(|p| p.telemetry.is_some())
                .ok_or_else(|| {
                    MqttError::InvalidParams(
                        "device has no telemetry binding for that property".into(),
                    )
                })?,
        ),
        None => None,
    };
    let mut matching: Vec<_> = reg
        .telemetry
        .iter()
        .filter(|(t, _)| t.device_id == device_id)
        .filter(|(t, _)| stream.is_none_or(|s| t.stream == s))
        .filter(|(t, _)| (since..=until).contains(&t.timestamp))
        .filter(|(t, _)| property.is_none_or(|p| p.sample(&t.stream, &t.data).is_some()))
        .collect();
    matching.sort_by_key(|(point, _)| point.timestamp);
    let mut bytes = 0;
    let mut truncated = false;
    let mut telemetry = Vec::new();
    for (point, size) in matching.into_iter().rev().take(limit) {
        bytes += size;
        if bytes > 256 * 1024 {
            truncated = true;
            break;
        }
        let mut sample = json!({"timestamp": point.timestamp, "stream": point.stream});
        if let Some(value) = property.and_then(|p| p.sample(&point.stream, &point.data)) {
            sample["value"] = value.clone();
        } else {
            sample["data"] = point.data.clone();
        }
        telemetry.push(sample);
    }
    telemetry.reverse();

    Ok(json!({
        "device_id": device_id,
        "telemetry": telemetry,
        "property": property,
        "truncated": truncated,
    }))
}

pub async fn handle_ota_update(
    plugin: &mut MqttPlugin,
    params_json: &[u8],
) -> Result<Value, MqttError> {
    let params: Value =
        serde_json::from_slice(params_json).map_err(|e| MqttError::InvalidParams(e.to_string()))?;

    let device_id = topic_device_id(&params)?;
    let firmware_url = params["firmware_url"]
        .as_str()
        .ok_or_else(|| MqttError::InvalidParams("firmware_url is required".into()))?;

    let msg_id = uuid::Uuid::new_v4().to_string();
    let request_topic = format!("vynkor/{device_id}/command");
    let response_topic = format!("vynkor/{device_id}/response");

    let command_msg = json!({
        "v": 1,
        "command": "ota_update",
        "msg_id": msg_id,
        "params": { "url": firmware_url }
    });

    let payload =
        serde_json::to_vec(&command_msg).map_err(|e| MqttError::Serialization(e.to_string()))?;

    let client = plugin.client.as_ref().ok_or(MqttError::NotConnected)?;

    match client
        .request(
            &request_topic,
            &response_topic,
            payload,
            Duration::from_secs(30),
            Some(&msg_id),
        )
        .await
    {
        Ok(response) => {
            let (resp_json, error_code) = parse_device_response(&response.payload)?;
            Ok(json!({
                "started": error_code == 0,
                "status": if error_code == 0 { "accepted" } else { "rejected" },
                "ota_id": msg_id,
                "device_ack": resp_json,
            }))
        }
        Err(MqttError::Timeout) => Ok(json!({
            "started": false,
            "status": "unknown",
            "ota_id": msg_id,
            "device_ack": "timeout waiting for device acknowledgement",
        })),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MqttPlugin;

    #[test]
    fn device_response_requires_a_numeric_result() {
        assert!(parse_device_response(br#"{"msg_id":"example"}"#).is_err());
        assert!(parse_device_response(br#"{"v":1,"error_code":"0"}"#).is_err());
        assert_eq!(
            parse_device_response(br#"{"v":1,"error_code":0}"#)
                .unwrap()
                .1,
            0
        );
        assert_eq!(
            parse_device_response(br#"{"v":1,"error_code":4}"#)
                .unwrap()
                .1,
            4
        );
    }

    #[test]
    fn test_parse_connect_params() {
        let params = json!({
            "broker_host": "mqtt.local",
            "broker_port": 1883,
            "client_id": "test-client"
        });
        let params_json = serde_json::to_vec(&params).unwrap();
        let parsed: Value = serde_json::from_slice(&params_json).unwrap();
        assert_eq!(parsed["broker_host"].as_str().unwrap(), "mqtt.local");
        assert_eq!(parsed["broker_port"].as_u64().unwrap(), 1883);
    }

    #[test]
    fn test_parse_publish_params() {
        let params = json!({
            "topic": "test/topic",
            "payload": "hello",
            "qos": 1,
            "retain": false
        });
        let params_json = serde_json::to_vec(&params).unwrap();
        let parsed: Value = serde_json::from_slice(&params_json).unwrap();
        assert_eq!(parsed["topic"].as_str().unwrap(), "test/topic");
        assert_eq!(parsed["payload"].as_str().unwrap(), "hello");
    }

    #[test]
    fn test_parse_subscribe_params() {
        let params = json!({
            "topic": "vynkor/+/telemetry",
            "qos": 1
        });
        let params_json = serde_json::to_vec(&params).unwrap();
        let parsed: Value = serde_json::from_slice(&params_json).unwrap();
        assert_eq!(parsed["topic"].as_str().unwrap(), "vynkor/+/telemetry");
    }

    #[test]
    fn test_parse_command_params() {
        let params = json!({
            "device_id": "esp-kitchen",
            "command": "set_relay",
            "params": { "pin": 5, "state": true },
            "timeout_ms": 5000
        });
        let params_json = serde_json::to_vec(&params).unwrap();
        let parsed: Value = serde_json::from_slice(&params_json).unwrap();
        assert_eq!(parsed["device_id"].as_str().unwrap(), "esp-kitchen");
        assert_eq!(parsed["command"].as_str().unwrap(), "set_relay");
    }

    #[tokio::test]
    async fn test_handle_status_without_connection() {
        let plugin = MqttPlugin::new();
        let params = json!({});
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_status(&plugin, &params_json).await;
        assert!(result.is_ok());
        let status = result.unwrap();
        assert!(!status["connected"].as_bool().unwrap());
        assert_eq!(status["messages_sent"].as_u64().unwrap(), 0);
    }

    #[tokio::test]
    async fn test_handle_connect_invalid_params() {
        let mut plugin = MqttPlugin::new();
        let params = json!({});
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_connect(&mut plugin, &params_json).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            MqttError::InvalidParams(msg) => assert!(msg.contains("broker_host")),
            _ => panic!("Expected InvalidParams error"),
        }
    }

    #[tokio::test]
    async fn test_handle_publish_not_connected() {
        let mut plugin = MqttPlugin::new();
        let params = json!({ "topic": "test/topic", "payload": "hello" });
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_publish(&mut plugin, &params_json).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            MqttError::NotConnected => {}
            _ => panic!("Expected NotConnected error"),
        }
    }

    #[tokio::test]
    async fn test_handle_subscribe_not_connected() {
        let mut plugin = MqttPlugin::new();
        let params = json!({ "topic": "test/topic" });
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_subscribe(&mut plugin, &params_json).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            MqttError::NotConnected => {}
            _ => panic!("Expected NotConnected error"),
        }
    }

    #[tokio::test]
    async fn device_ids_that_would_escape_their_topic_are_rejected() {
        // `*:get_state` is in the default allowlist, so only this check
        // stands between a crafted id and someone else's command topic.
        let mut plugin = MqttPlugin::new();
        for bad in ["a/b", "+", "#", "esp/../x", "", "a\u{0}b", &"x".repeat(65)] {
            let params = json!({"device_id": bad, "command": "get_state"});
            let err = handle_device_command(&mut plugin, params.to_string().as_bytes(), true)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("device_id"), "{bad:?} -> {err}");
            let params = json!({"device_id": bad, "firmware_url": "http://x/fw.bin"});
            let err = handle_ota_update(&mut plugin, params.to_string().as_bytes())
                .await
                .unwrap_err();
            assert!(err.to_string().contains("device_id"), "{bad:?} -> {err}");
        }
    }

    #[tokio::test]
    async fn test_handle_device_command_not_connected() {
        let mut plugin = MqttPlugin::new();
        // ping: allowlisted by default, so the connection check is reached.
        let params = json!({ "device_id": "esp-test", "command": "ping" });
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_device_command(&mut plugin, &params_json, true).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            MqttError::NotConnected => {}
            _ => panic!("Expected NotConnected error"),
        }
    }

    #[tokio::test]
    async fn test_handle_device_command_invalid_params() {
        let mut plugin = MqttPlugin::new();
        let params = json!({});
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_device_command(&mut plugin, &params_json, true).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            MqttError::InvalidParams(msg) => assert!(msg.contains("device_id")),
            _ => panic!("Expected InvalidParams error"),
        }
    }

    #[tokio::test]
    async fn test_handle_device_list_empty() {
        let plugin = MqttPlugin::new();
        let params = json!({});
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_device_list(&plugin, &params_json).await;
        assert!(result.is_ok());
        let devices = result.unwrap();
        assert!(devices["devices"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_handle_device_telemetry_empty() {
        let plugin = MqttPlugin::new();
        let params = json!({ "device_id": "esp-test" });
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_device_telemetry(&plugin, &params_json).await;
        assert!(result.is_ok());
        let telemetry = result.unwrap();
        assert_eq!(telemetry["device_id"].as_str().unwrap(), "esp-test");
        assert!(telemetry["telemetry"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_handle_ota_update_not_connected() {
        let mut plugin = MqttPlugin::new();
        let params =
            json!({ "device_id": "esp-test", "firmware_url": "http://example.com/fw.bin" });
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_ota_update(&mut plugin, &params_json).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            MqttError::NotConnected => {}
            _ => panic!("Expected NotConnected error"),
        }
    }

    #[tokio::test]
    async fn test_handle_ota_update_invalid_params() {
        let mut plugin = MqttPlugin::new();
        let params = json!({});
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_ota_update(&mut plugin, &params_json).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            MqttError::InvalidParams(msg) => assert!(msg.contains("device_id")),
            _ => panic!("Expected InvalidParams error"),
        }
    }

    #[tokio::test]
    async fn test_handle_device_info_not_found() {
        let plugin = MqttPlugin::new();
        let params = json!({ "device_id": "nonexistent" });
        let params_json = serde_json::to_vec(&params).unwrap();
        let result = handle_device_info(&plugin, &params_json).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            MqttError::DeviceNotFound(id) => assert_eq!(id, "nonexistent"),
            _ => panic!("Expected DeviceNotFound error"),
        }
    }

    #[test]
    fn tls_config_shapes() {
        assert!(tls_config(&json!({})).unwrap().is_none());
        let t = tls_config(&json!({"tls": true})).unwrap().unwrap();
        assert!(t.ca_cert_path.is_none());
        let t = tls_config(&json!({"ca_cert_path": "/ca.pem"}))
            .unwrap()
            .unwrap();
        assert_eq!(t.ca_cert_path.as_deref(), Some("/ca.pem"));
        let t = tls_config(&json!({"tls": {"client_cert_path": "/c", "client_key_path": "/k"}}))
            .unwrap()
            .unwrap();
        assert_eq!(t.client_key_path.as_deref(), Some("/k"));
        assert!(tls_config(&json!({"client_cert_path": "/c"})).is_err());
        assert!(tls_config(&json!({"tls": "yes"})).is_err());
        assert!(tls_config(&json!({"tls": false})).unwrap().is_none());
    }

    #[tokio::test]
    async fn telemetry_filters() {
        let plugin = MqttPlugin::new();
        {
            let mut reg = plugin.registry();
            for (ts, stream) in [(10, "a"), (20, "b"), (30, "a"), (40, "a")] {
                reg.telemetry.push(
                    crate::TelemetryPoint {
                        device_id: "d".into(),
                        timestamp: ts,
                        stream: stream.into(),
                        data: json!({"ts": ts}),
                    },
                    crate::unix_secs(),
                );
            }
        }
        let ts = |p: Value| -> Vec<u64> {
            p["telemetry"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["timestamp"].as_u64().unwrap())
                .collect()
        };
        let all = handle_device_telemetry(&plugin, br#"{"device_id":"d"}"#)
            .await
            .unwrap();
        assert_eq!(ts(all), [10, 20, 30, 40]);
        let a = handle_device_telemetry(&plugin, br#"{"device_id":"d","stream":"a","since":20}"#)
            .await
            .unwrap();
        assert_eq!(ts(a), [30, 40]);
        let last = handle_device_telemetry(&plugin, br#"{"device_id":"d","limit":2}"#)
            .await
            .unwrap();
        assert_eq!(ts(last), [30, 40]);
    }

    #[tokio::test]
    async fn typed_history_uses_the_advertised_pointer_before_applying_limit() {
        let plugin = MqttPlugin::new();
        {
            let mut reg = plugin.registry();
            let descriptor =
                include_bytes!("../../../docs/mqtt/vdp-v1/examples/room-controller.json");
            reg.process(&crate::MqttMessage {
                topic: "vynkor/room-controller-72/capabilities".into(),
                payload: descriptor.to_vec(),
                qos: rumqttc::QoS::AtLeastOnce,
                retained: true,
                received_at_ms: crate::unix_millis(),
            });
            let now = crate::unix_secs();
            for (offset, data) in [
                (2, json!({"temperature":23.5})),
                (1, json!({"humidity":50})),
                (0, json!({"temperature":"invalid"})),
            ] {
                reg.telemetry.push(
                    crate::TelemetryPoint {
                        device_id: "room-controller-72".into(),
                        timestamp: now - offset,
                        stream: "air".into(),
                        data,
                    },
                    now,
                );
            }
        }
        let history = handle_device_telemetry(
            &plugin,
            br#"{"device_id":"room-controller-72","property":"air.temperature","limit":1}"#,
        )
        .await
        .unwrap();
        assert_eq!(history["telemetry"].as_array().unwrap().len(), 1);
        assert_eq!(history["telemetry"][0]["value"], 23.5);
    }

    #[tokio::test]
    async fn last_message_params() {
        let plugin = MqttPlugin::new();
        let r = handle_last_message(&plugin, br#"{"topic":"a/b"}"#)
            .await
            .unwrap();
        assert_eq!(r["found"], false);
        assert!(handle_last_message(&plugin, br#"{"topic":"a/#"}"#)
            .await
            .is_err());
        assert!(handle_last_message(&plugin, br#"{}"#).await.is_err());
    }

    #[tokio::test]
    async fn password_secret_needs_kernel_and_excludes_password() {
        let mut plugin = MqttPlugin::new();
        let e = handle_connect(
            &mut plugin,
            br#"{"broker_host":"127.0.0.1","password":"p","password_secret":"MQTT_PLUGIN_X"}"#,
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("not both"), "{e}");
        let e = handle_connect(
            &mut plugin,
            br#"{"broker_host":"127.0.0.1","password_secret":"MQTT_PLUGIN_X"}"#,
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("needs the kernel"), "{e}");
    }

    mod live {
        use super::*;
        use crate::policy::CommandPolicy;
        use crate::test_support::*;

        async fn connected_plugin(port: u16, client_id: &str) -> MqttPlugin {
            let mut plugin = MqttPlugin::new();
            plugin.command_policy =
                CommandPolicy::parse("echo:select_channel:led_d1,*:ping").unwrap();
            let params =
                json!({"broker_host": "127.0.0.1", "broker_port": port, "client_id": client_id});
            let reply = handle_connect(&mut plugin, params.to_string().as_bytes())
                .await
                .expect("connect");
            assert_eq!(reply["connected"], true);
            plugin
        }

        async fn live_broker() -> Option<(Broker, u16)> {
            let port = free_port();
            let Some(broker) = start_broker(port) else {
                eprintln!("mosquitto not installed; skipping live broker test");
                return None;
            };
            assert!(wait_port(port, true).await, "broker did not open its port");
            Some((broker, port))
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn subscribed_messages_become_events_and_last_message() {
            let Some((_broker, port)) = live_broker().await else {
                return;
            };
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            let mut plugin = MqttPlugin::new();
            plugin.events = crate::events::EventSink::new(tx, 100.0);
            let params =
                json!({"broker_host": "127.0.0.1", "broker_port": port, "client_id": "ev-sut"});
            handle_connect(&mut plugin, params.to_string().as_bytes())
                .await
                .unwrap();
            handle_subscribe(&mut plugin, br#"{"topic":"zigbee2mqtt/+"}"#)
                .await
                .unwrap();
            handle_subscribe(&mut plugin, br#"{"topic":"quiet/x","stream":false}"#)
                .await
                .unwrap();
            let before = crate::unix_millis();
            let pubr = handle_publish(
                &mut plugin,
                br#"{"topic":"zigbee2mqtt/lamp","payload":"{\"state\":\"ON\"}"}"#,
            );
            pubr.await.unwrap();
            handle_publish(&mut plugin, br#"{"topic":"quiet/x","payload":"hush"}"#)
                .await
                .unwrap();
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("message event")
                .unwrap();
            assert_eq!(ev.kind, "message");
            assert_eq!(ev.payload["topic"], "zigbee2mqtt/lamp");
            assert_eq!(ev.payload["subscription"], "zigbee2mqtt/+");
            assert_eq!(ev.payload["payload"], r#"{"state":"ON"}"#);
            assert_eq!(ev.payload["retained"], false);
            assert!(ev.payload["received_at_ms"].as_u64().unwrap() >= before);
            let mut quiet = None;
            for _ in 0..50 {
                let r = handle_last_message(&plugin, br#"{"topic":"quiet/x"}"#)
                    .await
                    .unwrap();
                if r["found"] == true {
                    quiet = Some(r);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let quiet = quiet.expect("quiet/x cached");
            assert_eq!(quiet["payload"], "hush");
            assert!(quiet["received_at_ms"].as_u64().unwrap() >= before);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(rx.try_recv().is_err(), "stream:false emits no event");
            let newer = json!({"topic": "quiet/x", "newer_than_ms": quiet["received_at_ms"]});
            let r = handle_last_message(&plugin, newer.to_string().as_bytes())
                .await
                .unwrap();
            assert_eq!(r["found"], false);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn registry_fills_without_any_action_running() {
            let Some((_broker, port)) = live_broker().await else {
                return;
            };
            let plugin = connected_plugin(port, "registry-sut").await;
            let (device, mut ready) = spawn_echo_device(port, "echo");
            ready.recv().await.expect("device ready");
            tokio::time::timeout(Duration::from_secs(3), async {
                while !plugin
                    .registry()
                    .devices
                    .get("echo")
                    .is_some_and(|d| d.capabilities.is_some())
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("echo capabilities");

            device
                .publish(
                    "vynkor/echo/status",
                    rumqttc::QoS::AtLeastOnce,
                    true,
                    r#"{"v":1,"online":true,"firmware_name":"vynkor-gpio"}"#,
                )
                .await
                .unwrap();

            let mut found = false;
            for _ in 0..50 {
                if plugin
                    .registry()
                    .devices
                    .get("echo")
                    .is_some_and(|d| d.online)
                {
                    found = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(
                found,
                "status never reached the registry without an action pumping it"
            );
            let info = handle_device_info(&plugin, br#"{"device_id":"echo"}"#)
                .await
                .unwrap();
            assert_eq!(info["firmware"], "vynkor-gpio");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn reconnecting_with_the_same_client_id_keeps_one_stable_session() {
            let Some((_broker, port)) = live_broker().await else {
                return;
            };
            let mut plugin = connected_plugin(port, "same-id").await;
            let params =
                json!({"broker_host": "127.0.0.1", "broker_port": port, "client_id": "same-id"});
            handle_connect(&mut plugin, params.to_string().as_bytes())
                .await
                .expect("second connect");

            // A leaked first session would take the id back within ~2s,
            // kicking the new one off (and so on, forever).
            for _ in 0..40 {
                let status = handle_status(&plugin, b"{}").await.unwrap();
                assert_eq!(status["connected"], true, "session flapped after reconnect");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let (_device, mut ready) = spawn_echo_device(port, "echo");
            ready.recv().await.expect("device ready");
            tokio::time::timeout(Duration::from_secs(3), async {
                while !plugin
                    .registry()
                    .devices
                    .get("echo")
                    .is_some_and(|d| d.capabilities.is_some())
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("echo capabilities");

            let reply = handle_device_command(
                &mut plugin,
                br#"{"device_id":"echo","command":"ping","timeout_ms":3000}"#,
                true,
            )
            .await
            .unwrap();
            assert_eq!(reply["success"], true, "{reply}");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn allowlist_gates_the_unconfirmed_action_only() {
            let Some((_broker, port)) = live_broker().await else {
                return;
            };
            let mut plugin = connected_plugin(port, "policy-sut").await;
            let (_device, mut ready) = spawn_echo_device(port, "echo");
            ready.recv().await.expect("device ready");
            tokio::time::timeout(Duration::from_secs(3), async {
                while !plugin
                    .registry()
                    .devices
                    .get("echo")
                    .is_some_and(|d| d.capabilities.is_some())
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("echo capabilities");

            let allowed = handle_device_command(
                &mut plugin,
                br#"{"device_id":"echo","command":"select_channel","params":{"name":"led_d1","value":1},"timeout_ms":3000}"#,
                true,
            )
            .await
            .unwrap();
            assert_eq!(allowed["success"], true, "{allowed}");

            let sent_before = plugin.messages_sent;
            let refused = handle_device_command(
                &mut plugin,
                br#"{"device_id":"echo","command":"select_channel","params":{"name":"relay","value":1}}"#,
                true,
            )
            .await;
            match refused {
                Err(MqttError::NotAllowed(msg)) => {
                    assert!(msg.contains("mqtt_device_command_confirmed"), "{msg}")
                }
                other => panic!("expected NotAllowed, got {other:?}"),
            }
            assert_eq!(
                plugin.messages_sent, sent_before,
                "a refused command was published"
            );

            let confirmed = handle_device_command(
                &mut plugin,
                br#"{"device_id":"echo","command":"select_channel","params":{"name":"relay","value":1},"timeout_ms":3000}"#,
                false,
            )
            .await
            .unwrap();
            assert_eq!(confirmed["success"], true, "{confirmed}");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn disconnect_reports_disconnected() {
            let Some((_broker, port)) = live_broker().await else {
                return;
            };
            let mut plugin = connected_plugin(port, "disc-sut").await;
            handle_disconnect(&mut plugin, b"{}").await.unwrap();
            let status = handle_status(&plugin, b"{}").await.unwrap();
            assert_eq!(status["connected"], false);
            assert!(matches!(
                handle_publish(&mut plugin, br#"{"topic":"t","payload":"p"}"#).await,
                Err(MqttError::NotConnected)
            ));
        }
    }
}
