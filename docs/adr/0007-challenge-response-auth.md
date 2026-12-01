# ADR 0007: Shared token challenge response authentication, no built-in TLS

Status: accepted. Evidence: tests/network.rs (authentication, replay, abuse tests).

## Decision
The server holds SHA-256(token). On connect it sends a random 256-bit nonce; the client proves
knowledge of the token with SHA-256(nonce ":" SHA-256(token)). The proof is compared in
constant time. The server never retains the token itself; the token must be at least 16
characters. Failed attempts are delayed and the connection is closed. The server refuses to
start without a token unless `--no-auth` is given with a loopback address.

## Consequences
* The token never crosses the network and a captured proof cannot be replayed on another
  connection (a different nonce).
* There is no encryption and no integrity protection of the traffic. An attacker on the path
  can read data and, after authentication, inject requests. Deployments must use loopback, an
  SSH tunnel, a VPN or a TLS terminating proxy (docs/SECURITY.md).
* Whoever holds SHA-256(token) can authenticate (pass-the-hash), so the stored hash is as
  sensitive as the token.
* There is one role: any authenticated client may run any statement. Per-user accounts and
  authorisation are not implemented.
