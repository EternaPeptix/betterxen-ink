//! A conformance test for the public XMA2 API, written for BetterXen rather
//! than vendored.
//!
//! It builds a three-packet, four-frame stream by hand: frame A (200 bits)
//! and B (16,400 bits, which crosses into the second packet) begin in packet
//! 0, C (300 bits) begins 248 bits into packet 1's payload, and D (500 bits)
//! is alone in packet 2. Every length is written into the 15-bit field the
//! format uses, and every packet header is written with its frame count and
//! first-frame offset. The stream is silence (`0x00`) for one pass and
//! `0xff` noise for another, so the decoder is exercised on input it cannot
//! "recognise".
//!
//! **What it proves:** the packet header fields this crate reads are the
//! fields it wrote; `read_frame` starts at the offset the header gives,
//! reports the bit length that was written, gathers exactly
//! `bits.div_ceil(8)` bytes, and walks the four frames in strictly
//! increasing order until it terminates; `Decoder::decode` appends exactly
//! `FRAME_SAMPLES` interleaved samples per channel for every call, on silence
//! and on noise, whether it returns `Ok` or `Err`, and does not panic; and
//! repeated `flush()` calls are repeatable once the overlap is drained.
//!
//! **What it does not prove:** that any frame decodes to the right audio.
//! These frames are not valid WMA Pro, so `decode` is expected to return
//! `Err` (the test accepts either result); correctness of the transform,
//! the Huffman tables and the overlap is evidenced by the upstream unit
//! tests in `src/lib.rs` (`fast_imdct_matches_the_direct_sum`,
//! `tabled_imdct_gives_the_same_bits`,
//! `imdct_and_window_reconstruct_a_signal`, the packet/frame walkers) and by
//! nothing measured against a real XMA stream, which this repository does
//! not ship. It also does not prove the packet `skip` field is honoured:
//! the stream deliberately uses zero skips, which is covered only by the
//! upstream `noise_packets_walk_and_decode` test.

use bx_xma::{Decoder, FRAME_SAMPLES, PACKET_BYTES, packet, read_frame};

const PACKET_BITS: usize = PACKET_BYTES * 8;
const HEADER_BITS: usize = 32;

/// Writes `value`'s low `width` bits, MSB first, at absolute bit `pos`.
fn put_bits(data: &mut [u8], pos: usize, width: u32, value: u32) {
    for i in 0..width as usize {
        let bit = (value >> (width as usize - 1 - i)) & 1;
        let p = pos + i;
        data[p / 8] = (data[p / 8] & !(1 << (7 - p % 8))) | ((bit as u8) << (7 - p % 8));
    }
}

fn header(frames: u32, first_frame_bit: u32, skip: u32) -> u32 {
    (frames << 26) | (first_frame_bit << 11) | skip
}

/// The stream: three packets, four frames, the second crossing a packet.
fn stream(fill: u8) -> Vec<u8> {
    let mut data = vec![fill; 3 * PACKET_BYTES];
    let frames: [(usize, u32); 4] = [(32, 200), (232, 16_400), (16_664, 300), (32_800, 500)];
    for (start, bits) in frames {
        put_bits(&mut data, start, 15, bits);
    }
    for (index, (count, first, skip)) in [(2, 0, 0), (1, 248, 0), (1, 0, 0)].into_iter().enumerate()
    {
        put_bits(
            &mut data,
            index * PACKET_BITS,
            32,
            header(count, first, skip),
        );
    }
    data
}

#[test]
fn packet_headers_round_trip_through_packet() {
    let mut data = vec![0u8; PACKET_BYTES];
    // The metadata bits (10..8) are not part of the fields `packet` reports.
    put_bits(&mut data, 0, 32, header(5, 0x1234, 0x5a) | (7 << 8));
    let p = packet(&data, 0).expect("a whole four-byte header");
    assert_eq!((p.frames, p.first_frame_bit, p.skip), (5, 0x1234, 0x5a));
    assert!(
        packet(&data, 1).is_none(),
        "one packet, so no second header"
    );
    assert!(
        packet(&data[..3], 0).is_none(),
        "a partial header is not one"
    );
}

