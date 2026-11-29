#ifndef BETTERXEN_XCRDAPI_GDEFLATE_H
#define BETTERXEN_XCRDAPI_GDEFLATE_H

#include <cstddef>

namespace bx::gdeflate {

// Decompresses one GDeflate TileStream (the stream Microsoft's DirectStorage
// GDeflate codec consumes and produces) into `output`.
//
// Format sources, both public and permissively licensed:
//   - microsoft/DirectStorage, GDeflate/GDeflate/README.md (Apache-2.0): the
//     32-way bit swizzle and the per-page stream.
//   - microsoft/DirectStorage, GDeflate/GDeflate/TileStream.h (Apache-2.0) and
//     NVIDIA/libdeflate @ gdeflate (Apache-2.0/MIT): the 8-byte tile header,
//     the tile offset table and the 64 KiB page size.
//
// `expected_output_size` is the uncompressed size the request declared. The
// header must agree with it. Returns false for any malformed stream; the
// caller reports E_DSTORAGE_DECOMPRESSION_ERROR.
bool decompress(const unsigned char* input, std::size_t input_size,
                unsigned char* output, std::size_t expected_output_size);

} // namespace bx::gdeflate

#endif
