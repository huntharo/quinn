# Congestion controller experiments

CUBIC remains the default. The existing `BbrConfig` remains the only controller with Careful Resume. For a separate, experimental sender, select a version per transport configuration.

```rust
use quinn::{TransportConfig, congestion::{BbrVersion, ModelBbrConfig}};
use std::sync::Arc;

let mut transport = TransportConfig::default();
transport.congestion_controller_factory(Arc::new(ModelBbrConfig::new(BbrVersion::V2)));
```

## Implementation

* Each ACK-eliciting QUIC packet gets a send callback with its own byte count and prior bytes in flight. A default method forwards to existing controllers. Custom controllers relying on the old aggregate send callback frequency should review this change.
* Every tracked packet carries an optional 64-bit delivery token. The model keeps a separate capped deque of 65,536 records per sender, with 64 entries of reordering history behind the latest ACK. Evicted packets contribute delivered bytes but cannot anchor a rate sample. Deque capacity can remain allocated after the path slows. Cloning a controller copies this history.
* An ACK batch samples the newest eligible send. The divisor is the longer of the send and ACK intervals. The sender discards zero or sub-minimum-RTT intervals and suppresses downward app-limited updates. Packet rounds use the sender's token sequence across QUIC packet number spaces.
* The model requests pacing in bytes per second. Quinn's pacer bounds the burst and applies the configured path rate cap. The generic pacer still handles bootstrap, CUBIC and legacy BBR.
* V1 uses a ten-round bandwidth filter, a high/low gain pair and six nominal neutral RTTs. V2 and V3 use Down, Cruise, Refill and Up, a two-cycle maximum, inflight limits and headroom. V2 also cuts the short-term bandwidth bound. V3 changes startup and drain gains, loss exit thresholds and the probe plateau test.
* These are independent experimental implementations. The [BBR draft](https://datatracker.ietf.org/doc/draft-ietf-ccwg-bbr/) and Google QUICHE informed the design. The loss callback reports aggregate bytes and events, so the sender approximates the flight at loss. ECN is a boolean signal. Recovery, idle handling, ACK aggregation and probe scheduling are simplified. Version names describe algorithm families. No equivalence with Linux, QUICHE or the complete draft has been established.

## Tests

```sh
cargo test --locked -p quinn-proto --lib
cargo test --locked -p quinn-proto --lib congestion_scenarios::matrix -- --ignored --nocapture
cargo llvm-cov --locked -p quinn-proto --lib --lcov --output-path target/cc.lcov
```

The regular gate transfers 512 KiB per sender over clean and lossy links, checks ordered content and FIN, and enforces event and clock budgets. The extended matrix transfers 4 MiB. The production connection, packet protection, ACK, pacing and recovery paths run under a manual clock. The FIFO serializes each datagram after the handshake and permits 100 ms of backlog per direction. Seed 569 controls probes and forward drops, 570 controls reverse drops. TLS and connection identifiers can still vary. The comparison measures virtual completion time, not host CPU.

## Socket benchmarks

```sh
cargo build --locked --release -p bench --bin transport --features fast-apple-datapath
set --
for cc in cubic legacy v1 v2 v3
do
    set -- "$@" --variant "$cc" target/release/transport 0 default --controller "$cc" "$cc"
done
python3 bench/transport_matrix.py "$@" --mtu 1452 --rounds 7 --mib 64 --loss-mib 8 --timeout 10
```

Use the Apple feature on supported macOS hosts only. For Linux build without it. In a disposable network namespace with only loopback up, MTU 1500, netem available and permission to configure that private interface, run the following Linux comparison.

```sh
python3 bench/bbr_matrix.py wan 3 target/release/transport --controllers legacy v1 v2 v3 --mib 64
```

This changes offload and qdisc settings on the private loopback. Use a fresh namespace for each invocation. The runner shuffles order, sets 40 ms each way and tests both clean and 1% random loss. The shuffle seed does not fix the kernel loss sequence. Adding `cubic` includes its lossy arm, which can take minutes. All equal-window comparisons use 14,520 bytes at MTU 1,452. Results and limitations are in [the ledger](../PERF_LEDGER.md).

Redirect each runner's stdout to a separate JSONL file. To print Markdown tables of medians, use the following commands. The report checks each observed case for missing rounds, duplicate rows, wrong arm sets and logged errors. Keep the raw JSONL to inspect outliers, per-peer CPU and round order.

```sh
python3 bench/congestion_report.py mac.jsonl --rounds 7
python3 bench/congestion_report.py linux.jsonl --rounds 3 --controllers legacy v1 v2 v3
```

### Replaying a loss distribution across revisions

On a disposable Linux loopback as above, use a kernel and `tc` supporting netem seeds and JSON statistics. LinuxKit 7.0.14 with iproute2 6.15.0 worked in the December 13 run. Use distinct filenames for each binary.

```sh
python3 bench/bbr_matrix.py wan-loss 8 target/cpu/base-linux target/cpu/candidate-linux \
  --controllers v1 --mib 64 --loss-seed 569 > loss.jsonl
```

Use paths with a directory component such as `target/cpu/base-linux` when the binaries are outside PATH. All arms in block 1 share seed 569. Discard that warm-up and compare blocks 2 through 8 by binary and round. The runner verifies the seed reported by the kernel and logs the total qdisc drops. Both directions share one queue. Different ACK schedules and transfer lengths can change which packets are dropped, even for identical seeds.
