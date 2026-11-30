//! C ABI entry points from `abi/include/bx_shader_bridge.h`.
//!
//! `bx_shader_inspect` classifies a blob and fills `bx_shader_inspection_t`
//! without logging or retaining chunk lists. `bx_shader_prepare_for_d3dmetal`
//! copies `container_size` bytes when the container has a `DXIL` program
//! header, even if an `FSPX` table in the same container is malformed. An
//! empty `DXIL` chunk is `BX_SHADER_ERR_INVALID_BLOB`. It returns
//! `BX_SHADER_ERR_UNSUPPORTED` for ACCC-only input and writes that inspection
//! record to stderr. Other statuses are not logged. RDNA 2 to DXIL translation
//! is not implemented. `bx_shader_free_buffer` releases a buffer returned by
//! prepare.
//!
//! The shim logger `bx_log_emit` (declared in `abi/include/bx_log.h`) is
//! provided by `bx_runtime_veh.dll`. This crate does not link that DLL. A
//! failed stderr write is ignored so it cannot abort the host.

use std::alloc::{Layout, alloc, dealloc};
#[cfg(test)]
use std::cell::RefCell;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use super::{
    DxbcSummary, ShaderInspection, ShaderKind, ShaderStage, dxil_container_len, inspect_dxbc,
    summarize_dxbc,
};

pub const BX_SHADER_OK: i32 = 0;
pub const BX_SHADER_ERR_INVALID_BLOB: i32 = 1;
pub const BX_SHADER_ERR_UNSUPPORTED: i32 = 2;
pub const BX_SHADER_ERR_TRANSLATE: i32 = 3;
pub const BX_SHADER_ERR_OOM: i32 = 4;

const _: () = {
    assert!(BX_SHADER_OK == 0);
    assert!(BX_SHADER_ERR_INVALID_BLOB == 1);
    assert!(BX_SHADER_ERR_UNSUPPORTED == 2);
    assert!(BX_SHADER_ERR_TRANSLATE == 3);
    assert!(BX_SHADER_ERR_OOM == 4);
};

/// Rust layout of `bx_shader_inspection_t`.
///
/// The frozen header uses C enums, which are 4-byte `int` values on the
/// mingw-w64 and Apple targets this ABI is written for, then six `uint32_t`
/// fields and a 16-byte digest. The struct is 48 bytes with 4-byte alignment.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BxShaderInspection {
    pub kind: i32,
    pub stage: i32,
    pub shader_model_major: u32,
    pub shader_model_minor: u32,
    pub container_size: u32,
    pub dxil_chunk_size: u32,
    pub accc_chunk_size: u32,
    pub has_root_signature: u32,
    pub digest_hash: [u8; 16],
}

const _: () = {
    assert!(std::mem::size_of::<BxShaderInspection>() == 48);
    assert!(std::mem::align_of::<BxShaderInspection>() == 4);
    assert!(std::mem::offset_of!(BxShaderInspection, kind) == 0);
    assert!(std::mem::offset_of!(BxShaderInspection, stage) == 4);
    assert!(std::mem::offset_of!(BxShaderInspection, shader_model_major) == 8);
    assert!(std::mem::offset_of!(BxShaderInspection, shader_model_minor) == 12);
    assert!(std::mem::offset_of!(BxShaderInspection, container_size) == 16);
    assert!(std::mem::offset_of!(BxShaderInspection, dxil_chunk_size) == 20);
    assert!(std::mem::offset_of!(BxShaderInspection, accc_chunk_size) == 24);
    assert!(std::mem::offset_of!(BxShaderInspection, has_root_signature) == 28);
    assert!(std::mem::offset_of!(BxShaderInspection, digest_hash) == 32);
};

