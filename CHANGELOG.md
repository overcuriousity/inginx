# Changelog

All notable changes are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions are CalVer `YYYY.M.N`.

## [Unreleased]

## [2026.12.11] - 2026-12-28

### Added
- A backend can be Anthropic-compatible (*Backends* → *Add backend* → *API*), including Anthropic's own API. Chat completions from OpenAI clients are translated for it, with streaming, tools, images, PDFs and JSON schemas. Prompt caching is up to the client, which asks for it with `cache_control`. Requests to `/v1/messages` pass through in Anthropic's format. Existing backends stay OpenAI-compatible.
- Token prices can include writes to the provider's prompt cache (*Backends* → *Cost*), with a price of its own for those kept for an hour. The request log and the export have the number of tokens written. Without these prices a write costs as much as input, as before.
- API keys are also accepted in the `x-api-key` header.

### Changed
- Usage in Anthropic's format is counted fully: cached input is part of the input, and streams have exact counts. Tool calls in that format are listed under *Tools*.

## [2026.12.10] - 2026-12-27

### Added
- Each backend has a cost type (*Backends* → *Cost*): electricity as before, a price per million input, cached input and output tokens with exceptions for single models, or a flat fee, where a request adds no cost. Requests to backends that are not charged by electricity no longer count as GPU time. The type also applies to earlier requests. Without the setting nothing changes. Costs of all backends are added up without converting currencies.
- The request log keeps the backend, its name for the model and the number of cached input tokens. The export has the cached tokens as `cached_tokens` and `inginx.cached_tokens`.

## [2026.12.9] - 2026-12-24

### Added
- When a request of a model with priority ends, its queue holds the free slot for 3 seconds, so that a follow-up request for the same model can go before a request for another one. This saves the model switches between the steps of a conversation with tools. Other models with priority still go at once, and a request that has waited 120 seconds is held back no more. The time is set per queue (*Backends* → *Hold after priority*, 0 turns it off), the defaults with `queue_hold_secs` and `queue_hold_max_wait_secs`. The queue view shows a held slot. Queues without priority models work as before.

## [2026.12.8] - 2026-12-24

### Added
- The dashboard and the *Backends* page draw each queue as a bar with one block per request: the running ones, free slots, then the waiting ones in the order they are expected to run. Every model has its own colour, repeated in the table below the bar.

### Changed
- The queue view updates as soon as a request arrives, starts, ends or gives up, and its times count every second. The server announces changes on `/admin/live` (server-sent events). If a reverse proxy holds these back, the page asks every two seconds as before.

## [2026.12.7] - 2026-12-24

### Added
- A model can have priority (*Backends* → *Routes and queues* → *Order*). Its requests go before all others waiting in the same queue, but the running request is finished first. The queue view marks them, and a switch they cause has the reason "priority". Without the setting nothing changes.

## [2026.12.6] - 2026-12-24

### Added
- A route mapping row can convert bodies between API formats. The first conversion, *OpenAI Decisions → System One*, lets clients of `/v1/decisions` use decision models that only answer `/v1/systemone`. Existing rows pass bodies unchanged.
- WebSocket connections pass through, such as `GET /v1/realtime?model=<alias>` for live voice. The model comes from the query string and is checked against the key. A connection stays out of the backend's queue and has no total time limit; it ends after `upstream_stream_idle_secs` without traffic. The dashboard lists the open ones, and each leaves one row without contents in the request log when it ends.

### Fixed
- The value of a `Sec-WebSocket-Protocol` header, which can carry a token, is redacted in the request log.
- The filter on the *Tools* pages failed with "cannot parse integer from empty string" when no key was chosen. An empty key now means any key there, in log exports and in the chart data, as it already did in the request log.

## [2026.12.5] - 2026-12-24

### Added
- A backend can have more queues beside its main one, each with its own concurrency limit. *Backends* → *Routes and queues* moves a model to another queue, or lets a second name of a model share its route. Requests already waiting move with their model, and those of a deleted queue to the main queue, with the time they have waited.
- A key that has occupied a queue for 60 s while another key waits hands the next slot to that key, even if this ends a series of requests for one model. The default is `queue_key_turn_secs`.
- The switch time and the key turn can be set per queue on the *Backends* page.
- The *Backends* page and the dashboard show the running requests, the waiting ones per model and key, the next switch and the last ten switches with their reason. They update themselves every two seconds.

### Changed
- When a series ends, the models with waiting requests take turns. Before, the model waiting longest went next.

## [2026.12.4] - 2026-12-24

### Fixed
- The size limit in *Settings* → retention compared the size of the database file, which never shrinks. Once the file had grown past the limit, every hourly run deleted all logged requests. The limit now counts stored data only.

