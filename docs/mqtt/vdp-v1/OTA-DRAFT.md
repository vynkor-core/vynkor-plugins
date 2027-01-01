# OTA for VDP: ESP32 draft

The first supported variant is a whole ESP-IDF application image for an ESP32 with
Secure Boot and two OTA slots. The signed image is written to the inactive slot.
Switching the boot partition and rolling back are done by the standard ESP-IDF
bootloader. This variant is meant for boards on which the manufacturer has already
prepared Secure Boot and rollback. It does not apply to loading separate `.py` or
`.mpy` files or to the ESP8266. Trying out Secure Boot or changing eFuses outside
the factory process is not part of this plan.
[ESP-IDF OTA](https://docs.espressif.com/projects/esp-idf/en/stable/esp32/api-reference/system/ota.html) · [Secure Boot v2](https://docs.espressif.com/projects/esp-idf/en/stable/esp32/security/secure-boot-v2.html)

## Two-phase contract

Only a device that supports signed OTA and has a tested rollback may publish such
actions in VDP. The proposed action names are reserved for this specification once
it is accepted.

| Action | Parameters | Result |
|---|---|---|
| `ota_stage` | `release_id` from the manufacturer's catalog configured in advance | Accepted for download. The device checks the image and writes it to the inactive slot |
| `ota_status` | `release_id` | The state of a known operation and the build that is actually running |
| `ota_activate` | `release_id` of the prepared version | Accepted for a trial boot after an explicit confirmation |

`ota_stage` and `ota_activate` are available only after the operator confirms. The
release identifier is not an arbitrary URL. The device allows the image to be
fetched from the configured HTTPS server and checks the server's name and
certificate, the model identifier, the image's compatibility and the version
policy. The signature of the image itself is checked by the standard ESP-IDF
mechanisms with the manufacturer's trusted key. TLS protects the delivery, and the
image signature ties the update to the manufacturer.

The connection check, the reboot and the installation are separate events. The
command response tells that the action was accepted. The final state comes from
`ota_status`, and the device publishes its current build in the ordinary `status`.
If a response is lost, the controller asks for the state of the same `release_id`
and does not start another installation by itself.

## States and recovery

- `downloading`: the download, its size limited by the inactive OTA slot. A
  damaged, unsigned, incompatible or incomplete image leads to `failed`. The
  current slot stays active.
- `ready`: the download and the check are finished. The device keeps the link
  between the release and the slot until a confirmed activation.
- `pending_boot`: the bootloader starts the new image in trial mode. The device
  checks that the configuration can be read, that the outputs are in a safe state,
  and its local diagnostics, before it confirms the build through ESP-IDF.
- `installed` means a confirmed build, `rolled_back` means a return to the previous
  one. The configuration format keeps the previous slot bootable. The watchdog and
  the bootloader limit the trial boot. Losing the connection to the broker does not
  by itself make a working build faulty.
  [ESP-IDF application rollback](https://docs.espressif.com/projects/esp-idf/en/stable/esp32/api-reference/system/ota.html#app-rollback)

The record of an operation contains `release_id`, the slot and the phase. It
survives a restart. Repeating a request for the same phase with the same
`release_id` returns the current state without writing or rebooting again. Parallel
operations for different releases are refused until the active one has finished.

## Conditions for implementation

On a dedicated board, check a real signed image, a wrong model and a wrong
signature, an interrupted download, duplicate commands, a power cut during the write
and during the first boot, a rollback that keeps the settings, and recovery from a
trusted local image. After the trials, agree on the message format and tie it to
separate confirmed actions of Vynkor. The current low-level `mqtt_ota_update` with a
URL does not provide this two-phase contract.
