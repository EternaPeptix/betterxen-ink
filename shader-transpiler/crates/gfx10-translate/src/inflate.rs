//! zlib (RFC 1950) / deflate (RFC 1951) decoder for console shader containers.
//!
//! A port of BetterXen's own `shims/xcrdapi/zlib_inflate.cpp`, so the crate needs no third-party
//! dependency. It decodes a whole stream into a growing buffer and checks the Adler-32 trailer.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InflateError {
    BadHeader,
    BadData,
    Truncated,
    BadChecksum,
    TooLarge,
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    buffer: u32,
    count: u32,
    overrun: bool,
}

impl Bits<'_> {
    // RFC 1951 3.1.1: data elements are packed starting with the least significant bit.
    fn get(&mut self, n: u32) -> u32 {
        while self.count < n {
            let Some(&byte) = self.data.get(self.pos) else {
                self.overrun = true;
                return 0;
            };
            self.pos += 1;
            self.buffer |= u32::from(byte) << self.count;
            self.count += 8;
        }
        let value = if n == 32 {
            self.buffer
        } else {
            self.buffer & ((1u32 << n) - 1)
        };
        self.buffer = if n == 32 { 0 } else { self.buffer >> n };
        self.count -= n;
        value
    }

    fn align_to_byte(&mut self) {
        self.buffer >>= self.count & 7;
        self.count -= self.count & 7;
    }
}

const MAX_BITS: usize = 15;

/// Canonical Huffman decoding (RFC 1951 3.2.2): counts per code length, symbols sorted by code.
struct Huffman {
    counts: [u16; MAX_BITS + 1],
    symbols: [u16; 320],
}

impl Huffman {
    /// `None` for an over-subscribed set of lengths. An incomplete set is allowed (a single
    /// distance code is legal); decoding an unassigned code then fails.
    fn build(lengths: &[u8]) -> Option<Self> {
        let mut h = Huffman {
            counts: [0; MAX_BITS + 1],
            symbols: [0; 320],
        };
        for &len in lengths {
            h.counts[usize::from(len)] += 1;
        }
        h.counts[0] = 0;
        let mut left: i32 = 1;
        for &count in &h.counts[1..] {
            left = (left << 1) - i32::from(count);
            if left < 0 {
                return None;
            }
        }
        let mut offsets = [0u16; MAX_BITS + 2];
        for len in 1..=MAX_BITS {
            offsets[len + 1] = offsets[len] + h.counts[len];
        }
        for (symbol, &len) in lengths.iter().enumerate() {
            if len != 0 {
                let slot = &mut offsets[usize::from(len)];
                h.symbols[usize::from(*slot)] = symbol as u16;
                *slot += 1;
            }
        }
        Some(h)
    }

