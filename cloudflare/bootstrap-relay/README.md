# Bootstrap rendezvous

One Durable Object matches two WebSockets by invitation. Each sends at most
three binary JSON messages of at most 512 bytes each. They carry an ephemeral
endpoint ID and STUN port, a direct connection result and, only on failure,
an iroh home relay URL or approval of the hosted relay. The Worker supplies the IPv4 address it observes for
the WebSocket. IPv6, proxies and destination-dependent NAT can require fallback.
The computers compare a separate name derived from the QUIC session before exchanging any project data. The Worker cannot grant access.

Install the Rust `wasm32-unknown-unknown` target and `wasm-bindgen-cli` 0.2.131.
Run `npm install`, `npm run signer` and `npx cf dev` here. From a second terminal run
`node --test worker.test.js`. The tests expect port 5173 unless you set
`RELAY_URL`. Build with `npx cf build`.

For deployments, configure rate limits on upgrades and watch Durable Object
usage. Each invitation has a ten-minute alarm and admits only one pair.
Request URLs contain short-lived invitations. Avoid recording them.
Pass the Worker's `wss://` origin to both commands with `--rendezvous`.
Only numeric loopback addresses support plain `ws://` for local testing.

To choose the fallback, add `--relay https://relay.example.org` on both
computers. Run iroh separately with TLS. Budget for encrypted Git traffic
when direct connections fail. Limit per-client rates, cap aggregate outbound
traffic at the host and monitor usage. The Worker cannot enforce those limits
or prevent unrelated clients from using an open relay.

## Optional authenticated fallback

The default build requires no secrets. Peers use their own iroh settings.
For authenticated fallback use `--mode hosted` with `cf dev`, `cf build` and
`cf deploy`. Only this mode declares the two required secrets. For shared
relays, enable authentication on the relay and set two Worker secrets.
`IROH_SERVICES_API_SECRET` holds the project key. `IROH_RELAY_URL` holds the
HTTPS relay origin. Configure both together. Keep the key out of client builds,
source control, logs and invitation URLs. Community relays are public and
cannot enforce this access policy.

When both peers opt into hosted fallback and at least one reports a direct
failure, the Worker waits for both users to approve the relay. It then issues two relay-only grants. Each is bound to one
ephemeral endpoint and expires after 120 seconds. This limits when a client
can authenticate. It does not cap connection duration or bytes transferred.
An explicit `--relay` skips issuance. Clients ask before using a Worker-supplied
relay origin.

A private Durable Object serializes grant decisions. Each distinct
`CF-Connecting-IP` gets six pairs per UTC hour. The project gets 100 pairs
per UTC day. The daily counter and IP entries are deleted after 24 hours.
Peers can fake a failed connection. These limits slow abuse and can affect
people behind shared NAT. Monitor egress separately.

Use `TEST_GRANTS=1` only against a fresh local hosted test instance configured with a
disposable key and `https://paid.invalid/` as the relay. The test consumes the
hourly allowance. Never run this test against a live project.
