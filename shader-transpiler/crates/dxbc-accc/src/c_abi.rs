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

use gfx10_translate::{Inst, RootKind, RootLayout, RootParameter, Translation, Unsupported};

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
    publish_translation(gfx10_translate::translate_blobs(vs, ps), out)
}

/// Publish a successful translation, or the reason it was refused, into `out`.
///
/// The buffers use the ownership of [`publish`], so both free functions release
/// them.
fn publish_translation(
    translated: Result<Translation, Unsupported>,
    out: &mut BxShaderPairTranslation,
) -> i32 {
    match translated {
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

/// Decode one console blob exactly as [`gfx10_translate::translate_blobs`] does,
/// so a rooted refusal reads like an unrooted one.
fn decode_console_blob(blob: &[u8], what: &str) -> Result<Vec<Inst>, Unsupported> {
    let words = gfx10_translate::container::code_words(blob)
        .map_err(|e| Unsupported(format!("{what}: {e}")))?;
    gfx10_translate::decode(&words).map_err(|e| Unsupported(format!("{what} decode: {e}")))
}

/// Read and validate the caller's root layout.
///
/// `None` is the invalid layout the header names: `parameters` NULL with a
/// non-zero `parameter_count`, a parameter `type` outside `0..=4`, or a count
/// whose element slice would not be addressable. A parameter's
/// `num_32bit_values`, `shader_register` and `register_space` are copied as
/// given.
///
/// `memory_based` is always `false`, and **that is a caller-visible limitation, not a
/// default**: the header names `D3D12XBOX_ROOT_SIGNATURE_FLAG_FORCE_MEMORY_BASED_ABI` as
/// the memory mapping form of the rooted call but does not define that flag's bit for this
/// ABI (and `flags` carries the whole `D3D12_ROOT_SIGNATURE_FLAGS` set), so choosing the
/// memory form from an unknown bit would guess. The register form is therefore the only one
/// this entry point asks the translator for, and a caller that passes a signature it knows
/// to be memory-based would get its shader translated with the **register** mapping —
/// `s(8 + d)` rather than byte `4 * d` of root data — and `BX_SHADER_OK` with wrong HLSL.
/// Do not pass a memory-based signature to this call until the flag's bit is defined and
/// handled here.
///
/// # Safety
///
/// When `layout.parameters` is non-null and `layout.parameter_count` is
/// non-zero, the array must be readable for that many
/// [`BxShaderRootParameter`]s.
unsafe fn read_root_layout(layout: &BxShaderRootLayout) -> Option<RootLayout> {
    let count = layout.parameter_count as usize;
    // A NULL array with no parameters describes an empty signature; every root
    // value a shader reads is then outside it. This is not the header's
    // invalid layout, which is a NULL array with a non-zero count.
    if count == 0 {
        return Some(RootLayout::default());
    }
    if layout.parameters.is_null() {
        return None;
    }
    // `from_raw_parts` requires the slice's byte size not to exceed
    // `isize::MAX`. A count that large cannot be satisfied on any real root
    // signature, and reserving it eagerly would abort the process on allocation
    // failure, so a count that cannot be reserved is reported instead of
    // attempted.
    if count > isize::MAX as usize / std::mem::size_of::<BxShaderRootParameter>() {
        return None;
    }
    let mut root = Vec::new();
    if root.try_reserve_exact(count).is_err() {
        return None;
    }
    // SAFETY: non-null, and the caller guarantees this many readable elements.
    let parameters = unsafe { std::slice::from_raw_parts(layout.parameters, count) };
    for parameter in parameters {
        let kind = match parameter.r#type {
            0 => RootKind::Table,
            1 => RootKind::Constants,
            2 => RootKind::Cbv,
            3 => RootKind::Srv,
            4 => RootKind::Uav,
            _ => return None,
        };
        root.push(RootParameter {
            kind,
            values: parameter.num_32bit_values,
            register: parameter.shader_register,
            space: parameter.register_space,
        });
    }
    Some(RootLayout {
        parameters: root,
        memory_based: false,
    })
}

/// The rooted form of [`translate_pair_status`]: the same keys and console-code
/// validation, then a translation against the validated layout.
fn translate_pair_status_rooted(
    vs: &[u8],
    ps: &[u8],
    layout: &BxShaderRootLayout,
    out: &mut BxShaderPairTranslation,
) -> i32 {
    if vs.is_empty() || ps.is_empty() {
        return BX_SHADER_ERR_INVALID_BLOB;
    }
    // The header promises the keys whenever both inputs are readable, also
    // when the translation is refused.
    out.vs_key = fnv1a64(vs);
    out.ps_key = fnv1a64(ps);
    if gfx10_translate::container::code_words(vs).is_err()
        || gfx10_translate::container::code_words(ps).is_err()
    {
        return BX_SHADER_ERR_INVALID_BLOB;
    }
    // SAFETY: the entry point requires `layout` to be readable, and its
    // `parameters` array readable for `parameter_count` elements.
    let Some(root) = (unsafe { read_root_layout(layout) }) else {
        return BX_SHADER_ERR_INVALID_BLOB;
    };
    // The header promises entry k of root parameter i at register k of space
    // `100 + i`, with `USE CB <root parameter> <entry>` lines for parameters
    // other than 0. `gfx10-translate` now numbers each table by the root
    // parameter its pointer belongs to, so the layout is passed through as
    // given: the translator refuses a descriptor load from a value that is not
    // a table parameter.
    let translated = decode_console_blob(vs, "VS").and_then(|vs| {
        decode_console_blob(ps, "PS")
            .and_then(|ps| gfx10_translate::translate_pair_rooted(&vs, &ps, Some(&root)))
    });
    publish_translation(translated, out)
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

/// Translate a console vertex/pixel shader pair with the pipeline's root layout.
///
/// A null `layout` is exactly [`bx_shader_translate_pair`]. Otherwise the
/// layout is validated and [`gfx10_translate::translate_pair_rooted`] resolves
/// each packed root value to the parameter the layout says it is: a descriptor
/// table keeps the ABI's per-parameter form — entry `k` of root parameter `i`
/// is register `k` of space `100 + i`, named `cb<i>_<k>` / `tex<i>_<k>` and
/// listed as `USE CB <i> <k>` / `USE TEX <i> <k>` for `i != 0` (root parameter
/// 0 keeps the prototype's `cb<k>` / `USE CB <k>` names) — and a root CBV,
/// SRV, UAV or constants parameter is declared at the title's own register and
/// space and adds a `USE ROOT <root parameter>` layout line. A shader that
/// reads root data the layout does not describe is
/// [`BX_SHADER_ERR_UNSUPPORTED`] with a reason.
///
/// A layout whose `parameters` is NULL with a non-zero `parameter_count`, or
/// whose parameter `type` is outside `0..=4`, is
/// [`BX_SHADER_ERR_INVALID_BLOB`], as the header says.
///
/// `flags` is accepted and ignored, and **a memory-based signature must not be passed here**: the
/// header names `D3D12XBOX_ROOT_SIGNATURE_FLAG_FORCE_MEMORY_BASED_ABI` as the memory mapping form
/// but does not define its bit for this call, so this ABI cannot detect it and would translate
/// such a shader with the register mapping and return `BX_SHADER_OK`.
///
/// # Safety
///
/// As [`bx_shader_translate_pair`]. `layout` must be null or readable, and
/// `layout.parameters` readable for `layout.parameter_count` elements when it
/// is non-null with a non-zero count.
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
    // SAFETY: `out` is non-null and the caller guarantees it is writable.
    unsafe { out.write(BxShaderPairTranslation::EMPTY) };
    let mut result = BxShaderPairTranslation::EMPTY;
    let status = match catch_unwind(AssertUnwindSafe(|| {
        match (input_bytes(vs_bytes, vs_len), input_bytes(ps_bytes, ps_len)) {
            (Some(vs), Some(ps)) => {
                // SAFETY: `layout` is non-null and the caller guarantees it is
                // readable for one structure and its parameter array.
                translate_pair_status_rooted(vs, ps, unsafe { &*layout }, &mut result)
            }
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

    /// The bytes of a published buffer. A zero length must come with a null
    /// pointer, as [`publish`] leaves it.
    fn published(ptr: *const u8, len: usize) -> Vec<u8> {
        if len == 0 {
            assert!(ptr.is_null(), "an empty buffer must not carry a pointer");
            return Vec::new();
        }
        assert!(!ptr.is_null(), "a non-empty buffer must carry a pointer");
        // SAFETY: a published buffer is readable for its length until the
        // translation is freed.
        unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
    }

    fn published_text(ptr: *const u8, len: usize) -> String {
        String::from_utf8(published(ptr, len)).expect("published text is UTF-8")
    }

    fn root_parameter(kind: u32, values: u32, register: u32, space: u32) -> BxShaderRootParameter {
        BxShaderRootParameter {
            r#type: kind,
            num_32bit_values: values,
            shader_register: register,
            register_space: space,
        }
    }

    /// The synthetic programs of `gfx10-translate/tests/root.rs` (our own
    /// assembly, llvm-mc gfx1030), used there to pin the translator's root
    /// model; the ABI must resolve the same root values.
    ///
    /// v_mov_b32 v0, 1.0 ; exp mrt0 v0, v0, v0, v0 done vm ; s_endpgm
    const FLAT_PS: &str = "7e0002f2 f800180f 00000000 bf810000";
    // Root values: 0 table pointer (s8); 1, 2 SRV address (s9, s10);
    // 3, 4 constants (s11, s12); 5, 6 CBV address (s13, s14).
    //   s_load_dwordx4 s[16:19], s[8:9], 0x20     entry 1 of the table
    //   buffer_load_dwordx4 v[0:3], v0, s[0:3]    the root SRV's element v0
    //   s_buffer_load_dwordx4 s[4:7], s[4:7], 0x10   the root CBV's bytes 16..31
    //   v0 *= s11 ; v1 *= s12 ; v2 += s4 ; v3 += s16 ; exp pos0 ; s_endpgm
    const REGISTER_FORM_VS: &str = "be800309 8801ff0a 00100000 be8203c1 be8303ff 11014fac e0382000 80000000 \
         be84030d 8805ff0e 00100000 be8603c1 be8703ff 11014fac f4280102 fa000010 be890380 f4080404 fa000020 f4280408 fa000000 \
         1000000b 1002020c 06040404 06060610 f80008cf 03020100 bf810000";

    /// Run the rooted entry point over an instruction-word pair.
    fn translate_rooted(
        vs_hex: &str,
        ps_hex: &str,
        layout: &BxShaderRootLayout,
    ) -> (i32, BxShaderPairTranslation) {
        let vs = words(vs_hex);
        let ps = words(ps_hex);
        let mut out = BxShaderPairTranslation::EMPTY;
        // SAFETY: both blobs are readable for their lengths, `layout` points
        // at a live parameter array, and `out` is writable.
        let status = unsafe {
            bx_shader_translate_pair_rooted(
                vs.as_ptr(),
                vs.len(),
                ps.as_ptr(),
                ps.len(),
                layout,
                &mut out,
            )
        };
        (status, out)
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
    fn a_null_layout_gives_exactly_the_unrooted_translation() {
        let (vs, ps) = alu_pair();
        let mut unrooted = BxShaderPairTranslation::EMPTY;
        let mut rooted = BxShaderPairTranslation::EMPTY;
        // SAFETY: both calls get readable blobs and a writable `out`; a null
        // `layout` is the unrooted form by contract.
        let (unrooted_status, rooted_status) = unsafe {
            (
                bx_shader_translate_pair(
                    vs.as_ptr(),
                    vs.len(),
                    ps.as_ptr(),
                    ps.len(),
                    &mut unrooted,
                ),
                bx_shader_translate_pair_rooted(
                    vs.as_ptr(),
                    vs.len(),
                    ps.as_ptr(),
                    ps.len(),
                    ptr::null(),
                    &mut rooted,
                ),
            )
        };
        assert_eq!(unrooted_status, BX_SHADER_OK);
        assert_eq!(rooted_status, BX_SHADER_OK);
        assert_eq!(rooted.vs_key, unrooted.vs_key);
        assert_eq!(rooted.ps_key, unrooted.ps_key);
        assert_eq!(
            published(rooted.vs_hlsl, rooted.vs_hlsl_len),
            published(unrooted.vs_hlsl, unrooted.vs_hlsl_len),
            "the VS HLSL must be byte-identical"
        );
        assert_eq!(
            published(rooted.ps_hlsl, rooted.ps_hlsl_len),
            published(unrooted.ps_hlsl, unrooted.ps_hlsl_len),
            "the PS HLSL must be byte-identical"
        );
        assert_eq!(
            published(rooted.layout, rooted.layout_len),
            published(unrooted.layout, unrooted.layout_len),
            "the layout must be byte-identical"
        );
        assert!(rooted.reason.is_null() && unrooted.reason.is_null());
        // SAFETY: both structures were filled by the calls and not yet freed.
        unsafe {
            bx_shader_free_pair_translation(&mut unrooted);
            bx_shader_free_pair_translation(&mut rooted);
        }
    }

    #[test]
    fn a_layout_that_describes_the_root_reads_translates() {
        // Table, root SRV at t3 space 2, two constants at b1 space 0, root CBV
        // at b2 space 1: the mixed layout of `gfx10-translate/tests/root.rs`.
        let parameters = [
            root_parameter(0, 0, 0, 0),
            root_parameter(3, 0, 3, 2),
            root_parameter(1, 2, 1, 0),
            root_parameter(2, 0, 2, 1),
        ];
        let layout = BxShaderRootLayout {
            parameters: parameters.as_ptr(),
            parameter_count: parameters.len() as u32,
            flags: 0,
        };
        let (status, mut out) = translate_rooted(REGISTER_FORM_VS, FLAT_PS, &layout);
        assert_eq!(status, BX_SHADER_OK);
        let hlsl = published_text(out.vs_hlsl, out.vs_hlsl_len);
        assert!(
            hlsl.contains("ByteAddressBuffer rootbuf1 : register(t3, space2);"),
            "{hlsl}"
        );
        assert!(
            hlsl.contains(
                "cbuffer ROOTC2 : register(b1, space0) { uint rootc2_0; uint rootc2_1; };"
            ),
            "{hlsl}"
        );
        assert!(
            hlsl.contains("cbuffer ROOTCB3 : register(b2, space1) { uint4 rootcb3[4096]; };"),
            "{hlsl}"
        );
        assert!(
            hlsl.contains("rootbuf1.Load((v0 * 16u + 0u) + 0u)"),
            "{hlsl}"
        );
        assert_eq!(
            published_text(out.layout, out.layout_len),
            "USE CB 1\nUSE ROOT 1\nUSE ROOT 2\nUSE ROOT 3\n"
        );
        assert!(out.reason.is_null());
        // The free function releases all three buffers and clears the structure.
        // SAFETY: `out` was filled by the call and has not been freed.
        unsafe { bx_shader_free_pair_translation(&mut out) };
        assert!(
            out.vs_hlsl.is_null()
                && out.ps_hlsl.is_null()
                && out.layout.is_null()
                && out.reason.is_null()
        );
        assert_eq!(out.vs_hlsl_len, 0);
        assert_eq!(out.ps_hlsl_len, 0);
        assert_eq!(out.layout_len, 0);
        assert_eq!(out.reason_len, 0);
    }

    #[test]
    fn a_layout_that_does_not_describe_the_root_reads_is_unsupported() {
        // One table does not describe root value 1 (s9, the root SRV's address).
        let parameters = [root_parameter(0, 0, 0, 0)];
        let layout = BxShaderRootLayout {
            parameters: parameters.as_ptr(),
            parameter_count: parameters.len() as u32,
            flags: 0,
        };
        let (status, mut out) = translate_rooted(REGISTER_FORM_VS, FLAT_PS, &layout);
        assert_eq!(status, BX_SHADER_ERR_UNSUPPORTED);
        assert!(
            out.vs_hlsl.is_null() && out.ps_hlsl.is_null() && out.layout.is_null(),
            "a refusal hands out no translation"
        );
        let reason = published_text(out.reason, out.reason_len);
        assert!(
            reason.contains("beyond the root signature") && reason.contains("s9"),
            "the refusal must name the register and why, got: {reason}"
        );
        // SAFETY: `out` was filled by the call and has not been freed.
        unsafe { bx_shader_free_pair_translation(&mut out) };
        assert!(out.reason.is_null() && out.reason_len == 0);
    }

    /// A flat VS that exports only pos0, for a rooted PS whose program is the test.
    const FLAT_VS: &str = "7e0002f2 f80018cf 00000000 bf810000";

    /// Two table parameters: entry 3 of each is byte 0x60. The translator must
    /// declare each table's entry in its own space (`100 + parameter`) and name
    /// it `cb<parameter>_<entry>` for parameter 1, with a two-number `USE CB`
    /// line. Entry 3 collides; the space, the name and the line do not.
    #[test]
    fn a_layout_with_two_tables_translates_each_table_in_its_own_space() {
        let parameters = [
            root_parameter(0, 0, 0, 0),
            root_parameter(0, 0, 0, 0), // a second descriptor table
        ];
        let layout = BxShaderRootLayout {
            parameters: parameters.as_ptr(),
            parameter_count: parameters.len() as u32,
            flags: 0,
        };
        // s_mov_b32 s10, s9 ; s_mov_b32 s11, 0
        // s_load_dwordx4 s[0:3], s[8:9], 0x60 ; s_load_dwordx4 s[4:7], s[10:11], 0x60
        // s_buffer_load_dword s16, s[0:3], 0x8 ; s_buffer_load_dword s17, s[4:7], 0x8
        // v0 = s16 ; v1 = s17 ; exp mrt0 ; s_endpgm
        const TWO_TABLE_PS: &str = "be8a0309 be8b0380 f4080004 fa000060 f4080105 fa000060 \
             f4200400 fa000008 f4200442 fa000008 7e000210 7e020211 f8001803 00000100 bf810000";
        let (status, mut out) = translate_rooted(FLAT_VS, TWO_TABLE_PS, &layout);
        assert_eq!(status, BX_SHADER_OK);
        let hlsl = published_text(out.ps_hlsl, out.ps_hlsl_len);
        assert!(
            hlsl.contains("cbuffer CB3 : register(b3, space100) { uint4 cb3[4096]; };"),
            "{hlsl}"
        );
        assert!(
            hlsl.contains("cbuffer CB1_3 : register(b3, space101) { uint4 cb1_3[4096]; };"),
            "{hlsl}"
        );
        assert!(hlsl.contains("s16 = cb3_word(2);"), "{hlsl}");
        assert!(hlsl.contains("s17 = cb1_3_word(2);"), "{hlsl}");
        assert_eq!(
            published_text(out.layout, out.layout_len),
            "USE CB 3\nUSE CB 1 3\n"
        );
        assert!(out.reason.is_null());
        // SAFETY: `out` was filled by the call and has not been freed.
        unsafe { bx_shader_free_pair_translation(&mut out) };
    }

    /// A layout whose only table is root parameter 1: the table's pointer is
    /// root value 2 (s10), and its entry 1 must land in space 101 as
    /// `cb1_1`, with the header's two-number `USE CB 1 1` line.
    #[test]
    fn a_layout_whose_only_table_is_parameter_1_translates_with_the_two_number_line() {
        let parameters = [
            root_parameter(1, 2, 5, 6), // constants first
            root_parameter(0, 0, 0, 0), // the table, at root parameter 1
        ];
        let layout = BxShaderRootLayout {
            parameters: parameters.as_ptr(),
            parameter_count: parameters.len() as u32,
            flags: 0,
        };
        // s_load_dwordx4 s[16:19], s[10:11], 0x20  entry 1 of the table
        // s_buffer_load_dwordx4 s[16:19], s[16:19], 0 ; v0 = s16 ; exp mrt0 ; s_endpgm
        const TABLE_AT_ONE_PS: &str =
            "f4080405 fa000020 f4280408 fa000000 7e000210 f8001801 00000000 bf810000";
        let (status, mut out) = translate_rooted(FLAT_VS, TABLE_AT_ONE_PS, &layout);
        assert_eq!(status, BX_SHADER_OK);
        let hlsl = published_text(out.ps_hlsl, out.ps_hlsl_len);
        assert!(
            hlsl.contains("cbuffer CB1_1 : register(b1, space101) { uint4 cb1_1[4096]; };"),
            "{hlsl}"
        );
        assert!(hlsl.contains("s16 = cb1_1_word(0);"), "{hlsl}");
        assert_eq!(published_text(out.layout, out.layout_len), "USE CB 1 1\n");
        assert!(out.reason.is_null());
        // SAFETY: `out` was filled by the call and has not been freed.
        unsafe { bx_shader_free_pair_translation(&mut out) };
    }

    #[test]
    fn a_root_uav_parameter_is_type_4() {
        // One root UAV at u4 space 3, stride 4 (from `gfx10-translate/tests/root.rs`):
        //   s0 = s8 ; s1 = s9 | (4 << 16) ; s2 = -1 ; s3 = 0x11014fac
        //   buffer_load_dword v0, v0, s[0:3], 0 idxen ; exp pos0 ; s_endpgm
        const ROOT_UAV_VS: &str = "be800308 8801ff09 00040000 be8203c1 be8303ff 11014fac e0302000 80000000 \
             f80018cf 00000000 bf810000";
        let parameters = [root_parameter(4, 0, 4, 3)];
        let layout = BxShaderRootLayout {
            parameters: parameters.as_ptr(),
            parameter_count: parameters.len() as u32,
            flags: 0,
        };
        let (status, mut out) = translate_rooted(ROOT_UAV_VS, FLAT_PS, &layout);
        assert_eq!(status, BX_SHADER_OK);
        let hlsl = published_text(out.vs_hlsl, out.vs_hlsl_len);
        assert!(
            hlsl.contains("RWByteAddressBuffer rootbuf0 : register(u4, space3);"),
            "{hlsl}"
        );
        assert_eq!(published_text(out.layout, out.layout_len), "USE ROOT 0\n");
        // SAFETY: `out` was filled by the call and has not been freed.
        unsafe { bx_shader_free_pair_translation(&mut out) };
    }

    #[test]
    fn an_empty_layout_is_valid_not_invalid() {
        // `parameters` NULL is invalid only with a non-zero count; an empty
        // signature is a layout the translator can refuse input against.
        let layout = BxShaderRootLayout {
            parameters: ptr::null(),
            parameter_count: 0,
            flags: 0,
        };
        let (vs, ps) = alu_pair();
        let mut out = BxShaderPairTranslation::EMPTY;
        // SAFETY: `layout` is readable with a NULL array and a zero count.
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
        assert_eq!(
            status, BX_SHADER_OK,
            "the alu pair reads no root data, so an empty signature translates it"
        );
        assert!(out.vs_hlsl_len > 0 && out.ps_hlsl_len > 0);
        // SAFETY: `out` was filled by the call and has not been freed.
        unsafe { bx_shader_free_pair_translation(&mut out) };
    }

    #[test]
    fn a_layout_with_a_null_parameter_array_is_invalid() {
        let (vs, ps) = alu_pair();
        let layout = BxShaderRootLayout {
            parameters: ptr::null(),
            parameter_count: 1,
            flags: 0,
        };
        let mut out = BxShaderPairTranslation::EMPTY;
        // A sentinel the entry point must clear before it validates anything.
        out.vs_hlsl_len = 7;
        // SAFETY: `layout` is readable; its NULL array with a non-zero count is
        // exactly the invalid layout the contract names.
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
        assert_eq!(status, BX_SHADER_ERR_INVALID_BLOB);
        assert!(
            out.vs_hlsl.is_null()
                && out.ps_hlsl.is_null()
                && out.layout.is_null()
                && out.reason.is_null()
        );
        assert_eq!(out.vs_hlsl_len, 0);
        // Both inputs were readable, so the documented cache keys are still set.
        assert_eq!(out.vs_key, fnv1a64(&vs));
        assert_eq!(out.ps_key, fnv1a64(&ps));
    }

    #[test]
    fn a_layout_with_an_unknown_parameter_type_is_invalid() {
        let (vs, ps) = alu_pair();
        let parameters = [root_parameter(5, 0, 0, 0)];
        let layout = BxShaderRootLayout {
            parameters: parameters.as_ptr(),
            parameter_count: parameters.len() as u32,
            flags: 0,
        };
        let mut out = BxShaderPairTranslation::EMPTY;
        // SAFETY: `layout` and its one-element array are readable.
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
        assert_eq!(status, BX_SHADER_ERR_INVALID_BLOB);
        assert!(
            out.vs_hlsl.is_null()
                && out.ps_hlsl.is_null()
                && out.layout.is_null()
                && out.reason.is_null()
        );
        // SAFETY: `out` is empty; freeing it is a no-op.
        unsafe { bx_shader_free_pair_translation(&mut out) };
    }

    #[test]
    fn a_null_out_is_invalid_for_a_rooted_translation() {
        let (vs, ps) = alu_pair();
        let parameters = [root_parameter(0, 0, 0, 0)];
        let layout = BxShaderRootLayout {
            parameters: parameters.as_ptr(),
            parameter_count: parameters.len() as u32,
            flags: 0,
        };
        // SAFETY: `out` is null, which the contract rejects.
        let status = unsafe {
            bx_shader_translate_pair_rooted(
                vs.as_ptr(),
                vs.len(),
                ps.as_ptr(),
                ps.len(),
                &layout,
                ptr::null_mut(),
            )
        };
        assert_eq!(status, BX_SHADER_ERR_INVALID_BLOB);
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
