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
* The model requests pacing in bytes per second. CUBIC requests two windows per smoothed RTT during initial growth after an eligible ACK. The generic pacer handles bootstrap, CUBIC after congestion and legacy BBR. A rate request still respects the configured path rate cap.
* Model V2 can restore up to one byte of recovery window per byte delivered in Startup when current-round losses are at most 2% of cwnd, there is no current-round CE signal and the latest positive delivery RTT is within 25% of the path minimum. Congestion window, loss debits and model limits still apply. Persistent congestion resets the model.
* V1 uses a ten-round bandwidth filter, a high/low gain pair and six nominal neutral RTTs. V2 and V3 use Down, Cruise, Refill and Up, a two-cycle maximum, inflight limits and headroom. V2 also cuts the short-term bandwidth bound. V3 changes startup and drain gains, loss exit thresholds and the probe plateau test.
* These are independent experimental implementations. The [BBR draft](https://datatracker.ietf.org/doc/draft-ietf-ccwg-bbr/) and Google QUICHE informed the design. The loss callback reports aggregate bytes and events, so the sender approximates the flight at loss. ECN is a boolean signal. Recovery, idle handling, ACK aggregation and probe scheduling are simplified. Version names describe algorithm families. No equivalence with Linux, QUICHE or the complete draft has been established.

## Receiver ACK behavior

Quinn can [group ACKs automatically](automatic-acks.md) during fast,
sustained stream transfers. This decision applies to incoming traffic and
does not require application configuration or a particular sender controller.

## Feeding a long path

Check both peers' flow-control settings and the application's write size before changing controllers. An 8 MiB stream window across 80 ms gives a theoretical ceiling of 100 MiB/s, even before accounting for the handshake, slow start and time spent returning credit. The connection window and local send budget can impose lower limits.

* Slice writes, including `AsyncWrite`, copy into independent blocks of at most 256 KiB. Each fully acknowledged block can release send credit as the acknowledged prefix advances.
* `write_chunk` and `write_chunks` retain the supplied storage. Prefer bounded application buffers to a single multi-MiB allocation. A slice can still keep its entire backing allocation alive. Raising `send_window` increases the per-connection memory budget.
* On Linux and Android the async driver may send up to 48 eligible segments per GSO operation at a minimum RTT of 20 ms or more. Platform, MTU and UDP payload limits still apply. At high direct pacing rates the pacer can batch two milliseconds of traffic on these longer paths. No extra application buffering is required.

See the [fixed-receiver comparison](../PERF_LEDGER.md#2026-12-13--isolating-the-cloudflare-sender-advantage) for the separate HTTP/3, raw and mixed workloads.

## Tests

See the [Model BBR v2 startup loss reproduction](bbr-startup.md) for finite queues, batched ACKs, profile controls and the optional burst loss response.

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

### Dedicated macOS UDP sockets

A dedicated endpoint can connect its UDP socket to one fixed remote address. On supported macOS versions, [XNU can submit a packet list for connected datagram sockets](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/uipc_syscalls.c#L1896-L1965). A shared listener must remain unconnected. Connecting changes receive filtering and transmit routing for every handle to that socket. It prevents migration to a new peer address, including a changed port after NAT rebinding.

For an application with a known, fixed peer, call `std::net::UdpSocket::connect` before passing the socket to `TokioRuntime::wrap_udp_socket_with`. Keep the peer unchanged. Enable the existing Apple fast path only after verifying the OS supports its private APIs. The fast-feature UDP state checks the peer captured at registration and rejects a different transmit destination. The check does not track external changes through duplicate handles. Keep an ordinary endpoint for any other peer.

The benchmark can isolate the receiving client, sending server or both with one executable. The server experiment peeks at the first datagram on a fresh loopback port before registration. This is specific to the one-client test harness. Do not select a production peer by trusting an unauthenticated first packet.

```sh
cargo build --locked --release -p bench --bin transport --features fast-apple-datapath
bin="${CARGO_TARGET_DIR:-target}/release/transport"
set --
for arm in base client server both
do
    set -- "$@" --variant "$arm" "$bin" 0 default --controller "$arm" v1
    if [ "$arm" != base ]; then
        set -- "$@" --connect-udp "$arm" "$arm"
    fi
done
python3 -B bench/transport_matrix.py "$@" --mtu 1280 1452 8192 \
    --mib 192 --loss-mib 24 --seed 3269 --rounds 7 --timeout 10 > mac-sides.jsonl
```

Group the results by variant, scenario, MTU and round. The `connect_udp` field records the selected side. All four arms use v1.

To compare variants using the same controller, group by variant and pair within each randomized block. Give the reference variant first.

```sh
python3 -B bench/congestion_report.py mac-sides.jsonl --rounds 7 --variants base client server both
```

Change columns show median percentage changes within matched rounds. A negative CPU or p99 change is an improvement. CPU wins count rounds with strictly lower combined CPU. The runner records the SHA-256 of each executable before warm-up. Keep the binaries unchanged during the run and compare the recorded hashes with your saved builds. Identical hashes are expected when only flags differ.

## Compare against TCP away from loopback

Build `cargo build --locked --release -p bench --bin transport` for the guest's Linux architecture. Run from the repository root with a local Linux image containing Python 3.10 or later, `ip`, `tc`, `ethtool`, and a compatible runtime for the executable. Docker must support internal bridges, veth, and container `NET_ADMIN` for offload or router tests. Use a trusted image. Only the temporary server namespace can write the shared certificate directory.

```sh
python3 -B bench/veth_matrix.py "$image" "$bin" --mixed > direct.jsonl
python3 -B bench/veth_matrix.py "$image" "$bin" --gro --delay 10 --tcp-max-mib 32 \
  --mib 64 --mixed > routed.jsonl
python3 -B bench/veth_matrix.py "$image" "$bin" --gro --link-mtu 9000 --mtu 1452 8192 \
  --arms tcp v1 --stream-window-kib 0 8192 --mixed > jumbo.jsonl
```

The runner uses one warmup and seven randomized blocks. Each block contains one TCP/TLS bulk reference when `tcp` is selected. Group QUIC rows by controller, scenario, payload size and stream window. Pair by round within each file. For a transfer of `bytes / 1048576` MiB, divide that size by `wall_ns / 1e9` for throughput. Sum both peers' user and system seconds, multiply by 1,000 and divide by the transfer size for CPU ms/MiB. Check mixed p99, missed echo slots, peak RSS, QUIC loss declarations and TCP retransmissions separately.

`--delay` adds one-way delay in milliseconds on a separate router. `--loss` adds random loss in percent per direction and disables sender segmentation and veth GRO for per-packet drops. The seed controls trial order only. A virtual link still shares a kernel and has no physical line rate. Repeat on the deployment path before changing production policy.

### Controlled jumbo networks

On the short 9,000 B virtual link, increasing QUIC payload size while retaining Quinn's default 1,250,000-byte stream receive window avoided the latency and memory cost of forcing 8 MiB of credit. See [the measurements](../PERF_LEDGER.md#linux-virtual-ethernet-comparison). For a controlled network where both peers expect jumbo packets, configure **both** the receiver's endpoint limit and the sender's discovery ceiling. For example, on each peer before constructing the endpoint and attaching the transport configuration, use the following settings.

```rust
use quinn::{EndpointConfig, MtuDiscoveryConfig, TransportConfig};

let mut endpoint = EndpointConfig::default();
endpoint.max_udp_payload_size(8192).expect("valid UDP payload size");
let mut discovery = MtuDiscoveryConfig::default();
discovery.upper_bound(8192).probe_upper_bound_first(true);
let mut transport = TransportConfig::default();
transport.mtu_discovery_config(Some(discovery));
```

The benchmark fixes the MTU to isolate packet cost. This deployment example keeps the initial and minimum MTUs at their defaults, so using jumbo packets depends on successful discovery. Check the resulting path MTU. Larger endpoint limits allocate more receive space. On longer paths size stream credit for the bandwidth-delay product and account for the sender's own window. A short-link credit setting can throttle a WAN transfer.

### Check a change against a matched build

Build both Linux binaries with the same compiler, profile and features. Use versions that print `loss_detail`. Keep the executables unchanged for the run. Use one file per path configuration and reserve an uncontended host for timings.

```sh
python3 -B bench/veth_matrix.py "$image" "$baseline" --candidate "$candidate" \
  --arms v1 --mixed --gro --delay 40 --mib 64 --tcp-max-mib 32 --seed 7713 > wan.jsonl
python3 -B bench/veth_report.py wan.jsonl
```

Each randomized block interleaves builds for every requested QUIC workload. An optional TCP reference runs once per block and is excluded from the build comparison. The report verifies binary identities, path settings, sample presence, pairing and block completeness. It requires seven or more measured rounds. Supply the same `--rounds` to both commands if changing the count.

- Exit 2 indicates invalid input, including incomplete trials. Rerun the full matrix after fixing the cause.
- Exit 1 flags at least one regression. Positive paired cost means worse, including throughput decreases. The default tolerance is zero. Set `--tolerance-percent` in advance if the host has a measured noise floor. When a baseline sample is zero, the report uses absolute paired differences and no tolerance. Any first nonzero observation against an all-zero baseline is flagged.
- Exit 0 means no flagged regression in the tested cells. Look for a repeatable gain before landing an optimization. Use the paired interquartile range and number of worse rounds to decide where to repeat. Preserve the raw JSONL including failures.

The report compares declared losses and subsequently acknowledged losses separately. An ACK after the retained history expires cannot be matched. Neither counter establishes physical packet loss. The default CI job tests the reporting logic using fixed inputs. Run performance comparisons on reserved machines.

### Match loss declarations to packet arrivals

Use a separate diagnostic run. Logging changes timing. The example below captures seven transfers with 80 ms added RTT, no injected loss, and a 1,452-byte UDP payload. Each transfer uses a fresh connection.

```sh
python3 -B bench/veth_matrix.py "$image" "$bin" --arms v1 --delay 40 --gro --mib 64 \
  --tcp-max-mib 32 --rounds 7 --trace-loss > trace.jsonl
python3 -B bench/loss_report.py trace.jsonl
```

For server-to-client traffic, the report matches each server loss declaration with later acknowledgments at the sender and possible-duplicate rejections at the receiver. It joins packet numbers within one packet number space and transfer. `late` includes numbers with both kinds of evidence. `rejected_only` excludes those. `unmatched` means neither was observed. A packet can be delivered after the sender has already queued a retransmission. The report cannot distinguish where reordering occurred or infer a physical drop from missing trace evidence.

For tail-latency confirmation use `--mixed-only --arms v1` on the matrix and `--min-probes 100` on the report. Choose a transfer large enough for the RTT. Below 100 completed probes the benchmark's nearest-rank p99 equals the maximum. Even 100 samples give only a coarse tail estimate. Check sample counts and skipped slots, and repeat suspicious changes.