## [2026.12.3] - 2026-12-22

### Added
- Electricity cost of inference: per request in the log, per model and key on the dashboard, and as a chart. It is GPU time × power × price per kWh, by default 250 W and 0.37, both editable in *Settings*. Requests logged before this version have no GPU time.
- Tokens per second, time to first token and GPU time, per request and per model, and the cost per million input, output and mixed tokens per model.
- The newest page of the request log updates itself every two seconds. *Live* pauses it.
- Exports include the measured times.
- The API keys page shows when each key was last used, and its table can be sorted by any column.

### Changed
- An htmx request with an expired session answers `401` and moves the page to the login, instead of putting the login page into the element that asked.
- API keys revoked more than 30 days ago are no longer listed on the API keys page.

### Fixed
- The favicon was black on dark browser tabs.
- Filtering the request log without choosing a key answered `400`.

## [2026.12.2] - 2026-12-22

### Added
- llama-server's root routes (`/completion`, `/completions`, `/infill`, `/embedding`, `/embeddings`, `/rerank`, `/reranking`, `/tokenize`, `/detokenize`, `/apply-template`) and llama-swap's `/upstream/<model>/…` are served, with the same key checks, queue, logging and metering as `/v1`. With `admin_listen` set, the public listener serves them too.
- Route mappings: named sets of `exposed path → backend path` rows, assigned per model on the new *Routes* page.
- Manual models: more public names for a model the backend lists, each with its own route mapping.
- llama-server's native token counts are used when a response has no `usage` object. `/tokenize`, `/detokenize` and `/apply-template`, also below `/v1/` and `/upstream/<model>/`, are never estimated: without counts they are logged with zero usage and source `none`.

### Changed
- A sync no longer deletes models the backend does not list, nor their key grants. It suspends them: hidden from clients and `404 model_not_found`, active again when listed. Models are also suspended when the backend's `/models` request fails twice in a row, until it succeeds, and when it lists none. A backend with a suspended model or a failed sync is asked again every 30 s. Duplicate synced entries are still removed.
- A synced model that its backend no longer lists moves to another backend that lists it, with its alias, key grants and mapping.
- Backends are synced at the same time instead of one after another, and never twice at once.
- A restricted key that leaves `model` out must have exactly one model, counting suspended ones. If that one is suspended, the `404 model_not_found` says that none of the key's models is available now.
- The model list moved from *Backends* to *Routes*.
- `stream_options.include_usage` is injected only on `/v1/…` paths.

### Removed
- Per-model voice maps and upstream paths. They are dropped without conversion. To recreate an upstream path, add a route mapping with the client's path (such as `/v1/audio/transcriptions`) as the exposed path and assign it to the model. The backend path now starts at the backend URL without `/v1`, so `/inference` becomes `/v1/inference`; `{path}` becomes `*`, as in `/v1/*` → `/v1/models/{model}/*`.

### Security
- A key limited to certain models that sends `model` in the query string now gets `400 invalid_query`, on `/v1` routes too: some backends route by it, past the model the key was checked for.
- A key limited to certain models gets `404 model_not_found` on `/upstream/<model>/…` when the backend also lists a model whose name is a leading part of that model's name (`org` and `org/m`): llama-swap may take the request for the other model.
- Clients cannot reach llama-swap's control routes (`/unload`, `/running`, `/logs`, `/ui`, `/metrics`, its `/api/…` routes) or, through `/upstream/`, another model than the one checked, unless a route mapping row spells that path out; the `*` of a row never leads there. Before, `/v1/unload` reached `/unload` on a backend whose URL was stored without `/v1`.

## [2026.12.1] - 2026-12-21