#[cfg(test)]
thread_local! {
    static SHADER_LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn clear_shader_log() {
    SHADER_LOG.with(|log| log.borrow_mut().clear());
}

#[cfg(test)]
pub(crate) fn shader_log_lines() -> Vec<String> {
    SHADER_LOG.with(|log| log.borrow().clone())
}

fn emit(line: String) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
    #[cfg(test)]
    SHADER_LOG.with(|log| log.borrow_mut().push(line));
}

fn kind_name(kind: ShaderKind) -> &'static str {
    match kind {
        ShaderKind::Unknown => "unknown",
        ShaderKind::Dxil => "dxil",
        ShaderKind::LegacyDxbc => "legacy_dxbc",
        ShaderKind::AcccOnly => "accc_only",
        ShaderKind::DualDxilAndAccc => "dual",
    }
}

fn stage_name(stage: ShaderStage) -> &'static str {
    match stage {
        ShaderStage::Unknown => "unknown",
        ShaderStage::Pixel => "pixel",
        ShaderStage::Vertex => "vertex",
        ShaderStage::Geometry => "geometry",
        ShaderStage::Hull => "hull",
        ShaderStage::Domain => "domain",
        ShaderStage::Compute => "compute",
        ShaderStage::Library => "library",
        ShaderStage::Mesh => "mesh",
        ShaderStage::Amplification => "amplification",
    }
}

fn abi_kind(kind: ShaderKind) -> i32 {
    match kind {
        ShaderKind::Unknown => 0,
        ShaderKind::Dxil => 1,
        ShaderKind::LegacyDxbc => 2,
        ShaderKind::AcccOnly => 3,
        ShaderKind::DualDxilAndAccc => 4,
    }
}

fn abi_stage(stage: ShaderStage) -> i32 {
    match stage {
        ShaderStage::Unknown => 0,
        ShaderStage::Pixel => 1,
        ShaderStage::Vertex => 2,
        ShaderStage::Geometry => 3,
        ShaderStage::Hull => 4,
        ShaderStage::Domain => 5,
        ShaderStage::Compute => 6,
        ShaderStage::Library => 7,
        ShaderStage::Mesh => 8,
        ShaderStage::Amplification => 9,
    }
}

