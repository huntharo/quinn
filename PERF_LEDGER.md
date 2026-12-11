# Quinn transfer performance

Baseline source is `b209d0c6`. Benchmark commit `a7f095d9` adds the harness and a Tokio socket configuration hook. The macOS benchmark uses the hook to opt in to the existing Apple UDP datapath when built with `fast-apple-datapath`.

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
