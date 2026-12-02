# What BetterXen takes from MacBox GDK's BCPack decoder

Audited: [`0xjohnnydev/macbox-gdk`](https://github.com/0xjohnnydev/macbox-gdk) at commit
`5064fd82dc0a50f9594c6e48c16f2312000b4de9`, 2 Dec 2026, **GPL-3.0-or-later**. This is the one
upstream take of this audit: `crates/gdk-formats/src/{bcpack.rs,bcpack-tables.bin}` is vendored
into `shims/xcrdapi/bcpack` (`crate bx-bcpack`). Everything else in their tree is read for
comparison only and not adopted.

Their stack and ours aim at the same problem — run a console-compiled Xbox title on Apple Silicon
through Wine + Rosetta 2 + D3DMetal — but they own the whole vertical stack and we integrate:

|  | MacBox GDK | BetterXen |
| --- | --- | --- |
| Runtime | Their own PE32+ loader and GDK runtime libraries (`gdk-loader`, `gdk-pe`, `gdk-hle`) | Externally installed CrossOver 26.3 + D3DMetal 3.0; our shims sit inside Wine's loader |
| GPU | Native Metal backend (`MACBOX_GPU=metal`) with D3DMetal as a fallback | D3DMetal only (ADR 0005) |
| Shaders | RDNA 2 → DXIL and RDNA 2 → Metal IR | RDNA 2 → HLSL → DXIL (DXC) |
| DirectStorage | BCPack decoder in `gdk-formats` | `XCRDAPI.dll` names `compression_bcpack` but **stub-logs** `EnqueueRequest_bcpack` |
| Evidence | `cargo test --workspace`, synthetic Metal tests under Wine, per-switch docs | conformance receipts (`accept-m3/4/5.sh`), reviewed |

## What was adopted, and why

**The BCPack decoder and its format tables, faithfully.** `shims/xcrdapi/bcpack` carries their
`bcpack.rs` (1,609 lines upstream; 1,564 after the two test removals and provenance header) as
`src/lib.rs`, and the 77,982-byte `bcpack-tables.bin` as `src/bcpack-tables.bin`. The crate is
`std`-only, `crate-type = ["rlib", "staticlib"]`, and a workspace member so it builds and tests
here. It gives BetterXen its first decoder for the DirectStorage texture compression format: 12
or 16 interleaved rANS lanes, 128 static models, per-format dictionaries, two back-references per
block plus residuals, for BC1 and BC3–BC7 (BC2 is unsupported).

Why vendoring rather than a re-implementation in our own words: the lane schedule, reciprocal
rANS models, dictionaries and BC6H/BC7 bit layouts are a single tightly coupled format
implementation. A paraphrase would be a new decoder with new bugs and no stronger provenance.
This is the case the [VIctory/Halfwave audit](victory-halfwave-adaptation-audit.md)'s closing
rule anticipates — a direct port that names the file and commit in `THIRD_PARTY_NOTICES.md` —
and the licence is identical to ours. It is a **vendor, not a rewrite**: the local diff is a
provenance header, rustfmt reflows, and removal of two `#[ignore]` tests. No `#[allow]` was
needed. No algorithm, public item, constant or kept test body changed.

The alternative was to adapt it into `xcrdapi.cpp` directly. It stays a Rust crate because the
code is Rust, because its tests are the correctness evidence, and because a follow-up can link
the `staticlib` into the guest shim without translating the decoder by hand.

## What was deliberately not adopted, and why

- **The native Metal backend** (`MACBOX_GPU=metal`, their `target/metal` bridge built by
  `setup.sh`). It bypasses D3D12 and D3DMetal and owns command encoding, residency, presentation
  and MetalFX pacing. That is the architecture [ADR 0005](../adr/0005-crossover-hybrid-direction.md)
  replaced with the CrossOver hybrid direction, and adopting it would mean maintaining a second
  graphics stack per title. Our M3/M4/M5 receipts are all on D3DMetal. Not applicable.
- **Their patched CrossOver/Wine** (`tools/macos/patches/wineserver-view-tree.patch`, built by
  `setup.sh`). BetterXen uses an externally installed, unmodified CrossOver 26.3 and does not patch,
  rebuild or redistribute Wine; the [CrossOver licensing review](crossover-licensing.md) is why.
  A patch we do not own is also a support burden we cannot test on a user's machine. Not applicable.
- **Their PE32+ loader and GDK runtime libraries** (`gdk-loader`, `gdk-pe`, `gdk-hle`,
  `gdk-pipeline`). [ADR 0006](../adr/0006-retire-in-tree-native-workspace.md) retired in-tree
  native loading; our shims load inside Wine's loader and `bx-probe` only classifies imports.
  Taking their loader would be the retired native-first direction again. Not applicable.
- **Their shader compiler.** Track D owns our RDNA 2 → HLSL → DXIL pipeline and its reviewed
  conformance evidence. Their shader recompiler is a different architecture and out of scope for
  this decoder vendor. Read, not adopted.
- **Their XMA decoder and other format/runtime code.** Separate tracks and separate provenance
  decisions; not needed by BCPack. Read, not adopted.

## Licence chain

1. `macbox-gdk` is **GPL-3.0-or-later** (workspace `license` field and `LICENSE`).
2. The vendored source is attributed to the macbox-gdk authors (`0xjohnnydev`); upstream's
   `bcpack.rs` carries no separate copyright header. Its comment that BC6H modes 13 and 14 write
   high base bits in ascending order, "what the console's packer does", is retained verbatim.
3. `bcpack-tables.bin` is bundled constants of the format: 128 static rANS models, index rank
   tables, BC7 control codes and per-format dictionaries. It is loaded by
   `include_bytes!("bcpack-tables.bin")`, exactly as upstream does.
4. BetterXen is **GPL-3.0-or-later**, so the vendor needs no licence change. The entry and
   attribution are repeated in [`THIRD_PARTY_NOTICES.md`](../../THIRD_PARTY_NOTICES.md).

## How correctness is evidenced

- **The kept upstream tests pass here.** The task's upstream run of
  `cargo test -p gdk-formats --lib bcpack` on this machine reported **11 passed, 0 failed,
  1 ignored** (the ignored benchmark). The vendored code is that code, diffed against upstream
  with only the provenance header, rustfmt reflows and the removals below. Re-run inside this
  workspace (edition 2024, rust-version 1.100), `cargo test -p bx-bcpack` reports the lib
  target's **10 passed; 0 failed; 0 ignored** and `tests/roundtrip.rs`'s **1 passed**.
- **Ten upstream tests are kept:** `builtin_tables_parse`,
  `payload_step_matches_the_reference_decode`, `bucket_lookup_matches_a_scan_of_the_starts`,
  `every_layout_round_trips_through_the_lanes`,
  `lanes_take_bytes_in_schedule_order_and_long_fragments`, `malformed_input_is_an_error`,
  `noise_never_panics`, `bc1_endpoint_prediction_and_quadrant_order`,
  `bc4_blocks_with_and_without_references`, and `bc7_mode6_block`. These cover synthetic
  streams, rANS steps against a reference, bucket lookup, lane layouts, malformed input and
  noise without panics.
- **Two upstream tests were dropped, not weakened:** `bcpack_throughput` is an `#[ignore]`d
  benchmark that prints timings; `reference_chunks` is `#[ignore]`d and reads
  `MACBOX_BCPACK_TABLES` / `MACBOX_BCPACK_CASES` environment variables and files outside the
  crate. Their absence is an evidence gap, stated rather than hidden.
- **The Windows reference comparison was not vendored.** `crates/gdk-formats/tests/gdk_bcpack.rs`
  is `#![cfg(windows)]` and requires the user's Microsoft `BCPack.dll` from
  `GXDK/bin/Scarlett`. Neither this macOS host nor 512S2 has that DLL, so the comparison
  **cannot run here**. Running it on a Windows/GXDK host is the follow-up's first job.
- **Our own conformance test** (`shims/xcrdapi/bcpack/tests/roundtrip.rs`, 1 test) pins the
  bundled blob's 77,982-byte size and SHA-256
  `1f1d4760419202bb5672f0c428ce51e456b5d08fbaec8f371d043fd94e01c36b`, verifies
  `Tables::builtin()`, and feeds a hand-built 16-byte stream to `decode` for every accepted BC
  number (1, 3, 4, 5, 6, 7), requiring `Ok` or `Err` without a panic. Its docs state that it
  does **not** validate a real BCPack stream or byte-exact texture output.

## Honest limits

- **No real BCPack stream has been decoded.** This repository ships no BCPack texture data, so
  the dropped `reference_chunks` and the unrun Microsoft `BCPack.dll` comparison are exactly the
  checks that are missing. The vendored tests prove synthetic lane/model/block behaviour; they
  do not prove agreement with a console or Microsoft's decoder on title data.
- **Nothing calls the crate.** There is no C ABI, no `xcrdapi.cpp` change and no new DLL;
  `XCRDAPI.dll` still stub-logs `EnqueueRequest_bcpack`, and `scripts/build-shims.sh` is
  unaffected.
- **BC2 is not implemented**, matching upstream's statement that no title data uses it. The
  decoder accepts only BC1 and BC3–BC7.
- **Assumptions a reviewer should look at hardest:**
  1. **The shipped tables are exercised for parsing and bucket lookup, but not for a real
     decode.** `builtin_tables_parse` and `bucket_lookup_matches_a_scan_of_the_starts` use the
     bundled blob; the stream/block tests construct synthetic tables. A wrong dictionary entry,
     rank table or BC7 control word in the real blob could therefore survive every test here.
  2. **The lane scheduler assumes valid streams only ask for input after the end when finished.**
     `lanes()` ignores `fetch()` returning `None` and relies on a four-round idle bound to
     report an error. Noise testing checks termination, not correctness of partially decoded output on
     truncated streams.
  3. **Back-references depend on dictionary/history indexing invariants.** `pick()` indexes
     `dictionary[r - i - 1]` for references before block zero; the synthetic tests cover only a
     small subset of the 255-entry dictionaries and 256-block history. Real-stream coverage is
     needed to validate the dictionary contract.
  4. **BC6H/BC7 bit writers truncate fields at 128 bits by construction.** `Bits::put` ignores
     writes at or beyond bit 128 while advancing `at`; the tests pin selected synthetic blocks,
     not every mode/partition/rotation combination. A layout error in an uncovered mode could
     produce a 128-bit block without an error.

## Status in this tree (2 Dec 2026)

| Item | State |
| --- | --- |
| BCPack decoder vendored as `bx-bcpack` | **Done.** `shims/xcrdapi/bcpack`, workspace member, `rlib` + `staticlib`, `std`-only. |
| Upstream tests kept | **10 of 12.** Two dropped (`bcpack_throughput`, `reference_chunks`). |
| Own conformance test | **Done.** `tests/roundtrip.rs`, 1 test. |
| Wired into `XCRDAPI.dll` | **Not started.** No C ABI, no DLL, no `xcrdapi.cpp` change. |
| Microsoft `BCPack.dll` reference evidence | **Missing.** Cannot run on this host or 512S2; the follow-up's first task. |