fn hex_digest(bytes: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn format_inspection(event: &str, status: &str, detail: &str, info: &ShaderInspection) -> String {
    let (fspx, version, sections, rdna_off, rdna_size) = if let Some(fspx) = &info.fspx {
        let sections = if fspx.sections.is_empty() {
            "none".to_string()
        } else {
            fspx.sections
                .iter()
                .map(|section| format!("{}@{}+{}", section.id, section.offset, section.size))
                .collect::<Vec<_>>()
                .join(",")
        };
        let (rdna_off, rdna_size) = match fspx.rdna_code {
            Some(code) => (code.offset.to_string(), code.size.to_string()),
            None => ("none".to_string(), "none".to_string()),
        };
        ("1", fspx.version.to_string(), sections, rdna_off, rdna_size)
    } else {
        (
            "0",
            "none".to_string(),
            "none".to_string(),
            "none".to_string(),
            "none".to_string(),
        )
    };
    format!(
        "bx-shader event={event} status={status} detail={detail} kind={}({}) stage={}({}) sm_major={} sm_minor={} container_size={} dxil_chunk_size={} accc_chunk_size={} has_root_signature={} digest={} fspx={fspx} fspx_version={version} sections={sections} rdna_off={rdna_off} rdna_size={rdna_size}",
        kind_name(info.kind),
        abi_kind(info.kind),
        stage_name(info.stage),
        abi_stage(info.stage),
        info.shader_model_major,
        info.shader_model_minor,
        info.container_size,
        info.dxil_size,
        info.accc_size,
        u32::from(info.has_root_signature),
        hex_digest(&info.digest),
    )
}

fn log_accc_unsupported(info: &ShaderInspection) {
    emit(format_inspection(
        "prepare",
        "unsupported",
        "no_dxil_passthrough",
        info,
    ));
}

fn to_c_inspection(info: &DxbcSummary) -> BxShaderInspection {
    BxShaderInspection {
        kind: abi_kind(info.kind),
        stage: abi_stage(info.stage),
        shader_model_major: u32::from(info.shader_model_major),
        shader_model_minor: u32::from(info.shader_model_minor),
        container_size: info.container_size,
        dxil_chunk_size: info.dxil_size,
        accc_chunk_size: info.accc_size,
        has_root_signature: u32::from(info.has_root_signature),
        digest_hash: info.digest,
    }
}

fn input_bytes<'a>(bytes: *const u8, len: usize) -> Option<&'a [u8]> {
    if len == 0 {
        return Some(&[]);
    }
    if bytes.is_null() {
        return None;
    }
    // SAFETY: The caller of the unsafe entry point guarantees `bytes` is
    // readable for `len` bytes when it is non-null. `len` is non-zero here.
    Some(unsafe { std::slice::from_raw_parts(bytes, len) })
}

fn alloc_copy(src: &[u8]) -> Result<*mut u8, ()> {
    if src.is_empty() {
        return Err(());
    }
    let layout = Layout::from_size_align(src.len(), 1).map_err(|_| ())?;
    // SAFETY: `layout` has a non-zero size and alignment 1.
    let ptr = unsafe { alloc(layout) };
    if ptr.is_null() {
        return Err(());
    }
    // SAFETY: `alloc` returned a writable block of `src.len()` bytes, and
    // `src` is a valid readable region of that length. The regions do not
    // overlap.
    unsafe {
        ptr::copy_nonoverlapping(src.as_ptr(), ptr, src.len());
    }
    Ok(ptr)
}

fn guard(body: impl FnOnce() -> i32 + std::panic::UnwindSafe) -> i32 {
    match catch_unwind(body) {
        Ok(status) => status,
        Err(_) => BX_SHADER_ERR_INVALID_BLOB,
    }
}

fn inspect_status(bytes: *const u8, len: usize, out_info: *mut BxShaderInspection) -> i32 {
    if out_info.is_null() {
        return BX_SHADER_ERR_INVALID_BLOB;
    }
    let Some(bytes) = input_bytes(bytes, len) else {
        // SAFETY: `out_info` was checked non-null and the caller guarantees it
        // is writable for one `BxShaderInspection`.
        unsafe { out_info.write(BxShaderInspection::default()) };
        return BX_SHADER_ERR_INVALID_BLOB;
    };
    match summarize_dxbc(bytes) {
        Ok(info) => {
            let c_info = to_c_inspection(&info);
            // SAFETY: `out_info` is non-null and writable for one inspection.
            unsafe { out_info.write(c_info) };
            BX_SHADER_OK
        }
        Err(_) => {
            // SAFETY: `out_info` is non-null and writable for one inspection.
            unsafe { out_info.write(BxShaderInspection::default()) };
            BX_SHADER_ERR_INVALID_BLOB
        }
    }
}

fn prepare_status(
    in_bytes: *const u8,
    in_len: usize,
    out_bytes: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    if out_bytes.is_null() || out_len.is_null() {
        return BX_SHADER_ERR_INVALID_BLOB;
    }
    // SAFETY: both pointers were checked non-null and the caller guarantees
    // they are writable.
    unsafe {
        *out_bytes = ptr::null_mut();
        *out_len = 0;
    }
    let Some(bytes) = input_bytes(in_bytes, in_len) else {
        return BX_SHADER_ERR_INVALID_BLOB;
    };
    let container_size = match dxil_container_len(bytes) {
        Ok(Some(size)) => size,
        Ok(None) => {
            return match inspect_dxbc(bytes) {
                Ok(info) if info.kind == ShaderKind::AcccOnly => {
                    log_accc_unsupported(&info);
                    BX_SHADER_ERR_UNSUPPORTED
                }
                Ok(_) => BX_SHADER_ERR_UNSUPPORTED,
                Err(_) => BX_SHADER_ERR_INVALID_BLOB,
            };
        }
        Err(_) => return BX_SHADER_ERR_INVALID_BLOB,
    };
    let Some(len) = usize::try_from(container_size).ok() else {
        return BX_SHADER_ERR_INVALID_BLOB;
    };
    if len == 0 || len > bytes.len() {
        return BX_SHADER_ERR_INVALID_BLOB;
    }
    let ptr = match alloc_copy(&bytes[..len]) {
        Ok(ptr) => ptr,
        Err(()) => return BX_SHADER_ERR_OOM,
    };
    // SAFETY: `out_bytes` and `out_len` are non-null and writable. `len` is
    // the container size, which is not larger than `bytes`.
    unsafe {
        *out_bytes = ptr;
        *out_len = len;
    }
    BX_SHADER_OK
}

/// Inspect `bytes` without allocating.
///
/// # Safety
///
/// When `bytes` is non-null it must be readable for `len` bytes. A null
/// `bytes` pointer is not dereferenced. `out_info` must be non-null and
/// writable; a null `out_info` returns [`BX_SHADER_ERR_INVALID_BLOB`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bx_shader_inspect(
    bytes: *const u8,
    len: usize,
    out_info: *mut BxShaderInspection,
) -> i32 {
    let status = guard(AssertUnwindSafe(|| inspect_status(bytes, len, out_info)));
    if status == BX_SHADER_ERR_INVALID_BLOB && !out_info.is_null() {
        // SAFETY: a non-null `out_info` is writable for one inspection. This
        // also covers a panic after a partial write.
        unsafe { out_info.write(BxShaderInspection::default()) };
    }
    status
}

