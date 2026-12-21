# Airgapped install

Every release can be installed on a machine with no network access.

## What to carry across

| File | Purpose |
|---|---|
| `inginx-<version>-x86_64-unknown-linux-musl-offline.tar.gz` (or `aarch64`) | static binary, systemd unit, nginx template, example config, licences, `SHA256SUMS` |
| `SHA256SUMS` | checksums of the release files |
| `inginx-<version>-src-vendored.tar.gz` | optional: source with every dependency vendored |

Check them on the connected machine: `sha256sum -c SHA256SUMS --ignore-missing`. Build provenance: `gh attestation verify <file> --repo overcuriousity/inginx`.

## Install

`install.sh` downloads from GitHub and has no offline mode yet. Install from the bundle by hand:

```sh
tar xzf inginx-<version>-x86_64-unknown-linux-musl-offline.tar.gz
cd inginx-<version>-x86_64-unknown-linux-musl
sha256sum -c SHA256SUMS
sudo install -m 0755 inginx /usr/local/bin/inginx
sudo install -m 0644 inginx.service /etc/systemd/system/inginx.service
sudo mkdir -p /var/lib/inginx && sudo cp config.example.toml /var/lib/inginx/inginx.toml
sudo systemctl daemon-reload && sudo systemctl enable --now inginx
```

The unit reads `/var/lib/inginx/inginx.toml` (`INGINX_CONFIG`).

## Update and rollback

Replace `/usr/local/bin/inginx` with the new binary and restart the service. Keep the old binary to roll back. Back up the database file before an update.

## TLS

inginx speaks plain HTTP. Put a reverse proxy in front (`nginx.conf` in the bundle) with a certificate from a local CA or a self-signed one, and set `X-Forwarded-Proto: https`.

## Offline build

```sh
tar xzf inginx-<version>-src-vendored.tar.gz && cd inginx-<version>
cargo build --release --offline --locked
```