    // Huffman codes are packed most significant bit first, one bit at a time.
    fn decode(&self, input: &mut Bits) -> Option<usize> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..=MAX_BITS {
            code |= input.get(1) as i32;
            if input.overrun {
                return None;
            }
            let count = i32::from(self.counts[len]);
            if code - first < count {
                return Some(usize::from(self.symbols[(index + code - first) as usize]));
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }
}

// RFC 1951 3.2.5 length and distance tables.
const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn codes(
    input: &mut Bits,
    out: &mut Vec<u8>,
    limit: usize,
    lit: &Huffman,
    dist: &Huffman,
) -> Result<(), InflateError> {
    let fail = |input: &Bits| {
        if input.overrun {
            InflateError::Truncated
        } else {
            InflateError::BadData
        }
    };
    loop {
        let symbol = lit.decode(input).ok_or_else(|| fail(input))?;
        if symbol < 256 {
            if out.len() >= limit {
                return Err(InflateError::TooLarge);
            }
            out.push(symbol as u8);
            continue;
        }
        if symbol == 256 {
            return Ok(());
        }
        let li = symbol - 257;
        if li >= 29 {
            return Err(InflateError::BadData);
        }
        let length = usize::from(LENGTH_BASE[li]) + input.get(u32::from(LENGTH_EXTRA[li])) as usize;
        let ds = dist.decode(input).ok_or_else(|| fail(input))?;
        if ds >= 30 {
            return Err(InflateError::BadData);
        }
        let distance = usize::from(DIST_BASE[ds]) + input.get(u32::from(DIST_EXTRA[ds])) as usize;
        if input.overrun {
            return Err(InflateError::Truncated);
        }
        if distance > out.len() {
            return Err(InflateError::BadData);
        }
        if length > limit - out.len() {
            return Err(InflateError::TooLarge);
        }
        for _ in 0..length {
            let byte = out[out.len() - distance];
            out.push(byte);
        }
    }
}

fn dynamic_tables(input: &mut Bits) -> Result<(Huffman, Huffman), InflateError> {
    let hlit = input.get(5) as usize + 257;
    let hdist = input.get(5) as usize + 1;
    let hclen = input.get(4) as usize + 4;
    if input.overrun {
        return Err(InflateError::Truncated);
    }
    if hlit > 286 || hdist > 30 {
        return Err(InflateError::BadData);
    }
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut lengths = [0u8; 320];
    for &slot in &ORDER[..hclen] {
        lengths[slot] = input.get(3) as u8;
    }
    if input.overrun {
        return Err(InflateError::Truncated);
    }
    let code_lengths = Huffman::build(&lengths[..19]).ok_or(InflateError::BadData)?;
    lengths = [0u8; 320];
    let mut index = 0;
    while index < hlit + hdist {
        let symbol = code_lengths.decode(input).ok_or(if input.overrun {
            InflateError::Truncated
        } else {
            InflateError::BadData
        })?;
        if symbol < 16 {
            lengths[index] = symbol as u8;
            index += 1;
            continue;
        }
        let (value, repeat) = match symbol {
            16 => {
                if index == 0 {
                    return Err(InflateError::BadData);
                }
                (lengths[index - 1], 3 + input.get(2) as usize)
            }
            17 => (0, 3 + input.get(3) as usize),
            _ => (0, 11 + input.get(7) as usize),
        };
        if input.overrun {
            return Err(InflateError::Truncated);
        }
        if index + repeat > hlit + hdist {
            return Err(InflateError::BadData);
        }
        lengths[index..index + repeat].fill(value);
        index += repeat;
    }
    if lengths[256] == 0 {
        return Err(InflateError::BadData); // no end-of-block code
    }
    let lit = Huffman::build(&lengths[..hlit]).ok_or(InflateError::BadData)?;
    let dist = Huffman::build(&lengths[hlit..hlit + hdist]).ok_or(InflateError::BadData)?;
    Ok((lit, dist))
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

/// Decodes a whole zlib stream, producing at most `limit` bytes.
pub fn zlib_inflate(input: &[u8], limit: usize) -> Result<Vec<u8>, InflateError> {
    // RFC 1950 2.2: CMF (method 8 = deflate, window <= 32 KiB), FLG (check bits, no FDICT).
    if input.len() < 6 {
        return Err(InflateError::BadHeader);
    }
    let (cmf, flg) = (input[0], input[1]);
    if cmf & 0x0F != 8
        || cmf >> 4 > 7
        || ((u32::from(cmf) << 8) | u32::from(flg)) % 31 != 0
        || flg & 0x20 != 0
    {
        return Err(InflateError::BadHeader);
    }
    let mut bits = Bits {
        data: &input[2..],
        pos: 0,
        buffer: 0,
        count: 0,
        overrun: false,
    };
    let mut out = Vec::new();
    loop {
        let final_block = bits.get(1);
        let kind = bits.get(2);
        if bits.overrun {
            return Err(InflateError::Truncated);
        }
        match kind {
            0 => {
                bits.align_to_byte();
                let len = bits.get(16) as usize;
                let nlen = bits.get(16) as usize;
                if bits.overrun {
                    return Err(InflateError::Truncated);
                }
                if len ^ 0xFFFF != nlen {
                    return Err(InflateError::BadData);
                }
                // After aligning, the bit buffer is empty: copy straight from the byte stream.
                let stored = bits
                    .data
                    .get(bits.pos..bits.pos + len)
                    .ok_or(InflateError::Truncated)?;
                if len > limit - out.len() {
                    return Err(InflateError::TooLarge);
                }
                out.extend_from_slice(stored);
                bits.pos += len;
            }
            1 => {
                let mut lengths = [0u8; 288];
                lengths[..144].fill(8);
                lengths[144..256].fill(9);
                lengths[256..280].fill(7);
                lengths[280..].fill(8);
                let lit = Huffman::build(&lengths).ok_or(InflateError::BadData)?;
                let dist = Huffman::build(&[5u8; 30]).ok_or(InflateError::BadData)?;
                codes(&mut bits, &mut out, limit, &lit, &dist)?;
            }
            2 => {
                let (lit, dist) = dynamic_tables(&mut bits)?;
                codes(&mut bits, &mut out, limit, &lit, &dist)?;
            }
            _ => return Err(InflateError::BadData),
        }
        if final_block != 0 {
            break;
        }
    }
    // RFC 1950: the Adler-32 trailer follows the deflate data, byte-aligned, most significant first.
    bits.align_to_byte();
    let trailer = bits.pos - (bits.count / 8) as usize;
    let t = bits
        .data
        .get(trailer..trailer + 4)
        .ok_or(InflateError::Truncated)?;
    if adler32(&out) != u32::from_be_bytes([t[0], t[1], t[2], t[3]]) {
        return Err(InflateError::BadChecksum);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // zlib.compress(b"hello hello hello hello, compressed by CPython zlib " * 3, 9), made with CPython,
    // independently of this code: dynamic Huffman codes and back-references.
    const HELLO: [u8; 49] = [
        0x78, 0xda, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x75, 0x14, 0x92, 0xf3,
        0x73, 0x0b, 0x8a, 0x52, 0x8b, 0x8b, 0x53, 0x53, 0x14, 0x92, 0x2a, 0x15, 0x9c, 0x03, 0x2a,
        0x4b, 0x32, 0xf2, 0xf3, 0x14, 0xaa, 0x72, 0x32, 0x93, 0x30, 0x55, 0xd3, 0x48, 0x0f, 0x00,
        0x91, 0x2d, 0x39, 0x07,
    ];

    #[test]
    fn inflates_a_cpython_stream() {
        let expected = b"hello hello hello hello, compressed by CPython zlib ".repeat(3);
        assert_eq!(zlib_inflate(&HELLO, 4096).unwrap(), expected);
        assert_eq!(
            zlib_inflate(&HELLO[..HELLO.len() - 3], 4096),
            Err(InflateError::Truncated)
        );
        assert_eq!(zlib_inflate(&HELLO, 10), Err(InflateError::TooLarge));
    }

    #[test]
    fn rejects_what_is_not_zlib() {
        assert_eq!(
            zlib_inflate(b"\x00\x00\x00\x00\x00\x00", 64),
            Err(InflateError::BadHeader)
        );
        assert_eq!(zlib_inflate(b"x", 64), Err(InflateError::BadHeader));
    }

    #[test]
    fn stored_block_round_trip_and_checksum() {
        // A stored block holding "abc": header, final+type 0, LEN, NLEN, data, Adler-32.
        let mut s = vec![0x78, 0x01, 0x01, 0x03, 0x00, 0xfc, 0xff, b'a', b'b', b'c'];
        s.extend_from_slice(&adler32(b"abc").to_be_bytes());
        assert_eq!(zlib_inflate(&s, 64).unwrap(), b"abc");
        *s.last_mut().unwrap() ^= 1;
        assert_eq!(zlib_inflate(&s, 64), Err(InflateError::BadChecksum));
        assert_eq!(zlib_inflate(&s, 2), Err(InflateError::TooLarge));
    }
}