/// Copy a DXIL container, or report that an ACCC-only container cannot be
/// prepared for D3DMetal.
///
/// On [`BX_SHADER_OK`], `*out_bytes` is a copy of the first `container_size`
/// bytes and `*out_len` is that size. Bytes past `container_size` are not
/// copied. A `DXIL` chunk is copied even when an `FSPX` table in the same
/// container is malformed. The caller frees the pointer with
/// [`bx_shader_free_buffer`]. On every other status, `*out_bytes` is null and
/// `*out_len` is 0 when the output pointers are non-null.
///
/// # Safety
///
/// When `in_bytes` is non-null it must be readable for `in_len` bytes.
/// `out_bytes` and `out_len` must both be non-null and writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bx_shader_prepare_for_d3dmetal(
    in_bytes: *const u8,
    in_len: usize,
    out_bytes: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    let status = guard(AssertUnwindSafe(|| {
        prepare_status(in_bytes, in_len, out_bytes, out_len)
    }));
    if status != BX_SHADER_OK && !out_bytes.is_null() && !out_len.is_null() {
        // SAFETY: the caller guarantees both pointers are writable. A panic
        // after publication drops the copy instead of returning it.
        unsafe {
            let ptr = *out_bytes;
            let len = *out_len;
            *out_bytes = ptr::null_mut();
            *out_len = 0;
            if !ptr.is_null() && len > 0 {
                free_buffer(ptr, len);
            }
        }
    }
    status
}

fn free_buffer(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    let Ok(layout) = Layout::from_size_align(len, 1) else {
        return;
    };
    // SAFETY: The caller guarantees `ptr` was allocated by `alloc_copy` with
    // this layout (size `len`, alignment 1) and has not been freed.
    unsafe { dealloc(ptr, layout) };
}

/// Free a buffer allocated by [`bx_shader_prepare_for_d3dmetal`].
///
/// A null `ptr` or a `len` of 0 is a no-op. `len` must be the length returned
/// in `out_len` for that pointer. The allocation uses alignment 1.
///
/// # Safety
///
/// When `ptr` is non-null and `len` is non-zero, `ptr` must have been returned
/// by [`bx_shader_prepare_for_d3dmetal`] and `len` must be the matching length.
/// The pointer must not be freed twice.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bx_shader_free_buffer(ptr: *mut u8, len: usize) {
    let _ = catch_unwind(AssertUnwindSafe(|| free_buffer(ptr, len)));
}

