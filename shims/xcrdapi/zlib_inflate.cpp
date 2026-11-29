/* zlib (RFC 1950) / deflate (RFC 1951) decoder; see zlib_inflate.h. */
#include "zlib_inflate.h"

namespace {

struct Bits {
    const uint8_t* data;
    size_t size;
    size_t pos = 0;      // next byte
    uint32_t buffer = 0;
    int count = 0;       // valid bits in buffer
    bool overrun = false;

    // RFC 1951 3.1.1: data elements are packed starting with the least significant bit.
    uint32_t get(int n) {
        while (count < n) {
            if (pos >= size) {
                overrun = true;
                return 0;
            }
            buffer |= static_cast<uint32_t>(data[pos++]) << count;
            count += 8;
        }
        const uint32_t value = buffer & ((n == 32) ? 0xFFFFFFFFu : ((1u << n) - 1u));
        buffer >>= n;
        count -= n;
        return value;
    }
    void align_to_byte() {
        buffer >>= (count & 7);
        count -= (count & 7);
    }
};

constexpr int kMaxBits = 15;

// Canonical Huffman decoding (RFC 1951 3.2.2): counts per code length and symbols sorted by code.
struct Huffman {
    uint16_t counts[kMaxBits + 1] = {};
    uint16_t symbols[320] = {};

    // Returns false for an over-subscribed set of lengths. An incomplete set is allowed (a
    // single distance code is legal), and decoding an unassigned code then fails.
    bool build(const uint8_t* lengths, int n) {
        for (int i = 0; i <= kMaxBits; ++i) counts[i] = 0;
        for (int i = 0; i < n; ++i) ++counts[lengths[i]];
        counts[0] = 0;
        int left = 1;
        for (int len = 1; len <= kMaxBits; ++len) {
            left <<= 1;
            left -= counts[len];
            if (left < 0) return false;
        }
        uint16_t offsets[kMaxBits + 2] = {};
        for (int len = 1; len <= kMaxBits; ++len) offsets[len + 1] = offsets[len] + counts[len];
        for (int i = 0; i < n; ++i) {
            if (lengths[i]) symbols[offsets[lengths[i]]++] = static_cast<uint16_t>(i);
        }
        return true;
    }

