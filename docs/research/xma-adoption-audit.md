# What BetterXen takes from MacBox GDK's XMA2 decoder

Audited: [`0xjohnnydev/macbox-gdk`](https://github.com/0xjohnnydev/macbox-gdk) at commit
`5064fd82dc0a50f9594c6e48c16f2312000b4de9`, 2 Dec 2026, **GPL-3.0-or-later**. This is the one
upstream take of this audit: `crates/gdk-formats/src/{xma.rs,xma/tables.rs}` is vendored whole into
`shims/audio/xma` (`crate bx-xma`). Everything else in their tree is read for comparison only and
not adopted.

Their stack and ours aim at the same problem — run a console-compiled Xbox title on Apple Silicon
through Wine + Rosetta 2 + D3DMetal — but they own the whole vertical stack and we integrate:

|  | MacBox GDK | BetterXen |
| --- | --- | --- |
| Runtime | Their own PE32+ loader and GDK runtime libraries (`gdk-loader`, `gdk-pe`, `gdk-hle`) | Externally installed CrossOver 26.3 + D3DMetal 3.0; our shims sit inside Wine's loader |
| GPU | Native Metal backend (`MACBOX_GPU=metal`) with D3DMetal as a fallback | D3DMetal only (ADR 0005) |
| Shaders | RDNA 2 → DXIL and RDNA 2 → Metal IR | RDNA 2 → HLSL → DXIL (DXC) |
| Audio | `XAudio2`/`XMA` in their runtime libraries | `XAudio2_9.dll` software mixer with **no** XMA/WMA decode before this vendor |
| Evidence | `cargo test --workspace`, 66 synthetic Metal tests under Wine, per-switch docs | conformance receipts (`accept-m3/4/5.sh`), reviewed |

## What was adopted, and why

**The XMA2 decoder, faithfully.** `shims/audio/xma` carries their `xma.rs` (1,862 lines) as
`src/lib.rs` and `xma/tables.rs` (1,137 lines) as `src/tables.rs`, with
`crate-type = ["rlib", "staticlib"]`, `std`-only, in the workspace so it builds and tests here. It
gives this project its first XMA2 packet framing (2048-byte packets, 32-bit MSB-first header,
15-bit frame lengths) and a WMA Pro frame decoder restricted to what XMA needs (≤2 channels,
subframe sizes 512/256/128, no LFE), producing 16-bit PCM at 512 samples per channel per frame.

Why vendoring rather than a re-implementation in our own words: the frame decoder is FFmpeg's
`wmaprodec.c` algorithm, and a paraphrase would be a new implementation with new bugs and no
stronger provenance. This is the case the [VIctory/Halfwave
audit](victory-halfwave-adaptation-audit.md)'s closing rule anticipates — a direct port that names
the file and commit in `THIRD_PARTY_NOTICES.md` — and the licence is identical to ours, so the
vendor is licence-clean. It is a **vendor, not a rewrite**: the local diff is a provenance header,
four `#[allow(clippy::needless_range_loop)]` attributes, four rustfmt reflows and the removal of
three `#[ignore]` tests (listed in the crate's `README.md`). No algorithm, public item, constant or
test body changed.

The alternative was to adapt it into our audio shim's C++ directly. It stays a Rust crate because
the code is Rust, because its 20 tests are the correctness evidence, and because a follow-up can
link the `staticlib` into the guest shim without translating 3,000 lines by hand.

## What was deliberately not adopted, and why

- **The native Metal backend** (`MACBOX_GPU=metal`, their `target/metal` bridge built by
  `setup.sh`). It bypasses D3D12 and D3DMetal and owns command encoding, residency, presentation
  and MetalFX pacing. That is the architecture [ADR 0005](../adr/0005-crossover-hybrid-direction.md)
  replaced with the CrossOver hybrid direction, and adopting it would mean maintaining a second
  graphics stack per title. Our M3/M4/M5 receipts are all on D3DMetal. Not applicable.
- **Their patched CrossOver/Wine** (`tools/macos/patches/wineserver-view-tree.patch`, built by
  `setup.sh`). BetterXen uses an externally installed, unmodified CrossOver 26.3 and does not patch,
  rebuild or redistribute Wine; the [CrossOver licensing
  review](crossover-licensing.md) is why. A patch we do not own is also a support burden we cannot
  test on a user's machine. Not applicable.
- **Their PE32+ loader and GDK runtime libraries** (`gdk-loader`, `gdk-pe`, `gdk-hle`,
  `gdk-pipeline`). [ADR 0006](../adr/0006-retire-in-tree-native-workspace.md) retired in-tree
  native loading; our shims load inside Wine's loader and `bx-probe` only classifies imports. Taking
  their loader would be the retired native-first direction again. Not applicable.
- **Their shader recompiler, DirectStorage and XMem implementations.** Out of scope for this lane
  and owned by other tracks (D, B); their approaches differ where our receipts already exist.
  Read, not adopted.

## Licence chain

1. `macbox-gdk` is **GPL-3.0-or-later** (workspace `license` field and `LICENSE`).
2. The XMA frame decoder follows FFmpeg's `libavcodec/wmaprodec.c` and the tables follow
   `libavcodec/wmaprodata.h`, **LGPL-2.1-or-later**, used under GPL-3.0-or-later as that licence
   allows. Both vendored files keep FFmpeg's copyright lines verbatim:
   `FFmpeg copyright (c) 2007 Baptiste Coudurier, Benjamin Larsson, Ulion.` and
   `Copyright (c) 2008 - 2011 Sascha Sommer, Benjamin Larsson.` (tables: `2008 - 2009`).
3. BetterXen is **GPL-3.0-or-later**, so the vendor needs no licence change. The entry and the
   FFmpeg lines are repeated in [`THIRD_PARTY_NOTICES.md`](../../THIRD_PARTY_NOTICES.md).

## How correctness is evidenced

- **The kept upstream tests pass here.** Upstream's own run of `cargo test -p gdk-formats --lib xma`
  on this machine reported **20 passed, 0 failed, 3 ignored** (the three dropped below); the
  vendored code is that code, diffed against upstream with only the provenance header, the four lint
  allows, the four rustfmt reflows and those removals.
  Re-run inside this workspace (edition 2024, rust-version 1.100), `cargo test -p bx-xma` reports
  the lib target's `20 passed; 0 failed; 0 ignored` and the new `tests/roundtrip.rs`'s `4 passed`.
  That includes the synthetic packet/frame walkers and noise tests,
  `fast_imdct_matches_the_direct_sum` (against a direct-sum reference),
  `tabled_imdct_gives_the_same_bits` (tabled against untabled, bit-exact),
  `imdct_and_window_reconstruct_a_signal`, and seven table tests (canonical, complete, prefix-free
  codes; every entry decodes at its code; symbols address the entries they index).
- **Three upstream tests were dropped, not weakened:** `walks_saved_streams` and
  `matches_a_reference_decoder` need `*.xma`/`*.ctx`/`*.ref` files made outside the repository, and
  `imdct_throughput` is an `#[ignore]`d benchmark that prints timings. Their absence is the largest
  evidence gap below; it is stated rather than hidden.
- **Our own conformance test** (`shims/audio/xma/tests/roundtrip.rs`, 4 tests) builds a
  three-packet, four-frame stream by hand — frame B crosses a packet boundary, frame C begins 248
  bits into packet 1's payload — and pins only what holds regardless of codec internals: packet
  header fields round-trip through `packet()`; `read_frame` follows the headers, reports the written
  bit lengths, gathers `bits.div_ceil(8)` bytes, and walks the four frames in strictly increasing
  order until it terminates; `decode` appends exactly `FRAME_SAMPLES` interleaved samples per
  channel on silence and on `0xff` noise, for `Ok` and `Err`, including a bit count of `usize::MAX`;
  and repeated `flush()` calls are repeatable once the overlap is drained. It states in its own docs
  that it proves nothing about the decoded audio.

## Honest limits

- **No real XMA stream has been decoded.** This repository ships no XMA audio, so the dropped
  `matches_a_reference_decoder` (SNR > 40 dB against an external reference) is exactly the check
  that is missing. The vendored tests prove the transform, tables and framing against *independent
  synthetic* references; they do not prove sample-accurate agreement with a console or FFmpeg decode
  of a real stream.
- **Nothing calls the crate.** There is no C ABI, no `xaudio2_9.cpp` change and no new DLL; the
  guest still has no XMA path. `scripts/build-shims.sh` is unaffected.
- **Format coverage is what upstream restricted it to:** at most two channels, no LFE, subframe
  sizes 512 down to 128. Multi-stream XMA (a title splitting 5.1 into several stereo streams) is not
  modelled, and the `XMA2WAVEFORMAT`/`WAVEFORMATEXTENSIBLE` container fields (stream count, channel
  mask) are not parsed — the API takes raw packets.
- **Assumptions a reviewer should look at hardest:**
  1. **The `skip` field is untested.** `Cursor::bit` jumps other streams' packets using the previous
     packet header's 8-bit `skip`, i.e. it assumes `skip` counts the packets of other streams before
     this stream's next packet. Every upstream test and our roundtrip write `skip = 0`; the one test
     named for continuation packets uses zero too. A title that interleaves streams would exercise
     this first.
  2. **The band layout is derived per sample rate** from `CRITICAL_FREQ` and a rounding formula
     copied from FFmpeg, and the only upstream reference stream is 48 kHz. 24/32/44.1 kHz rest on
     the formula, not on a reference decode.
  3. **Error frames become silence with stream timing preserved.** `decode` zeroes the frame and
     still appends 512 samples per channel on error, so a corrupt packet is a silent frame rather
     than a dropped one. That is a defensible XAudio2 behaviour but it is a choice, not a measured
     console behaviour.
  4. **Bits past the end of the data read as zeros** (a deliberate bound in `decode` to stop a
     stereo tile header looping on zeros). Upstream found that hang by fuzzing; the bound is
     correct for termination but means a truncated frame decodes as a partly-zero frame rather than
     being rejected up front.

## Status in this tree (2 Dec 2026)

| Item | State |
| --- | --- |
| XMA2 decoder vendored as `bx-xma` | **Done.** `shims/audio/xma`, workspace member, `rlib` + `staticlib`, `std`-only. |
| Upstream tests kept | **20 of 23.** Three dropped (`walks_saved_streams`, `matches_a_reference_decoder`, `imdct_throughput`). |
| Own conformance test | **Done.** `tests/roundtrip.rs`, 4 tests. |
| Wired into the audio shim | **Not started.** No C ABI, no DLL, no `xaudio2_9.cpp` change. |
| Reference-decode evidence | **Missing.** Needs streams from an authorized title build; tracked as the follow-up's first task. |