/// Mirror of `bx_shader_root_parameter_t`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BxShaderRootParameter {
    pub r#type: u32,
    pub num_32bit_values: u32,
    pub shader_register: u32,
    pub register_space: u32,
}

/// Mirror of `bx_shader_root_layout_t`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BxShaderRootLayout {
    pub parameters: *const BxShaderRootParameter,
    pub parameter_count: u32,
    pub flags: u32,
}

/// Mirror of `bx_shader_pair_translation_t` (`abi/include/bx_shader_bridge.h`).
///
/// Two `uint64_t` keys, then four `(pointer, length)` pairs. The struct is
/// 80 bytes with 8-byte alignment on the 64-bit targets this ABI is written
/// for.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BxShaderPairTranslation {
    pub vs_key: u64,
    pub ps_key: u64,
    pub vs_hlsl: *mut u8,
    pub vs_hlsl_len: usize,
    pub ps_hlsl: *mut u8,
    pub ps_hlsl_len: usize,
    pub layout: *mut u8,
    pub layout_len: usize,
    pub reason: *mut u8,
    pub reason_len: usize,
}

const _: () = {
    assert!(std::mem::size_of::<BxShaderPairTranslation>() == 80);
    assert!(std::mem::align_of::<BxShaderPairTranslation>() == 8);
    assert!(std::mem::offset_of!(BxShaderPairTranslation, vs_key) == 0);
    assert!(std::mem::offset_of!(BxShaderPairTranslation, ps_key) == 8);
    assert!(std::mem::offset_of!(BxShaderPairTranslation, vs_hlsl) == 16);
    assert!(std::mem::offset_of!(BxShaderPairTranslation, vs_hlsl_len) == 24);
    assert!(std::mem::offset_of!(BxShaderPairTranslation, ps_hlsl) == 32);
    assert!(std::mem::offset_of!(BxShaderPairTranslation, ps_hlsl_len) == 40);
    assert!(std::mem::offset_of!(BxShaderPairTranslation, layout) == 48);
    assert!(std::mem::offset_of!(BxShaderPairTranslation, layout_len) == 56);
    assert!(std::mem::offset_of!(BxShaderPairTranslation, reason) == 64);
    assert!(std::mem::offset_of!(BxShaderPairTranslation, reason_len) == 72);
};

impl BxShaderPairTranslation {
    const EMPTY: Self = Self {
        vs_key: 0,
        ps_key: 0,
        vs_hlsl: ptr::null_mut(),
        vs_hlsl_len: 0,
        ps_hlsl: ptr::null_mut(),
        ps_hlsl_len: 0,
        layout: ptr::null_mut(),
        layout_len: 0,
        reason: ptr::null_mut(),
        reason_len: 0,
    };

    /// Release every buffer this structure owns and clear it.
    fn free_buffers(&mut self) {
        for (buffer, len) in [
            (&mut self.vs_hlsl, &mut self.vs_hlsl_len),
            (&mut self.ps_hlsl, &mut self.ps_hlsl_len),
            (&mut self.layout, &mut self.layout_len),
            (&mut self.reason, &mut self.reason_len),
        ] {
            free_buffer(*buffer, *len);
            *buffer = ptr::null_mut();
            *len = 0;
        }
    }
}

