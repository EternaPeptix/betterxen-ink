#include "gdeflate.h"

#include <cstdint>
#include <cstring>
#include <memory>
#include <new>

#include "libdeflate/libdeflate.h"

namespace bx::gdeflate {
namespace {

// GDeflate/GDeflate/config.h (Apache-2.0): one page is 64 KiB and the
// GDeflate stream id is 4.
constexpr std::size_t kTileSize = 64 * 1024;
constexpr std::size_t kHeaderSize = 8;
constexpr std::size_t kMaxTiles = 65535;
constexpr std::uint8_t kCodecId = 4;

std::uint32_t read_le32(const unsigned char* p) {
    return static_cast<std::uint32_t>(p[0]) | (static_cast<std::uint32_t>(p[1]) << 8)
        | (static_cast<std::uint32_t>(p[2]) << 16) | (static_cast<std::uint32_t>(p[3]) << 24);
}

struct Decompressor {
    libdeflate_gdeflate_decompressor* value = libdeflate_alloc_gdeflate_decompressor();
    ~Decompressor() { libdeflate_free_gdeflate_decompressor(value); }
    explicit operator bool() const { return value != nullptr; }
};

// The page arrays are allocated with nothrow: the shims build with
// -fno-exceptions, and a page count of up to 65535 is caller-controlled.
struct PageArray {
    std::unique_ptr<libdeflate_gdeflate_in_page[]> in;
    std::unique_ptr<libdeflate_gdeflate_out_page[]> out;

    bool allocate(std::size_t count) {
        in.reset(new (std::nothrow) libdeflate_gdeflate_in_page[count]());
        out.reset(new (std::nothrow) libdeflate_gdeflate_out_page[count]());
        return in != nullptr && out != nullptr;
    }
};

} // namespace

bool decompress(const unsigned char* input, std::size_t input_size,
                unsigned char* output, std::size_t expected_output_size) {
    if (!input || !output || !expected_output_size) return false;

    // GDeflate/GDeflate/TileStream.h (Apache-2.0), an 8-byte packed header:
    //   uint8  id        == 4 (kGDeflateId)
    //   uint8  magic     == id ^ 0xff
    //   uint16 numTiles
    //   uint32 tileSizeIdx : 2   (must be 1)
    //          lastTileSize: 18
    //          reserved1   : 12  (must be 0)
    if (input_size < kHeaderSize + sizeof(std::uint32_t)) return false;
    if (input[0] != kCodecId || input[1] != static_cast<unsigned char>(kCodecId ^ 0xff)) return false;
    const std::uint32_t num_tiles = static_cast<std::uint32_t>(input[2])
        | (static_cast<std::uint32_t>(input[3]) << 8);
    if (!num_tiles || num_tiles > kMaxTiles) return false;
    const std::uint32_t packed = read_le32(input + 4);
    if ((packed & 3u) != 1u) return false; // tileSizeIdx
    if (packed >> 20) return false;        // reserved1
    const std::uint32_t last_tile_size = (packed >> 2) & 0x3ffffu;
    if (last_tile_size > kTileSize) return false;

    // TileStream::GetUncompressedSize(): every tile but the last is 64 KiB,
    // and a zero lastTileSize means the final tile is full as well.
    const std::size_t full_tiles_size = (num_tiles - 1) * kTileSize;
    const std::size_t last_size = last_tile_size ? last_tile_size : kTileSize;
    if (full_tiles_size + last_size != expected_output_size) return false;

    // The offset table follows the header. Microsoft's GDeflateCompress.cpp
    // writes tilePtrs[i] = the cumulative page offset of tile i, then
    // overwrites tilePtrs[0] with the **compressed size of the last tile**.
    // Microsoft's GDeflateDecompress.cpp therefore computes, per tile:
    //     tileOffset = tileIndex > 0 ? tileOffsets[tileIndex] : 0;
    //     nbytes     = tileIndex < numItems - 1
    //                      ? tileOffsets[tileIndex + 1] - tileOffset
    //                      : tileOffsets[0];
    // The last tile's length is the raw table[0] value, **not** table[0]
    // minus the last tile's offset. Subtracting the offset goes negative for
    // any stream whose pages differ in size, which is the common case.
    const std::size_t table_size = num_tiles * sizeof(std::uint32_t);
    if (input_size < kHeaderSize + table_size) return false;
    const unsigned char* table = input + kHeaderSize;
    const unsigned char* data = table + table_size;
    const std::size_t data_size = input_size - kHeaderSize - table_size;
    const std::uint32_t last_tile_bytes = read_le32(table);

    PageArray pages;
    if (!pages.allocate(num_tiles)) return false;
    for (std::uint32_t i = 0; i < num_tiles; ++i) {
        const std::uint32_t offset = i ? read_le32(table + i * 4) : 0;
        const std::uint32_t nbytes = i + 1 < num_tiles
            ? read_le32(table + (i + 1) * 4) - offset
            : last_tile_bytes;
        if (offset > data_size || nbytes > data_size - offset) return false;
        pages.in[i].data = data + offset;
        pages.in[i].nbytes = nbytes;

        pages.out[i].data = output + static_cast<std::size_t>(i) * kTileSize;
        pages.out[i].nbytes = i + 1 < num_tiles ? kTileSize : last_size;
    }

    Decompressor decompressor;
    if (!decompressor) return false;
    // `decompress_ex` does **not** report how many bytes each page produced and
    // does not require a page to fill its output slice, so a page that decodes
    // short would silently leave the rest of the destination untouched. Decompress
    // one page at a time through the form that returns the produced length, and
    // require it to match the slice exactly. That total is also the only check
    // that the stream really fills `expected_output_size`.
    std::size_t produced_total = 0;
    for (std::uint32_t i = 0; i < num_tiles; ++i) {
        std::size_t produced = 0;
        if (libdeflate_gdeflate_decompress(decompressor.value, &pages.in[i], 1, pages.out[i].data,
                                          pages.out[i].nbytes, &produced)
            != LIBDEFLATE_SUCCESS) {
            return false;
        }
        if (produced != pages.out[i].nbytes) return false;
        produced_total += produced;
    }
    return produced_total == expected_output_size;
}

} // namespace bx::gdeflate