### Security
- A key limited to certain models could reach whatever the default backend serves by leaving `model` out, sending a body inginx could not parse, or calling an unknown `/v1/*` path. Such requests are now refused for scoped keys. The model checked against a key's grants is now always the model the backend receives, whatever the request's `Content-Type`.
- Multipart uploads are now framed by their boundary, and the `model` field is read the way backends' form parsers read it. Before, a `filename="model"`, an unquoted `name=model` or a second `model` part let a scoped key's upload reach a model it was not granted. Two `model` parts are now refused (`400 invalid_body`).
- A request path with a `.` or `..` segment, plain or percent-encoded, or an encoded `/` or `\`, is refused (`400 invalid_path`). Before, `/v1/%2e%2e/...` climbed out of a backend's base URL to the backend's own routes, such as llama-swap's `/upstream/<model>/` and `/unload`.

### Fixed
- A slow request-log write no longer holds up API key checks: the log writes on its own database connection, compresses bodies before taking it, and writes in batches.
- Under load the request log no longer drops whole records. Every request keeps its row and usage; only bodies may be dropped, and the row says so. Floods of rejected (401) requests are capped at 10 000 queued rows. A normal shutdown writes everything queued.
- A streaming request whose `stream_options` is not an object no longer drops the connection with a panic; it is forwarded untouched and its usage estimated.

### Added
- A backend can have a concurrency limit (backend card, "Concurrency limit"). Requests past it wait in a queue that keeps the model already loaded busy for as long as it has work, switches when another model's oldest request has waited 30 s (a model that takes over keeps the GPU at least that long), never runs two models at once, and serves the key with the least recent compute time first. A full queue answers `429 queue_full`; with `queue_max_wait_secs` set, a request that waits too long gets `503 queue_timeout`; both carry `Retry-After: 30`. Settings: `queue_switch_deadline_secs`, `queue_max_wait_secs`, `queue_fairness_window_secs`, `queue_max_waiting`, `queue_max_waiting_bytes`. Log rows record `queue_ms`; the backend card and dashboard show running, waiting and the hot model.
- Every `/v1` response carries `x-request-id`, the id of its log row (`/admin/logs/<id>`), including 401s and errors. The backend receives the same id in place of any the client sent.
- `log_queue_max_bytes` (default 256 MiB): bodies waiting to be logged. Rows past it are logged without bodies, shown as "Bodies dropped under load" and exported with `bodies_dropped`.
- A key that reaches exactly one model may leave `model` out; its requests go to that model. A scoped key with several models gets `400 missing_model`, as with OpenAI.
- `AIRGAP.md`: installing from an offline bundle.

### Changed
- Keys, grants, models and backends are served from memory and reloaded on every change, and every 30 s for edits made outside inginx. A revoke applies from the next request. If a change can't be loaded, API requests get `503 catalog_unavailable` until it can.
- Request bodies are held once in memory instead of copied for the backend, the retry and the log.
- Releases are cut by pushing a `vYYYY.M.N` tag, never on every push.
- Releases carry static musl binaries for x86_64 and aarch64, offline bundles (systemd unit, nginx template, example config) with `SHA256SUMS`, a vendored source archive and build-provenance attestations. `install.sh` supports aarch64.
- `examples/inginx.service` moved to `deploy/inginx.service`.
- Removing a passkey asks for its name to be typed (`Passkey #3`) in a dialog, and the server checks the name, instead of a browser `confirm()` (manifest INT-02, INT-03).
- Colours are defined only in `assets/00-tokens.css`; vendored htmx and uPlot moved to `assets/vendor/`. `oc-check` reports no findings and now fails CI instead of only warning.

### Removed
- The rolling `nightly` release and `INGINX_CHANNEL`.

## [2026.12.0] - 2026-12-21

### Changed
- Follows manifest v2026.11.3: `AGENTS.md` with deviations, `SECURITY.md`, `THIRD-PARTY-LICENSES`, `config.example.toml`.
- CI from the manifest template: actions pinned to commit SHAs, cargo-deny, MSRV, shellcheck, static musl builds for x86_64 and aarch64, oc-check.
- Dependencies updated, including maud 0.28 and rusqlite 0.44 (bundled SQLite 3.55). tokenizers stays on 0.23: 1.0 pulls in a BSL-1.0 crate and the unmaintained `fxhash`.
- `unsafe_code` forbidden; `unwrap` and `expect` denied outside tests. A failed SIGTERM handler now logs a warning instead of aborting.

### Added
- Backends' model lists are synced automatically at startup and every `model_sync_interval_secs` (default 600, 0 = off). A scheduled sync never empties a backend that has models. Each backend card shows when its models were last synced, or why the last sync failed.

### Fixed
- Running the installer again now restarts a running inginx, so an update takes effect; before, the old binary kept serving until the next restart.
- The `/models` fetch of a sync times out after 10 s instead of waiting indefinitely.
- Importing a backend's models no longer adds an upstream model again after its alias was renamed. The import is now a sync ("Sync from /models"): it adds new models, deletes models the backend no longer lists (with their key grants), removes duplicate rows earlier builds created, and reports names it skipped because they are already another model's alias.

### Security
### Fixed
- Importing a backend's models no longer adds an upstream model again after its alias was renamed. The import is now a sync ("Sync from /models"): it adds new models, deletes models the backend no longer lists (with their key grants), removes duplicate rows earlier builds created, and reports names it skipped because they are already another model's alias.

- url 2.5.9 (RUSTSEC-2026-0592).

## 0.1.6 and earlier

See the GitHub releases `v0.1.0` to `v0.1.6`.