/// 64-bit FNV-1a, the documented cache key of a shader as the title passes it.
fn fnv1a64(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Publish `text` into `(buffer, len)`, leaving both empty for empty text.
///
/// Uses the same `alloc_copy` + `free_buffer` ownership as
/// [`bx_shader_prepare_for_d3dmetal`], so `bx_shader_free_buffer` frees it too.
fn publish(text: &str, buffer: &mut *mut u8, len: &mut usize) -> Result<(), ()> {
    if text.is_empty() {
        return Ok(());
    }
    *buffer = alloc_copy(text.as_bytes())?;
    *len = text.len();
    Ok(())
}

/// The translation shared by both entry points.
fn translate_pair_status(vs: &[u8], ps: &[u8], out: &mut BxShaderPairTranslation) -> i32 {
    if vs.is_empty() || ps.is_empty() {
        return BX_SHADER_ERR_INVALID_BLOB;
    }
    out.vs_key = fnv1a64(vs);
    out.ps_key = fnv1a64(ps);
    // An input that holds no console code is invalid; code the translator
    // does not model is unsupported and says why.
    if gfx10_translate::container::code_words(vs).is_err()
        || gfx10_translate::container::code_words(ps).is_err()
    {
        return BX_SHADER_ERR_INVALID_BLOB;
    }
    match gfx10_translate::translate_blobs(vs, ps) {
        Ok(translated) => {
            let published = publish(&translated.vs_hlsl, &mut out.vs_hlsl, &mut out.vs_hlsl_len)
                .and_then(|()| publish(&translated.ps_hlsl, &mut out.ps_hlsl, &mut out.ps_hlsl_len))
                .and_then(|()| publish(&translated.layout, &mut out.layout, &mut out.layout_len));
            match published {
                Ok(()) => BX_SHADER_OK,
                Err(()) => BX_SHADER_ERR_OOM,
            }
        }
        Err(reason) => match publish(&reason.0, &mut out.reason, &mut out.reason_len) {
            Ok(()) => BX_SHADER_ERR_UNSUPPORTED,
            Err(()) => BX_SHADER_ERR_OOM,
        },
    }
}

/// Translate a console vertex/pixel shader pair to HLSL.
///
/// # Safety
///
/// When `vs_bytes` and `ps_bytes` are non-null they must be readable for
/// their lengths. `out` must be null or point to a writable
/// [`BxShaderPairTranslation`]; its previous contents are **overwritten
/// without being freed**, so a caller reusing a structure frees it first.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bx_shader_translate_pair(
    vs_bytes: *const u8,
    vs_len: usize,
    ps_bytes: *const u8,
    ps_len: usize,
    out: *mut BxShaderPairTranslation,
) -> i32 {
    if out.is_null() {
        return BX_SHADER_ERR_INVALID_BLOB;
    }
    // SAFETY: `out` is non-null and the caller guarantees it is writable.
    unsafe { out.write(BxShaderPairTranslation::EMPTY) };
    let mut result = BxShaderPairTranslation::EMPTY;
    let status = match catch_unwind(AssertUnwindSafe(|| {
        match (input_bytes(vs_bytes, vs_len), input_bytes(ps_bytes, ps_len)) {
            (Some(vs), Some(ps)) => translate_pair_status(vs, ps, &mut result),
            _ => BX_SHADER_ERR_INVALID_BLOB,
        }
    })) {
        Ok(status) => status,
        Err(_) => BX_SHADER_ERR_TRANSLATE,
    };
    // Buffers that do not belong to the returned status are not handed out.
    if status != BX_SHADER_OK && status != BX_SHADER_ERR_UNSUPPORTED {
        result.free_buffers();
    }
    // SAFETY: as above.
    unsafe { out.write(result) };
    status
}

