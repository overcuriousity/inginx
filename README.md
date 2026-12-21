# inginx

A single-binary, OpenAI-compatible inference proxy for self-hosted AI backends
(llama.cpp, llama-swap, vLLM, …). Replaces heavier gateways like LiteLLM for
the common single-operator case:

- **100% OpenAI-compatible API** toward clients — chat, completions,
  embeddings, TTS, STT, images, Jina/Cohere-style `/v1/rerank`, and
  decision models via `/v1/decisions` (OpenAI Decisions format) and
  `/v1/systemone` (System One format). Unknown
  `/v1/*` routes are transparently proxied to your default backend
  (for keys with access to all models; see below).
- **API key management** in a web GUI: create, revoke, rotate, and scope to
  models — a key's model set stays editable after it was issued, so widening
  or narrowing access does not mean handing out a new key. Keys are hashed
  (SHA-256); the plaintext is shown exactly once.
- **Scoped keys reach their models and nothing else.** A key limited to
  certain models can't reach the default backend by leaving `model` out or
  by calling an unknown `/v1/*` path. A key that reaches exactly one model
  may leave `model` out, and its requests go to that model. A key with
  several models must name one, as with OpenAI (`400 missing_model`).
- **Auth that never waits on the log.** Keys, grants and models are served
  from memory; a revoke, rotate or grant change applies from the next
  request. If a change can't be loaded, API requests get
  `503 catalog_unavailable` rather than risk a revoked key. Under load the
  log keeps every request's row and usage, and may drop bodies (marked
  "Bodies dropped under load"); a normal shutdown writes what is queued.
- **Exact usage metering**: inginx trusts the `usage` object your backend
  reports. For streams where the client didn't ask for usage, inginx injects
  `stream_options.include_usage` upstream and silently strips the extra chunk
  from the client stream — clients see a byte-compatible OpenAI stream,
  you get exact token counts. Fallback: a bundled Qwen3 tokenizer estimate
  (each request is marked `upstream` or `estimated`).
- **Every response names its log row.** `/v1` responses carry
  `x-request-id`, the id of the request's log row; open it at
  `/admin/logs/<id>`. The backend receives the same id. A client's own
  `x-request-id` is kept in the logged headers but not used.
- **A queue that keeps the loaded model busy.** Give a backend a
  concurrency limit and requests past it wait. The queue runs as many
  requests in a row as it can for the model already in VRAM, switches when
  another model's oldest request has waited 30 s, never runs two models at
  once, and serves the key with the least recent compute time first. Built
  for llama-swap and other one-model-at-a-time backends.
- **Full-fidelity request logging**: every request/response body stored
  verbatim (zstd-compressed) in SQLite, browsable in the GUI, with
  age/size-based retention and export as **native JSONL** or **OpenTelemetry
  GenAI (OTLP/JSON) JSONL**.
- **Tool-call insights**: every structured tool call in chat completions is
  recorded with its arguments and, once the client sends it back, its
  result. The Tools page counts calls by tool, key and model, and lists each
  tool's raw calls linked to the logged requests.
- **Admin GUI** (dark, server-rendered, no Node anywhere) protected by an
  argon2 password plus optional **FIDO2/WebAuthn passkey 2FA**.

Everything lives in one process, one SQLite file, one optional TOML file.

## Install

One line, x86_64 Linux, installs the binary to `/usr/local/bin` and sets up a
systemd service:

```console
$ curl -fsSL https://raw.githubusercontent.com/overcuriousity/inginx/main/install.sh | sudo bash
```

It downloads the latest release (x86_64 or aarch64), verifies its SHA-256, writes
`/etc/systemd/system/inginx.service`, and runs `systemctl enable --now inginx`.
Run the same line again to update: it keeps your unit and data, replaces the
binary, and restarts the service. Knobs:

```console
$ curl -fsSL .../install.sh | sudo INGINX_VERSION=v2026.12.0 bash # pin a tag
$ curl -fsSL .../install.sh | sudo INGINX_NO_SERVICE=1 bash      # binary only
$ curl -fsSL .../install.sh | sudo INGINX_PREFIX=/opt/bin bash   # other prefix
```

For a machine without network, see `AIRGAP.md`.

Read the script before piping it into a root shell:
<https://github.com/overcuriousity/inginx/blob/main/install.sh>.

Then follow the setup URL:

```console
$ journalctl -u inginx | grep setup
```

## Quickstart (from source)

```console
$ cargo build --release
$ ./target/release/inginx
==> No admin account yet. Create one at: http://0.0.0.0:8080/admin/setup?t=<token>
```

1. Open the setup URL, create the admin account (and enroll a passkey under
   *Settings* — until you do, login is password-only).
2. *Backends* → add your backend, e.g. `http://10.0.0.5:9292/v1`
   (the OpenAI-compatible base **including** `/v1`), then **Sync from
   /models** to add its models. Edit aliases as you like — the alias is
   the public model name. inginx keeps the list in step with the backend
   (see below): new models are added, and the ones it no longer lists are
   deleted, along with their key grants.
3. *API Keys* → create a key, pick its models, copy the `sk_…` secret.
4. Point any OpenAI client at inginx:

```python
from openai import OpenAI
client = OpenAI(base_url="https://ai.example.com/v1", api_key="sk_...")
client.chat.completions.create(model="qwen3-8b", messages=[...])
```

## Configuration

`inginx.toml` (or the path in `INGINX_CONFIG`); all fields optional:

```toml
listen = "0.0.0.0:8080"          # public API + admin GUI
# admin_listen = "127.0.0.1:8081"  # optional: admin GUI on a separate listener
db_path = "inginx.db"
log_level = "info"

upstream_timeout_secs = 300      # wait for upstream response headers (0 = none)
upstream_stream_idle_secs = 120  # max silence inside a streaming response
upstream_retry_on_5xx = true     # retry once when the backend answers 502/503
api_auth_max_failures = 20       # failed /v1 keys from one IP before lockout
api_auth_lockout_secs = 300      # base lockout, doubles while it keeps failing
model_sync_interval_secs = 600   # sync each backend's model list from /models (0 = off)
log_queue_max_bytes = 268435456  # bodies waiting to be logged; beyond, rows keep usage but drop bodies
queue_switch_deadline_secs = 30  # another model's oldest request forces a switch after this
queue_max_wait_secs = 0          # 0 = a queued request waits as long as its client does; else 503
queue_fairness_window_secs = 300 # compute time per key counted over this window
queue_max_waiting = 256          # waiting requests per backend before 429
queue_max_waiting_bytes = 1073741824 # bodies of waiting requests, all backends
```

Backends, models, keys, and retention are managed in the GUI and stored in
the database.

- With `admin_listen` set, the public listener serves **only** `/v1/*` and
  the admin GUI is reachable solely on the admin listener.
- inginx speaks plain HTTP; terminate TLS at your reverse proxy. Set
  `X-Forwarded-Proto: https` so WebAuthn derives the right origin (or set RP
  ID/origin under *Settings*).
- A backend that accepts a request and then goes quiet is answered with a
  `504 upstream_timeout` after `upstream_timeout_secs`, and the attempt is
  logged. Without that ceiling such a request hangs until the client gives up
  and never reaches the log at all. `upstream_retry_on_5xx` covers the other
  half of a model swapper's behaviour: a 502/503 that means "still starting"
  is retried once, before any byte has reached the client.
- Each enabled backend's model list is synced from its `/models` at startup
  and every `model_sync_interval_secs`, one backend at a time — a single small
  GET, which llama-swap and llama.cpp answer without loading a model. A
  scheduled sync never empties a backend that has models: if it suddenly
  lists none, the models are kept and the card shows why. The *Sync from
  /models* button runs one at once and does exactly what the list says.
