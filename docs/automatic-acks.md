# Automatic ACKs for sustained streams

Quinn chooses the local ACK cadence for incoming data. Applications do not
need to identify a bulk transfer, call a setter, or coordinate streams.
For a download, the receiving client must run this version. Updating only the
sender leaves an older receiver's behavior unchanged.

The baseline is an ACK after two ack-eliciting packets, subject to batching,
earlier feedback and the existing delay timer. [RFC 9000 §13.2.2](https://www.rfc-editor.org/rfc/rfc9000#section-13.2.2)
discusses adjusting that recommendation based on network conditions.

## When Quinn waits for more packets

On an established path, Quinn measures consecutive windows of at least
1 MiB of incoming STREAM frame data. The counter includes retransmissions
and combines streams in the same connection. A window closes at the start
of the next ACK group, so a change never postpones an outstanding deadline.
A group starts when an ack-eliciting packet arrives after the previous ACK
was sent. This captures receive batching.

* Two consecutive windows must each take at most 16 ms, roughly 524 Mbps
  or faster, with a mean interval of at most 80 µs per ACK group. Each
  must also average fewer than eight ack-eliciting packets per group.
  A fast receiver may already batch that many packets in one poll.
* Quinn then acknowledges up to eight ack-eliciting packets together,
  with a 1 ms timer from the first packet. Earlier ACKs, including piggybacked
  ACKs and IMMEDIATE_ACK, still take precedence. Timer accuracy depends on
  the driver. Once active, Quinn checks the data rate alone. If a window
  exceeds 16 ms, the next ACK group resumes ordinary cadence even if
  the window contains less than 1 MiB.
* A FIN, a control-only ack-eliciting packet, or less than 1 KiB of STREAM
  data ends grouping and flushes an active group. A pause over 2 ms resets
  qualification. ACK-only packets do not count toward a group. If one
  reveals a gap, Quinn remembers it until the next ack-eliciting packet,
  even if the gap leaves the packet history. Initial, Handshake and 0-RTT
  traffic cannot qualify.
* Gaps and reordering retain prompt feedback. A single gap restarts
  qualification because senders can intentionally skip packet numbers.
  Two consecutive missing numbers immediately before a new highest packet
  or an ECN congestion mark keep ordinary feedback until over 25 ms without
  qualifying data or another such signal. Path changes, including a local
  socket rebind, reset the observation.
* An accepted ACK_FREQUENCY request supersedes this local policy, including
  across path changes. Existing startup configuration remains available.
  Automatic grouping sends no extension frames and changes no advertised
  delay, PTO calculation, controller setting or sender rate limit.

## Paired tests

The [startup simulator](bbr-startup.md) compares the same Quinn endpoints
with and without local grouping. Both arms verify ordered stream data,
sender completion, actual drops and loss declarations. A paused-clock
async test delivers one packet at a time between control transfers. It
checks for eight-packet ACK groups, a prompt ACK for a partial group and
a return to two-packet ACKs after idle.

```sh
cargo test --locked -p quinn-proto -p quinn bulk_acks
cargo test --locked -p quinn-proto --lib ack_trials -- --ignored --nocapture
```

With Model V2, 128 MiB and 3 ms unloaded RTT, each pair below shows
ordinary feedback followed by automatic grouping. Receive batch intervals
are for the forward direction. The reverse interval is twice as long.

| Link and interval | Losses | ACKs received | Final STREAM arrival, ms | Sender confirmation, ms |
| --- | ---: | ---: | ---: | ---: |
| 1 Gbps, 25 µs | 0 → 0 | 46,178 → 12,351 | 1,169.80 → 1,169.75 | 1,196 → 1,171 |
| 1 Gbps, 50 µs | 0 → 0 | 23,103 → 11,793 | 1,170.10 → 1,167.10 | 1,171 → 1,168 |
| Wi-Fi 64, 25 µs | 232 → 232 | 45,246 → 45,246 | 2,491.525 → 2,491.525 | 2,493 → 2,493 |
| Wi-Fi 128, 50 µs | 53 → 53 | 38,269 → 38,269 | 2,267.5 → 2,267.5 | 2,294 → 2,294 |

The clean runs demonstrate lower ACK traffic. Most of the 25 ms change in
sender confirmation in the first row comes from acknowledging the tail
promptly. The simulator cannot measure host CPU or Riser throughput. Larger
feedback groups can increase bursts. For example, on the 16 MiB clean
CUBIC run with 25 µs batching the largest send batch grew from 10 to 18.

The scaling test varies stream size and receive batching on the clean link.
All runs had zero losses. At 25 and 50 µs, ACKs per MiB fell as the cost of
the first two windows was spread across more data. At 100 µs the full
outcome matched ordinary feedback.

| Batch interval | ACKs for 8 MiB | ACKs for 16 MiB | ACKs for 32 MiB |
| --- | ---: | ---: | ---: |
| 25 µs | 2,879 → 1,527 | 5,773 → 2,250 | 11,543 → 3,692 |
| 50 µs | 1,451 → 995 | 2,897 → 1,713 | 5,783 → 3,149 |
| 100 µs | 732 → 732 | 1,456 → 1,456 | 2,900 → 2,900 |

At 10 Gbps with 10 µs batching, using only time and data rate to qualify
saved five ACKs on 8 MiB but increased the largest send batch from 228 to
243 packets. Checking the mean group size kept the original 736 ACKs and
228-packet maximum. The receiver tracks counters and timestamps per
connection, with no per-stream allocation or packet history for this policy.

An earlier policy that allowed quick re-entry after burst loss increased drops from
53 to 93 in the last row. Keeping normal feedback during congestion avoided
that regression. Experiments with credit at the previous pacing rate,
tighter credit after congestion-window stalls and shorter pacing deadlines
either failed an existing regression or failed to improve loss and time
consistently. The sender pacer is unchanged. This policy does not resolve
the original variable-rate Startup loss.