#[test]
fn the_walk_follows_the_headers_and_terminates() {
    for fill in [0x00u8, 0xff] {
        let data = stream(fill);
        let starts: Vec<_> = {
            let mut starts = Vec::new();
            let mut at = Some(HEADER_BITS + packet(&data, 0).unwrap().first_frame_bit as usize);
            while let Some(bit) = at {
                let frame = read_frame(&data, bit).unwrap_or_else(|| panic!("frame at {bit}"));
                assert_eq!(frame.start, bit, "fill {fill:#04x}");
                starts.push((frame.start, frame.bits, frame.next));
                at = frame.next;
            }
            starts
        };
        assert_eq!(
            starts,
            vec![
                (32, 200, Some(232)),
                (232, 16_400, Some(16_664)),
                (16_664, 300, Some(32_800)),
                (32_800, 500, None),
            ],
            "fill {fill:#04x}"
        );
        // The gathered bytes are the bits the length field asked for.
        for &(start, bits, _) in &starts {
            let frame = read_frame(&data, start).unwrap();
            assert_eq!(frame.data.len(), bits.div_ceil(8), "fill {fill:#04x}");
        }
    }
}

#[test]
fn every_frame_decodes_to_a_frame_of_samples_or_errors() {
    for fill in [0x00u8, 0xff] {
        let data = stream(fill);
        let mut starts = Vec::new();
        let mut at = Some(HEADER_BITS + packet(&data, 0).unwrap().first_frame_bit as usize);
        while let Some(bit) = at {
            let frame = read_frame(&data, bit).unwrap();
            at = frame.next;
            starts.push(frame);
        }
        assert_eq!(starts.len(), 4);

        for channels in [1usize, 2] {
            let mut decoder = Decoder::new(channels, 48_000);
            let mut pcm = Vec::new();
            for (n, frame) in starts.iter().enumerate() {
                // The result may be an error — these frames are not valid
                // WMA Pro — but a call always appends one whole frame.
                let _ = decoder.decode(&frame.data, frame.bits, &mut pcm);
                assert_eq!(
                    pcm.len(),
                    (n + 1) * FRAME_SAMPLES * channels,
                    "fill {fill:#04x}, {channels} channels, frame {n}"
                );
            }
            // A garbage frame whose bit count runs past the data is survivable
            // too, and still appends exactly one frame.
            let before = pcm.len();
            let _ = decoder.decode(&[0xa5; 8], usize::MAX, &mut pcm);
            assert_eq!(pcm.len(), before + FRAME_SAMPLES * channels);
        }
    }
}

#[test]
fn flush_drains_one_half_frame_and_repeats_as_silence() {
    let data = stream(0x00);
    let frame = read_frame(&data, 32).unwrap();

    for channels in [1usize, 2] {
        let mut decoder = Decoder::new(channels, 48_000);
        let mut pcm = Vec::new();
        // On a decoder that has seen nothing, two flushes are identical: both
        // are the half frame of silence the overlap starts as.
        decoder.flush(&mut pcm);
        let first = std::mem::take(&mut pcm);
        decoder.flush(&mut pcm);
        assert_eq!(pcm, first, "{channels} channels");
        assert_eq!(pcm.len(), FRAME_SAMPLES / 2 * channels);

        // After a decoded frame the first flush carries the overlap, so it is
        // not necessarily the same bytes; the flushes after it are, because
        // `flush` resets the decoder.
        let _ = decoder.decode(&frame.data, frame.bits, &mut pcm);
        pcm.clear();
        decoder.flush(&mut pcm);
        assert_eq!(pcm.len(), FRAME_SAMPLES / 2 * channels);
        let mut second = Vec::new();
        decoder.flush(&mut second);
        let mut third = Vec::new();
        decoder.flush(&mut third);
        assert_eq!(second, third, "{channels} channels");
        assert_eq!(second.len(), FRAME_SAMPLES / 2 * channels);
        assert!(
            second.iter().all(|&s| s == 0),
            "the reset overlap is silent"
        );
    }
}
