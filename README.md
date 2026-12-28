# inginx

A single-binary, OpenAI-compatible inference proxy for self-hosted AI backends
(llama.cpp, llama-swap, vLLM, …). Replaces heavier gateways like LiteLLM for
the common single-operator case:

- **100% OpenAI-compatible API** toward clients — chat, completions,
  embeddings, TTS, STT, images, Jina/Cohere-style `/v1/rerank`, and
  decision models via `/v1/decisions` (OpenAI Decisions format) and
  `/v1/systemone` (System One format). Other `/v1/*` routes are passed
  through to the model's backend, or to the default backend when the request
  names no model (keys with access to all models only; see below).
- **Anthropic-compatible backends**, Anthropic's own API included: OpenAI
  clients use their models through `/v1/chat/completions`, Anthropic clients
  through `/v1/messages` (see [Anthropic backends](#anthropic-backends)).
- **The backend's own routes too**: llama-server's `/completion`, `/infill`,
  `/tokenize`, `/rerank` and others, llama-swap's `/upstream/<model>/…`, and
  paths you map yourself (see [Routes](#routes)).
- **API key management** in a web GUI: create, revoke, rotate, and scope to
  models — a key's model set stays editable after it was issued, so widening
  or narrowing access does not mean handing out a new key. Keys are hashed
  (SHA-256); the plaintext is shown exactly once.
- **Scoped keys reach their models and nothing else.** A key limited to
  certain models can't reach the default backend by leaving `model` out or
  by calling an unknown path. A key with exactly one model
  may leave `model` out, and its requests go to that model. A key with
  several models must name one, as with OpenAI (`400 missing_model`), also
  while some of them are [suspended](#suspended-models).
- **Auth that never waits on the log.** Keys, grants and models are served
  from memory; a revoke, rotate or grant change applies from the next
  request. If a change can't be loaded, API requests get
  `503 catalog_unavailable` rather than risk a revoked key. Under load the
  log keeps every request's row and usage, and may drop bodies (marked
  "Bodies dropped under load"); a normal shutdown writes what is queued.
- **Exact usage metering**: inginx trusts the `usage` object your backend
  reports. For streams where the client didn't ask for usage, inginx injects
  `stream_options.include_usage` upstream on `/v1/…` paths and silently strips
  the extra chunk from the client stream — clients see a byte-compatible
  OpenAI stream, you get exact token counts. Without a `usage` object,
  llama-server's native counts are read (`tokens_evaluated` /
  `tokens_predicted`, or `timings`). Fallback: a bundled Qwen3 tokenizer
  estimate (each request is marked `upstream` or `estimated`). `/tokenize`,
  `/detokenize` and `/apply-template` run no model, so they count as zero
  unless the backend reports something.
- **Every response names its log row.** API responses carry
  `x-request-id`, the id of the request's log row; open it at
  `/admin/logs/<id>`. The backend receives the same id. A client's own
  `x-request-id` is kept in the logged headers but not used.
- **A queue that groups requests by model.** Give a backend a concurrency
  limit and requests past it wait. Requests for one model run in a row until
  none is left or a request for another model has waited 30 s; then the
  models take turns. A key that has occupied the queue for 60 s hands the next
  slot to another waiting key. A model can have priority: its requests go
  before all others waiting, but never cut off a running one, and the slot is
  held for 3 s after each, so that a follow-up finds the model still loaded.
  Models can be moved to queues of their own that
  run beside the main one. The dashboard and the *Backends* page show each queue
  live as a bar of blocks, one per request and coloured by model, with the next
  switch and the last ones with their reason. It is set on the *Backends* page.
- **Full-fidelity request logging**: every request/response body stored
  verbatim (zstd-compressed) in SQLite, browsable in the GUI, with
  age/size-based retention and export as **native JSONL** or **OpenTelemetry
  GenAI (OTLP/JSON) JSONL**.
- **Tool-call insights**: every structured tool call in chat completions and
  Anthropic messages is recorded with its arguments and, once the client sends it back, its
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
   /models** to add its models.
   They are listed on *Routes*, where you can edit their aliases — the alias
   is the public model name. inginx keeps the list in step with the backend:
   new models are added, and the ones it no longer lists are
   [suspended](#suspended-models).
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
upstream_stream_idle_secs = 120  # max silence inside a streaming response or a WebSocket
upstream_retry_on_5xx = true     # retry once when the backend answers 502/503
api_auth_max_failures = 20       # failed API keys from one IP before lockout
api_auth_lockout_secs = 300      # base lockout, doubles while it keeps failing
model_sync_interval_secs = 600   # sync each backend's model list from /models (0 = off)
log_queue_max_bytes = 268435456  # bodies waiting to be logged; beyond, rows keep usage but drop bodies
queue_switch_deadline_secs = 30  # a request waiting this long for another model's series ends it
queue_max_wait_secs = 0          # 0 = a queued request waits as long as its client does; else 503
queue_fairness_window_secs = 300 # compute time per key counted over this window
queue_key_turn_secs = 60         # a key that occupied a queue this long hands over to a waiting one
queue_hold_secs = 3              # after a priority request, hold the slot this long for its model's next one (0 = off)
queue_hold_max_wait_secs = 120   # but not once another request has waited this long
queue_max_waiting = 256          # waiting requests per queue before 429
queue_max_waiting_bytes = 1073741824 # bodies of waiting requests, all queues
```

Backends, models, keys, and retention are managed in the GUI and stored in
the database.

- With `admin_listen` set, the public listener serves **only** the API
  [routes](#routes) and the admin GUI is reachable solely on the admin
  listener.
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
  and every `model_sync_interval_secs`, all backends at once — a single small
  GET each, which llama-swap and llama.cpp answer without loading a model. The
  *Sync from /models* button on *Backends* runs one at once. What a sync does
  with models that are gone is under [Suspended models](#suspended-models).
- The model name is translated in both directions: requests are rewritten to
  the backend's own name (in JSON bodies and in multipart uploads), and
  responses — buffered and streamed — are mapped back to the alias, so a
  client never sees your file paths or quantization choices. The request log
  keeps the backend's own words. `/upstream/…` is the exception: its
  responses are passed through unchanged.
- Upstream failures that are not OpenAI-shaped (llama-swap answers a failed
  model start with plain text) are wrapped in `{"error": {...}}` on the way
  out, keeping the backend's own wording as the message. The untouched body
  stays in the request log. Again, `/upstream/…` errors pass as they are.
- Failed API authentications are logged and rate-limited per source IP, on
  the same doubling lockout as the admin login.

## Routes

Every route below needs an API key. Requests are logged, metered and, where the
backend has a concurrency limit, queued. *Routes* in the GUI lists the routes.

`{base_url}` is the backend URL as you entered it. `{root}` is the same
without the trailing `/v1`.

| Client path | Backend URL |
|---|---|
| `/v1/*` | `{base_url}/*` |
| `/completion`, `/completions`, `/infill`, `/embedding`, `/embeddings`, `/rerank`, `/reranking`, `/tokenize`, `/detokenize`, `/apply-template` | `{root}` + the same path |
| `/upstream/<model>/*` (llama-swap) | `{root}/upstream/<backend model>/*` |

`/v1/models` is answered by inginx itself. Anything else is a 404 unless a
route mapping exposes it, so llama-swap's `/unload`, `/running` or `/logs`
are not served.

The model is picked as on `/v1`: the `model` field of the body. A restricted
key may not name it in the query string (`400 invalid_query`). On
`/upstream/<model>/…` the path names the model, by its alias. The body and
the response then pass through unchanged, so a key that has a model can use
everything that model's own server offers below this path.

If several aliases fit the path, such as `org` and `org/m`, the longest one
the key may use is taken. If the backend itself lists both `org` and `org/m`,
llama-swap may read a path for `org/m` as one for `org`, so a restricted key
gets `404 model_not_found` there; the other routes still work.

### WebSockets

A `GET` that asks for a WebSocket is passed through on the same routes, such as
`/v1/realtime?model=<alias>` for live voice.

- The model comes from the `model` parameter of the query, which is replaced by
  the backend's name. Naming two is a `400 invalid_query`. A restricted key has
  to name one, except on `/upstream/<model>/…`.
- The key goes in the `Authorization` header, as everywhere. inginx cannot read
  a key sent as a WebSocket subprotocol.
- The connection doesn't wait in the backend's queue or hold a slot there, so
  requests it leads to are not held up by it. It does not count in a limit.
- `upstream_timeout_secs` covers only the connection's start. After that it is
  ended by either side, by `upstream_stream_idle_secs` without traffic in both
  directions, or by inginx shutting down. Revoking its key does not end it.
- The dashboard lists the open connections. When one ends, the request log gets
  one row with status 101 and its duration. Contents, tokens and GPU time are
  not recorded.
- Your reverse proxy has to pass the upgrade on. For nginx:

```nginx
proxy_http_version 1.1;
proxy_set_header Upgrade $http_upgrade;
proxy_set_header Connection "upgrade";
proxy_read_timeout 1h;
```

### Route mappings

A mapping is a named set of rows `exposed path → backend path`. Create it
under *Routes*, then assign it to a model: *Advanced* → *Custom route
mapping*. A model uses at most one mapping.

For example, if a backend serves System One at `/systemone` only, add the row

```
/v1/systemone  →  /systemone
```

Clients keep calling `/v1/systemone`; for that model the request goes to
`{root}/systemone`.

- The backend path starts at `{root}`, not at `{base_url}`.
- A row is exact, or a prefix ending in `/*`. A `*` in the backend path takes
  what the prefix left over: `/v1/decide/*` → `/decide/*`.
- `{model}` in the backend path becomes the backend's model name.
- The most specific row wins. Mapping rows come before the built-in routes.
- The query string is kept. Bodies pass unchanged unless the row converts them,
  see below.
- `/admin`, `/v1/models` and `/*` cannot be exposed. Write non-ASCII
  characters in an exposed path percent-encoded, as clients send them.
- A mapped path outside `/v1` needs a body that names the model, so it does
  not work for GET. Use `/upstream/<model>/…` there, such as
  `GET /upstream/<model>/props`.
- A mapping applies only when the model is known. Without a `model`, a key
  for all models reaches the default backend on built-in routes, and gets
  `400 missing_model` on a path only a mapping exposes.
- A path that only other models' mappings expose is `404 model_not_found`.

You decide what a row spells out, and every key that has the model can use it:
`/stop` → `/unload` lets those clients unload models. What a client fills in
for `*` cannot go further than that. With `/raw/*` → `/*`, requests to
llama-swap's control routes (`/unload`, `/running`, `/logs`, `/ui`, `/metrics`
and its `/api/…` routes), to its `/comfyui` and `/audiocpp`, or through
`/upstream/` to another model get a 404. inginx cannot know the control routes
of other backends, so avoid broad `*` rows there.

#### Converting bodies

A row can also translate between two API formats: choose it under *Bodies* when
you add the path. There is one conversion, *OpenAI Decisions → System One*, for
clients that call `/v1/decisions` with a decision model that only answers
`/v1/systemone`:

```
/v1/decisions  →  /v1/systemone   (OpenAI Decisions → System One)
```

- Predicate, choice and score questions are converted, and the answers come
  back in the order of the questions.
- `prompt_cache_key`, `prompt_cache_options`, `safety_identifier` and an image's
  `detail` have no counterpart and are dropped. The cached token counts in the
  answer are always 0.
- Images are passed on from the `content` of input messages, as `image_url`
  parts. Images in instructions or tool outputs are refused with a 400, and so
  are the choices `true` and `"true"` in one question.
- The request log keeps what the client sent and what the backend answered,
  each in its own format.
- If the backend leaves a question unanswered, the client gets a 502.

## Anthropic backends

Add the backend under *Backends* with *API* set to *Anthropic-compatible*, for
Anthropic itself `https://api.anthropic.com/v1` and your API key. Its models
come from `/v1/models` as with any backend, so a server without that route
shows none. Then set the prices under *Cost*: the default is electricity.

inginx sends the key as `x-api-key`. Clients may send their inginx key that way
too, instead of `Authorization: Bearer`.

**`/v1/messages`** and `/v1/messages/count_tokens` pass through unchanged except
for the model name, with every feature of the backend. Use them for clients that
speak Anthropic's format.

**`/v1/chat/completions`** is translated, streamed or not: text, images, PDFs,
tools, JSON schemas, `reasoning_effort` and usage with cached tokens.

- `max_tokens` is 32,000 if the client sets none, because Anthropic requires one.
  For a model that allows less, the client has to set it.
- `temperature`, `top_p`, `seed`, penalties, `user`, `strict` and an image's
  `detail` are dropped.
- Audio, `n` above 1, `json_object` and tools other than functions are refused
  with a 400.
- Thinking, if the backend returns it, arrives as `reasoning_content`. It is not
  sent back with the next request, so the model does not see its earlier
  thinking between tool calls. `/v1/messages` has no such limit.
- System messages are moved to the start of the conversation. With prompt
  caching, one that changes or is added later makes the cached conversation useless.
- The request log keeps what the client sent and what the backend answered, each
  in its own format.

### Prompt caching

Whether a prompt is cached is up to the client: inginx adds no marks of its own.
In a chat completion the client asks for it with Anthropic's `cache_control`,
which is not an OpenAI field. The simplest form is one at the top level. It caches
the whole prompt, and the next request of the conversation reads it from there:

```json
{
  "model": "claude-opus-5-6",
  "cache_control": {"type": "ephemeral"},
  "messages": [{"role": "user", "content": "Hello"}]
}
```

With OpenAI's Python client that is `extra_body={"cache_control": {"type":
"ephemeral"}}`. To cache up to a certain point, put `cache_control` on a content
part of a message or on an entry of `tools` instead. `"ttl": "1h"` in it keeps the
cache for an hour instead of five minutes. Short prompts are not cached; the
minimum depends on the model. The answer's usage has
`cached_tokens` and `cache_write_tokens` under `prompt_tokens_details`.

Anthropic charges 1.25 times the input price for writing to the cache, twice the
input price with `"ttl": "1h"`, and a fraction of it for reading. Enter these
prices under *Cost*.

A [route mapping](#route-mappings) row for `/v1/chat/completions` turns the
translation off for its models. Other OpenAI routes, such as `/v1/responses`, are
not translated. The other direction, Anthropic clients with models of an
OpenAI-compatible backend, works only if that backend serves `/v1/messages` itself.

## Manual models

*Routes* → *Add model* adds another public name for a backend model: alias,
backend model (from the list the backend gave at its last sync), and
optionally a route mapping. Several entries may point at one backend model,
for example with different mappings. Sync never creates or deletes them.
A model the backend does not list, such as a llama-swap `unlisted` one,
cannot be added. An entry added while the backend's models are suspended as
unreachable starts suspended too.

## Suspended models

A model is suspended when its backend answers and no longer lists it, or when
the backend's `/models` request fails twice in a row, however far apart the
two syncs are. One failure is only shown on *Backends*. Clients don't see a suspended model: it is gone from
`/v1/models`, and requests for it get `404 model_not_found`. *Routes* shows
it with the reason. Alias, key grants and mapping are kept, and it is active
again as soon as a sync finds it.

If another backend lists a model that its own backend no longer does, the
entry moves there with alias, grants and mapping. This applies to synced
entries that kept the backend's name as their alias, and not while the old
backend is merely unreachable.

A backend with a suspended model or a failed sync is asked again every 30 s. With
`model_sync_interval_secs = 0` there is no automatic sync at all; use *Sync
from /models*. Delete a suspended model on *Routes* if it is not coming back.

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

### Speed and cost

Each backend has a cost type, set under *Backends* → *Cost*:

- **Electricity**, the default, for hardware of your own.
- **Price per token** for paid APIs: a price per million input, cached input and
  output tokens for the whole backend, and other prices for single models. Writing
  to the provider's prompt cache can have prices too, one for the usual duration
  and one for an hour. Left empty, a write costs as much as input.
- **Flat fee** for subscriptions: a request adds no cost. The fee itself is not
  counted anywhere.

For electricity, inginx measures how long the backend works on each request: GPU time × rated power × price per kWh. The defaults are
250 W (an RX 6800 XT) and 0.37 per kWh (the BDEW average for German households
in 2026). Change them under *Settings* → *Inference cost*.

Changed prices, rates and cost types also apply to earlier requests. No currency
is shown, and costs of all backends are added up without conversion. So enter
token prices in the currency of your price per kWh, even if the provider bills
in another one.

- The dashboard and key pages show cost and GPU time, and for each model
  tokens/s, time to first token, and the cost per million input, output and mixed
  tokens. The log shows the same per request, and its newest page updates itself
  every two seconds.
- One backend counts as one GPU at full rated power. Requests that run at the
  same time share the time. If a backend works on one request at a time, set its
  concurrency limit, or waiting requests are charged as if they were running.
- Input and output are told apart by llama-server's `timings`, otherwise by the
  first token of a streamed reply. A reply with neither has only a mixed price.
  Without `timings`, input includes the time it takes to load a model.
- Token prices need exact token counts from the backend. A request without them,
  such as a stream the client broke off, shows no cost although the provider may
  bill it. Cached input and cache writes are known only from requests made since
  inginx records them; earlier ones count as input.
- Backends with token prices or a flat fee have no GPU time.
- Prices and tokens/s use only requests with exact token counts. Failed requests
  cost nothing; requests from before this feature have no GPU time.
- Idle power, the rest of the machine and hardware are not included.

## Retention & export

*Settings* → retention prunes request logs hourly by max age and/or a cap on
stored data, with a separate (default: unlimited) age limit for the usage
rollup. The database file does not shrink: SQLite reuses the freed space for
new requests. Export (GUI or `GET /admin/export?format=native|otel&from=&to=&key=&model=`,
admin session required) produces:

- `native` — one JSON object per request with full decompressed payloads.
- `otel` — one OTLP/JSON `resourceSpans` line per request following the
  OpenTelemetry GenAI semantic conventions (`gen_ai.request.model`,
  `gen_ai.usage.input_tokens`, prompt/completion span events, deterministic
  trace IDs).

Both include the measured GPU, first-token and generation times.

## Notes

- Upgrading: voice maps and upstream paths are gone, without conversion.
  Recreate an upstream path as a [route mapping](#route-mappings) row. The old
  path was relative to the backend URL and the new one is relative to
  `{root}`, so `/inference` becomes `/v1/inference`.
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
