# reflex

Recognises short commands ("сделай потише", "how much battery is left") with a
small local model in about 0.2 s on a laptop processor, without the internet
or credits. It only decides: the `agent` plugin checks the decision and carries
it out. Whatever it is not sure about goes to the big model.

## Setup

It is off until you turn it on. In the Vynkor app: Settings, Reflex. By hand:

1. Install the plugin and call `reflex_fetch`. It downloads the model (535 MB,
   from dl.vynkor.win) and [llama.cpp](https://github.com/ggml-org/llama.cpp)
   b13691 (25 MB, from its GitHub releases) into the plugin's folder and checks
   their SHA-256. An interrupted download goes on where it stopped.
2. Tell the agent to use it: `AGENT_PLUGIN_REFLEX=shadow` first (it only writes
   down what it would do), then `on`.

It runs on Linux (x86_64, aarch64) and on Macs with Apple Silicon; there is no
llama.cpp b13691 for Intel Macs. On Linux llama.cpp needs `libgomp1` and
OpenSSL 3. The plugin runs outside the sandbox: it starts `llama-server`.

A model and a server of your own: `REFLEX_PLUGIN_MODEL`, `REFLEX_PLUGIN_SERVER`.
The model must be trained on the same card list.

The model is Qwen3.5-0.8B (Apache 2.0) fine-tuned for this list.

Other settings: `REFLEX_PLUGIN_THREADS`, `REFLEX_PLUGIN_SURE` (0.95),
`REFLEX_PLUGIN_IDLE_MIN` (10; the model takes about 1 GB while loaded).

## Actions

### `reflex_route {"text": "сделай громче"}`

```json
{"decision": "act", "card": "volume.up", "sure": 0.99, "ms": 210,
 "steps": [{"action": "sys_volume", "params": {}},
           {"action": "sys_volume_set",
            "params": {"percent": {"$last": "percent", "add": 10, "min": 0, "max": 100}}}],
 "reply": "Громкость {percent}%."}
{"decision": "pass", "reason": "not sure", "card": "dnd.on", "sure": 0.88, "ms": 230}
```

### `reflex_status {}`

Whether the model is downloaded and loaded, the last error, and how many phrases
were taken or passed on. Phrases are not stored or logged.

### `reflex_fetch {}`

Starts the download and returns at once: `{"state": "fetching", "done": 0,
"total": 559528785, "error": null}`. `reflex_status` has the same under `files`.

## What it can do

Volume, brightness, battery, music (play, skip, seek, shuffle, repeat), Wi-Fi
and Bluetooth, power mode, load and system info, do not disturb, time and date,
weather now, and the lists of tasks, notes, schedules, rules, notifications and
devices. Lights and switches go through the `home` plugin, by room or by name;
a word that is neither is passed on, and locks and devices marked `sensitive`
are never touched. A few more commands are recognised only to be passed on
(alarms, new notes, mail, locking the screen).

## How it decides

1. `src/rules.rs` stops bans, delays, conditions, retold words and two commands
   at once. `assets/rules.tsv` is the contract for these rules.
2. The model picks one of the cards in `assets/cards.json`, or 0. The order and
   the wording of the cards are part of the model's training: do not edit them
   without testing the model again.
3. Below the threshold, or for a card without `steps`, the phrase is passed on.
4. Numbers and times are read from the phrase by code, never by the model.
