# Turmoil integration experiment

Run the focused tests with `cargo test -p ckb-sync --lib relayer::tests::turmoil::`.
The scenarios exercise the real Relay and Sync handlers over Turmoil TCP, including
transaction announcements, requests and replies, held links, and a three-block
exchange between independent Sync states. Two tests compare selected event traces
from fresh processes with the same seed.

This is a protocol-level experiment, not a full node simulator. Tests explicitly
forward messages between a recording protocol context and Turmoil sockets; they do
not exercise Tentacle framing, handshake or actual connection callbacks. The
fixtures still use real chain service threads, storage and system time. The relay
transaction assertion checks that the requested transaction becomes known to Sync;
it does not assert successful tx-pool verification or persistence. These real-world
components can introduce nondeterminism that the selected trace cannot observe.

Sync handlers normally call `block_in_place`, which panics in Turmoil's current-thread
runtime. The test-only `inline_blocking_for_simulation` switch executes those same
synchronous functions inline. Block selection first obtains an asynchronous snapshot
of pending compact blocks; the normal path locks per comparison. This changes
scheduling and can observe a different state if other real threads mutate the map.
Inline database operations may block the simulated world. The default and non-test
path retain `block_in_place` and the normal pending-block lock behavior.

The seeded trace comparisons cover the listed scenarios and recorded events only.
Further integration needs a controlled clock and network adapter at the actual
protocol boundary, broader block download and failure/recovery coverage, and
an audit of real threads and I/O before claiming whole-node replay.
