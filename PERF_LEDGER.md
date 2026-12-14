# Quinn transfer performance

Baseline source is `b209d0c6`. Benchmark commit `a7f095d9` adds the harness and a Tokio socket configuration hook. The macOS benchmark uses the hook to opt in to the existing Apple UDP datapath when built with `fast-apple-datapath`.

See the [December 12 hill climb](#december-12-hill-climb-on-pwrdrvr) for the newer four-slot measurements, CPU profiles and BBR comparison.

## Measurement

- The macOS host was an 18-core M5 Max (Mac17,6), arm64, Darwin 27.2.0. Linux ran in a four-vCPU arm64 LinuxKit 7.0.14 guest on the same host. Both used Rust 1.94.1 and release builds with debug symbols. Native EC2 instances require their own measurements.
- Each trial transfers bytes from server to client over one ordered stream. The client times from the bulk request to the final byte or FIN and verifies the exact byte count. Each peer runs in its own process. CPU is user and system process time from `wait4`, divided by the application MiB received. Peak RSS is per process. CPU includes setup and teardown. Relay CPU is outside the peer totals.
- Both QUIC peers fix their advertised UDP payload limit and path MTU at 1,280, 1,452, or 8,192 bytes with discovery disabled. Those numbers exclude IP and UDP headers. The path is IPv4 loopback. The loss relay drops every 100th server-to-client UDP datagram. It also introduces a scheduling hop, so loss should only be compared within the relay workload.
- The mixed workload adds a high-priority one-byte request and echo stream on the same connection. It measures time from each probe's scheduled deadline to its echo and counts skipped deadlines separately. Table entries are the median of trial p50 and p99 values. Tokio timer granularity contributes to these loopback latencies.
- The TCP reference uses kernel TCP and TLS 1.3 with the same ring AES-128-GCM cipher. TLS runs in userspace. The TCP reference uses the host's loopback configuration.
- The runner discards one warm-up round and shuffles variant, MTU, and workload order in each block with seed 569. Each timed matrix reserved all 18 PwrAgent CPU slots. The reservation coordinates other PwrAgent workloads. Host operating-system activity still runs.

## Reproduce the macOS baseline

Use the benchmark commit for both builds. Each build was performed with a four-slot CPU reservation.

```sh
export RUSTC_WRAPPER="$(command -v sccache || true)"
export CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4
mkdir -p target/perf-pwr569
cargo build --release -p bench --bin transport
cp target/release/transport target/perf-pwr569/portable-base
cargo build --release -p bench --bin transport --features fast-apple-datapath
cp target/release/transport target/perf-pwr569/apple-base
```

Reserve full capacity for the timed matrix. The current-thread runtime is selected with worker count zero.

```sh
python3 bench/transport_matrix.py \
  --variant portable target/perf-pwr569/portable-base 0 default \
  --variant apple target/perf-pwr569/apple-base 0 default \
  --tcp target/perf-pwr569/portable-base \
  --rounds 7 --mib 256 --loss-mib 16 > target/perf-pwr569/macos-baseline.jsonl
```

Run profiles separately with `--scenario bulk --mtu 1280 8192 --mib 2048` and `--sample-dir target/perf-pwr569/baseline-profiles`. The 1,280 B portable server had 952 top-of-stack samples in `__sendmsg`, 32 in AES-GCM seal, 20 in `poll_transmit`, 12 in memmove, and 7 in sent-packet insertion. The Apple server had 959 in `sendmsg_x`, 49 in AES-GCM seal, and 14 in memmove. At 8 KiB, the Apple server had 665 in `sendmsg_x`, 189 in AES-GCM seal, and 23 in memmove. The receivers had substantial idle samples in `kevent`. These stack sample counts include waits. The tables use process CPU time.

## macOS baseline

The table reports median throughput and combined peer CPU over seven randomized rounds. The per-peer breakdown appears in the paired comparisons below. The existing Apple opt-in reduced bulk CPU by 20.2%, 24.3%, and 15.3% at 1,280, 1,452, and 8,192 B. Its 1,280 B loss throughput fell 14.9% and loss CPU rose 7.2%. At 8 KiB, mixed p99 rose 3.1% and loss CPU rose 10.6%.

| UDP payload | Workload | Portable MiB/s | Apple MiB/s | Portable ms/MiB | Apple ms/MiB | Portable p50 / p99 (ms) | Apple p50 / p99 (ms) |
|---:|---|---:|---:|---:|---:|---:|---:|
| 1280 | bulk | 219.62 | 288.42 | 8.370 | 6.678 | — | — |
| 1280 | mixed | 213.22 | 271.52 | 8.618 | 7.029 | 3.504 / 6.937 | 2.783 / 6.137 |
| 1280 | loss | 110.95 | 94.45 | 13.810 | 14.800 | — | — |
| 1452 | bulk | 235.24 | 331.77 | 7.714 | 5.838 | — | — |
| 1452 | mixed | 229.95 | 304.11 | 7.924 | 6.232 | 3.008 / 6.464 | 2.683 / 5.522 |
| 1452 | loss | 109.96 | 118.04 | 13.290 | 13.016 | — | — |
| 8192 | bulk | 1103.96 | 1339.03 | 1.690 | 1.432 | — | — |
| 8192 | mixed | 1054.29 | 1419.39 | 1.756 | 1.392 | 0.772 / 1.596 | 1.269 / 1.645 |
| 8192 | loss | 560.89 | 601.17 | 3.082 | 3.410 | — | — |

The TLS/TCP reference reached **3,609.90 MiB/s at 0.568 ms/MiB**.

## Windows verification

`cargo clippy --target x86_64-pc-windows-gnu -p quinn-udp --all-targets` passed on macOS using Command Line Tools Clang to compile the `alloca` dependency. MinGW GCC is absent on the host. Reproduce with the same four-slot environment and these compiler overrides.

```sh
CC_x86_64_pc_windows_gnu=/Library/Developer/CommandLineTools/usr/bin/clang \
CFLAGS_x86_64_pc_windows_gnu=-ffreestanding \
AR_x86_64_pc_windows_gnu=/Library/Developer/CommandLineTools/usr/bin/ar \
cargo clippy --target x86_64-pc-windows-gnu -p quinn-udp --all-targets
```

[Quinn #2041](https://github.com/quinn-rs/quinn/issues/2041) remains open. The thread includes oversized datagrams and driver-dependent URO/RSC reports. Several possible causes remain under investigation. [Winsock specifies that the final segment in a coalesced message may differ in size](https://learn.microsoft.com/en-us/windows/win32/winsock/ipproto-udp-socket-options). Cross-Clippy verifies Rust compilation and linting. Native tests must cover short final segments, truncation and missing control messages, and actual coalescing on an affected NIC before enabling URO by default. The coordinator owns the native Windows Server 2022 EC2 harness for this validation.

## macOS baseline per peer

CPU columns are medians in ms/MiB. The median of the total can differ from the sum of the rounded component medians. The endpoint's send counter records logical UDP transmit operations. A segmented transmit can carry multiple datagrams.

| Payload | Workload | Variant | Rounds | MiB/s | Total CPU | Client user / sys | Server user / sys | Client / server RSS (MiB) | p50 / p99 (ms) | Missed probes | Server sends / MiB | Client ACKs / MiB |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1280 | bulk | apple | 7 | 288.42 | 6.678 | 0.677 / 2.574 | 0.492 / 2.934 | 10.89 / 9.77 | — | — | 86.88 | 83.86 |
| 1280 | bulk | portable | 7 | 219.62 | 8.370 | 0.936 / 2.987 | 0.776 / 3.658 | 8.80 / 9.66 | — | — | 843.71 | 186.04 |
| 1280 | loss | apple | 7 | 94.45 | 14.800 | 1.749 / 6.469 | 1.450 / 5.139 | 8.73 / 9.53 | — | — | 233.75 | 299.19 |
| 1280 | loss | portable | 7 | 110.95 | 13.810 | 1.825 / 5.161 | 1.572 / 5.296 | 8.47 / 9.47 | — | — | 849.06 | 326.44 |
| 1280 | mixed | apple | 7 | 271.52 | 7.029 | 0.706 / 2.719 | 0.511 / 3.092 | 11.02 / 9.86 | 2.783 / 6.137 | 236 | 87.06 | 85.35 |
| 1280 | mixed | portable | 7 | 213.22 | 8.618 | 0.976 / 3.084 | 0.788 / 3.715 | 9.06 / 9.70 | 3.504 / 6.937 | 352 | 844.72 | 194.79 |
| 1452 | bulk | apple | 7 | 331.77 | 5.838 | 0.607 / 2.240 | 0.452 / 2.529 | 10.69 / 9.73 | — | — | 76.42 | 74.51 |
| 1452 | bulk | portable | 7 | 235.24 | 7.714 | 0.908 / 2.743 | 0.730 / 3.351 | 8.98 / 9.64 | — | — | 741.73 | 165.22 |
| 1452 | loss | apple | 7 | 118.04 | 13.016 | 1.493 / 5.738 | 1.302 / 4.535 | 8.88 / 9.52 | — | — | 204.75 | 265.81 |
| 1452 | loss | portable | 7 | 109.96 | 13.290 | 1.802 / 4.887 | 1.476 / 5.125 | 8.53 / 9.47 | — | — | 746.31 | 280.19 |
| 1452 | mixed | apple | 7 | 304.11 | 6.232 | 0.654 / 2.383 | 0.481 / 2.714 | 10.98 / 9.86 | 2.683 / 5.522 | 190 | 76.77 | 76.89 |
| 1452 | mixed | portable | 7 | 229.95 | 7.924 | 0.920 / 2.829 | 0.735 / 3.439 | 8.92 / 9.66 | 3.008 / 6.464 | 286 | 742.72 | 165.99 |
| 8192 | bulk | apple | 7 | 1339.03 | 1.432 | 0.245 / 0.460 | 0.224 / 0.503 | 12.36 / 9.80 | — | — | 13.91 | 17.75 |
| 8192 | bulk | portable | 7 | 1103.96 | 1.690 | 0.290 / 0.525 | 0.264 / 0.615 | 9.69 / 9.47 | — | — | 131.67 | 33.53 |
| 8192 | loss | apple | 7 | 601.17 | 3.410 | 0.562 / 1.217 | 0.570 / 1.052 | 10.12 / 9.67 | — | — | 36.19 | 47.56 |
| 8192 | loss | portable | 7 | 560.89 | 3.082 | 0.567 / 0.953 | 0.545 / 1.018 | 9.11 / 9.44 | — | — | 130.06 | 50.31 |
| 8192 | mixed | apple | 7 | 1419.39 | 1.392 | 0.239 / 0.448 | 0.221 / 0.488 | 11.47 / 9.81 | 1.269 / 1.645 | 0 | 14.25 | 18.02 |
| 8192 | mixed | portable | 7 | 1054.29 | 1.756 | 0.303 / 0.541 | 0.269 / 0.640 | 9.91 / 9.48 | 0.772 / 1.596 | 0 | 132.08 | 31.68 |
| host | tcp | tcp-tls | 7 | 3609.90 | 0.568 | 0.189 / 0.093 | 0.165 / 0.121 | 7.44 / 7.52 | — | — | — | — |

## Verification and pending comparisons

The workspace tests passed with 434 tests and doctests passing and five ignored. Workspace all-target Clippy passed with warnings denied, as did Clippy for the Apple benchmark and UDP feature build. The two fuzz targets that use instrumented protocol internals now select them under `cfg(fuzzing)`. The instrumented fuzz package also passed all-target Clippy.

The isolated release binaries and patches for these candidates are in `target/perf-pwr569/`.

| Candidate | Change | Built for |
|---|---|---|
| Transmit batch | Raise the segment cap from 10 to 48 and allow up to 96 datagrams per offloaded poll. Bound Linux and Windows kernel batches to 65,507 UDP payload bytes. | macOS Apple path and Linux arm64 |
| Receive split | Split the owned extent directly into its datagrams and avoid the intermediate reference-counted split per receive message. | macOS Apple path and Linux arm64 |
| Apple single send | Use the single-message syscall for an unbatched transmit on the Apple path. | macOS Apple path |
| ACK threshold and placement | Compare a negotiated threshold of 10 and Tokio worker counts 1, 2, and 18 with the existing configuration and current-thread scheduler. | macOS Apple path |

The checkout service timed out earlier requests for an exclusive run while other reservations were active. The prepared commands in `target/perf-pwr569/run-paired.sh` run the macOS screening or Linux comparison once an exclusive grant is available. The subsequent validation results appear below. Cross-host Riser A/B and TCP parity remain open.

## Reference comparison and native Windows handoff

Chromium QUICHE starts a client at 1,250 UDP payload bytes and applies writer and peer limits. Its probe search starts after a packet-count threshold of 100, doubles the interval after a probe, and has three attempts. The checked-in discovery targets are 1,380 and 1,400 B. The last attempt can try the ceiling, and MTU reduction can restore the previous validated size. On the Quinn side, the default initial and minimum are 1,200 B. Discovery starts on an established, validated path when the transmit poll has no other datagram, sends one probe at a time, and tries each size up to three times. The default ceiling is 1,452 B and is further limited by the peer. A 60-second black-hole cooldown resets the path to its configured minimum before another search. [QUICHE discovery](https://github.com/google/quiche/blob/84070f934db387a393273113263f6528d81cd72a/quiche/quic/core/quic_mtu_discovery.cc) · [Connection triggers and fallback](https://github.com/google/quiche/blob/84070f934db387a393273113263f6528d81cd72a/quiche/quic/core/quic_connection.cc)

MsQuic starts discovery on path validation, validates the configured minimum when needed, and grows the IP MTU in 80-byte steps with special probes at 1,280 and 1,500. Its default maximum is an IP MTU of 1,500, which yields a UDP payload of 1,472 B on IPv4 or 1,452 B on IPv6. Reaching a larger size requires a larger configured limit and a path that supports it. Quinn's new opt-in ceiling probe can validate a known ceiling with one acknowledged probe. The binary search resumes after losses. The exact-size mode now terminates even for a one-byte interval. [MsQuic discovery](https://github.com/microsoft/msquic/blob/52cd4a7521c767edb4f94407e45c4f8db59e017d/src/core/mtu_discovery.c)

QUICHE's writer reuses a buffer that the packet creator can write into directly. The sendmmsg path batches individual datagrams. The GSO writer requires compatible addresses, ECN and release time, bounds both bytes and segments, and flushes after a short last segment. Its ACK manager decimates after a packet count and honors the negotiated ACK threshold and delay, immediate ACKs, reordering and ECN CE. MsQuic uses Linux sendmmsg, recvmmsg, GSO and GRO in the epoll backend. The kqueue receive path uses recvmsg. [QUICHE batch buffer](https://github.com/google/quiche/blob/84070f934db387a393273113263f6528d81cd72a/quiche/quic/core/batch_writer/quic_batch_writer_buffer.cc) · [GSO writer](https://github.com/google/quiche/blob/84070f934db387a393273113263f6528d81cd72a/quiche/quic/core/batch_writer/quic_gso_batch_writer.cc) · [ACK manager](https://github.com/google/quiche/blob/84070f934db387a393273113263f6528d81cd72a/quiche/quic/core/quic_received_packet_manager.cc) · [MsQuic epoll](https://github.com/microsoft/msquic/blob/52cd4a7521c767edb4f94407e45c4f8db59e017d/src/platform/datapath_epoll.c) · [MsQuic kqueue](https://github.com/microsoft/msquic/blob/52cd4a7521c767edb4f94407e45c4f8db59e017d/src/platform/datapath_kqueue.c)

MsQuic probes USO and URO support with socket options. It sends USO via a DWORD `UDP_SEND_MSG_SIZE` control message and asks for a large UDP receive buffer on shared sockets. Its URO limit is 65,527 bytes, with up to 64 datagrams in its receive pool for one indication. It drops oversized completions including `ERROR_MORE_DATA`, requires packet-info metadata, and clamps the last segment to the remaining bytes. The Windows send path handles synchronous completion inline, leaves `WSA_IO_PENDING` to the completion port, and completes other errors through its send completion callback. Its receive loop posts its next overlapped receive per socket context and can drain up to ten completions inline before yielding. It uses per-partition sockets and IOCP, with skip-on-success and explicit ownership of in-flight buffers through completion and shutdown. [MsQuic Windows datapath](https://github.com/microsoft/msquic/blob/52cd4a7521c767edb4f94407e45c4f8db59e017d/src/platform/datapath_winuser.c)

Quinn's Windows candidate validates the address and returned control length, rejects payload or control truncation, checks each native record before typed decoding, and rejects zero, oversized, or excessive URO strides. An explicitly coalesced message requires a local address. A provider that clearly rejects segmented send support falls back to individual sends for subsequent batches. A provider that returns coalesced data without reporting the stride can still make it indistinguishable from a valid jumbo datagram. URO remains opt-in. The coordinator's Windows Server 2022 EC2 harness can test the newly committed path directly. The local Windows cross-check compiles the Windows-specific tests.

For a factor-by-factor EC2 run, build `bench --bin transport` in release mode. For each peer, use the same UDP payload limit and transfer size. Compare defaults, `--udp-buffer-mib 4`, then `--udp-buffer-mib 4 --windows-uro`. Compare `--mtu-search binary` with `--mtu-search upper-bound-first` on the same socket settings and path. Read the `quic` line for achieved MTU and the `mtu_probes` line for sent and lost probes. Riser can apply the same socket options through the Tokio socket configuration callback.

The first macOS screening run returned a peer timeout during warm-up before recording a timed round. The runner now reports the failing variant, scenario, MTU and peer logs, and it can record failed trials while continuing the matrix.

## Windows EC2 M28 reference

Operator telemetry for Riser commit `c10f5d7` used a 64 MiB Linux-to-Windows QUIC download at 24 ms RTT on Windows Server 2022, `t3.xlarge`. In the split sample, `Get-Process riserd` measured 11.72 ms/MiB on the server. User time was 6.84 ms/MiB (58.3%) and privileged time was 4.88 ms/MiB (41.7%). The five-round QUIC median was 87.23 MiB/s and 10.99 server ms/MiB, with 2.34 client ms/MiB. The Riser TCP AES-128-GCM reference on the same Linux-to-Windows path was 144.36 MiB/s and 3.42 server ms/MiB. Each QUIC CPU component in the split sample independently exceeded the TCP server total. Process counters separate accounting modes. Function-level attribution needs its own profile.

The peer advertised `max_udp_payload_size=1472` and the path used 1,452 B, with zero recorded losses and congestion events. The Windows socket advertised a GSO capability of 512 segments and a receive buffer sizing factor of 64. The connection driver still limits a transmit to 10 segments in the baseline. The Linux client received 54,898 datagrams over 6,107 batches and sent 5,670 UDP datagrams, or 88.59 datagrams/MiB, with one datagram per transmit. `udp_tx.datagrams` counts every outbound datagram. `frame_tx.acks` counts ACK frames, including bundled ACKs. For the next ACK-frequency comparison, use both counters and the Windows server's `frame_rx.acks`, user and privileged CPU, throughput, and loss. Socket capability figures give bounds. Actual per-operation batching comes from measured datagrams and I/O counts.

The native candidate tested below is `6bdb62df`. For the userspace ablation, `target/perf-pwr569/tx-eligibility.patch` skips fit calculations when no loss probe is queued and reuses the already-computed frame eligibility flags when assembling each packet. The Linux userspace comparison below uses that candidate against the same release source and runtime settings.

## Native Windows Server 2022 candidate results

The Riser coordinator ran commit `6bdb62df668e1428e8c932905786c0fa7f79d040` on a single Windows Server 2022 EC2 `t3.xlarge`, with 128 MiB transfers over IPv4 loopback and ring AES-128-GCM. The Windows benchmark script starts both peers as separate `transport.exe` processes. The server binds to `127.0.0.1` and the client connects to that address. The matrix used five randomized rounds, one discarded warm-up, and seed 569. Native tests passed 62/62 across `cargo test --locked -p quinn-udp` (14/14) and `cargo test --locked -p quinn-proto mtu` (48/48), including the short-final segment, malformed metadata, and MTU search cases. The 24 ms Riser M28 reference used two EC2 machines and the Riser client and server. Cross-host Riser validation of this Quinn candidate remains pending.

| Arm | MiB/s [p25–p75] | Combined ms/MiB | Server user / kernel | Client user / kernel | Server MTU / TX datagrams / RX datagrams / TX operations / ACK frames / lost packets / congestion events | Probes server / client |
|---|---:|---:|---:|---:|---|---:|
| TLS/TCP | 708.43 [689.1–741.1] | 2.319 | 0.37 / 1.10 | 0.37 / 0.24 | — | — |
| QUIC 1,452 B, default | 274.27 [271.6–275.1] | 6.470 | 1.22 / 1.22 | 1.83 / 1.71 | 1452 / 94741 / 9228 / 13469 / 813 / 211 / 80 | 0 / 0 |
| QUIC 1,452 B, 4 MiB buffers | 248.21 [242.6–248.3] | 7.324 | 1.95 / 1.10 | 1.59 / 2.44 | 1452 / 94774 / 9987 / 9773 / 332 / 0 / 0 | 0 / 0 |
| QUIC 1,452 B, 4 MiB buffers and URO | 375.98 [363.9–377.9] | 4.761 | 1.59 / 0.73 | 1.47 / 1.34 | 1452 / 94688 / 5392 / 9635 / 191 / 0 / 0 | 0 / 0 |
| QUIC MTU binary search | 251.01 [241.9–260.9] | 7.324 | 1.71 / 1.83 | 1.71 / 2.32 | 1452 / — / — / — / — / 0 / 0 | 4 / 4 |
| QUIC MTU ceiling first | 245.80 [238.8–258.9] | 7.446 | 2.08 / 1.34 | 2.20 / 1.83 | 1452 / — / — / — / — / 0 / 0 | 1 / 1 |
| QUIC 8,192 B, 4 MiB buffers and URO | 475.44 [469.0–478.5] | 2.930 | 0.61 / 0.61 | 0.85 / 0.85 | 8192 / 16525 / 3360 / 1731 / 112 / 0 / 0 | 0 / 0 |

At 1,452 B, adding URO to the 4 MiB buffer arm increased throughput by 51.5%, reduced combined CPU by 35.0%, and kept median loss at zero. Median kernel CPU fell from 1.10 to 0.73 ms/MiB on the server and 2.44 to 1.34 on the client. Moving from default buffers to 4 MiB buffers alone eliminated recorded median packet loss while decreasing throughput by 9.5% and increasing CPU by 13.2%. Ceiling-first reached the same 1,452 B path limit in one probe per peer versus four, with no lost probes. Median steady-transfer throughput fell from 251.01 to 245.80 MiB/s. These data establish a probe-count improvement.

At 8,192 B with URO, the sum of the reported server CPU component medians was 1.22 ms/MiB versus 1.47 for TLS/TCP. Combined CPU was still 2.930 versus 2.319 ms/MiB, and throughput was 475.44 versus 708.43 MiB/s. The 1,452 B URO arm used 2.442 ms/MiB more combined CPU than TLS/TCP. Its separate user medians summed to 3.06 and its kernel medians summed to 2.07 ms/MiB. Component medians and the median combined measurement are computed independently.

## Linux jumbo GSO diagnosis

An initial LinuxKit ARM64 matrix used the isolated `a7f095d9` release binaries with 256 MiB bulk and mixed transfers and 16 MiB for the relay workload. It captured one complete paired round and 25 of 28 trials in round two. The benchmark container was stopped before the 18-slot reservation expired. The usual 1,280 and 1,452 B matrix can run separately from the slower jumbo diagnosis.

The defect was reproducible with a raw IPv4 loopback socket in the same guest. With the `UDP_SEGMENT` ancillary field set to 8,192 B, `sendmsg` accepted 57,344 B (seven segments) and 65,507 B (seven segments and a short tail). It returned `EMSGSIZE` for 65,536 B and 81,920 B. The unbounded driver can schedule ten 8,192 B segments as an 81,920 B send. The Linux fallback disables GSO for EIO and EINVAL, so these `EMSGSIZE` failures can repeat. The isolated `linux-gso-byte-cap.patch` clips Linux and Android aggregate size to 65,507 B while keeping the existing segment ceiling and driver poll budget.

| 8,192 B workload | Variant | Round 1 MiB/s | CPU ms/MiB | Client user / sys | Server user / sys | p50 / p99 ms | Server lost / congestion events |
|---|---|---:|---:|---:|---:|---:|---:|
| bulk | linux-base | 10.15 | 4.021 | 0.966 / 0.456 | 1.917 / 0.683 | — | 68127 / 9099 |
| bulk | recv-split | 11.37 | 3.381 | 0.744 / 0.453 | 1.626 / 0.558 | — | 68454 / 9178 |
| bulk | tx-batch | 856.75 | 1.200 | 0.373 / 0.287 | 0.368 / 0.173 | — | 991 / 161 |
| loss | linux-base | 8.29 | 4.989 | 1.179 / 0.971 | 1.974 / 0.864 | — | 3424 / 464 |
| loss | recv-split | 6.26 | 5.619 | 0.662 / 1.703 | 2.091 / 1.162 | — | 3638 / 477 |
| loss | tx-batch | 256.59 | 2.807 | 0.686 / 0.801 | 0.854 / 0.466 | — | 82 / 33 |
| mixed | linux-base | 11.15 | 3.810 | 0.980 / 0.497 | 1.850 / 0.483 | 1.663 / 33.468 | 68192 / 9160 |
| mixed | recv-split | 10.78 | 3.841 | 0.956 / 0.522 | 1.803 / 0.560 | 1.881 / 32.932 | 68487 / 9167 |
| mixed | tx-batch | 1286.31 | 0.819 | 0.295 / 0.158 | 0.295 / 0.071 | 1.261 / 2.193 | 1037 / 157 |

The first round shows a jumbo correctness problem as well as a performance gap. The large-batch candidate combines the byte ceiling with larger sends and a larger driver budget. The isolated ceiling arm is needed to attribute the change. These initial results do not establish a repeatable win at ordinary MTUs or justify raising the driver budget.

The userspace send-readiness candidate in `target/perf-pwr569/send-readiness.patch` avoids creating a fresh writability future and cloning the shared socket on successful nonblocking sends. A blocked send creates a future once and retains it until readiness or an error. The staged test covers the initial `WouldBlock`, a suspended readiness future, and two subsequent successful sends. Both userspace candidates built as isolated Linux ARM64 release binaries. The send-readiness tests passed on macOS, along with strict Quinn all-target Clippy. Paired benchmarks remain pending for both.

## Seven-round Linux jumbo byte-ceiling confirmation

The randomized comparison used `sh target/perf-pwr569/run-paired.sh linux-gso` on LinuxKit ARM64. It transferred 32 MiB in bulk and mixed trials, and 4 MiB in the relay workload. All 63 timed trials were present and each arm ran once in each of seven rounds. The shell wrapper reported a parse error after the matrix because it was edited while running. The result rows were complete and every process produced its expected transfer and connection records.

| Workload | Arm | MiB/s | Combined ms/MiB | Client user / kernel | Server user / kernel | Client / server peak RSS MiB | p50 / p99 ms | Server lost / congestion events |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| Bulk | Linux base | 8.81 | 5.658 | 1.299 / 0.729 | 2.769 / 0.816 | 11.77 / 11.77 | — | 8282 / 1103 |
| Bulk | Byte ceiling | 1035.65 | 1.168 | 0.392 / 0.241 | 0.385 / 0.210 | 11.77 / 11.77 | — | 302 / 24 |
| Bulk | Larger TX batch | 1207.34 | 1.094 | 0.319 / 0.190 | 0.398 / 0.201 | 11.77 / 11.77 | — | 315 / 24 |
| Mixed | Linux base | 9.20 | 5.690 | 1.428 / 0.836 | 2.634 / 0.835 | 11.77 / 11.77 | 25.170 / 34.325 | 8368 / 1107 |
| Mixed | Byte ceiling | 1295.46 | 0.968 | 0.291 / 0.183 | 0.304 / 0.177 | 11.77 / 11.77 | 0.545 / 1.242 | 335 / 27 |
| Mixed | Larger TX batch | 1213.64 | 1.066 | 0.303 / 0.215 | 0.352 / 0.164 | 11.77 / 11.77 | 0.964 / 1.931 | 297 / 23 |
| Relay loss | Linux base | 10.24 | 8.505 | 1.386 / 2.171 | 2.480 / 2.013 | 11.77 / 11.77 | — | 530 / 72 |
| Relay loss | Byte ceiling | 594.55 | 3.707 | 0.790 / 0.921 | 0.649 / 1.202 | 12.60 / 11.77 | — | 52 / 8 |
| Relay loss | Larger TX batch | 552.75 | 4.011 | 0.829 / 1.397 | 0.827 / 1.102 | 16.25 / 11.77 | — | 61 / 9 |

All values in the table are medians. Relative to the base arm, the byte ceiling cut the median paired combined CPU by 77.42% in bulk, 82.99% in mixed and 56.41% under relay loss. The mixed p99 fell 96.20% across paired trials, from a median 34.325 ms to 1.242 ms. Faster completion shortened the sample window, with median 11 completed probes in the byte-ceiling arm and 209 in the base arm. Median missed probes fell from 1,519 to zero. Relay-loss client peak RSS increased by 0.83 MiB, while recorded server peak RSS was the same. Peak RSS in bulk and mixed stayed at the observed process floor. These results support landing the byte ceiling while keeping the current driver budget. The larger-batch arm also contains the byte ceiling and still needs separate ordinary-MTU evidence.

The branch passed locked workspace tests (437 passed, five ignored), strict workspace all-target Clippy, formatting, and the native Linux Quinn library suite (48 passed, three ignored) with the byte ceiling applied.

## Seven-round Linux ordinary-MTU comparisons

The LinuxKit ARM64 matrix used `sh target/perf-pwr569/run-paired.sh linux-normal` with 256 MiB in bulk and mixed, 16 MiB in relay loss, and a 256 MiB TLS/TCP bulk reference. All 133 timed trials completed, with seven rows for each arm and workload. The jumbo byte ceiling at `d436dc28` does not bind at these payload sizes with the base driver's segment limit.

| UDP payload | Workload | Arm | MiB/s | Combined ms/MiB | Client user / kernel | Server user / kernel | Client / server peak RSS MiB | p50 / p99 ms | Server lost / congestion |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|
| 1280 | bulk | linux-base | 877.39 | 1.448 | 0.570 / 0.146 | 0.575 / 0.148 | 11.78 / 11.78 | — | 2627 / 43 |
| 1280 | bulk | recv-split | 1356.17 | 1.205 | 0.517 / 0.109 | 0.465 / 0.143 | 11.78 / 11.78 | — | 2599 / 29 |
| 1280 | bulk | tx-batch | 1158.20 | 1.147 | 0.528 / 0.071 | 0.489 / 0.069 | 11.78 / 11.78 | — | 2062 / 19 |
| 1280 | loss | linux-base | 283.65 | 3.763 | 1.189 / 0.856 | 1.071 / 0.682 | 11.78 / 11.78 | — | 135 / 135 |
| 1280 | loss | recv-split | 282.68 | 3.595 | 1.136 / 0.856 | 0.947 / 0.802 | 11.78 / 11.78 | — | 135 / 135 |
| 1280 | loss | tx-batch | 301.58 | 3.447 | 1.157 / 0.871 | 1.100 / 0.610 | 11.90 / 11.90 | — | 135 / 135 |
| 1280 | mixed | linux-base | 1291.05 | 1.234 | 0.545 / 0.097 | 0.471 / 0.139 | 11.78 / 11.78 | 1.008 / 1.799 | 2986 / 32 |
| 1280 | mixed | recv-split | 1043.41 | 1.258 | 0.532 / 0.118 | 0.502 / 0.115 | 11.78 / 11.78 | 0.682 / 1.341 | 2405 / 42 |
| 1280 | mixed | tx-batch | 1114.88 | 1.226 | 0.562 / 0.090 | 0.496 / 0.088 | 11.78 / 11.78 | 0.727 / 1.484 | 2649 / 21 |
| 1452 | bulk | linux-base | 937.60 | 1.210 | 0.502 / 0.121 | 0.473 / 0.120 | 11.78 / 11.90 | — | 2998 / 58 |
| 1452 | bulk | recv-split | 1206.42 | 1.139 | 0.498 / 0.087 | 0.452 / 0.116 | 11.78 / 11.78 | — | 2729 / 45 |
| 1452 | bulk | tx-batch | 1039.01 | 1.098 | 0.488 / 0.106 | 0.442 / 0.071 | 11.78 / 11.78 | — | 2252 / 36 |
| 1452 | loss | linux-base | 311.04 | 3.444 | 1.017 / 0.889 | 0.953 / 0.741 | 11.78 / 11.78 | — | 119 / 119 |
| 1452 | loss | recv-split | 321.79 | 3.293 | 1.015 / 0.812 | 0.794 / 0.631 | 11.78 / 11.78 | — | 119 / 119 |
| 1452 | loss | tx-batch | 327.22 | 3.287 | 1.056 / 0.854 | 0.880 / 0.587 | 11.78 / 11.78 | — | 119 / 119 |
| 1452 | mixed | linux-base | 986.06 | 1.221 | 0.500 / 0.120 | 0.490 / 0.110 | 11.78 / 11.78 | 1.080 / 1.437 | 2928 / 56 |
| 1452 | mixed | recv-split | 979.07 | 1.229 | 0.532 / 0.128 | 0.488 / 0.123 | 11.78 / 11.78 | 0.789 / 1.120 | 2677 / 63 |
| 1452 | mixed | tx-batch | 848.12 | 1.218 | 0.490 / 0.119 | 0.515 / 0.088 | 11.78 / 11.78 | 1.185 / 1.938 | 2733 / 49 |
| host | tcp | tcp-tls | 3114.21 | 0.463 | 0.168 / 0.075 | 0.166 / 0.059 | 11.78 / 11.78 | — | — |

The larger TX batch reduced median server TX operations per MiB from 87.23 to 20.00 at 1,280 B and from 77.06 to 23.59 at 1,452 B in bulk. Its median paired bulk CPU savings were 21.00% and 7.01%, respectively. At 1,452 B mixed load, paired throughput fell 13.95% and p99 rose 34.88%, with a p25–p75 paired p99 increase of 29.48% to 43.72%. The receive-split candidate's 1,280 B bulk throughput rose 14.45% in the median paired round and mixed throughput fell 28.58%. At 1,452 B, its median paired bulk throughput moved by −2.29% despite the higher independent arm median in the table. This cohort was variable, and within-round changes differ from ratios of independent medians. Neither candidate was applied to the branch.

## Seven-round Linux userspace comparisons

The LinuxKit ARM64 userspace cohort used `sh target/perf-pwr569/run-paired.sh linux-userspace`. All 126 timed trials completed, covering seven matched rounds at 1,280 and 1,452 B. Bulk and mixed runs transferred 256 MiB. Relay runs transferred 16 MiB.

| UDP payload | Workload | Arm | MiB/s | Combined ms/MiB | Client user / kernel | Server user / kernel | Client / server peak RSS MiB | p50 / p99 ms | Server lost / congestion |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|
| 1280 | bulk | linux-base | 851.47 | 1.405 | 0.573 / 0.134 | 0.518 / 0.148 | 11.79 / 11.79 | — | 2933 / 53 |
| 1280 | bulk | send-readiness | 931.82 | 1.360 | 0.561 / 0.132 | 0.517 / 0.162 | 11.79 / 11.79 | — | 2817 / 53 |
| 1280 | bulk | tx-eligibility | 921.45 | 1.347 | 0.577 / 0.115 | 0.535 / 0.144 | 11.79 / 11.79 | — | 2916 / 53 |
| 1280 | loss | linux-base | 266.37 | 3.862 | 1.239 / 1.040 | 1.172 / 0.659 | 11.79 / 11.79 | — | 135 / 135 |
| 1280 | loss | send-readiness | 274.13 | 3.831 | 0.999 / 1.133 | 0.950 / 0.788 | 11.91 / 11.91 | — | 135 / 135 |
| 1280 | loss | tx-eligibility | 259.08 | 4.105 | 1.374 / 1.000 | 1.068 / 0.729 | 11.79 / 11.79 | — | 135 / 135 |
| 1280 | mixed | linux-base | 732.50 | 1.463 | 0.614 / 0.177 | 0.571 / 0.169 | 11.91 / 11.91 | 0.916 / 1.682 | 2863 / 67 |
| 1280 | mixed | send-readiness | 1259.27 | 1.267 | 0.570 / 0.093 | 0.501 / 0.128 | 11.79 / 11.91 | 0.959 / 1.670 | 2313 / 19 |
| 1280 | mixed | tx-eligibility | 902.57 | 1.341 | 0.528 / 0.122 | 0.535 / 0.148 | 11.79 / 11.79 | 0.792 / 1.387 | 3142 / 53 |
| 1452 | bulk | linux-base | 854.74 | 1.247 | 0.539 / 0.109 | 0.484 / 0.134 | 11.79 / 11.79 | — | 2847 / 62 |
| 1452 | bulk | send-readiness | 659.54 | 1.560 | 0.597 / 0.185 | 0.546 / 0.176 | 11.79 / 11.79 | — | 3062 / 89 |
| 1452 | bulk | tx-eligibility | 913.60 | 1.240 | 0.553 / 0.153 | 0.496 / 0.145 | 11.91 / 11.91 | — | 3035 / 70 |
| 1452 | loss | linux-base | 279.49 | 3.814 | 1.290 / 1.026 | 0.937 / 0.769 | 11.79 / 11.79 | — | 119 / 119 |
| 1452 | loss | send-readiness | 314.81 | 3.427 | 1.046 / 0.904 | 0.883 / 0.686 | 11.79 / 11.79 | — | 119 / 119 |
| 1452 | loss | tx-eligibility | 244.19 | 4.299 | 1.180 / 1.110 | 0.948 / 0.778 | 11.91 / 11.91 | — | 119 / 119 |
| 1452 | mixed | linux-base | 873.12 | 1.351 | 0.541 / 0.134 | 0.512 / 0.142 | 11.91 / 11.91 | 1.040 / 1.768 | 2734 / 74 |
| 1452 | mixed | send-readiness | 947.50 | 1.246 | 0.518 / 0.147 | 0.466 / 0.140 | 11.79 / 11.79 | 1.207 / 2.072 | 2753 / 67 |
| 1452 | mixed | tx-eligibility | 1060.97 | 1.194 | 0.512 / 0.121 | 0.468 / 0.128 | 11.91 / 11.79 | 1.123 / 1.760 | 2847 / 48 |

At 1,280 B mixed load, send-readiness improved median paired throughput by 52.30% and lowered combined CPU by 9.91%. At 1,452 B bulk, paired throughput fell 24.13% and CPU rose 18.93%. Its median missed probes rose from zero to three at 1,452 B mixed load. TX eligibility improved 1,280 B paired mixed throughput by 38.06% and CPU by 12.51%. Its paired changes varied across workloads, including 6.00% lower throughput and 4.94% higher CPU under relay loss at 1,280 B. Neither userspace candidate was applied.

## macOS smoke and confirmation scope

The exclusive macOS smoke run recorded all 72 cases. Seven arms completed all nine MTU and workload combinations. The ACK threshold 10 arm completed the six 1,280 and 1,452 B cases, and each of its three 8,192 B trials hit the eight-second watchdog. In the three failing cases the server reported readiness and the client never reported completing the transfer. This isolates the failure to the tested jumbo and ACK configuration without identifying the cause inside the socket or protocol driver. The earlier all-variant warm-up timeout had no per-trial diagnostics, so its exact failing arm is unknown.

The seven-round confirmation in `target/perf-pwr569/run-macos-seven.sh` uses 128 MiB for bulk and mixed, 8 MiB under relay loss, and a separate discarded warm-up per matrix. It retains ACK threshold 10 at the two ordinary MTUs, excludes it from the jumbo matrix, and includes a same-host TLS/TCP bulk reference. Failed cases are retained with peer logs.

### Seven-round macOS results

The ordinary-MTU matrix completed all 343 timed trials and the jumbo matrix all 147. Both completed their discarded warm-up without errors. These are M5 Max loopback results. Each table row is an arm median over seven trials. The paired changes below use each round's Apple baseline and then take the median of the within-round change.

| Payload | Workload | Arm | Rounds | MiB/s | Total ms/MiB | Client user / kernel | Server user / kernel | Client / server RSS MiB | p50 / p99 ms | Server lost / congestion |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1280 | bulk | ack10 | 7 | 328.34 | 5.958 | 0.625 / 2.290 | 0.459 / 2.588 | 9.59 / 9.73 | — | 0 / 0 |
| 1280 | bulk | apple-base | 7 | 305.67 | 6.406 | 0.653 / 2.474 | 0.493 / 2.784 | 10.05 / 9.75 | — | 0 / 0 |
| 1280 | bulk | apple-single | 7 | 310.22 | 6.361 | 0.637 / 2.476 | 0.481 / 2.768 | 10.08 / 9.75 | — | 0 / 0 |
| 1280 | bulk | recv-split | 7 | 268.00 | 7.219 | 0.719 / 2.767 | 0.523 / 3.181 | 10.58 / 9.78 | — | 0 / 0 |
| 1280 | bulk | tx-batch | 7 | 314.24 | 6.221 | 0.644 / 2.384 | 0.449 / 2.748 | 10.14 / 9.81 | — | 0 / 0 |
| 1280 | bulk | worker1 | 7 | 297.85 | 6.953 | 0.776 / 2.761 | 0.524 / 2.890 | 9.55 / 9.83 | — | 0 / 0 |
| 1280 | bulk | worker18 | 7 | 270.51 | 11.735 | 1.209 / 5.542 | 0.834 / 4.208 | 10.00 / 10.00 | — | 0 / 0 |
| 1280 | bulk | worker2 | 7 | 269.79 | 11.032 | 1.109 / 5.068 | 0.795 / 4.060 | 9.47 / 9.55 | — | 0 / 0 |
| 1280 | loss | ack10 | 7 | 46.69 | 12.655 | 1.662 / 5.238 | 1.289 / 4.557 | 8.91 / 9.52 | — | 67 / 67 |
| 1280 | loss | apple-base | 7 | 112.85 | 15.195 | 1.793 / 6.548 | 1.659 / 5.209 | 8.67 / 9.52 | — | 67 / 67 |
| 1280 | loss | apple-single | 7 | 111.10 | 15.659 | 1.804 / 6.766 | 1.694 / 5.322 | 8.66 / 9.52 | — | 67 / 67 |
| 1280 | loss | recv-split | 7 | 113.08 | 15.342 | 1.768 / 6.628 | 1.672 / 5.272 | 8.69 / 9.55 | — | 67 / 67 |
| 1280 | loss | tx-batch | 7 | 113.82 | 15.219 | 1.785 / 6.556 | 1.663 / 5.215 | 8.69 / 9.58 | — | 67 / 67 |
| 1280 | loss | worker1 | 7 | 107.83 | 16.582 | 2.202 / 7.464 | 1.684 / 5.341 | 8.72 / 9.50 | — | 67 / 67 |
| 1280 | loss | worker18 | 7 | 105.67 | 28.568 | 3.476 / 14.117 | 2.742 / 8.325 | 9.22 / 10.02 | — | 67 / 67 |
| 1280 | loss | worker2 | 7 | 106.96 | 23.824 | 2.846 / 11.525 | 2.247 / 6.978 | 8.69 / 9.52 | — | 67 / 67 |
| 1280 | mixed | ack10 | 7 | 319.61 | 6.105 | 0.646 / 2.346 | 0.469 / 2.652 | 9.75 / 9.84 | 2.345 / 3.682 | 0 / 0 |
| 1280 | mixed | apple-base | 7 | 310.15 | 6.444 | 0.656 / 2.519 | 0.497 / 2.773 | 10.38 / 9.86 | 2.464 / 3.732 | 0 / 0 |
| 1280 | mixed | apple-single | 7 | 299.81 | 6.513 | 0.665 / 2.516 | 0.497 / 2.839 | 10.47 / 9.84 | 2.514 / 4.080 | 0 / 0 |
| 1280 | mixed | recv-split | 7 | 311.18 | 6.359 | 0.642 / 2.476 | 0.481 / 2.759 | 9.88 / 9.86 | 2.477 / 3.754 | 0 / 0 |
| 1280 | mixed | tx-batch | 7 | 316.48 | 6.214 | 0.645 / 2.388 | 0.452 / 2.728 | 10.09 / 9.92 | 2.432 / 3.631 | 0 / 0 |
| 1280 | mixed | worker1 | 7 | 291.16 | 7.094 | 0.813 / 2.812 | 0.530 / 2.954 | 9.88 / 9.91 | 1.285 / 5.113 | 0 / 0 |
| 1280 | mixed | worker18 | 7 | 269.08 | 11.985 | 1.254 / 5.696 | 0.863 / 4.229 | 10.14 / 10.06 | 0.999 / 4.772 | 0 / 0 |
| 1280 | mixed | worker2 | 7 | 268.73 | 10.960 | 1.107 / 4.942 | 0.801 / 4.056 | 9.45 / 9.81 | 0.472 / 3.067 | 0 / 0 |
| 1452 | bulk | ack10 | 7 | 363.70 | 5.350 | 0.578 / 2.037 | 0.429 / 2.309 | 9.81 / 9.70 | — | 0 / 0 |
| 1452 | bulk | apple-base | 7 | 347.43 | 5.657 | 0.592 / 2.171 | 0.456 / 2.438 | 10.06 / 9.72 | — | 0 / 0 |
| 1452 | bulk | apple-single | 7 | 353.60 | 5.626 | 0.578 / 2.187 | 0.444 / 2.417 | 10.14 / 9.72 | — | 0 / 0 |
| 1452 | bulk | recv-split | 7 | 343.75 | 5.724 | 0.598 / 2.204 | 0.454 / 2.471 | 10.36 / 9.75 | — | 0 / 0 |
| 1452 | bulk | tx-batch | 7 | 351.40 | 5.581 | 0.590 / 2.122 | 0.424 / 2.445 | 10.06 / 9.78 | — | 0 / 0 |
| 1452 | bulk | worker1 | 7 | 327.07 | 6.358 | 0.738 / 2.503 | 0.495 / 2.622 | 9.66 / 9.80 | — | 0 / 0 |
| 1452 | bulk | worker18 | 7 | 312.08 | 10.700 | 1.117 / 5.137 | 0.761 / 3.633 | 9.98 / 10.00 | — | 0 / 0 |
| 1452 | bulk | worker2 | 7 | 300.59 | 9.832 | 1.009 / 4.440 | 0.733 / 3.650 | 9.52 / 9.56 | — | 0 / 0 |
| 1452 | loss | ack10 | 7 | 56.90 | 10.488 | 1.432 / 4.312 | 1.105 / 3.704 | 9.17 / 9.53 | — | 59 / 59 |
| 1452 | loss | apple-base | 7 | 126.84 | 13.693 | 1.645 / 5.883 | 1.489 / 4.690 | 8.80 / 9.52 | — | 59 / 59 |
| 1452 | loss | apple-single | 7 | 126.51 | 13.709 | 1.632 / 5.916 | 1.492 / 4.677 | 8.75 / 9.50 | — | 59 / 59 |
| 1452 | loss | recv-split | 7 | 123.95 | 13.991 | 1.684 / 5.924 | 1.533 / 4.745 | 8.77 / 9.56 | — | 59 / 59 |
| 1452 | loss | tx-batch | 7 | 126.50 | 13.524 | 1.633 / 5.771 | 1.508 / 4.617 | 8.86 / 9.61 | — | 59 / 59 |
| 1452 | loss | worker1 | 7 | 123.47 | 15.529 | 2.048 / 6.856 | 1.641 / 4.890 | 8.73 / 9.50 | — | 59 / 59 |
| 1452 | loss | worker18 | 7 | 116.02 | 25.542 | 3.088 / 12.255 | 2.471 / 7.647 | 9.23 / 10.02 | — | 59 / 59 |
| 1452 | loss | worker2 | 7 | 119.55 | 22.058 | 2.686 / 10.757 | 2.163 / 6.588 | 8.73 / 9.50 | — | 59 / 59 |
| 1452 | mixed | ack10 | 7 | 355.71 | 5.488 | 0.599 / 2.080 | 0.443 / 2.365 | 10.05 / 9.81 | 2.211 / 3.357 | 0 / 0 |
| 1452 | mixed | apple-base | 7 | 348.73 | 5.712 | 0.599 / 2.212 | 0.455 / 2.446 | 10.03 / 9.83 | 1.874 / 3.348 | 0 / 0 |
| 1452 | mixed | apple-single | 7 | 346.84 | 5.724 | 0.597 / 2.211 | 0.456 / 2.465 | 10.09 / 9.84 | 1.936 / 3.334 | 0 / 0 |
| 1452 | mixed | recv-split | 7 | 344.32 | 5.716 | 0.600 / 2.201 | 0.452 / 2.464 | 10.34 / 9.86 | 2.128 / 3.389 | 0 / 0 |
| 1452 | mixed | tx-batch | 7 | 351.32 | 5.585 | 0.599 / 2.120 | 0.424 / 2.442 | 10.42 / 9.92 | 2.262 / 3.617 | 0 / 0 |
| 1452 | mixed | worker1 | 7 | 344.54 | 6.076 | 0.708 / 2.402 | 0.480 / 2.501 | 9.56 / 9.86 | 0.925 / 3.515 | 0 / 0 |
| 1452 | mixed | worker18 | 7 | 294.43 | 11.205 | 1.205 / 5.333 | 0.809 / 3.858 | 10.23 / 10.06 | 0.990 / 3.401 | 0 / 0 |
| 1452 | mixed | worker2 | 7 | 306.66 | 9.738 | 1.003 / 4.479 | 0.719 / 3.564 | 9.45 / 9.78 | 0.505 / 2.675 | 0 / 0 |
| 8192 | bulk | apple-base | 7 | 1304.90 | 1.497 | 0.263 / 0.474 | 0.241 / 0.521 | 11.88 / 9.81 | — | 0 / 0 |
| 8192 | bulk | apple-single | 7 | 1399.36 | 1.430 | 0.251 / 0.451 | 0.235 / 0.492 | 10.84 / 9.80 | — | 0 / 0 |
| 8192 | bulk | recv-split | 7 | 1377.87 | 1.436 | 0.249 / 0.454 | 0.231 / 0.495 | 11.02 / 9.81 | — | 0 / 0 |
| 8192 | bulk | tx-batch | 7 | 1441.73 | 1.348 | 0.248 / 0.399 | 0.228 / 0.480 | 11.45 / 9.92 | — | 0 / 0 |
| 8192 | bulk | worker1 | 7 | 1420.97 | 1.503 | 0.272 / 0.491 | 0.235 / 0.504 | 10.30 / 9.75 | — | 0 / 0 |
| 8192 | bulk | worker18 | 7 | 1238.44 | 2.803 | 0.418 / 1.226 | 0.326 / 0.832 | 11.45 / 10.12 | — | 0 / 0 |
| 8192 | bulk | worker2 | 7 | 1197.26 | 2.560 | 0.380 / 1.051 | 0.309 / 0.811 | 10.80 / 9.62 | — | 0 / 0 |
| 8192 | loss | apple-base | 7 | 590.36 | 3.916 | 0.735 / 1.293 | 0.744 / 1.162 | 10.44 / 9.62 | — | 10 / 10 |
| 8192 | loss | apple-single | 7 | 624.14 | 4.298 | 0.800 / 1.421 | 0.834 / 1.232 | 10.00 / 9.61 | — | 10 / 10 |
| 8192 | loss | recv-split | 7 | 561.55 | 4.078 | 0.776 / 1.356 | 0.773 / 1.190 | 10.11 / 9.64 | — | 10 / 10 |
| 8192 | loss | tx-batch | 7 | 685.30 | 3.745 | 0.702 / 1.232 | 0.719 / 1.086 | 9.92 / 9.84 | — | 10 / 10 |
| 8192 | loss | worker1 | 7 | 595.63 | 4.330 | 0.844 / 1.504 | 0.778 / 1.210 | 9.89 / 9.61 | — | 10 / 10 |
| 8192 | loss | worker18 | 7 | 472.54 | 7.482 | 1.182 / 3.128 | 1.022 / 2.080 | 10.59 / 10.11 | — | 10 / 10 |
| 8192 | loss | worker2 | 7 | 538.01 | 6.041 | 1.027 / 2.459 | 0.892 / 1.664 | 10.02 / 9.61 | — | 10 / 10 |
| 8192 | mixed | apple-base | 7 | 1275.57 | 1.516 | 0.265 / 0.482 | 0.246 / 0.526 | 11.22 / 9.83 | 0.997 / 1.927 | 0 / 0 |
| 8192 | mixed | apple-single | 7 | 1363.89 | 1.463 | 0.257 / 0.464 | 0.238 / 0.505 | 11.95 / 9.77 | 1.202 / 1.857 | 0 / 0 |
| 8192 | mixed | recv-split | 7 | 1417.43 | 1.428 | 0.251 / 0.454 | 0.229 / 0.495 | 11.34 / 9.83 | 0.669 / 1.073 | 0 / 0 |
| 8192 | mixed | tx-batch | 7 | 1477.70 | 1.380 | 0.251 / 0.412 | 0.229 / 0.488 | 11.66 / 9.98 | 1.244 / 1.888 | 0 / 0 |
| 8192 | mixed | worker1 | 7 | 1420.50 | 1.515 | 0.278 / 0.487 | 0.236 / 0.508 | 10.64 / 9.77 | 0.507 / 1.244 | 0 / 0 |
| 8192 | mixed | worker18 | 7 | 1310.00 | 2.747 | 0.408 / 1.195 | 0.318 / 0.820 | 11.12 / 10.12 | 1.150 / 1.817 | 0 / 0 |
| 8192 | mixed | worker2 | 7 | 1261.59 | 2.381 | 0.364 / 0.973 | 0.301 / 0.749 | 10.64 / 9.78 | 0.673 / 1.248 | 0 / 0 |
| host | tcp | tcp-tls | 7 | 3831.47 | 0.582 | 0.201 / 0.092 | 0.176 / 0.121 | 7.42 / 7.52 | — | — |

ACK threshold 10 cut paired bulk CPU by 7.28% at 1,280 B and 5.86% at 1,452 B. Under relay loss, it cut throughput by 58.62% and 55.43%, respectively, in addition to the jumbo smoke timeouts. The larger TX batch cut paired jumbo mixed CPU by 8.96%, but raised 1,452 B mixed p99 by 6.69%. The single-send Apple path cut paired jumbo bulk CPU by 4.44% and raised it by 9.74% under jumbo relay loss. Receive splitting cut paired jumbo mixed CPU by 7.02% but raised 1,280 B bulk CPU by 7.01%. All four remain experimental.

Compared with current-thread, the 18-worker arm used 86.20% more paired CPU at 1,280 B bulk and 91.59% more in jumbo bulk. One worker improved paired jumbo mixed p99 by 33.29% but increased 1,280 B bulk CPU by 7.77% and jumbo relay-loss CPU by 8.71%. Two workers improved paired jumbo mixed p99 by 34.48% with 56.23% more CPU. The current-thread baseline gives the stronger CPU tradeoff across the matrix. These data cover the benchmark's two runtime processes on one host.

## macOS MTU discovery confirmation

The standalone macOS discovery run completed all 56 timed bulk trials. It used 32 MiB, seven randomized rounds, two discovery strategies and four target payload sizes. The portable socket path was used. Both peers reached the requested MTU in every trial, with zero lost MTU probes. Each peer's counts were identical across rounds.

| Target bytes | Search | Final bytes server / client | Probes server / client | MiB/s | Total ms/MiB | Client user / kernel | Server user / kernel | Client / server RSS MiB |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 1280 | Binary | 1280 / 1280 | 3 / 3 | 236.49 | 8.342 | 1.010 / 2.995 | 0.849 / 3.486 | 8.53 / 9.61 |
| 1280 | Ceiling first | 1280 / 1280 | 1 / 1 | 241.70 | 8.217 | 0.994 / 2.987 | 0.839 / 3.415 | 8.62 / 9.61 |
| 1452 | Binary | 1452 / 1452 | 4 / 4 | 270.08 | 7.357 | 0.911 / 2.631 | 0.772 / 3.042 | 8.59 / 9.58 |
| 1452 | Ceiling first | 1452 / 1452 | 1 / 1 | 271.98 | 7.311 | 0.899 / 2.622 | 0.772 / 3.021 | 8.64 / 9.58 |
| 1472 | Binary | 1472 / 1472 | 4 / 4 | 277.99 | 7.216 | 0.891 / 2.580 | 0.756 / 2.984 | 8.75 / 9.58 |
| 1472 | Ceiling first | 1472 / 1472 | 1 / 1 | 275.78 | 7.263 | 0.899 / 2.603 | 0.765 / 2.998 | 8.62 / 9.58 |
| 8192 | Binary | 8192 / 8192 | 9 / 9 | 962.66 | 2.096 | 0.391 / 0.617 | 0.373 / 0.712 | 9.38 / 9.44 |
| 8192 | Ceiling first | 8192 / 8192 | 1 / 1 | 958.76 | 2.067 | 0.390 / 0.608 | 0.370 / 0.700 | 9.23 / 9.44 |

The paired throughput and CPU interquartile ranges crossed zero at every target. The evidence supports fewer probes on these paths, with a steady-transfer throughput or CPU benefit still unestablished. Ceiling-first remains opt-in. This was a bulk run, so mixed-load latency was outside its scope. The raw rows are in `target/perf-pwr569/macos-mtu-ablation.jsonl`.

## Focused macOS jumbo ACK reproduction

The follow-up used one 32 MiB bulk transfer per arm on M5 Max IPv4 loopback, with an 8,192 B payload limit and an eight-second watchdog. All five arms were attempted. The raw rows and peer logs are in `target/perf-pwr569/macos-jumbo-ack-diagnostic.jsonl`.

| Socket path and options | Result |
|---|---|
| Apple fast path, baseline ACK policy | Completed at 921.58 MiB/s and 2.720 combined ms/MiB, 8,192 B on both peers, zero recorded server loss |
| Apple fast path, ACK threshold 10, original harness | Timed out |
| Portable socket path, ACK threshold 10 | Timed out |
| Apple fast path, ACK threshold 10, rebuilt harness | Timed out |
| Apple fast path, ACK threshold 10, rebuilt harness with 4 MiB socket buffers | Timed out |

In each timeout the server reported readiness and the client produced no transfer record. The failure reproduced on both socket paths, and it persisted with the 4 MiB buffer setting. These runs establish the observed timeout pattern. They leave the internal cause open. ACK threshold 10 remains an experimental setting.

## December 12 hill climb on pwrdrvr

**Result.** No default change to Cubic, GSO, socket sizing or stream credit. The most useful loopback configuration was 512 KiB of per-stream receive credit with 1 MiB socket requests. At 8,192 B it delivered 0.879 ms/MiB bulk and 1.432 ms mixed p99, versus 0.908 and 2.279 before tuning. Relay client peak RSS grew 1.95 MiB. At a 1,500 B IP MTU one control block cleared 1.19 ms/MiB even before tuning, but the result varied between runs. The BBR startup fix addresses a real units bug. No general TCP parity claim follows.

These measurements used **four** reserved CPU slots per run on the M5 Max, including guest work. They are separate from the earlier exclusive-host measurements. The reference of 1.19 ms/MiB came from Riser over a veth. This benchmark times Quinn itself on IPv4 loopback. Even where Quinn clears the numerical target, the same-host TCP/TLS control is faster. Neither the machine nor the application is interchangeable with the Riser test.

### Setup and profiling

- Library baseline `4ed51c3441a63f946bfeacf4cbb897f149e7a736`. The transport binary gained path reporting and BBR in `a2a5e415130648944b02c900bba2d70846c1cd3f`, individual sends in `489f61d1200eb126f5ebe33f0ba5968d1ea26590`, and the matrix gained per-variant socket sizing in `b4cdeea5f7d55182b45a73016abb9310907affb4`. All bulk and mixed matrices use the default Cubic controller. The BBR comparison is separate.
- LinuxKit arm64, four vCPUs, `cargo build --release --locked -p bench --bin transport`, one current-thread runtime per peer. Profiles use 1,024 MiB without probes or loss, fixed UDP payloads, and standard socket sizes. Record each peer separately with `perf record -e cpu-clock -F 997 --call-graph dwarf,8192`, then `perf script --no-inline`, `stackcollapse-perf.pl` and `flamegraph.pl` at FlameGraph revision `41fee1f99f9276008b7cd112fca19dc3ea84ac32`. Percentages below are exclusive, period-weighted CPU-clock samples. Symbols unavailable to perf remain unattributed.
- Separate runs used `perf stat` and a glibc LD_PRELOAD counter of malloc, calloc and realloc calls over 256 MiB, then `strace -c` over 64 MiB. Counts include startup. Tracing perturbs batching, so do not combine the counts with uninstrumented transfer times.

| UDP B | Peer | AES-GCM leaf | libc | Unresolved | Alloc calls/MiB | All syscalls/MiB | sendmsg / recvmmsg per MiB |
|---:|---|---:|---:|---:|---:|---:|---:|
| 1452 | Sender | 24.67% | 7.59% | 17.65% | 129.20 | 87.05 | 75.45 / 6.14 |
| 1452 | Receiver | 25.09% | 6.27% | 16.97% | 41.50 | 87.36 | 39.39 / 41.56 |
| 8192 | Sender | 47.66% | 10.55% | 22.27% | 26.13 | 28.94 | 18.69 / 4.52 |
| 8192 | Receiver | 49.62% | 9.02% | 22.18% | 24.94 | 27.22 | 10.58 / 10.84 |

At 1,452 B, sender leaves included poll_transmit 6.26%, SentPackets::insert 5.12%, a B-tree node operation 4.17%, PacketBuilder::new 2.85%, VarInt::encode 2.28%, stream framing 1.71% and header protection 1.52%. Receiver leaves included process_decrypted_packet 3.69%, RecvState::poll_socket 3.51%, Endpoint::handle 2.21%, ArrayRangeSet::insert_one 2.21%, Assembler::insert 2.03% and BytesMut::split_to 1.85%. These samples do not establish a dominant mutex or wakeup bottleneck.

Neither Linux VM exposed hardware PMU events. Ubuntu also restricted perf. LinuxKit reported cycles, instructions, cache misses and branch misses as unsupported. macOS `/usr/bin/time -l` on both processes over 1 GiB reported 80,220,258,686 retired instructions and 31,714,519,258 cycles combined at 1,452 B (74.71 instructions and 29.54 cycles per application byte), versus 20,415,039,808 and 7,605,003,902 at 8,192 B (19.01 and 7.08). The initial Instruments recording did not finalize. A one-second CPU Counters capture attached directly to the 1,452 B sender during a separate 4 GiB transfer succeeded. The EL0 MetricTable contained 13,868 intervals and 748,642,435 cycles for that process. Cycle-weighted instruction bandwidth shares were 30.31% delivery bottleneck, 7.77% discarded, 24.34% processing bottleneck and 37.58% useful. Of 1,568 CountingModeSamples, 1,132 carried a high-delivery-bottleneck label at the sendmsg wrapper. This is a sample association at the syscall boundary, not kernel attribution. The template did not yield LLC misses, branch misses or per-subsystem cycle totals. Discarded work is not a branch-miss count. CPU-clock proportions are not cycle counts.

### Payload ownership and algorithmic costs

1. `bench/src/lib.rs` writes 1 MiB static Bytes with write_chunk and drains 32 ordered chunks per call. SendStream passes ownership through write_chunks. SendBuffer retains slices for retransmission. A slice write instead copies the accepted prefix into Bytes, adding one read and write per payload byte.
2. Stream framing in streams/state.rs copies the selected plaintext into the reusable packet vector once. Packet protection seals it in place. Header protection samples ciphertext. The driver passes a borrowed extent to sendmsg, including GSO batches. Quinn has no second user-space transmit staging copy here.
3. recvmmsg fills reusable scratch storage. RecvState copies received extents once into a BytesMut batch and divides it into owned views. Open decrypts in place. Frame parsing and ordered Assembler delivery transfer slices. read_chunks returns ownership, whereas a conventional slice read adds one copy. Defragmentation, partial reads, duplicates and retransmissions can add work.
4. The benchmark's ordinary path therefore has two explicit whole-payload copies (two reads and two writes), or four with slice write and read, plus in-place crypto, kernel work and metadata. This source audit does not measure physical memory traffic. Kernel copies depend on offloads. The sender cannot overwrite retransmittable plaintext with ciphertext. The endpoint cannot overwrite borrowed receive slices while the connection still owns them.
5. Ordered reassembly appends cheaply. Repeated middle insertions in a VecDeque can move a quadratic number of elements over an adversarial sequence. Compaction and chunk limits bound this exposure. The existing sent map scales with live entries and keeps sparse ACKs logarithmic. Chromium QUICHE uses a circular deque in quic_unacked_packet_map.h. A dense packet-number span would break Quinn's sparse-storage invariant. The tested queue kept older skipped entries in a tree. A packet could migrate at most once.

Two-second macOS `sample` profiles at 1 ms intervals (3 GiB, portable backend) put 1,055 of 1,305 sender stacks in sendmsg at 1,452 B and 836 of 1,266 at 8,192 B. Receiver stacks at 1,452 B showed 621 kevent, 316 recvmsg and 210 sendmsg out of 1,295. At 8,192 B the counts were 759, 200 and 124 out of 1,283. Wall samples include waits.

### Paired ablations

Each LinuxKit block has seven randomized rounds after one discarded warm-up, seed 569, 256 MiB bulk and mixed, 2 ms priority echoes and 24 MiB relay loss (every 100th outbound datagram). Results below are medians of trials. Relative changes are medians of **within-round ratios**, which can differ from ratios of medians. System scheduling varied across blocks. Compare only arms in the same block. A dash under latency or probes means no probes in that scenario. The loss column counts sender-declared packets, including possible spurious losses, not injected drops. RSS is peak wait4 RSS in MiB, subject to a roughly 12 MiB process-launch floor on this guest. CPU excludes the relay. The TCP row uses the interface MTU of the block and does not set a UDP payload.

- **Sent queue** (133 rows). A contiguous FIFO with older skipped packets in a sparse tree passed 9 focused tests. At 1,452 B paired bulk CPU fell 6.52%, but loss throughput fell 7.32%. At 1,472 B paired mixed p99 rose 16.77%. At 8,192 B paired bulk CPU rose 5.24%. Rejected. The local patch blob is `d6f2cc57a8f5717b06921194133d517e1c287820`.
- **Socket sizes** (196 rows). The guest default was 212,992 B for each buffer, with a 4 MiB request ceiling. The harness requests both SO_SNDBUF and SO_RCVBUF on both QUIC peers. A 1 MiB request at 1,472 B removed the median 3,036 losses, increased paired throughput 90.37%, and cut paired CPU 11.49%. Mixed p99 rose 17.78% at 1,472 B and 31.04% at 1,452 B. At 8,192 B the 4 MiB arm reached 0.713 ms/MiB but median client RSS rose from 11.88 to 20.86 MiB. No default change.
- **Consecutive ACK range extension** (175 rows, loopback link MTU **1500**). Replaced the search with an increment for the final contiguous range. All 35 range tests passed. At 1,452 and 1,472 B, paired bulk CPU moved −1.50% and −0.61%, but mixed throughput fell 11.21% and 6.28%. With 1 MiB buffers the 1,452 B mixed p99 rose 19.13%. Rejected. Patch blob `581d23e48f987dcd7c4af6f07d69592315ed76a8`.
- In that same 1,500 B link block, unmodified Cubic with default sockets measured 1.171 and 1.139 ms/MiB at 1,452 and 1,472 B. A 1 MiB request improved 1,472 B throughput from 1,090.97 to 1,587.24 MiB/s, CPU from 1.139 to 1.110, but mixed p99 rose from 1.409 to 2.107 ms. The same-block TCP/TLS reference achieved 3,335.26 MiB/s and 0.438 ms/MiB. The numerical 1.19 threshold is not a same-system TCP win. The stock measurements in the earlier default-link blocks were above that threshold.

The `fixed` binary below was built at `1f6a84eb2ebc676ca55816c50ce22c9e58c264c9` with the comparison in BBR changed. That code is inactive in Cubic. The rejected changes were kept out of the branch. Patch identifiers below are Git blob hashes of the local diffs, not commits. The `buf` and `buf1` arms request 1 MiB, `buf4` requests 4 MiB. The suffix `buf` denotes the same 1 MiB request applied to a prototype. Reproduce the socket sweep with the following inside the isolated Linux guest. Use the same command without buffer flags for unbuffered prototypes and give each binary a distinct variant name.

```sh
bin=target/release/transport
python3 bench/transport_matrix.py --mtu 1452 1472 8192 --mib 256 --loss-mib 24 \
  --rounds 7 --warmup-rounds 1 --seed 569 --tcp "$bin" \
  --variant fixed "$bin" 0 default --variant buf1 "$bin" 0 default \
  --variant buf4 "$bin" 0 default --udp-buffer-mib buf1 1 --udp-buffer-mib buf4 4
```

**GSO at a fixed driver budget** (175 rows, 1,500 B link). Tested 20 segments instead of 10 on Linux, always limiting each new transmit to the remaining 20-datagram poll budget. Kept the 65,507 B byte ceiling. Paired mixed p99 fell 33.53% and 37.72% at 1,452 and 1,472 B with default sockets. But loss throughput fell 15.30% and 8.36%. With 1 MiB buffers, bulk CPU reached 1.183 and 1.154 ms/MiB, while paired loss throughput fell 15.83% and 5.07%. Rejected (patch blob `262632c64ec15337794816eb9235081937c11ad6`).

### Bounding credit on short paths

The 1,250,000-byte default per-stream receive credit can permit a long queue at loopback latency. The benchmark at `60cfb757aaff013b2ca3d2dc9935af3694fd3664` varies `TransportConfig::stream_receive_window` independently from socket sizing. The 1,500 B link trial below uses symmetric settings on the two peers and uses the same binary for all five QUIC arms. The `w128`, `w256` and `w512` arms advertise 128, 256 and 512 KiB. `w512buf` adds the 1 MiB socket requests. These are local tuning experiments only. A 256 KiB window over 80 ms permits at most 3.125 MiB/s per stream even before accounting for credit updates. Do not lower the general default based on loopback.

At 1,452/1,472 B, 128 KiB eliminated median local bulk losses and cut paired p99 by 59.48%/59.04%, but 1,472 B mixed throughput fell 17.35%. The 256 KiB arm cut p99 by 57.40%/49.74% and gave up bulk throughput at both sizes. At 512 KiB, paired bulk CPU fell 3.25%/5.72% and p99 fell 40.86%/35.35%, while 1,472 B mixed throughput fell 3.39%. With both 512 KiB credit and 1 MiB sockets, bulk CPU fell 4.85%/15.01%, mixed p99 fell 20.25%/24.09%, and median local bulk loss reached zero. Relay throughput moved +1.92%/−1.50% across pairs. No automatic tuning was enabled.

Run the short-path sweep on an isolated loopback with IP MTU 1500. For the separate jumbo block, restore the original 65536-byte link MTU, replace the UDP payloads with `--mtu 8192`, use 512 MiB for bulk and mixed and 64 MiB for relay loss.

```sh
bin=target/release/transport
python3 bench/transport_matrix.py --mtu 1452 1472 --mib 256 --loss-mib 24 \
  --rounds 7 --warmup-rounds 1 --seed 569 --tcp "$bin" \
  --variant base "$bin" 0 default --variant w128 "$bin" 0 default \
  --variant w256 "$bin" 0 default --variant w512 "$bin" 0 default \
  --variant w512buf "$bin" 0 default --udp-buffer-mib w512buf 1 \
  --stream-window-kib w128 128 --stream-window-kib w256 256 \
  --stream-window-kib w512 512 --stream-window-kib w512buf 512
```

**Jumbo results.** With 512 KiB credit and 1 MiB sockets, median bulk changed from 1,126.91 to 1,183.35 MiB/s and 0.908 to 0.879 ms/MiB. Mixed p50/p99 changed from 1.000/2.279 to 0.865/1.432 ms and CPU from 1.134 to 0.849 ms/MiB. Mixed missed deadlines fell from 10 to zero. Paired bulk CPU fell 6.98%, mixed CPU fell 28.27% and p99 fell 31.67%. Relay throughput rose from 681.61 to 698.21 MiB/s (+8.41% paired). Relay CPU rose from 1.601 to 1.617 by separate medians (−4.00% paired) and client RSS from 15.99 to 17.94 MiB. The corresponding TCP/TLS control was 2,341.40 MiB/s at 0.606 ms/MiB. Credit limits alone reduced mixed latency but hurt paired jumbo bulk throughput in all three arms. This is a measured configuration tradeoff with the existing library API, not a new default.

### BBR audit and sustained random loss

Compared Quinn against google/quiche `84070f934db387a393273113263f6528d81cd72a`, particularly `quiche/quic/core/congestion_control/bbr_sender.cc`. Quinn's BBR is experimental. None of these controller differences affect the default Cubic measurements.

- **Confirmed unit error.** In startup, comparing a dimensionless gain with a byte target virtually always allows another window increment. Chromium compares congestion_window_ in bytes at line 826. The isolated fix `1f6a84eb2ebc676ca55816c50ce22c9e58c264c9` uses the same units, retains growth before one initial window is acknowledged and never shrinks the startup window. The test covers the initial exception and below, at and above target. This changes startup, not recovery-window arithmetic.
- **Recovery.** Both implementations use conservation, growth and progress past the end of the last loss episode. Quinn retains a minimum of four MTUs and permits progress after a loss exceeds its recovery window. Chromium skips recovery transitions before full bandwidth. Quinn updates state in startup but ignores the recovery cap in its startup window. Quinn runs on_end_acks before updating RTT and detecting losses for that ACK, so the controller sees those losses later. Chromium processes the event together. The new state-machine test covers repeated loss, the floor and exit.
- **Sampling.** Chromium derives a delivery sample from packet send state and feeds non-app-limited observations, or a new high, into its windowed maximum. Quinn compares adjacent send/ACK deltas, ignores the acknowledged packet's send timestamp and only submits non-app-limited new highs. A peak cannot age out on lower measurements. ACK compression can therefore affect the model beyond the nominal filter window.
- **Startup, drain, ProbeBW and ProbeRTT.** Quinn computes a gain cycle and a pacing-rate metric but its transport pacer refills using 1.25 times the effective window per smoothed RTT. The metric is not the pacer's direct rate. An absent min-RTT timestamp counts as expired on the first non-app-limited event. Chromium starts its clock from a valid sample. Quinn also reads the path minimum rather than a new event minimum. Initializing the timestamp on the first ACK passed the focused test but performed poorly in the random-loss screen, so the prototype was removed.
- **Loss model.** Fresh isolated loopback, IP MTU 1500, QUIC UDP payload 1452, 64 MiB ordered transfer, 40 ms netem delay and 1% independent random loss **each direction** on the same loopback qdisc. No explicit link-rate limit. On the available iproute2 build netem had no seed option. Rounds use independent packet losses. Do not confuse this with the short, deterministic, one-way relay. Interface offload toggles alone left correlated drops. The initial QUIC run dropped only 86 batches for 52,038 delivered packets, and TCP only 76 for 50,545. Both were discarded. Use `--no-gso` in Quinn and cap the TCP guest link to one segment before netem.

#### Same-kernel TCP BBR comparison

A disposable Debian arm64 6.1.0-58 guest under QEMU TCG, three virtual CPUs, no external NIC, loaded tcp_bbr and sch_netem. Both TCP sockets inherited the guest's verified `tcp_congestion_control=bbr`. TCP used the harness's TLS 1.3 ring configuration. Each block ran all three arms, rotating order. `stock` is `489f61d1`, `fixed` is `1f6a84eb`. The values below are individual completed transfers. The final column is netem drops across data and ACKs in run order.

| Arm | MiB/s by round | Median MiB/s | Netem drops |
|---|---|---:|---|
| Kernel TCP BBR + TLS | 2.708, 1.951, 2.395 | 2.395 | 603, 636, 637 |
| Quinn BBR stock | 3.520, 3.598, 2.816 | 3.520 | 632, 615, 616 |
| Quinn BBR byte comparison | 3.796, 3.407, 2.937 | 3.407 | 603, 577, 579 |

All nine transfers finished. The two Quinn arms exceeded TCP in each block in **this emulation**. The corrected comparison won two of three pairs against stock, with a lower overall median. Timing in a software emulator depends on instruction translation and guest scheduling. This is a loss-recovery sanity check, not a native throughput or CPU comparison. No native TCP BBR kernel was available on the two existing guests.

In a separate LinuxKit screen with default sockets, three 64 MiB trials per arm yielded median 6.482 MiB/s stock, 5.849 with the byte comparison and 4.786 with the comparison plus first-sample RTT initialization (patch blob `0ebc5840ee4589a559d39fe03004674faf7a8b4e`). Median sender loss counts were 1,635, 3,604 and 17,539, versus 521, 578 and 682 netem drops across both directions. The discrepancy called for explicit receive error accounting.

#### LinuxKit receive error control

The randomized confirmation used `38ccb02dec0cd8c0e0a92d705711ec554189187c`'s matrix with three rounds, no warm-up and a fresh qdisc per transfer. The suffix 4 requests 4 MiB socket buffers. Overruns are changes to the namespace's Udp RcvbufErrors counter across both peers. All columns are independent medians. Netem reports both directions while Quinn counts sender losses. Do not subtract the columns to infer spurious retransmissions.

| Arm | MiB/s | CPU ms/MiB | Server U/S | Client U/S | Server RTT ms | Sender loss | Overruns | Netem drops | RSS S/C MiB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| fixed (3) | 6.192 | 9.900 | 3.365/2.215 | 2.691/1.575 | 81.578 | 3010 | 2546 | 533 | 11.88/11.88 |
| fixed4 (3) | 6.549 | 9.258 | 2.835/2.313 | 2.486/1.605 | 80.861 | 486 | 0 | 511 | 11.88/11.88 |
| stock (3) | 6.074 | 10.025 | 3.338/2.356 | 2.601/1.709 | 81.517 | 3069 | 2539 | 549 | 11.88/11.88 |
| stock4 (3) | 6.424 | 9.732 | 3.130/2.289 | 2.531/1.754 | 81.148 | 494 | 0 | 525 | 11.88/11.88 |

All six trials with 4 MiB buffers had zero receive overruns. The corrected comparison completed all three with higher throughput than its stock counterpart and fewer median sender losses (486 vs 494, with slightly fewer injected drops). Default sockets saw 689–6,752 receive overruns per trial. One stock trial reported 7,326 sender losses alongside 6,752 overruns and 549 netem drops across both directions. Loss counts on this guest cannot be attributed to BBR alone. Keep the dimensionally correct comparison and the recovery test at `ad69e3ebdd47fb618e409be1aa3f92cf523a42ff`. The screens disagree on speed, so claim no general BBR speedup. No stalls occurred in these long transfers. These trials do not rule out problems under other bottlenecks or on native hosts.

To reproduce in a disposable network namespace with private loopback, apply these link settings there only. For TCP, first verify the kernel actually offers BBR and uses it for both peers. The harness's `--bbr` affects only QUIC. Reset the qdisc and read `tc -s qdisc show dev lo` plus `/proc/net/snmp` around each trial to attribute drops. The following shows one QUIC arm.

```sh
ip link set lo mtu 1500 gso_max_size 1500 gso_max_segs 1 up
ethtool -K lo gso off gro off tso off
tc qdisc replace dev lo root netem limit 50000 delay 40ms loss random 1%
python3 bench/transport_matrix.py --variant fixed4 target/release/transport 0 default \
  --bbr --no-gso --mtu 1452 --scenario bulk --mib 64 --udp-buffer-mib fixed4 4 \
  --rounds 1 --warmup-rounds 0
tc -s qdisc show dev lo
```

### Validation

All 1,008 timed Cubic matrix rows were checked for complete matched sets of seven rounds per cell. The BBR runs are separate. At `60cfb757aaff013b2ca3d2dc9935af3694fd3664`, macOS `cargo test --locked --workspace` passed 439 tests with 5 ignored. Linux `cargo test --locked --lib -p quinn-udp -p quinn-proto -p quinn` passed 426 with 3 ignored. `cargo fmt --all -- --check`, strict locked workspace Clippy on macOS and Linux, and strict Windows GNU all-target Clippy for quinn-udp passed. Linux needed the Clippy component in the disposable guest. Windows cross-checks used the Clang overrides above because MinGW GCC was absent.

### Complete paired medians

<details>
<summary>Sent queue, default link · 133 transfers</summary>

| UDP B / workload | Arm | MiB/s | CPU ms/MiB | Server U/S | Client U/S | p50/p99 ms | RSS S/C | Loss | Probes/missed |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1452 bulk | fixed | 651.06 | 1.600 | 0.576/0.167 | 0.587/0.233 | — | 11.91/11.91 | 3003 | — |
| 1452 bulk | queue | 699.42 | 1.525 | 0.529/0.173 | 0.603/0.192 | — | 11.91/11.91 | 2990 | — |
| 1452 loss | fixed | 215.81 | 4.291 | 1.077/0.728 | 1.399/1.053 | — | 11.91/11.91 | 179 | — |
| 1452 loss | queue | 200.59 | 4.388 | 1.110/0.612 | 1.358/1.218 | — | 11.91/11.91 | 179 | — |
| 1452 mixed | fixed | 697.02 | 1.499 | 0.565/0.171 | 0.586/0.191 | 0.898/2.261 | 11.91/11.91 | 2784 | 169/4 |
| 1452 mixed | queue | 673.61 | 1.567 | 0.566/0.179 | 0.636/0.190 | 0.840/2.457 | 11.91/11.91 | 3205 | 177/10 |
| 1472 bulk | fixed | 658.13 | 1.593 | 0.595/0.175 | 0.613/0.232 | — | 11.91/11.91 | 2983 | — |
| 1472 bulk | queue | 650.55 | 1.605 | 0.538/0.183 | 0.663/0.217 | — | 11.91/11.91 | 2903 | — |
| 1472 loss | fixed | 223.94 | 4.294 | 1.268/0.660 | 1.409/1.132 | — | 11.91/11.91 | 176 | — |
| 1472 loss | queue | 213.56 | 4.442 | 1.299/0.738 | 1.359/1.046 | — | 11.91/11.91 | 176 | — |
| 1472 mixed | fixed | 662.64 | 1.606 | 0.575/0.189 | 0.608/0.215 | 1.415/2.412 | 11.91/11.91 | 2775 | 176/6 |
| 1472 mixed | queue | 676.04 | 1.580 | 0.531/0.189 | 0.624/0.225 | 1.146/2.678 | 11.91/11.91 | 3022 | 175/16 |
| 8192 bulk | fixed | 1140.75 | 0.917 | 0.315/0.109 | 0.324/0.165 | — | 11.91/11.91 | 1438 | — |
| 8192 bulk | queue | 1033.12 | 1.002 | 0.354/0.085 | 0.309/0.210 | — | 11.91/11.91 | 1428 | — |
| 8192 loss | fixed | 867.98 | 1.554 | 0.394/0.324 | 0.431/0.345 | — | 11.91/16.07 | 109 | — |
| 8192 loss | queue | 828.95 | 1.624 | 0.471/0.269 | 0.416/0.463 | — | 11.91/12.98 | 73 | — |
| 8192 mixed | fixed | 1110.73 | 0.934 | 0.330/0.099 | 0.317/0.170 | 0.700/1.677 | 11.91/11.91 | 1269 | 115/0 |
| 8192 mixed | queue | 1160.59 | 0.895 | 0.319/0.082 | 0.318/0.222 | 1.080/1.710 | 11.91/11.91 | 1454 | 108/1 |
| 8192 tcp | tcp-tls | 2861.12 | 0.631 | 0.208/0.068 | 0.208/0.100 | — | 11.91/11.91 | 0 | — |

</details>

<details>
<summary>UDP buffers, default link · 196 transfers</summary>

| UDP B / workload | Arm | MiB/s | CPU ms/MiB | Server U/S | Client U/S | p50/p99 ms | RSS S/C | Loss | Probes/missed |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1452 bulk | buf1 | 1171.20 | 1.295 | 0.494/0.164 | 0.534/0.144 | — | 11.88/11.88 | 0 | — |
| 1452 bulk | buf4 | 1123.45 | 1.321 | 0.520/0.185 | 0.538/0.163 | — | 11.88/12.01 | 0 | — |
| 1452 bulk | fixed | 702.69 | 1.472 | 0.540/0.203 | 0.580/0.244 | — | 12.01/12.01 | 3078 | — |
| 1452 loss | buf1 | 196.20 | 4.531 | 1.057/0.871 | 1.404/1.299 | — | 12.01/12.01 | 179 | — |
| 1452 loss | buf4 | 195.86 | 4.382 | 1.021/0.866 | 1.346/1.109 | — | 12.01/12.01 | 179 | — |
| 1452 loss | fixed | 191.76 | 4.456 | 1.117/0.768 | 1.430/1.119 | — | 11.88/11.88 | 179 | — |
| 1452 mixed | buf1 | 1178.92 | 1.359 | 0.514/0.156 | 0.538/0.157 | 1.404/3.325 | 11.88/11.88 | 0 | 86/18 |
| 1452 mixed | buf4 | 1232.65 | 1.322 | 0.509/0.174 | 0.536/0.135 | 1.102/3.031 | 12.01/12.01 | 0 | 90/13 |
| 1452 mixed | fixed | 676.48 | 1.547 | 0.545/0.179 | 0.576/0.245 | 1.208/2.647 | 11.88/12.01 | 3158 | 167/16 |
| 1472 bulk | buf1 | 1275.98 | 1.320 | 0.498/0.155 | 0.537/0.141 | — | 11.88/11.88 | 0 | — |
| 1472 bulk | buf4 | 1127.47 | 1.420 | 0.518/0.192 | 0.573/0.174 | — | 11.88/11.88 | 0 | — |
| 1472 bulk | fixed | 661.10 | 1.569 | 0.572/0.176 | 0.588/0.227 | — | 12.01/11.88 | 3036 | — |
| 1472 loss | buf1 | 209.55 | 4.311 | 1.137/0.620 | 1.347/0.976 | — | 12.01/12.01 | 176 | — |
| 1472 loss | buf4 | 212.75 | 4.444 | 1.148/0.741 | 1.455/1.123 | — | 12.01/12.01 | 176 | — |
| 1472 loss | fixed | 189.64 | 4.516 | 1.051/0.878 | 1.457/1.082 | — | 12.01/12.01 | 176 | — |
| 1472 mixed | buf1 | 1127.35 | 1.395 | 0.529/0.165 | 0.553/0.168 | 1.326/3.497 | 12.01/12.01 | 0 | 97/16 |
| 1472 mixed | buf4 | 1157.35 | 1.400 | 0.494/0.193 | 0.542/0.168 | 1.273/3.332 | 12.01/12.01 | 0 | 95/16 |
| 1472 mixed | fixed | 625.51 | 1.656 | 0.623/0.170 | 0.635/0.241 | 1.355/2.907 | 12.01/12.01 | 3212 | 175/26 |
| 8192 bulk | buf1 | 1411.36 | 0.749 | 0.263/0.097 | 0.256/0.134 | — | 12.01/20.80 | 0 | — |
| 8192 bulk | buf4 | 1480.39 | 0.713 | 0.246/0.098 | 0.270/0.136 | — | 12.01/20.86 | 0 | — |
| 8192 bulk | fixed | 1232.10 | 0.833 | 0.292/0.101 | 0.281/0.196 | — | 11.88/11.88 | 1361 | — |
| 8192 loss | buf1 | 873.06 | 1.552 | 0.469/0.234 | 0.423/0.440 | — | 12.01/18.15 | 76 | — |
| 8192 loss | buf4 | 928.22 | 1.537 | 0.393/0.264 | 0.394/0.450 | — | 12.01/20.22 | 84 | — |
| 8192 loss | fixed | 877.74 | 1.612 | 0.344/0.305 | 0.501/0.326 | — | 11.88/16.10 | 87 | — |
| 8192 mixed | buf1 | 1415.03 | 0.750 | 0.273/0.081 | 0.286/0.121 | 1.472/2.415 | 12.01/21.13 | 0 | 83/6 |
| 8192 mixed | buf4 | 1502.29 | 0.702 | 0.253/0.087 | 0.266/0.110 | 1.531/2.306 | 11.88/20.88 | 0 | 81/10 |
| 8192 mixed | fixed | 1233.95 | 0.841 | 0.283/0.107 | 0.299/0.149 | 0.738/1.847 | 12.01/12.01 | 1380 | 102/0 |
| 8192 tcp | tcp-tls | 3098.36 | 0.541 | 0.182/0.073 | 0.196/0.095 | — | 11.88/11.88 | 0 | — |

</details>

<details>
<summary>ACK tail, 1500 B link · 175 transfers</summary>

| UDP B / workload | Arm | MiB/s | CPU ms/MiB | Server U/S | Client U/S | p50/p99 ms | RSS S/C | Loss | Probes/missed |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1452 bulk | buf | 1747.36 | 1.098 | 0.436/0.119 | 0.475/0.074 | — | 12.04/12.04 | 0 | — |
| 1452 bulk | fixed | 1152.29 | 1.171 | 0.469/0.145 | 0.503/0.154 | — | 12.04/12.04 | 2911 | — |
| 1452 bulk | tail | 1153.77 | 1.150 | 0.456/0.122 | 0.479/0.104 | — | 12.04/12.04 | 2366 | — |
| 1452 bulk | tailbuf | 1691.00 | 1.105 | 0.451/0.119 | 0.474/0.091 | — | 12.04/12.04 | 0 | — |
| 1452 loss | buf | 336.55 | 3.133 | 0.722/0.677 | 1.040/0.765 | — | 12.04/12.04 | 179 | — |
| 1452 loss | fixed | 338.58 | 3.129 | 0.817/0.546 | 0.924/0.801 | — | 12.04/12.04 | 179 | — |
| 1452 loss | tail | 344.94 | 2.960 | 0.878/0.515 | 0.714/0.870 | — | 12.04/12.04 | 179 | — |
| 1452 loss | tailbuf | 334.92 | 3.085 | 0.891/0.555 | 1.057/0.690 | — | 12.04/12.04 | 179 | — |
| 1452 mixed | buf | 1654.71 | 1.134 | 0.437/0.119 | 0.482/0.090 | 1.160/2.759 | 12.04/12.04 | 0 | 73/2 |
| 1452 mixed | fixed | 1466.40 | 1.138 | 0.451/0.104 | 0.490/0.119 | 0.778/1.483 | 12.04/12.04 | 2594 | 87/0 |
| 1452 mixed | tail | 1096.50 | 1.233 | 0.487/0.110 | 0.521/0.111 | 0.959/1.579 | 12.04/12.04 | 2392 | 115/0 |
| 1452 mixed | tailbuf | 1597.45 | 1.122 | 0.444/0.105 | 0.474/0.101 | 1.196/3.139 | 12.04/12.04 | 0 | 73/6 |
| 1472 bulk | buf | 1587.24 | 1.110 | 0.430/0.120 | 0.487/0.082 | — | 12.04/12.04 | 0 | — |
| 1472 bulk | fixed | 1090.97 | 1.139 | 0.477/0.110 | 0.482/0.099 | — | 12.04/12.04 | 2405 | — |
| 1472 bulk | tail | 1423.74 | 1.132 | 0.434/0.121 | 0.476/0.087 | — | 12.04/12.04 | 2096 | — |
| 1472 bulk | tailbuf | 1684.78 | 1.106 | 0.424/0.121 | 0.474/0.095 | — | 12.04/12.04 | 0 | — |
| 1472 loss | buf | 315.50 | 3.254 | 0.852/0.583 | 1.083/0.739 | — | 12.04/12.04 | 176 | — |
| 1472 loss | fixed | 297.15 | 3.218 | 0.828/0.620 | 1.089/0.769 | — | 12.04/12.04 | 176 | — |
| 1472 loss | tail | 340.42 | 3.060 | 0.797/0.542 | 0.979/0.705 | — | 12.04/12.04 | 176 | — |
| 1472 loss | tailbuf | 335.86 | 3.134 | 0.750/0.666 | 1.078/0.813 | — | 12.04/12.04 | 176 | — |
| 1472 mixed | buf | 1856.48 | 1.062 | 0.415/0.116 | 0.458/0.075 | 1.077/2.107 | 12.04/12.04 | 0 | 67/2 |
| 1472 mixed | fixed | 1200.42 | 1.137 | 0.457/0.110 | 0.485/0.114 | 1.013/1.409 | 12.04/12.04 | 2364 | 106/0 |
| 1472 mixed | tail | 1152.74 | 1.160 | 0.451/0.117 | 0.497/0.105 | 0.689/1.165 | 12.04/12.04 | 2488 | 110/0 |
| 1472 mixed | tailbuf | 1762.12 | 1.068 | 0.425/0.121 | 0.458/0.085 | 1.047/2.425 | 12.04/12.04 | 0 | 70/2 |
| 8192 tcp | tcp-tls | 3335.26 | 0.438 | 0.155/0.046 | 0.170/0.077 | — | 12.04/12.04 | 0 | — |

</details>

<details>
<summary>GSO, 1500 B link · 175 transfers</summary>

| UDP B / workload | Arm | MiB/s | CPU ms/MiB | Server U/S | Client U/S | p50/p99 ms | RSS S/C | Loss | Probes/missed |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1452 bulk | buf | 1199.79 | 1.317 | 0.507/0.143 | 0.557/0.114 | — | 12.04/12.04 | 0 | — |
| 1452 bulk | fixed | 781.51 | 1.328 | 0.505/0.158 | 0.559/0.182 | — | 12.04/12.04 | 2736 | — |
| 1452 bulk | twenty | 859.58 | 1.258 | 0.503/0.106 | 0.574/0.100 | — | 12.04/12.04 | 2533 | — |
| 1452 bulk | twentybuf | 1494.25 | 1.183 | 0.490/0.098 | 0.516/0.094 | — | 12.04/12.04 | 0 | — |
| 1452 loss | buf | 268.98 | 3.626 | 0.927/0.695 | 1.125/0.972 | — | 12.04/12.04 | 179 | — |
| 1452 loss | fixed | 312.07 | 3.477 | 0.887/0.746 | 1.195/0.798 | — | 12.04/12.04 | 179 | — |
| 1452 loss | twenty | 248.75 | 3.671 | 1.015/0.601 | 1.101/1.023 | — | 12.04/12.04 | 179 | — |
| 1452 loss | twentybuf | 246.32 | 3.555 | 0.903/0.602 | 1.276/0.954 | — | 12.04/12.04 | 179 | — |
| 1452 mixed | buf | 1214.81 | 1.351 | 0.500/0.171 | 0.576/0.097 | 1.112/3.160 | 12.04/12.04 | 0 | 93/12 |
| 1452 mixed | fixed | 751.61 | 1.436 | 0.486/0.161 | 0.562/0.170 | 1.004/2.291 | 12.04/12.04 | 2891 | 161/5 |
| 1452 mixed | twenty | 869.38 | 1.329 | 0.538/0.123 | 0.551/0.150 | 0.827/1.714 | 12.04/11.91 | 2792 | 146/1 |
| 1452 mixed | twentybuf | 1600.27 | 1.184 | 0.478/0.103 | 0.521/0.098 | 1.482/2.723 | 12.04/12.04 | 0 | 77/3 |
| 1472 bulk | buf | 1081.36 | 1.353 | 0.498/0.171 | 0.555/0.131 | — | 11.91/11.91 | 0 | — |
| 1472 bulk | fixed | 733.83 | 1.401 | 0.576/0.128 | 0.575/0.154 | — | 12.04/12.04 | 2807 | — |
| 1472 bulk | twenty | 764.87 | 1.339 | 0.554/0.105 | 0.535/0.167 | — | 12.04/12.04 | 2624 | — |
| 1472 bulk | twentybuf | 1420.30 | 1.154 | 0.473/0.104 | 0.515/0.101 | — | 12.04/12.04 | 0 | — |
| 1472 loss | buf | 267.65 | 3.505 | 1.023/0.618 | 1.216/0.844 | — | 11.91/11.91 | 176 | — |
| 1472 loss | fixed | 234.76 | 3.835 | 1.057/0.613 | 1.212/0.830 | — | 12.04/12.04 | 176 | — |
| 1472 loss | twenty | 267.11 | 3.612 | 0.957/0.635 | 1.083/0.833 | — | 12.04/12.04 | 176 | — |
| 1472 loss | twentybuf | 220.00 | 3.769 | 1.019/0.639 | 0.993/1.063 | — | 11.91/11.91 | 176 | — |
| 1472 mixed | buf | 1577.96 | 1.219 | 0.452/0.153 | 0.498/0.108 | 1.521/3.160 | 12.04/12.04 | 0 | 76/4 |
| 1472 mixed | fixed | 656.37 | 1.582 | 0.592/0.175 | 0.614/0.184 | 1.088/2.617 | 12.04/12.04 | 2854 | 171/8 |
| 1472 mixed | twenty | 979.08 | 1.150 | 0.481/0.101 | 0.490/0.119 | 1.006/1.414 | 12.04/12.04 | 2749 | 130/0 |
| 1472 mixed | twentybuf | 1364.02 | 1.252 | 0.488/0.114 | 0.521/0.102 | 1.285/3.149 | 12.04/12.04 | 0 | 82/7 |
| 8192 tcp | tcp-tls | 3034.56 | 0.513 | 0.179/0.068 | 0.189/0.088 | — | 12.04/12.04 | 0 | — |

</details>

<details>
<summary>Per-stream credit, 1500 B link · 217 transfers</summary>

| UDP B / workload | Arm | MiB/s | CPU ms/MiB | Server U/S | Client U/S | p50/p99 ms | RSS S/C | Loss | Probes/missed |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1452 bulk | base | 577.47 | 1.799 | 0.659/0.226 | 0.652/0.276 | — | 12.04/12.04 | 3303 | — |
| 1452 bulk | w128 | 553.61 | 1.829 | 0.654/0.232 | 0.706/0.207 | — | 12.04/12.04 | 0 | — |
| 1452 bulk | w256 | 557.40 | 1.759 | 0.661/0.224 | 0.668/0.234 | — | 12.04/12.04 | 4093 | — |
| 1452 bulk | w512 | 588.83 | 1.754 | 0.653/0.217 | 0.649/0.225 | — | 12.04/12.04 | 2039 | — |
| 1452 bulk | w512buf | 663.55 | 1.638 | 0.588/0.209 | 0.632/0.219 | — | 12.04/12.04 | 0 | — |
| 1452 loss | base | 167.37 | 5.180 | 1.382/0.975 | 1.514/1.274 | — | 12.04/12.04 | 179 | — |
| 1452 loss | w128 | 174.48 | 5.298 | 1.275/1.050 | 1.576/1.268 | — | 12.04/12.04 | 179 | — |
| 1452 loss | w256 | 181.56 | 4.830 | 1.304/0.848 | 1.384/1.047 | — | 12.04/12.04 | 179 | — |
| 1452 loss | w512 | 214.51 | 4.377 | 1.156/0.771 | 1.329/1.037 | — | 12.04/12.04 | 179 | — |
| 1452 loss | w512buf | 170.58 | 5.012 | 1.321/0.831 | 1.456/1.229 | — | 12.04/12.04 | 179 | — |
| 1452 mixed | base | 568.08 | 1.813 | 0.640/0.208 | 0.671/0.261 | 1.048/3.198 | 12.04/12.04 | 2965 | 186/28 |
| 1452 mixed | w128 | 563.19 | 1.821 | 0.702/0.214 | 0.702/0.245 | 0.813/1.380 | 12.04/12.04 | 0 | 226/0 |
| 1452 mixed | w256 | 567.14 | 1.826 | 0.687/0.222 | 0.678/0.239 | 0.650/1.261 | 12.04/12.04 | 4482 | 225/0 |
| 1452 mixed | w512 | 627.95 | 1.662 | 0.641/0.194 | 0.639/0.221 | 1.056/1.764 | 12.16/12.04 | 2221 | 203/1 |
| 1452 mixed | w512buf | 629.66 | 1.718 | 0.621/0.223 | 0.631/0.255 | 1.337/2.281 | 12.04/12.04 | 0 | 199/11 |
| 1472 bulk | base | 574.41 | 1.849 | 0.645/0.208 | 0.678/0.286 | — | 12.04/12.04 | 2794 | — |
| 1472 bulk | w128 | 584.99 | 1.743 | 0.636/0.206 | 0.631/0.214 | — | 12.04/12.04 | 0 | — |
| 1472 bulk | w256 | 582.73 | 1.766 | 0.644/0.217 | 0.665/0.237 | — | 12.04/12.04 | 3444 | — |
| 1472 bulk | w512 | 592.32 | 1.734 | 0.616/0.161 | 0.658/0.232 | — | 12.04/12.04 | 2131 | — |
| 1472 bulk | w512buf | 721.49 | 1.521 | 0.559/0.207 | 0.610/0.205 | — | 12.04/12.04 | 0 | — |
| 1472 loss | base | 191.64 | 4.384 | 1.207/0.779 | 1.540/1.029 | — | 12.04/12.04 | 176 | — |
| 1472 loss | w128 | 171.72 | 5.310 | 1.350/1.051 | 1.304/1.418 | — | 12.04/12.04 | 176 | — |
| 1472 loss | w256 | 173.23 | 4.875 | 1.302/0.860 | 1.364/1.147 | — | 12.04/12.04 | 176 | — |
| 1472 loss | w512 | 181.96 | 4.703 | 1.211/0.920 | 1.382/1.182 | — | 12.04/12.04 | 176 | — |
| 1472 loss | w512buf | 171.73 | 4.972 | 1.329/0.793 | 1.386/1.129 | — | 12.04/12.04 | 176 | — |
| 1472 mixed | base | 610.38 | 1.704 | 0.603/0.195 | 0.603/0.295 | 1.303/2.998 | 12.16/12.16 | 2961 | 175/24 |
| 1472 mixed | w128 | 562.26 | 1.824 | 0.678/0.222 | 0.697/0.240 | 0.462/0.810 | 12.04/12.04 | 0 | 227/0 |
| 1472 mixed | w256 | 596.36 | 1.729 | 0.668/0.200 | 0.671/0.221 | 0.773/1.453 | 12.16/12.16 | 3903 | 214/0 |
| 1472 mixed | w512 | 577.61 | 1.786 | 0.635/0.210 | 0.641/0.255 | 1.312/1.909 | 12.04/12.04 | 2041 | 215/1 |
| 1472 mixed | w512buf | 701.79 | 1.557 | 0.586/0.168 | 0.618/0.208 | 1.150/2.191 | 12.04/12.04 | 0 | 178/6 |
| 8192 tcp | tcp-tls | 2531.93 | 0.627 | 0.190/0.093 | 0.215/0.117 | — | 12.04/12.04 | 0 | — |

</details>

<details>
<summary>Per-stream credit, 8192 B UDP · 112 transfers</summary>

| UDP B / workload | Arm | MiB/s | CPU ms/MiB | Server U/S | Client U/S | p50/p99 ms | RSS S/C | Loss | Probes/missed |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 8192 bulk | base | 1126.91 | 0.908 | 0.317/0.108 | 0.315/0.150 | — | 12.04/12.04 | 2113 | — |
| 8192 bulk | w128 | 1012.30 | 1.010 | 0.370/0.122 | 0.370/0.149 | — | 12.04/12.04 | 0 | — |
| 8192 bulk | w256 | 970.43 | 1.053 | 0.355/0.141 | 0.373/0.178 | — | 12.04/12.04 | 3000 | — |
| 8192 bulk | w512 | 1067.53 | 0.956 | 0.330/0.120 | 0.331/0.160 | — | 12.04/12.04 | 2405 | — |
| 8192 bulk | w512buf | 1183.35 | 0.879 | 0.305/0.106 | 0.313/0.146 | — | 12.04/12.04 | 0 | — |
| 8192 loss | base | 681.61 | 1.601 | 0.499/0.293 | 0.486/0.412 | — | 12.04/15.99 | 140 | — |
| 8192 loss | w128 | 548.07 | 1.937 | 0.514/0.337 | 0.576/0.365 | — | 12.04/13.82 | 145 | — |
| 8192 loss | w256 | 665.83 | 1.652 | 0.495/0.306 | 0.568/0.339 | — | 12.04/14.17 | 138 | — |
| 8192 loss | w512 | 684.92 | 1.553 | 0.487/0.188 | 0.466/0.380 | — | 12.04/14.19 | 140 | — |
| 8192 loss | w512buf | 698.21 | 1.617 | 0.519/0.222 | 0.592/0.293 | — | 12.04/17.94 | 110 | — |
| 8192 mixed | base | 904.56 | 1.134 | 0.363/0.142 | 0.373/0.246 | 1.000/2.279 | 12.04/12.04 | 2593 | 272/10 |
| 8192 mixed | w128 | 1028.58 | 0.984 | 0.356/0.132 | 0.345/0.167 | 0.798/1.161 | 12.04/12.04 | 0 | 247/0 |
| 8192 mixed | w256 | 997.79 | 1.024 | 0.364/0.123 | 0.351/0.162 | 0.928/1.304 | 12.04/12.04 | 3066 | 254/0 |
| 8192 mixed | w512 | 1059.00 | 0.962 | 0.339/0.115 | 0.329/0.177 | 0.982/1.869 | 12.04/12.04 | 1908 | 238/1 |
| 8192 mixed | w512buf | 1209.87 | 0.849 | 0.297/0.111 | 0.301/0.157 | 0.865/1.432 | 12.04/12.85 | 0 | 211/0 |
| 8192 tcp | tcp-tls | 2341.40 | 0.606 | 0.189/0.084 | 0.226/0.112 | — | 12.04/12.04 | 0 | — |

</details>

## BBR Careful Resume on December 12

`da2ff4d8c02238ae4015bf40c1ed10f597a568ad` implements opt-in [RFC 9959](https://www.rfc-editor.org/rfc/rfc9959.html) phases for experimental BBR. Default BBR and Cubic do not consult a cache. This uses the byte-window rules of sections 3 and 4, with a BBR Startup gate and Drain on retreat. The experimental BBR guidance in Appendix C describes an alternative gain-based rate probe. Quinn uses an additional transport pacing limit since its normal pacer uses the effective window.

### Integration

- On a cold transfer call `BbrConfig::careful_resume(None)`. Read `Connection::resume_snapshot()` after at least one full interval of clean delivery. The snapshot's `parameters()` return the minimum RTT and bytes delivered per RTT capped by the window. This avoids persisting a speculative or inflated window. Keep the observation time from `observed_at()`.
- Pass the snapshot to `BbrConfig::careful_resume(Some(snapshot))` on the next connection. Keep one trusted entry per peer and sending interface, remove it atomically before use and discard it on changes to route, interface, peer identity or traffic class. Clones share one claim. For disk storage restore the original observation age on the local monotonic clock using `BbrResume::new`. Only the IP address, age and one-shot claim are checked in Quinn. The application owns cache isolation, identity checks and persistence across processes.
- Wait for the established, validated path to acknowledge the initial flight, including gaps. Reject early congestion, observations aged five minutes or more, and samples outside (0.5, 1.5] times the saved RTT. On pre-jump loss or ECN, ordinary BBR handles the signal per section 3.2. A jump is at most half the saved delivery window, default cap 4 MiB, hard cap 16 MiB. Pace over the measured RTT with a burst limit of the lesser of IW and ten MTUs. A partial flight gets credit only for the capacity used.
- On loss, CE, a timeout or excessive RTT during the attempt, freeze at most half the tracked pipe with a two-packet floor, drain, discard tainted rate samples and return to BBR without retry. A validated jump seeds BBR from the acknowledged flight. Migration invalidates the attempt.

### Paired WAN emulation

LinuxKit arm64, two local processes on private IPv4 loopback in an isolated Docker network namespace, IP MTU 1500 and QUIC payload 1452. BBR at both peers, current-thread runtimes, no GSO, 4 MiB socket buffer requests, 8 MiB stream credit. Quinn BBR defaults to 200 base packets (240,000 bytes), so this differs from an IW10 deployment. Only the server receives the saved estimate. The cold comparator runs with the feature disabled. Each matrix calibrates once from a separate observed 64 MiB transfer, then reconstructs that input for independent trials. Three paired rounds randomize arm order with seed 569. Netem random packet losses are independent across arms. Four shared CPU slots per matrix.

Each pair is cold / warm. Rates and combined client plus server CPU are medians, paired change is the median of within-round throughput changes. Lost counts are median sender-reported losses. Overruns are summed namespace UDP RcvbufErrors across all three trials. These counters can overlap. RSS is client peak. RTT is the median final sender estimate. The relay and previous Riser deployment are outside these measurements.

- Clean cases use 40 ms delay each direction with zero configured loss. All degraded cases transfer 64 MiB. Loss applies 1% random loss in both directions from the start. Step adds the same loss after the namespace has sent at least 480 datagrams. High uses 70 ms each way plus 1% loss from the start.
- The unshaped matrix (`a08399ca58c74a6c5551ad00e53e8c306a85baa7`) measured 80,016 µs and 7,423,388 bytes, allowing a 3,711,694-byte jump. **Receive overruns increased on the clean workloads** even though all six jumps validated. The speed and CPU results therefore include recovery costs. A clean validation only covers the trial flight.

| Case | MiB/s | Paired Δ | CPU ms/MiB | Lost | Overruns | RSS MiB | RTT ms | Warm outcomes |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| Clean 64 MiB | 37.52 / 48.03 | +17.7% | 5.434 / 5.134 | 2 / 155 | 0 / 2045 | 12.60 / 12.73 | 82.6 / 81.8 | 3 validated |
| Clean 512 MiB | 70.59 / 75.77 | +7.9% | 3.873 / 3.724 | 2537 / 9140 | 7392 / 28034 | 14.99 / 17.53 | 81.9 / 82.0 | 3 validated |
| loss | 24.79 / 25.01 | +2.2% | 6.321 / 6.813 | 504 / 462 | 0 / 0 | 20.25 / 20.70 | 81.2 / 81.6 | 2 rejected, 1 retreated |
| step | 24.36 / 28.63 | +16.6% | 6.029 / 5.903 | 494 / 464 | 0 / 0 | 22.09 / 22.50 | 81.4 / 81.5 | 3 retreated |
| high | 15.61 / 15.08 | -4.4% | 7.123 / 7.477 | 460 / 484 | 0 / 0 | 20.57 / 19.57 | 141.2 / 141.4 | 3 rejected |

### Rate-limited control

`4e9aa4cde0e5ee64e1ca0fd68d487a08d01d8f68` adds a shared 400 Mbit/s rate to the same loopback netem queue. This controls delivery bursts and also introduces queueing delay, including for ACKs. The 80 ms base RTT does not imply an 80 ms loaded RTT. Calibration measured 80,075 µs and 2,924,343 bytes, allowing a 1,462,171-byte jump.

| Case | MiB/s | Paired Δ | CPU ms/MiB | Lost | Overruns | RSS MiB | RTT ms | Warm outcomes |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| Clean 64 MiB | 28.22 / 34.84 | +23.1% | 10.763 / 9.941 | 0 / 0 | 0 / 0 | 12.71 / 12.71 | 135.5 / 143.8 | 3 validated |
| Clean 512 MiB | 42.99 / 42.75 | -0.4% | 9.465 / 9.568 | 0 / 0 | 0 / 0 | 12.71 / 12.71 | 100.3 / 138.9 | 3 validated |
| loss | 25.08 / 25.88 | +3.0% | 11.350 / 10.834 | 473 / 470 | 0 / 0 | 22.38 / 21.53 | 86.2 / 86.5 | 3 rejected |
| step | 25.55 / 23.03 | -9.9% | 12.401 / 10.033 | 473 / 493 | 0 / 0 | 22.23 / 26.91 | 84.9 / 84.9 | 3 retreated |
| high | 17.78 / 18.72 | +6.4% | 12.930 / 11.446 | 460 / 457 | 0 / 0 | 22.09 / 18.86 | 141.3 / 141.7 | 3 rejected |

All 60 measured transfers and both calibration runs completed. The 400 Mbit/s control eliminated receive overruns. The warm 64 MiB case improved in both matrices. On the rate-limited 512 MiB case throughput was flat, CPU rose slightly and the final RTT was higher. On the step workload all six attempts retreated. Paired throughput fell 9.9% in the rate-limited step case with 493 vs 473 median losses. Independent random drops and three trials per arm cannot establish equal loss rates or attribute that difference to the controller. High RTT plus loss rejected every attempt before the jump. No cross-host or Riser performance claim follows from these measurements. Keep this opt-in pending a deployment-specific test of queueing, mixed p99 and loss.

### Reproduction

Use a private Linux network namespace with only loopback active and NET_ADMIN for that namespace. The harness replaces and deletes its loopback qdisc. Reserve four CPUs on the shared host before running. The release executable is identical in both matrices.

```sh
export CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 RUSTC_WRAPPER="$(command -v sccache || true)"
cargo build --locked --release -p bench --bin transport
# Only in the isolated network namespace
ip link set dev lo mtu 1500 up
ethtool -K lo gso off gro off tso off tx-udp-segmentation off
python3 -B bench/resume_matrix.py target/release/transport --rounds 3 > paired.jsonl
python3 -B bench/resume_matrix.py target/release/transport --rounds 3 --rate-mbit 400 > rate.jsonl
```

### Validation

- Locked workspace tests passed on macOS (453 passed, 5 ignored) and LinuxKit arm64 (459 passed, 4 ignored). Both ran 14 new tests covering 11 deterministic controller cases, two proptest properties and one simulated connection test with both a clean path and CE marking.
- Strict Clippy passed with `--locked --workspace --exclude fuzz --all-targets -- -D warnings` on macOS, Linux and the `x86_64-pc-windows-gnu` cross target. Native builds also linted fuzz separately from its own directory to pick up its Cargo flags. The Windows check used Apple Clang with MinGW-w64 10.0.0 headers and did not run Windows binaries.
- All verification and timing grants used four CPU slots and were released after each run. No native Riser or cross-host tests were run for this change.

## BBR startup and ProbeRTT audit, December 12

**Confirmed early ProbeRTT.** On `main` at `b209d0c6`, the first mode assertion in the new test failed with `left: ProbeRtt` and `right: Startup`. The test supplied a non-application-limited ACK 80 ms after transmission. An absent probe timestamp was treated as expired. ProbeRTT suspended growth until the flight drained, then required at least 200 ms and a round boundary. BBR uses 0.75 of estimated BDP for this probe, with a four-MTU floor and a fallback to the initial window for a zero estimate. It does not invariably limit the sender to four packets. Application-limited ACKs, quiescence and Careful Resume can also affect entry. The result does not establish a 200 ms penalty on every path.

Quinn calls the congestion controller before updating the shared RTT estimator for that ACK. The controller now takes the shortest positive RTT from newly acknowledged packets with the common ACK timestamp. It initializes the clock on the first measurement, refreshes it on a lower sample, and replaces an expired sample even if the path has slowed. It remembers a round completed during the 200 ms interval and starts a new clock at probe exit. See the [QUICHE timestamp logic](https://github.com/google/quiche/blob/84070f934db387a393273113263f6528d81cd72a/quiche/quic/core/congestion_control/bbr_sender.cc#L535-L552) and [probe exit](https://github.com/google/quiche/blob/84070f934db387a393273113263f6528d81cd72a/quiche/quic/core/congestion_control/bbr_sender.cc#L682-L708).

**Decision.** Keep the clock and arithmetic fixes. In the exclusive Ubuntu block, BBR improved from 503.84 to 1,888.19 MiB/s and from 1.938 to 1.070 ms/MiB. Mixed 1 ms echo p99 rose from 1.811 to 2.110 ms in a separate 21-round repeat. The rate sampler and driver experiments remain out of the fork. Cubic remains the default.

### Arms and methods

- `cubic` uses the default controller from the first binary in each matrix. `audit` uses BBR at `5d5f63b94cea4b905b9d30c5a28c09d55b2744f9`, the Riser audit revision. `old` uses BBR at `65d13c2ab65bc9f55680db021f0e04b408f7631e`, the pre-change fork with optional Careful Resume.
- `timer` is the isolated clock change at `3a755235ffc7f70f5df62aab79b9736b91b9ac5d`. [Fork draft #5](https://github.com/huntharo/quinn/pull/5) ports only that fix and its deterministic tests to main at `21febc2b0e08f3df7b74b7a87ca99d1b2cead06d`. The timings use the fork harness, not the PR branch.
- `precise` adds `f9415d2ae3d037df0db45c8d63b669142b1aa650`. Converting RTT directly to fractional seconds avoids the overflowing integer microseconds-times-rate intermediate and preserves sub-microsecond samples. A deterministic 500 ns at 12 GB/s and gain two gives 12,000 bytes. This is a correctness fix, with no consistent speed advantage over the timer alone.
- The old sampler uses just the first packet in an ACK batch for rate and ignores subsequent packets with the same timestamp. It also passes only new highs to a ten-round maximum filter, preventing old peaks from expiring. `group` accumulates bytes per distinct timestamp and admits lower rates but still samples on each packet. `end` defers rate calculation until the end of the ACK batch. Both use the most recent transmit interval rather than per-packet delivery snapshots. Neither implements the full QUICHE bandwidth sampler.
- `34a34f7acd05ca599e9be5c38d1dcabba97f120d` adds the matrix and switch accounting. Every row uses separate IPv4 loopback peers with current-thread Tokio, 1,452-byte UDP payloads and full payload verification. All measurements use the client request-to-completion interval. Independent medians include client + server process CPU (user + system), voluntary switches from both peers via wait4, client ACK frames per transfer, wall time and sender-reported losses. Overruns are summed namespace UDP receive errors across rounds and are not additive to the sender loss count. Seed 42 shuffles whole blocks, not netem loss events.

### Ubuntu loopback, 128 MiB

Linux 7.0.0-48-generic arm64 on four vCPUs sharing the M5 Max, loopback link MTU 65,536, GSO enabled, 1 MiB UDP buffer requests and default flow control. All binaries were built in release mode with the same Linux arm64 toolchain and run in the assigned Ubuntu workspace. One warm-up block discarded. The primary comparison reserved the entire host CPU pool for timing.

| Arm | n | MiB/s | ms/MiB | Vol/MiB | ACKs | Wall ms | Lost | Overruns |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| audit | 7 | 505.00 | 1.981 | 69.77 | 5,809 | 253.47 | 0 | 0 |
| cubic | 7 | 1,935.60 | 1.042 | 1.03 | 1,600 | 66.13 | 0 | 0 |
| end | 7 | 1,888.98 | 1.068 | 0.70 | 1,684 | 67.76 | 0 | 0 |
| old | 7 | 503.84 | 1.938 | 68.79 | 6,011 | 254.05 | 0 | 0 |
| precise | 7 | 1,888.19 | 1.070 | 1.08 | 1,736 | 67.79 | 0 | 0 |
| timer | 7 | 1,804.61 | 1.085 | 1.09 | 1,757 | 70.93 | 0 | 0 |

The timer fix alone reduced median wall time by 183.12 ms from the pre-change fork. That isolates the dominant startup cost. In the same block, `precise` reduced combined CPU by 45.41%, voluntary switches by 98.47% and ACKs by 70.55% using within-round median changes. Against Cubic the paired residual for `precise` was 0.64% lower throughput and 2.97% higher CPU. Medians of paired ratios differ from ratios of medians.

<details>
<summary>Preliminary loopback blocks</summary>

Two preliminary four-slot blocks also reproduced the cliff under different host loads. Each discarded its own warm-up. Compare only within each block.

| Arm | n | MiB/s | ms/MiB | Vol/MiB | ACKs | Wall ms | Lost | Overruns |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| audit | 7 | 504.25 | 1.911 | 68.94 | 5,801 | 253.84 | 0 | 0 |
| cubic | 7 | 1,899.54 | 1.032 | 1.12 | 1,625 | 67.38 | 0 | 0 |
| old | 7 | 503.61 | 1.925 | 69.12 | 6,141 | 254.16 | 0 | 0 |
| precise | 7 | 1,793.89 | 1.065 | 0.95 | 1,711 | 71.35 | 0 | 0 |
| timer | 7 | 1,856.61 | 1.045 | 0.88 | 1,697 | 68.94 | 0 | 0 |
| audit | 11 | 467.30 | 2.193 | 48.27 | 4,120 | 273.92 | 0 | 0 |
| cubic | 11 | 1,617.83 | 1.204 | 0.99 | 1,353 | 79.12 | 0 | 0 |
| group | 11 | 1,469.14 | 1.353 | 1.03 | 1,591 | 87.13 | 0 | 0 |
| old | 11 | 487.16 | 2.077 | 56.20 | 4,891 | 262.75 | 0 | 0 |
| precise | 11 | 1,614.74 | 1.217 | 1.02 | 1,634 | 79.27 | 0 | 0 |
| timer | 11 | 1,569.67 | 1.268 | 0.95 | 1,454 | 81.55 | 0 | 0 |

</details>

### Mixed Ubuntu guardrail

Same guest and socket settings, 512 MiB bulk with a higher-priority one-byte echo scheduled every millisecond. The probe includes scheduler delay. Each cell is a median across runs, including the per-run latency percentiles. The initial seven rounds used seed 42, the independent 21-round repeat used 570. Each block had a discarded warm-up and exclusive host reservation.

| Arm | n | MiB/s | ms/MiB | Vol/MiB | ACKs | Wall ms | Lost | p50 ms | p99 ms | Probes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| cubic | 7 | 1,729.49 | 1.107 | 0.78 | 5,464 | 296.04 | 0 | 0.834 | 1.917 | 251 |
| end | 7 | 1,628.99 | 1.119 | 0.71 | 5,318 | 314.30 | 0 | 0.878 | 2.043 | 272 |
| old | 7 | 1,085.21 | 1.315 | 18.47 | 11,044 | 471.80 | 0 | 0.716 | 1.316 | 434 |
| precise | 7 | 1,830.91 | 1.058 | 0.79 | 5,875 | 279.64 | 0 | 0.860 | 1.784 | 250 |
| timer | 7 | 1,839.40 | 1.087 | 0.73 | 5,284 | 278.35 | 0 | 0.684 | 1.367 | 255 |
| cubic | 21 | 1,797.62 | 1.051 | 0.67 | 6,268 | 284.82 | 0 | 0.906 | 2.011 | 215 |
| end | 21 | 1,753.98 | 1.060 | 0.74 | 6,555 | 291.91 | 0 | 0.865 | 2.166 | 239 |
| old | 21 | 1,068.86 | 1.307 | 18.47 | 12,930 | 479.02 | 0 | 0.686 | 1.811 | 426 |
| precise | 21 | 1,742.16 | 1.055 | 1.01 | 7,195 | 293.89 | 0 | 0.893 | 2.110 | 233 |
| timer | 21 | 1,814.91 | 1.049 | 0.85 | 7,097 | 282.11 | 0 | 0.856 | 1.904 | 234 |

### LinuxKit WAN, 64 MiB

The same M5 Max hosted a separate LinuxKit arm64 guest. Each matrix ran in a private Docker network namespace with four CPU slots, a 1,500-byte loopback link, GSO disabled, 4 MiB requested UDP buffers and 8 MiB stream credit. Netem imposed 40 ms each way with no configured loss (`clean`) or independent 1% random loss on both data and ACKs (`loss`). These are emulations, not cross-host or kernel TCP results. Independent random packet drops mean matching round and order do not match dropped packet numbers.

Bare names are cold. Warm arms replay a fixed measurement from the preceding Careful Resume ledger as test input to make the jump identical across revisions. The initial live calibration finished with an empty snapshot following congestion and was excluded before starting any paired block. Unshaped inputs were 80,016 µs and 7,423,388 bytes. Shaped inputs were 80,075 µs and 2,924,343 bytes. V/R/T/U counts are validated, rejected before jumping, retreated and underused. All completed warm transfers ended in Normal. A warm trial can reject or retreat early and then proceed with ordinary BBR.

#### Timer and fractional RTT comparison

| Case and arm | n | MiB/s | ms/MiB | Vol/MiB | ACKs | Wall ms | Lost | Overruns | V/R/T/U |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| clean cubic | 3 | 39.04 | 5.414 | 29.34 | 2,212 | 1,639.30 | 0 | 0 | — |
| clean old | 3 | 45.04 | 5.145 | 28.61 | 2,039 | 1,421.04 | 1 | 0 | — |
| clean old warm | 3 | 49.89 | 4.954 | 23.86 | 2,148 | 1,282.78 | 1 | 245 | 3 / 0 / 0 / 0 |
| clean precise | 3 | 51.85 | 5.157 | 29.81 | 2,368 | 1,234.39 | 0 | 0 | — |
| clean precise warm | 3 | 53.08 | 4.957 | 28.91 | 2,039 | 1,205.83 | 1 | 0 | 3 / 0 / 0 / 0 |
| clean timer | 3 | 51.10 | 4.975 | 26.05 | 2,116 | 1,252.54 | 0 | 0 | — |
| clean timer warm | 3 | 50.06 | 5.517 | 25.84 | 2,138 | 1,278.58 | 28 | 0 | 3 / 0 / 0 / 0 |
| loss old | 3 | 24.43 | 8.263 | 37.58 | 2,691 | 2,620.21 | 487 | 0 | — |
| loss old warm | 3 | 26.53 | 7.173 | 32.50 | 2,212 | 2,411.96 | 495 | 0 | 0 / 2 / 1 / 0 |
| loss precise | 3 | 32.10 | 7.632 | 32.45 | 2,467 | 1,994.01 | 494 | 0 | — |
| loss precise warm | 3 | 28.86 | 7.226 | 33.42 | 2,277 | 2,217.55 | 497 | 0 | 0 / 1 / 2 / 0 |
| loss timer | 3 | 31.70 | 7.550 | 31.72 | 2,639 | 2,019.04 | 521 | 0 | — |
| loss timer warm | 3 | 30.31 | 6.364 | 31.69 | 2,200 | 2,111.69 | 489 | 0 | 0 / 3 / 0 / 0 |

<details>
<summary>Rejected bandwidth estimator trials</summary>

#### Per-packet grouping screen

| Case and arm | n | MiB/s | ms/MiB | Vol/MiB | ACKs | Wall ms | Lost | Overruns | V/R/T/U |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| clean cubic | 3 | 38.56 | 5.649 | 28.84 | 2,137 | 1,659.69 | 4 | 0 | — |
| clean group | 3 | 53.17 | 5.205 | 25.14 | 2,030 | 1,203.58 | 1 | 0 | — |
| clean group warm | 3 | 53.49 | 4.891 | 24.20 | 1,967 | 1,196.41 | 134 | 1443 | 3 / 0 / 0 / 0 |
| clean old | 3 | 36.38 | 5.604 | 30.14 | 2,237 | 1,759.16 | 13 | 0 | — |
| clean old warm | 3 | 50.30 | 5.656 | 29.30 | 2,293 | 1,272.36 | 59 | 0 | 3 / 0 / 0 / 0 |
| clean precise | 3 | 50.53 | 5.342 | 24.89 | 2,006 | 1,266.49 | 0 | 0 | — |
| clean precise warm | 3 | 52.87 | 5.355 | 30.70 | 2,149 | 1,210.43 | 0 | 0 | 3 / 0 / 0 / 0 |
| loss group | 3 | 31.11 | 6.594 | 29.55 | 2,072 | 2,057.14 | 505 | 0 | — |
| loss group warm | 3 | 26.88 | 5.766 | 29.89 | 2,039 | 2,380.61 | 455 | 0 | 0 / 1 / 2 / 0 |
| loss old | 3 | 24.61 | 7.613 | 36.55 | 2,562 | 2,600.06 | 472 | 0 | — |
| loss old warm | 3 | 29.75 | 6.912 | 33.94 | 2,363 | 2,150.97 | 469 | 0 | 0 / 3 / 0 / 0 |
| loss precise | 3 | 29.55 | 6.966 | 31.95 | 2,315 | 2,165.58 | 507 | 0 | — |
| loss precise warm | 3 | 29.79 | 7.266 | 33.98 | 2,441 | 2,148.10 | 501 | 0 | 0 / 3 / 0 / 0 |

#### End-of-batch sampling screen

| Case and arm | n | MiB/s | ms/MiB | Vol/MiB | ACKs | Wall ms | Lost | Overruns | V/R/T/U |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| clean cubic | 3 | 38.20 | 5.693 | 29.75 | 2,203 | 1,675.60 | 27 | 0 | — |
| clean end | 3 | 50.40 | 5.025 | 23.75 | 1,782 | 1,269.75 | 1 | 213 | — |
| clean end warm | 3 | 53.42 | 4.415 | 25.38 | 1,773 | 1,198.02 | 6 | 0 | 3 / 0 / 0 / 0 |
| clean old | 3 | 38.45 | 5.560 | 28.61 | 2,161 | 1,664.50 | 0 | 0 | — |
| clean old warm | 3 | 49.78 | 4.688 | 25.55 | 1,943 | 1,285.61 | 1 | 0 | 3 / 0 / 0 / 0 |
| clean precise | 3 | 50.65 | 5.131 | 26.02 | 2,154 | 1,263.48 | 1 | 0 | — |
| clean precise warm | 3 | 52.36 | 5.330 | 27.39 | 2,116 | 1,222.26 | 1 | 0 | 3 / 0 / 0 / 0 |
| loss end | 3 | 31.99 | 6.491 | 29.88 | 2,270 | 2,000.74 | 493 | 0 | — |
| loss end warm | 3 | 30.96 | 5.128 | 26.98 | 1,866 | 2,067.04 | 498 | 0 | 0 / 2 / 1 / 0 |
| loss old | 3 | 25.82 | 7.001 | 33.30 | 2,364 | 2,478.44 | 500 | 0 | — |
| loss old warm | 3 | 26.57 | 5.646 | 34.30 | 2,146 | 2,408.86 | 451 | 0 | 0 / 1 / 2 / 0 |
| loss precise | 3 | 31.46 | 5.417 | 27.95 | 2,129 | 2,034.37 | 463 | 0 | — |
| loss precise warm | 3 | 31.35 | 6.957 | 29.95 | 2,420 | 2,041.38 | 507 | 0 | 0 / 3 / 0 / 0 |

</details>

#### Shared 400 Mbit/s netem control

| Case and arm | n | MiB/s | ms/MiB | Vol/MiB | ACKs | Wall ms | Lost | Overruns | V/R/T/U |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| clean cubic | 3 | 28.27 | 10.642 | 506.67 | 19,535 | 2,263.98 | 0 | 0 | — |
| clean end | 3 | 34.32 | 9.806 | 539.50 | 20,191 | 1,865.04 | 0 | 0 | — |
| clean end warm | 3 | 34.53 | 10.142 | 529.86 | 20,012 | 1,853.57 | 0 | 0 | 2 / 0 / 0 / 1 |
| clean old | 3 | 28.30 | 9.077 | 556.16 | 20,103 | 2,261.82 | 0 | 0 | — |
| clean old warm | 3 | 34.58 | 9.943 | 523.81 | 19,856 | 1,850.83 | 0 | 0 | 2 / 0 / 0 / 1 |
| clean precise | 3 | 34.44 | 8.879 | 606.39 | 21,217 | 1,858.57 | 0 | 0 | — |
| clean precise warm | 3 | 34.77 | 9.473 | 607.25 | 21,115 | 1,840.79 | 0 | 0 | 3 / 0 / 0 / 0 |
| loss end | 3 | 23.50 | 10.926 | 612.86 | 20,523 | 2,722.96 | 477 | 0 | — |
| loss end warm | 3 | 23.73 | 11.928 | 551.08 | 19,679 | 2,697.07 | 481 | 0 | 0 / 2 / 1 / 0 |
| loss old | 3 | 19.97 | 11.056 | 603.86 | 20,458 | 3,205.45 | 496 | 0 | — |
| loss old warm | 3 | 25.19 | 11.110 | 604.83 | 20,875 | 2,540.21 | 505 | 0 | 0 / 2 / 1 / 0 |
| loss precise | 3 | 23.11 | 10.461 | 626.53 | 20,507 | 2,769.55 | 478 | 0 | — |
| loss precise warm | 3 | 23.82 | 10.805 | 635.11 | 20,942 | 2,687.34 | 496 | 0 | 0 / 3 / 0 / 0 |

A separate single Cubic loss control on `65d13c2a` completed in 317,516.01 ms at 0.20 MiB/s and 114.631 ms/MiB with 1,390.88 voluntary switches/MiB, 22,442 client ACKs, 470 sender losses and zero overruns. It ran separately because of its duration. Do not treat that result as a matched estimate of the relative speed of the controllers.

In the timer comparison, cold `precise` gained 17.03% paired throughput at zero configured loss and 30.15% at 1% loss. Warm gains were 5.89% and 8.77%, respectively, with 0.07% and 0.74% higher paired CPU. Results varied across blocks. Under the 400 Mbit/s ceiling the warm loss median fell from 25.19 to 23.82 MiB/s. This evidence supports a cold-start improvement. It does not establish a universal WAN win. No kernel TCP comparison was rerun.


### What shipped and what did not

The fork retains `precise`. The clock change accounts for most of the speedup. The BDP change fixes two deterministic arithmetic errors. The mixed echo cost is material. In the 21-round repeat, pre-change BBR versus `precise` delivered 1,068.86 versus 1,742.16 MiB/s, with p99 rising from 1.811 to 2.110 ms. Within pairs the median p99 increase was 18.75%, and 16 of 21 rounds were worse. The median fraction of scheduled probes missed rose from 6.6% to 27.7%. This workload measures scheduling under saturation. Finishing bulk sooner shortens the sampling period. Do not infer latency parity or use these numbers to justify a default switch from Cubic.

Neither rate-sampling rewrite shipped. The synthetic case of ten 1,200-byte packets delivered together every 10 ms should yield 1,200,000 B/s. The current sampler computes a single-packet 120,000 B/s then ignores zero deltas. Its maximum filter also cannot age out a peak when only new highs are submitted. Both experimental fixes passed that test, including the transition to a lower delivery rate. The per-packet version raised loopback CPU from 1.217 to 1.353 ms/MiB in the 11-round block and recorded 1,443 warm receive overruns in its WAN screen. The end-of-batch version was close in bulk but raised median mixed p99 from 2.110 to 2.166 ms in the 21-round comparison and raised rate-limited cold CPU from 8.879 to 9.806 ms/MiB. It also recorded 213 receive overruns in the unshaped cold comparison. The open problem is a delivery model that relates the bytes acknowledged to their actual send interval, including application-limited periods.

### Reader scheduling control

A separate 11-round mixed block under exclusive reservation tested yielding after ten instead of twenty datagrams if a stream reader was waiting. `fair`, `fairend` and `faircubic` apply that change to `precise`, `end` and Cubic respectively. Throughput was lower throughout this block, so compare its arms only with one another. On `precise`, the smaller budget reduced throughput and increased latency. It was discarded.

| Arm | n | MiB/s | ms/MiB | Vol/MiB | ACKs | Wall ms | Lost | p50 ms | p99 ms | Probes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| cubic | 11 | 1,188.68 | 1.549 | 0.83 | 4,348 | 430.73 | 0 | 1.387 | 3.086 | 204 |
| end | 11 | 1,167.51 | 1.536 | 0.94 | 4,309 | 438.54 | 0 | 1.203 | 3.136 | 243 |
| fair | 11 | 1,086.78 | 1.666 | 0.91 | 4,475 | 471.12 | 0 | 1.417 | 3.383 | 237 |
| faircubic | 11 | 1,140.41 | 1.645 | 0.92 | 4,552 | 448.96 | 0 | 1.211 | 3.072 | 249 |
| fairend | 11 | 1,084.64 | 1.670 | 1.14 | 4,846 | 472.05 | 0 | 1.199 | 2.838 | 283 |
| old | 11 | 799.06 | 1.832 | 7.63 | 6,151 | 640.75 | 0 | 1.022 | 2.927 | 397 |
| precise | 11 | 1,196.94 | 1.566 | 0.85 | 4,332 | 427.76 | 0 | 1.273 | 2.995 | 231 |

### Reproduction and checks

Build each revision with `cargo build --release --locked -p bench --bin transport` and copy the executables to the paths below. Use the harness from `34a34f7a`. The names below identify the revision, and each command starts an independent matrix. Use a disposable Linux network namespace containing only loopback for WAN runs. Those commands change offload and qdisc settings on that interface. The VM loopback runs do not change the link or use netem.

```sh
export CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 RUSTC_WRAPPER="$(command -v sccache || true)"
python3 -B bench/bbr_matrix.py loop 7 ./bins/audit ./bins/old ./bins/timer ./bins/precise
# In a private netns only
ip link set dev lo mtu 1500 up
python3 -B bench/bbr_matrix.py wan 3 ./bins/old ./bins/timer ./bins/precise --saved 80016 7423388
python3 -B bench/bbr_matrix.py shaped 3 ./bins/old ./bins/precise --saved 80075 2924343
python3 -B bench/bbr_matrix.py cubic-loss 1 ./bins/old
```

To rerun the mixed control use the same loopback binaries and `bench/transport_matrix.py` with scenario mixed, 512 MiB, probe interval 1 ms, payload 1452, zero worker threads and `--udp-buffer-mib 1`. Run both peers with `--bbr` only in the BBR arms. The research runs included additional rejected arms, so the retained-arm reproduction above changes the shuffle. Rejected patch fingerprints (Git blob hashes of the local diffs against `34a34f7a`, not published commits) are `bcc3232eac23e18c618d92438fe2c6a6a5c65a0e` for group, `cf3c3dd6de49b789d41df8286aaacaeb0bd37744` for end and `8bee12503d4f066588f38626764ab3d19eff7c35` for fair.

**Verification.** Five new regression tests include one proptest over RTT sequences. All 23 focused BBR tests passed on each native platform, including the 14 existing Careful Resume tests. Locked workspace results were 458 passed and 5 ignored on macOS, 464 passed and 4 ignored on LinuxKit. Strict Clippy passed for all non-fuzz workspace targets on macOS, Linux and Windows GNU, with separate native fuzz checks. Windows was cross-checked only. The isolated draft passed 437 workspace tests with 5 ignored on macOS. Its lint check allowed the inherited `clippy::nonminimal_bool` on unchanged main. No such allowance was needed on the fork. All CPU reservations were released after the corresponding run.

## December 13 model-based congestion experiments

Source `1caf744d` on `perf/model-based-congestion`, based on `24bcb67c`. [Reproduction instructions and controller scope](docs/congestion.md). These measurements compare the controllers on the same transport revision. They do not isolate changes to default CUBIC from the previous release. All new model senders remain opt-in.

### Regression evidence

* `cf2138c9` reproduced a stale 12,000,000 B/s estimate after 30 rounds delivering 1,200,000 B/s. `583f7524` feeds eligible lower samples to the aging filter.
* `ed0cd2e1` exposed a CUBIC fast-convergence origin of 7,140 B after reduction to 8,400 B and the ability to undo a later ECN reduction. `9ceafddf` fixes both. `79f68bcd` pauses the curve while the pipe is empty.
* `6fcfe539` adds per-packet send history hooks and direct pacing. `dafc5da9` implements the experimental models. `fa5c3dd5` reproduced v1 drain-index advancement and a recovery floor below four packets after an MTU increase. `ed012858` fixes both.
* In the first Linux clean run at `41d52e95`, two transfers finished and the third, v3, sent only about 15 MB of traffic after 50 seconds without qdisc drops. I stopped that private container. In a separate instrumented reproduction the sender requested 1,290,167 B/s while sampling about 650,000 B/s. `024f70bb` reproduced 51 sends against a budget of 101 when a 1 ms refill woke every 2 ms. `1caf744d` separates wakeup quantum from bounded catch-up capacity. The test now sends 101 packets. The stopped trial is excluded from the completed matrix below.

### Linux netem

LinuxKit arm64, four-vCPU container, private IPv4 loopback, 1,500 B interface MTU and 1,452 B QUIC payload limit. Tokio current-thread processes with 4 MiB requested socket buffers, 8 MiB stream credit, GSO disabled. Each arm starts with 14,520 B. Each cell is the median of three 64 MiB transfers in shuffled blocks with 40 ms delay each way, unshaped rate, 50,000-packet netem queue, and either no injected loss or 1% random bidirectional loss. The 24 timed transfers completed with zero UDP receive overruns. These are emulated paths on one host. The physical cross-region results elsewhere in this ledger concern different code.

Combined CPU includes both processes. User and system columns are ms/MiB, RSS is peak MiB per process, and lost is the sender's declared packet loss. Metrics are independent medians and can differ from the sum of displayed components.

#### clean, 1452 B, 64 MiB

| Controller | MiB/s | ms/MiB | user | system | server lost | client RSS | server RSS | overruns |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| legacy | 39.543 | 4.926 | 2.518 | 2.409 | 1.000 | 12.473 | 12.473 | 0.000 |
| v1 | 42.820 | 5.596 | 2.948 | 2.560 | 0.000 | 12.473 | 12.473 | 0.000 |
| v2 | 43.088 | 5.357 | 2.763 | 2.515 | 0.000 | 12.473 | 12.473 | 0.000 |
| v3 | 42.905 | 5.584 | 3.175 | 2.392 | 0.000 | 12.473 | 12.473 | 0.000 |

#### loss, 1452 B, 64 MiB

| Controller | MiB/s | ms/MiB | user | system | server lost | client RSS | server RSS | overruns |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| legacy | 25.344 | 7.061 | 3.916 | 3.145 | 508.000 | 20.574 | 12.473 | 0.000 |
| v1 | 25.519 | 7.562 | 4.114 | 3.553 | 485.000 | 21.973 | 12.473 | 0.000 |
| v2 | 25.317 | 7.159 | 3.932 | 3.401 | 465.000 | 20.695 | 12.473 | 0.000 |
| v3 | 25.458 | 7.724 | 4.208 | 3.494 | 469.000 | 23.129 | 12.473 | 0.000 |

All three models improved clean median throughput by 8–9% with 9–14% more CPU per MiB. With loss, the v2 trials were 10.42, 25.68 and 25.32 MiB/s. The median hides a substantial slow run. No general loss advantage is established. CUBIC is in the simulation and macOS comparisons only.

### macOS IPv4 loopback

Seven shuffled blocks after one warm-up block, seed 569, current-thread Tokio on both peers, fast Apple path, default ACK policy, 105 completed trials. The mixed case schedules a round trip every 2 ms and records skipped intervals. p50 and p99 are medians of per-transfer percentiles. The loss relay discards every hundredth datagram in the server-to-client direction. CPU covers both peers and excludes the relay. The earlier pre-fix screen at `775fa437` gave mixed p99 of 5.144 ms for legacy and 1.636 ms for the new v1. The following numbers supersede that screen.

#### bulk, 1452 B, 64 MiB

| Controller | MiB/s | ms/MiB | user | system | server lost | client RSS | server RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| cubic | 317.612 | 6.221 | 1.173 | 5.047 | 0.000 | 10.250 | 9.875 |
| legacy | 316.334 | 6.233 | 1.173 | 5.061 | 0.000 | 10.562 | 9.891 |
| v1 | 321.534 | 6.297 | 1.194 | 5.114 | 0.000 | 9.781 | 9.703 |
| v2 | 316.627 | 6.365 | 1.224 | 5.148 | 0.000 | 9.938 | 9.766 |
| v3 | 312.942 | 6.422 | 1.231 | 5.193 | 0.000 | 10.016 | 9.797 |

#### loss, 1452 B, 8 MiB

| Controller | MiB/s | ms/MiB | user | system | server lost | client RSS | server RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| cubic | 118.898 | 14.234 | 3.292 | 10.941 | 59.000 | 8.891 | 9.688 |
| legacy | 123.601 | 14.407 | 3.283 | 11.113 | 59.000 | 9.469 | 9.703 |
| v1 | 125.939 | 14.679 | 3.419 | 11.269 | 59.000 | 8.953 | 9.672 |
| v2 | 99.127 | 14.200 | 3.554 | 10.645 | 59.000 | 8.859 | 9.688 |
| v3 | 115.728 | 13.991 | 3.346 | 10.610 | 59.000 | 8.953 | 9.703 |

#### mixed, 1452 B, 64 MiB

| Controller | MiB/s | ms/MiB | user | system | server lost | client RSS | server RSS | p50 ms | p99 ms | missed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| cubic | 312.523 | 6.317 | 1.208 | 5.110 | 0.000 | 10.547 | 9.938 | 2.632 | 3.837 | 45.000 |
| legacy | 316.117 | 6.284 | 1.204 | 5.079 | 0.000 | 10.359 | 9.938 | 2.322 | 3.749 | 39.000 |
| v1 | 304.762 | 6.562 | 1.258 | 5.305 | 0.000 | 9.859 | 9.750 | 0.932 | 1.349 | 0.000 |
| v2 | 317.085 | 6.365 | 1.222 | 5.137 | 0.000 | 9.875 | 9.766 | 1.067 | 1.866 | 0.000 |
| v3 | 307.062 | 6.510 | 1.252 | 5.268 | 0.000 | 10.047 | 9.734 | 0.875 | 1.608 | 0.000 |

V1 cut mixed p99 by 64% relative to legacy BBR with 3.6% less mixed throughput and 4.4% higher mixed CPU. V2 kept mixed throughput but lost 19.8% of relay throughput. V3 also lost relay throughput. No default switch is justified by this matrix.

### Virtual link matrix

Four MiB per transfer. Each direction serializes at 100 Mb/s with 100 ms of FIFO backlog. Short uses 12 ms propagation RTT. Other paths use 80 ms. Loss independently drops 1% per direction after serialization. Step cuts the link to 10 Mb/s after 1 MiB of wire bytes per direction. The final two replays matched all displayed throughputs and drop counts. CUBIC step completion times differed by 28 µs. The matrix is a seeded experiment with a virtual clock, so throughput reflects the simulated path.

| Sender | Short MiB/s | Clean MiB/s | Loss MiB/s | Step MiB/s | Step queue drops |
| --- | ---: | ---: | ---: | ---: | ---: |
| CUBIC | 10.512 | 4.798 | 0.193 | 1.265 | 1550 |
| Legacy BBR | 10.514 | 4.879 | 4.418 | 1.269 | 3509 |
| Model v1 | 10.317 | 4.688 | 3.693 | 1.256 | 3516 |
| Model v2 | 10.250 | 4.685 | 3.689 | 1.257 | 817 |
| Model v3 | 10.216 | 4.640 | 3.682 | 1.253 | 869 |

The short CUBIC run overflowed the queue 518 times. Other short runs and all clean runs had zero drops. Each lossy run dropped 51 packets across the two directions and declared 36 server packets lost. The modern models gave up throughput on this short lossy transfer but substantially limited drops during the capacity step.

### Validation

* Locked workspace tests passed on macOS (481 passed, 6 ignored) and Linux (487 passed, 5 ignored). Strict workspace Clippy passed on both, including separate fuzz checks. The Windows GNU cross-check passed with fuzz excluded. The extended matrix also ran explicitly.
* After separating ECN-only feedback in the property generator and matching the native-only proptest dependency, the macOS protocol suite passed again with 4,096 cases per property (413 tests passed, one extended matrix ignored), as did strict protocol Clippy and formatting. No Windows or Wasm runtime tests were performed.
* LLVM line coverage with the regular protocol library tests, excluding test modules and test-only seeding, was 436/444 (98.20%) for legacy BBR's main module, 57/62 for its sampler, 60/60 for the shared max filter, 428/439 (97.49%) for the three models together, 62/63 for the new delivery sampler and 175/190 (92.11%) for CUBIC. The earlier local source audit measured 64/402 for upstream BBR at `b209d0c6` and 424/444 for the fork at `24bcb67c`. Shared line coverage does not show which version exercised a line.
* The controller suite still needs competing flows, migration with pending delivery records, wider bandwidth and RTT sweeps, loss-seed distributions and physical WAN testing. No comparison here establishes full BBR draft conformance or a CPU advantage over TCP.

## December 13 sent history and ACK cost

The reference is `2d913afc`. Fork PRs 1–6 were reviewed against this revision. Their Linux GSO cap, ceiling-first option, Windows UDP changes, startup byte comparison, minimum RTT clock and target-window arithmetic were already included. No duplicate cherry-picks were necessary.

### Profile and locality

LinuxKit arm64, two v1 processes, 1,452 B, 1,536 MiB, four-vCPU container. Software CPU-clock sampling at 997 Hz with DWARF stacks put 5.62% of server samples in sent-packet insertion, 1.53% in a B-tree node operation, 1.24% in PacketSpace::take and 0.86% in B-tree removal. The AES-GCM encryption kernel accounted for 21.45%. The client sampled at 20.75% in the decryption kernel. Separate macOS wall-clock samples put 1,057 sender stacks in sendmsg_x. Waiting in kevent contributes wall time and cannot be interpreted as process CPU. Hardware events including cache misses and cycles were unavailable in the Linux VM.

The old index searches a B-tree for almost every send and ACK. At `53fdfd15`, the dense suffix uses a deque indexed by the distance from its first packet. Only the sparse prefix uses the tree. Up to 32 absent slots may be walked across the entire suffix. A gap that cannot fit this bound moves existing entries to the tree without allocating for the gap. A packet can move into the tree at most once. A Bloom filter would add work on the common successful lookup. The direct index answers membership exactly.

One separate 256 MiB allocation trace per binary counted 32,287 to 1,984 sender malloc/calloc/realloc calls, 42,699,296 to 3,837,995 cumulative requested bytes. These include startup, vary with losses and do not measure live memory. The traced transfers declared 404 and 1,887 sender losses. Timing from these traces is excluded.

Cachegrind 3.19, simulated 32 KiB 8-way L1 and 4 MiB 16-way last-level cache, 64-byte lines, Linux arm64 release. Each process includes harness startup, 65,536 insertions, range walks in groups of 16 and 65,536 ordered removals. Left is the B-tree at `1a601a4d`, right is the dense suffix at `53fdfd15`. Each packet record is 104 bytes on this target. Reproduce by building the protocol library tests in release mode, then running the test executable under Cachegrind with `FLIGHT=256`, `512` and `1024` and arguments `flight_workload --ignored --nocapture`.

| Flight | Instructions | Data references | L1 data misses | Last-level data misses |
|---:|---:|---:|---:|---:|
| 256 | 60,433,262 → 18,862,744 | 34,314,289 → 13,131,785 | 339,585 → 23,962 | 12,963 → 12,543 |
| 512 | 63,475,833 → 18,863,670 | 34,789,895 → 13,131,096 | 363,257 → 222,260 | 13,801 → 12,928 |
| 1,024 | 67,264,894 → 19,628,270 | 35,449,912 → 13,761,582 | 372,861 → 339,616 | 15,507 → 17,246 |

At 1,024 packets, simulated last-level misses rose 11.2%. The deque releases excess capacity when utilization drops below one eighth above a 512-slot capacity, so this workload can repeat shrink and regrowth. Simulated misses are specific to the trace and cache configuration.

### Correctness

* `ba0825d0` failed when one of two adjacent packets lost its ECN mark. `067bf8de` counts newly acknowledged packets for ECN validation. One range used to count as one packet.
* A stateful oracle compared lookup, removal, ordered traversal and bytes-in-flight presence to an independent ordered map over 4,096 generated histories with skips, large gaps and out-of-order removals. A persistent old packet cannot force allocating the entire packet-number span.
* `a838806e` intersects descending ACK blocks in append order, then emits ascending packet callbacks. The old vector inserted each disjoint block at the front, moving 496, 2,016 and 8,128 existing runs for 32, 64 and 128 separated blocks respectively. These are analytical counts. The new collector shifts zero preceding runs on insertion, apart from vector growth. All 4,096 six-position retained/acknowledged combinations were checked along with a large sparse gap.
* `4ecc0d5b` reproduced a delivery sampler retaining capacity for 65,536 records after a flight drained to 64. `f5533592` reduces the capacity to 128 in that case and checks a reordered delivery still works. The 20-case virtual link matrix matched the pre-change CSV including delivery time, throughput and packet loss.

### Paired transfer results

`base` is the saved release binary from `2d913afc`, `ring` is `53fdfd15` including the ECN fix, and `final` is `f5533592` including descending ACK collection and memory release. Equal starting windows of 14,520 bytes, fixed 1,452-byte QUIC payload limit, current-thread Tokio, separate IPv4 processes and default ACK policy. All timings used full CPU reservations. Seven measured blocks per loopback case after one discarded warm-up, random order seed 569. Medians and inclusive interquartile range. Combined user and system CPU in ms/MiB exclude the relay. Paired CPU is the median percentage change within blocks against base, with strict wins counted per block. Lost is sender-declared packets. Peak RSS is MiB per client and server. Mixed probes every 2 ms, p50 and p99 in milliseconds, missed counts skipped intervals.

Linux used a four-vCPU arm64 container with 1 MiB requested socket buffers and 256 MiB bulk/mixed or 32 MiB relay transfers. macOS used the fast Apple feature, stock buffers and 96 MiB bulk/mixed or 12 MiB relay transfers. The relay deliberately drops every hundredth server datagram but can also overflow. For example, baseline Linux v1 had 1,878–6,604 sender-declared losses over 32 MiB. This is a load test of the relay path. Use netem to assess controlled loss.

To replay the loopback matrix, save each release binary outside the Cargo output directory before rebuilding. Run the following in the target environment with the binaries named by arm. Use only base and final on macOS and remove the buffer flag there. For Linux netem in an isolated namespace, use the [controller suite](docs/congestion.md) with `wan 6 base-linux final-linux --controllers v1 --mib 64` and discard round 1.

```sh
set --
for arm in base ring final
do
    for cc in v1 v3 cubic
    do
        set -- "$@" --variant "$arm-$cc" "./$arm" 0 default \
            --controller "$arm-$cc" "$cc" --udp-buffer-mib "$arm-$cc" 1
    done
done
python3 bench/transport_matrix.py "$@" --mtu 1452 --rounds 7 --mib 256 --loss-mib 32 --timeout 12
```

#### LinuxKit loopback

| CC | Case | Revision | MiB/s | CPU [IQR] | User / sys | Paired CPU | Wins | Lost | RSS C / S | p50 / p99 | Missed |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| cubic | bulk | base | 1642.49 | 1.161 [1.137–1.166] | 0.919 / 0.224 | — | — | 0 | 12.11 / 12.11 | — | — |
| cubic | bulk | ring | 1656.62 | 1.137 [1.096–1.143] | 0.912 / 0.210 | -2.35% | 6/7 | 0 | 12.11 / 12.11 | — | — |
| cubic | bulk | final | 1723.94 | 1.103 [1.092–1.132] | 0.922 / 0.192 | -3.06% | 7/7 | 0 | 12.11 / 12.11 | — | — |
| cubic | loss | base | 296.53 | 3.173 [3.126–3.378] | 1.909 / 1.418 | — | — | 238 | 12.11 / 12.11 | — | — |
| cubic | loss | ring | 340.50 | 2.990 [2.901–3.161] | 1.614 / 1.460 | -3.19% | 5/7 | 238 | 12.11 / 12.11 | — | — |
| cubic | loss | final | 342.44 | 2.922 [2.772–3.122] | 1.748 / 1.325 | -10.54% | 6/7 | 238 | 12.11 / 12.11 | — | — |
| cubic | mixed | base | 1697.61 | 1.147 [1.118–1.167] | 0.954 / 0.187 | — | — | 0 | 12.11 / 12.11 | 1.139 / 2.876 | 3 |
| cubic | mixed | ring | 1717.54 | 1.095 [1.083–1.124] | 0.890 / 0.197 | -3.41% | 5/7 | 0 | 12.11 / 12.11 | 1.137 / 2.370 | 1 |
| cubic | mixed | final | 1699.99 | 1.125 [1.106–1.136] | 0.927 / 0.197 | -0.78% | 5/7 | 0 | 12.11 / 12.11 | 1.255 / 2.810 | 2 |
| v1 | bulk | base | 1253.28 | 1.170 [1.160–1.221] | 0.965 / 0.218 | — | — | 0 | 12.11 / 12.11 | — | — |
| v1 | bulk | ring | 1534.91 | 1.112 [1.104–1.145] | 0.906 / 0.213 | -4.56% | 7/7 | 0 | 12.11 / 12.11 | — | — |
| v1 | bulk | final | 1579.94 | 1.112 [1.110–1.120] | 0.908 / 0.218 | -5.00% | 6/7 | 0 | 12.11 / 12.11 | — | — |
| v1 | loss | base | 506.00 | 2.319 [2.283–2.363] | 1.512 / 0.832 | — | — | 5594 | 12.11 / 12.11 | — | — |
| v1 | loss | ring | 523.88 | 2.349 [2.325–2.507] | 1.558 / 0.883 | +2.13% | 3/7 | 4051 | 12.11 / 12.11 | — | — |
| v1 | loss | final | 585.45 | 2.384 [2.298–2.619] | 1.546 / 0.823 | +3.40% | 3/7 | 3383 | 12.11 / 12.11 | — | — |
| v1 | mixed | base | 1344.11 | 1.155 [1.144–1.188] | 0.931 / 0.216 | — | — | 0 | 12.11 / 12.11 | 0.738 / 1.970 | 1 |
| v1 | mixed | ring | 1297.39 | 1.143 [1.120–1.150] | 0.904 / 0.251 | -1.60% | 5/7 | 0 | 12.11 / 12.11 | 0.894 / 2.205 | 2 |
| v1 | mixed | final | 1695.53 | 1.115 [1.105–1.182] | 0.922 / 0.206 | -3.47% | 4/7 | 0 | 12.11 / 12.11 | 1.021 / 2.019 | 1 |
| v3 | bulk | base | 1410.54 | 1.196 [1.119–1.203] | 0.962 / 0.213 | — | — | 0 | 12.11 / 12.11 | — | — |
| v3 | bulk | ring | 1475.51 | 1.125 [1.081–1.170] | 0.909 / 0.208 | -0.46% | 5/7 | 0 | 12.11 / 12.11 | — | — |
| v3 | bulk | final | 1390.05 | 1.121 [1.089–1.139] | 0.885 / 0.224 | -1.98% | 5/7 | 0 | 12.11 / 12.11 | — | — |
| v3 | loss | base | 326.05 | 2.829 [2.731–3.133] | 1.743 / 1.158 | — | — | 308 | 12.11 / 12.11 | — | — |
| v3 | loss | ring | 336.83 | 2.894 [2.795–2.963] | 1.618 / 1.177 | -1.38% | 4/7 | 292 | 12.11 / 12.11 | — | — |
| v3 | loss | final | 277.73 | 3.165 [2.925–3.290] | 1.778 / 1.436 | +5.93% | 3/7 | 238 | 12.11 / 12.11 | — | — |
| v3 | mixed | base | 1320.94 | 1.163 [1.158–1.205] | 0.962 / 0.212 | — | — | 0 | 12.11 / 12.11 | 1.194 / 2.406 | 5 |
| v3 | mixed | ring | 1573.40 | 1.115 [1.105–1.132] | 0.916 / 0.210 | -4.60% | 6/7 | 0 | 12.11 / 12.11 | 0.908 / 1.929 | 0 |
| v3 | mixed | final | 1523.15 | 1.129 [1.104–1.151] | 0.909 / 0.204 | -1.79% | 6/7 | 0 | 12.11 / 12.11 | 0.697 / 1.741 | 0 |

#### macOS loopback

| CC | Case | Revision | MiB/s | CPU [IQR] | User / sys | Paired CPU | Wins | Lost | RSS C / S | p50 / p99 | Missed |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| cubic | bulk | base | 322.97 | 6.066 [6.026–6.617] | 1.131 / 4.935 | — | — | 0 | 10.20 / 9.91 | — | — |
| cubic | bulk | final | 333.77 | 5.950 [5.890–6.199] | 1.061 / 4.898 | -2.45% | 5/7 | 0 | 10.34 / 9.95 | — | — |
| cubic | loss | base | 122.60 | 13.602 [13.456–14.333] | 2.977 / 10.626 | — | — | 89 | 8.92 / 9.69 | — | — |
| cubic | loss | final | 120.42 | 13.532 [13.426–13.735] | 2.938 / 10.548 | -0.95% | 5/7 | 89 | 8.94 / 9.64 | — | — |
| cubic | mixed | base | 321.77 | 6.096 [5.990–6.968] | 1.128 / 4.968 | — | — | 0 | 10.59 / 9.98 | 2.374 / 4.262 | 61 |
| cubic | mixed | final | 307.44 | 6.332 [6.027–6.504] | 1.120 / 5.212 | -1.06% | 4/7 | 0 | 10.56 / 10.09 | 2.434 / 4.455 | 63 |
| v1 | bulk | base | 317.91 | 6.229 [6.155–6.518] | 1.168 / 5.060 | — | — | 0 | 9.97 / 9.84 | — | — |
| v1 | bulk | final | 317.15 | 6.192 [6.130–6.281] | 1.127 / 5.069 | -1.71% | 6/7 | 0 | 10.00 / 9.80 | — | — |
| v1 | loss | base | 130.97 | 13.808 [13.641–14.302] | 2.968 / 10.785 | — | — | 89 | 8.92 / 9.66 | — | — |
| v1 | loss | final | 131.92 | 13.557 [13.529–14.108] | 2.903 / 10.651 | +0.27% | 3/7 | 89 | 8.98 / 9.64 | — | — |
| v1 | mixed | base | 314.84 | 6.272 [6.072–6.805] | 1.178 / 5.095 | — | — | 0 | 10.06 / 9.84 | 1.046 / 2.472 | 8 |
| v1 | mixed | final | 321.07 | 6.172 [6.110–6.337] | 1.129 / 5.044 | -3.70% | 4/7 | 0 | 10.11 / 9.89 | 0.978 / 2.622 | 11 |
| v3 | bulk | base | 314.60 | 6.310 [6.254–6.410] | 1.191 / 5.142 | — | — | 0 | 9.94 / 9.86 | — | — |
| v3 | bulk | final | 323.60 | 6.142 [6.088–6.954] | 1.116 / 5.026 | -0.96% | 5/7 | 0 | 10.09 / 9.84 | — | — |
| v3 | loss | base | 100.59 | 13.800 [13.365–14.054] | 3.140 / 10.613 | — | — | 89 | 8.98 / 9.66 | — | — |
| v3 | loss | final | 106.40 | 13.601 [13.278–15.664] | 3.059 / 10.542 | -0.85% | 4/7 | 89 | 8.94 / 9.59 | — | — |
| v3 | mixed | base | 321.75 | 6.200 [6.153–6.924] | 1.161 / 5.048 | — | — | 0 | 9.81 / 9.86 | 1.071 / 2.233 | 9 |
| v3 | mixed | final | 316.72 | 6.261 [6.085–6.399] | 1.127 / 5.133 | -2.67% | 5/7 | 0 | 10.06 / 9.86 | 0.965 / 2.074 | 3 |

The Linux model v1 bulk CPU improvement was mostly userspace. Median user CPU fell from 0.965 to 0.908 ms/MiB while system CPU stayed at 0.218. Server UDP send calls barely changed (75.55 to 75.75 per MiB). V1 mixed p99 moved from 1.970 to 2.019 ms on Linux and 2.472 to 2.622 ms on macOS. Linux v3 relay throughput fell from 326.05 to 277.73 MiB/s. This regressed despite fewer declared losses. macOS v1 bulk remained kernel dominated, at 5.069 system ms/MiB of 6.192 combined.

To check short-transfer tail noise, repeat just mixed CUBIC and v1 with seed 2571 and seven new shuffled blocks of 1,024 MiB on Linux and 256 MiB on macOS. Linux v1 paired CPU dropped 8.8% and median p99 improved. The longer macOS v1 run still had slightly worse p99. Longer macOS CUBIC showed a 5.33% paired CPU increase despite lower p99. This does not establish a general latency improvement.

#### LinuxKit mixed follow-up

| CC | Case | Revision | MiB/s | CPU [IQR] | User / sys | Paired CPU | Wins | Lost | RSS C / S | p50 / p99 | Missed |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| cubic | mixed | base | 1626.25 | 1.184 [1.168–1.224] | 0.974 / 0.209 | — | — | 0 | 11.99 / 11.99 | 0.777 / 2.236 | 5 |
| cubic | mixed | final | 1646.94 | 1.173 [1.147–1.192] | 0.963 / 0.202 | -0.92% | 4/7 | 0 | 11.99 / 11.99 | 1.078 / 2.016 | 4 |
| v1 | mixed | base | 1152.94 | 1.243 [1.177–1.523] | 1.024 / 0.229 | — | — | 0 | 11.99 / 11.99 | 0.962 / 2.821 | 36 |
| v1 | mixed | final | 1236.05 | 1.150 [1.113–1.186] | 0.936 / 0.208 | -8.80% | 5/7 | 0 | 11.99 / 11.99 | 1.078 / 2.139 | 6 |

#### macOS mixed follow-up

| CC | Case | Revision | MiB/s | CPU [IQR] | User / sys | Paired CPU | Wins | Lost | RSS C / S | p50 / p99 | Missed |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| cubic | mixed | base | 281.01 | 6.773 [6.665–7.686] | 1.205 / 5.570 | — | — | 0 | 11.22 / 9.98 | 2.885 / 6.228 | 225 |
| cubic | mixed | final | 259.48 | 7.257 [6.569–7.557] | 1.213 / 6.045 | +5.33% | 2/7 | 0 | 11.03 / 10.25 | 3.240 / 5.808 | 260 |
| v1 | mixed | base | 282.38 | 6.759 [6.616–7.110] | 1.235 / 5.523 | — | — | 0 | 10.70 / 10.00 | 1.243 / 2.973 | 64 |
| v1 | mixed | final | 288.81 | 6.672 [6.655–6.800] | 1.188 / 5.486 | -4.18% | 4/7 | 0 | 10.78 / 9.97 | 1.275 / 3.049 | 66 |

The following comparison uses 64 MiB over 80 ms emulated RTT (40 ms each direction, either clean or 1% unseeded random loss), four-vCPU container, IPv4 private loopback, 4 MiB requested buffers, 8 MiB stream window and segmentation off. Five measured blocks after one warm-up, zero UDP receive overruns. V1 clean sender I/O increased to about 740 calls/MiB compared with about 76 on GSO loopback. Sender packet loss counts differed between arms, and CPU rose in all five unseeded loss pairs.

#### Linux netem

| CC | Case | Revision | MiB/s | CPU [IQR] | User / sys | Paired CPU | Wins | Lost | RSS C / S | p50 / p99 | Missed |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| v1 | clean | base | 42.88 | 5.359 [5.146–5.399] | 2.797 / 2.526 | — | — | 0 | 12.46 / 12.46 | — | — |
| v1 | clean | final | 42.00 | 5.209 [4.924–5.433] | 2.665 / 2.350 | -0.02% | 3/5 | 3 | 12.46 / 12.46 | — | — |
| v1 | loss | base | 26.22 | 6.676 [6.569–6.701] | 3.415 / 3.206 | — | — | 478 | 22.19 / 12.46 | — | — |
| v1 | loss | final | 25.07 | 7.228 [7.122–7.314] | 3.652 / 3.470 | +9.59% | 0/5 | 533 | 25.71 / 12.46 | — | — |

A follow-up added `wan-loss` and `--loss-seed`. The same configuration ran with iproute2 6.15.0, a shared kernel random sequence within each block, three shuffled arms and 64 MiB per transfer. Discard seed 569 and compare seeds 570–576. The runner verifies each seed with the kernel. Across forward and reverse traffic the queue dropped 483–547 packets in the measured runs, with no UDP receive overruns. A common random sequence still does not identify identical lost packets because the ACK and data packet order can vary.

#### Linux netem with paired loss seeds

| CC | Case | Revision | MiB/s | CPU [IQR] | User / sys | Paired CPU | Wins | Lost | RSS C / S | p50 / p99 | Missed |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| v1 | loss | base | 25.88 | 7.355 [7.154–7.571] | 4.021 / 3.463 | — | — | 483 | 20.36 / 12.60 | — | — |
| v1 | loss | ring | 25.86 | 7.166 [7.024–7.462] | 3.704 / 3.620 | -4.24% | 4/7 | 494 | 21.93 / 12.60 | — | — |
| v1 | loss | final | 25.50 | 7.294 [7.257–7.315] | 3.714 / 3.527 | -1.18% | 4/7 | 483 | 22.42 / 12.60 | — | — |

Final v1 won four of seven paired CPU comparisons under seeded loss. Median throughput slipped 1.5%, and median client peak RSS rose 2.06 MiB. The seeded follow-up did not reproduce the 9.59% unseeded CPU regression. Neither run demonstrates a reliable lossy WAN gain. The strongest evidence is reduced sender work and Linux loopback bulk CPU. macOS is still dominated by kernel I/O. No physical WAN or Windows runtime comparison was run for these changes.

#### Observed combined CPU ranges for model v1

All entries are min–max ms/MiB across measured rounds. The tables above give medians, interquartile ranges and paired wins.

| Path | Scenario | Base | Final |
|---|---|---:|---:|
| LinuxKit | bulk | 1.114–1.410 | 1.069–1.185 |
| LinuxKit | loss | 2.248–2.490 | 2.037–2.696 |
| LinuxKit | mixed | 1.097–1.237 | 1.094–1.371 |
| macOS | bulk | 6.034–9.606 | 6.046–6.567 |
| macOS | loss | 13.097–18.839 | 13.265–16.068 |
| macOS | mixed | 5.983–8.471 | 5.982–6.882 |
| LinuxKit long | mixed | 1.126–1.648 | 1.085–1.400 |
| macOS long | mixed | 6.574–7.515 | 6.476–6.869 |
| netem | clean | 4.662–5.434 | 4.759–5.464 |
| netem | loss | 6.054–7.194 | 6.978–7.317 |
| netem seeded | loss | 6.891–7.865 | 6.915–7.464 |

#### Verification

Locked workspace tests passed on macOS (486 passed, 7 ignored) and Linux (492 passed, 6 ignored). The extended virtual path matrix and cache workload ran separately. Strict workspace Clippy passed on macOS and Linux with separate fuzz checks. Windows GNU cross-Clippy passed excluding fuzz. No new unsafe blocks. The branch retains the default controller selection.

## December 13 follow-up on ACK locality and stale observations

### Cache experiment

Each Linux arm64 release test inserts 65,536 packets and processes ACKs in groups of 16. The test now calls the production ACK intersection and removes the resulting packet numbers. This changes the trace from the earlier range-only profile. Compare columns within this experiment. The three columns in each cell are the original ACK walk, the bounds shortcut, then the shortcut with 96-byte records.

| Flight | Instructions | Data references | L1 data misses | Last-level data misses |
|---:|---:|---:|---:|---:|
| 256 | 20,807,005 → 17,350,102 → 17,613,862 | 13,513,858 → 12,543,546 → 12,216,484 | 24,034 → 24,066 → 16,339 | 12,585 → 12,619 → 12,594 |
| 512 | 20,807,403 → 17,350,389 → 17,613,877 | 13,513,466 → 12,542,907 → 12,215,708 | 222,186 → 230,759 → 214,272 | 12,969 → 13,034 → 12,977 |
| 1,024 | 21,569,929 → 17,962,015 → 18,182,379 | 14,144,661 → 13,123,633 → 12,753,248 | 339,842 → 347,007 → 314,581 | 17,287 → 17,446 → 17,055 |

* The baseline uses production code from `07aa3853` plus the new test trace in `1ac82068`. The subsequent builds include the BBR fixes below, which the fixed-work test does not invoke. Counts include test harness startup.
* `5e7a5a3e` clips the ACK interval against the contiguous suffix. It falls back to exact iteration if any holes exist or the range could touch a sparse prefix. The exhaustive six-slot oracle covers all 8,192 presence/ACK mask and storage combinations. No probabilistic membership test is needed.
* `c87005b0` stores the exclusive end of the highest ACK range as an optional nonzero integer. This preserves packet zero, fits the full 62-bit packet number space and reduces each sent record from 104 to 96 bytes. Tests include arrivals above the acknowledged range.
* The shortcut alone lowered instructions but increased simulated L1 misses at 512 and 1,024 packets. Packing adds some instructions back. Together the changes lowered data references by 9.6–9.8% and simulated L1 misses by 32.0%, 3.6% and 7.4% respectively. Last-level misses increased by nine and eight in the two smaller traces and fell by 232 in the largest. These simulated counts cannot establish a hardware cache miss rate or a transfer time improvement.

Reproduce in the Linux guest with Cachegrind 3.19. Set `test_bin` to the executable printed by Cargo.

```sh
cargo test --release --locked -p quinn-proto --lib --no-run
for n in 256 512 1024; do
  FLIGHT=$n RUST_TEST_THREADS=1 valgrind --tool=cachegrind \
    --I1=32768,8,64 --D1=32768,8,64 --LL=4194304,16,64 \
    "$test_bin" flight_workload --ignored --nocapture
done
```

### Regressions reproduced before fixes

* `ec4e70d5` failed after loss of an app-limited tail with zero prior bytes in flight. The next busy flight inherited the old delivery watermark. `a4e7b970` clears it at zero inflight and still marks a new app-limited send. Tests also cover 1,200 B and 1 MiB prior flights.
* `bf4d357e` let a reordered ACK from before ProbeRTT inflate a 30 ms minimum to 140 ms. `d99e8531` records the last delivery ID when the pipe reaches the probe window. Only an RTT from a later send can rebase the estimate. The timer and a fresh sample are both required for exit. All three model versions also accept a genuine change to 110 ms.
* `9ccd968f` exposed two Apple failures. An empty datagram panicked and a queued batch sent through the fallback merged 5, 5 and 3 bytes into one 13-byte datagram. `60025625` preserves boundaries and ECN over IPv4 and IPv6, rejects zero segment sizes and oversized batches, and encodes the shared control data once per fast send. This reduces control storage from 32 × 128 B to 128 B per batch. It leaves receive buffer initialization intact.
* [XNU sendmsg_x](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/uipc_syscalls.c#L1896-L1965) can report a successful prefix. A deterministic short-send test exercises suffix retries and backpressure. A blocked first send returns WouldBlock. After partial progress, a blocked suffix returns WriteZero so the caller will not replay the prefix. Quinn logs the send error and relies on normal loss recovery for any unsent packets. No rate of partial sends was measured.

Validation of `c87005b0` used four CPU slots, locked dependencies, four build jobs and four test threads. macOS workspace tests passed 490 with seven ignored. LinuxKit passed 496 with six ignored. The Apple fast feature passed 20 UDP tests with one ignored. The protocol library passed 422 with two ignored under `PROPTEST_CASES=4096`. Strict all-target Clippy passed on macOS and Linux including separate fuzz checks, for the Apple UDP feature, and for Windows GNU excluding fuzz. Formatting passed.

### Transfer checks and decision on sent history

**Reverted both cache experiments.** The new test trace and the BBR and Apple correctness fixes remain. `854658e2` removes the packed record and `8fd722d4` removes the bounds shortcut. Sent records are back to 104 bytes on Linux arm64. An instruction or simulated cache advantage by itself was insufficient to justify the transport changes.

* In the first 1,452 B LinuxKit run, packed bulk CPU rose 3.47% paired with just one CPU win in seven. Paired mixed p99 rose 46.78%. Each baseline mixed transfer returned only 68–108 probes. In the 1 GiB follow-up, the corresponding deltas were −0.47% CPU and −1.42% p99. This did not reproduce a large ordinary-MTU latency regression.
* Jumbo mixed p99 with packing rose 26.46% paired in the short Linux run, 6.32% in the longer one and 26.89% on macOS. The bounds shortcut without packing also increased paired jumbo p99 on Linux by 19.52% and 11.10%. The longer Linux run found just four CPU wins in seven for packed 1,452 B bulk and three in seven at 1,280 B. The shared-socket macOS packed change was also inconclusive at 1,452 B, with paired bulk CPU up 0.58%.
* The first macOS matrix was invalid. The script built to a custom Cargo target directory and copied a stale binary from the default path. The purported packed arm and the connected diagnostic had the same SHA-256. All 189 rows were excluded. A fresh comparison used four verified distinct executables. The final socket comparison uses a single executable with runtime flags.

All loopback comparisons used an exclusive CPU reservation, current-thread Tokio, separate IPv4 server/client processes, ring AES-128-GCM, model v1, default ACK policy, one discarded warm-up block and seven shuffled measured blocks. The fixed QUIC payload limit is in bytes. The initial window follows the benchmark's MTU-dependent rule. Bulk and mixed are downloads with a 2 ms interactive probe period in mixed. Loss uses a separate relay which drops every hundredth downstream datagram and can itself overflow. The relay's CPU is excluded. Use the seeded netem run to assess controlled loss.

Each cell is the median of seven values. CPU and client/server user/system splits are ms/MiB. Totals and splits have independent medians. Speed is MiB/s, RSS is peak MiB per client/server, lost counts server-declared packets and latency is milliseconds. Paired percentages are the median of within-block ratios against the first arm for each case. CPU wins count strict reductions. Paired percentages can differ in sign from a ratio of column medians.

* `prewalk` (Linux) and `base` (macOS) use production code from `07aa3853`. The Linux baseline also contains test-only changes. `correct` uses `1ac82068`, including BBR fixes `a4e7b970` and `d99e8531` and Apple UDP fix `60025625`. `denseonly` adds `5e7a5a3e`. `packed` adds `c87005b0`. Comparisons against the original build include the correctness fixes. The isolated change from denseonly to packed is the record layout.
* The macOS diagnostic `peer` used the original code and a cloned socket handle on each side. Each process connected the socket to the sole remote address immediately after the QUIC handshake. For 1,452 B bulk this changed combined CPU from 5.997 to 3.153, primarily in system CPU. The dedicated benchmark below tests connection before registration, with destination checks.
* To repeat the revision comparisons, save each locked release binary under its arm name. Pass `--variant NAME ./NAME 0 default --controller NAME v1` for each arm to `python3 -B bench/transport_matrix.py` with `--rounds 7 --mtu 1280 1452 8192`. LinuxKit used four guest CPUs with `--udp-buffer-mib NAME 1` on each arm. macOS used `--features fast-apple-datapath` and default buffers. The exact additional runner flags are below.

<details>
<summary>LinuxKit screening</summary>

`--mib 256 --loss-mib 32 --seed 1269`

| MTU | Case | Arm | MiB/s | CPU | Client U/S | Server U/S | Paired speed / CPU | CPU wins | Lost | RSS C/S | p50 / p99 | Paired p99 | Probes / missed |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1280 | bulk | prewalk | 1442.49 | 1.199 | 0.526 / 0.084 | 0.467 / 0.140 | — | — | 0 | 12.13 / 12.13 | — | — | — |
| 1280 | bulk | denseonly | 1491.09 | 1.178 | 0.517 / 0.082 | 0.444 / 0.131 | +11.41% / -2.15% | 6/7 | 0 | 12.13 / 12.13 | — | — | — |
| 1280 | bulk | packed | 1532.17 | 1.220 | 0.529 / 0.094 | 0.461 / 0.135 | +6.43% / -1.19% | 4/7 | 0 | 12.13 / 12.13 | — | — | — |
| 1280 | loss | prewalk | 471.91 | 2.595 | 0.770 / 0.464 | 0.775 / 0.484 | — | — | 5203 | 12.13 / 12.13 | — | — | — |
| 1280 | loss | denseonly | 509.79 | 2.633 | 0.794 / 0.521 | 0.861 / 0.409 | +4.82% / -1.99% | 4/7 | 4201 | 12.13 / 12.13 | — | — | — |
| 1280 | loss | packed | 493.84 | 2.563 | 0.846 / 0.500 | 0.831 / 0.462 | +5.21% / -7.13% | 4/7 | 5001 | 12.13 / 12.13 | — | — | — |
| 1280 | mixed | prewalk | 1445.72 | 1.182 | 0.503 / 0.108 | 0.453 / 0.147 | — | — | 0 | 12.13 / 12.13 | 0.782 / 2.267 | — | 85 / 1 |
| 1280 | mixed | denseonly | 1326.66 | 1.224 | 0.534 / 0.104 | 0.477 / 0.133 | -8.24% / +0.23% | 3/7 | 0 | 12.13 / 12.13 | 0.738 / 1.928 | -14.96% | 96 / 0 |
| 1280 | mixed | packed | 1295.56 | 1.207 | 0.507 / 0.099 | 0.485 / 0.116 | -12.78% / +2.13% | 2/7 | 0 | 12.13 / 12.13 | 0.943 / 2.777 | +38.81% | 88 / 4 |
| 1452 | bulk | prewalk | 1558.37 | 1.107 | 0.475 / 0.090 | 0.426 / 0.123 | — | — | 0 | 12.13 / 12.13 | — | — | — |
| 1452 | bulk | denseonly | 1424.77 | 1.118 | 0.483 / 0.093 | 0.428 / 0.115 | -2.37% / -1.26% | 4/7 | 0 | 12.13 / 12.13 | — | — | — |
| 1452 | bulk | packed | 1276.37 | 1.144 | 0.483 / 0.090 | 0.440 / 0.122 | -0.75% / +3.47% | 1/7 | 0 | 12.13 / 12.13 | — | — | — |
| 1452 | loss | prewalk | 543.41 | 2.365 | 0.786 / 0.453 | 0.769 / 0.399 | — | — | 4125 | 12.13 / 12.13 | — | — | — |
| 1452 | loss | denseonly | 513.87 | 2.432 | 0.798 / 0.557 | 0.664 / 0.520 | -3.21% / +2.80% | 3/7 | 4381 | 12.13 / 12.13 | — | — | — |
| 1452 | loss | packed | 574.66 | 2.506 | 0.733 / 0.574 | 0.749 / 0.393 | +7.03% / +4.62% | 2/7 | 3379 | 12.13 / 12.13 | — | — | — |
| 1452 | mixed | prewalk | 1683.85 | 1.104 | 0.500 / 0.079 | 0.440 / 0.108 | — | — | 0 | 12.13 / 12.13 | 0.801 / 1.570 | — | 75 / 0 |
| 1452 | mixed | denseonly | 1443.17 | 1.112 | 0.478 / 0.095 | 0.412 / 0.136 | -5.14% / -0.05% | 4/7 | 0 | 12.13 / 12.13 | 1.041 / 2.102 | +36.42% | 85 / 1 |
| 1452 | mixed | packed | 1597.57 | 1.161 | 0.497 / 0.100 | 0.431 / 0.129 | -4.81% / +0.53% | 2/7 | 0 | 12.13 / 12.13 | 0.919 / 1.870 | +46.78% | 79 / 0 |
| 8192 | bulk | prewalk | 1913.93 | 0.564 | 0.230 / 0.077 | 0.212 / 0.044 | — | — | 0 | 20.98 / 12.13 | — | — | — |
| 8192 | bulk | denseonly | 1897.14 | 0.570 | 0.219 / 0.094 | 0.207 / 0.063 | -7.81% / +1.79% | 2/7 | 0 | 20.84 / 12.13 | — | — | — |
| 8192 | bulk | packed | 1827.63 | 0.591 | 0.222 / 0.101 | 0.206 / 0.064 | -2.35% / +1.27% | 2/7 | 0 | 20.88 / 12.13 | — | — | — |
| 8192 | loss | prewalk | 1290.55 | 1.215 | 0.403 / 0.227 | 0.419 / 0.174 | — | — | 894 | 19.10 / 12.13 | — | — | — |
| 8192 | loss | denseonly | 1211.79 | 1.261 | 0.318 / 0.305 | 0.371 / 0.177 | -1.16% / -0.41% | 4/7 | 779 | 20.74 / 12.13 | — | — | — |
| 8192 | loss | packed | 1139.86 | 1.255 | 0.317 / 0.356 | 0.378 / 0.245 | -10.28% / +5.24% | 3/7 | 802 | 20.70 / 12.13 | — | — | — |
| 8192 | mixed | prewalk | 1873.58 | 0.589 | 0.222 / 0.085 | 0.215 / 0.051 | — | — | 0 | 20.99 / 12.13 | 1.088 / 2.184 | — | 65 / 1 |
| 8192 | mixed | denseonly | 1919.19 | 0.572 | 0.222 / 0.081 | 0.218 / 0.063 | +2.43% / -1.14% | 5/7 | 0 | 20.75 / 12.13 | 1.346 / 2.138 | +19.52% | 64 / 2 |
| 8192 | mixed | packed | 1822.14 | 0.594 | 0.233 / 0.089 | 0.211 / 0.066 | -0.84% / +0.81% | 3/7 | 0 | 21.07 / 12.13 | 1.337 / 2.089 | +26.46% | 68 / 1 |

</details>

<details>
<summary>LinuxKit longer transfers</summary>

`--mib 1024 --scenario mixed bulk --seed 2269`

| MTU | Case | Arm | MiB/s | CPU | Client U/S | Server U/S | Paired speed / CPU | CPU wins | Lost | RSS C/S | p50 / p99 | Paired p99 | Probes / missed |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1280 | bulk | prewalk | 1394.80 | 1.168 | 0.514 / 0.076 | 0.467 / 0.122 | — | — | 0 | 12.13 / 12.13 | — | — | — |
| 1280 | bulk | correct | 1257.82 | 1.183 | 0.496 / 0.097 | 0.447 / 0.144 | +9.93% / -0.49% | 4/7 | 0 | 12.00 / 12.00 | — | — | — |
| 1280 | bulk | denseonly | 1431.34 | 1.146 | 0.507 / 0.079 | 0.441 / 0.117 | +3.26% / -1.84% | 4/7 | 0 | 12.13 / 12.13 | — | — | — |
| 1280 | bulk | packed | 1423.50 | 1.155 | 0.503 / 0.077 | 0.463 / 0.117 | -1.34% / +1.07% | 3/7 | 0 | 12.13 / 12.13 | — | — | — |
| 1280 | mixed | prewalk | 1303.62 | 1.178 | 0.525 / 0.079 | 0.462 / 0.122 | — | — | 0 | 12.00 / 12.00 | 0.978 / 2.241 | — | 381 / 10 |
| 1280 | mixed | correct | 1581.24 | 1.138 | 0.501 / 0.079 | 0.451 / 0.124 | +23.60% / -1.99% | 4/7 | 0 | 12.13 / 12.13 | 0.692 / 2.026 | -14.20% | 318 / 5 |
| 1280 | mixed | denseonly | 1490.06 | 1.147 | 0.505 / 0.074 | 0.452 / 0.116 | +13.23% / -1.72% | 5/7 | 0 | 12.00 / 12.00 | 0.720 / 1.888 | -24.84% | 338 / 2 |
| 1280 | mixed | packed | 1355.97 | 1.192 | 0.522 / 0.082 | 0.471 / 0.125 | -0.79% / +1.22% | 2/7 | 0 | 12.13 / 12.13 | 1.084 / 2.238 | -8.37% | 362 / 8 |
| 1452 | bulk | prewalk | 1526.94 | 1.073 | 0.476 / 0.078 | 0.415 / 0.113 | — | — | 0 | 12.00 / 12.00 | — | — | — |
| 1452 | bulk | correct | 1495.66 | 1.071 | 0.468 / 0.078 | 0.437 / 0.099 | -5.25% / +0.88% | 3/7 | 0 | 12.13 / 12.13 | — | — | — |
| 1452 | bulk | denseonly | 1451.03 | 1.084 | 0.465 / 0.084 | 0.426 / 0.115 | -8.18% / +2.30% | 2/7 | 0 | 12.00 / 12.00 | — | — | — |
| 1452 | bulk | packed | 1479.80 | 1.077 | 0.477 / 0.081 | 0.418 / 0.106 | -1.16% / -0.47% | 4/7 | 0 | 12.13 / 12.13 | — | — | — |
| 1452 | mixed | prewalk | 1253.55 | 1.141 | 0.507 / 0.083 | 0.432 / 0.119 | — | — | 0 | 12.00 / 12.00 | 0.922 / 2.354 | — | 383 / 13 |
| 1452 | mixed | correct | 1246.80 | 1.134 | 0.505 / 0.088 | 0.439 / 0.109 | -7.12% / +2.84% | 3/7 | 0 | 12.13 / 12.13 | 0.849 / 2.167 | +0.20% | 406 / 5 |
| 1452 | mixed | denseonly | 1464.35 | 1.078 | 0.477 / 0.080 | 0.422 / 0.111 | -1.26% / -0.33% | 4/7 | 0 | 12.13 / 12.00 | 1.048 / 2.252 | +6.40% | 343 / 6 |
| 1452 | mixed | packed | 1347.68 | 1.097 | 0.490 / 0.083 | 0.429 / 0.111 | +10.65% / -1.74% | 4/7 | 0 | 12.00 / 12.00 | 1.040 / 2.320 | -1.42% | 353 / 8 |
| 8192 | bulk | prewalk | 1851.27 | 0.565 | 0.221 / 0.077 | 0.204 / 0.051 | — | — | 0 | 21.05 / 12.13 | — | — | — |
| 8192 | bulk | correct | 1961.93 | 0.529 | 0.218 / 0.065 | 0.206 / 0.046 | +4.02% / -0.25% | 4/7 | 0 | 21.20 / 12.13 | — | — | — |
| 8192 | bulk | denseonly | 1926.27 | 0.538 | 0.216 / 0.066 | 0.205 / 0.049 | +1.62% / -1.21% | 4/7 | 0 | 20.91 / 13.43 | — | — | — |
| 8192 | bulk | packed | 1878.57 | 0.556 | 0.223 / 0.064 | 0.207 / 0.046 | +3.77% / -0.69% | 4/7 | 0 | 20.92 / 12.13 | — | — | — |
| 8192 | mixed | prewalk | 1913.95 | 0.547 | 0.216 / 0.075 | 0.209 / 0.056 | — | — | 0 | 21.68 / 13.45 | 0.863 / 1.843 | — | 267 / 2 |
| 8192 | mixed | correct | 1978.40 | 0.532 | 0.212 / 0.069 | 0.203 / 0.049 | +4.31% / -4.70% | 6/7 | 0 | 21.24 / 12.13 | 1.049 / 1.689 | -3.89% | 257 / 1 |
| 8192 | mixed | denseonly | 2048.31 | 0.528 | 0.220 / 0.059 | 0.210 / 0.049 | +8.50% / -6.08% | 6/7 | 0 | 21.70 / 12.13 | 1.317 / 2.024 | +11.10% | 245 / 3 |
| 8192 | mixed | packed | 1924.76 | 0.542 | 0.218 / 0.075 | 0.208 / 0.046 | +3.28% / -1.48% | 4/7 | 0 | 21.22 / 12.13 | 1.341 / 1.958 | +6.32% | 262 / 2 |

</details>

<details>
<summary>macOS verified executables</summary>

`--mib 192 --loss-mib 24 --seed 2269`

| MTU | Case | Arm | MiB/s | CPU | Client U/S | Server U/S | Paired speed / CPU | CPU wins | Lost | RSS C/S | p50 / p99 | Paired p99 | Probes / missed |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1280 | bulk | base | 285.20 | 6.858 | 0.686 / 2.683 | 0.480 / 3.008 | — | — | 0 | 10.31 / 9.89 | — | — | — |
| 1280 | bulk | correct | 274.58 | 7.084 | 0.710 / 2.763 | 0.493 / 3.117 | -4.37% / +3.42% | 1/7 | 0 | 10.34 / 9.91 | — | — | — |
| 1280 | bulk | packed | 287.52 | 6.826 | 0.687 / 2.663 | 0.467 / 3.009 | +1.72% / -1.33% | 4/7 | 0 | 10.30 / 9.89 | — | — | — |
| 1280 | bulk | peer | 554.71 | 3.341 | 0.700 / 0.853 | 0.454 / 1.339 | +89.97% / -49.84% | 7/7 | 0 | 10.00 / 10.08 | — | — | — |
| 1280 | loss | base | 110.26 | 15.297 | 1.583 / 6.700 | 1.329 / 5.584 | — | — | 203 | 8.97 / 9.62 | — | — | — |
| 1280 | loss | correct | 89.71 | 17.272 | 1.800 / 7.444 | 1.420 / 6.519 | -16.05% / +12.66% | 2/7 | 203 | 9.09 / 9.69 | — | — | — |
| 1280 | loss | packed | 106.90 | 15.316 | 1.583 / 6.737 | 1.310 / 5.793 | -1.78% / +1.96% | 3/7 | 203 | 9.03 / 9.64 | — | — | — |
| 1280 | loss | peer | 137.83 | 8.873 | 1.968 / 2.825 | 1.355 / 2.725 | +27.94% / -42.25% | 7/7 | 203 | 8.86 / 9.61 | — | — | — |
| 1280 | mixed | base | 288.49 | 6.788 | 0.689 / 2.646 | 0.483 / 2.970 | — | — | 0 | 10.25 / 9.97 | 1.366 / 2.940 | — | 286 / 57 |
| 1280 | mixed | correct | 282.42 | 6.844 | 0.705 / 2.634 | 0.493 / 3.011 | -3.04% / +2.01% | 2/7 | 0 | 10.36 / 10.02 | 1.023 / 2.445 | +8.23% | 317 / 22 |
| 1280 | mixed | packed | 272.39 | 7.137 | 0.707 / 2.769 | 0.490 / 3.155 | -7.49% / +4.95% | 2/7 | 0 | 10.52 / 10.00 | 1.141 / 2.675 | -11.48% | 326 / 30 |
| 1280 | mixed | peer | 551.51 | 3.388 | 0.711 / 0.873 | 0.459 / 1.362 | +95.87% / -51.19% | 7/7 | 0 | 10.45 / 9.94 | 1.072 / 1.931 | -34.34% | 173 / 1 |
| 1452 | bulk | base | 327.88 | 5.997 | 0.622 / 2.336 | 0.445 / 2.613 | — | — | 0 | 10.39 / 9.88 | — | — | — |
| 1452 | bulk | correct | 318.05 | 6.111 | 0.645 / 2.367 | 0.450 / 2.669 | -1.00% / +0.47% | 3/7 | 0 | 10.41 / 9.88 | — | — | — |
| 1452 | bulk | packed | 321.26 | 6.086 | 0.624 / 2.357 | 0.438 / 2.655 | -1.24% / +0.58% | 3/7 | 0 | 10.36 / 9.88 | — | — | — |
| 1452 | bulk | peer | 592.49 | 3.153 | 0.667 / 0.805 | 0.429 / 1.252 | +84.96% / -48.82% | 7/7 | 0 | 10.34 / 9.86 | — | — | — |
| 1452 | loss | base | 121.63 | 13.491 | 1.431 / 5.902 | 1.225 / 4.984 | — | — | 179 | 9.12 / 9.62 | — | — | — |
| 1452 | loss | correct | 133.44 | 12.995 | 1.354 / 5.681 | 1.192 / 4.723 | +10.86% / -4.90% | 6/7 | 179 | 9.08 / 9.69 | — | — | — |
| 1452 | loss | packed | 126.52 | 13.296 | 1.407 / 5.852 | 1.190 / 4.854 | +3.64% / -2.37% | 6/7 | 179 | 9.06 / 9.64 | — | — | — |
| 1452 | loss | peer | 162.76 | 7.686 | 1.759 / 2.393 | 1.205 / 2.269 | +27.27% / -41.72% | 7/7 | 179 | 9.00 / 9.61 | — | — | — |
| 1452 | mixed | base | 310.21 | 6.228 | 0.657 / 2.392 | 0.467 / 2.712 | — | — | 0 | 10.70 / 9.95 | 1.076 / 2.719 | — | 276 / 35 |
| 1452 | mixed | correct | 328.54 | 5.974 | 0.622 / 2.310 | 0.444 / 2.599 | +2.83% / -2.13% | 4/7 | 0 | 10.44 / 9.97 | 1.252 / 2.586 | +4.10% | 258 / 39 |
| 1452 | mixed | packed | 309.78 | 6.301 | 0.645 / 2.448 | 0.458 / 2.762 | -0.14% / +1.17% | 3/7 | 0 | 10.58 / 9.94 | 1.021 / 2.776 | -1.69% | 283 / 34 |
| 1452 | mixed | peer | 639.94 | 2.955 | 0.621 / 0.754 | 0.419 / 1.167 | +94.68% / -49.99% | 7/7 | 0 | 10.28 / 9.94 | 0.948 / 1.895 | -33.73% | 148 / 1 |
| 8192 | bulk | base | 1307.42 | 1.510 | 0.257 / 0.485 | 0.230 / 0.538 | — | — | 0 | 12.25 / 9.94 | — | — | — |
| 8192 | bulk | correct | 1390.12 | 1.425 | 0.248 / 0.454 | 0.221 / 0.502 | -0.07% / -0.59% | 5/7 | 0 | 11.50 / 9.97 | — | — | — |
| 8192 | bulk | packed | 1271.04 | 1.524 | 0.254 / 0.494 | 0.224 / 0.555 | +2.62% / -0.58% | 4/7 | 0 | 12.11 / 9.97 | — | — | — |
| 8192 | bulk | peer | 2262.49 | 0.891 | 0.254 / 0.173 | 0.225 / 0.243 | +68.00% / -39.72% | 7/7 | 0 | 11.52 / 9.84 | — | — | — |
| 8192 | loss | base | 681.42 | 3.064 | 0.476 / 1.144 | 0.465 / 0.984 | — | — | 31 | 10.64 / 9.75 | — | — | — |
| 8192 | loss | correct | 673.75 | 3.162 | 0.477 / 1.165 | 0.488 / 1.023 | +2.09% / +2.48% | 3/7 | 31 | 10.22 / 9.75 | — | — | — |
| 8192 | loss | packed | 629.54 | 3.330 | 0.511 / 1.218 | 0.489 / 1.083 | -2.76% / +4.56% | 2/7 | 31 | 10.75 / 9.78 | — | — | — |
| 8192 | loss | peer | 792.43 | 2.287 | 0.572 / 0.610 | 0.484 / 0.577 | +10.25% / -26.06% | 7/7 | 31 | 10.11 / 9.72 | — | — | — |
| 8192 | mixed | base | 1368.36 | 1.456 | 0.252 / 0.466 | 0.226 / 0.513 | — | — | 0 | 11.80 / 9.94 | 0.779 / 1.212 | — | 69 / 0 |
| 8192 | mixed | correct | 1402.12 | 1.445 | 0.252 / 0.463 | 0.224 / 0.506 | -2.42% / +3.13% | 3/7 | 0 | 12.16 / 9.98 | 0.891 / 1.657 | -2.63% | 68 / 0 |
| 8192 | mixed | packed | 1428.63 | 1.429 | 0.247 / 0.459 | 0.220 / 0.504 | +0.92% / -1.81% | 5/7 | 0 | 11.55 / 9.97 | 1.027 / 1.534 | +26.89% | 66 / 0 |
| 8192 | mixed | peer | 2256.85 | 0.897 | 0.254 / 0.180 | 0.223 / 0.245 | +58.29% / -36.98% | 7/7 | 0 | 11.30 / 9.86 | 0.889 / 1.156 | -9.67% | 42 / 0 |

</details>

#### LinuxKit controlled loss

The [seeded loss runner](docs/congestion.md#replaying-a-loss-distribution-across-revisions) ran 64 MiB per transfer on isolated loopback, MTU 1,500, 40 ms netem delay per direction and 1% random loss with offloads disabled. The four binaries used the same netem seed within each block. Of 32 trials, four with seed 569 were warm-ups. The 28 remaining trials with seeds 570–576 recorded 479–546 queue drops and zero receive overruns. The common seed controls the random sequence but does not select identical packets. No arm demonstrated a consistent lossy WAN gain. The retained correctness changes were 2.29% slower and used 2.03% more CPU paired in this sample, with median client peak RSS down 2.10 MiB. These changes address specific state and packet-handling errors.

| MTU | Case | Arm | MiB/s | CPU | Client U/S | Server U/S | Paired speed / CPU | CPU wins | Lost | RSS C/S | p50 / p99 | Paired p99 | Probes / missed |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1452 | 1% | prewalk | 25.61 | 6.176 | 1.468 / 1.563 | 1.603 / 1.559 | — | — | 490 | 22.42 / 12.73 | — | — | — |
| 1452 | 1% | correct | 25.35 | 6.301 | 1.604 / 1.604 | 1.631 / 1.529 | -2.29% / +2.03% | 3/7 | 487 | 20.32 / 12.73 | — | — | — |
| 1452 | 1% | denseonly | 25.47 | 6.240 | 1.606 / 1.621 | 1.559 / 1.523 | -0.48% / +1.71% | 2/7 | 485 | 19.67 / 12.73 | — | — | — |
| 1452 | 1% | packed | 25.46 | 6.299 | 1.634 / 1.587 | 1.630 / 1.547 | -0.96% / +2.64% | 2/7 | 491 | 22.29 / 12.73 | — | — | — |

### macOS connected UDP on a fixed peer

**The two-ended configuration halved ordinary-MTU bulk CPU.** At 1,452 B, median throughput went from 314.80 to 613.72 MiB/s, CPU from 6.241 to 3.076 ms/MiB and mixed p99 from 2.699 to 1.433 ms. Client system CPU fell from 2.426 to 0.791 and server system CPU from 2.725 to 1.212 ms/MiB. User CPU barely changed. The connected pair used less CPU in all 63 matched comparisons across all sizes and workloads. At 8,192 B, bulk reached 2,094.64 MiB/s at 0.919 ms/MiB. This was below the 1.19 ms/MiB reference on jumbo loopback only. No simultaneous TCP comparison or physical WAN transfer was run.

* The fast Apple feature uses private OS APIs. [XNU has a separate packet-list send path for connected datagram sockets](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/uipc_syscalls.c#L1896-L1965). The measured intervention was connecting sockets. These trials do not isolate individual kernel functions.
* The benchmark at `349d0d8f` connects the selected socket **before** Quinn registration. This option only applies to a dedicated endpoint with one fixed peer. Do not connect a shared listener or a socket that must support rebinding or peer migration. Quinn does not connect sockets automatically. `88076c0e` reproduced a successful transmit result for a different destination on an already connected Apple socket. `e352debe` rejects that mismatch using the address captured at initialization. Do not reconnect a socket behind its UDP state.
* Connecting only the sending server regressed paired mixed p99 by 37.40% at 1,280 B and 17.64% at 1,452 B. Client-only reduced 1,452 B bulk CPU by 16.16% paired, but relay throughput dropped 22.05% and mixed throughput dropped 7.50%. These results do not justify enabling either one-sided configuration by default.
* Both-connected median client peak RSS rose by 0.57 MiB for 8,192 B bulk and 0.24 MiB for jumbo mixed. Process peak RSS does not establish persistent memory retention. The jumbo mixed transfers also had fewer than 100 probes per median run, so individual p99 estimates are noisy.

[Reproduction command](docs/congestion.md#dedicated-macos-udp-sockets) with seed 3269, 192 MiB bulk and mixed, 24 MiB relay. All 252 timed rows used the same locked release executable, SHA-256 `f5c77ed72048160db33c6a73176dca31b69d580b0254567b377e422339d2b781`. The receiving client and sending server were separate processes on the same Mac. The base arm leaves both sockets unconnected. Paired percentages and units follow the conventions above.

| MTU | Case | Arm | MiB/s | CPU | Client U/S | Server U/S | Paired speed / CPU | CPU wins | Lost | RSS C/S | p50 / p99 | Paired p99 | Probes / missed |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1280 | bulk | base | 278.45 | 7.012 | 0.696 / 2.741 | 0.481 / 3.101 | — | — | 0 | 10.53 / 9.92 | — | — | — |
| 1280 | bulk | client | 296.43 | 5.898 | 1.040 / 1.503 | 0.518 / 2.838 | +6.46% / -15.88% | 7/7 | 0 | 9.55 / 9.81 | — | — | — |
| 1280 | bulk | server | 494.78 | 3.848 | 0.544 / 1.405 | 0.459 / 1.440 | +91.65% / -47.46% | 7/7 | 0 | 12.72 / 10.39 | — | — | — |
| 1280 | bulk | both | 554.15 | 3.393 | 0.703 / 0.884 | 0.457 / 1.349 | +90.03% / -49.97% | 7/7 | 0 | 10.33 / 10.11 | — | — | — |
| 1280 | loss | base | 105.37 | 15.362 | 1.594 / 6.705 | 1.275 / 5.808 | — | — | 203 | 9.12 / 9.67 | — | — | — |
| 1280 | loss | client | 98.05 | 13.899 | 2.410 / 3.670 | 1.448 / 6.374 | +0.36% / -16.60% | 6/7 | 203 | 8.95 / 9.69 | — | — | — |
| 1280 | loss | server | 132.62 | 10.188 | 1.316 / 5.438 | 1.136 / 2.322 | +23.15% / -32.58% | 7/7 | 203 | 9.28 / 9.72 | — | — | — |
| 1280 | loss | both | 140.79 | 8.604 | 1.970 / 2.770 | 1.387 / 2.608 | +28.55% / -42.60% | 7/7 | 203 | 9.00 / 9.69 | — | — | — |
| 1280 | mixed | base | 284.03 | 6.909 | 0.700 / 2.691 | 0.491 / 3.027 | — | — | 0 | 10.50 / 10.03 | 1.061 / 2.886 | — | 322 / 46 |
| 1280 | mixed | client | 306.72 | 5.776 | 1.028 / 1.476 | 0.524 / 2.753 | +7.99% / -16.40% | 7/7 | 0 | 9.58 / 9.84 | 0.636 / 1.614 | -46.03% | 312 / 0 |
| 1280 | mixed | server | 554.38 | 3.492 | 0.518 / 1.255 | 0.441 / 1.281 | +106.81% / -51.69% | 7/7 | 0 | 12.08 / 10.27 | 1.828 / 3.955 | +37.40% | 127 / 52 |
| 1280 | mixed | both | 505.22 | 3.612 | 0.727 / 0.948 | 0.473 / 1.464 | +87.92% / -49.70% | 7/7 | 0 | 10.56 / 10.14 | 0.988 / 1.947 | -27.15% | 184 / 2 |
| 1452 | bulk | base | 314.80 | 6.241 | 0.632 / 2.426 | 0.444 / 2.725 | — | — | 0 | 10.55 / 9.89 | — | — | — |
| 1452 | bulk | client | 344.56 | 5.123 | 0.921 / 1.296 | 0.471 / 2.422 | +7.04% / -16.16% | 7/7 | 0 | 9.52 / 9.77 | — | — | — |
| 1452 | bulk | server | 628.16 | 3.034 | 0.464 / 1.083 | 0.410 / 1.082 | +91.58% / -49.10% | 7/7 | 0 | 11.95 / 10.27 | — | — | — |
| 1452 | bulk | both | 613.72 | 3.076 | 0.641 / 0.791 | 0.432 / 1.212 | +90.79% / -49.94% | 7/7 | 0 | 10.50 / 9.94 | — | — | — |
| 1452 | loss | base | 129.19 | 13.207 | 1.369 / 5.771 | 1.158 / 4.877 | — | — | 179 | 9.17 / 9.67 | — | — | — |
| 1452 | loss | client | 100.57 | 13.314 | 2.324 / 3.515 | 1.357 / 6.117 | -22.05% / +0.81% | 3/7 | 179 | 9.03 / 9.69 | — | — | — |
| 1452 | loss | server | 118.85 | 10.466 | 1.392 / 5.382 | 1.157 / 2.520 | -5.63% / -20.83% | 6/7 | 179 | 9.58 / 9.75 | — | — | — |
| 1452 | loss | both | 150.83 | 8.131 | 1.820 / 2.610 | 1.278 / 2.495 | +14.48% / -37.39% | 7/7 | 179 | 9.03 / 9.69 | — | — | — |
| 1452 | mixed | base | 332.63 | 5.910 | 0.612 / 2.285 | 0.440 / 2.571 | — | — | 0 | 10.23 / 9.97 | 0.963 / 2.699 | — | 276 / 29 |
| 1452 | mixed | client | 307.70 | 5.690 | 0.995 / 1.457 | 0.513 / 2.726 | -7.50% / -3.92% | 6/7 | 0 | 9.62 / 9.88 | 0.793 / 1.711 | -36.43% | 311 / 1 |
| 1452 | mixed | server | 594.78 | 3.196 | 0.478 / 1.161 | 0.418 / 1.139 | +79.97% / -45.49% | 7/7 | 0 | 11.95 / 10.23 | 1.381 / 2.637 | +17.64% | 139 / 25 |
| 1452 | mixed | both | 608.81 | 3.061 | 0.640 / 0.781 | 0.433 / 1.207 | +93.70% / -50.68% | 7/7 | 0 | 10.30 / 10.00 | 0.643 / 1.433 | -43.80% | 157 / 0 |
| 8192 | bulk | base | 1404.39 | 1.438 | 0.247 / 0.464 | 0.225 / 0.504 | — | — | 0 | 12.05 / 9.98 | — | — | — |
| 8192 | bulk | client | 1443.79 | 1.272 | 0.295 / 0.269 | 0.230 / 0.478 | +5.14% / -12.18% | 7/7 | 0 | 11.06 / 10.00 | — | — | — |
| 8192 | bulk | server | 2064.10 | 0.905 | 0.229 / 0.234 | 0.226 / 0.222 | +54.47% / -39.91% | 7/7 | 0 | 11.52 / 9.88 | — | — | — |
| 8192 | bulk | both | 2094.64 | 0.919 | 0.252 / 0.182 | 0.221 / 0.254 | +59.28% / -38.68% | 7/7 | 0 | 12.62 / 9.98 | — | — | — |
| 8192 | loss | base | 536.71 | 3.497 | 0.523 / 1.301 | 0.482 / 1.191 | — | — | 31 | 10.95 / 9.81 | — | — | — |
| 8192 | loss | client | 733.88 | 2.560 | 0.565 / 0.608 | 0.467 / 0.940 | +14.91% / -14.74% | 7/7 | 31 | 9.98 / 9.78 | — | — | — |
| 8192 | loss | server | 768.79 | 2.513 | 0.465 / 1.017 | 0.467 / 0.518 | +21.89% / -21.35% | 7/7 | 31 | 10.97 / 9.83 | — | — | — |
| 8192 | loss | both | 748.75 | 2.346 | 0.574 / 0.659 | 0.489 / 0.592 | +32.97% / -33.77% | 7/7 | 31 | 10.41 / 9.80 | — | — | — |
| 8192 | mixed | base | 1249.86 | 1.567 | 0.261 / 0.508 | 0.233 / 0.559 | — | — | 0 | 12.31 / 10.03 | 1.025 / 1.961 | — | 74 / 0 |
| 8192 | mixed | client | 1400.27 | 1.317 | 0.305 / 0.282 | 0.236 / 0.494 | +7.84% / -13.77% | 5/7 | 0 | 11.42 / 10.00 | 0.707 / 1.301 | -39.22% | 68 / 0 |
| 8192 | mixed | server | 2005.13 | 0.909 | 0.223 / 0.249 | 0.217 / 0.224 | +44.38% / -36.31% | 7/7 | 0 | 11.39 / 9.91 | 0.897 / 1.287 | -28.17% | 47 / 0 |
| 8192 | mixed | both | 1968.93 | 0.965 | 0.261 / 0.196 | 0.224 / 0.284 | +48.09% / -34.69% | 7/7 | 0 | 12.55 / 10.03 | 0.787 / 1.102 | -43.80% | 48 / 0 |

#### Checking jumbo outliers

There were no sender-declared losses in the unrelayed 1,280 and 1,452 B trials. At 8,192 B in round six, both-connected bulk declared 164 lost packets and client-only mixed declared three. Those losses are absent from the medians above. A separate 1 GiB jumbo run compared the default UDP buffers with a 4 MiB request at each peer. Use the dedicated command above with arms `base`, `both`, `base4`, `both4`, request `--udp-buffer-mib NAME 4` on both suffixed arms and `--connect-udp NAME both` on both connected arms. Set `--mtu 8192 --scenario bulk mixed --mib 1024 --seed 4269`.

At default sizes the unconnected arm declared 38 lost packets in one mixed trial. Both-connected declared 158 and 13 in two bulk trials. All 28 trials requesting 4 MiB had zero sender-declared losses. This sample is consistent with buffering sensitivity but does not identify the drop location. The 4 MiB request changes both send and receive sizes. It is a benchmark parameter, with no change to library defaults.

| MTU | Case | Arm | MiB/s | CPU | Client U/S | Server U/S | Paired speed / CPU | CPU wins | Lost | RSS C/S | p50 / p99 | Paired p99 | Probes / missed |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 8192 | bulk | base | 1505.81 | 1.294 | 0.224 / 0.415 | 0.196 / 0.460 | — | — | 0 | 12.39 / 9.98 | — | — | — |
| 8192 | bulk | both | 2341.55 | 0.780 | 0.226 / 0.146 | 0.195 / 0.213 | +66.62% / -41.62% | 7/7 | 0 | 13.08 / 9.98 | — | — | — |
| 8192 | bulk | base4 | 1372.09 | 1.393 | 0.235 / 0.451 | 0.204 / 0.504 | -2.15% / +1.20% | 2/7 | 0 | 13.91 / 10.00 | — | — | — |
| 8192 | bulk | both4 | 2554.02 | 0.743 | 0.221 / 0.135 | 0.193 / 0.193 | +71.64% / -43.02% | 7/7 | 0 | 11.97 / 9.98 | — | — | — |
| 8192 | mixed | base | 1454.43 | 1.338 | 0.228 / 0.431 | 0.201 / 0.477 | — | — | 0 | 13.41 / 10.08 | 1.101 / 2.023 | — | 347 / 4 |
| 8192 | mixed | both | 2463.28 | 0.761 | 0.224 / 0.140 | 0.193 / 0.205 | +73.62% / -42.89% | 7/7 | 0 | 12.91 / 10.00 | 0.817 / 1.265 | -29.02% | 206 / 0 |
| 8192 | mixed | base4 | 1516.47 | 1.296 | 0.225 / 0.415 | 0.197 / 0.459 | +2.42% / -2.04% | 6/7 | 0 | 12.39 / 10.02 | 1.187 / 1.596 | -12.17% | 337 / 0 |
| 8192 | mixed | both4 | 2471.92 | 0.756 | 0.222 / 0.139 | 0.195 / 0.199 | +71.73% / -43.56% | 7/7 | 0 | 13.14 / 10.03 | 0.788 / 1.133 | -37.00% | 206 / 0 |

#### Checking the same buffer request at ordinary sizes

Use the same four arms, seed 5269, 192 MiB bulk and mixed, 24 MiB relay, and 1,280 and 1,452 B payload limits. All paired columns use the unconnected default-buffer reference. To isolate a buffer change, compare `both4` against `both` within a block.

Connecting both ends with default buffers again cut paired bulk CPU at 1,452 B, by 53.94% in this run. Absolute speeds were lower in this block across the baseline and connected arms. Compare within each run. Changing only the connected sockets to 4 MiB raised paired bulk CPU by 5.36% and reduced throughput by 5.86% at 1,452 B. At 1,280 B, it reduced bulk CPU by 2.03% but increased mixed CPU by 3.86% and relay CPU by 6.82%. All 112 ordinary-MTU bulk and mixed trials in this buffer comparison had zero sender-declared losses. At jumbo, the same buffer change reduced paired bulk CPU by 3.16% and mixed p99 by 10.39%. Leave buffer defaults unchanged and evaluate larger buffers on known jumbo paths.

| MTU | Case | Arm | MiB/s | CPU | Client U/S | Server U/S | Paired speed / CPU | CPU wins | Lost | RSS C/S | p50 / p99 | Paired p99 | Probes / missed |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1280 | bulk | base | 205.76 | 9.200 | 0.844 / 3.588 | 0.546 / 4.222 | — | — | 0 | 10.88 / 9.95 | — | — | — |
| 1280 | bulk | both | 391.95 | 4.651 | 0.838 / 1.236 | 0.519 / 2.017 | +110.33% / -53.86% | 7/7 | 0 | 11.17 / 10.03 | — | — | — |
| 1280 | bulk | base4 | 180.22 | 10.336 | 0.907 / 4.012 | 0.570 / 4.851 | -4.24% / +3.34% | 2/7 | 0 | 11.31 / 9.92 | — | — | — |
| 1280 | bulk | both4 | 429.83 | 4.246 | 0.783 / 1.168 | 0.494 / 1.802 | +116.78% / -54.80% | 7/7 | 0 | 11.05 / 10.25 | — | — | — |
| 1280 | loss | base | 73.64 | 20.184 | 2.061 / 8.637 | 1.540 / 7.849 | — | — | 203 | 9.38 / 9.75 | — | — | — |
| 1280 | loss | both | 87.98 | 10.937 | 2.315 / 3.662 | 1.465 / 3.610 | +29.87% / -46.69% | 7/7 | 203 | 9.14 / 9.73 | — | — | — |
| 1280 | loss | base4 | 73.65 | 20.134 | 2.000 / 8.702 | 1.511 / 7.988 | +0.32% / +1.87% | 3/7 | 203 | 9.36 / 9.73 | — | — | — |
| 1280 | loss | both4 | 85.00 | 11.647 | 2.540 / 3.945 | 1.560 / 3.696 | +18.64% / -42.31% | 7/7 | 203 | 9.22 / 9.73 | — | — | — |
| 1280 | mixed | base | 191.46 | 9.901 | 0.908 / 3.863 | 0.596 / 4.534 | — | — | 0 | 11.14 / 10.06 | 1.281 / 3.651 | — | 398 / 102 |
| 1280 | mixed | both | 434.60 | 4.241 | 0.795 / 1.153 | 0.497 / 1.788 | +137.37% / -59.02% | 7/7 | 0 | 10.94 / 10.34 | 1.075 / 2.435 | -35.55% | 213 / 11 |
| 1280 | mixed | base4 | 208.18 | 9.005 | 0.852 / 3.503 | 0.547 / 4.122 | +4.32% / -4.39% | 5/7 | 0 | 11.09 / 10.08 | 1.465 / 3.594 | +2.20% | 359 / 105 |
| 1280 | mixed | both4 | 409.51 | 4.339 | 0.797 / 1.150 | 0.517 / 1.876 | +107.17% / -54.40% | 7/7 | 0 | 11.44 / 10.06 | 0.692 / 2.195 | -37.42% | 226 / 8 |
| 1452 | bulk | base | 228.94 | 8.260 | 0.763 / 3.208 | 0.517 / 3.749 | — | — | 0 | 11.08 / 9.91 | — | — | — |
| 1452 | bulk | both | 468.74 | 3.858 | 0.714 / 1.034 | 0.458 / 1.652 | +112.24% / -53.94% | 7/7 | 0 | 11.03 / 9.95 | — | — | — |
| 1452 | bulk | base4 | 199.34 | 9.395 | 0.867 / 3.637 | 0.592 / 4.281 | -11.19% / +10.75% | 2/7 | 0 | 11.50 / 9.89 | — | — | — |
| 1452 | bulk | both4 | 441.29 | 4.168 | 0.732 / 1.122 | 0.463 / 1.786 | +105.38% / -52.55% | 7/7 | 0 | 11.19 / 9.98 | — | — | — |
| 1452 | loss | base | 84.48 | 17.547 | 1.743 / 7.526 | 1.287 / 6.991 | — | — | 179 | 9.61 / 9.72 | — | — | — |
| 1452 | loss | both | 98.80 | 10.511 | 2.240 / 3.447 | 1.398 / 3.403 | +20.38% / -42.35% | 7/7 | 179 | 9.27 / 9.75 | — | — | — |
| 1452 | loss | base4 | 85.36 | 18.009 | 1.843 / 7.740 | 1.396 / 6.951 | +0.25% / +2.63% | 3/7 | 179 | 9.45 / 9.72 | — | — | — |
| 1452 | loss | both4 | 107.79 | 10.088 | 2.175 / 3.293 | 1.373 / 3.219 | +24.88% / -43.16% | 7/7 | 179 | 9.17 / 9.73 | — | — | — |
| 1452 | mixed | base | 220.94 | 8.530 | 0.806 / 3.326 | 0.540 / 3.846 | — | — | 0 | 11.41 / 9.97 | 1.302 / 3.969 | — | 332 / 81 |
| 1452 | mixed | both | 446.06 | 4.005 | 0.746 / 1.063 | 0.476 / 1.720 | +102.74% / -53.91% | 7/7 | 0 | 11.22 / 10.05 | 1.135 / 2.366 | -31.99% | 194 / 10 |
| 1452 | mixed | base4 | 212.36 | 8.842 | 0.825 / 3.409 | 0.549 / 4.057 | +2.25% / -1.75% | 4/7 | 0 | 10.94 / 10.00 | 1.322 / 3.285 | -9.93% | 376 / 70 |
| 1452 | mixed | both4 | 463.63 | 3.860 | 0.727 / 1.025 | 0.484 / 1.623 | +123.74% / -56.35% | 7/7 | 0 | 11.02 / 10.00 | 1.264 / 2.295 | -39.60% | 201 / 7 |

### Final verification

After the cache reverts and connected-socket guard, locked workspace tests passed 489 on macOS (seven ignored) and 495 on LinuxKit (six ignored). The packed-layout-only test was removed with the optimization. Apple fast UDP passed 21 with one ignored. The protocol library passed 421 with two ignored under `PROPTEST_CASES=4096`. Formatting and strict all-target Clippy passed on both hosts, including separate fuzz checks, plus macOS Apple-feature bench and UDP, and Windows GNU excluding fuzz. There was no new Windows runtime test.

Five Python report tests passed. The variant report validated all six loopback matrices, including the one-sided socket configurations. A separate functional smoke test verified the recorded digest against the binary. Digest recording was added after the performance runs. The comparison above used separate hash checks and the same executable for all socket arms. For new runs the matrix runner hashes binaries once before warm-up.

## 2026-12-13 — Separate the TCP comparison from loopback, protect coalesced receives

### Windows UDP boundaries

- The local `quiche` repository is Google's C++ QUICHE at `0687d645`. Its [standalone Windows socket implementation](https://github.com/google/quiche/blob/0687d6457df802a2f33f9aabc289471421f50e3f/quiche/quic/core/quic_udp_socket_win.inc#L114-L206) loops over single-message receives and returns the byte count. It does not request UDP receive coalescing or parse a coalescing stride. There is no comparable URO repair to port there. Embedders can supply their own sockets.
- [Quinn #2041](https://github.com/quinn-rs/quinn/issues/2041) reports sizes such as 2,540 and 3,810 B. These are exact multiples of 1,270 B. [Winsock](https://learn.microsoft.com/en-us/windows/win32/winsock/ipproto-udp-socket-options) permits a short final UDP datagram when a coalescing stride is provided. [MsQuic](https://github.com/microsoft/msquic/blob/main/src/platform/datapath_winuser.c#L3229-L3280) uses that stride and clips the last delivery to the remaining bytes. Quinn already handles this case.
- Test `6d956462` failed when an unmarked 2,540 B receive fit an aggregate buffer despite the endpoint advertising only 1,472 B. Fix `c49a6455` validates the actual individual datagram size, nonzero stride and backing capacity before copying. Nine cases include both reported sizes, marked batches, a short tail, an allowed jumbo, malformed metadata, and the adjacent valid buffer. No new unsafe code. No packet splitting by guessed MTU.
- Scope is the Quinn endpoint. It discards an unusable receive and prevents invalid input from reaching QUIC parsing. It cannot reconstruct missing boundaries or detect an unmarked aggregate within the configured limit. No change to Windows URO defaults or standalone quinn-udp. This is a synthetic reproduction of the input shape. [Loopback can pass on affected Windows hosts](https://github.com/quinn-rs/quinn/issues/2041#issuecomment-3062026859). A physical affected adapter still needs verification.

### macOS regression control

The original 3,609.90 MiB/s at 0.568 ms/MiB was TCP with userspace TLS on the Mac's loopback interface. Repeated on this M5 Max with both paths in the same randomized blocks. QUIC used connected dedicated sockets on both ends, 4 MiB buffers, model BBR v1 and the fast Apple feature. This setup is only for a known single peer. TCP used normal host segmentation. Its runner label 8192 is a placeholder. Both used TLS 1.3 AES-128-GCM with ring. The QUIC receiver consumes chunks and TCP reads into 64 KiB buffers.

`f02bc0e6` lets the benchmark request up to 16,356 B for a 16,384 B IPv4 loopback MTU. Old was `354127be` with just this CLI range change. New includes the receive validation. A preliminary 512 MiB sweep timed out in round six at 1,452 B after 26 rows with a six-second deadline. Excluded that sweep. The fresh 256 MiB matrix completed all 49 timed trials under a 20 s deadline. At 8,192 B the paired median CPU change was +1.55% with three wins in seven, despite slightly lower absolute median CPU. At 1,452 and 16,356 B paired CPU changed by −4.82% and −6.31%. No consistent evidence of a speedup from validation.

```sh
python3 -B bench/transport_matrix.py --variant old "$old" 0 default --controller old v1 \
  --connect-udp old both --udp-buffer-mib old 4 --variant new "$new" 0 default \
  --controller new v1 --connect-udp new both --udp-buffer-mib new 4 --tcp "$new" \
  --scenario bulk --mtu 1452 8192 16356 --mib 256 --seed 7269 --rounds 7 --timeout 20 --keep-going
```

| Peer configuration | MiB/s | CPU ms/MiB | Client user / system | Server user / system | Client / server RSS MiB |
|---|---:|---:|---:|---:|---:|
| new 1452 bulk | 633.38 | 2.935 | 0.617 / 0.744 | 0.414 / 1.160 | 10.11 / 9.94 |
| old 1452 bulk | 593.75 | 3.086 | 0.638 / 0.789 | 0.423 / 1.236 | 10.47 / 9.94 |
| new 8192 bulk | 2225.12 | 0.868 | 0.241 / 0.174 | 0.214 / 0.244 | 12.22 / 10.00 |
| old 8192 bulk | 2198.48 | 0.872 | 0.243 / 0.171 | 0.215 / 0.241 | 12.33 / 10.00 |
| new 16356 bulk | 2953.90 | 0.651 | 0.205 / 0.110 | 0.191 / 0.145 | 14.05 / 10.09 |
| old 16356 bulk | 2651.70 | 0.692 | 0.212 / 0.119 | 0.195 / 0.166 | 13.98 / 10.11 |
| TCP/TLS | 3667.14 | 0.574 | 0.188 / 0.095 | 0.161 / 0.128 | 7.61 / 7.67 |

### Linux virtual Ethernet comparison

`bench/veth_matrix.py` at `f6798ffb` runs the same locked Linux arm64 release `transport` binary at `f02bc0e6` in two disposable network namespaces, each with a two-CPU quota on the four-vCPU LinuxKit guest. It checks interface type, link MTU, transfer length and reported QUIC MTU. IPv4, one bulk stream per fresh connection, ring TLS 1.3 AES-128-GCM, current-thread Quinn, 4 MiB requested UDP buffers, 8 MiB stream credit unless specified. Kernel TCP CUBIC with Nagle disabled. V1 means model BBR v1. QUIC CUBIC and v1 have equal initial windows at a given payload size. A TCP row runs once per round per link, using its own MSS. All timings reserved all 18 physical-host slots. Each matrix uses a shuffled warmup followed by seven shuffled rounds, seed 569. Each table cell is a median of trials unless specified. Per-peer process CPU includes setup and teardown. It excludes the Docker launcher, separate router, and work outside the transport processes. Transfer wall time starts after handshake. Linux RSS is a child high-water mark with an apparent launcher floor around 15.5 MiB. Treat small RSS differences as unresolved.

- Plain uses a 1,500 B link with TSO and UDP segmentation enabled, generic receive offload disabled. GRO enables generic receive offload on both veth peers. These are separate runs. Neither establishes how many packets were actually merged. Both are directly bridged and use 256 MiB. This is a virtual network on the same kernel, with no physical NIC, link rate cap or internet path.
- On plain, v1 used 1.497 ms/MiB versus TCP's 0.612. The two QUIC userspace components alone were 0.545 and 0.489, already exceeding TCP's total. All seven paired rounds favored TCP on both CPU and throughput, also with GRO. A UDP-only change cannot close the observed CPU gap if userspace work stays fixed.
- Discarded two exploratory 20 ms runs with delay at sender egress. TCP measured 52.43 MiB/s with default tuning and 31.42 with both autotuning ceilings at 32 MiB. [tc-netem(8)](https://man7.org/linux/man-pages/man8/tc-netem.8.html) warns that TCP Small Queues can distort this arrangement. The retained delayed topology puts netem on the separate forwarding namespace's egress to each receiver, using explicit bidirectional host routes on one isolated bridge. The first two-bridge topology timed out in warmup with zero rows and was discarded. The retained setups verified routes at teardown and rejected sampled QUIC RTTs below 95% of configured delay. No host networking changes.
- Jumbo uses one 9,000 B link for both payload sizes and TCP. At 8 MiB stream credit the first matrix showed 1,552.51 → 2,367.83 MiB/s and 1.292 → 0.748 ms/MiB for 1,452 → 8,192 B. Paired median CPU fell 42.29% but mixed p99 rose 217.24% and bulk client RSS rose 76.96%. This rules out blindly increasing MTU.

Reproduce with a local image containing Python 3.10+, iproute2, ethtool and the Linux release binary on the host at `$bin`. The image used here was `riser-e2e:local` and the executable SHA-256 was `9b86809e928082dddb754d6a736c4fcd6b4608d8f765889bda9805c80663ffb2`.

```sh
matrix() { python3 -B bench/veth_matrix.py riser-e2e:local "$bin" "$@"; }
matrix --mixed
matrix --gro --mixed
matrix --gro --link-mtu 9000 --mtu 1452 8192 --arms tcp v1 --mixed
matrix --gro --delay 10 --tcp-max-mib 32 --mib 64 --arms tcp cubic v1 --mixed
matrix --gro --link-mtu 9000 --mtu 1452 8192 --arms tcp v1 --stream-window-kib 0 8192 --mixed
matrix --gro --delay 40 --tcp-max-mib 32 --mib 64 --arms tcp v1 --mixed
matrix --delay 10 --loss 1 --tcp-max-mib 32 --mib 8 --arms tcp cubic v1 --mixed
```

In command order the matrices are plain, gro, jumbo, router, win, long and loss. All 259 measured trials completed. Each mixed trial measures a high-priority QUIC echo stream with a 2 ms schedule and one outstanding request. Parentheses count skipped probe slots, including slots skipped when RTT exceeds the interval. p99 is a median of trial percentiles. TCP is bulk only. Loss columns count sender QUIC lost packets or TCP RetransSegs and are different metrics. The receive column is the maximum client UDP RcvbufErrors delta. No injected loss unless stated.

| Matrix | Controller, UDP bytes, workload | MiB/s | CPU ms/MiB | Client user / system | Server user / system | p50 / p99 ms (skips) | Loss median / max | Receive errors | RSS MiB C / S |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| plain | TCP/TLS bulk | 3105.44 | 0.612 | 0.196 / 0.140 | 0.180 / 0.110 | — | 0 / 0 | 0 | 15.44 / 15.44 |
| plain | cubic 1452 bulk | 1277.25 | 1.527 | 0.568 / 0.201 | 0.463 / 0.293 | — | 0 / 0 | 0 | 15.53 / 15.44 |
| plain | v1 1452 bulk | 1330.62 | 1.497 | 0.545 / 0.189 | 0.489 / 0.268 | — | 0 / 0 | 0 | 15.44 / 15.44 |
| plain | cubic 1452 mixed | 1273.67 | 1.557 | 0.572 / 0.197 | 0.468 / 0.300 | 1.397 / 5.592 (11) | 0 / 0 | 0 | 15.44 / 15.44 |
| plain | v1 1452 mixed | 1229.84 | 1.552 | 0.566 / 0.182 | 0.497 / 0.307 | 0.659 / 2.158 (1) | 0 / 0 | 0 | 15.44 / 15.44 |
| gro | TCP/TLS bulk | 2919.19 | 0.631 | 0.192 / 0.162 | 0.175 / 0.099 | — | 0 / 0 | 0 | 15.44 / 15.44 |
| gro | cubic 1452 bulk | 1377.04 | 1.447 | 0.539 / 0.172 | 0.462 / 0.263 | — | 0 / 0 | 0 | 15.53 / 15.44 |
| gro | v1 1452 bulk | 1271.74 | 1.553 | 0.603 / 0.169 | 0.480 / 0.313 | — | 0 / 0 | 0 | 15.44 / 15.44 |
| gro | cubic 1452 mixed | 1361.11 | 1.392 | 0.555 / 0.163 | 0.458 / 0.280 | 1.246 / 5.411 (19) | 0 / 0 | 0 | 15.44 / 15.44 |
| gro | v1 1452 mixed | 1308.04 | 1.527 | 0.551 / 0.194 | 0.501 / 0.278 | 0.944 / 2.392 (1) | 0 / 0 | 0 | 15.44 / 15.44 |
| jumbo | TCP/TLS bulk | 3279.67 | 0.574 | 0.189 / 0.138 | 0.165 / 0.080 | — | 0 / 0 | 0 | 15.57 / 15.65 |
| jumbo | v1 1452 bulk | 1552.51 | 1.292 | 0.501 / 0.134 | 0.421 / 0.236 | — | 0 / 0 | 0 | 15.57 / 15.57 |
| jumbo | v1 8192 bulk | 2367.83 | 0.748 | 0.235 / 0.168 | 0.235 / 0.098 | — | 0 / 0 | 0 | 27.54 / 15.57 |
| jumbo | v1 1452 mixed | 1524.19 | 1.311 | 0.498 / 0.137 | 0.438 / 0.238 | 0.908 / 1.440 (0) | 0 / 0 | 0 | 15.57 / 15.57 |
| jumbo | v1 8192 mixed | 2806.78 | 0.671 | 0.230 / 0.135 | 0.219 / 0.085 | 0.876 / 5.117 (10) | 0 / 0 | 0 | 22.42 / 15.57 |
| win | TCP/TLS bulk | 3028.79 | 0.622 | 0.206 / 0.150 | 0.186 / 0.126 | — | 0 / 12 | 0 | 15.69 / 15.69 |
| win | v1-8MiB 1452 bulk | 1251.70 | 1.582 | 0.583 / 0.181 | 0.491 / 0.314 | — | 0 / 0 | 0 | 15.69 / 15.69 |
| win | v1-default 1452 bulk | 1231.26 | 1.599 | 0.581 / 0.209 | 0.527 / 0.297 | — | 0 / 0 | 0 | 15.69 / 15.69 |
| win | v1-8MiB 8192 bulk | 2238.42 | 0.818 | 0.271 / 0.182 | 0.248 / 0.138 | — | 0 / 0 | 0 | 28.66 / 15.78 |
| win | v1-default 8192 bulk | 2238.28 | 0.818 | 0.274 / 0.160 | 0.248 / 0.151 | — | 0 / 0 | 0 | 15.69 / 15.69 |
| win | v1-8MiB 1452 mixed | 1241.42 | 1.593 | 0.551 / 0.199 | 0.495 / 0.312 | 0.847 / 2.212 (1) | 0 / 0 | 0 | 15.69 / 15.69 |
| win | v1-default 1452 mixed | 1173.91 | 1.664 | 0.608 / 0.232 | 0.526 / 0.309 | 0.667 / 1.562 (0) | 0 / 0 | 0 | 15.69 / 15.69 |
| win | v1-8MiB 8192 mixed | 2092.41 | 0.886 | 0.274 / 0.214 | 0.259 / 0.154 | 2.014 / 4.917 (23) | 0 / 0 | 0 | 28.62 / 15.69 |
| win | v1-default 8192 mixed | 2245.19 | 0.815 | 0.282 / 0.134 | 0.266 / 0.129 | 0.900 / 1.644 (0) | 0 / 0 | 0 | 15.90 / 15.77 |
| router | TCP/TLS bulk | 90.99 | 1.025 | 0.325 / 0.162 | 0.269 / 0.213 | — | 0 / 0 | 0 | 15.69 / 15.69 |
| router | cubic 1452 bulk | 149.49 | 2.726 | 0.792 / 0.542 | 0.713 / 0.682 | — | 33 / 328 | 0 | 15.69 / 15.77 |
| router | v1 1452 bulk | 155.08 | 2.660 | 0.752 / 0.572 | 0.681 / 0.647 | — | 20 / 186 | 0 | 15.69 / 15.69 |
| router | cubic 1452 mixed | 151.32 | 2.564 | 0.776 / 0.501 | 0.711 / 0.633 | 22.290 / 31.273 (196) | 40 / 143 | 0 | 15.78 / 15.69 |
| router | v1 1452 mixed | 151.64 | 2.578 | 0.752 / 0.558 | 0.724 / 0.604 | 22.098 / 25.743 (192) | 80 / 380 | 0 | 15.69 / 15.69 |
| long | TCP/TLS bulk | 44.85 | 0.952 | 0.271 / 0.208 | 0.199 / 0.209 | — | 4 / 21 | 0 | 15.69 / 15.69 |
| long | v1 1452 bulk | 42.17 | 3.590 | 1.061 / 0.709 | 0.957 / 0.882 | — | 223 / 631 | 0 | 15.69 / 15.69 |
| long | v1 1452 mixed | 41.69 | 3.499 | 0.929 / 0.807 | 1.065 / 0.826 | 82.642 / 89.605 (778) | 20 / 240 | 0 | 15.69 / 15.69 |
| loss | TCP/TLS bulk | 0.75 | 8.284 | 2.536 / 3.593 | 0.579 / 1.849 | — | 58 / 73 | 0 | 15.69 / 15.69 |
| loss | cubic 1452 bulk | 0.83 | 37.419 | 8.068 / 8.099 | 10.428 / 11.386 | — | 63 / 69 | 0 | 15.69 / 15.69 |
| loss | v1 1452 bulk | 27.26 | 13.821 | 1.841 / 4.564 | 2.467 / 5.439 | — | 66 / 127 | 0 | 15.69 / 15.69 |
| loss | cubic 1452 mixed | 0.76 | 48.275 | 11.118 / 11.354 | 13.242 / 12.296 | 30.969 / 53.034 (4942) | 65 / 71 | 0 | 15.69 / 15.69 |
| loss | v1 1452 mixed | 27.50 | 14.941 | 2.146 / 4.058 | 2.293 / 5.883 | 22.668 / 25.919 (133) | 86 / 197 | 0 | 15.78 / 15.77 |

### What to change in deployment

- **Use a verified path MTU and size the flow-control window independently.** The second jumbo matrix (win) interleaved default credit of 1,250,000 bytes and 8 MiB on each payload size. At 8,192 B, default credit kept bulk throughput almost identical (2,238.28 versus 2,238.42 MiB/s). Mixed p99 was 1.644 versus 4.917 ms and client peak RSS was 15.90 versus 28.62 MiB. Both improved seven times out of seven. Relative to 1,452 B and 8 MiB of credit, 8,192 B with default credit improved paired bulk throughput 76.99% and cut CPU 47.22%, winning all seven rounds on both. Compared with 1,452 B and **default** credit, mixed p99 medians were 1.644 versus 1.562 ms, with five of seven paired p99 wins. Do not assume an unconditional latency improvement. See [deployment notes](docs/congestion.md#controlled-jumbo-networks).
- **The 1,500 B deficit is real on a virtual link.** At 20 ms added RTT (router), v1 completed 64 MiB faster than TCP in all seven rounds (+73.51% paired median), but used more CPU in all seven. At 80 ms (long), v1 lost six of seven on throughput (−9.27% paired median) and all seven on CPU (+294.80%). These tests used 32 MiB TCP autotuning ceilings on each side. They measure cold 64 MiB transfers, not steady state.
- **Audit loss declarations before increasing the send budget.** In the 80 ms run with no deliberate loss, one v1 transfer declared 631 packets lost while the final server TX and client RX datagram totals differed by four. Stats are taken at different times. This discrepancy is compatible with late delivery or spurious loss detection, but does not identify which packet numbers arrived or prove a cause. The next measurement should match packet numbers, ACK times and loss thresholds with queue observations.
- The 20 and 80 ms router qdiscs reported zero drops across warmup and measured runs. TCP ranged from 12.29 to 136.91 MiB/s at 20 ms versus 145.88 to 166.27 for Quinn v1. At 80 ms TCP ranged from 41.94 to 47.50 versus 39.44 to 43.14. No physical WAN or NIC claim.
- **The lossy throughput advantage depended on the congestion controller.** With 20 ms added RTT, independent 1% random loss in each direction and 8 MiB transfers, v1 reached 27.26 MiB/s versus Quinn CUBIC 0.83 and TCP CUBIC 0.75. Median wall times were 293.46, 9,603.58 and 10,713.43 ms. Paired v1/TCP throughput ratio was 37.88×, while paired CPU increased 78.54%. Mixed v1 p99 was 25.919 ms versus Quinn CUBIC 53.034. The router reported 274,861 packets sent and 2,852 dropped including warmup. The kernel loss sequence was unseeded. Both endpoints disabled TSO, GSO, veth GRO and UDP segmentation. This is a short loss stress test with different offload settings, not a prediction for TCP BBR, long transfers or other networks.
- **No ordinary-MTU CPU parity.** Keep loopback as a regression check, continue measuring 1,500 B routed paths, and do not change the global MTU, receive credit, controller or Windows offload defaults based on these experiments.

### Verification for the receive guard

Locked workspace tests passed on macOS (490 passed, seven ignored) and LinuxKit (496 passed, six ignored). Strict Clippy passed for macOS, Linux and Windows GNU workspace targets with fuzz checked separately on the native platforms. The Apple fast UDP suite passed 21 with one ignored and its Clippy checks passed, including the transport benchmark. The protocol library suite with 4,096 proptest cases passed 421 with two ignored. All five Python congestion-report tests passed. Native Windows hardware was not exercised for this guard.

## 2026-12-13 — Packet-level loss attribution and a paired regression check

**The receiver discarded authenticated arrivals on the routed path.** In seven instrumented LinuxKit trials with 64 MiB, 80 ms added RTT, 1,452 B payloads and no injected loss, two trials declared 270 and 290 server packet numbers lost. The remaining five declared none. All 560 were accounted for by joining packet numbers within each transfer, direction and packet number space. The sender later acknowledged 168 as spurious losses. The receiver had classified the remaining 392 as possible duplicates. The forwarding qdisc reported zero drops including warmup. The largest observed reorder distance was 309. This explains these trials, not every loss on a WAN. No claim about the source of the reordering.

- `74a2700b` counts previously lost in-flight packets acknowledged before their records expire and losses meeting the packet count threshold before the time threshold. Existing loss and congestion counters keep their meanings. `c66901cb` exports the counts. The simulated late data and ACK-only tests check the distinction.
- `67ce8d8b` and `ebb2fe50` trace packet IDs on demand. The trace used the earlier expiry candidate but the original 129-number duplicate window. The first transfer declared 270 losses, with 89 later ACKs and 181 receiver rejections. The second had 79 later ACKs and 211 rejections. No overlap or unmatched numbers. Tracing affects timing and is excluded from all performance comparisons.
- `b96bb098` replays 11,524 → 11,834 → 11,525. The original implementation rejected 11,525 even though it had never seen it. `f3c2398d` uses eight 64-bit words indexed by packet number modulo 512. It leaves the sender's loss thresholds unchanged. An in-order receive sets one bit. Gaps clear only skipped slots, or the entire fixed array on a large jump. The bit storage costs 48 additional bytes per number space. Tests cover wrap, the 62-bit limit, late duplicates, and the earliest missing number against a set oracle.

### Which changes survived measurement

The `pa` trials paired `c66901cb` (baseline) with `f287fd11` (candidate). The candidate stopped scanning loss history after the first live send. In the deliberately failing work test at `c79ee6a1`, the old implementation inspected 24,895 / 98,943 / 394,495 records for 256 / 512 / 1,024 steps. The shortcut inspected 383 / 767 / 1,535, matching the full scan in 4,096 generated sequences. **Withdrawn in `b0eb2cd8`.** Despite the work reduction, paired mixed loss p99 rose 24.31% and client RSS rose 15.08%. A second run (re1) again flagged p99 (+69.03%) and RSS (+10.73%). The random loss sequences differ and these runs do not establish causality. The full-scan oracle and reproduction are available at the cited commits.

The `st` trials held the expiry shortcut constant and skipped requesting Linux SO_TIMESTAMPNS in the Tokio adapter only, as the endpoint reads its own monotonic clock. Isolated experiment from `b50712ed`, candidate SHA-256 `5cc95a0cc9185624ea665a709ba5450280ae2af64616a273415d15ec62e28818`. Direct bulk CPU −0.67% and 80 ms bulk −4.89%, but 1% loss bulk throughput −5.12% and CPU +7.87%. Kept out of production. The direct-link CPU gap remains.

### Matched trials

`d4de7302` interleaves two executables on the same network. `b50712ed` checks complete blocks, stable identities and workload settings, pairs by round and flags regressions per metric. The reporter defaults to zero tolerance. A 5% screen here is a review aid, not a statistical test. CI runs deterministic report tests. Real timings run on the reserved host.

All rows are model BBR v1 in the LinuxKit veth topology above. Seven measured shuffled rounds after one discarded block, one file per test. The suffix 0 means direct 256 MiB with GRO, 80 means routed 64 MiB with 40 ms delay each way and GRO, and 1 means routed 32 MiB with 10 ms delay each way, 1% random loss each way and segmentation offloads disabled. Kernel loss draws are independent of the trial seed. The `pa` seed was 7713. The `re1` and `st` seed was 9019. The `rx` seed was 13131. `rx` compares the original receiver (`b96bb098`) with the ring (`f3c2398d`, built before removing an unused import). The expiry shortcut is absent on both sides of `rx`.

Single-column metrics are medians. Loss counts are **sums** over all seven trials of server declared losses / subsequently acknowledged / packet-threshold-only. Late ACKs give a lower bound on spurious loss, and more late ACKs can indicate better acceptance of reordering. Mixed latency is p50 / p99 with skipped probe slots in parentheses. Changes are median paired percentages for throughput / CPU / mixed p99. They can differ in sign from ratios of separate medians.

| Run | Cell | MiB/s | ms/MiB | Client user / system | Server user / system | Latency ms (skips) | RSS MiB C / S | Lost / late / threshold | Paired changes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| pa0 | bulk baseline | 1168.60 | 1.680 | 0.621 / 0.204 | 0.516 / 0.334 | — | 15.81 / 15.81 | 0 / 0 / 0 | — |
| pa0 | bulk candidate | 1173.57 | 1.656 | 0.604 / 0.212 | 0.534 / 0.315 | — | 15.82 / 15.82 | 0 / 0 / 0 | -0.52% / -0.28% |
| pa0 | mixed baseline | 1202.12 | 1.646 | 0.616 / 0.207 | 0.516 / 0.341 | 1.440 / 2.330 (7) | 15.81 / 15.82 | 0 / 0 / 0 | — |
| pa0 | mixed candidate | 1165.41 | 1.672 | 0.605 / 0.229 | 0.526 / 0.329 | 1.169 / 2.182 (3) | 15.82 / 15.80 | 0 / 0 / 0 | +0.36% / +0.83% / +5.62% |
| pa80 | bulk baseline | 41.61 | 4.118 | 1.207 / 0.761 | 1.163 / 0.937 | — | 15.82 / 15.80 | 245 / 154 / 245 | — |
| pa80 | bulk candidate | 42.32 | 4.008 | 1.114 / 0.743 | 1.277 / 0.918 | — | 15.81 / 15.82 | 880 / 287 / 880 | -1.26% / +0.40% |
| pa80 | mixed baseline | 42.68 | 4.006 | 1.255 / 0.699 | 1.223 / 0.915 | 82.526 / 89.120 (745) | 15.81 / 15.81 | 1250 / 335 / 1250 | — |
| pa80 | mixed candidate | 42.71 | 3.878 | 1.153 / 0.725 | 1.121 / 0.974 | 82.692 / 90.781 (746) | 15.82 / 15.82 | 470 / 358 / 470 | +0.09% / -4.69% / +2.66% |
| pa1 | bulk baseline | 69.36 | 8.306 | 1.331 / 2.123 | 1.285 / 3.567 | — | 20.11 / 15.81 | 2904 / 1058 / 2898 | — |
| pa1 | bulk candidate | 70.91 | 8.486 | 1.254 / 2.179 | 1.357 / 3.547 | — | 19.73 / 15.82 | 2478 / 730 / 2466 | +3.49% / -0.50% |
| pa1 | mixed baseline | 68.81 | 8.124 | 1.378 / 2.111 | 1.316 / 3.476 | 22.770 / 28.043 (219) | 17.20 / 15.80 | 2249 / 580 / 2237 | — |
| pa1 | mixed candidate | 71.15 | 8.577 | 1.374 / 2.148 | 1.359 / 3.746 | 22.547 / 42.307 (209) | 20.00 / 15.81 | 2972 / 989 / 2961 | +3.40% / +2.54% / +24.31% |
| re1 | bulk baseline | 70.77 | 7.522 | 1.180 / 1.994 | 1.123 / 3.073 | — | 21.86 / 15.82 | 2445 / 642 / 2438 | — |
| re1 | bulk candidate | 70.90 | 7.832 | 1.300 / 2.021 | 1.196 / 3.194 | — | 19.82 / 15.82 | 3835 / 1234 / 3828 | -0.23% / +5.88% |
| re1 | mixed baseline | 70.00 | 8.297 | 1.315 / 2.117 | 1.139 / 3.572 | 23.246 / 27.522 (213) | 19.26 / 15.82 | 3708 / 1206 / 3696 | — |
| re1 | mixed candidate | 69.53 | 7.296 | 1.222 / 1.774 | 1.278 / 3.056 | 22.876 / 46.825 (213) | 21.88 / 15.82 | 4034 / 986 / 4027 | +0.24% / -5.48% / +69.03% |
| st0 | bulk baseline | 1573.89 | 1.271 | 0.481 / 0.128 | 0.422 / 0.204 | — | 15.82 / 15.82 | 0 / 0 / 0 | — |
| st0 | bulk candidate | 1633.56 | 1.241 | 0.485 / 0.112 | 0.419 / 0.202 | — | 15.81 / 15.82 | 0 / 0 / 0 | +2.41% / -0.67% |
| st0 | mixed baseline | 1649.31 | 1.212 | 0.490 / 0.106 | 0.410 / 0.207 | 0.790 / 1.596 (0) | 15.82 / 15.82 | 0 / 0 / 0 | — |
| st0 | mixed candidate | 1636.02 | 1.231 | 0.505 / 0.121 | 0.410 / 0.220 | 0.757 / 1.371 (0) | 15.82 / 15.82 | 0 / 0 / 0 | -0.24% / -0.48% / -2.43% |
| st80 | bulk baseline | 42.23 | 4.257 | 1.175 / 0.797 | 1.278 / 0.946 | — | 15.82 / 15.82 | 446 / 232 / 446 | — |
| st80 | bulk candidate | 41.73 | 4.011 | 1.163 / 0.707 | 1.186 / 0.953 | — | 15.82 / 15.82 | 681 / 327 / 681 | -1.48% / -4.89% |
| st80 | mixed baseline | 40.62 | 4.199 | 1.143 / 0.808 | 1.359 / 0.946 | 82.917 / 92.363 (779) | 15.82 / 15.82 | 972 / 428 / 972 | — |
| st80 | mixed candidate | 41.09 | 4.191 | 1.184 / 0.684 | 1.349 / 0.872 | 83.202 / 89.901 (787) | 15.82 / 15.82 | 723 / 310 / 723 | +0.77% / -0.56% / -2.24% |
| st1 | bulk baseline | 69.25 | 6.931 | 1.042 / 1.911 | 0.987 / 3.102 | — | 19.50 / 15.82 | 4088 / 1354 / 4079 | — |
| st1 | bulk candidate | 68.10 | 7.329 | 1.212 / 1.862 | 1.248 / 3.118 | — | 17.39 / 15.82 | 4019 / 1207 / 4012 | -5.12% / +7.87% |
| st1 | mixed baseline | 69.00 | 7.843 | 1.224 / 2.090 | 1.291 / 3.244 | 22.338 / 28.366 (214) | 20.29 / 15.82 | 3504 / 671 / 3497 | — |
| st1 | mixed candidate | 67.30 | 7.468 | 1.142 / 2.056 | 1.297 / 3.212 | 22.685 / 46.467 (217) | 20.25 / 15.82 | 3065 / 1196 / 3045 | -2.06% / -4.72% / -2.95% |
| rx0 | bulk baseline | 1541.19 | 1.292 | 0.495 / 0.150 | 0.419 / 0.231 | — | 15.82 / 15.82 | 0 / 0 / 0 | — |
| rx0 | bulk candidate | 1606.85 | 1.247 | 0.491 / 0.123 | 0.400 / 0.237 | — | 15.82 / 15.82 | 0 / 0 / 0 | +4.80% / -3.31% |
| rx0 | mixed baseline | 1539.88 | 1.293 | 0.491 / 0.154 | 0.418 / 0.217 | 1.070 / 2.139 (1) | 15.82 / 15.82 | 0 / 0 / 0 | — |
| rx0 | mixed candidate | 1638.00 | 1.231 | 0.496 / 0.125 | 0.408 / 0.204 | 0.740 / 1.379 (0) | 15.82 / 15.82 | 0 / 0 / 0 | +8.11% / -7.86% / -41.75% |
| rx80 | bulk baseline | 41.55 | 4.250 | 1.234 / 0.733 | 1.280 / 0.959 | — | 15.82 / 15.90 | 404 / 242 / 404 | — |
| rx80 | bulk candidate | 41.90 | 4.204 | 1.221 / 0.744 | 1.346 / 0.920 | — | 15.82 / 15.82 | 500 / 500 / 500 | +1.02% / -1.64% |
| rx80 | mixed baseline | 41.28 | 4.239 | 1.136 / 0.904 | 1.283 / 0.956 | 82.236 / 89.874 (777) | 15.82 / 15.82 | 1120 / 410 / 1120 | — |
| rx80 | mixed candidate | 41.75 | 4.263 | 1.282 / 0.737 | 1.310 / 0.949 | 82.701 / 110.086 (775) | 15.82 / 15.82 | 814 / 814 / 814 | +0.27% / +2.06% / +20.82% |
| rx1 | bulk baseline | 72.16 | 6.990 | 1.249 / 1.847 | 1.164 / 2.971 | — | 22.30 / 15.82 | 2317 / 557 / 2306 | — |
| rx1 | bulk candidate | 72.92 | 7.058 | 0.994 / 2.020 | 1.007 / 2.894 | — | 21.81 / 15.82 | 2368 / 669 / 2354 | +0.75% / -2.58% |
| rx1 | mixed baseline | 74.57 | 7.009 | 1.133 / 1.914 | 1.104 / 2.945 | 22.326 / 25.891 (202) | 22.93 / 15.84 | 2151 / 450 / 2142 | — |
| rx1 | mixed candidate | 73.86 | 7.480 | 1.206 / 1.960 | 1.204 / 3.062 | 22.392 / 26.570 (203) | 22.34 / 15.82 | 2356 / 727 / 2349 | -1.71% / +1.49% / -0.88% |
| mx80 | mixed baseline | 79.88 | 3.432 | 1.074 / 0.560 | 1.058 / 0.706 | 82.099 / 91.505 (3919) | 17.01 / 15.82 | 4501 / 1832 / 4501 | — |
| mx80 | mixed candidate | 80.58 | 3.398 | 1.070 / 0.543 | 1.021 / 0.690 | 82.225 / 105.012 (3908) | 15.82 / 15.82 | 2847 / 2829 / 2847 | +0.58% / -2.40% / -3.12% |
| mx1 | mixed baseline | 120.04 | 9.454 | 1.514 / 2.263 | 1.336 / 4.299 | 23.333 / 45.932 (745) | 27.50 / 15.82 | 11336 / 1045 / 11315 | — |
| mx1 | mixed candidate | 121.17 | 9.627 | 1.623 / 2.247 | 1.325 / 4.501 | 23.166 / 49.153 (737) | 25.58 / 15.82 | 12788 / 2626 / 12754 | -1.26% / +3.64% / +6.91% |
| tail80 | mixed baseline | 83.15 | 3.061 | 1.001 / 0.441 | 0.980 / 0.651 | 82.025 / 93.323 (6036) | 16.70 / 15.82 | 5532 / 2617 / 5532 | — |
| tail80 | mixed candidate | 83.19 | 3.159 | 1.028 / 0.516 | 0.997 / 0.641 | 81.821 / 113.490 (6036) | 15.82 / 15.91 | 3696 / 3696 / 3696 | +0.76% / +4.18% / +2.64% |
| tail1 | mixed baseline | 130.21 | 9.508 | 1.539 / 2.218 | 1.346 / 4.322 | 23.349 / 48.409 (1819) | 28.25 / 15.82 | 30230 / 2437 / 30158 | — |
| tail1 | mixed candidate | 130.37 | 9.621 | 1.586 / 2.254 | 1.365 / 4.395 | 23.653 / 51.126 (1815) | 30.27 / 15.82 | 32511 / 5247 / 32447 | +0.49% / +3.82% / +2.18% |

### Reproduction and interpretation

Build the indicated pair with `cargo build --locked --release -p bench --bin transport` for the guest. Preserve each executable. Use the current script for both. The executable hashes and build order are included in each JSONL record. Replace `$base`, `$candidate` and `$seed` for each pair.

```sh
paired() {
  python3 -B bench/veth_matrix.py riser-e2e:local "$base" --candidate "$candidate" \
    --arms v1 --rounds 7 --seed "$seed" "$@"
}
paired --mixed --gro --mib 256 > direct.jsonl
paired --mixed --gro --delay 40 --tcp-max-mib 32 --mib 64 > routed.jsonl
paired --mixed --delay 10 --loss 1 --tcp-max-mib 32 --mib 32 > lossy.jsonl
python3 -B bench/veth_report.py routed.jsonl --tolerance-percent 5
seed=15159
paired --mixed-only --delay 40 --gro --tcp-max-mib 32 --mib 640 > sustained.jsonl
paired --mixed-only --delay 10 --loss 1 --tcp-max-mib 32 --mib 192 > sustained-loss.jsonl
seed=19171
paired --mixed-only --delay 40 --gro --tcp-max-mib 32 --mib 1024 > tail80.jsonl
paired --mixed-only --delay 10 --loss 1 --tcp-max-mib 32 --mib 512 > tail1.jsonl
python3 -B bench/veth_report.py tail80.jsonl --min-probes 100 --tolerance-percent 5
python3 -B bench/veth_report.py tail1.jsonl --min-probes 100 --tolerance-percent 5
python3 -B bench/veth_matrix.py riser-e2e:local "$candidate" --trace-loss --arms v1 \
  --delay 40 --gro --tcp-max-mib 32 --mib 64 > trace.jsonl
python3 -B bench/loss_report.py trace.jsonl
```

The candidate diagnostic run had 402 declarations, all later acknowledged, with zero receiver rejections. The two diagnostic series used different traffic realizations. The matched `rx80` series is stronger evidence. All 1,314 declared losses in the ring arm were subsequently acknowledged, compared with 652 of 1,524 in the original arm. Both 80 ms qdiscs reported zero drops. This resolves the measured receiver discard pattern within 511 packets of the high-water mark. It does not prevent an early loss decision at the sender.

The `rx0` bulk paired CPU change was −3.31% with an interquartile range of −4.18% to +0.79%. Mixed CPU changed −7.86% with an interquartile range of −9.83% to +4.31%. The short `rx80` mixed trial flagged a +20.82% paired p99 change, with only 18–19 echo samples per trial. The reported p99 is therefore the maximum in every one of those trials. The `mx` follow-up used 640 MiB at 80 ms and 192 MiB at 20 ms with 1% loss, mixed only. The longer 80 ms trials still yielded only 94–99 samples, so the sample-count check correctly rejected this series for tail analysis. The final tail confirmation used the larger transfers in the commands above.

**Decision at `62b7a385` — keep the original receiver window.** Across seven 1 GiB pairs the 80 ms trials delivered 146–149 probes each. The ring used more CPU in six rounds (+4.18%, IQR +2.08 to +5.45%) and had worse p99 in five (+2.64%, IQR −4.60 to +15.51%). All 3,696 server losses in that arm received later acknowledgments, versus 2,617 of 5,532 on the baseline. Netem reported zero drops. The observed improvement in late delivery is real, yet does not offset the CPU and latency results for this deployment.

At 20 ms RTT with 1% injected loss, 512 MiB pairs completed 150–167 probes each. The ring used more CPU in five rounds (+3.82%, IQR −0.77 to +4.64%) and had worse p99 in five (+2.18%, IQR −2.11 to +11.41%). Server loss declarations rose 5.61% paired. The qdisc dropped 74,979 packets across both directions and all arms including warmup. No peer reported UDP receive-buffer errors in any of the 336 timed trials. Both final reports completed with regression flags. The IQR is descriptive and does not establish causality.

The production path still drops arrivals beyond the 129-number tracking window. The new counters, trace, replay and report checks remain. The failed reproducer and alternative implementation are independently available at `b96bb098` and `f3c2398d`. The measurements point to a sender-side question for future work. How much data was already scheduled for retransmission before the late ACKs arrived? Avoid raising the sender's packet loss threshold globally without a matched true-loss control.

### Final checks at 62b7a385

The final locked workspace suites passed 493 tests on macOS (seven ignored) and 499 on LinuxKit (six ignored). The protocol library passed 424 tests with two ignored at `PROPTEST_CASES=4096`. Apple fast UDP passed 21 with one ignored. All 19 Python report tests passed, including the new trace-matching and partial-block cases. Formatting and strict Clippy passed on macOS, Linux and Windows GNU, with native fuzz targets checked separately. Windows was cross-compiled only. The CI workflow runs the deterministic Python checks on its configured triggers. Timed network runs remain a separate reserved-host step.

## 2026-12-13 — Retest loss-history early exit on Boat

The earlier laptop runs are separate experiments. No laptop or local VM was used for this round of compilation, tests or timing. The default Boat VM had four AMD EPYC vCPUs, 8 GB RAM, x86_64 Ubuntu 24.04.4, Linux 7.0.0-44-generic, Rust 1.97.1 and Docker 29.7.0. Both endpoints and the forwarding hop shared this VM. There is no physical WAN or cross-architecture claim.

- Full uses the tree at `5dd958dd`. Prefix (`7ed121c3`) uses exactly the same tree with the original two-file loss-history diff from `c66901cb` to `f287fd11`. Both use the original 129-number receiver window. The prefix walk removes expired packets in packet-number order until the first live send. Send time is nondecreasing by packet number within one space, even when the loss discovery order differs. Entries exactly two probe timeouts old remain. The bound applies to expiration checks. Tree removal still has a cost.
- Locked release builds on the same VM, four jobs, no sccache installed. Binary SHA-256 full `8a2d3c4062ae62a1648577352cce0fd41293be771a344210881230b5c4dc02dc` and prefix `d7de1aac79b62bf2509cc08625b97bfe9182290878ba4b44f83e05e3bf7ed9e6`.
- Same 1,500 B isolated veth harness, 1,452 B UDP payloads, model BBR v1, one warmup block and seven measured blocks per matrix (14 for pinned). Each endpoint has a two-vCPU quota and an 8 MiB stream window. Each mixed trial has a high-priority 2 ms echo schedule. The report requires at least 100 echo samples per mixed trial. Its 5% review threshold was fixed before timing. The shuffle seed does not seed kernel loss. The image was made from the VM's Ubuntu Python 3.12, iproute2, ethtool, sleep, cat and their runtime libraries.
- Direct, control and pinned use 512 MiB and GRO. Control repeats direct with a second seed. Pinned also fixes server and client affinity at vCPUs 1 and 2 respectively. WAN uses 1 GiB with GRO and 40 ms added per direction. Loss and repeat use 512 MiB with 10 ms added each way, 1% random loss and segmentation offloads disabled. As above, CPU is the sum for both peer processes. Triples are paired median changes in throughput / CPU / p99. A negative CPU or p99 change is favorable. Absolute columns are independent medians. Loss counts are sender declarations / later acknowledged packets per trial.

| Path | Expiry | MiB/s | ms/MiB | Client user / sys | Server user / sys | p50 / p99 ms | Probes | RSS MiB C / S | Lost / late | Paired changes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| loss mixed | Full | 80.63 | 17.332 | 2.284 / 3.204 | 2.270 / 9.590 | 27.984 / 52.515 | 210–227 | 22.02 / 21.88 | 4827 / 973 | — |
| loss mixed | Prefix | 83.16 | 16.737 | 2.217 / 3.058 | 2.243 / 9.361 | 27.404 / 54.136 | 203–224 | 21.98 / 21.99 | 4981 / 1133 | +2.50% / -5.90% / -1.81% |
| repeat mixed | Full | 85.61 | 16.396 | 2.225 / 3.017 | 2.163 / 8.955 | 27.083 / 48.792 | 207–219 | 22.03 / 21.93 | 4977 / 1178 | — |
| repeat mixed | Prefix | 84.12 | 16.519 | 2.128 / 2.979 | 2.083 / 9.261 | 27.791 / 48.280 | 204–220 | 21.86 / 21.96 | 5026 / 1263 | -1.26% / +0.75% / -3.73% |
| wan mixed | Full | 84.32 | 5.846 | 1.812 / 1.252 | 1.687 / 1.157 | 82.075 / 92.141 | 143–148 | 22.02 / 22.02 | 84 / 84 | — |
| wan mixed | Prefix | 84.62 | 5.956 | 1.825 / 1.257 | 1.680 / 1.102 | 81.824 / 116.840 | 143–148 | 21.98 / 21.82 | 155 / 144 | +0.56% / -0.83% / -0.11% |
| direct bulk | Full | 506.46 | 3.794 | 1.294 / 0.422 | 1.116 / 0.772 | — | — | 22.19 / 21.98 | 0 / 0 | — |
| direct bulk | Prefix | 535.53 | 3.514 | 1.245 / 0.438 | 1.023 / 0.732 | — | — | 22.20 / 22.08 | 0 / 0 | +12.55% / -11.83% |
| direct mixed | Full | 578.81 | 3.318 | 1.191 / 0.411 | 0.927 / 0.687 | 1.123 / 4.588 | 302–578 | 22.05 / 21.96 | 0 / 0 | — |
| direct mixed | Prefix | 539.30 | 3.432 | 1.253 / 0.438 | 1.045 / 0.682 | 1.030 / 4.726 | 330–456 | 22.08 / 21.83 | 0 / 0 | +4.22% / -3.43% / +8.61% |
| control bulk | Full | 666.37 | 2.863 | 1.087 / 0.356 | 0.836 / 0.621 | — | — | 22.09 / 21.96 | 0 / 0 | — |
| control bulk | Prefix | 524.10 | 3.536 | 1.135 / 0.542 | 0.839 / 0.956 | — | — | 22.10 / 22.02 | 0 / 0 | -8.32% / +7.94% |
| control mixed | Full | 678.67 | 2.843 | 1.064 / 0.329 | 0.805 / 0.614 | 0.878 / 4.590 | 326–540 | 21.91 / 22.02 | 0 / 0 | — |
| control mixed | Prefix | 657.07 | 2.940 | 1.061 / 0.360 | 0.876 / 0.631 | 0.885 / 2.924 | 278–498 | 22.08 / 21.93 | 0 / 0 | +0.24% / +0.21% / -38.14% |
| pinned bulk | Full | 578.52 | 3.328 | 1.042 / 0.507 | 0.898 / 0.887 | — | — | 21.99 / 21.96 | 0 / 0 | — |
| pinned bulk | Prefix | 656.72 | 2.903 | 1.016 / 0.375 | 0.887 / 0.643 | — | — | 21.96 / 21.85 | 0 / 0 | -0.77% / +0.43% |
| pinned mixed | Full | 616.52 | 3.052 | 1.053 / 0.385 | 0.916 / 0.655 | 1.191 / 3.100 | 251–549 | 22.02 / 21.98 | 0 / 0 | — |
| pinned mixed | Prefix | 660.15 | 2.873 | 1.030 / 0.366 | 0.863 / 0.642 | 0.971 / 2.550 | 349–579 | 21.84 / 21.89 | 0 / 0 | +1.59% / -1.27% / -4.21% |

- The two loss runs had 14 matched pairs. Median paired changes were +1.77% throughput, −2.53% CPU (9 wins, IQR −5.96 to +1.06%) and −2.77% p99 (8 wins, IQR −9.86 to +6.48%). CPU changed sign in the repeat. The first run flagged late ACKs/MiB (+7.44%), the repeat did not. Across both runs, loss declarations changed −1.38%, late ACKs −1.61% and client/server RSS −0.36% / +0.31%. These longer transfers did not reproduce the earlier LinuxKit tail or RSS spikes. This doesn't rule them out on that platform.
- The 80 ms run had no report flags. Independent p99 medians increased from 92.141 to 116.840 ms, while matched p99 moved −0.11% (IQR −1.17 to +17.85%). Those statistics answer different questions. The large upper tail limits what can be inferred from seven pairs.
- Direct flagged mixed p99 (+8.61%). Control flagged bulk throughput (−8.32%), bulk CPU (+7.94%) and mixed p50 (+7.95%), while mixed p99 moved −38.14%. The 14 pinned pairs for each workload raised no flags. Pinned bulk CPU changed +0.43%, mixed CPU −1.27% and mixed p99 −4.21% (7 of 14 better, IQR −16.69 to +42.31%). Neither peer declared losses in any direct trial, so these controls cannot measure savings from skipping live records. All 154 timed trials had zero UDP receive-buffer errors.

**Decision — restore the early exit at `7ed121c3` on the performance branch.** A drain now inspects at most one live record plus those it removes. This resolves the scaling failure at `c79ee6a1` and cuts measured loss-history checks by 93.94% on the diagnostic transfers below. The paired data do not establish a repeatable end-to-end speedup or guarantee p99 parity. The receiver window, ACK scheduling, loss thresholds and congestion control are unchanged.

Linux verification on Boat passed the locked workspace suite (501 passed, six ignored), formatting and strict Clippy. The separate locked protocol library run with `PROPTEST_CASES=4096` passed 426 with two ignored, including the comparison against full retention after randomized insertions, late ACKs and expiration, plus the deterministic scaling test. All 19 Python report tests passed. No new macOS or Windows run. The VM was deleted after archiving results locally under ignored `target/boat-loss/`.

### Boat reproduction

Use a fresh default Ubuntu VM and the guest-local image requirements in [the benchmark guide](docs/congestion.md#compare-against-tcp-away-from-loopback). The Boat workspace copy was verified against Git tree `3e27c6268d8cfbfebb780c87b6e4885c9e48cd82`. Export the patch from the source repository before copying to the sandbox, as the workspace transfer excludes commit history. Start from that tree with the patch outside the checkout and `$image` set to the local Docker image.

```sh
export CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 RUSTC_WRAPPER="$(command -v sccache || true)"
cargo build --locked --release -p bench --bin transport
cp target/release/transport ../base
# Produced with git diff c66901cb f287fd11 -- quinn-proto/src/connection
git apply ../expiry.patch
cargo build --locked --release -p bench --bin transport
cp target/release/transport ../prefix
boat_pair() {
  name=$1
  shift
  python3 -B bench/veth_matrix.py "$image" ../base --candidate ../prefix --arms v1 \
    --rounds 7 --seed "$seed" "$@" > "$name.jsonl" || return
  python3 -B bench/veth_report.py "$name.jsonl" --min-probes 100 --tolerance-percent 5
}
seed=19171
boat_pair loss --delay 10 --loss 1 --tcp-max-mib 32 --mib 512 --mixed-only
boat_pair direct --gro --mib 512 --mixed
boat_pair wan --delay 40 --gro --tcp-max-mib 32 --mib 1024 --mixed-only
seed=25819
boat_pair repeat --delay 10 --loss 1 --tcp-max-mib 32 --mib 512 --mixed-only
boat_pair control --gro --mib 512 --mixed
# For the scheduling control only, use a disposable harness copy on Ubuntu.
sed '/^def worker(command):/a\    import os\n    os.sched_setaffinity(0, {1 if command[1]=="server" else 2})' bench/veth_matrix.py >../pinned.py
python3 -B ../pinned.py "$image" ../base --candidate ../prefix --arms v1 \
  --rounds 14 --seed 32551 --gro --mib 512 --mixed > pinned.jsonl
python3 -B bench/veth_report.py pinned.jsonl --rounds 14 --min-probes 100 --tolerance-percent 5
```

As documented in the guide, the report exits 1 on a metric flag. Check the flagged metrics before interpreting a run. A separate instrumented build counted the map size before each expiration check, counted actual predicate evaluations, and asserted after every drain that no expired record survived. With the same loss settings and three measured transfers (shuffle seed 569), full inspection would have visited 2,580,276 records across both peers. The prefix walk visited 156,349 (−93.94%, 16.50× fewer checks). The three server histories peaked at 61, 94 and 55 entries. The extra assertions and counters were excluded from timed builds.

## 2026-12-13 — HTTP/3 interoperability and Rust stack comparison on Boat

**Scope.** The four clients (Quinn + h3, Cloudflare Tokio, Cloudflare CLI and Google CLI) each downloaded the exact 1,048,613-byte body from all three servers (Quinn + h3, Cloudflare Tokio and Google CLI). All 12 combinations passed. Across the three separate benchmark series, 385 timed transfers and 55 warmups finished. Keep Quinn for now. Cloudflare Tokio is a credible alternative for the sender. Its HTTP/3 advantage at 80 ms was consistent with Cubic, while the direction of the CPU difference changed between the two BBRv2 runs. The standalone Google CLI does not set a speed ceiling.

- Quinn `ad7f3c8e` (tree `cbc91c753201332617d557923a0870f5a1d1098f`) with [Hyperium h3](https://github.com/hyperium/h3/tree/059daa9706a43fed7d2d940b5c64403d0a19eb03) and its adapter pointed at this local Quinn 0.12. [Cloudflare quiche](https://github.com/cloudflare/quiche/tree/5a6e572a79311a957ec18efa2746a3fe0867b710) 0.30.1 and tokio-quiche 0.23.0 match the new `quiche-rs` checkout. [Google QUICHE](https://github.com/google/quiche/tree/0687d6457df802a2f33f9aabc289471421f50e3f) is a different C++ implementation. Both `quiche` and `google-quiche` local checkouts point to Google, at different commits.
- The application protocol here is HTTP/3. We have no Riser stream benchmark or physical WAN result from this comparison. The numbers cover the complete example stacks, including the TLS provider, event loop, file handling, packet I/O and controllers. Riser would need its own integration with [ApplicationOverQuic](https://github.com/cloudflare/quiche/blob/5a6e572a79311a957ec18efa2746a3fe0867b710/tokio-quiche/src/quic/connection/mod.rs#L787) or a lower-level event loop.
- One default Boat VM, four AMD EPYC vCPUs, 8 GB, Linux 7.0.0-44-generic. Client and server pinned to vCPUs 2 and 1, each in a network namespace connected over 1,500 B veth links through a third namespace. No compiles during timing. Direct is routed with no added delay, 128 MiB. WAN is 64 MiB, 40 ms each way. Loss is 16 MiB, 10 ms and independent 1% netem loss each way, endpoint offloads disabled. Direct and WAN enabled endpoint GRO and UDP segmentation. The router had GRO/GSO/TSO off. Ping checks gave 0.068 / 80.124 / 20.099 ms average RTT respectively. Kernel random loss is not paired by seed.
- Rust endpoints used release builds, a 1,350 B maximum UDP payload, one connection per GET, no Retry, requested 4 MiB client SO_RCVBUF, initial client stream/connection credit 8/16 MiB. The Quinn client verifies the ephemeral fixture CA. The Cloudflare clients disable certificate verification on the isolated network. Single-threaded Tokio peers use the same file contents and verify status 200, exact byte count, every byte and FIN. Cloudflare's separate CLI was also checked against Quinn in both directions. Smoke body length 1,048,613 B. This checks one GET per connection. It does not certify migration, 0-RTT, datagrams or general interoperability.
- Each matrix discarded one randomized block and used seven shuffled blocks (Python random seed 569). The client timer runs from connection initiation to verified EOF. CPU and peak RSS use Linux wait4 over the whole peer processes including launch, excluding the harness. RSS includes the server reading the whole file. The duration of server shutdown is excluded from throughput. Per-peer user and system columns are ms/MiB. Independent medians need not add up. Last columns use median within-block percentage changes against Quinn Cubic or Quinn model v2 for BBRv2. Higher throughput and lower CPU are favorable.
- Arm names give the server. `q` is Quinn, `tq` is Cloudflare Tokio and `cf` is the Cloudflare CLI. The default client is Quinn. A `t:` prefix switches the client to Cloudflare Tokio. `q-v1` and `q-v2` are the fork's model controllers with IW10. [Cloudflare maps bbr and bbr2 to BBRv2](https://github.com/cloudflare/quiche/blob/5a6e572a79311a957ec18efa2746a3fe0867b710/quiche/src/recovery/mod.rs#L434-L442).
- Excluded an earlier pass with 212,992 B default client socket buffers. It finished 72 direct trials, then showed receive-queue drops during the 80 ms warmup. The first Tokio-to-Tokio warmup took 23.21 seconds. We stopped during warmup, increased both clients' receive buffers and added per-trial UDP RcvbufErrors deltas. This was a setup correction. No paired effect size is attributed to the buffer change.

| Path | Arm | MiB/s | ms/MiB | C user | C sys | S user | S sys | C RSS MiB | S RSS MiB | Δ speed | Δ CPU |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| direct | cf-cubic | 277.56 | 6.159 | 1.951 | 0.586 | 1.679 | 1.888 | 10.76 | 146.22 | -14.71% | 21.87% |
| direct | q-cubic | 337.64 | 4.882 | 1.642 | 0.426 | 1.183 | 1.632 | 16.93 | 146.19 | — | — |
| direct | q-v1 | 296.98 | 5.624 | 1.844 | 0.495 | 1.320 | 1.982 | 10.76 | 145.13 | — | — |
| direct | q-v2 | 294.56 | 5.710 | 1.867 | 0.471 | 1.302 | 2.154 | 10.75 | 145.84 | — | — |
| direct | t:q-cubic | 298.23 | 5.594 | 2.107 | 0.368 | 1.228 | 1.903 | 15.80 | 146.91 | -11.27% | 9.80% |
| direct | t:tq-bbr2 | 328.13 | 5.281 | 1.882 | 0.352 | 1.528 | 1.361 | 10.76 | 136.07 | 15.00% | -8.97% |
| direct | t:tq-cubic | 292.19 | 5.935 | 2.048 | 0.401 | 1.446 | 1.890 | 16.66 | 138.35 | -13.28% | 21.56% |
| direct | tq-bbr2 | 333.62 | 5.048 | 1.836 | 0.334 | 1.745 | 1.328 | 10.76 | 136.05 | 15.11% | -8.62% |
| direct | tq-cubic | 352.05 | 5.144 | 1.732 | 0.429 | 1.478 | 1.502 | 16.42 | 138.09 | 2.15% | 5.37% |
| wan | cf-cubic | 33.29 | 5.712 | 1.933 | 0.554 | 1.858 | 1.539 | 10.74 | 83.61 | -5.70% | -14.83% |
| wan | q-cubic | 35.30 | 7.043 | 2.131 | 0.901 | 1.761 | 2.206 | 10.73 | 81.12 | — | — |
| wan | q-v1 | 37.29 | 8.152 | 2.438 | 1.060 | 1.884 | 2.739 | 10.74 | 82.01 | — | — |
| wan | q-v2 | 37.75 | 7.399 | 2.267 | 1.029 | 1.875 | 2.429 | 10.73 | 81.59 | — | — |
| wan | t:q-cubic | 31.65 | 7.467 | 2.680 | 0.735 | 1.797 | 2.282 | 10.73 | 80.38 | -11.11% | 8.70% |
| wan | t:tq-bbr2 | 41.72 | 6.789 | 2.354 | 0.660 | 1.893 | 2.033 | 13.09 | 76.70 | 10.56% | -5.25% |
| wan | t:tq-cubic | 43.65 | 5.619 | 2.174 | 0.546 | 1.570 | 1.554 | 16.09 | 76.65 | 23.74% | -20.37% |
| wan | tq-bbr2 | 38.98 | 8.370 | 2.308 | 1.082 | 2.394 | 2.352 | 10.74 | 74.20 | 3.99% | 15.91% |
| wan | tq-cubic | 41.73 | 5.142 | 1.723 | 0.585 | 1.620 | 1.403 | 10.73 | 73.91 | 18.20% | -18.00% |
| loss | cf-cubic | 1.25 | 21.508 | 6.205 | 3.706 | 5.773 | 5.827 | 10.67 | 30.58 | 67.14% | -59.25% |
| loss | q-cubic | 0.75 | 58.954 | 17.183 | 11.112 | 16.031 | 14.408 | 10.67 | 31.60 | — | — |
| loss | q-v1 | 39.75 | 11.250 | 2.486 | 2.266 | 2.303 | 4.156 | 15.38 | 32.34 | — | — |
| loss | q-v2 | 37.64 | 11.787 | 2.433 | 2.336 | 1.973 | 4.619 | 15.23 | 32.40 | — | — |
| loss | t:q-cubic | 0.81 | 60.454 | 21.586 | 10.515 | 14.897 | 14.904 | 10.67 | 31.64 | 4.28% | 5.54% |
| loss | t:tq-bbr2 | 44.11 | 10.889 | 3.376 | 1.837 | 2.455 | 3.264 | 14.12 | 25.47 | 13.33% | -3.68% |
| loss | t:tq-cubic | 1.13 | 29.532 | 8.971 | 4.419 | 8.284 | 7.555 | 10.67 | 23.91 | 51.67% | -49.10% |
| loss | tq-bbr2 | 47.70 | 11.242 | 2.429 | 1.923 | 2.650 | 3.676 | 15.63 | 25.06 | 20.87% | -0.55% |
| loss | tq-cubic | 1.09 | 24.900 | 5.819 | 4.631 | 7.591 | 6.255 | 10.67 | 23.91 | 39.47% | -57.76% |

### Rust results

All 189 measured transfers finished, plus 27 warmups. Cold-start bulk only. Across the seven paired 80 ms samples, switching both peers from Quinn Cubic to Cloudflare Tokio Cubic increased speed 23.74% and reduced CPU 20.37% (seven CPU wins). Switching just the server gave +18.20% and −18.00% (seven CPU wins). Switching just the client gave −11.11% and +8.70%. With the same Quinn client, Cloudflare's CLI and Tokio servers also differed (33.29 versus 41.73 MiB/s). A CLI alone is a poor proxy for the Tokio implementation.

Cloudflare Tokio BBRv2 against Quinn model v2 at both ends gave +10.56% speed and −5.25% CPU at 80 ms (four CPU wins). With the Quinn client held constant, Cloudflare BBRv2 raised CPU 15.91% there (one CPU win). On the 1% path it delivered 47.70 MiB/s to Quinn, the highest independent median, but paired CPU changed only −0.55% (four wins). The complete Cloudflare stack gained 13.33% speed at 3.68% lower CPU on that path. Controller selection greatly outweighed the library difference under loss. The 16 MiB test is shorter than the earlier 64 MiB BBR tests and has a different RTT.

No client reported a receive-buffer drop in this matrix. The Cloudflare Tokio Cubic server reported 2,706 receive-buffer drops across seven direct trials and 68 in one 80 ms trial, excluding warmups. No such errors in the loss matrix. The router reported no drops at 80 ms and 10,224 across both directions in the loss simulation including warmup. Socket drops and netem drops have different causes. The absolute medians and matched effects in the unshaped runs varied between runs. For context, guest CPU steal accounted for about 4.5% of aggregate CPU time in the first sized direct run and 0.4% in the repeat. The Cloudflare Tokio server is a useful baseline for a raw-stream follow-up. This HTTP/3 comparison cannot justify changing Riser's transport or establish mixed-stream p99 or a throughput ceiling.

A platform difference also surfaced in the [Windows Tokio receive code](https://github.com/cloudflare/quiche/blob/5a6e572a79311a957ec18efa2746a3fe0867b710/tokio-quiche/src/quic/router/windows.rs#L29-L47). It cites Quinn #2041, accepts short final segments, drops unidentifiable oversized receives and attempts to turn off URO after three such events. Merged packets small enough to fit the single-datagram limit can evade that heuristic. This is source inspection only.

### Repeat with both Rust peer buffers sized and Google included

Both Rust servers now also request a 4 MiB receive buffer. These are new randomized blocks. The second matrix is not paired against the first. All 154 measured transfers completed, plus 22 warmups. Neither peer reported receive-buffer errors. The `g` prefix on a path identifies this repeat. The Google standalone server uses its defaults, a different TLS stack from Quinn, dynamic 1 KiB response chunks instead of a file read, and the [single-packet writer](https://github.com/google/quiche/blob/0687d6457df802a2f33f9aabc289471421f50e3f/quiche/quic/tools/quic_server.cc#L145-L147). We built the standalone binaries using Clang, Bazel 8.2.1 `-c opt --copt=-O1`. Linker selection reverted to the Bazel default after GNU bfd rejected --start-lib. Google client → Quinn, Quinn → Google and Cloudflare Tokio → Google all passed the byte check with 1,048,613 B. Google client verification of the ephemeral certificate was disabled. All Google timing uses the Quinn client. The Google toy server is not representative of Chromium or an optimized production deployment.

- At 80 ms, Cloudflare Tokio Cubic saved CPU against Quinn Cubic in seven of seven paired transfers with either client. A server-only swap gave +17.90% throughput and −16.20% combined CPU, while switching both ends gave +23.56% and −19.05%. Both changes were consistent with the first matrix. On the direct link the full-stack swap instead gave −5.66% speed and +11.09% CPU.
- At 80 ms the full Cloudflare BBRv2 stack versus Quinn model v2 was 9.77% faster but used 1.68% more CPU. Switching only the sender increased combined CPU by 13.56% in the paired median, with no CPU wins in seven pairs. The corresponding sender-only change on the 1% loss path was +22.29% throughput with −3.66% CPU (four CPU wins). The speed improvement was more consistent than the CPU improvement.
- Before choosing a library for Riser, separate sender batching, ACK load and pacing using its raw stream protocol. This is a higher priority than switching libraries on the basis of HTTP/3 throughput alone. Neither mixed latency nor TCP was measured in these runs.

| Path | Arm | MiB/s | ms/MiB | C user | C sys | S user | S sys | C RSS MiB | S RSS MiB | Δ speed | Δ CPU |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| gdirect | google | 59.62 | 27.382 | 5.562 | 5.044 | 10.738 | 5.743 | 10.75 | 10.75 | -85.59% | 601.40% |
| gdirect | q-cubic | 403.60 | 3.983 | 1.416 | 0.293 | 1.050 | 1.207 | 17.01 | 145.15 | — | — |
| gdirect | q-v2 | 394.94 | 4.235 | 1.305 | 0.359 | 1.076 | 1.271 | 10.76 | 145.25 | — | — |
| gdirect | t:q-cubic | 376.29 | 4.431 | 1.643 | 0.243 | 1.053 | 1.303 | 16.51 | 146.75 | -9.79% | 9.41% |
| gdirect | t:tq-bbr2 | 372.62 | 4.575 | 1.513 | 0.301 | 1.320 | 1.145 | 10.75 | 136.24 | 3.49% | 1.10% |
| gdirect | t:tq-cubic | 365.71 | 4.691 | 1.716 | 0.268 | 1.263 | 1.319 | 16.18 | 138.46 | -5.66% | 11.09% |
| gdirect | tq-bbr2 | 427.18 | 3.965 | 1.408 | 0.296 | 1.305 | 1.076 | 10.75 | 136.08 | 6.02% | -3.92% |
| gdirect | tq-cubic | 375.02 | 4.727 | 1.515 | 0.331 | 1.261 | 1.364 | 16.79 | 137.92 | -9.82% | 12.20% |
| gwan | google | 23.16 | 40.785 | 4.590 | 3.752 | 20.004 | 11.020 | 10.75 | 11.27 | -35.33% | 653.44% |
| gwan | q-cubic | 35.82 | 5.391 | 1.736 | 0.540 | 1.469 | 1.692 | 10.75 | 81.86 | — | — |
| gwan | q-v1 | 38.26 | 5.360 | 1.736 | 0.599 | 1.312 | 1.738 | 10.75 | 81.86 | — | — |
| gwan | q-v2 | 38.46 | 5.313 | 1.703 | 0.619 | 1.384 | 1.682 | 10.75 | 82.61 | — | — |
| gwan | t:tq-bbr2 | 42.28 | 5.391 | 1.756 | 0.511 | 1.600 | 1.574 | 12.05 | 76.81 | 9.77% | 1.68% |
| gwan | t:tq-cubic | 44.25 | 4.350 | 1.641 | 0.394 | 1.162 | 1.178 | 16.68 | 76.68 | 23.56% | -19.05% |
| gwan | tq-bbr2 | 39.96 | 5.860 | 1.771 | 0.638 | 1.729 | 1.816 | 10.75 | 74.25 | 3.29% | 13.56% |
| gwan | tq-cubic | 42.30 | 4.549 | 1.503 | 0.512 | 1.378 | 1.179 | 10.76 | 73.96 | 17.90% | -16.20% |
| gloss | google | 1.55 | 53.150 | 13.629 | 8.954 | 19.765 | 11.337 | 10.76 | 10.76 | 95.71% | 6.65% |
| gloss | q-cubic | 0.79 | 51.462 | 15.605 | 7.675 | 12.481 | 12.310 | 10.75 | 31.60 | — | — |
| gloss | q-v1 | 38.95 | 9.682 | 2.203 | 2.202 | 1.917 | 3.467 | 15.49 | 32.39 | — | — |
| gloss | q-v2 | 38.34 | 10.344 | 2.330 | 2.128 | 1.943 | 3.777 | 15.36 | 32.34 | — | — |
| gloss | t:tq-bbr2 | 45.24 | 9.556 | 2.823 | 1.774 | 2.302 | 2.798 | 13.98 | 25.34 | 17.63% | -4.89% |
| gloss | tq-bbr2 | 45.31 | 9.679 | 2.209 | 1.899 | 2.253 | 3.157 | 17.41 | 25.98 | 22.29% | -3.66% |

### Isolating the Google packet writer

The standalone server has a separate Linux batch writer available in its source tree. In a disposable copy we linked `linux_only_srcs` and `linux_only_hdrs` into the `io_tool_support` Bazel target and switched [CreateWriter](https://github.com/google/quiche/blob/0687d6457df802a2f33f9aabc289471421f50e3f/quiche/quic/tools/quic_server.cc#L145-L147) to [QuicGsoBatchWriter](https://github.com/google/quiche/blob/0687d6457df802a2f33f9aabc289471421f50e3f/quiche/quic/core/batch_writer/quic_gso_batch_writer.cc). We preserved the original binary and used the same client, compiler options and response generation. In the table, `google` is stock and `gso` is this variant. The last two columns compare with Quinn Cubic within each block. The next paragraph instead compares Google directly against itself. No socket drops in 42 timed transfers and six warmups.

| Path | Arm | MiB/s | ms/MiB | C user | C sys | S user | S sys | C RSS MiB | S RSS MiB | Δ speed | Δ CPU |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| xdirect | google | 61.44 | 25.140 | 4.961 | 3.955 | 9.461 | 4.975 | 10.62 | 10.62 | -86.05% | 597.98% |
| xdirect | gso | 219.35 | 6.759 | 1.652 | 0.425 | 4.049 | 0.461 | 10.62 | 11.29 | -53.75% | 89.06% |
| xdirect | q-cubic | 450.03 | 3.593 | 1.226 | 0.242 | 0.893 | 1.079 | 17.37 | 146.15 | — | — |
| xwan | google | 21.15 | 47.098 | 5.838 | 4.492 | 24.708 | 12.069 | 10.75 | 11.34 | -41.05% | 648.19% |
| xwan | gso | 25.48 | 14.440 | 2.792 | 1.199 | 8.623 | 1.560 | 10.74 | 11.37 | -28.78% | 125.72% |
| xwan | q-cubic | 35.75 | 6.251 | 2.016 | 0.686 | 1.532 | 1.969 | 10.74 | 81.15 | — | — |

On the direct path GSO increased paired speed 227.34% and reduced paired combined CPU 72.89%. The median number of datagrams **sent by the unchanged Quinn client** fell from 57,372 to 3,874 and its voluntary context switches fell from 58,755 to 3,078. At 80 ms the paired changes were +20.77% speed and −69.41% CPU. Client datagrams fell from 22,133 to 3,123. These counts include more than ACKs. CPU improved in all seven pairs on each path. This isolates a benefit from using Google's batch writer in this application. It cannot predict the effect of increasing Quinn's already enabled GSO batching limit.

### Reproduction and limitations

The local ignored directory `target/quiche-interop/` has replay instructions, generated lockfiles, harness sources and patches, per-trial JSONL, SHA-256 manifests, reports with IQR, and qdisc counters. It contains no TLS keys. The first run used `rust4.sh`, the repeat used `gtest.sh`, and the isolated writer comparison used `fastgso.sh` and `gsotest.sh`. The checks use `matrix4.py` and `gm.py` with independent peer processes. In the Cloudflare Tokio client rows, zero-valued datagram fields are uncollected. The Google CLI parser was corrected to inspect the response rather than the empty request before the final interoperability pass. The Boat VM was deleted. No changes to the local reference checkouts, no laptop compilation or timing, and no production changes in this experiment.

## 2026-12-13 — Isolating the Cloudflare sender advantage

We held the receiver at Riser's pinned Quinn revision `04091842b015ada926fbd7740fa80cf50b8afb5f`. The 80 ms gap survived removing HTTP/3. The clean CUBIC sender spent the measured transfer growing in slow start. Changing the congestion avoidance curve would miss that path.

### Reproduction and interpretation

- Default Boat VM, four AMD EPYC vCPUs, Linux 7.0.0-44-generic, Rust 1.97.1. Fresh server and client processes on CPUs 1 and 2 with a separate forwarding namespace. No builds during timed blocks. This measures **emulated delay on one host**. No physical WAN or Riser app result.
- Same [Hyperium h3 revision](https://github.com/hyperium/h3/tree/059daa9706a43fed7d2d940b5c64403d0a19eb03) and [Cloudflare revision](https://github.com/cloudflare/quiche/tree/5a6e572a79311a957ec18efa2746a3fe0867b710) as the earlier comparison. Quinn uses rustls/ring. Only the comparison executable uses Cloudflare's crypto dependencies. Both endpoints used a 4 MiB receive-buffer request. Receiver advertised 8 MiB stream and 16 MiB connection credit. IW10, 1,350-byte UDP payload ceiling, 1,500-byte veth MTU. No ACK_FREQUENCY tuning.
- `wan` sends 64 MiB with a 40 ms netem delay each way. `loss` sends 16 MiB with 10 ms and independent 1% netem loss each way. Router GRO/GSO/TSO disabled. Endpoint GRO/GSO/UDP segmentation enabled for clean paths and disabled for loss. Netem drops are random, so pairing controls order and conditions, not the precise dropped packets.
- `h3` reads a file into memory and returns one HTTP/3 response. The H3 Quinn adapter calls `poll_write` on a slice. `raw` exchanges a big-endian u64 byte count and the file over one bidirectional QUIC stream with custom ALPN. Cloudflare uses a small `ApplicationOverQuic` implementation with `stream_send_zc`. Quinn uses `write_chunk` on one large Bytes. All clients verify every byte through FIN. Latency starts before connect. CPU includes process costs via wait4. Peak RSS is per process. `mix` runs raw Quinn plus high-priority one-byte replies on separate bidi streams every 5 ms, reporting per-run percentiles of completed probes. Direct controls send 128 MiB. Short direct runs have few probes and include blocking file loads, so their p99 is close to the maximum.
- We excluded the warm-up block and retained seven shuffled blocks (Python seed 569). Medians are independent, including the median of paired percent changes. CPU per MiB is the sum of both processes' user and system seconds divided by verified MiB, multiplied by 1000. Client TX counts include flow control and handshake traffic. They are not ACK-frame counts.

### What drove the difference

- Separate diagnostic runs interposed the server's UDP calls and epoll_wait, and sampled Quinn stats every 20 ms. At 80 ms, the original Quinn CUBIC transfer reached a 29,574,995-byte sampled congestion window with zero reported losses and zero congestion events. By the last snapshot it had received 1,339 ACK frames. At 1350 bytes, the observed mean estimated segments per send were **9.46 Quinn vs 9.90 Cloudflare**, with 5,392 vs 5,159 sends, 2,037 vs 1,766 receive calls and **1,833 vs 480 epoll_wait calls**. These are cumulative snapshots, including empty receives and the instrumented timer. They show more frequent work, not a syscall-by-syscall attribution of kernel CPU.
- [Cloudflare's legacy recovery](https://github.com/cloudflare/quiche/blob/5a6e572a79311a957ec18efa2746a3fe0867b710/quiche/src/recovery/congestion/recovery.rs) returns the current send time and an immediate release. CUBIC's send quantum starts at the initial window. Enabling pacing on the Tokio socket does not turn that into a paced CUBIC ramp. Quinn used the generic 1.25 windows/RTT bucket. In the diagnostic run, disabling Quinn pacing reduced epoll_wait calls to 587 and moved the 16 MiB send mark from 1,212 to 1,017 ms. Increasing only its GSO limit did not eliminate the gaps. Unpaced sending was excluded from production.
- Both CUBIC implementations use C = 0.4 and beta = 0.7. Quinn adds delivered bytes during slow start unless application limited or in recovery. [Cloudflare CUBIC](https://github.com/cloudflare/quiche/blob/5a6e572a79311a957ec18efa2746a3fe0867b710/quiche/src/recovery/congestion/cubic.rs) accumulates MSS-sized increments, with HyStart++ conservative slow start and PRR recovery support. In avoidance both anchor K to the window deficit. Quinn estimates Reno growth from elapsed RTTs. Cloudflare updates the friendly estimate with ACKed bytes and clips its cubic target. Both use packet/time loss detection. No evidence tied these recovery or avoidance differences to the clean ramp.
- Transmission repeatedly flattened at about **9.8 MiB on the wire**. The default 10,000,000-byte send budget charges an entire application allocation until the last byte is cumulatively ACKed. A blocked writer therefore cannot use the acknowledged prefix of a giant write. A 1 MiB regression test on the baseline showed **zero writable bytes after closing a gap through 512 KiB**. Independent 256 KiB copies release 512 KiB at that point. In the raw diagnostic, replacing a single large Bytes with 64 KiB application chunks moved the 16 MiB mark to 1,161 ms. Raising only the send budget to 20 MiB moved it to 1,134 ms. Neither workaround changes the peer's credit. We kept the default memory budget and left caller-owned Bytes intact. Applications feeding `write_chunk` should use bounded chunks if they need prompt credit return.
- [Cloudflare BBRv2](https://github.com/cloudflare/quiche/blob/5a6e572a79311a957ec18efa2746a3fe0867b710/quiche/src/recovery/gcongestion/bbr2.rs) uses 2.773 startup gain with a first-ACK window/RTT seed multiplied by gain, and permits a ten-packet initial burst. Model V2 uses 2.885 with a 0.99 margin on the measured rate and a one-window/RTT seed floor. Both use three stagnant rounds, 25% growth, an eight-event startup loss gate, inverse 2.885 drain, and ProbeBW gains 1.25/0.90. Cloudflare's startup loss exit sets inflight_hi from BDP with optional max-delivered protection. Quinn uses 70% of the smaller of BDP and cwnd with a max-delivered floor, and a separate recovery window. The diagnostic 80 ms BBRv2 server actually sent **smaller** batches on Cloudflare (6.79 vs 9.28), with 1,499 vs 2,082 epoll_wait calls. These short tests do not isolate steady ProbeBW behavior or justify copying the loss model.

### Paired evidence

All CPU columns are ms/MiB. RSS is MiB. The paired changes and wins use the original Quinn sender for the same congestion controller as reference. The Cloudflare rows change **only** the sender. An earlier comparison's 1.178 ms/MiB server kernel figure used two Cloudflare peers. Its fixed-Quinn-client figure was 1.179. For BBRv2, that earlier clean +9.77% result also changed both peers. The fixed-client comparison was +3.29%.

- `orig` is the Riser pin. `tq` is tokio-quiche. `first` is production code through `1024456f`, before the short-path timer guard and V2 loss credit. `block` applies only the independent allocations from `8cea40c5`. `pace` applies only `a30e0770`. `batch` applies only `1024456f` to the pin. Original CUBIC uses the generic bucket, so `batch:cubic` alone exercises the driver cap.
- Both tests from `ecf38167` failed on the pin and passed after the corresponding fixes. CUBIC now requests two windows per RTT after the first eligible ACK during initial growth, returning to generic pacing after congestion. The driver on Linux and Android permits up to 48 already-eligible datagrams when minimum RTT is at least 20 ms. The platform and 65,507-byte ceilings still apply. The task yields after 20 datagrams or after finishing its current batch, so a poll may now process more than 20. No waiting to fill a GSO send.
- With a direct pacing rate of at least ten MTUs/ms and no explicit path rate cap, the timer quantum grew from one to two ms. The first matrix included short paths. Direct BBRv2 mixed speed dipped 1.62% and CPU rose 3.24% paired. Commit `b0af4e3e` restricts the longer timer quantum to paths with at least ten such intervals per minimum RTT.
- There were 182 measured transfers and 26 warm-ups in this first matrix. All returned the requested bytes with zero kernel receive-buffer errors. The 80 ms CUBIC speed improvement held for HTTP/3 and raw in all seven pairs each. BBRv2 was mixed. HTTP/3 CPU rose 9.51% paired at 80 ms, and raw speed slipped 0.89%. We did not treat those results as general BBRv2 wins.

| Case | Server | MiB/s | CPU | Client u/k | Server u/k | Client/server RSS | Client TX | Server voluntary switches | p50/p99 ms | Δ speed / CPU / p99 | Speed/CPU wins |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| wan h3 | first:cubic | 41.205 | 3.988 | 1.310/0.523 | 1.102/1.117 | 10.36/79.40 | 927 | 909 | — | 13.59% / -13.02% | 7/5 |
| wan h3 | first:v2 | 40.533 | 4.085 | 1.361/0.423 | 1.145/1.221 | 10.36/80.02 | 962 | 989 | — | 3.87% / 9.51% | 6/3 |
| wan h3 | orig:cubic | 36.273 | 4.491 | 1.370/0.561 | 1.346/1.258 | 10.36/81.18 | 1505 | 1123 | — | — | — |
| wan h3 | orig:v2 | 39.024 | 3.982 | 1.216/0.444 | 1.129/1.121 | 10.36/83.12 | 1768 | 1216 | — | — | — |
| wan h3 | tq:bbr2 | 40.243 | 4.206 | 1.224/0.511 | 1.403/1.068 | 10.36/74.46 | 1901 | 1047 | — | 3.38% / 9.62% | 7/3 |
| wan h3 | tq:cubic | 42.786 | 3.194 | 1.000/0.348 | 0.929/0.878 | 10.59/74.19 | 1339 | 321 | — | 17.55% / -30.68% | 7/7 |
| loss h3 | first:v2 | 42.411 | 8.201 | 1.695/1.715 | 1.348/3.365 | 15.22/31.14 | 583 | 338 | — | 3.75% / -11.20% | 6/5 |
| loss h3 | orig:v2 | 40.738 | 8.831 | 2.152/1.495 | 1.924/3.391 | 15.21/32.45 | 889 | 606 | — | — | — |
| loss h3 | tq:bbr2 | 47.400 | 8.080 | 1.977/1.633 | 2.289/2.559 | 15.59/26.30 | 916 | 366 | — | 16.02% / -1.66% | 7/5 |
| wan raw | first:cubic | 39.800 | 2.811 | 0.987/0.331 | 0.809/0.713 | 10.32/71.09 | 978 | 911 | — | 9.28% / -13.17% | 7/5 |
| wan raw | first:v2 | 39.383 | 3.226 | 1.098/0.332 | 0.922/0.852 | 10.32/71.51 | 985 | 985 | — | -0.89% / -3.39% | 1/5 |
| wan raw | orig:cubic | 36.422 | 3.286 | 1.076/0.397 | 0.911/0.834 | 10.32/71.03 | 1686 | 1287 | — | — | — |
| wan raw | orig:v2 | 39.666 | 3.191 | 0.965/0.418 | 0.807/0.939 | 10.32/71.44 | 1860 | 1267 | — | — | — |
| wan raw | tq:bbr2 | 39.743 | 4.252 | 1.291/0.509 | 1.321/1.068 | 10.32/74.29 | 2878 | 1847 | — | 0.19% / 33.97% | 5/0 |
| wan raw | tq:cubic | 42.994 | 2.888 | 0.814/0.403 | 0.871/0.704 | 10.33/74.11 | 1829 | 471 | — | 17.58% / -17.29% | 7/6 |
| loss raw | first:v2 | 41.469 | 4.756 | 1.182/0.872 | 1.137/1.425 | 15.10/23.13 | 606 | 452 | — | -0.07% / -3.40% | 3/5 |
| loss raw | orig:v2 | 42.340 | 4.692 | 1.236/1.033 | 1.075/1.543 | 15.19/23.09 | 941 | 654 | — | — | — |
| loss raw | tq:bbr2 | 49.050 | 5.328 | 1.242/0.959 | 1.390/1.573 | 17.75/26.21 | 886 | 454 | — | 13.54% / 17.79% | 7/1 |
| wan mix | first:cubic | 40.101 | 3.580 | 1.199/0.558 | 0.989/0.764 | 10.37/71.08 | 1395 | 1236 | 81.199/116.563 | 7.69% / -16.79% / -31.80% | 7/6 |
| wan mix | first:v2 | 39.695 | 3.403 | 1.141/0.518 | 0.966/0.785 | 10.37/71.57 | 1446 | 1238 | 81.135/145.241 | 0.11% / -14.77% / -1.57% | 5/7 |
| wan mix | orig:cubic | 37.290 | 3.571 | 1.231/0.552 | 1.034/0.940 | 10.37/71.00 | 2192 | 1535 | 80.919/179.038 | — | — |
| wan mix | orig:v2 | 39.655 | 3.692 | 1.286/0.620 | 1.040/0.995 | 10.37/71.69 | 2335 | 1564 | 81.047/147.555 | — | — |
| direct mix | first:cubic | 858.737 | 1.980 | 0.712/0.157 | 0.553/0.567 | 17.48/134.98 | 957 | 122 | 5.631/36.659 | 3.56% / 0.53% / -0.39% | 5/3 |
| direct mix | first:v2 | 882.914 | 1.970 | 0.735/0.126 | 0.566/0.582 | 10.37/134.39 | 1896 | 197 | 0.359/35.717 | -1.62% / 3.24% / -2.91% | 2/2 |
| direct mix | orig:cubic | 829.198 | 1.981 | 0.737/0.136 | 0.526/0.568 | 17.46/134.93 | 844 | 163 | 5.628/39.043 | — | — |
| direct mix | orig:v2 | 888.069 | 1.947 | 0.697/0.139 | 0.544/0.583 | 10.37/134.25 | 1695 | 262 | 0.364/35.035 | — | — |

**Separate CUBIC ablation** used 35 measured transfers. Pacing alone (+8.24%) and storage alone (+5.00%) improved speed in every pair. Batching alone (-1.01%) did not account for the clean gap. It reduced client TX and sender voluntary switches. All three together yielded +14.28% paired speed. CPU varied considerably between blocks. Here the combined change's median CPU was higher despite a negative median paired change. The four CPU wins out of seven do not establish a consistent reduction.

| Case | Server | MiB/s | CPU | Client u/k | Server u/k | Client/server RSS | Client TX | Server voluntary switches | p50/p99 ms | Δ speed / CPU / p99 | Speed/CPU wins |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| wan h3 | batch:cubic | 35.929 | 4.628 | 1.549/0.574 | 1.281/1.264 | 10.36/80.69 | 976 | 987 | — | -1.01% / 4.16% | 3/3 |
| wan h3 | block:cubic | 37.981 | 4.726 | 1.467/0.518 | 1.246/1.494 | 10.36/79.54 | 1506 | 1255 | — | 5.00% / 2.40% | 7/3 |
| wan h3 | first:cubic | 41.117 | 5.436 | 1.665/0.566 | 1.448/1.507 | 10.36/79.44 | 895 | 836 | — | 14.28% / -8.92% | 7/4 |
| wan h3 | orig:cubic | 35.841 | 4.615 | 1.342/0.609 | 1.316/1.461 | 10.36/81.22 | 1593 | 1140 | — | — | — |
| wan h3 | pace:cubic | 38.669 | 5.998 | 1.554/0.924 | 1.473/1.657 | 10.36/81.10 | 1424 | 1015 | — | 8.24% / 7.09% | 7/3 |

**Separate BBRv2 recovery comparison** used 77 measured transfers. On loss Quinn bounded the effective window at the pre-loss window less lost bytes, with a packet-conservation floor. Even a small loss could hold the effective window nearly fixed for a full flight while the model continued to grow. `credit` adds the `140245da` recovery logic to `first`. Only V2 Startup returns up to one byte per newly acknowledged byte, subject to the existing model cap, when the current round has no CE and its losses are at most 2% of cwnd. The immediate loss debit, loss-exit gates, persistent reset and V1/V3 handling remain. The test covers low/high losses, zero credit, CE and version selection. We also tried holding partial pacing credit, a four-tick quantum and changing the initial rate seed. Those short screens did not justify shipping them.

| Case | Server | MiB/s | CPU | Client u/k | Server u/k | Client/server RSS | Client TX | Server voluntary switches | p50/p99 ms | Δ speed / CPU / p99 | Speed/CPU wins |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| loss h3 | credit:v2 | 44.343 | 9.857 | 2.623/1.737 | 2.185/3.185 | 17.87/31.34 | 544 | 278 | — | 15.33% / -2.07% | 6/4 |
| loss h3 | first:v2 | 43.028 | 9.431 | 1.886/1.711 | 1.684/3.413 | 15.39/31.29 | 563 | 276 | — | 7.01% / -14.33% | 6/5 |
| loss h3 | orig:v2 | 38.241 | 10.808 | 2.273/2.142 | 2.640/3.799 | 15.34/32.37 | 780 | 410 | — | — | — |
| loss h3 | tq:bbr2 | 44.324 | 10.695 | 2.440/2.147 | 2.433/3.145 | 17.63/25.98 | 832 | 295 | — | 12.00% / -4.55% | 6/5 |
| loss raw | credit:v2 | 45.131 | 8.919 | 1.974/2.322 | 1.581/3.042 | 15.38/23.15 | 544 | 399 | — | 8.93% / -9.12% | 6/5 |
| loss raw | first:v2 | 37.771 | 6.520 | 2.011/1.672 | 1.588/2.175 | 15.34/23.07 | 541 | 349 | — | -0.29% / -15.68% | 3/6 |
| loss raw | orig:v2 | 39.099 | 8.191 | 2.044/1.661 | 1.541/3.166 | 15.22/23.08 | 810 | 463 | — | — | — |
| loss raw | tq:bbr2 | 43.815 | 9.170 | 2.002/2.248 | 2.564/2.799 | 15.58/25.22 | 793 | 328 | — | 5.54% / 3.19% | 6/3 |
| loss mix | credit:v2 | 36.287 | 18.784 | 4.181/4.416 | 3.745/6.557 | 15.36/23.24 | 586 | 258 | 23.731/53.994 | 3.98% / -8.63% / -38.22% | 6/5 |
| loss mix | first:v2 | 35.498 | 17.956 | 3.968/3.885 | 2.837/6.304 | 15.47/23.17 | 610 | 263 | 24.159/66.160 | -0.57% / -15.36% / 3.91% | 3/5 |
| loss mix | orig:v2 | 35.265 | 17.315 | 4.277/4.917 | 3.390/6.237 | 15.47/23.09 | 651 | 249 | 23.720/81.227 | — | — |

On this block the recovery candidate reached 45.131 MiB/s in raw loss vs Cloudflare's 43.815. For HTTP/3, 44.343 vs 44.324 is effectively a tie. HTTP/3 client peak RSS rose from 15.34 to 17.87 MiB. In raw loss CPU, the candidate's independent median was higher than the pin despite five paired wins. Mixed p99 improved but median CPU also rose. Clock time and CPU varied across repeat runs on this shared VM. Compare within each matrix.

### Final sender on the same receiver

Production `fcc4c1b340d6ff3e1aea12dca5937248f14faaed` is `guard`. A sudden 100 to 10 Mb/s capacity reduction in the [seeded FIFO simulation](docs/congestion.md#tests) exposed a regression from 817 to 838 BBRv2 queue drops compared with the earlier recorded matrix. Requiring a positive delivery RTT at most 1.25 times the path minimum for extra recovery credit brought it back to **817 drops**, with the same 1.257 MiB/s. In the 4 MiB 1% loss simulation V2 improved from 3.689 to 4.228 MiB/s, with the same 51 random drops and 36 declared losses. Simulated clean CUBIC was 4.798 to 4.941 MiB/s, short 10.512 to 10.500 and loss 0.193 to 0.192. The critical new test checks the 25/26 ms boundary at a 20 ms minimum. This is a queue guard, not a reliable classifier of random loss.

The table compares seven new matched rounds per case. Changes in this table compare each sender with `orig`. CPU is combined ms/MiB, split columns use user/system ms/MiB, and peak RSS is in MiB.

| Case | Server | MiB/s | CPU | Client u/k | Server u/k | Client/server RSS | Client TX | Server voluntary switches | p50/p99 ms | Δ speed / CPU / p99 | Speed/CPU wins |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| wan h3 | guard:cubic | 41.663 | 2.735 | 0.991/0.276 | 0.755/0.692 | 10.29/79.33 | 911 | 893 | — | 14.79% / -17.02% | 7/7 |
| wan h3 | guard:v2 | 40.857 | 2.792 | 1.025/0.299 | 0.731/0.726 | 10.29/79.86 | 1027 | 1007 | — | 4.06% / -14.00% | 7/6 |
| wan h3 | orig:cubic | 36.240 | 3.390 | 1.090/0.338 | 0.875/0.990 | 10.29/80.83 | 1728 | 1257 | — | — | — |
| wan h3 | orig:v2 | 39.387 | 3.458 | 1.143/0.346 | 0.964/0.954 | 10.29/83.21 | 1635 | 1223 | — | — | — |
| wan h3 | tq:bbr2 | 40.789 | 3.491 | 1.138/0.311 | 1.192/0.822 | 10.29/74.06 | 1791 | 1054 | — | 3.25% / 5.00% | 7/2 |
| wan h3 | tq:cubic | 43.100 | 2.583 | 0.856/0.288 | 0.777/0.695 | 10.30/73.85 | 1195 | 257 | — | 18.83% / -27.09% | 7/7 |
| wan raw | guard:cubic | 39.795 | 2.831 | 1.018/0.319 | 0.754/0.740 | 10.29/70.91 | 994 | 959 | — | 9.18% / -13.50% | 7/6 |
| wan raw | guard:v2 | 39.340 | 2.769 | 1.011/0.326 | 0.766/0.702 | 10.29/71.52 | 1028 | 1048 | — | -0.70% / -5.97% | 1/6 |
| wan raw | orig:cubic | 36.461 | 3.243 | 1.120/0.395 | 0.871/0.870 | 10.29/70.88 | 1730 | 1247 | — | — | — |
| wan raw | orig:v2 | 39.608 | 3.072 | 1.020/0.345 | 0.807/0.878 | 10.29/71.44 | 1868 | 1340 | — | — | — |
| wan raw | tq:bbr2 | 39.697 | 3.680 | 1.037/0.493 | 1.166/1.007 | 10.29/73.91 | 2779 | 1992 | — | 0.35% / 17.34% | 5/0 |
| wan raw | tq:cubic | 42.942 | 2.865 | 0.832/0.405 | 0.909/0.687 | 10.84/73.78 | 1874 | 571 | — | 17.60% / -11.66% | 7/7 |
| loss h3 | guard:v2 | 49.862 | 4.608 | 1.005/0.978 | 0.928/1.756 | 17.26/31.24 | 587 | 442 | — | 16.75% / -10.05% | 6/5 |
| loss h3 | orig:v2 | 42.507 | 5.123 | 1.190/1.058 | 1.243/1.836 | 15.21/32.36 | 890 | 612 | — | — | — |
| loss h3 | tq:bbr2 | 50.076 | 5.045 | 1.258/0.834 | 1.373/1.538 | 17.70/25.97 | 1022 | 461 | — | 17.81% / 1.65% | 7/3 |
| loss raw | guard:v2 | 45.879 | 4.174 | 1.323/0.774 | 0.854/1.481 | 15.06/23.11 | 596 | 470 | — | 9.37% / -27.53% | 7/7 |
| loss raw | orig:v2 | 41.471 | 5.759 | 1.236/1.189 | 1.408/1.802 | 15.17/22.94 | 925 | 620 | — | — | — |
| loss raw | tq:bbr2 | 46.432 | 5.556 | 1.217/1.166 | 1.449/1.677 | 15.37/25.86 | 958 | 426 | — | 12.64% / -3.44% | 7/4 |
| loss mix | guard:v2 | 49.614 | 4.570 | 1.313/0.835 | 0.953/1.461 | 15.22/23.03 | 654 | 495 | 21.162/29.351 | 13.61% / -16.30% / -3.03% | 7/7 |
| loss mix | orig:v2 | 43.332 | 5.467 | 1.336/1.069 | 1.177/1.644 | 15.24/22.93 | 1054 | 686 | 21.099/40.306 | — | — |
| direct mix | guard:cubic | 796.808 | 2.092 | 0.726/0.182 | 0.541/0.593 | 17.73/134.91 | 847 | 153 | 5.732/40.744 | 3.90% / 0.33% / -2.67% | 4/3 |
| direct mix | guard:v2 | 914.837 | 1.905 | 0.706/0.115 | 0.494/0.595 | 10.38/134.26 | 1825 | 306 | 0.383/37.809 | 1.33% / -2.16% / -1.36% | 5/5 |
| direct mix | orig:cubic | 766.755 | 2.132 | 0.744/0.164 | 0.556/0.615 | 18.01/134.88 | 859 | 183 | 5.946/39.107 | — | — |
| direct mix | orig:v2 | 850.336 | 2.063 | 0.740/0.109 | 0.578/0.564 | 10.38/134.09 | 1656 | 224 | 0.349/38.196 | — | — |
| wan mix | guard:cubic | 40.014 | 3.251 | 1.099/0.497 | 0.895/0.753 | 10.43/71.03 | 1367 | 1178 | 81.167/106.964 | 7.11% / -11.50% / -40.49% | 7/6 |
| wan mix | guard:v2 | 39.705 | 3.575 | 1.255/0.442 | 0.995/0.814 | 10.43/71.52 | 1418 | 1227 | 81.104/97.067 | -0.23% / -5.05% / -23.17% | 2/7 |
| wan mix | orig:cubic | 37.407 | 3.686 | 1.169/0.599 | 0.936/0.961 | 10.43/70.95 | 2301 | 1575 | 81.023/182.688 | — | — |
| wan mix | orig:v2 | 39.777 | 3.909 | 1.270/0.574 | 1.032/0.988 | 10.43/71.64 | 2190 | 1450 | 81.027/129.672 | — | — |

- **80 ms HTTP/3 CUBIC** improved speed by 14.79% and CPU by 17.02% in paired medians. Both improved 7/7. Server kernel CPU fell from 0.990 to 0.692 ms/MiB, close to Cloudflare's 0.695. Client TX declined from 1,728 to 911 and server voluntary switches from 1,257 to 893. Cloudflare still had only 257 switches. Compared directly with Cloudflare, Quinn was 3.36% slower paired, consuming 7.32% more combined CPU. The remaining independent-median difference was largely on the client user side (0.991 versus 0.856) even with the identical client executable.
- **80 ms HTTP/3 V2** was effectively tied on speed versus Cloudflare (-0.05% paired, 3/7 wins), with 19.73% lower paired CPU (7/7). Relative to the pin it was 4.06% faster at 14.00% less CPU. This is a sender comparison and does not establish superiority over a Cloudflare client/server pair.
- **20 ms and 1% loss V2** improved against the pin in HTTP/3 (+16.75% speed, -10.05% CPU) and raw (+9.37%, -27.53%). Against Cloudflare the respective paired deltas were +1.00% / -8.65% and -1.19% / -20.29%. HTTP/3 client peak RSS rose by 2.05 MiB versus the pin, with a 1.12 MiB lower server peak. The receiver binary was unchanged. The raw client's median peak was slightly lower. No conclusion about post-transfer retention follows from peak RSS alone.
- **Direct control** CUBIC combined CPU rose 0.33% paired and p99 fell 2.67% paired. The independent p99 medians moved the other way, 39.107 to 40.744 ms. The median of 32 completed probes per candidate trial is too small to call a tail win here. Direct V2 paired speed, CPU and p99 improved 1.33%, 2.16% and 1.36% respectively.
- **Mixed 80 ms** CUBIC p99 fell from 182.688 to 106.964 ms (-40.49% paired, lower 7/7) and V2 from 129.672 to 97.067 ms (-23.17%, lower 5/7). Median completed probe counts per run were 310 to 288 and 290 to 290. V2 throughput slipped 0.23% paired. Under 1% loss V2 mixed p99 fell from 40.306 to 29.351 ms, but paired p99 improved only 3.03% and just 4/7 pairs were lower.
- **Raw 80 ms** CUBIC speed improved 9.18% and combined CPU fell 13.50% paired against the pin. Versus Cloudflare it was 7.32% slower with similar CPU (+0.67%). Raw V2 speed fell 0.70% paired against the pin and CPU fell 5.97%. Against Cloudflare, raw V2 was 1.47% slower and used 23.97% less CPU.
- **Diagnostic only** on the final CUBIC sender, 34.16 estimated segments/send, 1,493 sends, 1,559 receive calls, 1,496 epoll waits and 776 received ACK frames by the final sample. Zero observed losses and congestion events. The 16 MiB mark moved from 1,212 to 1,019 ms. V2 recorded 32.00 segments/send, 1,594 sends, 1,815 epoll waits and 1,005 received ACK frames with no losses. Under 1% loss V2 recorded 127 declared losses and 26.27 segments/send. These snapshots were separate from all timed pairs.

**Stress control** used 20 ms RTT and 5% independent loss each way. The earlier 16 MiB screen stopped after two warm-ups of roughly 21 seconds each to investigate the capacity-step regression. This separate 4 MiB test compares the pin with the guarded build. Results varied substantially with random loss. This short check does not demonstrate sustained throughput at 5% loss.

| Case | Server | MiB/s | CPU | Client u/k | Server u/k | Client/server RSS | Client TX | Server voluntary switches | p50/p99 ms | Δ speed / CPU / p99 | Speed/CPU wins |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| loss raw | guard:v2 | 9.754 | 8.859 | 2.500/2.161 | 2.487/2.603 | 10.40/10.40 | 204 | 204 | — | 73.31% / -7.93% | 6/5 |
| loss raw | orig:v2 | 6.709 | 11.476 | 2.155/2.933 | 2.900/3.133 | 10.40/10.40 | 313 | 314 | — | — | — |

All 210 timed transfers and 30 warm-ups in the final eight matrices had matching byte counts, unique complete rounds and zero kernel UDP receive-buffer errors. We verified the archived results against guest SHA-256 checksums and deleted the sandbox.

### Verification and replay

Linux x86_64 on Boat passed `cargo test --workspace --locked` (506 passed, six ignored), `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`, `PROPTEST_CASES=1024 cargo test --locked -p quinn-proto --lib` (430 passed, two ignored) and the separate ignored `congestion_scenarios::matrix` test. The five new tests cover credit release after gaps and duplicate ACKs, CUBIC pacing and loss, every legal Linux payload size from 1200 through 65507, timer/idle bounds and V2 recovery limits. No new native macOS, Windows or physical WAN run. No new dependency, unsafe code or wire extension.

The local evidence directory `target/wan-sender/` is ignored. It retains the per-transfer JSON, diagnostic logs, benchmark patches, lockfiles, test logs, binary hashes and a reconstruction script for a disposable Ubuntu VM. The script combines the recorded setup and commands. Its clean-room bootstrap has not been independently rerun. The pinned receiver SHA-256 was `7fe485e1d66d1db0d7ca2ef3d2608de72415a6414dff9fa42109c4247a42400b`. The baseline, final and Cloudflare server SHA-256 prefixes were `65d7a5461efa`, `721cd553d043` and `dac6c73dc0d0`. The guest production patch matched the local full-index diff against the pin byte-for-byte (SHA-256 `1f138cc0b4c587c78efa7eda6950e742ddde8a24ab1d1ada2bb3997fa4d28f5c`).

For a separate Quinn-only replication with the tracked [veth harness](docs/congestion.md), build the two transport binaries from the pin and the production SHA using identical toolchains and features. These commands compare both peers and use the transport workload. They cannot reproduce the fixed-receiver HTTP/3 rows.

```sh
python3 -B bench/veth_matrix.py "$image" "$baseline" --candidate "$candidate" \
  --arms cubic v2 --mtu 1350 --gro --mixed --delay 40 --mib 64 --rounds 7 --seed 569 > clean.jsonl
python3 -B bench/veth_matrix.py "$image" "$baseline" --candidate "$candidate" \
  --arms v2 --mtu 1350 --mixed --delay 10 --loss 1 --mib 16 --rounds 7 --seed 569 > loss.jsonl
python3 -B bench/veth_report.py clean.jsonl
python3 -B bench/veth_report.py loss.jsonl
```

## 2026-12-14 — Recovering credit after coarse pacing wakes

The Riser coordinator traced ten cold 128 MiB transfers from Windows Server
2022 on a t3.xlarge to Linux on a c7i.xlarge at 24 ms emulated RTT, Riser
`b19dd29`, Quinn `666ae7db` plus logging. The command line selected V2 for
all ten trials. Five ran at 84.51–113.89 MiB/s and five at 1.51–3.92 MiB/s,
all with zero reported loss or congestion events. In one slow trial the
sender recorded 45,170 pacing wakes, 4,875 over 4 ms late. Startup ended
after three stagnant rounds at 719,301 B/s. These are coordinator-supplied
baseline observations. The following experiments were on Linux.

### Pacer mechanism

The original direct-rate token bucket kept up to four quanta but treated
a refill above five quanta as idle and reset to **one**. At 2,054,431 B/s
and 1,452 B MTU its quantum was 2,054 B. An actual 7,937 µs wait earned
16,306 B, well over that cutoff. With queued data but too few packets in
flight, the bandwidth sampler could report a plateau at a low rate.

Test commit `7a13089d` replays the observed rate and 25,312 µs minimum RTT
with a 7,937 µs wake followed by a synthetic 15,625 µs wake. Bootstrap and
the two wakes released 1, 1, 1 packets on the old code. Candidate A
(`28758c78`) released 1, 11, 17. Only a pending rate wait can earn the
additional elapsed credit, bounded by half the minimum RTT or 16 ms,
whichever is smaller. The previous four-quantum allowance remains the
floor for active catch-up. The 256-packet bound, path rate limits, idle
restart, congestion window and BBR state machine stay in place.

Full-transfer test `5b426ffc` runs real QUIC over a simulated 100 Mb/s FIFO,
12 ms propagation each way. Only sender timer deadlines round up to 64 Hz.
An arriving ACK can wake the server earlier. The 4 MiB V2 transfer took
7.114 s on the old pacer, 0.473185 s with A. V3 took 0.474823 s with A.
No drops or integrity errors in the patched runs.

### Sender-only A/B on Boat

One default four-vCPU VM, Linux 7.0.0-44-generic x86_64, Rust 1.97.1
release, 1,500 B routed veth, independent 12 ms netem delay each way,
no shaping or injected loss. Fixed Quinn client, one CPU per endpoint.
The harness from `4640d935` uses controller defaults, 1,200 → 1,452 B MTU
discovery, 32 MiB stream and 64 MiB send/receive connection windows,
4 MiB socket requests. The sender alone changes. Linux timer slack permits
wakeup coalescing and does not enforce a fixed delay. One warm-up and seven
shuffled blocks, seed 569. A four-second client process deadline includes
setup and teardown. The table shows completion counts, then independent
medians of successful trials only. CPU is both processes' user + system
time in ms/MiB. A timeout never counts as a completed zero-throughput trial.

| 128 MiB cold | Completed old → A | MiB/s old → A | CPU old → A |
|---|---:|---:|---:|
| V2, 50 µs inherited | 7 → 7 | 250.59 → 253.97 | 3.518 → 3.321 |
| V2, 4 ms | 4 → 7 | 217.59 → 233.18 | 3.460 → 3.499 |
| V3, 4 ms | 4 → 7 | 213.78 → 234.76 | 3.855 → 3.703 |
| CUBIC, 4 ms | 7 → 7 | 245.69 → 268.98 | 3.402 → 3.393 |
| V2, 15 ms | 0 → 3 | — → 42.62 | — → 5.004 |

Matched V2 at ordinary slack changed −0.16% speed and **+3.93% CPU**.
The CPU sign differs from the ratio of independent medians. At 4 ms, V2
had four complete pairs (+2.89% speed, +3.77% CPU), V3 four (+12.83%,
−1.30%) and CUBIC seven (+9.12%, +2.59%). The other six 4 ms model
controls timed out, so treating only completed pairs as representative
would hide the largest effect.

At 80 ms, seven separate blocks tested a cold transfer followed by two
concurrent streams of one quarter the size each. CPU includes both stages.
Clean used endpoint offloads. The 1% path disabled offloads and GSO and
dropped independently in both directions. The loss sequence varies by run.

| V2 at inherited slack | Cold MiB/s old → A | Warm pair MiB/s old → A | CPU old → A | Paired changes cold / pair / CPU |
|---|---:|---:|---:|---|
| 256 MiB clean | 151.64 → 150.94 | 386.16 → 422.23 | 3.046 → 3.057 | +0.01% / +1.11% / −0.43% |
| 16 MiB 1% loss | 14.48 → 14.18 | 30.28 → 31.65 | 18.956 → 18.842 | −0.88% / +1.61% / +0.06% |

One lossy A trial ran at 7.398 MiB/s. The clean mixed median of per-run
p99 moved from 163.635 to 168.607 ms. The loss figure moved from 126.511
to 83.698 ms. Each cell had a median of two or three probes per run,
insufficient for a tail claim. In the seeded 100 → 10 Mb/s capacity drop,
queue drops increased from 817 to 819 on V2 and 3,450 to 3,492 on V1.
V3 stayed at 869. This motivated a separate check for stale pending waits.

### Distinguishing a late wake from a rate cut

A rate reduction could leave ordinary tokens above the new four-quantum
bound. Limiting the exception to a draining catch-up burst restored V1's
queue drops to 3,450. A separate attempt to clear the waiting flag on a
timely timer or a full window did not restore the model results and was
discarded. Tracing V2 showed a 7.484 ms wait followed by ACKs spaced
2.323 ms apart that kept refilling the larger bucket. The final version
(`0f0d9e00`, arm `e`) also requires that the clock has not advanced since
that refill to drain excess tokens. Later calls return to ordinary credit
unless another pending wait qualifies. The 64 Hz test now takes 0.480020 s
on V2 and 0.476764 s on V3. All 20 simulated sender/scenario combinations
match baseline loss and queue-drop counts. The only elapsed-time difference
in the printed matrix is V1 step, 3.182533 → 3.182567 s.

A separate stress comparison allowed ten seconds for 128 MiB at 15 ms
timer slack. The old sender timed out 7/7 after the receiving interface
counted just 3.76–4.45 MB per attempt. These are wire counters, not verified
application bytes. A completed 7/7 at 34.34 MiB/s median. The final revision
completed 7/7 at 32.64 MiB/s in a later independent block. This is still
far below ordinary timer throughput. No additional controls were paired
with that later 15 ms block. The other cases below pair the final revision
directly against stock using the same receiver.

All CPU values are ms/MiB across both processes. Split columns are client
user/system then server user/system. RSS is peak client/server MiB.
Loss is the median sender count after the first transfer. Probe columns
give median completed count and median of per-run p50 and p99 in ms.

| Workload | CC | Sender slack ms | Arm | Done | MiB/s | Warm pair | CPU | CPU split | RSS | Loss | Echo n / p50 / p99 |
|---|---|---:|---|---:|---:|---:|---:|---|---|---:|---|
| 24 ms bulk | V2 | 0.05 | base | 7/7 | 261.07 | — | 3.223 | 1.133 / 0.536 / 1.031 / 0.472 | 35.55 / 12.88 | 0 | — |
| 24 ms bulk | V2 | 0.05 | e | 7/7 | 260.55 | — | 3.407 | 1.215 / 0.534 / 1.143 / 0.500 | 21.80 / 12.91 | 0 | — |
| 24 ms bulk | V2 | 4 | base | 4/7 | 232.07 | — | 3.376 | 1.140 / 0.640 / 1.090 / 0.545 | 34.45 / 12.92 | 0 | — |
| 24 ms bulk | V2 | 4 | e | 7/7 | 246.41 | — | 3.442 | 1.234 / 0.584 / 1.081 / 0.569 | 41.34 / 12.96 | 0 | — |
| 24 ms bulk | V3 | 4 | base | 2/7 | 219.02 | — | 3.737 | 1.356 / 0.570 / 1.130 / 0.681 | 34.15 / 12.90 | 0 | — |
| 24 ms bulk | V3 | 4 | e | 7/7 | 252.42 | — | 3.381 | 1.182 / 0.504 / 1.085 / 0.583 | 28.38 / 12.92 | 0 | — |
| 24 ms bulk | V2 | 15 | e | 7/7 | 32.64 | — | 5.151 | 1.773 / 0.671 / 1.716 / 0.937 | 10.48 / 11.42 | 0 | — |
| 24 ms mixed | V2 | 0.05 | base | 7/7 | 577.33 | — | 2.921 | 1.061 / 0.334 / 0.954 / 0.559 | 43.40 / 13.00 | 0 | 96 / 27.903 / 64.111 |
| 24 ms mixed | V2 | 0.05 | e | 7/7 | 619.70 | — | 2.771 | 1.017 / 0.327 / 0.925 / 0.507 | 42.33 / 13.00 | 0 | 81 / 26.999 / 56.707 |
| 80 ms clean | V2 | 0.05 | base | 7/7 | 150.89 | 376.03 | 3.087 | 1.180 / 0.453 / 1.082 / 0.420 | 63.82 / 18.13 | 0 | 3 / 86.641 / 166.223 |
| 80 ms clean | V2 | 0.05 | e | 7/7 | 150.93 | 416.10 | 3.331 | 1.167 / 0.448 / 1.140 / 0.483 | 48.78 / 18.55 | 0 | 3 / 81.848 / 157.529 |
| 80 ms loss | V2 | 0.05 | base | 7/7 | 14.44 | 32.29 | 17.664 | 3.401 / 3.640 / 3.429 / 7.216 | 21.84 / 10.59 | 124 | 2 / 81.258 / 126.487 |
| 80 ms loss | V2 | 0.05 | e | 7/7 | 14.35 | 31.84 | 18.866 | 3.446 / 3.221 / 3.951 / 7.744 | 21.69 / 10.59 | 122 | 2 / 81.306 / 128.406 |

Under 4 ms slack, stock V2 missed three deadlines and V3 missed five.
The final patch completed all fourteen. Throughput changed +8.38% paired
on four complete V2 pairs and +11.85% on two V3 pairs. The censored runs
make these small subsets unsuitable for estimating the overall speedup.

The separate 2 GiB single-stream mixed control used 35 ms sequential
echo probes at ordinary timer slack. Paired speed improved 15.48%, CPU
fell 9.02% and p99 fell 8.95%. There were 664 completed and 46 skipped
probes on stock versus 617 and 54 on the final build. Most runs had fewer
than 100 samples. Median loss was zero, but final block 5 reported 270
lost packets and one congestion event in 1,515,816 transmitted datagrams.
No measured control reported loss. The excluded control warm-up reported
848. This test cannot establish a tail or loss improvement.

At 24 ms and default timer slack, the first seven 128 MiB pairs gave
+1.42% speed and +7.45% CPU. A 14-pair check (seed 570) gave +2.29%
and −2.88%. The combined 21-pair median changes were **+1.83% speed,
−0.52% CPU** (14 speed wins, 11 CPU wins). The independent CPU medians
were 3.341 → 3.407. This is weak evidence for any CPU change.

At 80 ms the final version's paired clean cold and warm speeds changed
+0.05% and +10.15%. Combined CPU rose 2.46%. With 1% loss, paired cold
and warm speeds changed −0.64% and +0.06% and CPU rose 3.51%. The small
echo samples are unsuitable for p99 comparisons. The patch addresses
delayed wakes, leaving Startup thresholds and random-loss exit policy
unchanged. The native Windows comparison of A and the separate validation
of the final version belong to the Riser coordinator.

### Verification and artifacts

Locked Linux release workspace tests passed (510 passed, six ignored).
The separate ignored FIFO matrix passed. Workspace formatting and strict
all-target release Clippy passed. The final socket binary includes the same
pacer implementation as `0f0d9e00`. One comment and a unit test were added
after building it and before the full verification suite. No OS timer
changes in production, new unsafe code, controller switches or dependency
changes. The ignored `target/coarse-pacer/` directory contains the runners,
raw JSONL, test logs and patches. `candidate.patch` is A, and `bounded.patch`
is the final pacer-only patch against `666ae7db` (SHA-256
`e9098d51fc912f6b43f91cc549210ec44cc8d29a67d8eac8863013651fa0ddb4`).

### Native Windows Server 2022 — candidate A only

The Riser coordinator ran five shuffled cold blocks with a Windows Server
2022 t3.xlarge SCM service sending 128 MiB to a Linux c7i.xlarge client,
24 ms netem, no OS timer changes. Riser `b19dd29`, stock Quinn `666ae7db`
versus `28758c78`. This run predates the stricter `0f0d9e00` credit lifetime
and provides no native measurement of that change.

Rechecked the 20 per-trial server binary hashes against the two recorded
builds, the server's logged model version, the client's controller environment
and both endpoints' path counters. All matched the assigned arms and all
reported zero packet losses and congestion events. Nineteen transfers finished.
In V3 block 4 the stock sender transferred 58.72 MiB before the 95 s timeout.
Its 0.62 MiB/s measures partial progress. The candidate finished at 69.90 MiB/s.

| Model | Stock → A completed | Early stagnant exits | MiB/s stock → A | C+S ms/MiB stock → A | Paired speed | Paired CPU |
|---|---:|---:|---:|---:|---:|---:|
| V2 | 5 → 5 | 0 → 0 | 71.68 → 75.88 | 15.34 → 17.37 | −3.18% (2/5 wins) | +16.81% (2/5 wins) |
| V3 | 4 → 5 | 2 → 0 | 79.38 → 91.86 | 14.47 → 13.93 | +18.29% (5/5 wins) | −9.98% (4/5 wins) |

The table reproduces the harness convention of including partial progress
and CPU per transferred MiB in the all-attempt medians. Each paired change
is the median of the within-block percentage changes. On the four **completed
V3 pairs**, A was 17.01% faster (4/4) and used 6.56% less combined CPU
(3/4). Even excluding both early exits, V3 was faster in all three remaining
pairs (+15.72% speed, −3.13% CPU). Those subsets are sensitivity checks.

V2 server CPU increased from 13.31 to 15.26 ms/MiB (+21.04% paired).
The higher independent V2 speed median hides a paired regression. Neither
V2 arm collapsed here, so these five pairs cannot quantify a reduction in
V2 failure rate. Keep the earlier ten V2 diagnostic attempts separate.
V3 stock blocks 1 and 4 recorded 29,383 and 53,821 pacing wakes, including
179 and 1,112 over 10 ms late. A recorded 1,096–1,351 wakes per V3 run
and none over 10 ms late. This association alone does not establish a change
in OS timer resolution.

The coordinator supplied the local `b19dd29-win-24ms-pacer-ab.json`, SHA-256
`01d8e7099c1174d357c8dc93dd065ccacb1285f4966353456cbf1ae8a405b7a3`.
The stock and A server binary SHA-256 prefixes were `1f31c4479f` and
`5ae917e3f7`. The candidate patch SHA-256 was
`ff53959dcc96a8ccd3c29290762a788ee378cf9f36fcd26b7819eeba9d6d52ca`.

### Native Windows Server 2022 — final bounded credit

The coordinator reran the same Riser `b19dd29` comparison with `0f0d9e00`
against `666ae7db`. The Windows Server 2022 t3.xlarge service sent a cold
128 MiB transfer to a Linux c7i.xlarge client over 24 ms netem. Five shuffled
blocks each contained both builds and both model versions. No OS timer
adjustment. The pacer diff matches the tested `bounded.patch` SHA-256 above.

Rechecked the two server binary hashes, logged server versions, client
controller selections and both endpoints' zero loss and congestion counters
in all 20 trials. All ten patched transfers completed without an early
stagnant exit. Stock V2 completed all five. Stock V3 exited early three
times and timed out twice. Both V3 timeouts ended at 95 s, with only 68.66
and 65.88 MiB transferred in blocks 2 and 3.

| Model | MiB/s stock → final | Combined ms/MiB stock → final | Paired speed | Paired CPU | Stock → final completed |
|---|---:|---:|---:|---:|---:|
| V2 | 95.71 → 106.17 | 11.23 → 11.35 | +11.31% (5/5 wins) | −6.64% (3/5 wins) | 5 → 5 |
| V3 | 1.61 → 109.84 | 31.04 → 11.24 | 5/5 wins | −63.79% (4/5 wins) | 3 → 5 |

As for A, the independent medians include partial progress, and paired
changes use the median within-block percentage. V2's independent CPU
median increased slightly despite the paired improvement. V2 server CPU
medians were 9.03 → 9.40 ms/MiB, V3 20.26 → 9.52 ms/MiB. Three stock V2
trials recorded wakes over 10 ms late, compared with none on the final build.

The ratio of V3 medians reflects three stock collapses. Using only the
three completed V3 pairs gives +37.52% speed and −23.60% combined CPU.
In blocks 1 and 4, where neither sender collapsed, throughput went from
100.24 to 116.62 MiB/s (+16.34%) and 73.82 to 101.52 MiB/s (+37.52%).
CPU increased 4.17% in block 1 and decreased 23.60% in block 4. The small
sample supports the pacing fix. It does not establish a preferred controller
across paths or isolate the difference between A and the final build.

The coordinator supplied `b19dd29-win-24ms-bounded-ab.json`, SHA-256
`d9cff8f0a784691279b3dcf630dec2e31ef87b4bb3fdd260b91f8d6b3f1d296d`.
Server binary SHA-256 prefixes were `b95eed8bc7` (stock) and
`a3fc3e62cf` (final). No Windows production timer or controller setting changed.
