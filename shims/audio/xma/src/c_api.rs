//! C ABI for linking the XMA2 decoder into XAudio2_9.dll.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;

use crate::{Decoder, FRAME_SAMPLES, PACKET_BYTES, packet, read_frame};

const S_OK: i32 = 0;
const E_NOTIMPL: i32 = 0x80004001u32 as i32;
const E_FAIL: i32 = 0x80004005u32 as i32;

/// Samples per channel the decoder produces for one frame.
#[unsafe(no_mangle)]
pub extern "C" fn bx_xma_frame_samples() -> usize {
    FRAME_SAMPLES
}

/// Decodes every frame that begins in one XMA2 packet.
///
/// `channels` must be 1 or 2 and `sample_rate` must be nonzero; the decoder
/// derives the scale-factor band layout from the rate. `data` is a buffer of
/// whole 2048-byte packets of one stream and `data_len` its length in bytes.
///
/// On `S_OK`, exactly `*samples_written` interleaved `i16` samples are written
/// to `out`, which is the number the caller must enqueue: the packet's frame
/// count times `bx_xma_frame_samples()` times `channels`, less any frame whose
/// bits would run past the end of `data`. **Never size the played buffer from
/// `out_capacity`** — only `*samples_written` samples are initialised.
///
/// The whole packet is decoded on **one** `Decoder`, so the overlap between
/// consecutive frames is carried as the format intends. A frame whose bits
/// would cross the end of `data` is dropped rather than zero-filled: a
/// streaming decoder keeps those bits for the next buffer, and this call takes
/// one buffer.
///
/// `E_NOTIMPL` means the packet is not the start of this stream's data (its
/// header says other streams' packets come first, or an earlier frame finishes
/// inside it) — decode from the stream's first packet. `E_FAIL` means invalid
/// arguments, a packet header that does not parse, no decodable frame, more
/// samples than `out_capacity` holds, or a caught Rust panic.
///
/// # Safety
///
/// The caller must pass a readable `data` for `data_len` bytes, a writable `out`
/// for `out_capacity` `i16`s, and a writable `samples_written`. None of the
/// regions may be mutated concurrently with this call. Null pointers are
/// accepted only with a corresponding length of zero; the decoder itself
/// requires nonempty input and output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bx_xma_decode_packet(
    channels: u32,
    sample_rate: u32,
    data: *const u8,
    data_len: usize,
    out: *mut i16,
    out_capacity: usize,
    samples_written: *mut usize,
) -> i32 {
    if channels == 0 || channels > 2 || sample_rate == 0 {
        return E_NOTIMPL;
    }
    if data.is_null()
        || out.is_null()
        || samples_written.is_null()
        || data_len == 0
        || out_capacity == 0
    {
        return E_FAIL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller guarantees `data` is readable for `data_len` bytes,
        // `out` is writable for `out_capacity` `i16`s, and `samples_written` is
        // writable. None of them aliases another.
        let src = unsafe { slice::from_raw_parts(data, data_len) };
        let dst = unsafe { slice::from_raw_parts_mut(out, out_capacity) };
        // SAFETY: as above; `samples_written` is a distinct writable `usize`.
        let written = unsafe { &mut *samples_written };
        *written = 0;

        let Some(header) = packet(src, 0) else {
            return E_FAIL;
        };
        // This slice decodes from the stream's first packet only: a header that
        // skips other streams' packets, or that says an earlier frame finishes
        // inside it, describes data we were not given.
        if header.skip != 0 || header.first_frame_bit != 0 {
            return E_NOTIMPL;
        }
        if data_len < PACKET_BYTES || !data_len.is_multiple_of(PACKET_BYTES) {
            // Whole packets only: a partial packet cannot be walked.
            return E_FAIL;
        }

        // Walk the whole buffer, not one packet: `read_frame` gathers a frame
        // out of however many packets it spans and reports where the next one
        // starts, so following `next` covers every packet in `data` and never
        // silently drops the tail of a multi-packet submit.
        let channels_usize = channels as usize;
        let mut decoder = Decoder::new(channels_usize, sample_rate);
        let mut pcm: Vec<i16> = Vec::with_capacity(FRAME_SAMPLES * channels_usize);
        let mut frames = 0usize;
        let mut start = 32usize; // past the first packet's 32-bit header
        while let Some(frame) = read_frame(src, start) {
            if decoder.decode(&frame.data, frame.bits, &mut pcm).is_err() {
                return E_FAIL;
            }
            frames += 1;
            match frame.next {
                Some(next) if next > start && next < data_len * 8 => start = next,
                _ => break,
            }
        }
        if frames == 0 || pcm.len() > dst.len() {
            return E_FAIL;
        }
        dst[..pcm.len()].copy_from_slice(&pcm);
        *written = pcm.len();
        S_OK
    })) {
        Ok(hr) => hr,
        Err(_) => E_FAIL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_bits(data: &mut [u8], pos: usize, n: u32, value: u32) {
        for i in 0..n as usize {
            let bit = value >> (n as usize - 1 - i) & 1;
            let p = pos + i;
            data[p / 8] = (data[p / 8] & !(1 << (7 - p % 8))) | ((bit as u8) << (7 - p % 8));
        }
    }

    /// A two-frame packet whose frames the decoder accepts and turns into
    /// nonzero PCM. Found by search rather than hardcoded: what makes a bit
    /// pattern a *valid* XMA2 frame is the decoder's own acceptance, so a
    /// hand-picked constant would only pin whatever happened to work once. The
    /// search is bounded and seeded, so the test is deterministic.
    fn decodable_two_frame_packet() -> Option<Vec<u8>> {
        let mut x: u64 = 0x0bad_c0de_1234_5678;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..200_000 {
            let len1 = 60 + (next() % 140) as usize;
            let len2 = 60 + (next() % 140) as usize;
            let mut data = vec![0u8; PACKET_BYTES];
            put_bits(&mut data, 0, 32, 2 << 26);
            put_bits(&mut data, 32, 15, len1 as u32);
            for i in 15..len1 {
                if next() & 1 == 1 {
                    let p = 32 + i;
                    data[p / 8] |= 1 << (7 - p % 8);
                }
            }
            let s2 = 32 + len1;
            put_bits(&mut data, s2, 15, len2 as u32);
            for i in 15..len2 {
                if next() & 1 == 1 {
                    let p = s2 + i;
                    data[p / 8] |= 1 << (7 - p % 8);
                }
            }
            // Verify through the C ABI itself, so this fixture cannot pin a
            // packet the shim's own entry point rejects.
            let mut pcm = vec![0i16; FRAME_SAMPLES * 2 * 2];
            let mut written = 0usize;
            let hr = unsafe {
                bx_xma_decode_packet(
                    1,
                    48_000,
                    data.as_ptr(),
                    data.len(),
                    pcm.as_mut_ptr(),
                    pcm.len(),
                    &mut written,
                )
            };
            if hr != S_OK || written == 0 {
                continue;
            }
            if pcm[..written].iter().any(|&s| s != 0) {
                return Some(data);
            }
        }
        None
    }

    #[test]
    fn null_and_zero_arguments_are_rejected() {
        let mut pcm = [0i16; FRAME_SAMPLES * 2];
        let mut written = 7usize;
        assert_eq!(
            unsafe {
                bx_xma_decode_packet(
                    1,
                    48_000,
                    std::ptr::null(),
                    0,
                    pcm.as_mut_ptr(),
                    pcm.len(),
                    &mut written,
                )
            },
            E_FAIL
        );
        let data = [0u8; PACKET_BYTES];
        assert_eq!(
            unsafe {
                bx_xma_decode_packet(
                    0,
                    48_000,
                    data.as_ptr(),
                    data.len(),
                    pcm.as_mut_ptr(),
                    pcm.len(),
                    &mut written,
                )
            },
            E_NOTIMPL
        );
        assert_eq!(
            unsafe {
                bx_xma_decode_packet(
                    3,
                    48_000,
                    data.as_ptr(),
                    data.len(),
                    pcm.as_mut_ptr(),
                    pcm.len(),
                    &mut written,
                )
            },
            E_NOTIMPL
        );
        assert_eq!(
            unsafe {
                bx_xma_decode_packet(
                    1,
                    0,
                    data.as_ptr(),
                    data.len(),
                    pcm.as_mut_ptr(),
                    pcm.len(),
                    &mut written,
                )
            },
            E_NOTIMPL
        );
        // A null `samples_written` is refused rather than written through.
        assert_eq!(
            unsafe {
                bx_xma_decode_packet(
                    1,
                    48_000,
                    data.as_ptr(),
                    data.len(),
                    pcm.as_mut_ptr(),
                    pcm.len(),
                    std::ptr::null_mut(),
                )
            },
            E_FAIL
        );
    }

    #[test]
    fn a_short_buffer_and_a_bad_header_are_refused() {
        let mut pcm = [0i16; FRAME_SAMPLES * 2];
        let mut written = 0usize;
        // Shorter than one packet: the header cannot be trusted for a frame walk.
        let short = [0u8; 16];
        assert_eq!(
            unsafe {
                bx_xma_decode_packet(
                    1,
                    48_000,
                    short.as_ptr(),
                    short.len(),
                    pcm.as_mut_ptr(),
                    pcm.len(),
                    &mut written,
                )
            },
            E_FAIL
        );
        // A header that says other streams' packets come first describes data we
        // were not given, so it is refused rather than decoded out of order.
        let mut skipped = vec![0u8; PACKET_BYTES];
        put_bits(&mut skipped, 0, 32, (1 << 26) | 3);
        assert_eq!(
            unsafe {
                bx_xma_decode_packet(
                    1,
                    48_000,
                    skipped.as_ptr(),
                    skipped.len(),
                    pcm.as_mut_ptr(),
                    pcm.len(),
                    &mut written,
                )
            },
            E_NOTIMPL
        );
    }

    #[test]
    fn a_decodable_packet_returns_ok_and_exact_sample_count() {
        let Some(data) = decodable_two_frame_packet() else {
            panic!("no decodable two-frame packet found in 200,000 tries");
        };
        let header = packet(&data, 0).expect("the packet header parses");
        assert_eq!(header.frames, 2, "the fixture packet carries two frames");
        assert_eq!(header.skip, 0);
        assert_eq!(header.first_frame_bit, 0);

        // Size the destination for the header's frame count, which is what the
        // shim does; the count actually written must be a whole number of
        // frames and no larger than that.
        let capacity = header.frames as usize * FRAME_SAMPLES * 2;
        let mut pcm = vec![0i16; capacity];
        let mut written = 0usize;
        let hr = unsafe {
            bx_xma_decode_packet(
                1,
                48_000,
                data.as_ptr(),
                data.len(),
                pcm.as_mut_ptr(),
                pcm.len(),
                &mut written,
            )
        };
        assert_eq!(hr, S_OK, "the packet must decode");
        assert!(written > 0, "the decode must write samples");
        assert_eq!(written % FRAME_SAMPLES, 0, "samples come in whole frames");
        assert!(
            written <= capacity,
            "the decode must not exceed the capacity"
        );
        assert_eq!(written, 2 * FRAME_SAMPLES, "both frames must be decoded");
        assert!(
            pcm[..written].iter().any(|&s| s != 0),
            "the PCM must not be all zeros"
        );
        // Everything past `written` is untouched, so a caller that enqueues only
        // `written` samples never plays uninitialised memory.
        assert!(pcm[written..].iter().all(|&s| s == 0));
    }

    #[test]
    fn a_two_packet_buffer_decodes_both_packets() {
        // The residual gap this closes: a submit can be more than one packet, and
        // the walk must not stop after packet 0.
        let Some(one) = decodable_two_frame_packet() else {
            panic!("no decodable two-frame packet found");
        };
        let mut two = vec![0u8; PACKET_BYTES * 2];
        two[..PACKET_BYTES].copy_from_slice(&one);
        two[PACKET_BYTES..].copy_from_slice(&one);

        let capacity = 2 * 2 * FRAME_SAMPLES; // 2 packets x 2 frames
        let mut pcm = vec![0i16; capacity];
        let mut written = 0usize;
        let hr = unsafe {
            bx_xma_decode_packet(
                1,
                48_000,
                two.as_ptr(),
                two.len(),
                pcm.as_mut_ptr(),
                pcm.len(),
                &mut written,
            )
        };
        assert_eq!(hr, S_OK, "a two-packet buffer must decode");
        assert_eq!(written, capacity, "both packets' frames must be decoded");
        assert!(pcm[..written].iter().any(|&s| s != 0));

        // A partial packet is refused rather than walked off the end.
        let mut written_partial = 0usize;
        assert_eq!(
            unsafe {
                bx_xma_decode_packet(
                    1,
                    48_000,
                    one.as_ptr(),
                    PACKET_BYTES - 1,
                    pcm.as_mut_ptr(),
                    pcm.len(),
                    &mut written_partial,
                )
            },
            E_FAIL
        );
    }

    #[test]
    fn frame_samples_is_the_decoders_frame_size() {
        assert_eq!(bx_xma_frame_samples(), FRAME_SAMPLES);
    }
}
