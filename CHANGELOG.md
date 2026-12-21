# Changelog

All notable changes are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions are CalVer `YYYY.M.N`.

## [Unreleased]

### Changed
- Releases are cut by pushing a `vYYYY.M.N` tag, never on every push.
- Releases carry static musl binaries for x86_64 and aarch64, offline bundles (systemd unit, nginx template, example config) with `SHA256SUMS`, a vendored source archive and build-provenance attestations. `install.sh` supports aarch64.
- `examples/inginx.service` moved to `deploy/inginx.service`.
- Removing a passkey asks for its name to be typed (`Passkey #3`) in a dialog, and the server checks the name, instead of a browser `confirm()` (manifest INT-02, INT-03).
- Colours are defined only in `assets/00-tokens.css`; vendored htmx and uPlot moved to `assets/vendor/`. `oc-check` reports no findings and now fails CI instead of only warning.

### Added
- `AIRGAP.md`: installing from an offline bundle.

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