/// The rooted form of [`bx_shader_translate_pair`].
///
/// Ink's `gfx10-translate` does **not** yet model a root layout, so this
/// returns [`BX_SHADER_ERR_UNSUPPORTED`] with a reason rather than silently
/// falling back to the unrooted path — which would produce a **wrong input
/// layout**, because the unrooted translator treats every root parameter as a
/// descriptor table. A null `layout` gives exactly
/// [`bx_shader_translate_pair`], as the header promises.
///
/// # Safety
///
/// As [`bx_shader_translate_pair`]. `layout` must be null or readable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bx_shader_translate_pair_rooted(
    vs_bytes: *const u8,
    vs_len: usize,
    ps_bytes: *const u8,
    ps_len: usize,
    layout: *const BxShaderRootLayout,
    out: *mut BxShaderPairTranslation,
) -> i32 {
    if layout.is_null() {
        // SAFETY: the caller's guarantees are those of the unrooted form.
        return unsafe { bx_shader_translate_pair(vs_bytes, vs_len, ps_bytes, ps_len, out) };
    }
    if out.is_null() {
        return BX_SHADER_ERR_INVALID_BLOB;
    }
    let mut result = BxShaderPairTranslation::EMPTY;
    let status = match catch_unwind(AssertUnwindSafe(|| {
        match (input_bytes(vs_bytes, vs_len), input_bytes(ps_bytes, ps_len)) {
            (Some(vs), Some(ps)) => {
                if vs.is_empty() || ps.is_empty() {
                    return BX_SHADER_ERR_INVALID_BLOB;
                }
                result.vs_key = fnv1a64(vs);
                result.ps_key = fnv1a64(ps);
                let reason = "rooted translation is not implemented: gfx10-translate \
                              models no root signature layout, so a root CBV, SRV, UAV or \
                              constants parameter would be mis-read as a descriptor table";
                match publish(reason, &mut result.reason, &mut result.reason_len) {
                    Ok(()) => BX_SHADER_ERR_UNSUPPORTED,
                    Err(()) => BX_SHADER_ERR_OOM,
                }
            }
            _ => BX_SHADER_ERR_INVALID_BLOB,
        }
    })) {
        Ok(status) => status,
        Err(_) => BX_SHADER_ERR_TRANSLATE,
    };
    if status != BX_SHADER_OK && status != BX_SHADER_ERR_UNSUPPORTED {
        result.free_buffers();
    }
    // SAFETY: as above.
    unsafe { out.write(result) };
    status
}

/// Free every buffer of a translation and clear it. A null pointer is a no-op.
///
/// # Safety
///
/// `translation` must be null or point to a structure filled by
/// [`bx_shader_translate_pair`] or [`bx_shader_translate_pair_rooted`] whose
/// buffers have not been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bx_shader_free_pair_translation(
    translation: *mut BxShaderPairTranslation,
) {
    if translation.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: non-null, and the caller guarantees it is a filled structure.
        let t = unsafe { &mut *translation };
        t.free_buffers();
        *t = BxShaderPairTranslation::EMPTY;
    }));
}

#[cfg(test)]
mod pair_translation_tests {
    use super::*;

