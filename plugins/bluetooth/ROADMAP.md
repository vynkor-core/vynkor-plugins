# bluetooth — roadmap

## Shipped (0.1.0)

- BlueZ status, devices, scan, connect, disconnect, pair and trust, forget, power.

## Open

- **Audio profile select** (A2DP vs HFP) through PipeWire/WirePlumber,
  which own it now. BlueZ alone cannot do it.
- **Pairing agent.** Register an `org.bluez.Agent1` so devices that need a
  passkey can pair, with the passkey confirmed by the user rather than
  the agent.
- **Events.** `plugin.bluetooth.connected` / `.disconnected` from
  PropertiesChanged.
- **Verification.** Live runs through the kernel are still pending until
  a kernel with protocol 1.8 ships. The D-Bus layer was checked against a
  live BlueZ: status, devices, a 4 s scan and an unknown-name error.
