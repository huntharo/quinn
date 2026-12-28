# Model BBR v2 startup loss

## Reproduction

Run these tests from the repository root. They use Quinn's paired endpoints,
an in-memory link and virtual time. No host network settings are involved.

```sh
cargo test --locked -p quinn-proto --lib startup
cargo test --locked -p quinn-proto --lib tests::startup::profiles -- --ignored --nocapture
cargo test --locked -p quinn-proto --lib tests::startup::large_transfer -- --ignored --nocapture
```

The regular tests include a 4 MiB Wi-Fi regression and five 1 MiB controls.
The extended tests run the default policy first and then the opt-in policy.
The 128 MiB case buffers a full transfer on both ends. All runs verify byte
order, content, FIN and sender completion. The receiver's datagram deficit,
the simulated drops and the sender's loss count must agree. Time and event
limits bound stalled runs.

The anonymized Riser sample included 161 large transfers at Quinn
`fbf368bf6280281f1d77965ec85c2099157d1b88`. Of 28 with at least 500 declared
losses, 26 retained startup and 23 of those exceeded ten losses by the third
100 ms sample. In the 28, generated minus received exceeded declared loss by
3–5 datagrams. Counts span slightly different intervals. There are no packet
timestamps or measurements of queue depth, service rate or loss location.

## Assumptions

The [test link](../quinn-proto/src/tests/startup.rs) starts after handshake,
with a continuously writable stream, fixed 1,452-byte UDP payload limit,
deterministic packet numbers and seeded model probes. The sender uses
the ordinary ACK policy throughout. Rates below are in Mbps.

* The Wi-Fi case serializes packets onto a 1,000 Mbps access link, then
  through a 64-packet FIFO including the packet in service. Full queues
  drop arrivals. Each packet samples the service rate at its service start.
  The repeating 8 ms slots use 950, 650, 350, 800, 920 and 500 Mbps.
  Serialization charges 66 bytes of overhead per datagram.
* Propagation takes 1.5 ms each way. Data delivery is batched every 250 µs.
  The reverse link serializes at the access rate and batches ACK delivery
  every 500 µs. Timer wakes round up to 1 ms ticks. Incoming batches can
  wake either endpoint earlier. A burst is the largest group of datagrams
  generated in one sender wake, before serialization.
* The matrix varies queue depth, batching, radio schedule, rate, delay and
  periodic loss. The 100 Mbps, 20 ms RTT control uses 10 ms per direction
  and no drops, matching the supplied Network Link Conditioner settings.
  The periodic-loss control discards every hundredth forward datagram.
* This is a synthetic stress case. It omits radio retransmissions, endpoint
  CPU costs and application pauses. The measured aggregates motivate the
  symptoms to reproduce. They cannot identify which queue, if any, overflowed
  during a real transfer.

## What changed

Quinn can report many lost packets in one congestion callback. In the
64-packet simulation the first two affected rounds reported 44 and 17 full
packets lost in five callbacks each. Neither reached V2's eight-event
Startup threshold. At 30 ms the sender had already declared 61 losses but
still requested pacing at 1,048 Mbps on a 367 Mbps estimate. At 40 ms it
requested 2,494 Mbps and the simulated FIFO had dropped 178 packets. The
pacer's requested rate is distinct from the physical link rate. Disabling
the mild-loss recovery credit alone left the 16 MiB loss count at 649.

`ModelBbrConfig::startup_burst_loss_exit(true)` lets V2 use its existing
congestion response, including its in-flight upper bound and Drain, when a
round loses at least eight MTUs, loses more than 2% of delivered plus lost
bytes, and has minimum delivery RTT more than 25% above the path minimum.
This uses the existing model's round boundaries. It leaves the ordinary
event threshold, ECN, recovery credit, loss declarations and shared pacer
intact. It is **off by default** and ignored by V1 and V3.

```rust
use quinn::congestion::{BbrVersion, ModelBbrConfig};
let mut controller = ModelBbrConfig::new(BbrVersion::V2);
controller.startup_burst_loss_exit(true);
```

Install the controller with `TransportConfig::congestion_controller_factory`.
The [runtime ACK request](runtime-ack-frequency.md) is independent.

## Results and limits

Each cell compares the pin with burst exit enabled. Times are virtual
milliseconds through sender confirmation. All simulated losses below were
actual drops with zero spurious declarations.

| Profile | Declared losses | Losses by 300 ms | Completion ms |
| --- | ---: | ---: | ---: |
| Wi-Fi 64, 128 MiB | 787 → 68 | 563 → 61 | 2,620 → 3,184 |
| Wi-Fi 32, 16 MiB | 854 → 93 | 791 → 93 | 343 → 410 |
| Wi-Fi 64, 16 MiB | 649 → 61 | 563 → 61 | 317 → 374 |
| Wi-Fi 96, 16 MiB | 502 → 29 | 502 → 29 | 290 → 324 |
| Wi-Fi 128, 16 MiB | 379 → 379 | 379 → 379 | 274 → 274 |
| Wi-Fi 64, 4 MiB | 462 → 61 | 462 → 61 | 80 → 107 |
| 1 Gbps, 3 ms, 16 MiB | 0 → 0 | 0 → 0 | 163 → 163 |
| 10 Gbps, 3 ms, 16 MiB | 0 → 0 | 0 → 0 | 78 → 78 |
| 100 Mbps, 20 ms, 16 MiB | 0 → 0 | 0 → 0 | 1,569 → 1,569 |
| 10 Mbps, 20 ms, 16 MiB | 0 → 0 | 0 → 0 | 14,693 → 14,693 |
| 100 Mbps, 100 ms, 16 MiB | 0 → 0 | 0 → 0 | 2,151 → 2,151 |
| 100 Mbps, 20 ms, periodic loss, 16 MiB | 119 → 119 | 16 → 16 | 1,817 → 1,817 |

At 128 MiB the 64-packet case went from 95,344 generated and 94,557
received to 94,602 generated and 94,534 received. By 100/200/300 ms the
counts of declared losses were 462/492/563 and 61/61/61. The initial burst
of loss still occurs. Earlier Drain can leave the sender below returning
capacity. The 128 MiB transfer took 21.5% longer. One alternative that
paced at the bandwidth estimate after the same signal reduced early loss
but reached 3,443 losses over 128 MiB. It was discarded.

The option targets a specific loss pattern. Several service schedules
showed no improvement, including the deeper 128-packet case and the
250 Mbps trough in the extended matrix. These tests support a controlled
comparison of loss against completion time. They do not establish a
production throughput improvement or a cause of the observed Riser losses.