    fn golden(name: &str) -> String {
        let path = format!(
            "{}/../gfx10-translate/tests/goldens/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"))
    }

    fn words(hex: &str) -> Vec<u8> {
        hex.split_whitespace()
            .flat_map(|w| u32::from_str_radix(w, 16).unwrap().to_le_bytes())
            .collect()
    }

    fn alu_pair() -> (Vec<u8>, Vec<u8>) {
        (words(&golden("alu.vs.hex")), words(&golden("alu.ps.hex")))
    }

    #[test]
    fn a_real_console_pair_translates_and_frees() {
        let (vs, ps) = alu_pair();
        let mut out = BxShaderPairTranslation::EMPTY;
        // SAFETY: `vs`/`ps` are readable for their lengths and `out` is writable.
        let status = unsafe {
            bx_shader_translate_pair(vs.as_ptr(), vs.len(), ps.as_ptr(), ps.len(), &mut out)
        };
        assert_eq!(status, BX_SHADER_OK, "the alu pair must translate");
        assert!(out.vs_hlsl_len > 0, "VS HLSL must be non-empty");
        assert!(out.ps_hlsl_len > 0, "PS HLSL must be non-empty");
        assert!(out.layout_len > 0, "the input layout must be non-empty");
        assert!(
            out.vs_key != 0 && out.ps_key != 0,
            "cache keys are published"
        );
        // SAFETY: `out` was filled by the call and has not been freed.
        unsafe { bx_shader_free_pair_translation(&mut out) };
        assert!(out.vs_hlsl.is_null() && out.ps_hlsl.is_null());
        assert_eq!(out.vs_hlsl_len, 0);
        assert_eq!(out.layout_len, 0);
    }

    #[test]
    fn a_second_call_after_freeing_succeeds() {
        let (vs, ps) = alu_pair();
        let mut out = BxShaderPairTranslation::EMPTY;
        for round in 0..2 {
            // SAFETY: as above; `out` is freed at the end of each round.
            let status = unsafe {
                bx_shader_translate_pair(vs.as_ptr(), vs.len(), ps.as_ptr(), ps.len(), &mut out)
            };
            assert_eq!(status, BX_SHADER_OK, "round {round} must translate");
            assert!(out.vs_hlsl_len > 0);
            // SAFETY: `out` was filled by this round and not yet freed.
            unsafe { bx_shader_free_pair_translation(&mut out) };
        }
    }

    #[test]
    fn a_null_layout_gives_the_unrooted_translation() {
        let (vs, ps) = alu_pair();
        let mut out = BxShaderPairTranslation::EMPTY;
        // SAFETY: a null `layout` is the unrooted form by contract.
        let status = unsafe {
            bx_shader_translate_pair_rooted(
                vs.as_ptr(),
                vs.len(),
                ps.as_ptr(),
                ps.len(),
                ptr::null(),
                &mut out,
            )
        };
        assert_eq!(status, BX_SHADER_OK);
        assert!(out.vs_hlsl_len > 0);
        // SAFETY: `out` was filled by the call and has not been freed.
        unsafe { bx_shader_free_pair_translation(&mut out) };
    }

    #[test]
    fn a_non_null_layout_is_unsupported_with_a_reason() {
        let (vs, ps) = alu_pair();
        let layout = BxShaderRootLayout {
            parameters: ptr::null(),
            parameter_count: 0,
            flags: 0,
        };
        let mut out = BxShaderPairTranslation::EMPTY;
        // SAFETY: `layout` is readable and `out` is writable.
        let status = unsafe {
            bx_shader_translate_pair_rooted(
                vs.as_ptr(),
                vs.len(),
                ps.as_ptr(),
                ps.len(),
                &layout,
                &mut out,
            )
        };
        assert_eq!(status, BX_SHADER_ERR_UNSUPPORTED);
        assert!(out.reason_len > 0, "the refusal must publish a reason");
        // SAFETY: `out` was filled by the call and has not been freed.
        unsafe { bx_shader_free_pair_translation(&mut out) };
    }

    #[test]
    fn a_null_out_is_invalid() {
        let (vs, ps) = alu_pair();
        // SAFETY: `out` is null, which the contract rejects.
        let status = unsafe {
            bx_shader_translate_pair(
                vs.as_ptr(),
                vs.len(),
                ps.as_ptr(),
                ps.len(),
                ptr::null_mut(),
            )
        };
        assert_eq!(status, BX_SHADER_ERR_INVALID_BLOB);
    }

    #[test]
    fn an_empty_input_is_invalid() {
        let (_vs, ps) = alu_pair();
        let empty: [u8; 0] = [];
        let mut out = BxShaderPairTranslation::EMPTY;
        // SAFETY: `empty` is a valid zero-length slice; `out` is writable.
        let status =
            unsafe { bx_shader_translate_pair(empty.as_ptr(), 0, ps.as_ptr(), ps.len(), &mut out) };
        assert_eq!(status, BX_SHADER_ERR_INVALID_BLOB);
    }

    #[test]
    fn a_free_of_a_null_translation_is_a_no_op() {
        // SAFETY: a null pointer is documented as a no-op.
        unsafe { bx_shader_free_pair_translation(ptr::null_mut()) };
    }
}
