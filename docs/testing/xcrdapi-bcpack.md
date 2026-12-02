# XCRDAPI BCPack Conformance

`test_xcrdapi_bcpack` exercises the inferred Xbox DirectStorage interfaces in
`XCRDAPI.dll`: `DStorageGetFactory`, `CreateQueueX`, and
`IDStorageQueueX::EnqueueRequest` (vtable slot 3).

## Positive stream

The 104-byte compressed source is generated and pinned by the Rust test
`builtin_bc1_stream_for_the_conformance_fixture` in
`shims/xcrdapi/bcpack/src/lib.rs`. It uses `Tables::builtin()`, not the
constructed uniform tables used by the older vendored tests. The record has
zero references, RGB565 endpoint residuals 1 through 6, and quadrant symbols
`0x00`, `0x11`, `0x22`, `0x33`.

The fixture independently re-derives the expected 8-byte BC1 block from those
residuals and the shipped rank1 values (`85`, `149`, `51`, `94`). It does not
call the decoder to obtain its expectation. The pinned result is
`43 08 a6 20 aa ea 71 a1`.

## Negative gates

A half-stream must return `E_FAIL` and leave the destination sentinel
unchanged. BC2 must return `E_NOTIMPL`; it is not copied through.

## Run

```sh
scripts/build-shims.sh
BX_LOG_LEVEL=info target/debug/bx-cli run \
  --bottle betterxen --backend d3dmetal \
  --shims build-shims/bin --log /tmp/bx-bcpack.jsonl \
  --exe build-shims/bin/test_xcrdapi_bcpack.exe
```

Measured on the real CrossOver + D3DMetal host (2026-12-02), exit 0:

```text
gate bcpack.roundtrip pass compressed=104 decompressed=8 hr=0x00000000
gate bcpack.bytes pass expected=4308a620aaea71a1 got=4308a620aaea71a1
gate bcpack.malformed pass compressed=52 hr=0x80004005
gate bcpack.malformed_unchanged pass bytes=8
gate bcpack.unsupported pass bc=2 hr=0x80004001
PASS test_xcrdapi_bcpack compressed=104 decompressed=8 failures=0
```

This is a synthetic builtin-table stream, not a real title asset. No
Microsoft `BCPack.dll` reference comparison has run.
