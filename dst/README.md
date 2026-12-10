# CKB simulation runner

Run `cargo run -p ckb-dst -- 7 3` to synchronize a three-block fixture between
two nodes over Turmoil TCP. The arguments are the seed and the fixture height
(1–100). `cargo test -p ckb-dst` checks the executable in a separate process.
Add `hold` as a third argument to hold the link for two virtual seconds before
releasing it, then require synchronization to complete. The default is `none`.
Use `hold-connected` to hold an established connection for two virtual seconds;
the relay workload is submitted only after the link is released.
Use `hold-block` to hold an in-flight block response past the download timeout;
the runner requires the block request timestamp to advance before releasing the
link and completing synchronization.
Use `reconnect` to disconnect an established session and require the outbound
service to reconnect before the workload completes.
Use `dial-failure` to fail the first outbound attempt and require a later retry
to connect and complete the workload.
Add `relay` as the fourth argument to submit a transaction after synchronization
and require it to appear in the follower's transaction pool. For example,
`cargo run -p ckb-dst -- 7 12 hold relay`. This workload needs a height with a
spendable cellbase; the default fourth argument is `sync`.

The nodes run real Tentacle, Identify, Ping, Discovery, Time, Sync, Relay,
transaction pool and chain services, plus a real LightClient server queried by a
scripted client. Completion requires a Time message and a LightClient response
matching the source tip. The fixture inserts source blocks with verification
disabled; the follower downloads through the normal Sync path. The runner binds
the virtual listener, and the real outbound peer service initiates the initial
connection through the Turmoil transport adapter. Blocking chain workers, storage,
handshake randomness and some scheduling remain outside Turmoil, so a seed does
not yet guarantee full deterministic replay. For the broader integration tests
and their limits, see `sync/src/relayer/tests/turmoil.md`.
