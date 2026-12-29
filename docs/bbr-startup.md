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
The `profiles` and `large_transfer` tests compare V2 with burst exit off and on.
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
deterministic packet numbers and seeded model probes. These comparisons use
the ordinary ACK policy. Rates below are in Mbps.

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

## Sensitivity to start time and ACK policy

The initial position within the 48 ms radio cycle matters. These additional
comparisons use all six slot boundaries and all six midpoints in the same
64-packet queue. The twelve offsets are deterministic cases, with the same
probe seed throughout. They carry no probability weights for any real radio.

```sh
cargo test --locked -p quinn-proto --lib tests::startup::sensitivity -- --ignored --nocapture
cargo test --locked -p quinn-proto --lib tests::startup::controllers -- --ignored --nocapture
cargo test --locked -p quinn-proto --lib tests::startup::large_phases -- --ignored --nocapture
```

The table reports medians over the offsets for 16 MiB. Each row varies one
sender setting relative to Model V2. All use the same Quinn receiver.
Arrival measures the batch containing the final STREAM frame. Confirmation
measures when the sender observes completion, which can include a delayed
ACK. The test also checks any datagrams still scheduled at confirmation
and verifies no later STREAM frames, no spurious losses and exact content.
The last column counts offsets with both fewer losses and earlier arrival
than ordinary V2 at the same offset.

| Sender | Losses | Arrival ms | Confirmation ms | ACKs received | Both improved |
| --- | ---: | ---: | ---: | ---: | ---: |
| Model V2 | 640.5 | 327.75 | 329.5 | 1057.5 | — |
| V2 with burst exit | 555.5 | 337.875 | 339.5 | 1079 | 1/12 |
| V2 with 16 packets, 1 ms | 604 | 324 | 326.5 | 635.5 | 6/12 |
| V2 with 16 packets, 2 ms | 608.5 | 322.625 | 327 | 642 | 7/12 |
| Model V1 | 3490.5 | 228.25 | 230 | 854.5 | 0/12 |
| Model V3 | 477.5 | 279.125 | 282.5 | 998 | 11/12 |
| CUBIC | 405.5 | 305.5 | 312 | 1051.5 | 5/12 |

Burst exit reduced loss at offsets 0, 24 and 28 ms. Only the last one
also finished earlier. Nine offsets were unchanged. The median paired
change in loss was zero. The difference of the two medians obscures this.

The two 16-packet rows above describe an earlier sender-request experiment
excluded from the current tests. It used the sender's UDP payload byte counter since
handshake completion, including retransmits and QUIC headers. At the first
sender wake after 1 MiB it requested threshold 15 and kept the receiver's
reordering threshold at 1. Both 256 KiB trials matched the control in all
recorded counters and times. This trigger did not handle a shift back to interactive traffic or mixed streams.

At offset zero both requests reduced ACKs from 1,018 to 653 but increased
losses from 649 to 816. At 10 Mbps the 1 ms deadline actually increased
ACKs from 5,910 to 6,715. At 100 Mbps with 20 ms RTT and a drop every
hundred packets, all three lost 119 packets. Sender confirmation took
1,817 ms normally and 1,861 or 1,960 ms with the requests. The clean
gigabit profile already batches many datagrams per wake and saw only one
fewer ACK, 590 to 589. ACK count alone is a poor throughput target.

At 128 MiB V3 delivered sooner at all twelve offsets but reduced losses at
only seven. Median losses rose from 949.5 to 1,157.5, while median arrival
fell from 2,670 to 2,495.5 ms. A single starting point would give a very
different impression. Offset zero had 787 losses with V2 and 78 with V3.
At 36 ms the counts were 595 and 1,198. The 16 MiB and 128 MiB cases
also have different flow control windows. Use the comparison within each
size to evaluate the controller.

## Independent transport comparisons

Separate clean-room measurements used the same variable-rate schedule,
starting at offset zero, with 16 MiB and each stack's ordinary ACK policy.
Times exclude setup and end at receiver delivery. The controls show how the
same sender performs on the clean 1 Gbps path. The loss control independently
drops 1% of forward datagrams on that link, with different seeds across stacks.

| V2 sender | Wi-Fi losses | Wi-Fi ms | Clean losses | Clean ms | 1% losses | 1% ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Quinn Model V2 | 649 | 315.75 | 0 | 161.75 | 114–127 | 177.75–187.75 |
| Cloudflare quiche 39247d72 | 611 | 306.25 | 0 | 166.50 | 110–133 | 171.75–175.25 |
| Google QUICHE 182f52b2 | 109–370 | 313–330.25 | 0 | 159.25 | 120–127 | 163.25–165.75 |

Quinn's seeded loss control uses seeds 0 through 4. The Cloudflare tests
used encrypted endpoints and scheduled individual releases up to 1 ms
ahead. Changing pacing integration alone moved the Wi-Fi result from 552
to 714 losses in its fine-grained runs. The Google tests used its controller,
pacer, ACK receiver and loss detector with modeled packetization and
retransmission, over three seeds. The Google harness omitted wire protection
and stream flow control. Initial windows, ACK policy, pacing integration and
simulators differ. These are diagnostics, with no socket, CPU or SSH results.
The measurements cannot rank libraries for Riser.

The event threshold alone does not explain the differences. All three clean-room
reviews counted a group of new losses as one event. The Linux review
found V1 in the local kernel tree and separately checked Google's TCP
v2alpha at a23c4bb5. Its loss exit also considers recovery and the
transmitted flight. The two QUIC implementations qualify loss exit by
bandwidth growth and whether the application limits the sender. Quinn uses
a simplified packet round and compares lost bytes with delivered plus lost
bytes in that round. Its [model limitations](congestion.md#implementation)
matter when interpreting these results. No TCP kernel was benchmarked here.
