# AGENTS.md

inginx is a single-binary, OpenAI-compatible inference proxy for self-hosted AI backends, for one operator who wants API keys, usage metering and request logs without a heavier gateway.

## Rules

This app follows the overcuriousity dev manifest **v2026.11.3**:
https://github.com/overcuriousity/overcuriousity-dev-manifest/tree/v2026.11.3/manifest

- Language: rust. Kind: web. Profile: workbench.
- Read the manifest files in number order before changing UI, security or ops.
- Before declaring work done, run `manifest/99-review-checklist.md` and `oc-check .`.

## Deviations

| Rule | Deviation | Why | Status |
|---|---|---|---|
| STK table | maud instead of Askama, rusqlite instead of sqlx, no utoipa/OpenAPI, no MCP. | Existing code; owner decision against rewrites. | accepted |
| STK-14 | `anyhow` instead of one `thiserror` type; `tracing` is used. | Existing code. | planned |
| SEC-01 | CSP differs from the manifest's (`default-src 'self'`, no `data:` images, no `manifest-src`/`worker-src`). | Not aligned yet. | planned |
| SEC-07 | Session cookie is `inginx_session`, not `__Host-inginx-session`. | Not aligned yet. | planned |
| SEC-09 | No origin check; CSRF relies on SameSite. | Not aligned yet. | planned |
| SEC-10 | No Host check (421). | Not aligned yet. | planned |
| SEC-11 | `trust_proxy_headers` is a switch, not a `trusted_proxies` list. | Not aligned yet. | planned |
| SEC-12 | Rate limits cover admin login and failed API keys, not API traffic or bodies per route. | Not aligned yet. | planned |
| SEC-14 | API keys are SHA-256 hashed with an `igx_` prefix, not `<prefix>_<id>.<secret>` with argon2. | Not aligned yet. | planned |
| INT-03 | Delete confirmations use the browser's own `confirm()` via `hx-confirm`. | Not aligned yet. | planned |
| LAY-15 | The live request log polls every 2 s instead of using SSE. | Simplest for one operator. | planned |
| OPS-16 | Default `listen` is `0.0.0.0:8080`, not loopback. | Not aligned yet. | planned |
| COD-06 | TOML only; no `INGINX__SECTION__KEY` overrides or `*_FILE` secrets. | Not aligned yet. | planned |
| OPS-08 | `install.sh` downloads from the network and has no `--archive` mode or update/rollback. | Not aligned yet. | planned |
| OPS-12 | No `check-config` subcommand. | Not aligned yet. | planned |
| VIS-13 | Inter instead of Atkinson Hyperlegible Next. | Re-skin pending. | planned |
| VIS-17 | Root font size is `16px`. | Re-skin pending. | planned |
| VIS-02 | No contrast unit test. | Re-skin pending. | planned |
| COD-02 | Long narrating comments in places (`src/ratelimit.rs`, `src/admin/pages.rs`). | Not trimmed yet. | planned |

## Layout

- `src/proxy.rs` the OpenAI-compatible proxy; `src/admin/` the admin GUI (maud pages, auth, passkeys).
- `src/routes.rs` which backend URL a client path maps to, and route mapping storage; `src/admin/routes.rs` the Routes page.
- `src/convert.rs` body conversions between API formats, chosen per mapping row.
- `src/anthropic.rs` chat completions for Anthropic-compatible backends: request, answer and stream.
- `src/gpu.rs` GPU time per request; `src/cost.rs` cost type per backend, rates and cost formulas.
- `src/db.rs` SQLite; `src/logstore.rs` request log; `src/export.rs` JSONL and OTLP export; `src/ratelimit.rs` lockouts.
- `src/tunnel.rs` open WebSocket connections: relays their bytes, lists them, ends them at shutdown.
- `assets/` CSS, JS, vendored htmx and uPlot. `tests/integration.rs` end-to-end tests.

## Commands

- `cargo fmt --all --check`
- `cargo clippy --all-targets -- -D warnings`
- `cargo test`
- `cargo deny check`
- `cargo about generate --locked about.hbs > THIRD-PARTY-LICENSES` after dependency changes.
