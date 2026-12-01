# wifi — roadmap

## Shipped (0.1.0)

- NetworkManager over D-Bus: status, scan (fresh rescan), saved profiles,
  connect (saved or open), disconnect, forget, radio. No passphrase ever
  passes through the plugin.

## Open

- **Adding secured networks** without handing the PSK to the agent: an NM
  secret agent that prompts the user on the desktop (or the phone app).
- **Events**: `plugin.wifi.connected` / `.disconnected` from NM's
  `StateChanged`, for automations ("left home Wi-Fi").
- **Hotspot** (`AddAndActivateConnection` with mode ap).
- Live verification through the kernel once a kernel with protocol 1.8
  ships. The D-Bus layer was checked read-only against a live NM:
  status, rescan, saved profiles, unknown-SSID error.