- The model name is translated in both directions: requests are rewritten to
  the backend's own name (in JSON bodies and in multipart uploads), and
  responses — buffered and streamed — are mapped back to the alias, so a
  client never sees your file paths or quantization choices. The request log
  keeps the backend's own words.
- Upstream failures that are not OpenAI-shaped (llama-swap answers a failed
  model start with plain text) are wrapped in `{"error": {...}}` on the way
  out, keeping the backend's own wording as the message. The untouched body
  stays in the request log.
- Failed `/v1` authentications are logged and rate-limited per source IP, on
  the same doubling lockout as the admin login.

### Upstream paths

By default a request to `/v1/foo` is forwarded to `{base_url}/foo`, which is
what an OpenAI-compatible backend expects. A model can override the path it
is sent to, in *Backends* beside its alias — enough to attach a backend that
speaks the OpenAI **body** at a path of its own:

```
/inference                 # whisper.cpp with --inference-path ""
/api/v2/chat               # a service behind its own prefix
/models/{model}{path}      # {model} = upstream name, {path} = the default
```

Leave it empty for the default. This covers path differences only; a backend
whose request or response *schema* differs is not yet supported.

### Voice maps

Backends name TTS voices their own way — Kokoro wants `af_alloy`, Piper wants
a language code — while every stock OpenAI client sends `alloy`. Each model
carries an optional voice map, edited in *Backends* beside its alias:

```
alloy=af_alloy, echo=am_echo, fable=bm_fable, onyx=am_onyx, nova=af_nova, shimmer=af_sky
```

The `voice` field of a JSON request to that model is rewritten before it is
forwarded. A voice with no entry is passed through untouched.

## Usage statistics

Every request updates an hourly rollup keyed by (key, model, hour), which is
what the *Dashboard* and each key's own page read:

- **Dashboard** — requests, tokens (prompt/completion split) and errors over
  the selected range, plus the busiest models and keys. The range selector
  (24 hours, 7/30/90 days, 1 year, all time) is in the URL — `/admin?range=1y`
  — and picks the bucket: hourly up to a week, daily to 90 days, weekly beyond.
- **API Keys** — the table shows all-time requests, prompt, completion and
  total tokens per key. A row opens that key's page: the same charts narrowed
  to it, its per-model breakdown, and a link to its requests in the log.
- `GET /admin/api/stats?range=&key_id=&model=` returns the series behind the
  charts as JSON (admin session required).

The rollup is a few dozen bytes per key, model and hour, and it is pruned
separately from the request bodies — *Settings* keeps it forever by default,
so a year of statistics survives a week of payload retention.

## Retention & export

*Settings* → retention prunes request logs hourly by max age and/or a total
database size cap, with a separate (default: unlimited) age limit for the
usage rollup. Export (GUI or `GET /admin/export?format=native|otel&from=&to=&key=&model=`,
admin session required) produces:

- `native` — one JSON object per request with full decompressed payloads.
- `otel` — one OTLP/JSON `resourceSpans` line per request following the
  OpenTelemetry GenAI semantic conventions (`gen_ai.request.model`,
  `gen_ai.usage.input_tokens`, prompt/completion span events, deterministic
  trace IDs).

## Notes

- STT/TTS and other binary payloads are logged verbatim; retention keeps
  growth in check.
- A request body of up to 512 MB is accepted (audio uploads).
- The admin GUI uses vendored htmx + uPlot; the Qwen3 tokenizer is embedded
  in the binary. `cargo build` needs no network beyond crates.io.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT License](LICENSE-MIT), at your option.

## systemd

The install script writes the unit for you. To do it by hand, see
`deploy/inginx.service`:

```console
$ sudo cp target/release/inginx /usr/local/bin/
$ sudo cp deploy/inginx.service /etc/systemd/system/
$ sudo systemctl enable --now inginx
$ journalctl -u inginx | grep setup    # first-run setup URL
```
