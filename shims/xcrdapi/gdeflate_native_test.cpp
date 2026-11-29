// Native harness for shims/xcrdapi/gdeflate.cpp: the same translation unit the
// shim DLL builds, compiled for the host so the codec can be exercised without
// Wine. Not part of the CMake build.
#include "gdeflate.h"
#include "gdeflate_fixtures.h"

#include <cstdio>
#include <cstring>
#include <vector>

namespace {

int failures = 0;

void expect(bool condition, const char* what) {
    if (!condition) {
        std::fprintf(stderr, "native gdeflate: FAIL %s\n", what);
        ++failures;
    }
}

bool decodes(const unsigned char* in, std::size_t in_size, unsigned char* out, std::size_t out_size) {
    return bx::gdeflate::decompress(in, in_size, out, out_size);
}

} // namespace

int main() {
    {
        std::vector<unsigned char> out(64, 0xA5);
        expect(decodes(kStoredPage, sizeof(kStoredPage), out.data(), out.size()), "64-byte page decodes");
        bool match = true;
        for (unsigned i = 0; i < 64; ++i) {
            if (out[i] != static_cast<unsigned char>(i * 17u + 3u)) match = false;
        }
        expect(match, "64-byte page matches i*17+3");
    }
    {
        constexpr std::size_t n = 70000;
        std::vector<unsigned char> out(n, 0xA5);
        expect(decodes(kTwoPage, sizeof(kTwoPage), out.data(), out.size()), "two-page stream decodes");
        bool match = true;
        for (std::size_t i = 0; i < n; ++i) {
            if (out[i] != static_cast<unsigned char>(kTwoPageSource[i % kTwoPageSourcePeriod])) match = false;
        }
        expect(match, "two-page stream matches the repeating source");
    }
    {
        // Two tiles with *different* compressed page sizes. Microsoft's
        // GDeflateDecompress.cpp uses the raw table[0] as the last tile's
        // length; a decoder that subtracts the last tile's offset instead
        // rejects this stream. The expected bytes come from the documented
        // source rule, not from the decoder.
        constexpr std::size_t n = kUnequalPagesFullTile + kUnequalPagesLastTile;
        std::vector<unsigned char> out(n, 0xA5);
        expect(decodes(kUnequalPages, sizeof(kUnequalPages), out.data(), out.size()),
               "unequal-page stream decodes");
        bool match = true;
        for (std::size_t i = 0; i < kUnequalPagesFullTile; ++i) {
            if (out[i] != static_cast<unsigned char>(i % 251)) match = false;
        }
        for (std::size_t i = 0; i < kUnequalPagesLastTile; ++i) {
            if (out[kUnequalPagesFullTile + i]
                != static_cast<unsigned char>(kUnequalPagesSource[i % kUnequalPagesSourcePeriod])) {
                match = false;
            }
        }
        expect(match, "unequal-page stream matches the source rules");
    }
    {
        // A stream whose header claims a full 64 KiB tile while its only page
        // decodes to 64 bytes must be refused. libdeflate's decompress_ex does
        // not report a per-page length and accepts a page that decodes short,
        // so without the explicit per-page check the destination would be left
        // 65472 bytes untouched and the caller would see success.
        constexpr std::size_t claimed = 65536;
        std::vector<unsigned char> short_stream(kStoredPage, kStoredPage + sizeof(kStoredPage));
        short_stream[4] = 0x01;  // tileSizeIdx = 1
        short_stream[5] = 0x00;  // lastTileSize = 0 -> header implies a full 64 KiB tile
        short_stream[6] = 0x00;
        short_stream[7] = 0x00;
        std::vector<unsigned char> out(claimed, 0xA5);
        expect(!decodes(short_stream.data(), short_stream.size(), out.data(), claimed),
               "a page that decodes short of its slice is refused");
        expect(out[0] == 0x03 && out[63] == 0x32, "the short page still decoded its own bytes");
    }
    {
        // Trailing-byte and truncated variants must be refused, not guessed.
        std::vector<unsigned char> truncated(kStoredPage, kStoredPage + 16);
        std::vector<unsigned char> out(64, 0);
        expect(!decodes(truncated.data(), truncated.size(), out.data(), out.size()), "truncated stream refused");
        expect(!decodes(kStoredPage, sizeof(kStoredPage), out.data(), 32), "declared size mismatch refused");
        std::vector<unsigned char> wrong(kStoredPage, kStoredPage + sizeof(kStoredPage));
        wrong[0] = 0x05;
        expect(!decodes(wrong.data(), wrong.size(), out.data(), out.size()), "bad codec id refused");
    }
    if (failures) {
        std::fprintf(stderr, "native gdeflate: %d failure(s)\n", failures);
        return 1;
    }
    std::puts("native gdeflate: passed");
    return 0;
}
