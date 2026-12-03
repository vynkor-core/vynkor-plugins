# Changelog

## 0.1.0

- New plugin, merging the unreleased `wifi` and `bluetooth` plugins (PLANS MRG-02).
  Action names are unchanged; env vars are now `CONNECTIVITY_PLUGIN_WIFI_INTERFACE`
  and `CONNECTIVITY_PLUGIN_BT_ADAPTER`.
- `connectivity_status`: Wi-Fi and Bluetooth state in one call.
- Each backend is optional: a machine without NetworkManager or BlueZ still gets the other half.
