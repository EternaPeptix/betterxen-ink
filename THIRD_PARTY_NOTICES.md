# Third-party notices

BetterXen's own source is `GPL-3.0-or-later`. The active launcher uses `libc` 0.2.191 (`ccc2ff4aaab962f7fde7b8edda7379c045b1ca12`) for POSIX signals and file locks, under its MIT option. Preserve the Rust Project Developers notice and permission text. Private build bundles include the unmodified locked libc source and notices.

The memory guard and stall/memory-settle concepts in `launcher/crates/bx-runtime` are inherited from BetterXen #405: attributed Rust reimplementations of contributor-owned supervision concepts from skakwy/victory-mac at `22b3f8e45a59`, GPL-3.0, used with the author's permission as recorded in the [donor per-component audit](https://github.com/MacosPorters/betterxen/blob/b42133add913297690dbade1941916f4ce0b666a/docs/research/upstream-integration-audit.md). No game-facing implementation is copied. The excluded `victory-shader` compiler is not imported.

Original conformance workloads are built with external llvm-mingw 20261117 (archive SHA-256 `98d340bbb8d46b09ad6886ffba88bd9d5415e131c316de48e6bd7647377446aa`). Its wrappers are ISC; LLVM and MinGW compiler/runtime components carry separate terms. Compiler binaries are not bundled. Windows workload bundles preserve the unmodified LLVM/MinGW notices for linked runtime support. Microsoft DXC v1.9.2609 is an external, checksum-pinned Windows guest tool; its executable and DLLs are never bundled. Details: [selected source review](docs/research/maintainer-upstream-review.md).

## BetterXen contributor work carried from #405

These are contributions to BetterXen under `GPL-3.0-or-later`, not third-party code. They were moved onto the six-track layout, so their original commits are not in the new history. The sign-offs recorded in the original commits are:

```text
ce9c10a  Signed-off-by: Adeeb Rahman <therealabeeb@icloud.com>
0427465  Signed-off-by: Bartosz Szczepański <bartosz.szczepanski@hotmail.com>
```

