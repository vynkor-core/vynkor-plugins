# system plugin

Local host queries and controls for chat and voice. Restrict
`PERMISSION_SYSTEM` to trusted callers. The manifest requires confirmation
for `sys_power` and `sys_app_close`. Both can interrupt work and lose data.

## Operator note

`system` needs `sandbox: false`: it talks to the **system** D-Bus (UPower)
and spawns host binaries (`wpctl`/`pactl`) argv-only — never a shell, same
delivery model as `clipboard`/`notify`. Every spawn is bounded by a 5 s
timeout.

Backends are probed once at startup; anything undetected answers
`ERR_SYS_NOT_SUPPORTED` naming the capability instead of failing obscurely.
No configuration required.

## Backends

| Capability | Linux | macOS |
|---|---|---|
| `sys_info`, `sys_procs` | `sysinfo` crate (cross-platform) | same |
| `sys_battery` | UPower `DisplayDevice` on the system bus (`zbus`) | `pmset -g batt` parse; desktop Macs without a battery → NOT_SUPPORTED |
| `sys_volume[_set/_mute]` | `wpctl` (PipeWire) → `pactl` (PulseAudio/pipewire-pulse) fallback chain | `osascript` volume settings (`toggle` = read-then-write inverse) |
| `sys_brightness[_set]` | `/sys/class/backlight` write → `brightnessctl` fallback on EACCES | the private DisplayServices framework |
| `sys_lock` | `org.freedesktop.ScreenSaver.Lock` → `loginctl lock-session` chain | the private login framework → CGSession `-suspend` → `pmset displaysleepnow` |
| `sys_power_profile[_set]` | power-profiles-daemon D-Bus (both name/path generations) | — |

The system D-Bus handle is wrapped in an opaque struct so no signature
outside Linux cfg-blocks mentions zbus — the crate compiles and its pure
parsers are CI-tested on every platform.

Safety contract: `sys_brightness_set {percent: 0}` clamps to the device's
minimum non-blanking step — the plugin can darken but never blank your
screen.

Distro note: Arch/Debian/Fedora need nothing special — UPower,
power-profiles-daemon and PipeWire/PulseAudio are freedesktop standards.
What matters is the session stack, not the distro.

## Actions

Use an empty object for actions without parameters. Invalid parameters
return `ERR_SYS_BAD_PARAMS`. Treat names, mount paths and tool output as
untrusted data.

| Action | Params | Result |
|---|---|---|
| `sys_info` | — | `{ hostname, os, os_version, kernel, arch }` |
| `sys_battery` | — | `{ percent, state, time_to_empty_s, time_to_full_s }` — `state ∈ unknown/charging/discharging/empty/full`; times are seconds or `null` when unknown |
| `sys_procs` | — | `{ process_count, load_avg: [1m,5m,15m], memory_total_mb, memory_used_mb }` |
| `sys_volume` | — | `{ percent, muted }` — default sink volume 0–100 |
| `sys_volume_set` | `percent` (0–100) | `{ percent, muted }` after the change |
| `sys_volume_mute` | `mode`: `on`\|`off`\|`toggle` | `{ percent, muted }` after the change |
| `sys_brightness` | — | `{ percent }` |
| `sys_brightness_set` | `percent` (0–100, 0 = min non-blanking step) | `{ percent }` after the change |
| `sys_lock` | — | `{ ok }` — ScreenSaver first, logind broadcast fallback |
| `sys_power_profile` | — | `{ profile, available: [...] }` |
| `sys_power_profile_set` | `profile`: `performance`\|`balanced`\|`power-saver` | `{ profile, available }` after the switch |
| `sys_power` | `action` one of suspend, hibernate, reboot, shutdown and optional `delay_minutes` 0–1440 (default 0) | `{ action, scheduled, delay_minutes }` |
| `sys_power_status` | — | `pending` is null or `{ action, remaining_seconds }` |
| `sys_power_cancel` | — | `{ cancelled }` is false if no timer was pending |
| `sys_top` | `by` cpu (default) or memory, `limit` 1–30 (default 10) | `programs` grouped by name with `pids`, summed `cpu_percent` and `memory_bytes` |
| `sys_app_close` | `pid` and exact `name` from a recent `sys_top` | `{ pid, signal }` confirms SIGTERM was sent. The app can ignore it. |
| `sys_disks` | — | `disks` with device, mount, filesystem and total, used, free bytes |
| `sys_volume_step` | integer `delta` −100 to 100 percentage points | `{ percent, muted }` capped at 100% |
| `sys_brightness_step` | integer `delta` −100 to 100 percentage points | `{ percent }` with the same floor as the absolute setter |
| `sys_mic` | — | `{ percent, muted }` for the default source via wpctl or pactl |
| `sys_mic_mute` | `mode` on, off or toggle | `{ percent, muted }` after the change. On means muted. |
| `system_status` | — | `{ok, version}` — health check for `vyn status` |

### Power and processes

Linux power actions require systemd-logind on the system bus. Only a
`yes` response to the matching Can method permits the noninteractive
call. A delay uses one in-memory timer. Cancel it before requesting another
power action. Restarting the plugin clears it. Permissions are checked
again at expiry and failures go to the plugin log.

CPU is sampled across two readings and can exceed 100% across cores.
Summed resident memory can count shared pages more than once. Linux
process close pins the PID with a pidfd before checking ownership and
the process name. It refuses PID 1, this plugin, its ancestors and the
Vynkor kernel. On macOS process close and logind actions are unavailable.

Disk results cover local device mounts and ZFS reported by sysinfo.
The shortest mount path represents a repeated device. Free space means
space available to the user, so used includes reserved space.

## Error taxonomy

| Code | Meaning |
|---|---|
| `ERR_SYS_BAD_PARAMS` | Params present but this action takes none / malformed JSON |
| `ERR_SYS_NOT_FOUND` | Unknown action name (also surfaced as `ACTION_NOT_FOUND` status) |
| `ERR_SYS_NOT_SUPPORTED` | No backend detected for the capability on this host |
| `ERR_SYS_BACKEND` | A detected backend failed at call time (D-Bus error, spawn failure, unparseable tool output) |

Nothing sensitive is ever embedded in error text — only interface names and
tool output.

## Testing

`cargo test` — unit and end-to-end tests, no real desktop needed:
pure parsers against fixture outputs (wpctl/pactl variants), UPower
state/time mapping, sysfs brightness against tmpdir fixtures (including the
EACCES → brightnessctl fallback), dispatch with fake backends, power timers with a paused clock,
provider-selection chains via a fake runner — plus a fake-kernel harness
(`UnixStream::pair`) driving the real serve loop through registration and
wire-level error statuses.

## macOS

The frameworks behind the lock and the backlight are private and looked up at
run time. If the lock falls all the way back to `pmset displaysleepnow`, the
display goes dark, and the session locks only if System Settings ask for a
password then. An external display usually has no backlight control. Power
profiles are Linux only.
