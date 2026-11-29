# Changelog

All notable changes are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions are CalVer `YYYY.M.N`.

## [Unreleased]

## [2026.11.0] - 2026-11-29

### Changed
- Versions are CalVer `YYYY.M.N`; releases are cut by pushing a tag, never on every push.
- Releases carry static musl binaries for x86_64 and aarch64, offline bundles with `SHA256SUMS`, a vendored source archive and build-provenance attestations. `install.sh` supports aarch64.

- Follows manifest v2026.11.3: `AGENTS.md` with deviations, `SECURITY.md`, `THIRD-PARTY-LICENSES`, `config.example.toml`.
- CI from the manifest template: actions pinned to commit SHAs, cargo-deny, MSRV, shellcheck, static musl builds for x86_64 and aarch64, oc-check.
- `unsafe_code` forbidden; `unwrap` and `expect` denied outside tests. A failed SIGTERM handler now logs a warning instead of aborting.

### Added
- `AIRGAP.md`.

### Removed
- The rolling `nightly` release and `INGINX_CHANNEL`.

### Security
- url 2.5.9 (RUSTSEC-2026-0592).

## 0.1.6 and earlier

See the GitHub releases `v0.1.0` to `v0.1.6`.
