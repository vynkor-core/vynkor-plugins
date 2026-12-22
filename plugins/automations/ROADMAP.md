# automations plugin roadmap

> Audit 2026-09-27. Cross-plugin priorities live in root `PLANS.md`; this
> file holds the plugin-level backlog. **STAT-01** (rename a bare `status`
> action to `<slug>_status`) applies wherever this plugin declares `status`.

## Shipped

- 0.1.1 — payload templating: `{{/json/pointer}}` placeholders in
  `action.params_json` resolved from the triggering event, so an alert can
  say *which* URL is down without routing through the agent.

- 0.2.0 — richer conditions (`not_equals`, `exists`, `gt/gte/lt/lte`, `in`,
  `contains`, OR via `any_conditions`), multi-action rules (`actions[]`),
  `rule_test` dry run, `rule_history` (last 10 fires), `rule_enable`,
  trigger families (`plugin.presence.*`), a `warning` for triggers outside
  the subscribed set. Engine: rules cached in memory (no database round-trip
  per event), cooldown race fixed (two simultaneous events fired twice),
  `rule_set` with `enabled: false` no longer re-enables a rule, RPC ids no
  longer collide within one millisecond (a lost reply hung the call 30 s),
  on `vynkor-plugin-runtime`.

## Implemented (unreleased)

- Daily rule windows with IANA timezones and midnight support.

## Next

- **Scenes / shared action lists** — reuse one action list across rules.
