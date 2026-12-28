# Docker

Check a home server from chat or voice. The plugin runs the installed Docker or Podman CLI as the plugin user. Install the CLI on a trusted PATH and verify that this account can reach the intended engine.

**Access to a rootful Docker daemon is equivalent to root access on the host.** Restrict plugin access to trusted users. Even read-only actions expose all container names and potentially sensitive logs. The allowlist limits plugin commands only.

## Configuration

- `DOCKER_PLUGIN_BINARY` defaults to `auto`. At startup it selects Docker first, then Podman if Docker is absent. Set `docker` or `podman` to pin the engine.
- `DOCKER_PLUGIN_ALLOWED` defaults to empty. All reads work and every control is denied. Set it to exact names such as `web,homeassistant` to enable selected controls. A single `*` enables all. Restart the plugin after changes.

## Actions

| Action | Example input | Result |
| --- | --- | --- |
| docker_status | `{}` | Engine version probe success and plugin version |
| container_list | `{"all":true,"query":"home"}` | Full ID, name, image, state, health, ports, uptime and Compose project |
| container_logs | `{"name":"web","lines":50,"since_minutes":10}` | Recent output, with stderr after stdout |
| container_stats | `{"name":"web"}` | One resource usage table. Omit name for all running containers |
| docker_disk | `{}` | Engine disk usage table for images, containers, volumes and cache when reported |
| container_start | `{"name":"web"}` | Start an allowed container |
| container_stop | `{"name":"web"}` | Stop after confirmation |
| container_restart | `{"name":"web"}` | Restart after confirmation |

Listing defaults to running containers. The optional query matches part of the name, ID, image or Compose project regardless of case. Health and uptime are null when unavailable. Targeted calls require an exact name or full ID from a fresh list including stopped containers. Controls check the resolved name and pass the full ID to the CLI.

Logs default to 100 lines (1–1000). The optional time window takes positive whole minutes. Treat all CLI output as untrusted data. Terminal escapes are stripped and likely credential lines are masked. Masking can miss secrets, especially fragments. Review logs before sharing.

Each stream is limited to 512 KiB. The timeout is 2 seconds for status, 30 for stop or restart and 10 for other commands. Refresh state after a timeout because the engine may still complete a request.

There is no run, exec, build, pull, rm or prune action.
