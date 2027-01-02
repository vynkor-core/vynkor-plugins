# Common device profiles of VDP JSON 1

A firmware declares common profiles in `capabilities.profiles`. A profile fixes the
names of properties and actions, their types, access, units and meaning. The device
description itself still lists the concrete properties, commands and telemetry
bindings.

```json
{
  "profiles": [
    {"id": "vdp.temperature.1", "prefix": "living.air"},
    {"id": "vdp.humidity.1", "prefix": "living.air"},
    {"id": "vdp.light.1", "prefix": "living.ceiling"}
  ]
}
```

The pair of `id` and `prefix` ties a profile to a function of the device. Full names
are built as `<prefix>.<name>`, for example `living.air.temperature` and
`living.ceiling.brightness`. For a second lamp give the same ID with another prefix.
Different profiles may share a prefix if their requirements are compatible. One
description may hold up to 16 unique pairs.

The [machine-readable catalog](profiles.json) sets the required fields of each
profile. A declared property must match the catalog in type, access, semantics, unit
and the stated limits. For enumerations the order of the choices is free. A property
with `optional: true` may be left out. If the firmware declares it, the same
requirements apply. The catalog fields `optional` and `telemetry_required` describe
the profile. They are not needed in the device's message.

| ID | Properties and commands |
|---|---|
| `vdp.temperature.1` | `temperature`: a number in `Cel`, read |
| `vdp.humidity.1` | `humidity`: relative humidity 0–100 `%`, read |
| `vdp.illuminance.1` | `illuminance`: a number from 0 `lx`, read |
| `vdp.contact.1` | `contact`: a boolean, read |
| `vdp.switch.1` | `power`: a boolean, read and write |
| `vdp.light.1` | `power`: a boolean; `brightness`: an integer 0–100 `%`. Both can be read and written |
| `vdp.fan.1` | `power`: a boolean; `speed`: an integer 0–100 `%`. The optional `mode` is `manual` or `auto`. All declared properties can be read and written |
| `vdp.cover.1` | `position`: an integer 0–100 `%`; `motion`: `opening`, `closing` or `stopped`. Both can be read. The optional `target_position` can be read and written. The commands `open`, `close` and `stop` take empty `params` |

## Behavior

- Temperature, humidity, illuminance and contact always declare a telemetry
  binding. The choice of the stream and of the pointer inside `data` is up to the
  firmware. For a contact `true` means open and `false` means closed. While a
  reading is temporarily missing, a read returns an error and telemetry leaves the
  value out.
- For a light and a fan `power` turns the device on and off. Brightness and speed
  are setpoints. With the power off, the device may keep the setpoint. Writing the
  brightness, speed or mode keeps the state of `power`. For speed `0` means stopped
  and `100` the highest speed. Firmware with stepped speeds returns the actual
  setpoint after rounding, for example `33`, `67` or `100`. In `auto` the device may
  refuse a manual write of the speed with a non-zero code.
- For curtains, blinds and other covers `position: 0` means closed and `100` open.
  `target_position` sets the wanted position. Success of `open`, `close`, `stop` or
  of writing the target position means that the drive accepted the command. The
  actual state is read from `position` and `motion`. For these commands
  `input_schema` may be left out or given as `{"type":"object","maxProperties":0}`.

All profiles require the `get_property` command. Profiles with declared writable
properties also require `set_property`. A profile binding does not by itself change
the permissions to run commands.

Identifiers in the `vdp.*` namespace belong to the common catalog. The suffix `.1` is
the version of the profile's contract. An incompatible change needs a new ID with a
new version. For your own profiles use the manufacturer's namespace, for example
`acme.thermostat.1`. Vynkor keeps an unknown ID and gives the usual access to the
properties and commands that are described explicitly. An invalid declaration of a
known profile is refused together with the description. In Vynkor a call of
`mqtt_device_list` with `{"profile":"vdp.fan.1"}` finds the devices with this profile
and returns their `id` and `prefix` bindings.

The [example of a device with all profiles](examples/room-controller.json) and the
[compatibility check](CONFORMANCE.md) use the same catalog as the controller.
