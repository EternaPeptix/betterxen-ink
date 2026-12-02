# bx-xma — the vendored XMA2 decoder

BetterXen's first XMA2 audio decoder: XMA2 packet framing (2048-byte packets,
each with a 32-bit header, carved into frames by 15-bit lengths and a "more
frames" bit) and the WMA Pro frame decoder XMA needs — at most two channels,
subframes of 512 down to 128 samples, no LFE — producing 16-bit PCM at 512
samples per channel per frame.

It is a **faithful vendor**, not a rewrite. Nothing in this crate is our
algorithm.

- **Source:** [`0xjohnnydev/macbox-gdk`](https://github.com/0xjohnnydev/macbox-gdk),
  commit `5064fd82dc0a50f9594c6e48c16f2312000b4de9`:
  `crates/gdk-formats/src/xma.rs` → `src/lib.rs` (1,862 lines upstream) and
  `crates/gdk-formats/src/xma/tables.rs` → `src/tables.rs` (1,137 lines
  upstream).
- **Licence chain:** macbox-gdk is **GPL-3.0-or-later**, the same licence as
  this workspace, so the code is vendored under it. The frame decoder follows
  FFmpeg's `libavcodec/wmaprodec.c` and the tables follow
  `libavcodec/wmaprodata.h` (**LGPL-2.1-or-later**, used under
  GPL-3.0-or-later as that licence allows); FFmpeg's copyright lines are kept
  verbatim in both files. See [`THIRD_PARTY_NOTICES.md`](../../../THIRD_PARTY_NOTICES.md)
  and the [adoption audit](../../../docs/research/xma-adoption-audit.md).
- **Status:** **nothing calls it yet.** This crate is in the workspace so it
  builds and its tests run; there is no C ABI, no `xaudio2_9.cpp` change, no
  new DLL and no decode path in the guest yet. A follow-up links the
  `staticlib` output into the audio shim.

## Building and testing

```sh
cargo test -p bx-xma
```

That runs the 20 kept upstream unit tests plus the 4 tests in
`tests/roundtrip.rs` (24 tests, 0 ignored). There are no dependencies outside
`std`.

## Public API

| Item | What it does |
| --- | --- |
| `packet(data, index) -> Option<Packet>` | Reads packet `index`'s header: `frames` that begin in it, `first_frame_bit` (bits of the previous frame that finish in it), and `skip` (packets of other streams before this stream's next packet). |
| `read_frame(data, start) -> Option<Frame>` | Gathers the frame at bit `start` out of its packets: `data` (`bits.div_ceil(8)` bytes, MSB first), `bits`, `start` and `next` (the next frame's start, or `None`). |
| `Decoder::new(channels, sample_rate)` | A decoder for 1–2 channels (the count is clamped to that range); the rate is raised to the next of 24, 32, 44.1 or 48 kHz, which selects the WMA Pro band layout. |
| `Decoder::decode(data, bits, out)` | Decodes one frame and appends `FRAME_SAMPLES` interleaved `i16` samples per channel to `out`, whether it returns `Ok` or `Err`. |
| `Decoder::flush(out)` | Appends the `FRAME_SAMPLES / 2` samples per channel of overlap left after the last frame, then resets. |
| `Decoder::reset()` | Forgets the overlap (a new stream or a seek). |
| `FRAME_SAMPLES`, `SUBFRAME_SAMPLES`, `PACKET_BYTES` | 512, 128 and 2048. |

Callers walk a stream by starting at bit `32 + packet(data, 0).first_frame_bit`
(the 32-bit packet header is not exported as a constant) and following
`Frame::next`, as the tests here do.

## What changed from upstream, and nothing else

1. **File headers** in `src/lib.rs` and `src/tables.rs` record the source,
   commit, licence and FFmpeg lineage. The upstream module docs, including
   the FFmpeg copyright lines, are kept verbatim below them.
2. **Module path:** upstream already had `mod tables;` in `xma.rs`, so
   `use tables::*;` resolves unchanged.
3. **Three upstream tests dropped** because they cannot run in this
   repository:
   - `walks_saved_streams` — needs `MACBOX_XMA_STREAMS=<dir>` of `*.xma` and
     `*.ctx` files made outside the repository;
   - `matches_a_reference_decoder` — needs `MACBOX_XMA_REFERENCE=<dir>` of
     `*.xmadata`/`*.ref` reference decodes;
   - `imdct_throughput` — a `#[ignore]`d release benchmark that only prints
     timings.

   The 20 kept tests are unmodified, including the synthetic packet and
   noise walkers, `fast_imdct_matches_the_direct_sum`,
   `tabled_imdct_gives_the_same_bits`, `imdct_and_window_reconstruct_a_signal`
   and all seven table tests.
4. **Four `#[allow(clippy::needless_range_loop)]` attributes** on the four
   loops clippy flags in `decode`, `flush`, `scale_factors` and `subframe`.
   The loops are left exactly as upstream wrote them; the lint is silenced
   because the workspace runs `clippy -D warnings`.
5. **Four rustfmt 1.100 reflows** — three in `next_frame` (two `let`s and an
   `if` condition split across lines) and one in the
   `the_frame_after_continuation_packets_starts_in_the_next_packet_with_frames`
   test — because the workspace requires `cargo fmt --check` to pass and
   upstream was formatted with rustfmt 1.98. No code changed.

No algorithm, public item, constant, comment or test body was changed beyond
those points. `cargo clippy --locked -p bx-xma --all-targets -- -D warnings`,
`cargo fmt --all -- --check` and `cargo test -p bx-xma` are the checks.

## Correctness evidence, and its limit

The kept upstream tests pass here (20 tests). Its IMDCT tests compare against
an independent direct-sum reference and an untabled transform; its walkers
compare walked frames against packet header counts and decode noise without
panicking. Our `tests/roundtrip.rs` pins only what must hold regardless of
codec internals: header round-trip, monotone frame walking with termination,
`FRAME_SAMPLES` samples per channel per call on silence and noise, and
repeatable `flush`.

**The honest limit:** no test here decodes a real XMA stream or compares PCM
against a reference decoder, because this repository ships no XMA audio. The
vendored suite's reference comparison (`matches_a_reference_decoder`, SNR
> 40 dB) is exactly the test that was dropped. Before anything is wired into
the audio shim, that comparison has to be run against streams captured from
an authorized title build. Four things deserve a reviewer's hardest look, all
untested here:

- the **`skip` field** (interleaved packets of other streams): every upstream
  test and ours writes 0, yet `Cursor::bit` jumps packets by it;
- the **band layout per sample rate**: only 48 kHz had a reference stream, so
  24/32/44.1 kHz rest on the FFmpeg rounding formula;
- **decode errors become silence**: a failed frame still appends
  `FRAME_SAMPLES` samples per channel, preserving timing — a choice, not
  measured console behaviour;
- **bits past the data read as zeros**, so a truncated frame decodes partly as
  zeros instead of being rejected.

See the [adoption audit](../../../docs/research/xma-adoption-audit.md).
