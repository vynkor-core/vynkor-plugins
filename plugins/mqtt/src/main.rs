//! MQTT plugin for Vynkor
//!
//! Provides MQTT connectivity for ESP devices and other IoT hardware.
//! Supports the Vynkor Device Protocol (VDP) for device communication.

use mqtt_plugin::MqttPlugin;
use vynkor_sdk::VynkorClient;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    tracing::info!("MQTT plugin starting");
    let client = VynkorClient::connect_from_env().await?;
    mqtt_plugin::server::serve(client, MqttPlugin::new()).await?;
    Ok(())
}
