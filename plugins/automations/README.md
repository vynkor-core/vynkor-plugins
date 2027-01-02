# automations plugin

Declarative rules engine (PLANS.md CAP-01): `trigger → [conditions] → action`
over the existing primitives. Rules are JSON documents in this plugin's own
`database` namespace (`rule:<id>`, atomic counter ids); triggers are kernel
event deliveries; actions are kernel-routed action calls.

## Actions

| Action | Params | Result |
|---|---|---|
| `rule_set` | `{id?, name?, enabled=true, trigger{event_type}, conditions?[], any_conditions?[], action{target_action, params_json} \| actions[], requires_confirmation?, cooldown_ms?, active_between?}` | `{id, stored, warning?}` |
| `rule_get` | `{id}` | `{found, rule?}` (no history) |
| `rule_list` | `{}` | `{total, rules}` newest first, no history |
| `rule_delete` | `{id}` | `{deleted}` |
| `rule_enable` | `{id, enabled}` | `{id, enabled}` |
| `rule_history` | `{id}` | `{id, fire_count, last_error, fires[]}` last 10, newest first |
| `rule_test` | `{id \| rule, payload, event_type?}` | `{would_fire, trigger_matches, subscribed, enabled, conditions_hold, cooldown_ok, time_window_ok, requires_confirmation, actions[{target_action, params \| error}]}` — dispatches nothing |
| `automations_status` | — | `{ok, version}` — health check for `vyn status` |

- **Trigger** — a kernel event type, or a family with `*`
  (`plugin.presence.*`; `*` alone is refused). It must be covered by the
  operator's `AUTOMATIONS_PLUGIN_EVENT_TYPES` (default-deny), which takes the
  same patterns. `rule_set` stores an uncovered rule but returns a `warning`.
  Kernels that allowlist subscriptions (0.1.4+) also need the same types in
  the plugin's drop-in under `allowed_events:`; otherwise the kernel drops
  the subscription and logs `subscription refused`. In Vynkor Desktop the
  assistant's `automation_event_allow` writes both after a yes from the user.
- **Conditions** — up to 8 in `conditions` (all must hold) and up to 8 in
  `any_conditions` (one must hold, when given). Each is a JSON pointer
  `path` plus exactly one operator: `equals`, `not_equals` (missing counts
  as different), `exists` (bool), `gt`/`gte`/`lt`/`lte` (numbers), `in`
  (1–32 values), `contains` (substring, or element of a string array).
- **Actions** — one `action` or up to 8 `actions`, dispatched in order; the
  first failure stops the rest and is recorded. Targets `rule_*` are refused
  (a rule cannot change rules).
- **Templating** — string values in `params_json` may hold
  `{{/json/pointer}}` placeholders resolved against the triggering event's
  payload. A string that is exactly one placeholder takes the pointed value
  with its JSON type (`null` on a miss); inside longer text placeholders are
  interpolated (strings verbatim, other values as JSON, a miss as `""`).
  Keys are never rewritten and nothing is evaluated. Rendered params are
  capped at 64 KiB (over-cap → recorded failure, no dispatch).
- **Cooldown** — the fire is marked BEFORE dispatch, under the same lock as
  the match: at-most-once per window, also for events arriving together.
- **Performance** — rules are loaded from `database` once and kept in
  memory; events cost no database round-trip unless a rule fires.

## Confirmation gate

A rule with `requires_confirmation: true` never dispatches. It publishes
`plugin.automations.needs_confirmation {rule_id, name, action, …}` and stops;
the operator reviews and approves by `rule_set` with
`requires_confirmation: false` (same id). Decline = delete or disable.

## Events

Best-effort after every fire: `plugin.automations.triggered`
`{rule_id, name, event_type, ok}`; failures also land in the rule's
`last_error` and `rule_history`.

## Cron pairing (no cron engine of its own)

```json
{"trigger": {"event_type": "plugin.scheduler.fired"},
 "conditions": [{"path": "/schedule_id", "equals": "3"}],
 "action": {"target_action": "goal_start", "params_json": {"goal": "brief me"}}}
```

## Example: alert that names the failing URL

```json
{"trigger": {"event_type": "plugin.uptime.check_failed"},
 "action": {"target_action": "notify_send",
            "params_json": {"title": "Site down",
                            "message": "{{/url}} failed {{/failures}} checks: {{/error}}",
                            "urgency": "critical"}}}
```

## Security

- **Permissions of rule actions**: rules dispatch as `automations`, and the
  kernel checks the caller's permission on gated actions (`http_request`
  needs network, `home_set` home). `notify` is in the plugin's manifest;
  anything else takes two things (0.2.7, kernel 0.1.19):
  1. the permission itself, in the drop-in: `extra_permissions: [network]`;
  2. a yes to that very rule in `AUTOMATIONS_PLUGIN_APPROVED`, as
     `<id>:<approval_key>:network+home`.

  The app writes both when the user presses Allow next to the rule.
  `rule_list` and `rule_get` show `needs`, `approved` and `approval_key` of
  such a rule. The key covers the trigger, the conditions and the actions, so
  an edited rule waits for a new yes; until then none of its actions run and
  `rule_history` says why. `*` approves every rule.

  `AUTOMATIONS_PLUGIN_GRANTS` only adds to what the plugin asks for when it
  registers, which counts on a kernel without auth.
- Subscription set is operator-declared; unknown event types never match.
- Templated values are event data: a rule inherits the trust of its
  trigger's source (e.g. a `telegram` message text is attacker-chosen).
- `params_json` cap 32 KiB (64 KiB after templating); ≤200 rules; conditions are exact-equality only
  (no scripting surface).

A daily rule window uses `"active_between": {"start":"22:00","end":"07:00","timezone":"Asia/Tashkent"}`.
Start is inclusive and end is exclusive. Windows can span midnight and use
the IANA zone's current UTC offset. This filters incoming events and does
not schedule a run by itself. `rule_test` reports `time_window_ok` at the time
of the test.
