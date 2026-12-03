# connectivity — roadmap

## Shipped (0.1.0)

- Wi-Fi over NetworkManager: status, scan (fresh rescan), saved profiles,
  connect (saved or open), disconnect, forget, radio. No passphrase ever
  passes through the plugin.
- Bluetooth over BlueZ: status, devices, scan, connect, disconnect, pair and
  trust, forget, power.
- `connectivity_status` over both; each backend optional.

## Open

- **Events**: `plugin.connectivity.wifi_connected` / `wifi_disconnected`
  from NM's `StateChanged`, and Bluetooth device connect/disconnect from
  BlueZ `PropertiesChanged`, for automations ("left home Wi-Fi",
  "headphones connected").
- **Adding secured networks** without handing the PSK to the agent: an NM
  secret agent that prompts the user on the desktop (or the phone app).
- **Bluetooth pairing agent** (`org.bluez.Agent1`) so devices that need a
  passkey can pair, with the passkey confirmed by the user.
- **Audio profile select** (A2DP vs HFP) through PipeWire/WirePlumber.
- **Hotspot** (`AddAndActivateConnection` with mode ap).
