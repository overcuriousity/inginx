# Changelog

All notable changes are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions are CalVer `YYYY.M.N` from the next release on.

## [Unreleased]

### Changed
- Follows manifest v2026.11.3: `AGENTS.md` with deviations, `SECURITY.md`, `THIRD-PARTY-LICENSES`, `config.example.toml`.
- CI from the manifest template: actions pinned to commit SHAs, cargo-deny, MSRV, shellcheck, static musl builds for x86_64 and aarch64, oc-check.
- Dependencies updated, including maud 0.28 and rusqlite 0.44 (bundled SQLite 3.55). tokenizers stays on 0.23: 1.0 pulls in a BSL-1.0 crate and the unmaintained `fxhash`.
- `unsafe_code` forbidden; `unwrap` and `expect` denied outside tests. A failed SIGTERM handler now logs a warning instead of aborting.

### Fixed
- Importing a backend's models no longer adds an upstream model again after its alias was renamed. The import is now a sync ("Sync from /models"): it adds new models, deletes models the backend no longer lists (with their key grants), removes duplicate rows earlier builds created, and reports names it skipped because they are already another model's alias.

### Security
### Fixed
- Importing a backend's models no longer adds an upstream model again after its alias was renamed. The import is now a sync ("Sync from /models"): it adds new models, deletes models the backend no longer lists (with their key grants), removes duplicate rows earlier builds created, and reports names it skipped because they are already another model's alias.

- url 2.5.9 (RUSTSEC-2026-0592).

## 0.1.6 and earlier

See the GitHub releases `v0.1.0` to `v0.1.6`.