| Contributor | Original commit | Carried to |
| --- | --- | --- |
| Adeeb Rahman | [`ce9c10a`](https://github.com/MacosPorters/betterxen/commit/ce9c10a3ab4e2c476bf8ab568688089e1edbd19e) | `tests/conformance/optional/d3d11-compute/` (D3D11 compute-buffer readback workload) |
| Bartosz Szczepański | [`0427465`](https://github.com/MacosPorters/betterxen/commit/042746554c808dafe48b76b765efd872545429bd) | `launcher/crates/bx-runtime/src/host.rs` and `run.rs` (GPU wired-memory fields in receipts and run records) |

## Vendored: NVIDIA libdeflate GDeflate decoder

`XCRDAPI.dll`'s GDeflate decompression uses a vendored, decompression-only copy of
[NVIDIA/libdeflate](https://github.com/NVIDIA/libdeflate) at branch `gdeflate`, pinned commit
`8ba9502fb30d2bf728592d121f0d402e40c8cb05`, under `shims/xcrdapi/libdeflate/` (36 files). The
underlying libdeflate code is **MIT** (Eric Biggers, 2016); the GDeflate additions are
**Apache-2.0** (NVIDIA / Microsoft). `shims/xcrdapi/libdeflate/COPYING` carries the MIT text and
the source files keep their SPDX notices. One local compatibility change is recorded in that
directory's `README.md`: `common/compiler_gcc.h` does not define the `_rotr64` macro on Windows
because MinGW's `stdlib.h` already declares that intrinsic.

The stream format follows Microsoft's [DirectStorage](https://github.com/microsoft/DirectStorage)
`GDeflate/GDeflate/` reference material (`TileStream.h`, `GDeflateDecompress.cpp`, `README.md`,
**Apache-2.0**). Those files are read as specification; no source from them is copied. No
commercial game data is used, and the compressed test fixtures are produced by the reference
compressor from original synthetic input.

## Vendored: MacBox GDK BCPack decoder

`shims/xcrdapi/bcpack` vendors the BCPack decoder from
[0xjohnnydev/macbox-gdk](https://github.com/0xjohnnydev/macbox-gdk), pinned commit
`5064fd82dc0a50f9594c6e48c16f2312000b4de9`, under **GPL-3.0-or-later**. The vendored files are
`crates/gdk-formats/src/bcpack.rs` (as `src/lib.rs`) and
`crates/gdk-formats/src/bcpack-tables.bin` (as `src/bcpack-tables.bin`, 77,982 bytes). Upstream
attribution is to the macbox-gdk authors (`0xjohnnydev`); the source carries no separate copyright
header. The comment attributing BC6H modes 13/14's high-base-bit order to the console's packer is
retained verbatim. The table blob contains constants of the format: static rANS models, rank
tables, BC7 control codes and per-format dictionaries. BetterXen is also GPL-3.0-or-later. Local
changes are limited to a provenance header, rustfmt reflows and removal of two ignored tests, as
recorded in the crate README and [BCPack adoption audit](docs/research/bcpack-adoption-audit.md).
The Windows-only Microsoft `BCPack.dll` comparison was not vendored and cannot run on this host.
## Vendored: XMA2 audio decoder from macbox-gdk

`shims/audio/xma` (`crate bx-xma`) is a faithful vendor of the XMA2 decoder from
[`0xjohnnydev/macbox-gdk`](https://github.com/0xjohnnydev/macbox-gdk) at commit
`5064fd82dc0a50f9594c6e48c16f2312000b4de9`: `crates/gdk-formats/src/xma.rs` (1,862 lines) becomes
`src/lib.rs` and `crates/gdk-formats/src/xma/tables.rs` (1,137 lines) becomes `src/tables.rs`.
macbox-gdk is **GPL-3.0-or-later**, the same licence as this workspace. The only local changes are
the provenance headers, four `#[allow(clippy::needless_range_loop)]` attributes, four rustfmt
reflows, and the removal of three `#[ignore]` tests that need files outside the repository; all are
listed in that crate's `README.md`.

The frame decoder follows FFmpeg's `libavcodec/wmaprodec.c` and the tables follow
`libavcodec/wmaprodata.h` (**LGPL-2.1-or-later**, used under GPL-3.0-or-later as that licence
allows), with these copyright lines kept verbatim in both files and repeated here:

```text
FFmpeg copyright (c) 2007 Baptiste Coudurier, Benjamin Larsson, Ulion.
Copyright (c) 2008 - 2011 Sascha Sommer, Benjamin Larsson.
```

`Copyright (c) 2008 - 2009 Sascha Sommer` is the range `src/tables.rs` states. Nothing links the
crate yet — it adds no DLL and no guest decode path. Details: [XMA adoption
audit](docs/research/xma-adoption-audit.md).

## Generated data: LLVM AMDGPU opcode tables and instruction vectors

`shader-transpiler/crates/gfx10-translate` (Branch D2, ported from upstream
commit `5c3d4df8` / PR #714) carries **generated facts**, not vendored LLVM
source:

- `src/opcodes.rs` is `@generated` by `scripts/console-shader/gen_opcodes.py`
  from Homebrew **LLVM 23.1.6** (`llvm-mc`, gfx1030 with gaps filled from
  gfx1010). Its header states: *"Do not edit. Facts only: opcode number ->
  mnemonic, per encoding format, as named by the public LLVM AMDGPU
  disassembler (Apache-2.0 WITH LLVM-exception)."*
- `tests/llvm_vectors.txt` (**127** instruction vectors - 129 lines, two of them
  `#` provenance comments) is generated by
  `scripts/console-shader/gen_llvm_vectors.py`: each line is instruction words
  plus the text `llvm-mc` prints for them.

LLVM and `llvm-mc` are licensed **Apache-2.0 WITH LLVM-exception**
(<https://llvm.org/docs/DeveloperPolicy.html#new-llvm-project-license-framework>).
Only the generated opcode-number/mnemonic facts, buffer-format tables, and
instruction vectors are committed; **no LLVM source code is vendored**, and
`llvm-mc` is an external build-time tool that is never bundled. The crate
itself is `GPL-3.0-or-later` like the rest of the workspace and has **zero
Rust dependencies**.

## External Host Tools & Runtime Dependencies (Never Bundled)

| Component | Role | Licensing & Provenance |
| --- | --- | --- |
| CrossOver / Wine | External macOS Windows compatibility runtime | Proprietary product with FOSS subcomponents; externally installed by the user and never bundled. See [docs/research/crossover-licensing.md](docs/research/crossover-licensing.md). |
| Apple D3DMetal & Rosetta 2 | External Direct3D-to-Metal and x86-64 translation | Proprietary Apple components under Apple's license terms; externally installed and never bundled. |
| `mingw-w64` & CMake | Developer cross-compilation toolchain for x86-64 PE32+ shims | Installed externally via Homebrew (`brew install mingw-w64 cmake`) for building `shims/` and `tests/conformance/`. |

Historical third-party notices for the retired native-first workspace (including AMD RDNA 2 ISA metadata, `bitflags`, and `objc2-*`) remain preserved at Git tag `native-first-final` and are summarized in [docs/licenses.md](docs/licenses.md).
