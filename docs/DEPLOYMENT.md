# Deployment

What has been run and what has not (see also OPERATIONS.md and SECURITY.md):
- Verified: building and running `qe-server` natively on Linux x86_64 (tests start the real
  binary, authenticate, kill it with SIGKILL and SIGTERM, restart it and check recovery).
- **Not run**: the `Dockerfile`, the container commands below, and the GitHub Actions workflow in
  `.github/workflows/ci.yml`. The build environment had a Docker client but no Docker daemon and
  no CI service. They are written to follow the verified native behaviour and are untested;
  expect to fix small things the first time they run.

## Requirements
Linux x86_64, Rust 1.89 or newer to build (built and tested with 1.97), no runtime libraries
beyond the C library. Plan memory as described in OPERATIONS.md.

## Native install
```
cargo build --release --locked
install -m 0755 target/release/qe target/release/qe-server /usr/local/bin/
useradd --system --home-dir /var/lib/qe --shell /usr/sbin/nologin qe
install -d -o qe -g qe -m 0700 /var/lib/qe /var/lib/qe/tmp /etc/qe
head -c 32 /dev/urandom | base64 > /etc/qe/token && chown qe:qe /etc/qe/token && chmod 0400 /etc/qe/token
```
systemd unit (not run here, written from the verified command line):
```
[Unit]
Description=query.engine server
After=network.target

[Service]
User=qe
ExecStart=/usr/local/bin/qe-server /var/lib/qe/main.qdb --listen 127.0.0.1:7878 --token-file /etc/qe/token --temp-dir /var/lib/qe/tmp
Restart=on-failure
KillSignal=SIGTERM
TimeoutStopSec=30
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/var/lib/qe

[Install]
WantedBy=multi-user.target
```
`SIGTERM` gives a clean shutdown with a checkpoint; a crash or `SIGKILL` is safe and costs log
replay time at the next start (docs/BENCHMARKS.md, recovery).

## Container (untested)
```
docker build -t query-engine .
docker run -d --name qe -p 127.0.0.1:7878:7878 -v qe-data:/data \
  -v /path/to/token:/run/secrets/qe_token:ro query-engine
```
The image runs as an unprivileged user (uid 10001), keeps data and spill files under `/data`,
listens on `0.0.0.0:7878` inside the container (publish it on loopback or behind a proxy, never
directly on a public interface), and uses `docker stop`'s SIGTERM for a clean shutdown. The
health check opens a TCP connection to the port.

## Network exposure
The protocol has no encryption (ADR 0007). Reach the server over loopback with an SSH tunnel
(`ssh -L 7878:127.0.0.1:7878 host`), a VPN, or a TLS terminating proxy in front of it. Do not
expose the port to an untrusted network, and keep the token file readable only by the service
account.

## Upgrades and backup
Stop the server, copy the database file (a clean stop leaves the log empty), install the new
binaries, start, run `qe main.qdb --check` with the server stopped or `PRAGMA integrity_check`
through a connection. There is no file format migration (format version 1 only).

## CI
The workflow builds, runs the tests, Clippy (warnings as errors), the documentation link check,
`cargo audit`, coverage and a Docker build. None of these jobs has run on a CI service; the same
commands were run locally except the Docker build (see docs/TESTING.md for results).
