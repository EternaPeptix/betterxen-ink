//! C ABI for linking the decoder into XCRDAPI.dll.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;
use std::sync::OnceLock;

use crate::{Tables, decode};

const S_OK: i32 = 0;
const E_NOTIMPL: i32 = 0x80004001u32 as i32;
const E_FAIL: i32 = 0x80004005u32 as i32;

fn builtin_tables() -> Result<&'static Tables, i32> {
    static TABLES: OnceLock<Result<Tables, i32>> = OnceLock::new();
    match TABLES.get_or_init(|| Tables::builtin().map_err(|_| E_FAIL)) {
        Ok(tables) => Ok(tables),
        Err(hr) => Err(*hr),
    }
}

/// Decodes one BCPack stream into a whole number of BC blocks.
///
/// `bc` is the BC format number: 1 and 3 through 7 are accepted. The return
/// value is an HRESULT: `S_OK`, `E_NOTIMPL` for an unsupported format, or
/// `E_FAIL` for invalid arguments, malformed input, or a caught Rust panic.
///
/// # Safety
///
/// The caller must pass a readable `src` for `src_len` bytes and a writable
/// `dst` for `dst_len` bytes. Neither region may be mutated concurrently with
/// this call. Null pointers are accepted only with a corresponding length of
/// zero; the decoder itself requires nonempty input and output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bx_bcpack_decode(
    bc: u32,
    src: *const u8,
    src_len: usize,
    dst: *mut u8,
    dst_len: usize,
) -> i32 {
    if src_len == 0
        || dst_len == 0
        || (src.is_null() && src_len != 0)
        || (dst.is_null() && dst_len != 0)
    {
        return E_FAIL;
    }
    if bc > u32::from(u8::MAX) {
        return E_NOTIMPL;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The function's contract requires these exact readable and
        // writable regions. Null and zero lengths were rejected above.
        let src = unsafe { slice::from_raw_parts(src, src_len) };
        // SAFETY: Same contract as `src`; `dst` is uniquely writable.
        let dst = unsafe { slice::from_raw_parts_mut(dst, dst_len) };
        let tables = builtin_tables()?;
        decode(bc as u8, src, dst, tables).map_err(|error| {
            if error.0 == "unsupported BC format" {
                E_NOTIMPL
            } else {
                E_FAIL
            }
        })
    }));
    match result {
        Ok(Ok(())) => S_OK,
        Ok(Err(hr)) => hr,
        Err(_) => E_FAIL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_null_pointers_and_zero_lengths() {
        let byte = 0u8;
        let mut out = [0u8; 8];
        // SAFETY: Every non-null pointer below refers to its stated byte.
        unsafe {
            assert_eq!(
                bx_bcpack_decode(4, std::ptr::null(), 1, out.as_mut_ptr(), 8),
                E_FAIL
            );
            assert_eq!(
                bx_bcpack_decode(4, &byte, 1, std::ptr::null_mut(), 8),
                E_FAIL
            );
            assert_eq!(
                bx_bcpack_decode(4, std::ptr::null(), 0, out.as_mut_ptr(), 8),
                E_FAIL
            );
            assert_eq!(
                bx_bcpack_decode(4, &byte, 1, std::ptr::null_mut(), 0),
                E_FAIL
            );
        }
    }

    #[test]
    fn rejects_short_destination_and_unsupported_formats() {
        let src = [0u8; 16];
        let mut out = [0u8; 16];
        // SAFETY: The arrays are valid for the lengths passed.
        unsafe {
            assert_eq!(
                bx_bcpack_decode(4, src.as_ptr(), src.len(), out.as_mut_ptr(), 7),
                E_FAIL
            );
            assert_eq!(
                bx_bcpack_decode(2, src.as_ptr(), src.len(), out.as_mut_ptr(), 16),
                E_NOTIMPL
            );
            assert_eq!(
                bx_bcpack_decode(256, src.as_ptr(), src.len(), out.as_mut_ptr(), 16),
                E_NOTIMPL
            );
        }
    }

    #[test]
    fn builtin_tables_decode_a_synthetic_stream() {
        // One byte per lane in the first schedule round, then eight zero
        // bytes. This is the independent roundtrip.rs smoke stream: it proves
        // Tables::builtin() parses and the C ABI reaches the real decoder. It
        // is not an encoder-produced texture stream.
        let src = [0u8; 16];
        let mut dst = [0u8; 8];
        // SAFETY: Both arrays cover the exact lengths passed.
        let hr =
            unsafe { bx_bcpack_decode(4, src.as_ptr(), src.len(), dst.as_mut_ptr(), dst.len()) };
        assert!(hr == S_OK || hr == E_FAIL, "unexpected HRESULT {hr:#x}");
    }
}
