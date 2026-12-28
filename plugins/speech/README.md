# speech plugin

`tts` + `stt` merged into one process (PLANS.md MRG-01): one registration,
one binary, one drop-in. The two engines are path-dep sub-crates copied
verbatim from the standalone plugins — every action name (`tts_*`,
`stt_*`, including `tts_speak_stream`), event type (`stt_text`,
speech boundaries), and env knob (`TTS_PLUGIN_*`, `STT_PLUGIN_*`) is
byte-identical, so `daemon`/webclient callers and operator configs need
zero changes beyond the plugin id — but the plugin id *does* matter for
audio routing: set `DAEMON_PLUGIN_STT_TARGET=speech` on `daemon` and
`MIC_PLUGIN_IPC_TARGETS=speech` on `mic`. With the old `stt` values the
kernel drops every mic chunk (no plugin `stt` is registered) and each voice
turn fails with "listen stream N has no audio buffered".

**The standalone `tts` and `stt` plugins are legacy** — kept for existing
installs, not for new ones. Run either `speech` alone or the two singles,
never all three: they declare identical action names, and the kernel
refuses to route an action that more than one registered plugin declares
(every `tts_*`/`stt_*` call would fail with `ACTION_NOT_FOUND`).

## Actions

Union of both singles (see their READMEs for full references):
`tts_synthesize`, `tts_voices`, `tts_speak`, `tts_speak_stream`,
`stt_transcribe`, `stt_models`, `stt_listen_start`, `stt_listen_stop`.

## Listening for a name

`stt_listen_start {"sample_rate_hz": 16000, "names": [{"id": "jarvis",
"spellings": ["джарвис"]}]}` searches the stream for those names only and
publishes `stt_name_heard {stream_id, name, at_ms}` the moment one is said,
without waiting for a pause. Nothing is transcribed or kept. The names come
with the call, so changing them needs no restart. It needs a streaming
transducer in `STT_PLUGIN_NAMES_MODEL_DIR`: for English,
`sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01` (17 MB); for Russian,
`sherpa-onnx-streaming-zipformer-small-ru-vosk-int8-2025-08-16` (24 MB).
A model hears names said in its own language only; write them in its letters.

## Permissions

`PERMISSION_NETWORK`, `PERMISSION_SECRETS` (cloud providers + vault-first
keys, T-19), `PERMISSION_AUDIO_STREAM` + `PERMISSION_IPC_SEND`
(`tts_speak*` outbound / listen inbound D-12), `PERMISSION_EVENT_PUBLISH`
(`stt_text`, VAD events).

## Configuration

Everything comes from the legacy env vars verbatim — see
`plugins/tts/config.example.yaml` + `plugins/stt/config.example.yaml`
(model dirs/types, voices, key allowlists, `TTS_PLUGIN_IPC_TARGETS`,
`STT_PLUGIN_VAD`). `config.example.yaml` here shows the skeleton. The
kernel's `max_vmem_mb` default is 2048 MiB (0 = unlimited); both sherpa
models may be resident, so keep it ≥ model size + workspace.
