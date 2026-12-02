# bx-bcpack

A `std`-only Rust BCPack decoder for DirectStorage-compressed BC textures.
It decodes BC1 and BC3–BC7 (BC2 is unsupported), using 12 or 16 interleaved
rANS lanes, 128 static models, per-format dictionaries, two back-references
per block, and residuals. The 77,982-byte table blob contains constants of
the format: models, rank tables, BC7 control codes, and dictionaries.

## Provenance and licence

Vendored from [`0xjohnnydev/macbox-gdk`](https://github.com/0xjohnnydev/macbox-gdk)
at commit `5064fd82dc0a50f9594c6e48c16f2312000b4de9`:

- `crates/gdk-formats/src/bcpack.rs` → `src/lib.rs`
- `crates/gdk-formats/src/bcpack-tables.bin` → `src/bcpack-tables.bin`

macbox-gdk and BetterXen are both **GPL-3.0-or-later**. Upstream attribution
is to the macbox-gdk authors (`0xjohnnydev`); the source has no separate
copyright header. The comment attributing BC6H modes 13/14's high-base-bit
order to the console's packer is retained. See `THIRD_PARTY_NOTICES.md` and
`docs/research/bcpack-adoption-audit.md`.

## Public API

- `Tables::builtin() -> Result<Tables, Error>` parses the bundled tables.
- `Tables::parse(bytes: &[u8]) -> Result<Tables, Error>` parses an exact
  `TABLES_SIZE`-byte table file supplied by the caller.
- `decode(bc: u8, src: &[u8], dst: &mut [u8], tables: &Tables) -> Result<(), Error>`
  decodes `bc` 1 or 3–7 into a nonempty, whole-block destination. The stream
  has no header or output size; trailing bytes are ignored and truncation is
  an error.

The crate builds as `rlib` and `staticlib`, with no dependencies outside
`std`. `src/c_api.rs` exports `bx_bcpack_decode`, a panic-catching C ABI
used internally by `XCRDAPI.dll`; it returns `S_OK`, `E_NOTIMPL` for BC2 or
another unsupported format, and `E_FAIL` for invalid arguments, malformed
streams, table-parse failures, or a caught panic.

## Tests

```sh
cargo test -p bx-bcpack
```

Ten upstream unit tests are kept: `builtin_tables_parse`,
`builtin_bc1_stream_for_the_conformance_fixture` (ours: builds a 104-byte
BC1 stream from `Tables::builtin()` and pins the 8-byte block it decodes to,
so `test_xcrdapi_bcpack` has a byte-exact positive case),
`payload_step_matches_the_reference_decode`,
`bucket_lookup_matches_a_scan_of_the_starts`,
`every_layout_round_trips_through_the_lanes`,
`lanes_take_bytes_in_schedule_order_and_long_fragments`,
`malformed_input_is_an_error`, `noise_never_panics`,
`bc1_endpoint_prediction_and_quadrant_order`,
`bc4_blocks_with_and_without_references`, and `bc7_mode6_block`.

Dropped upstream tests:

- `bcpack_throughput`: an `#[ignore]` benchmark, not a correctness test.
- `reference_chunks`: `#[ignore]`; requires `MACBOX_BCPACK_TABLES` and
  `MACBOX_BCPACK_CASES` environment variables and externally generated files.

The Windows-only `crates/gdk-formats/tests/gdk_bcpack.rs` was **not**
vendored. It is `#![cfg(windows)]` and needs the user's Microsoft
`BCPack.dll` from `GXDK/bin/Scarlett`. Neither this macOS host nor 512S2 has
that DLL, so the reference comparison **cannot run here**. Running it on a
Windows/GXDK host is the follow-up's first job.

Our independent `tests/roundtrip.rs` pins the table size and SHA-256 and
checks that a hand-built stream returns `Ok` or `Err` without panicking for
every accepted BC number. It does **not** validate a real BCPack stream or
byte-exact texture output.

## Local vendor changes

The upstream file is 1,609 lines; the vendored `src/lib.rs` is 1,564 lines.
The complete source diff is only:

1. A 14-line provenance module header.
2. Removal of the two ignored tests above (59 lines including docs/attributes).
3. Rustfmt reflows in the vendored source: `pick`'s signature, `zz`'s body,
   `Widths`'s constructor return, `add_index`'s `up` closure, `nibbles`'s
   conditional return, `ANCHOR2`/`ANCHOR3A`/`ANCHOR3B`, `BC6_LAYOUT` entries,
   `wide`, `field`, and `reference_decode`'s tuple binding.

No `#[allow]` was needed. No algorithm, public item, constant, or kept test
body changed. `Tables::builtin()` already used
`include_bytes!("bcpack-tables.bin")`, so the blob path is unchanged.

## Honest limits

`XCRDAPI.dll` links `libbx_bcpack.a` and decodes Xbox
`IDStorageQueueX::EnqueueRequest` BCPack requests (BC1 and BC3–BC7). The
`test_xcrdapi_bcpack` fixture round-trips the 104-byte builtin-table BC1
stream on the real CrossOver host and checks malformed-input and BC2
refusals. No Microsoft `BCPack.dll` reference comparison has run, and no
real title stream has been decoded; those remain the key evidence gaps.