    // Huffman codes are packed most significant bit first, one bit at a time.
    int decode(Bits& in) const {
        int code = 0, first = 0, index = 0;
        for (int len = 1; len <= kMaxBits; ++len) {
            code |= static_cast<int>(in.get(1));
            if (in.overrun) return -1;
            const int count = counts[len];
            if (code - first < count) return symbols[index + (code - first)];
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        return -1;
    }
};

// RFC 1951 3.2.5 length and distance tables.
constexpr uint16_t kLengthBase[29] = {3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31,
                                      35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258};
constexpr uint8_t kLengthExtra[29] = {0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0};
constexpr uint16_t kDistBase[30] = {1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193,
                                    257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577};
constexpr uint8_t kDistExtra[30] = {0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13};

struct Output {
    uint8_t* data;
    size_t size;
    size_t pos = 0;
};

BxInflateResult codes(Bits& in, Output& out, const Huffman& lit, const Huffman& dist) {
    for (;;) {
        const int symbol = lit.decode(in);
        if (symbol < 0) return in.overrun ? BxInflateResult::truncated : BxInflateResult::bad_data;
        if (symbol < 256) {
            if (out.pos >= out.size) return BxInflateResult::output_mismatch;
            out.data[out.pos++] = static_cast<uint8_t>(symbol);
            continue;
        }
        if (symbol == 256) return BxInflateResult::ok;
        const int li = symbol - 257;
        if (li >= 29) return BxInflateResult::bad_data;
        const size_t length = kLengthBase[li] + in.get(kLengthExtra[li]);
        const int ds = dist.decode(in);
        if (ds < 0) return in.overrun ? BxInflateResult::truncated : BxInflateResult::bad_data;
        if (ds >= 30) return BxInflateResult::bad_data;
        const size_t distance = kDistBase[ds] + in.get(kDistExtra[ds]);
        if (in.overrun) return BxInflateResult::truncated;
        if (distance > out.pos) return BxInflateResult::bad_data;
        if (length > out.size - out.pos) return BxInflateResult::output_mismatch;
        for (size_t i = 0; i < length; ++i, ++out.pos) out.data[out.pos] = out.data[out.pos - distance];
    }
}

BxInflateResult fixed_block(Bits& in, Output& out) {
    static Huffman lit, dist;
    static bool built = [] {
        uint8_t lengths[288];
        int i = 0;
        for (; i < 144; ++i) lengths[i] = 8;
        for (; i < 256; ++i) lengths[i] = 9;
        for (; i < 280; ++i) lengths[i] = 7;
        for (; i < 288; ++i) lengths[i] = 8;
        lit.build(lengths, 288);
        uint8_t dl[30];
        for (int d = 0; d < 30; ++d) dl[d] = 5;
        dist.build(dl, 30);
        return true;
    }();
    (void)built;
    return codes(in, out, lit, dist);
}

BxInflateResult dynamic_block(Bits& in, Output& out) {
    const int hlit = static_cast<int>(in.get(5)) + 257;
    const int hdist = static_cast<int>(in.get(5)) + 1;
    const int hclen = static_cast<int>(in.get(4)) + 4;
    if (in.overrun) return BxInflateResult::truncated;
    if (hlit > 286 || hdist > 30) return BxInflateResult::bad_data;
    static constexpr uint8_t kOrder[19] = {16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15};
    uint8_t lengths[320] = {};
    for (int i = 0; i < hclen; ++i) lengths[kOrder[i]] = static_cast<uint8_t>(in.get(3));
    if (in.overrun) return BxInflateResult::truncated;
    Huffman code_lengths;
    if (!code_lengths.build(lengths, 19)) return BxInflateResult::bad_data;
    int index = 0;
    while (index < hlit + hdist) {
        int symbol = code_lengths.decode(in);
        if (symbol < 0) return in.overrun ? BxInflateResult::truncated : BxInflateResult::bad_data;
        if (symbol < 16) {
            lengths[index++] = static_cast<uint8_t>(symbol);
            continue;
        }
        uint8_t value = 0;
        int repeat;
        if (symbol == 16) {
            if (index == 0) return BxInflateResult::bad_data;
            value = lengths[index - 1];
            repeat = 3 + static_cast<int>(in.get(2));
        } else if (symbol == 17) {
            repeat = 3 + static_cast<int>(in.get(3));
        } else {
            repeat = 11 + static_cast<int>(in.get(7));
        }
        if (in.overrun) return BxInflateResult::truncated;
        if (index + repeat > hlit + hdist) return BxInflateResult::bad_data;
        while (repeat--) lengths[index++] = value;
    }
    if (lengths[256] == 0) return BxInflateResult::bad_data;   // no end-of-block code
    Huffman lit, dist;
    if (!lit.build(lengths, hlit) || !dist.build(lengths + hlit, hdist)) return BxInflateResult::bad_data;
    return codes(in, out, lit, dist);
}

uint32_t adler32(const uint8_t* data, size_t size) {
    uint32_t a = 1, b = 0;
    while (size) {
        size_t chunk = size < 5552 ? size : 5552;   // largest n with no 32-bit overflow before the modulo
        size -= chunk;
        while (chunk--) {
            a += *data++;
            b += a;
        }
        a %= 65521u;
        b %= 65521u;
    }
    return (b << 16) | a;
}

} // namespace

BxInflateResult bx_zlib_inflate(const uint8_t* input, size_t input_size, uint8_t* output, size_t output_size) {
    // RFC 1950 2.2: CMF (method 8 = deflate, window <= 32 KiB), FLG (check bits, no FDICT).
    if (!input || input_size < 6 || (!output && output_size)) return BxInflateResult::bad_header;
    const uint8_t cmf = input[0], flg = input[1];
    if ((cmf & 0x0F) != 8 || (cmf >> 4) > 7 || ((cmf << 8) | flg) % 31 != 0 || (flg & 0x20)) {
        return BxInflateResult::bad_header;
    }
    Bits in{input + 2, input_size - 2};
    Output out{output, output_size};
    for (;;) {
        const uint32_t final_block = in.get(1);
        const uint32_t type = in.get(2);
        if (in.overrun) return BxInflateResult::truncated;
        BxInflateResult r;
        if (type == 0) {
            in.align_to_byte();
            const uint32_t len = in.get(16), nlen = in.get(16);
            if (in.overrun) return BxInflateResult::truncated;
            if ((len ^ 0xFFFFu) != nlen) return BxInflateResult::bad_data;
            // After aligning, the bit buffer is empty: copy straight from the byte stream.
            if (len > in.size - in.pos) return BxInflateResult::truncated;
            if (len > out.size - out.pos) return BxInflateResult::output_mismatch;
            for (uint32_t i = 0; i < len; ++i) out.data[out.pos++] = in.data[in.pos++];
            r = BxInflateResult::ok;
        } else if (type == 1) {
            r = fixed_block(in, out);
        } else if (type == 2) {
            r = dynamic_block(in, out);
        } else {
            return BxInflateResult::bad_data;
        }
        if (r != BxInflateResult::ok) return r;
        if (final_block) break;
    }
    if (out.pos != out.size) return BxInflateResult::output_mismatch;
    // RFC 1950: the Adler-32 trailer follows the deflate data, byte-aligned, most significant first.
    in.align_to_byte();
    const size_t trailer = in.pos - static_cast<size_t>(in.count / 8);
    if (input_size - 2 - trailer < 4) return BxInflateResult::truncated;
    const uint8_t* t = in.data + trailer;
    const uint32_t expected = (static_cast<uint32_t>(t[0]) << 24) | (static_cast<uint32_t>(t[1]) << 16) |
                              (static_cast<uint32_t>(t[2]) << 8) | t[3];
    return adler32(output, output_size) == expected ? BxInflateResult::ok : BxInflateResult::bad_checksum;
}

const char* bx_inflate_result_name(BxInflateResult result) {
    switch (result) {
    case BxInflateResult::ok: return "ok";
    case BxInflateResult::bad_header: return "bad_header";
    case BxInflateResult::bad_data: return "bad_data";
    case BxInflateResult::truncated: return "truncated";
    case BxInflateResult::output_mismatch: return "output_mismatch";
    case BxInflateResult::bad_checksum: return "bad_checksum";
    }
    return "unknown";
}
