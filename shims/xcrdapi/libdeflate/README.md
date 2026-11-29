# Vendored NVIDIA libdeflate GDeflate decoder

Source: https://github.com/NVIDIA/libdeflate/tree/gdeflate

Pinned commit: `8ba9502fb30d2bf728592d121f0d402e40c8cb05`.

The GDeflate additions are Apache-2.0; the underlying libdeflate code is MIT.
`COPYING` contains the libdeflate license. Source files retain their SPDX
notices. Only decompression sources and their headers are vendored.

Local compatibility change: `common/compiler_gcc.h` does not define the
`_rotr64` macro on Windows, because MinGW's `stdlib.h` declares that intrinsic.
