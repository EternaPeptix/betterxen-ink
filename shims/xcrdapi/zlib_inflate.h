#pragma once

/*
 * A zlib stream decoder written from the public specifications: IETF RFC 1950 (the zlib
 * wrapper and its Adler-32 check) and RFC 1951 (deflate: stored, fixed-Huffman and
 * dynamic-Huffman blocks, 32 KiB window). No third-party code.
 *
 * Used for DirectStorage requests whose DSTORAGE_REQUEST_OPTIONS.ZlibDecompress bit is set
 * (authorized GDK documentation: RFC 1950 streams, full 32 KiB window, compressed size smaller
 * than the decompressed size).
 */

#include <cstddef>
#include <cstdint>

enum class BxInflateResult {
    ok,
    bad_header,       // not an RFC 1950 header, or a preset dictionary is required
    bad_data,         // malformed deflate data
    truncated,        // the input ended before the final block
    output_mismatch,  // the stream does not produce exactly `output_size` bytes
    bad_checksum,     // Adler-32 of the output does not match the stream trailer
};

/* Decodes `input` into exactly `output_size` bytes at `output`. */
BxInflateResult bx_zlib_inflate(const uint8_t* input, size_t input_size, uint8_t* output, size_t output_size);

const char* bx_inflate_result_name(BxInflateResult result);
