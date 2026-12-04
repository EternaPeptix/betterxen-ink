//! GFX10.3 vertex, pixel and compute shaders to HLSL, one rule per instruction.
//!
//! A port of the prototype `scripts/console-shader/translate.py`, which stays as the reference:
//! for the same input this module emits the same HLSL, with one deliberate divergence — descriptor
//! tables of root parameters other than 0 are numbered by parameter here (space `100 + parameter`,
//! `USE CB <parameter> <entry>` lines), which the prototype does not do yet. The three golden
//! pairs only read `s8`, so their output is still identical. Model (inferences from the console
//! compiler's listings for BetterXen's own HLSL and from the target build; AGENTS.md section 6):
//!
//! * VS user data: s[0:1] = vertex-buffer descriptor table (16-byte V#s), s2 = base vertex.
//!   Both stages: s(8 + k) = 32-bit pointer to root parameter k's descriptor table (32-byte
//!   entries), for k = 0..7.
//! * A buffer V# loaded from the root table is a constant buffer; an 8-dword T# is a texture.
//! * A VS that starts with `s_swappc_b64 s[4:5], s[4:5]` calls the vertex-fetch subroutine the
//!   console runtime builds from the input layout: input element k arrives in v[4+4k : 7+4k].
//! * PS v0:v1 are barycentrics; `v_interp_p2 ... attrN.c` is attribute N, component c.
//! * VS `exp paramN` pairs with PS `attrN`; `exp pos0` is the position.
//!
//! HLSL resources use register space `100 + table`; the shim widens each title root signature
//! with overlapping ranges in that space, so entry k of root parameter i is register k of space
//! `100 + i`. Root parameter 0 keeps the prototype's names (`cb<entry>`, `tex<entry>`) and
//! one-number layout lines; another parameter's are `cb<i>_<entry>` / `tex<i>_<entry>` and
//! `USE CB <i> <entry>` / `USE TEX <i> <entry>`. Only straight-line code with the instructions
//! below is accepted; anything else is refused with the reason.
//!
//! # Root signatures
//!
//! A console shader receives its root arguments as packed 32-bit values in root-parameter order
//! (`abi/include/bx_shader_bridge.h`, `bx_shader_root_layout_t`): one for a descriptor table (its
//! 32-bit pointer), two for a root CBV, SRV or UAV (a 64-bit address, low half first), one per
//! constant. Value `d` is in user-data register `s(8 + d)` — the **register form** — or, when the
//! signature has `D3D12XBOX_ROOT_SIGNATURE_FLAG_FORCE_MEMORY_BASED_ABI`, at byte `4 * d` of root
//! data in memory, which the shader addresses through `s0` and the low byte of `s1` — the
//! **memory form**. Given a [`RootLayout`], [`Translator::with_root`] maps each packed value to
//! the parameter it belongs to:
//!
//! * a **table** is the parameter its pointer belongs to, and its entries resolve to register k of
//!   space `100 + <parameter>`; a table parameter is numbered by its root-parameter index, so a
//!   table at parameter 1 is space 101 even though its pointer is in the same `s(8 + d)` scheme
//!   (the unrooted model, without a layout, takes `s(8 + k)` for table k);
//! * a **root CBV, SRV or UAV** becomes a buffer at the title's own register and space — a
//!   `cbuffer` at `b<register>, space<space>`, a `ByteAddressBuffer` at `t<register>,
//!   space<space>` or an `RWByteAddressBuffer` at `u<register>, space<space>` — read by indexed
//!   (`idxen`: element `index` of the stride the shader put in descriptor word 1) and byte-offset
//!   (`offen`) loads;
//! * a **constants** parameter becomes a `cbuffer` at the title's register and space with one
//!   `uint` member per value; in the register form each member is read from its entry register,
//!   in the memory form where the shader loads it.
//!
//! Each root parameter of the last two kinds that a shader reads adds one `USE ROOT <parameter>`
//! line to [`Translation::layout`]. With a layout, v0 on entry to a vertex shader that does not
//! use the console fetch call is the vertex index (`SV_VertexID`), and `v_add_nc_u32` is a real
//! addition; without one nothing changes.
//!
//! The mapping itself is **inferred from the ABI header, not measured here**: the value sizes,
//! their order, the `s(8 + d)` registers and the memory form's address are the header's rules.
//! Only `s0` is checked when a root-data load is recognised; the low byte of `s1` is documented
//! but not verified. The stride of a root buffer comes from the shader's own descriptor word 1
//! (`s_or_b32 <high half>, <stride << 16>` or `s_bitset1_b32`), and an indexed load through a
//! descriptor whose stride the shader did not build is refused rather than guessed. The resource
//! kind comes from the layout; the compute lane, which has no layout, still infers it from the
//! first instruction that reaches the descriptor. A bare read of a root register the layout does
//! not describe is refused here, where upstream leaves it at its zero initialiser.
//!
//! # Compute
//!
//! [`Stage::Compute`] translates one UAV path end to end: `buffer_store_dword`/`x2`/`x4`,
//! `buffer_load_dword`, `image_store` and `image_load` become one `RWByteAddressBuffer` or
//! `RWTexture2D<float4>` per root-table descriptor **slot 0** — the only slot this slice seeds —
//! emitted by [`build_cs`] under `[numthreads(x, y, z)]` with the thread id in
//! `SV_DispatchThreadID`. The thread-group size is **not** in the instruction stream, so it is an
//! explicit [`GroupSize`] input. `bx_tid` is declared in the entry point's signature but **not
//! mapped into any register**: the console thread id arrives through `v_mbcnt_*`/`s_getreg`, which
//! this module does not model, so a kernel that derives its address from the thread id refuses by
//! name rather than writing every thread to the same address.
//!
//! Four inferences hold that up, and each is an assumption to measure rather than a contract:
//!
//! * The **resource kind** of a descriptor comes from the first instruction that reaches it
//!   (see `uav_for`). The container's root signature, the only place the real kind is
//!   written, is not modelled yet; a slot reached by both `buffer_*` and `image_*` is refused.
//! * A `buffer_*` **address** is taken to be a byte address with `V#` base 0 and stride 1, because
//!   the host root signature replaces the `V#` and nothing in the instruction stream pins either.
//!   A register `soffset` or a register offset is refused: the model cannot add it.
//! * An **image** must be the 2-D, full-`dmask` `float4` form, which is what an
//!   `RWTexture2D<float4>` texel is; any other dim, `dmask`, array, msaa or 16-bit form is refused.
//! * **Cache and ordering controls are dropped**: `glc`, `slc` and `dlc` have no per-instruction
//!   counterpart on a host UAV read or write, and `s_waitcnt` is ignored (it is in the module's
//!   `IGNORED` list) because every
//!   modelled access is a synchronous UAV load or store. A shader that depends on the console's
//!   cache scope or on waiting for asynchronous memory would need those modelled; `s_barrier` is
//!   refused rather than dropped.
//!
//! A **recognised whole-wave section** — a console wave64 reduction or prefix — is not translated
//! instruction by instruction: [`crate::translate_compute_blobs`] replaces it with a call to a
//! `groupshared`-based helper that re-derives the 64-lane result on a 32-lane host (task-33
//! slice 3), and the entry point then carries `SV_GroupIndex`. A section the simulation does not
//! recognise is left to the ordinary rules, which refuse its DPP instructions by name.
//!
//! A `tfe` load or store is refused: it writes a second VGPR with the bounds/cache status and the
//! model has no status register, so translating it would leave that VGPR at its zero initialiser.
//! Anything else that touches memory (`ds_*`, `s_barrier`, `global_*`, `flat_*`, `tbuffer_*`,
//! atomics) is **refused by name** — see [`memory_refusal`] — because the address spaces, strides
//! and ordering have no modelled host counterpart yet. The vertex and pixel shapes (`v_interp_*`,
//! `exp`, `tbuffer_*`) are refused in a compute shader for the same reason: the entry point
//! declares no attribute and exports nothing.
//!
//! Adding an instruction: an entry in one of the family tables ([`VOP2_UINT`], [`VOP2_FLOAT`],
//! [`VOP1_FLOAT`], [`SOP2_UINT`]) when it fits one, otherwise an arm in [`Translator::step`].
//! Each needs a test in tests/translate.rs.

use crate::decode::{Format, Inst, Operand};
use crate::opcodes::BUF_FORMATS;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported(pub String);

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unsupported {}

fn refuse<T>(why: impl Into<String>) -> Result<T, Unsupported> {
    Err(Unsupported(why.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Pixel,
    Compute,
}

/// The `[numthreads(x, y, z)]` size of a compute shader's thread group.
///
/// **The crate cannot derive this.** The decoded RDNA 2 instruction stream carries no
/// `numthreads` metadata, and the container field that would supply it is **unmeasured** — the
/// design note's stance (`docs/research/wave64-lowering-design.md`) is to derive it from an
/// authorized target build rather than to guess. Callers must therefore pass the size explicitly
/// (from a measured container field, a fixture, or a synthetic test).
/// A zero dimension, or a product above 1024 threads, is refused with a stated reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupSize {
    pub x: u32,
    pub y: u32,
    pub z: u32,
}

impl GroupSize {
    /// The D3D12/HLSL limit on threads in one group.
    pub const MAX_THREADS: u32 = 1024;

    pub fn validate(self) -> Result<u32, Unsupported> {
        if self.x == 0 || self.y == 0 || self.z == 0 {
            return refuse(format!(
                "compute group size ({}, {}, {}) has a zero dimension; every numthreads dimension must be at least 1",
                self.x, self.y, self.z
            ));
        }
        // `u128`: the product of three `u32`s is at most 2^96, so it cannot wrap here (a `u64`
        // accumulator overflows for e.g. (2^21, 2^21, 2^22), which is a valid public input).
        let total = u128::from(self.x) * u128::from(self.y) * u128::from(self.z);
        if total > u128::from(Self::MAX_THREADS) {
            return refuse(format!(
                "compute group size ({}, {}, {}) is {total} threads, above the {}-thread numthreads limit",
                self.x,
                self.y,
                self.z,
                Self::MAX_THREADS
            ));
        }
        Ok(total as u32)
    }
}

/// A recognised whole-wave section, rewritten to a call to the HLSL helper that
/// [`crate::wave_emit`] emits for it.
///
/// A caller fills [`Translator::wave_calls`] and [`Translator::wave_snippets`] before
/// [`Translator::run`]: the translator then emits `text` at the section's opening
/// instruction, skips the section's own instructions (whose console-wide semantics the
/// helper re-derives for a 32-lane host), and marks the two registers used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaveCall {
    /// The call, as [`crate::wave_emit::call_text`] renders it.
    pub text: String,
    /// The VGPR holding the section's per-lane input.
    pub input_vgpr: u16,
    /// The VGPR the section leaves the whole-wave result in.
    pub result_vgpr: u16,
    /// Index of the instruction that restores the saved mask: the last one to skip.
    pub close: usize,
}

/// The kind of writable resource a root-table descriptor resolves to. A slot
/// used both ways is refused: the two have incompatible addressing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UavKind {
    /// `RWByteAddressBuffer`, for `buffer_store_*`/`buffer_load_*`.
    ByteAddress,
    /// `RWTexture2D<float4>`, for `image_store`/`image_load`.
    Texture2D,
}

/// Where a scalar register's value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prov {
    Sgpr(u16),
    Imm(u32),
    Unknown,
    /// Loaded through a descriptor whose own origin is not modelled (sampler tables).
    Smp(String),
    VertexBuffer(u32),
    /// A constant-buffer descriptor: entry `.1` of root parameter `.0`'s table.
    ConstantBuffer(u32, u32),
    /// A texture descriptor: entry `.1` of root parameter `.0`'s table.
    Texture(u32, u32),
    CbWord(u32, u32, u32),
    /// A writable resource: the root-table slot of a `USE UAV <n>` layout line.
    Uav(u32),
    /// Root value `.0` — one 32-bit value of the packed root arguments — read from root data in
    /// memory (the `memory_based` form of [`RootLayout`]).
    Root(u32),
    /// Word 1 of the buffer descriptor a shader builds for a root CBV, SRV or UAV: parameter `.0`
    /// with a buffer stride of `.1` bytes ORed in.
    RootHigh(usize, u32),
}

/// What a root parameter is (`D3D12_ROOT_PARAMETER_TYPE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    /// A descriptor table: one packed root value, its 32-bit pointer.
    Table,
    /// Root constants: `values` packed root values.
    Constants,
    /// A root constant-buffer view: two packed root values, a 64-bit address.
    Cbv,
    /// A root shader-resource view: two packed root values, a 64-bit address.
    Srv,
    /// A root unordered-access view: two packed root values, a 64-bit address.
    Uav,
}

/// One root parameter of the pipeline's root signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootParameter {
    pub kind: RootKind,
    /// Constants: how many 32-bit values. Unused for the other kinds.
    pub values: u32,
    /// Constants and root descriptors: the title's register and space. Tables carry 0.
    pub register: u32,
    pub space: u32,
}

/// The layout of a pipeline's root signature (`abi/include/bx_shader_bridge.h`,
/// `bx_shader_root_layout_t`).
///
/// A console shader receives its root arguments as packed 32-bit values in parameter order: one
/// for a table pointer, two for a root CBV, SRV or UAV (a 64-bit address, low half first), one per
/// constant. Value `d` is in user-data register `s(8 + d)` — the **register form** — or, with
/// `memory_based` (`D3D12XBOX_ROOT_SIGNATURE_FLAG_FORCE_MEMORY_BASED_ABI`), at byte `4 * d` of
/// root data in memory, which the shader addresses through `s0` and the low byte of `s1` — the
/// **memory form**.
///
/// **That mapping is the ABI header's, not this crate's measurement.** What the translator checks
/// is only that a value a shader reaches through a descriptor belongs to the parameter the layout
/// says; the sizes and the register numbering are taken as given.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RootLayout {
    pub parameters: Vec<RootParameter>,
    /// `D3D12XBOX_ROOT_SIGNATURE_FLAG_FORCE_MEMORY_BASED_ABI`.
    pub memory_based: bool,
}

impl RootLayout {
    /// How many packed root values a parameter occupies.
    fn size(p: &RootParameter) -> u32 {
        match p.kind {
            RootKind::Table => 1,
            RootKind::Constants => p.values,
            RootKind::Cbv | RootKind::Srv | RootKind::Uav => 2,
        }
    }

    /// The parameter root value `d` belongs to, and which of its values it is.
    fn locate(&self, d: u32) -> Option<(usize, u32)> {
        let mut first = 0;
        for (i, p) in self.parameters.iter().enumerate() {
            let size = Self::size(p);
            if d < first + size {
                return Some((i, d - first));
            }
            first += size;
        }
        None
    }
}

/// The table a descriptor is loaded from.
///
/// A root table is identified by the root parameter it belongs to: its entries are declared in
/// register space `100 + parameter` at the entry's own register. Without a layout the model is
/// upstream's, where `s(8 + k)` is root parameter `k`'s table; with one, [`RootLayout`] decides
/// which parameter the pointer's value belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableRef {
    VertexBuffers,
    Root(u32),
}

/// The first user-data register a vertex or pixel shader receives its packed root values in.
const ROOT_FIRST_SGPR: u16 = 8;

/// A vertex input element the host input layout provides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputElement {
    pub semantic: usize,
    pub format: &'static str,
    pub slot: u32,
    pub offset: u32,
    pub components: usize,
    pub float: bool,
}

/// DXGI format numbers of the input-element formats.
pub fn dxgi(format: &str) -> u32 {
    match format {
        "R32_UINT" => 42,
        "R32G32_UINT" => 17,
        "R32G32B32_UINT" => 7,
        "R32G32B32A32_UINT" => 3,
        "R8G8B8A8_UNORM" => 28,
        "R16G16_FLOAT" => 34,
        "R16G16B16A16_FLOAT" => 10,
        "R32G32_FLOAT" => 16,
        _ => 0,
    }
}

/// tbuffer formats with a host input format: (buffer format, DXGI name, components, float).
const TBUF_FORMATS: &[(&str, &str, usize, bool)] = &[
    ("BUF_FMT_8_8_8_8_UNORM", "R8G8B8A8_UNORM", 4, true),
    ("BUF_FMT_16_16_FLOAT", "R16G16_FLOAT", 2, true),
    ("BUF_FMT_16_16_16_16_FLOAT", "R16G16B16A16_FLOAT", 4, true),
    ("BUF_FMT_32_32_FLOAT", "R32G32_FLOAT", 2, true),
];

/// Two-source integer operations: `{a}`, `{b}` are uint expressions. The names cover the VOP2
/// (`_e32`), VOP3 (`_e64`) and VOP3-only (no suffix) forms.
pub const VOP2_UINT: &[(&str, &str)] = &[
    ("v_lshlrev_b32", "({b} << ({a} & 31u))"),
    ("v_lshrrev_b32", "({b} >> ({a} & 31u))"),
    ("v_ashrrev_i32", "(uint)((int){b} >> ({a} & 31u))"),
    ("v_and_b32", "({a} & {b})"),
    ("v_or_b32", "({a} | {b})"),
    ("v_xor_b32", "({a} ^ {b})"),
    ("v_sub_nc_u32", "({a} - {b})"),
    ("v_subrev_nc_u32", "({b} - {a})"),
    ("v_mul_u32_u24", "(({a} & 0xffffffu) * ({b} & 0xffffffu))"),
    ("v_min_u32", "min({a}, {b})"),
    ("v_max_u32", "max({a}, {b})"),
    ("v_mul_lo_u32", "({a} * {b})"),
    (
        "v_mul_hi_u32",
        "(uint)(((uint64_t){a} * (uint64_t){b}) >> 32)",
    ),
];

/// Two-source float operations: `{a}`, `{b}` are float expressions. `(name, e32 form, e64 form)`:
/// the prototype printed some VOP3 forms with extra parentheses, kept for identical output.
pub const VOP2_FLOAT: &[(&str, &str, &str)] = &[
    ("v_mul_f32", "{a} * {b}", "{a} * {b}"),
    ("v_add_f32", "{a} + {b}", "{a} + {b}"),
    ("v_sub_f32", "{a} - {b}", "({a} - {b})"),
    ("v_subrev_f32", "({b} - {a})", "({b} - {a})"),
    ("v_max_f32", "max({a}, {b})", "max({a}, {b})"),
    ("v_min_f32", "min({a}, {b})", "min({a}, {b})"),
];

/// One-source float operations: `{a}` is a float expression. v_sin/v_cos take turns (x 2pi).
pub const VOP1_FLOAT: &[(&str, &str)] = &[
    ("v_rcp_f32", "(1.0f / {a})"),
    ("v_rsq_f32", "rsqrt({a})"),
    ("v_sqrt_f32", "sqrt({a})"),
    ("v_floor_f32", "floor({a})"),
    ("v_fract_f32", "frac({a})"),
    ("v_exp_f32", "exp2({a})"),
    ("v_log_f32", "log2({a})"),
    ("v_trunc_f32", "trunc({a})"),
    ("v_rndne_f32", "round({a})"),
    ("v_ceil_f32", "ceil({a})"),
    ("v_cvt_f32_u32", "(float)asuint({a})"),
    ("v_cvt_f32_i32", "(float)asint({a})"),
    ("v_sin_f32", "sin({a} * 6.2831853f)"),
    ("v_rcp_iflag_f32", "(1.0f / {a})"),
    ("v_cos_f32", "cos({a} * 6.2831853f)"),
];

/// Two-source scalar operations on uint expressions; the destination's provenance is unknown.
pub const SOP2_UINT: &[(&str, &str)] = &[
    ("s_or_b32", "({a} | {b})"),
    ("s_and_b32", "({a} & {b})"),
    ("s_xor_b32", "({a} ^ {b})"),
    ("s_mul_i32", "({a} * {b})"),
    (
        "s_mul_hi_u32",
        "(uint)(((uint64_t){a} * (uint64_t){b}) >> 32)",
    ),
    ("s_add_u32", "({a} + {b})"),
    ("s_sub_u32", "({a} - {b})"),
    ("s_lshr_b32", "({a} >> ({b} & 31u))"),
    ("s_min_u32", "min({a}, {b})"),
    ("s_max_u32", "max({a}, {b})"),
    // Signed forms: the same bits for add and subtract; signed compare for min and max.
    ("s_add_i32", "({a} + {b})"),
    ("s_sub_i32", "({a} - {b})"),
    ("s_min_i32", "(uint)min((int){a}, (int){b})"),
    ("s_max_i32", "(uint)max((int){a}, (int){b})"),
];

/// One-source conversions from a uint expression `{a}` to a float result.
pub const VOP1_FROM_UINT: &[(&str, &str)] = &[
    ("v_cvt_f32_ubyte0", "(float)({a} & 0xffu)"),
    ("v_cvt_f32_ubyte1", "(float)(({a} >> 8) & 0xffu)"),
    ("v_cvt_f32_ubyte2", "(float)(({a} >> 16) & 0xffu)"),
    ("v_cvt_f32_ubyte3", "(float)({a} >> 24)"),
];

/// One-source conversions from a float expression `{a}` to a uint result. v_cvt_u32_f32 rounds
/// toward zero and clamps as the ISA defines: NaN and negative values give 0, values of 2^32 and
/// above give 0xffffffff.
pub const VOP1_TO_UINT: &[(&str, &str)] = &[(
    "v_cvt_u32_f32",
    "(isnan({a}) ? 0u : ({a} >= 4294967296.0f ? 0xffffffffu : (uint)max({a}, 0.0f)))",
)];

/// Three-source integer operations (VOP3 only): `{a}`, `{b}`, `{c}` are uint expressions.
/// v_bfe_u32 extracts {c}[4:0] bits from bit {b}[4:0]; a width of 0 gives 0.
pub const VOP3_UINT3: &[(&str, &str)] = &[
    ("v_lshl_add_u32", "(({a} << ({b} & 31u)) + {c})"),
    ("v_add_lshl_u32", "(({a} + {b}) << ({c} & 31u))"),
    ("v_lshl_or_b32", "(({a} << ({b} & 31u)) | {c})"),
    ("v_and_or_b32", "(({a} & {b}) | {c})"),
    ("v_or3_b32", "({a} | {b} | {c})"),
    ("v_xor3_b32", "({a} ^ {b} ^ {c})"),
    ("v_add3_u32", "({a} + {b} + {c})"),
    ("v_bfi_b32", "(({a} & {b}) | (~{a} & {c}))"),
    // D = S0[23:0] * S1[23:0] + S2, unsigned and signed (RDNA 2 ISA VOP3 323, 322).
    (
        "v_mad_u32_u24",
        "((({a} & 0xffffffu) * ({b} & 0xffffffu)) + {c})",
    ),
    (
        "v_mad_i32_i24",
        "(uint)((((int)({a} << 8u)) >> 8) * (((int)({b} << 8u)) >> 8) + (int){c})",
    ),
    // Byte permute of {S0, S1} by the four selector bytes of S2 (RDNA 2 ISA VOP3 836).
    //
    // OPEN QUESTION, carried from upstream 18d006e9 verbatim: which of S0/S1 owns
    // selector bytes 0-3. This lowering and the independent implementation in
    // Victory (their `v_perm_b32`, "src1 the low dword") both put S1 there; an ISA
    // reading of the same VOP3 opcode puts S0 there (LLVM's `llvm.amdgcn.perm`
    // documents bytes 0-3 as its *first* argument, which is S0). Nothing in this
    // tree can settle it: no captured shader exercises v_perm_b32 yet, and no
    // reference decoder is on this host. Until one does, keep upstream's order
    // rather than invent a third opinion, and do not add a test that would pin it.
    ("v_perm_b32", "bx_perm({a}, {b}, {c})"),
    (
        "v_bfe_u32",
        "((({c} & 31u) == 0u) ? 0u : (({b} & 31u) + ({c} & 31u) >= 32u ? ({a} >> ({b} & 31u)) : (({a} >> ({b} & 31u)) & ((1u << ({c} & 31u)) - 1u))))",
    ),
];

/// SOPC comparisons that set the scalar condition code `scc`. The template
/// is a boolean expression over two `uint`/`int` expressions; `scc` becomes
/// `1u` when it holds and `0u` otherwise. `s_cbranch_scc0`/`scc1` then test
/// it.
///
/// These other SOPC forms also write `scc` on hardware but are **not**
/// modelled here. They used to translate silently, leaving `scc` at whatever
/// the previous setter left, so a following `s_cbranch_scc*` tested a **stale
/// value** — a wrong translation rather than a refusal. They now refuse by
/// name; see [`SCC_SETTERS_UNMODELLED`].
pub const SOPC_COMPARE: &[(&str, &str)] = &[
    ("s_cmp_eq_i32", "(int){a} == (int){b}"),
    ("s_cmp_lg_i32", "(int){a} != (int){b}"),
    ("s_cmp_gt_i32", "(int){a} > (int){b}"),
    ("s_cmp_ge_i32", "(int){a} >= (int){b}"),
    ("s_cmp_lt_i32", "(int){a} < (int){b}"),
    ("s_cmp_le_i32", "(int){a} <= (int){b}"),
    ("s_cmp_eq_u32", "{a} == {b}"),
    ("s_cmp_lg_u32", "{a} != {b}"),
    ("s_cmp_gt_u32", "{a} > {b}"),
    ("s_cmp_ge_u32", "{a} >= {b}"),
    ("s_cmp_lt_u32", "{a} < {b}"),
    ("s_cmp_le_u32", "{a} <= {b}"),
];

/// SOPC forms that write `scc` on hardware but are not modelled here. A
/// translated `s_cbranch_scc*` after one of these would test a **stale**
/// `scc`, so each refuses by name rather than translating silently.
pub const SCC_SETTERS_UNMODELLED: &[&str] = &[
    "s_bitcmp0_b32",
    "s_bitcmp1_b32",
    "s_bitcmp0_b64",
    "s_bitcmp1_b64",
    "s_cmp_eq_u64",
    "s_cmp_lg_u64",
];

/// Instructions with no HLSL counterpart (scheduling, waits, helper-lane bookkeeping).
const IGNORED: &[&str] = &[
    "s_waitcnt",
    "s_clause",
    "s_inst_prefetch",
    "s_setprio",
    "s_nop",
    "s_wqm_b64",
    "s_wqm_b32",
    "s_endpgm",
    "v_nop",
];

/// Branch opcodes this module recognises. Everything else in SOPP is not a
/// branch and is left to the linear pass.
fn is_branch(name: &str) -> bool {
    matches!(
        name,
        "s_branch"
            | "s_cbranch_scc0"
            | "s_cbranch_scc1"
            | "s_cbranch_vccz"
            | "s_cbranch_vccnz"
            | "s_cbranch_execz"
            | "s_cbranch_execnz"
            | "s_cbranch_cdbgsys"
            | "s_cbranch_cdbguser"
            | "s_cbranch_cdbgsys_or_user"
            | "s_cbranch_cdbgsys_and_user"
    )
}

/// What a conditional branch tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    /// `s_cbranch_scc0` / `scc1`: the scalar condition code. `true` is `scc1`.
    Scc(bool),
    /// `s_cbranch_vccz` / `vccnz`. `true` is `vccnz`.
    Vcc(bool),
    /// `s_cbranch_execz` / `execnz`. `true` is `execnz`.
    Exec(bool),
}

/// How a basic block ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Terminator {
    /// `s_branch`.
    Goto(usize),
    /// A conditional branch: `taken` when `condition` holds, else
    /// `fall_through`.
    Branch {
        condition: Condition,
        taken: usize,
        fall_through: usize,
    },
    /// `s_endpgm` or the end of the stream.
    End,
}

#[derive(Debug, Clone, Copy)]
struct Block {
    /// Half-open instruction range.
    start: usize,
    end: usize,
    terminator: Terminator,
}

#[derive(Debug, Clone)]
struct Flow {
    blocks: Vec<Block>,
    /// Instruction index a block starts at -> its case number.
    number_of: BTreeMap<usize, usize>,
}

/// Split a branchy instruction stream into basic blocks.
///
/// Returns `None` for a branch-free stream, which keeps the straight-line
/// path and its output byte-identical.
fn control_flow(insts: &[Inst]) -> Result<Option<Flow>, Unsupported> {
    if !insts.iter().any(|inst| is_branch(inst.name)) {
        return Ok(None);
    }
    // Distinct dword offsets, so a branch target can be mapped to an
    // instruction index.
    let dword_of: Vec<usize> = insts
        .iter()
        .scan(0usize, |at, inst| {
            let here = *at;
            *at += inst.words.len();
            Some(here)
        })
        .collect();
    let mut index_of: BTreeMap<usize, usize> = BTreeMap::new();
    for (index, dword) in dword_of.iter().enumerate() {
        index_of.insert(*dword, index);
    }

    let mut starts: BTreeSet<usize> = BTreeSet::new();
    starts.insert(0);
    let mut terminators: BTreeMap<usize, (Terminator, usize)> = BTreeMap::new();
    for (index, inst) in insts.iter().enumerate() {
        if !is_branch(inst.name) {
            continue;
        }
        starts.insert(index + 1);
        // SOPP simm16 is a **signed dword offset from the instruction after
        // the branch** — measured with `llvm-mc`: a branch at dword 2
        // targeting dword 0 encodes `simm16 = -3` (`BF82FFFD`).
        let Some(&simm16) = inst.ops.first().and_then(|op| match op {
            Operand::Int(v) => Some(v),
            _ => None,
        }) else {
            return refuse(format!("branch without an immediate target: '{inst}'"));
        };
        let here = dword_of[index];
        let next = here + inst.words.len();
        let target_dword = next as i64 + i64::from(simm16);
        let Some(&target_index) = usize::try_from(target_dword)
            .ok()
            .and_then(|dword| index_of.get(&dword))
        else {
            return refuse(format!(
                "branch target {target_dword} dwords from the start of the shader is not an instruction start: '{inst}'"
            ));
        };
        let terminator = match inst.name {
            "s_branch" => Terminator::Goto(target_index),
            "s_cbranch_scc0" => Terminator::Branch {
                condition: Condition::Scc(false),
                taken: target_index,
                fall_through: index + 1,
            },
            "s_cbranch_scc1" => Terminator::Branch {
                condition: Condition::Scc(true),
                taken: target_index,
                fall_through: index + 1,
            },
            "s_cbranch_vccz" => Terminator::Branch {
                condition: Condition::Vcc(false),
                taken: target_index,
                fall_through: index + 1,
            },
            "s_cbranch_vccnz" => Terminator::Branch {
                condition: Condition::Vcc(true),
                taken: target_index,
                fall_through: index + 1,
            },
            "s_cbranch_execz" => Terminator::Branch {
                condition: Condition::Exec(false),
                taken: target_index,
                fall_through: index + 1,
            },
            "s_cbranch_execnz" => Terminator::Branch {
                condition: Condition::Exec(true),
                taken: target_index,
                fall_through: index + 1,
            },
            // Debugger-visible conditional branches depend on the debug trap
            // flags, which no host shader has. Named refusals.
            other => {
                return refuse(format!(
                    "branch condition '{other}' (debug-system condition, not modelled)"
                ));
            }
        };
        starts.insert(target_index);
        terminators.insert(index, (terminator, target_index));
    }

    let starts: Vec<usize> = starts
        .into_iter()
        .filter(|start| *start < insts.len())
        .collect();
    let mut blocks = Vec::with_capacity(starts.len());
    let mut number_of = BTreeMap::new();
    for (number, &start) in starts.iter().enumerate() {
        let end = starts.get(number + 1).copied().unwrap_or(insts.len());
        number_of.insert(start, number);
        let terminator = match insts.get(end - 1) {
            Some(last) if is_branch(last.name) => terminators
                .get(&(end - 1))
                .map(|(t, _)| *t)
                .expect("branch terminator"),
            Some(last) if last.name.starts_with("s_endpgm") => Terminator::End,
            _ => match starts.get(number + 1) {
                Some(&next) => Terminator::Goto(next),
                None => Terminator::End,
            },
        };
        blocks.push(Block {
            start,
            end,
            terminator,
        });
    }
    Ok(Some(Flow { blocks, number_of }))
}

/// The execution mask register of a 64-lane (`exec`) or 32-lane (`exec_lo`) wave.
fn is_exec(op: &Operand) -> bool {
    matches!(op, Operand::Special("exec" | "exec_lo"))
}

fn base_name(name: &str) -> (&str, &str) {
    if let Some(b) = name.strip_suffix("_e32") {
        (b, "_e32")
    } else if let Some(b) = name.strip_suffix("_e64") {
        (b, "_e64")
    } else {
        (name, "")
    }
}

/// The user-data SGPRs that hold root-parameter descriptor-table pointers: s8 is root parameter
/// 0's table, s9 root parameter 1's, and so on (inference from the console compiler's listings and
/// the target build: tables are read through `s_mov_b32 sN, s(8+k); s_mov_b32 sN+1, 0`). With a
/// layout, the layout decides which parameters are tables; this range is the **unrooted** model.
const FIRST_TABLE_SGPR: u16 = 8;
const TABLE_COUNT: u16 = 8;

/// The HLSL name suffix of entry `entry` of root parameter `table`'s table: `{entry}` for table 0
/// (the names the prototype used), `{table}_{entry}` for the others. Registers are entry `entry`
/// in space `100 + table`.
fn res_suffix(table: u32, entry: u32) -> String {
    if table == 0 {
        format!("{entry}")
    } else {
        format!("{table}_{entry}")
    }
}

fn fill(template: &str, a: &str, b: &str) -> String {
    template.replace("{a}", a).replace("{b}", b)
}

fn fill3(template: &str, a: &str, b: &str, c: &str) -> String {
    template
        .replace("{a}", a)
        .replace("{b}", b)
        .replace("{c}", c)
}

pub struct Translator {
    pub stage: Stage,
    lines: Vec<String>,
    pub sprov: HashMap<u16, Prov>,
    /// (root parameter, table entry) of every constant buffer and texture read.
    pub cbs: BTreeSet<(u32, u32)>,
    pub textures: BTreeSet<(u32, u32)>,
    pub inputs: Vec<InputElement>,
    pub attrs: BTreeSet<u32>,
    exports: BTreeMap<String, Vec<String>>,
    used_v: BTreeSet<u16>,
    used_s: BTreeSet<u16>,
    written_v: BTreeSet<u16>,
    pub fetch_call: bool,
    pub fetch_attrs: BTreeSet<u16>,
    nexp: usize,
    ntmp: usize,
    /// `image_load` temporaries, so each holds a distinct name.
    nimg: usize,
    tmps: Vec<(usize, usize)>,
    /// Indentation of `emit`, in 4-space units. 1 for straight-line code; the
    /// control-flow state machine raises it inside a `case` body.
    indent: usize,
    /// Declarations that must precede the body (export variables the state
    /// machine assigns inside a `case` and reads after the loop). Empty for
    /// straight-line shaders, so their output is unchanged.
    pre_lines: Vec<String>,
    /// Whether `scc` was read by a translated compare or branch.
    used_scc: bool,
    /// Whether the byte-permute helper (`bx_perm`) is needed.
    uses_perm: bool,
    /// Whole-wave sections rewritten to helper calls, keyed by their opening instruction.
    pub wave_calls: BTreeMap<usize, WaveCall>,
    /// HLSL helpers for [`Translator::wave_calls`], emitted before the entry point.
    pub wave_snippets: Vec<String>,
    /// Compute-stage UAVs: root-table slot -> the kind of resource the memory
    /// instructions through it require. `ByteAddress` for `buffer_*`,
    /// `Texture2D` for `image_*`. A slot used both ways is refused.
    pub uavs: BTreeMap<u32, UavKind>,
    /// The pipeline's root signature layout, when the caller gave one.
    root: Option<RootLayout>,
    /// Root CBV, SRV and UAV parameters the shader reads as buffers.
    root_buffers: BTreeSet<usize>,
    /// Constants parameters whose values the shader loads from root data in memory.
    root_constants: BTreeSet<usize>,
    /// A vertex shader reads v0 before writing it, so on entry it is the vertex index.
    reads_vertex_id: bool,
}

impl Translator {
    pub fn new(stage: Stage) -> Self {
        Translator {
            stage,
            lines: Vec::new(),
            sprov: HashMap::new(),
            cbs: BTreeSet::new(),
            textures: BTreeSet::new(),
            inputs: Vec::new(),
            attrs: BTreeSet::new(),
            exports: BTreeMap::new(),
            used_v: BTreeSet::new(),
            used_s: BTreeSet::new(),
            written_v: BTreeSet::new(),
            fetch_call: false,
            fetch_attrs: BTreeSet::new(),
            nexp: 0,
            ntmp: 0,
            nimg: 0,
            tmps: Vec::new(),
            indent: 1,
            pre_lines: Vec::new(),
            used_scc: false,
            uses_perm: false,
            wave_calls: BTreeMap::new(),
            wave_snippets: Vec::new(),
            uavs: BTreeMap::new(),
            root: None,
            root_buffers: BTreeSet::new(),
            root_constants: BTreeSet::new(),
            reads_vertex_id: false,
        }
    }

    /// A translator that knows the pipeline's root signature layout.
    ///
    /// Without one, as [`Translator::new`], every root parameter is taken for a descriptor table
    /// and `s(8 + k)` is table `k`. With one, see [`RootLayout`].
    pub fn with_root(stage: Stage, root: RootLayout) -> Self {
        let mut t = Self::new(stage);
        t.root = Some(root);
        t
    }

    fn emit(&mut self, s: impl AsRef<str>) {
        self.lines
            .push(format!("{}{}", "    ".repeat(self.indent), s.as_ref()));
    }

    /// Emit a line at an explicit indentation (state-machine scaffolding).
    fn emit_at(&mut self, indent: usize, s: impl AsRef<str>) {
        self.lines
            .push(format!("{}{}", "    ".repeat(indent), s.as_ref()));
    }

    /// HLSL uint expression for a 32-bit source operand; `float` wraps it in asfloat.
    fn src(&mut self, op: &Operand, neg: bool, float: bool) -> Result<String, Unsupported> {
        let e = match *op {
            Operand::Sgpr { n, count: 1 } => {
                self.used_s.insert(n);
                self.root_register(n)?;
                format!("s{n}")
            }
            Operand::Vgpr { n, count: 1 } => {
                self.used_v.insert(n);
                if self.fetch_call && n >= 4 && !self.written_v.contains(&n) {
                    self.fetch_attrs.insert((n - 4) / 4);
                }
                // On entry to a vertex shader that fetches its own data, v0 is the vertex index
                // (the ABI header's root-argument note; the console fetch call would otherwise use
                // v0 to adjust the index). Only with a root layout: without one such a shader is
                // refused earlier and every other shader's output must not change.
                if n == 0
                    && self.stage == Stage::Vertex
                    && self.root.is_some()
                    && !self.fetch_call
                    && !self.written_v.contains(&0)
                {
                    self.reads_vertex_id = true;
                }
                format!("v{n}")
            }
            Operand::Float(text, _) => format!("asuint({text}f)"),
            Operand::Literal(v) => format!("0x{v:x}u"),
            Operand::Int(v) => format!("{}u", v as u32),
            _ => return refuse(format!("operand {op}")),
        };
        let e = if neg {
            format!("(asuint(-asfloat({e})))")
        } else {
            e
        };
        Ok(if float { format!("asfloat({e})") } else { e })
    }

    /// Source `i` (counting from the instruction's first source) with its VOP3 neg bit.
    fn source(&mut self, inst: &Inst, i: usize, float: bool) -> Result<String, Unsupported> {
        let at = if matches!(inst.format, Format::Vop3 | Format::Vop3p) {
            inst.first_src + i
        } else {
            1 + i
        };
        let neg = inst.format == Format::Vop3 && inst.mods.neg & (1 << i) != 0;
        let op = inst
            .ops
            .get(at)
            .ok_or_else(|| Unsupported(format!("missing source in '{inst}'")))?
            .clone();
        self.src(&op, neg, float)
    }

    fn dst(&mut self, op: &Operand) -> Result<String, Unsupported> {
        match *op {
            Operand::Sgpr { n, count: 1 } => {
                self.used_s.insert(n);
                Ok(format!("s{n}"))
            }
            Operand::Vgpr { n, count: 1 } => {
                self.used_v.insert(n);
                self.written_v.insert(n);
                Ok(format!("v{n}"))
            }
            _ => refuse(format!("destination {op}")),
        }
    }

    /// A register's provenance, with the unrecorded case being "untouched since entry".
    fn prov_of(&self, n: u16) -> Prov {
        self.sprov.get(&n).cloned().unwrap_or(Prov::Sgpr(n))
    }

    /// The root value a provenance stands for: one read from root data in memory, or, in the
    /// register form, user-data register `s(8 + d)` as it is on entry.
    fn root_value(&self, p: &Prov) -> Option<u32> {
        let layout = self.root.as_ref()?;
        match *p {
            Prov::Root(d) => Some(d),
            Prov::Sgpr(r) if !layout.memory_based && r >= ROOT_FIRST_SGPR => {
                Some(u32::from(r - ROOT_FIRST_SGPR))
            }
            _ => None,
        }
    }

    /// Refuses a bare read of a user-data register the register-form layout does not describe.
    ///
    /// With a layout, s8 and up hold packed root values as they are on entry; a shader that reads
    /// one the layout does not account for is reading root data the layout cannot name, and the
    /// ABI contract makes that unsupported. Upstream leaves the register at its zero initialiser
    /// here; this fork refuses instead. A register the shader wrote first is an ordinary temporary
    /// and is not checked.
    fn root_register(&self, n: u16) -> Result<(), Unsupported> {
        let Some(layout) = self.root.as_ref().filter(|l| !l.memory_based) else {
            return Ok(());
        };
        if n < ROOT_FIRST_SGPR {
            return Ok(());
        }
        let untouched = match self.sprov.get(&n) {
            None => true,
            Some(Prov::Sgpr(m)) => *m == n,
            Some(_) => false,
        };
        if !untouched {
            return Ok(());
        }
        let d = u32::from(n - ROOT_FIRST_SGPR);
        if layout.locate(d).is_none() {
            return refuse(format!(
                "register s{n} holds root value {d}, beyond the root signature the caller gave"
            ));
        }
        Ok(())
    }

    /// Whether `s[n]` holds a root value: its provenance says so, or it is an untouched
    /// `s(8+d)` that a register-form layout describes.
    fn holds_root_value(&self, n: u16) -> bool {
        let Some(layout) = self.root.as_ref().filter(|l| !l.memory_based) else {
            return false;
        };
        if n < ROOT_FIRST_SGPR {
            return false;
        }
        let described = layout.locate(u32::from(n - ROOT_FIRST_SGPR)).is_some();
        match self.sprov.get(&n) {
            Some(Prov::Root(_)) | Some(Prov::RootHigh(..)) => true,
            Some(Prov::Sgpr(m)) => *m == n && described,
            None => described,
            Some(_) => false,
        }
    }

    /// Refuse a register the layout does not describe that is about to *carry* a root value.
    ///
    /// [`Translator::root_register`] catches a bare read of an untouched `s(8+d)`; this catches the
    /// other route to the same mistake, a root value copied into a register the caller's layout
    /// never described (`s_mov_b64 s[12:13], s[8:9]`), which would otherwise be readable as root
    /// data the caller did not give.
    fn root_carrier(&self, n: u16) -> Result<(), Unsupported> {
        let Some(layout) = self.root.as_ref().filter(|l| !l.memory_based) else {
            return Ok(());
        };
        if n < ROOT_FIRST_SGPR {
            return Ok(());
        }
        let d = u32::from(n - ROOT_FIRST_SGPR);
        if layout.locate(d).is_none() {
            return refuse(format!(
                "register s{n} would hold root value {d}, beyond the root signature the caller gave"
            ));
        }
        Ok(())
    }

    /// The root CBV, SRV or UAV whose buffer descriptor a shader built in `s[n : n+3]`: the
    /// parameter, its kind, and the stride the shader put in word 1 (0 when it is not known).
    fn root_buffer(&self, n: u16) -> Option<(usize, RootKind, u32)> {
        let layout = self.root.as_ref()?;
        let d = self.root_value(&self.prov_of(n))?;
        let (param, 0) = layout.locate(d)? else {
            return None;
        };
        let kind = layout.parameters[param].kind;
        if !matches!(kind, RootKind::Cbv | RootKind::Srv | RootKind::Uav) {
            return None;
        }
        let stride = match self.prov_of(n + 1) {
            Prov::RootHigh(p, stride) if p == param => stride,
            _ => 0,
        };
        Some((param, kind, stride))
    }

    /// `s_or_b32 dst, <high half of a root address>, <stride << 16>` and `s_bitset1_b32` on the
    /// high half: word 1 of a root buffer's descriptor. Returns whether `inst` was one.
    ///
    /// The shape is an **inference**: the translator recognises the two instructions the title
    /// compiler uses to build descriptor word 1 and takes the stride from it. A word 1 the shader
    /// builds differently leaves the stride unknown, and an indexed load through such a descriptor
    /// is refused rather than given a guessed stride.
    fn root_high(&mut self, inst: &Inst) -> Result<bool, Unsupported> {
        let Some(layout) = self.root.clone() else {
            return Ok(false);
        };
        let is_high = |t: &Translator, n: u16| -> Option<(usize, u32)> {
            match t.prov_of(n) {
                Prov::RootHigh(p, stride) => Some((p, stride)),
                other => {
                    let (param, word) = layout.locate(t.root_value(&other)?)?;
                    let buffer = matches!(
                        layout.parameters[param].kind,
                        RootKind::Cbv | RootKind::Srv | RootKind::Uav
                    );
                    (buffer && word == 1).then_some((param, 0))
                }
            }
        };
        let (dst, src, bits) = match (inst.name, inst.ops.as_slice()) {
            (
                "s_or_b32",
                [
                    Operand::Sgpr { n: dst, count: 1 },
                    Operand::Sgpr { n: src, count: 1 },
                    Operand::Literal(v),
                ],
            ) => (*dst, *src, *v),
            ("s_bitset1_b32", [Operand::Sgpr { n: dst, count: 1 }, Operand::Int(bit)])
                if (16..30).contains(bit) =>
            {
                (*dst, *dst, 1u32 << *bit)
            }
            _ => return Ok(false),
        };
        let Some((param, stride)) = is_high(self, src) else {
            return Ok(false);
        };
        // STRIDE is bits 29:16 of word 1; the address's own high bits are below it.
        if bits & 0xc000_ffff != 0 {
            return refuse(format!("'{inst}' on the high half of a root address"));
        }
        self.sprov
            .insert(dst, Prov::RootHigh(param, stride | (bits >> 16)));
        Ok(true)
    }

    /// `s_load_dword*` from root data in memory (`memory_based`): the destination registers hold
    /// root values off / 4 and up. A constant gets its value; the rest are followed by provenance.
    /// Returns whether `inst` was such a load.
    fn root_data_load(&mut self, inst: &Inst, ndw: u16) -> Result<bool, Unsupported> {
        let Some(layout) = self.root.clone() else {
            return Ok(false);
        };
        let base = inst.ops[1].sgpr().map(|(n, _)| n);
        if !layout.memory_based || base.map(|n| self.prov_of(n)) != Some(Prov::Sgpr(0)) {
            return Ok(false);
        }
        let (d, _) = inst.ops[0]
            .sgpr()
            .ok_or_else(|| Unsupported(format!("destination in '{inst}'")))?;
        let off = match inst.ops[2] {
            Operand::Imm(off) => off as u32,
            Operand::Special("null") => 0,
            _ => return refuse(format!("register offset into root data in '{inst}'")),
        };
        if off % 4 != 0 {
            return refuse(format!("unaligned root data offset in '{inst}'"));
        }
        for i in 0..ndw {
            let value = off / 4 + u32::from(i);
            let Some((param, word)) = layout.locate(value) else {
                return refuse(format!(
                    "root value {value}, beyond the root signature, in '{inst}'"
                ));
            };
            let reg = d + i;
            self.sprov.insert(reg, Prov::Root(value));
            if layout.parameters[param].kind == RootKind::Constants {
                self.root_constants.insert(param);
                self.used_s.insert(reg);
                self.emit(format!("s{reg} = rootc{param}_{word};"));
            }
        }
        Ok(true)
    }

    /// A read of word `i` of a root buffer at byte expression `at`, as HLSL.
    fn root_buffer_word(&mut self, param: usize, kind: RootKind, at: &str, i: u32) -> String {
        self.root_buffers.insert(param);
        if kind == RootKind::Cbv {
            format!("rootcb{param}_word((({at}) >> 2) + {i}u)")
        } else {
            format!("rootbuf{param}.Load(({at}) + {}u)", 4 * i)
        }
    }

    /// Constants parameters whose values the shader reads from their registers on entry
    /// (register form): (register, parameter, value index), in register order.
    fn register_constants(&self) -> Vec<(u16, usize, u32)> {
        let Some(layout) = self.root.as_ref().filter(|l| !l.memory_based) else {
            return Vec::new();
        };
        self.used_s
            .iter()
            .filter(|&&n| n >= ROOT_FIRST_SGPR)
            .filter_map(|&n| {
                let (param, word) = layout.locate(u32::from(n - ROOT_FIRST_SGPR))?;
                (layout.parameters[param].kind == RootKind::Constants).then_some((n, param, word))
            })
            .collect()
    }

    /// Root parameters the shader reads other than through a table.
    pub fn root_uses(&self) -> BTreeSet<usize> {
        let mut uses: BTreeSet<usize> = self
            .root_buffers
            .union(&self.root_constants)
            .copied()
            .collect();
        uses.extend(self.register_constants().iter().map(|&(_, param, _)| param));
        uses
    }

    pub fn run(&mut self, insts: &[Inst]) -> Result<(), Unsupported> {
        if control_flow(insts)?.is_some() {
            return self.run_state_machine(insts);
        }
        self.run_linear(insts)
    }

    /// Emit the helper call for a whole-wave section that opens here, and return the index of the
    /// instruction that closes it — the caller advances past the section's own instructions.
    fn emit_wave_call(&mut self, at: usize) -> Option<usize> {
        let call = self.wave_calls.get(&at)?.clone();
        self.used_v.insert(call.input_vgpr);
        self.used_v.insert(call.result_vgpr);
        self.emit(&call.text);
        Some(call.close)
    }

    fn run_linear(&mut self, insts: &[Inst]) -> Result<(), Unsupported> {
        let mut i = 0;
        while i < insts.len() {
            if let Some(close) = self.emit_wave_call(i) {
                i = close + 1;
                continue;
            }
            let inst = &insts[i];
            i += 1;
            if IGNORED.contains(&inst.name) {
                continue;
            }
            if inst.ext.is_some() {
                let shown = inst.to_string();
                let name = shown.split(' ').next().unwrap_or(inst.name);
                return refuse(format!(
                    "instruction '{name}' (SDWA/DPP forms are not translated yet)"
                ));
            }
            if inst.format == Format::Vop3 {
                let m = &inst.mods;
                if m.clamp || m.omod != 0 || m.op_sel != 0 || m.abs != 0 {
                    return refuse(format!("modifier in '{inst}'"));
                }
            }
            self.step(inst)?;
        }
        Ok(())
    }

    /// Emit the shader as a numbered basic-block state machine.
    ///
    /// The branchy program is split into basic blocks (a block starts at
    /// instruction 0, at every branch target, and after every branch), and
    /// each block becomes a `case N` of a `switch (pc)` inside
    /// `while (true)`. This form needs no CFG reconstruction, so irreducible
    /// flow (a loop with two entries, the shape a compiler emits for
    /// short-circuit `&&` inside a loop body) translates exactly like a
    /// reducible one. The alternative — structured `if`/`while` — needs a
    /// dominator tree and a loop forest, and gets irreducible flow wrong or
    /// needs node splitting; the state machine buys generality for a
    /// `switch` dispatch on every block transition.
    fn run_state_machine(&mut self, insts: &[Inst]) -> Result<(), Unsupported> {
        let flow = control_flow(insts)?.expect("caller checked for branches");
        // Exports read *after* the loop must be declared before it: the
        // `case` bodies assign them and a `case` scope does not outlive the
        // `switch`.
        let exported_after_loop: Vec<String> = self.export_targets(insts);
        for name in &exported_after_loop {
            self.pre_lines
                .push(format!("float4 {name} = float4(0, 0, 0, 0);"));
        }
        self.emit_at(1, "uint pc = 0u;");
        // `break` inside a `case` leaves the `switch`, not the `while`, so the
        // end-of-program case clears `pc` and the loop tests it after dispatch.
        self.emit_at(1, "while (true) {");
        self.emit_at(2, "switch (pc) {");
        for (number, block) in flow.blocks.iter().enumerate() {
            self.emit_at(2, format!("case {number}u: {{"));
            self.indent = 3;
            let mut i = block.start;
            while i < block.end {
                if let Some(close) = self.emit_wave_call(i) {
                    i = close + 1;
                    continue;
                }
                self.translate_body_inst(&insts[i])?;
                i += 1;
            }
            // A block ends in its terminator or falls through to the next.
            match block.terminator {
                Terminator::Goto(target) => {
                    self.emit_at(3, format!("pc = {}u;", flow.number_of[&target]));
                    self.emit_at(3, "continue;");
                }
                Terminator::Branch {
                    condition,
                    taken,
                    fall_through,
                } => {
                    let test = self.condition_expression(condition)?;
                    self.emit_at(3, format!("if ({test}) {{"));
                    self.emit_at(4, format!("pc = {}u;", flow.number_of[&taken]));
                    self.emit_at(4, "continue;");
                    self.emit_at(3, "}");
                    self.emit_at(3, format!("pc = {}u;", flow.number_of[&fall_through]));
                    self.emit_at(3, "continue;");
                }
                Terminator::End => {
                    // `break` exits the `switch`; `pc` is cleared so the
                    // post-dispatch test leaves the `while`.
                    self.emit_at(3, "pc = 0xFFFFFFFFu;");
                    self.emit_at(3, "break;");
                }
            }
            self.indent = 1;
            self.emit_at(2, "}");
        }
        self.emit_at(2, "}");
        self.emit_at(2, "if (pc == 0xFFFFFFFFu) { break; }");
        self.emit_at(1, "}");
        Ok(())
    }

    /// Names of the variables `export` will define, in order, without running
    /// the body. Used to declare them ahead of the state machine.
    fn export_targets(&self, insts: &[Inst]) -> Vec<String> {
        let mut next = 0usize;
        let mut names = Vec::new();
        for inst in insts {
            if inst.name != "exp" {
                continue;
            }
            let target = inst.ops[0].to_string();
            names.push(format!("exp{next}_{target}"));
            next += 1;
        }
        names
    }

    /// Translate one instruction inside a state-machine block, allowing the
    /// branch itself to be handled by the block terminator.
    fn translate_body_inst(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        if IGNORED.contains(&inst.name) || is_branch(inst.name) {
            return Ok(());
        }
        if inst.ext.is_some() {
            let shown = inst.to_string();
            let name = shown.split(' ').next().unwrap_or(inst.name);
            return refuse(format!(
                "instruction '{name}' (SDWA/DPP forms are not translated yet)"
            ));
        }
        if inst.format == Format::Vop3 {
            let m = &inst.mods;
            if m.clamp || m.omod != 0 || m.op_sel != 0 || m.abs != 0 {
                return refuse(format!("modifier in '{inst}'"));
            }
        }
        self.step(inst)
    }

    /// The HLSL expression for a branch condition, or a refusal naming the
    /// condition source that is not modelled.
    fn condition_expression(&mut self, condition: Condition) -> Result<String, Unsupported> {
        match condition {
            Condition::Scc(is_set) => {
                self.used_scc = true;
                Ok(if is_set {
                    "scc != 0u".to_string()
                } else {
                    "scc == 0u".to_string()
                })
            }
            // `vcc` and `exec` are per-lane masks, so branching on them is
            // divergent control flow. HLSL has no per-lane `if`: a translated
            // `if (vcc)` would take both paths for every lane. Refuse.
            Condition::Vcc(nonzero) => refuse(if nonzero {
                "branch condition 's_cbranch_vccnz' (per-lane mask; divergent control flow)"
                    .to_string()
            } else {
                "branch condition 's_cbranch_vccz' (per-lane mask; divergent control flow)"
                    .to_string()
            }),
            Condition::Exec(nonzero) => refuse(if nonzero {
                "branch condition 's_cbranch_execnz' (per-lane mask; divergent control flow)"
                    .to_string()
            } else {
                "branch condition 's_cbranch_execz' (per-lane mask; divergent control flow)"
                    .to_string()
            }),
        }
    }

    /// The table a descriptor load reads its entry from.
    ///
    /// With a root layout, a table is the parameter the pointer's root value belongs to, and the
    /// table index carried downstream is that parameter's index; a root value that belongs to
    /// another kind of parameter is refused rather than read as a table. Without one, every root
    /// parameter is taken for a table and `s(8 + k)` is table `k`.
    fn table_of(&self, base: &Operand) -> Result<TableRef, Unsupported> {
        let Some((n, _)) = base.sgpr() else {
            return refuse(format!("descriptor load from {base}"));
        };
        let p = self.prov_of(n);
        let memory_based = self.root.as_ref().is_some_and(|l| l.memory_based);
        if p == Prov::Sgpr(0) && self.stage == Stage::Vertex && !memory_based {
            return Ok(TableRef::VertexBuffers);
        }
        if let Some(layout) = &self.root {
            if let Some(d) = self.root_value(&p) {
                return match layout.locate(d) {
                    Some((param, 0)) if layout.parameters[param].kind == RootKind::Table => {
                        Ok(TableRef::Root(param as u32))
                    }
                    Some((param, _)) => refuse(format!(
                        "descriptor load from '{base}': root value {d} belongs to root parameter {param}, which is not a table"
                    )),
                    None => refuse(format!(
                        "descriptor load from '{base}': root value {d} is beyond the root signature"
                    )),
                };
            }
        } else if let Prov::Sgpr(r) = p
            && (FIRST_TABLE_SGPR..FIRST_TABLE_SGPR + TABLE_COUNT).contains(&r)
        {
            return Ok(TableRef::Root(u32::from(r - FIRST_TABLE_SGPR)));
        }
        refuse(format!("descriptor load from '{base}' (provenance {p:?})"))
    }

    fn smem_load(&mut self, inst: &Inst, ndw: u16) -> Result<(), Unsupported> {
        if self.root_data_load(inst, ndw)? {
            return Ok(());
        }
        // Only 4- and 8-dword table loads are modelled (a V# and a T#); a shorter one is a root
        // data read (`root_data_load`) or not modelled at all.
        if ndw != 4 && ndw != 8 {
            return refuse(format!("'{inst}'"));
        }
        let (d, _) = inst.ops[0]
            .sgpr()
            .ok_or_else(|| Unsupported(format!("destination in '{inst}'")))?;
        let table = match self.table_of(&inst.ops[1]) {
            Ok(t) => t,
            Err(e) => {
                if ndw != 4 {
                    return Err(e);
                }
                for i in 0..ndw {
                    self.sprov.insert(d + i, Prov::Smp(inst.ops[1].to_string()));
                }
                return Ok(());
            }
        };
        let off = match inst.ops[2] {
            Operand::Imm(off) => off as u32,
            Operand::Special("null") => 0, // no offset
            // A computed descriptor index. A 4-dword descriptor keeps the unknown-origin
            // treatment (it is an error only if it is later read as a constant buffer); an
            // 8-dword one is an indexed texture array, not modelled.
            _ if ndw == 4 => {
                for i in 0..ndw {
                    self.sprov.insert(d + i, Prov::Smp(inst.ops[1].to_string()));
                }
                return Ok(());
            }
            _ => return refuse(format!("register offset in '{inst}'")),
        };
        let prov = match table {
            TableRef::VertexBuffers => Prov::VertexBuffer(off / 16),
            TableRef::Root(table) if ndw == 4 => Prov::ConstantBuffer(table, off / 32),
            TableRef::Root(table) if ndw == 8 => Prov::Texture(table, off / 32),
            TableRef::Root(_) => return refuse(format!("'{inst}'")),
        };
        for i in 0..ndw {
            self.sprov.insert(d + i, prov.clone());
        }
        Ok(())
    }

    fn s_buffer_load(&mut self, inst: &Inst, ndw: u32) -> Result<(), Unsupported> {
        let (d, _) = inst.ops[0]
            .sgpr()
            .ok_or_else(|| Unsupported(format!("destination in '{inst}'")))?;
        let (desc, _) = inst.ops[1]
            .sgpr()
            .ok_or_else(|| Unsupported(format!("descriptor in '{inst}'")))?;
        if let Some((param, kind, _)) = self.root_buffer(desc) {
            // A root CBV, SRV or UAV read through the address the shader built: the bytes at the
            // offset, whatever the element type — a CBV by `word`, a buffer by byte address.
            let at = match inst.ops[2] {
                Operand::Imm(off) => format!("{}u", off as u32),
                Operand::Special("null") => "0u".to_string(),
                Operand::Sgpr { n, count: 1 } => {
                    self.used_s.insert(n);
                    format!("s{n} + {}u", inst.mods.offset)
                }
                _ => return refuse(format!("register offset in '{inst}'")),
            };
            for i in 0..ndw {
                let reg = d + i as u16;
                let word = self.root_buffer_word(param, kind, &at, i);
                self.sprov.insert(reg, Prov::Unknown);
                self.used_s.insert(reg);
                self.emit(format!("s{reg} = {word};"));
            }
            return Ok(());
        }
        let (table, cb) = match self.sprov.get(&desc) {
            Some(Prov::ConstantBuffer(table, cb)) => (*table, *cb),
            p => return refuse(format!("s_buffer_load from {p:?}")),
        };
        self.cbs.insert((table, cb));
        let name = res_suffix(table, cb);
        // The byte offset is an immediate, or a register (an index computed by the shader). The
        // immediate offset of the SMEM encoding is added to the register (decode keeps it in
        // mods.offset).
        let base: Result<u32, String> = match inst.ops[2] {
            Operand::Imm(off) => Ok(off as u32),
            Operand::Special("null") => Ok(0), // no offset
            Operand::Sgpr { n, count: 1 } => {
                self.used_s.insert(n);
                Err(if inst.mods.offset != 0 {
                    format!("((s{n} + {}u) >> 2)", inst.mods.offset)
                } else {
                    format!("(s{n} >> 2)")
                })
            }
            _ => return refuse(format!("register offset in '{inst}'")),
        };
        for i in 0..ndw {
            let reg = d + i as u16;
            match &base {
                Ok(off) => {
                    let word = off / 4 + i;
                    self.sprov.insert(reg, Prov::CbWord(table, cb, word));
                    self.emit(format!("s{reg} = cb{name}_word({word});"));
                }
                Err(index) => {
                    self.sprov.insert(reg, Prov::Unknown);
                    self.emit(format!("s{reg} = cb{name}_word({index} + {i}u);"));
                }
            }
            self.used_s.insert(reg);
        }
        Ok(())
    }

    fn fetch(&mut self, inst: &Inst, format: &'static str, float: bool) -> Result<(), Unsupported> {
        let rsrc = inst.ops[2].sgpr().map(|(n, _)| n).unwrap_or(u16::MAX);
        if let Some((param, kind, stride)) = self.root_buffer(rsrc) {
            // A load from a root buffer. `idxen`: element `index` of `stride` bytes; `offen`: a
            // byte offset in a register. The scalar offset operand and the instruction's
            // immediate offset are added to either.
            let scalar = match inst.ops.get(3) {
                None
                | Some(Operand::Int(0))
                | Some(Operand::Imm(0))
                | Some(Operand::Special("null")) => String::new(),
                Some(Operand::Imm(v)) if *v >= 0 => format!(" + {}u", *v as u32),
                Some(op) => format!(" + {}", self.src(&op.clone(), false, false)?),
            };
            let at = match (inst.mods.idxen, inst.mods.offen, &inst.ops[1]) {
                (true, false, Operand::Vgpr { count: 1, .. }) => {
                    if stride == 0 {
                        return refuse(format!(
                            "'{inst}': the stride of root parameter {param}'s buffer is not known"
                        ));
                    }
                    let idx = self.src(&inst.ops[1].clone(), false, false)?;
                    format!("{idx} * {stride}u{scalar} + {}u", inst.mods.offset)
                }
                (false, true, Operand::Vgpr { count: 1, .. }) => {
                    let off = self.src(&inst.ops[1].clone(), false, false)?;
                    format!("{off}{scalar} + {}u", inst.mods.offset)
                }
                _ => return refuse(format!("'{inst}'")),
            };
            let (d, count) = inst.ops[0]
                .vgpr()
                .ok_or_else(|| Unsupported(format!("'{inst}'")))?;
            let t = self.ntmp;
            for i in 0..u32::from(count) {
                let word = self.root_buffer_word(param, kind, &at, i);
                self.emit(format!("t{t}_{i} = {word};"));
            }
            for i in 0..usize::from(count) {
                let dst = self.dst(&Operand::Vgpr {
                    n: d + i as u16,
                    count: 1,
                })?;
                self.emit(format!("{dst} = t{t}_{i};"));
            }
            self.tmps.push((t, usize::from(count)));
            self.ntmp += 1;
            return Ok(());
        }
        if !inst.mods.idxen || inst.mods.offen {
            return refuse(format!("'{inst}'"));
        }
        let (d, count) = inst.ops[0]
            .vgpr()
            .ok_or_else(|| Unsupported(format!("'{inst}'")))?;
        if let Some(Prov::ConstantBuffer(table, cb)) = self.sprov.get(&rsrc).cloned()
            && inst.mods.offset == 0
        {
            // An indexed load from a buffer bound through a root table: element i is 16 bytes.
            self.cbs.insert((table, cb));
            let cb = res_suffix(table, cb);
            let idx = self.src(&inst.ops[1].clone(), false, false)?;
            let t = self.ntmp;
            for i in 0..usize::from(count) {
                self.emit(format!(
                    "t{t}_{i} = cb{cb}[{idx}].{};",
                    ["x", "y", "z", "w"][i]
                ));
            }
            for i in 0..usize::from(count) {
                let dst = self.dst(&Operand::Vgpr {
                    n: d + i as u16,
                    count: 1,
                })?;
                self.emit(format!("{dst} = t{t}_{i};"));
            }
            self.tmps.push((t, usize::from(count)));
            self.ntmp += 1;
            return Ok(());
        }
        let slot = match self.sprov.get(&rsrc) {
            Some(Prov::VertexBuffer(slot)) => *slot,
            p => return refuse(format!("vertex fetch through {p:?}")),
        };
        let semantic = self.inputs.len();
        let components = usize::from(count);
        self.inputs.push(InputElement {
            semantic,
            format,
            slot,
            offset: inst.mods.offset,
            components,
            float,
        });
        for i in 0..components {
            let src = format!("in{semantic}.{}", ["x", "y", "z", "w"][i]);
            let reg = d + i as u16;
            self.emit(format!(
                "v{reg} = {};",
                if float { format!("asuint({src})") } else { src }
            ));
            self.used_v.insert(reg);
        }
        Ok(())
    }

    fn sop2(&mut self, inst: &Inst, template: &str) -> Result<(), Unsupported> {
        if matches!(inst.ops[0], Operand::Special(s) if s.starts_with("exec")) {
            return refuse(format!("'{inst}'"));
        }
        let a = self.source(inst, 0, false)?;
        let b = self.source(inst, 1, false)?;
        if let Some((n, _)) = inst.ops[0].sgpr() {
            self.sprov.insert(n, Prov::Unknown);
        }
        let d = self.dst(&inst.ops[0])?;
        self.emit(format!("{d} = {};", fill(template, &a, &b)));
        Ok(())
    }

    fn step(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        let name = inst.name;
        let (base, suffix) = base_name(name);
        let ops = &inst.ops;

        // Vertex and pixel shapes: an interpolation reads an attribute the vertex stage exported,
        // an `exp` is a render-target export, and a `tbuffer_*` fetch is a typed read of a vertex
        // buffer. A compute shader has none of the three, so translating them would emit a
        // reference to a value the compute entry point never declares — refuse by name instead.
        if self.stage == Stage::Compute
            && (base.starts_with("v_interp_") || base == "exp" || base.starts_with("tbuffer_"))
        {
            return refuse(format!("instruction '{inst}'"));
        }

        // Word 1 of a root buffer's descriptor, built from the root address's high half (before
        // the generic `s_or_b32` rule, which would otherwise read it as an ordinary OR).
        if self.root_high(inst)? {
            return Ok(());
        }

        if let Some(&(_, t)) = VOP2_UINT.iter().find(|(n, _)| *n == base) {
            let a = self.source(inst, 0, false)?;
            let b = self.source(inst, 1, false)?;
            let d = self.dst(&ops[0])?;
            self.emit(format!("{d} = {};", fill(t, &a, &b)));
            return Ok(());
        }
        if let Some(&(_, t32, t64)) = VOP2_FLOAT.iter().find(|(n, _, _)| *n == base)
            && !suffix.is_empty()
        {
            let a = self.source(inst, 0, true)?;
            let b = self.source(inst, 1, true)?;
            let d = self.dst(&ops[0])?;
            self.emit(format!(
                "{d} = asuint({});",
                fill(if suffix == "_e64" { t64 } else { t32 }, &a, &b)
            ));
            return Ok(());
        }
        if let Some(&(_, t)) = VOP1_FLOAT.iter().find(|(n, _)| *n == base)
            && !suffix.is_empty()
        {
            let a = self.source(inst, 0, true)?;
            let d = self.dst(&ops[0])?;
            self.emit(format!("{d} = asuint({});", fill(t, &a, "")));
            return Ok(());
        }
        // `s_and_b32 exec_lo, exec_lo, sN`: the 32-lane form of the mask restore below.
        if name == "s_and_b32" && is_exec(&ops[0]) && is_exec(&ops[1]) {
            return Ok(());
        }
        if SCC_SETTERS_UNMODELLED.contains(&name) {
            return refuse(format!(
                "'{name}' sets scc but is not modelled; a following s_cbranch_scc* would test a stale value"
            ));
        }
        if let Some(&(_, t)) = SOPC_COMPARE.iter().find(|(n, _)| *n == name) {
            // SOPC has **no destination**: `s_cmp_* src0, src1` writes `scc`,
            // so the two sources are `ops[0]` and `ops[1]`, not `source(i)`.
            let a = self.src(&inst.ops[0], false, false)?;
            let b = self.src(&inst.ops[1], false, false)?;
            self.used_scc = true;
            self.emit(format!("scc = {} ? 1u : 0u;", fill(t, &a, &b)));
            return Ok(());
        }
        if let Some(&(_, t)) = SOP2_UINT.iter().find(|(n, _)| *n == name) {
            return self.sop2(inst, t);
        }
        if let Some(&(_, t)) = VOP1_FROM_UINT.iter().find(|(n, _)| *n == base)
            && !suffix.is_empty()
        {
            let a = self.source(inst, 0, false)?;
            let d = self.dst(&ops[0])?;
            self.emit(format!("{d} = asuint({});", fill(t, &a, "")));
            return Ok(());
        }
        if let Some(&(_, t)) = VOP1_TO_UINT.iter().find(|(n, _)| *n == base)
            && !suffix.is_empty()
        {
            let a = self.source(inst, 0, true)?;
            let d = self.dst(&ops[0])?;
            self.emit(format!("{d} = {};", fill(t, &a, "")));
            return Ok(());
        }
        if let Some(&(_, t)) = VOP3_UINT3.iter().find(|(n, _)| *n == name) {
            self.uses_perm |= name == "v_perm_b32";
            let a = self.source(inst, 0, false)?;
            let b = self.source(inst, 1, false)?;
            let c = self.source(inst, 2, false)?;
            let d = self.dst(&ops[0])?;
            self.emit(format!("{d} = {};", fill3(t, &a, &b, &c)));
            return Ok(());
        }

        match name {
            "s_mov_b32" => {
                if ops[0] == Operand::Special("m0") {
                    return Ok(());
                }
                // Saving the 32-lane execution mask before s_wqm_b32 (as s_mov_b64 does for exec).
                if is_exec(&ops[1]) {
                    if let Some((n, _)) = ops[0].sgpr() {
                        self.sprov.insert(n, Prov::Unknown);
                    }
                    return Ok(());
                }
                let r = ops[0]
                    .sgpr()
                    .map(|(n, _)| n)
                    .ok_or_else(|| Unsupported(format!("destination in '{inst}'")))?;
                let p = match ops[1] {
                    Operand::Sgpr { n, .. } => self.sprov.get(&n).cloned().unwrap_or(Prov::Sgpr(n)),
                    Operand::Int(v) => Prov::Imm(v as u32),
                    Operand::Literal(v) => Prov::Imm(v),
                    _ => Prov::Unknown,
                };
                self.sprov.insert(r, p);
                let s = self.source(inst, 0, false)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = {s};"));
            }
            "s_swappc_b64" => {
                // The call to the vertex-fetch subroutine: on return, input element k is in
                // v[4+4k : 7+4k]. The host input assembler does the fetch.
                let pair = Operand::Sgpr { n: 4, count: 2 };
                if self.stage != Stage::Vertex
                    || !self.lines.is_empty()
                    || ops[0] != pair
                    || ops[1] != pair
                {
                    return refuse(format!("'{inst}'"));
                }
                self.fetch_call = true;
            }
            "s_mov_b64" => {
                if matches!(ops[0], Operand::Special("exec"))
                    || matches!(ops[1], Operand::Special("exec"))
                {
                    return Ok(());
                }
                let (d, _) = ops[0]
                    .sgpr()
                    .ok_or_else(|| Unsupported(format!("'{inst}'")))?;
                match ops[1] {
                    Operand::Sgpr { n, .. } => {
                        for i in 0..2 {
                            let p = self
                                .sprov
                                .get(&(n + i))
                                .cloned()
                                .unwrap_or(Prov::Sgpr(n + i));
                            if self.holds_root_value(n + i) {
                                self.root_carrier(d + i)?;
                            }
                            self.sprov.insert(d + i, p);
                        }
                    }
                    Operand::Int(v) => {
                        let v = i64::from(v) as u64;
                        self.sprov.insert(d, Prov::Imm(v as u32));
                        self.sprov.insert(d + 1, Prov::Imm((v >> 32) as u32));
                    }
                    Operand::Literal(v) => {
                        self.sprov.insert(d, Prov::Imm(v));
                        self.sprov.insert(d + 1, Prov::Imm(0));
                    }
                    _ => return refuse(format!("'{inst}'")),
                }
            }
            "s_and_b64" => {
                // `s_and_b64 exec, exec, s[n:n+1]` restores the execution mask saved before
                // s_wqm_b64 (helper-pixel bookkeeping); it has no HLSL counterpart.
                if !matches!(ops[0], Operand::Special("exec"))
                    || !matches!(ops[1], Operand::Special("exec"))
                {
                    return refuse(format!("'{inst}'"));
                }
            }
            "s_movk_i32" => {
                // SIMM16 is sign-extended (the prototype read it unsigned).
                let Operand::Imm(v) = ops[1] else {
                    return refuse(format!("'{inst}'"));
                };
                let v = i32::from(v as u16 as i16) as u32;
                if let Some((n, _)) = ops[0].sgpr() {
                    self.sprov.insert(n, Prov::Imm(v));
                }
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = {v}u;"));
            }
            "s_lshl_b32" => {
                if let Some((n, _)) = ops[0].sgpr() {
                    self.sprov.insert(n, Prov::Unknown);
                }
                let a = self.source(inst, 0, false)?;
                let b = self.source(inst, 1, false)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = {a} << ({b} & 31u);"));
            }
            "s_bfe_u32" => {} // masks the high half of a copied table pointer; provenance is unchanged
            // A 1- or 2-dword scalar load is only modelled as a read of root data in memory
            // (`root_data_load`); from anywhere else it is refused rather than taken for a table.
            "s_load_dword" => self.smem_load(inst, 1)?,
            "s_load_dwordx2" => self.smem_load(inst, 2)?,
            "s_load_dwordx4" => self.smem_load(inst, 4)?,
            "s_load_dwordx8" => self.smem_load(inst, 8)?,
            "s_buffer_load_dword" => self.s_buffer_load(inst, 1)?,
            "s_buffer_load_dwordx2" => self.s_buffer_load(inst, 2)?,
            "s_buffer_load_dwordx4" => self.s_buffer_load(inst, 4)?,
            "s_buffer_load_dwordx8" => self.s_buffer_load(inst, 8)?,
            "s_buffer_load_dwordx16" => self.s_buffer_load(inst, 16)?,
            // A vertex shader's `buffer_load_*` is the vertex fetch the console runtime
            // builds from the input layout; a compute shader's is a UAV read, handled below.
            "buffer_load_dword" if self.stage != Stage::Compute => {
                self.fetch(inst, "R32_UINT", false)?
            }
            "buffer_load_dwordx2" if self.stage != Stage::Compute => {
                self.fetch(inst, "R32G32_UINT", false)?
            }
            "buffer_load_dwordx3" if self.stage != Stage::Compute => {
                self.fetch(inst, "R32G32B32_UINT", false)?
            }
            "buffer_load_dwordx4" if self.stage != Stage::Compute => {
                self.fetch(inst, "R32G32B32A32_UINT", false)?
            }
            "tbuffer_load_format_xyzw" => {
                let buf = BUF_FORMATS
                    .iter()
                    .find(|(v, _)| *v == u16::from(inst.mods.buf_format))
                    .map(|(_, n)| *n);
                let Some(&(_, format, _, float)) =
                    TBUF_FORMATS.iter().find(|(b, ..)| Some(*b) == buf)
                else {
                    return refuse(format!("'{inst}'"));
                };
                self.fetch(inst, format, float)?;
            }
            "v_fmac_f32_e32" | "v_fmac_f32_e64" => {
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                self.emit(format!("{d} = asuint(mad({a}, {b}, asfloat({d})));"));
            }
            "s_brev_b32" => {
                if let Some((n, _)) = ops[0].sgpr() {
                    self.sprov.insert(n, Prov::Unknown);
                }
                let a = self.source(inst, 0, false)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = reversebits({a});"));
            }
            "s_setreg_imm32_b32" => {} // mode register (rounding, denormals): the host defaults are used
            "v_cvt_i32_f32_e32" => {
                let a = self.source(inst, 0, true)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = (uint)(int){a};"));
            }
            "v_med3_f32" => {
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                let c = self.source(inst, 2, true)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!(
                    "{d} = asuint(max(min({a}, {b}), min(max({a}, {b}), {c})));"
                ));
            }
            "v_mul_legacy_f32_e32" | "v_mul_legacy_f32_e64" => {
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!(
                    "{d} = asuint(({a} == 0.0f || {b} == 0.0f) ? 0.0f : {a} * {b});"
                ));
            }
            "v_cvt_pkrtz_f16_f32_e32" | "v_cvt_pkrtz_f16_f32_e64" => {
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = f32tof16({a}) | (f32tof16({b}) << 16);"));
            }
            "v_interp_mov_f32_e32" | "v_interp_p2_f32_e32" => {
                let Operand::Attr { n, chan } = ops[2] else {
                    return refuse(format!("'{inst}'"));
                };
                self.attrs.insert(u32::from(n));
                let d = self.dst(&ops[0])?;
                self.emit(format!(
                    "{d} = asuint(attr{n}.{});",
                    ["x", "y", "z", "w"][usize::from(chan)]
                ));
            }
            "v_interp_p1_f32_e32" => {}
            // The value of the first active lane, as a scalar.
            "v_readfirstlane_b32" => {
                let a = self.source(inst, 0, false)?;
                if let Some((n, _)) = ops[0].sgpr() {
                    self.sprov.insert(n, Prov::Unknown);
                }
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = WaveReadLaneFirst({a});"));
            }
            // Multiply-add. v_mac/v_mad (GFX10.1 forms the console compiler still emits) are
            // unfused and v_fma* fused; HLSL `mad` lets the compiler choose, as for v_fma_f32.
            "v_mac_f32_e32" | "v_mac_f32_e64" => {
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                self.emit(format!("{d} = asuint(mad({a}, {b}, asfloat({d})));"));
            }
            // D = S0 * S1 + K (madak/fmaak) and D = S0 * K + S1 (madmk/fmamk): the operands are
            // already in that order (the literal K printed where it is used).
            "v_mad_f32" | "v_madak_f32" | "v_madmk_f32" | "v_fmaak_f32" | "v_fmamk_f32" => {
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                let c = self.source(inst, 2, true)?;
                self.emit(format!("{d} = asuint(mad({a}, {b}, {c}));"));
            }
            "v_fma_f32" => {
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                let c = self.source(inst, 2, true)?;
                self.emit(format!("{d} = asuint(mad({a}, {b}, {c}));"));
            }
            "v_mov_b32_e32" => {
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, false)?;
                self.emit(format!("{d} = {a};"));
            }
            "v_add_nc_u32_e32" => {
                // Without a root layout, a VS is taken to use this only to adjust the vertex index
                // before the fetch call, which is the input assembler's job (the prototype's
                // rule). A shader translated with a layout may compute root-buffer offsets with
                // it, so there the addition is real.
                if self.stage == Stage::Vertex && self.root.is_none() {
                    return Ok(());
                }
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, false)?;
                let b = self.source(inst, 1, false)?;
                self.emit(format!("{d} = {a} + {b};"));
            }
            "v_fma_mix_f32" => self.fma_mix(inst, None)?,
            "v_fma_mixlo_f16" | "v_fma_mixhi_f16" => {
                self.fma_mix(inst, Some(name == "v_fma_mixhi_f16"))?
            }
            "image_sample" | "image_sample_lz" => self.image_sample(inst)?,
            "exp" => self.export(inst)?,
            "buffer_store_dword" | "buffer_store_dwordx2" | "buffer_store_dwordx4" => {
                self.buffer_store(inst)?
            }
            "buffer_load_dword" => self.buffer_load(inst)?,
            "image_store" => self.image_store(inst)?,
            "image_load" => self.image_load(inst)?,
            _ => return self.memory_refusal(inst),
        }
        Ok(())
    }

    /// `v_fma_mix_f32`, `v_fma_mixlo_f16`, `v_fma_mixhi_f16` (RDNA 2 ISA, VOP3P opcodes 32-34):
    /// one multiply-add of sources each selected by {op_sel_hi, op_sel}: 0 or 1 is the 32-bit
    /// value, 2 its f16 low half, 3 its f16 high half. NEG negates a source and NEG_HI acts as
    /// absolute value. `dest`: `None` writes the f32 result; `Some(hi)` converts it to f16 and
    /// writes the high (`true`) or low half, keeping the other half.
    fn fma_mix(&mut self, inst: &Inst, dest: Option<bool>) -> Result<(), Unsupported> {
        let mut srcs = Vec::new();
        for i in 0..3 {
            let half = inst.mods.op_sel_hi & (1 << i) != 0;
            let op = inst
                .ops
                .get(inst.first_src + i)
                .ok_or_else(|| Unsupported(format!("missing source in '{inst}'")))?;
            // An inline constant or literal read as f16: which value it has is not specified.
            if half
                && matches!(
                    op,
                    Operand::Float(..) | Operand::Literal(_) | Operand::Int(_)
                )
                && *op != Operand::Int(0)
            {
                return refuse(format!("an f16 constant in '{inst}'"));
            }
            let e = self.src(&op.clone(), false, false)?;
            let mut f = if half {
                if inst.mods.op_sel & (1 << i) != 0 {
                    format!("f16tof32(({e} >> 16) & 0xffffu)")
                } else {
                    format!("f16tof32({e} & 0xffffu)")
                }
            } else {
                format!("asfloat({e})")
            };
            if inst.mods.neg_hi & (1 << i) != 0 {
                f = format!("abs({f})");
            }
            if inst.mods.neg & (1 << i) != 0 {
                f = format!("(-{f})");
            }
            srcs.push(f);
        }
        let d = self.dst(&inst.ops[0])?;
        // clamp saturates the f32 product-sum, before any f16 conversion.
        let mad = format!("mad({}, {}, {})", srcs[0], srcs[1], srcs[2]);
        let mad = if inst.mods.clamp {
            format!("saturate({mad})")
        } else {
            mad
        };
        match dest {
            None => self.emit(format!("{d} = asuint({mad});")),
            Some(true) => self.emit(format!("{d} = ({d} & 0xffffu) | (f32tof16({mad}) << 16);")),
            Some(false) => self.emit(format!("{d} = ({d} & 0xffff0000u) | f32tof16({mad});")),
        }
        Ok(())
    }

    fn image_sample(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        let (d, count) = inst.ops[0]
            .vgpr()
            .ok_or_else(|| Unsupported(format!("'{inst}'")))?;
        // The s,t coordinates: `ops[1]` and the next register, or the NSA list when the
        // encoding lists them separately (adopted from upstream #778).
        let c0 = inst
            .address(0)
            .ok_or_else(|| Unsupported(format!("'{inst}'")))?;
        let c1 = inst
            .address(1)
            .ok_or_else(|| Unsupported(format!("'{inst}'")))?;
        let rsrc = inst.ops[2].sgpr().map(|(n, _)| n).unwrap_or(u16::MAX);
        let tex = match self.sprov.get(&rsrc) {
            Some(Prov::Texture(table, t)) if inst.mods.dim == 1 && inst.mods.dmask != 0 => {
                (*table, *t)
            }
            _ => return refuse(format!("'{inst}'")),
        };
        let comps: Vec<&str> = (0..4)
            .filter(|i| inst.mods.dmask & (1 << i) != 0)
            .map(|i| ["x", "y", "z", "w"][i])
            .collect();
        if comps.len() != usize::from(count) {
            return refuse(format!("dmask and destination size differ: '{inst}'"));
        }
        self.textures.insert(tex);
        let tex = res_suffix(tex.0, tex.1);
        let u = self.reg_num(c0);
        let v = self.reg_num(c1);
        let coords = format!("float2(asfloat({u}), asfloat({v}))");
        let call = if inst.name == "image_sample_lz" {
            format!("SampleLevel(smp0, {coords}, 0)")
        } else {
            format!("Sample(smp0, {coords})")
        };
        self.emit(format!("{{ float4 r = tex{tex}.{call};"));
        for (i, comp) in comps.iter().enumerate() {
            let reg = d + i as u16;
            self.emit(format!("  v{reg} = asuint(r.{comp});"));
            self.used_v.insert(reg);
        }
        self.emit("}");
        Ok(())
    }

    fn export(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        let target = inst.ops[0].to_string();
        let vals: Vec<Operand> = inst.ops[1..5].to_vec();
        // `mrtz` carries depth in x, then stencil, sample mask and alpha (for alpha to coverage):
        // only depth is translated.
        if target == "mrtz"
            && (inst.mods.compr
                || vals[0] == Operand::Off
                || vals[1..].iter().any(|v| *v != Operand::Off))
        {
            return refuse(format!(
                "'{inst}': only a depth export to mrtz is translated"
            ));
        }
        if let Some(n) = target.strip_prefix("mrt")
            && n.parse::<u32>().is_ok_and(|n| n >= 8)
        {
            return refuse(format!("'{inst}': render target beyond 7"));
        }
        let ex: Vec<String> = if inst.mods.compr {
            // Each enabled half exports two 16-bit values; a disabled half exports zeros.
            let mut ex = Vec::new();
            for half in [&vals[0], &vals[2]] {
                if *half == Operand::Off {
                    ex.extend(["0.0f".to_string(), "0.0f".to_string()]);
                } else {
                    let h = self.src(half, false, false)?;
                    ex.push(format!("f16tof32({h} & 0xffffu)"));
                    ex.push(format!("f16tof32({h} >> 16)"));
                }
            }
            ex
        } else {
            let mut ex = Vec::new();
            for v in &vals {
                ex.push(if *v == Operand::Off {
                    "0.0f".to_string()
                } else {
                    self.src(v, false, true)?
                });
            }
            ex
        };
        // Registers are reused after an export: take the values now.
        let name = format!("exp{}_{target}", self.nexp);
        self.nexp += 1;
        if self.pre_lines.is_empty() {
            self.emit(format!("float4 {name} = float4({});", ex.join(", ")));
        } else {
            // State-machine mode: the variable is declared before the `while`
            // so it survives the `case` scope, so this assigns it.
            self.emit(format!("{name} = float4({});", ex.join(", ")));
        }
        self.exports.insert(
            target,
            ["x", "y", "z", "w"]
                .iter()
                .map(|c| format!("{name}.{c}"))
                .collect(),
        );
        Ok(())
    }

    /// Resolve a memory instruction's descriptor SGPR to a writable resource.
    /// `rsrc` is the SGPR holding the descriptor; the provenance map must name a
    /// `USE UAV <slot>` layout entry, or the access is refused. The resource kind
    /// comes from the first instruction that reaches the descriptor, because the
    /// container's root signature — the only place the real kind is written — is
    /// not modelled yet; a slot reached by both `buffer_*` and `image_*` is
    /// refused rather than guessed.
    fn uav_for(&mut self, rsrc: u16, want: UavKind, inst: &Inst) -> Result<u32, Unsupported> {
        let Some(Prov::Uav(slot)) = self.sprov.get(&rsrc).cloned() else {
            return Err(Unsupported(format!(
                "descriptor s{rsrc} in '{inst}' does not resolve to a writable resource"
            )));
        };
        match self.uavs.get(&slot) {
            Some(kind) if *kind == want => {}
            Some(other) => {
                return Err(Unsupported(format!(
                    "descriptor s{rsrc} is used as {other:?} elsewhere, but '{inst}' needs {want:?}"
                )));
            }
            None => {
                self.uavs.insert(slot, want);
            }
        }
        Ok(slot)
    }

    /// The descriptor SGPR of a memory instruction: the 4-dword `V#` or 8-dword
    /// `T#` table entry the access reads its bounds and format from.
    fn mem_descriptor(inst: &Inst) -> Result<u16, Unsupported> {
        inst.ops
            .get(2)
            .and_then(Operand::sgpr)
            .map(|(n, _)| n)
            .ok_or_else(|| Unsupported(format!("'{inst}'")))
    }

    /// One VGPR by number, marked as used — for an address the encoding lists individually.
    fn reg_num(&mut self, n: u16) -> String {
        self.used_v.insert(n);
        format!("v{n}")
    }

    /// Component `i` of an operand's register range, marked as used.
    fn reg(&mut self, op: &Operand, i: u16) -> Result<String, Unsupported> {
        match *op {
            Operand::Vgpr { n, count } if i < u16::from(count) => {
                self.used_v.insert(n + i);
                Ok(format!("v{}", n + i))
            }
            _ => refuse(format!("operand {op}")),
        }
    }

    /// A byte address for a `buffer_*` access: the address register plus the
    /// instruction's constant offset. The `V#` that supplies base and stride is
    /// replaced by the host root signature, so the model assumes base 0 and byte
    /// addressing — that the address register already holds a byte address is an
    /// **assumption** (`docs/research/wave64-lowering-design.md`: measure, do not
    /// guess); a register `soffset` or a register offset is refused because the
    /// model cannot add it.
    fn buffer_address(&mut self, inst: &Inst) -> Result<String, Unsupported> {
        if inst.mods.offen {
            return refuse(format!("register offset in '{inst}'"));
        }
        let mut offset = inst.mods.offset;
        match inst.ops.get(3) {
            None | Some(Operand::Special("null")) => {}
            Some(Operand::Imm(v)) if *v >= 0 => offset = offset.wrapping_add(*v as u32),
            Some(Operand::Int(v)) if *v >= 0 => offset = offset.wrapping_add(*v as u32),
            Some(_) => return refuse(format!("soffset in '{inst}'")),
        }
        let addr = self.reg(&inst.ops[1], 0)?;
        Ok(if offset == 0 {
            addr
        } else {
            format!("({addr} + {offset}u)")
        })
    }

    fn buffer_store(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        if inst.mods.tfe {
            return refuse(format!("tfe in '{inst}'"));
        }
        let rsrc = Self::mem_descriptor(inst)?;
        let slot = self.uav_for(rsrc, UavKind::ByteAddress, inst)?;
        let count: u16 = match inst.name {
            "buffer_store_dword" => 1,
            "buffer_store_dwordx2" => 2,
            "buffer_store_dwordx4" => 4,
            _ => return refuse(format!("'{inst}'")),
        };
        let addr = self.buffer_address(inst)?;
        // One `Store` per dword: the ISA addresses dwords here, so each tapped
        // register lands four bytes further on.
        for i in 0..count {
            let value = self.reg(&inst.ops[0], i)?;
            self.emit(format!("bx_uav{slot}.Store({addr} + {}u, {value});", i * 4));
        }
        Ok(())
    }

    fn buffer_load(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        // `tfe` makes the load write a second VGPR with the bounds/cache status; the model has no
        // status register, so a shader that asks for one is refused rather than given a stale zero.
        if inst.mods.tfe {
            return refuse(format!("tfe in '{inst}'"));
        }
        let rsrc = Self::mem_descriptor(inst)?;
        let slot = self.uav_for(rsrc, UavKind::ByteAddress, inst)?;
        let addr = self.buffer_address(inst)?;
        let d = self.dst(&inst.ops[0])?;
        self.emit(format!("{d} = bx_uav{slot}.Load({addr});"));
        Ok(())
    }

    /// The image form the model supports: one 2D texture of `float4`-shaped
    /// texels, a full `dmask`, and no array, cube, msaa or 16-bit variants. Every
    /// other form is refused by name rather than approximated.
    fn image_shape(&self, inst: &Inst) -> Result<(), Unsupported> {
        // dim 1 is `SQ_RSRC_IMG_2D`; the address is then one x,y pair.
        if inst.mods.dim != 1 {
            return refuse(format!("image dim {} in '{inst}'", inst.mods.dim));
        }
        if inst.mods.dmask != 0xf {
            return refuse(format!("image dmask {:#x} in '{inst}'", inst.mods.dmask));
        }
        if inst.mods.tfe || inst.mods.a16 || inst.mods.d16 || inst.mods.r128 {
            return refuse(format!("image modifier in '{inst}'"));
        }
        Ok(())
    }

    fn image_store(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        self.image_shape(inst)?;
        let rsrc = Self::mem_descriptor(inst)?;
        let slot = self.uav_for(rsrc, UavKind::Texture2D, inst)?;
        let x = self.reg_num(
            inst.address(0)
                .ok_or_else(|| Unsupported(format!("'{inst}'")))?,
        );
        let y = self.reg_num(
            inst.address(1)
                .ok_or_else(|| Unsupported(format!("'{inst}'")))?,
        );
        let mut comps = Vec::new();
        for i in 0..4 {
            let r = self.reg(&inst.ops[0], i)?;
            comps.push(format!("asfloat({r})"));
        }
        self.emit(format!(
            "bx_uav{slot}[uint2({x}, {y})] = float4({});",
            comps.join(", ")
        ));
        Ok(())
    }

    fn image_load(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        self.image_shape(inst)?;
        let rsrc = Self::mem_descriptor(inst)?;
        let slot = self.uav_for(rsrc, UavKind::Texture2D, inst)?;
        let x = self.reg_num(
            inst.address(0)
                .ok_or_else(|| Unsupported(format!("'{inst}'")))?,
        );
        let y = self.reg_num(
            inst.address(1)
                .ok_or_else(|| Unsupported(format!("'{inst}'")))?,
        );
        let name = format!("bx_img{}", self.nimg);
        self.nimg += 1;
        self.emit(format!("float4 {name} = bx_uav{slot}[uint2({x}, {y})];"));
        for i in 0..4u16 {
            let d = self.reg(&inst.ops[0], i)?;
            let c = ["x", "y", "z", "w"][usize::from(i)];
            self.emit(format!("{d} = asuint({name}.{c});"));
        }
        Ok(())
    }

    /// Everything else that touches memory is refused **by name**: the address
    /// spaces, strides and ordering have no modelled host counterpart yet, so
    /// translating them approximately would produce a wrong shader rather than
    /// an honest refusal.
    fn memory_refusal(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        // The mnemonic is the message: `instruction 'ds_write_b32 v0, v1'` names what refused.
        Err(Unsupported(format!("instruction '{inst}'")))
    }

    /// Resource declarations: root parameters at the title's own register and space first, then
    /// the space-100 resources the shim's widened root signature provides for the tables.
    fn resources(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(layout) = &self.root {
            let mut constants = self.root_constants.clone();
            constants.extend(self.register_constants().iter().map(|&(_, param, _)| param));
            for &param in &constants {
                let p = &layout.parameters[param];
                let members: Vec<String> = (0..p.values)
                    .map(|w| format!("uint rootc{param}_{w};"))
                    .collect();
                out.push(format!(
                    "cbuffer ROOTC{param} : register(b{}, space{}) {{ {} }};",
                    p.register,
                    p.space,
                    members.join(" ")
                ));
            }
            for &param in &self.root_buffers {
                let p = &layout.parameters[param];
                match p.kind {
                    RootKind::Cbv => {
                        out.push(format!(
                            "cbuffer ROOTCB{param} : register(b{}, space{}) {{ uint4 rootcb{param}[4096]; }};",
                            p.register, p.space
                        ));
                        out.push(format!(
                            "uint rootcb{param}_word(uint w) {{ return rootcb{param}[w >> 2][w & 3]; }}"
                        ));
                    }
                    RootKind::Uav => out.push(format!(
                        "RWByteAddressBuffer rootbuf{param} : register(u{}, space{});",
                        p.register, p.space
                    )),
                    _ => out.push(format!(
                        "ByteAddressBuffer rootbuf{param} : register(t{}, space{});",
                        p.register, p.space
                    )),
                }
            }
        }
        for &(table, entry) in &self.cbs {
            let n = res_suffix(table, entry);
            let space = 100 + table;
            out.push(format!(
                "cbuffer CB{n} : register(b{entry}, space{space}) {{ uint4 cb{n}[4096]; }};"
            ));
            out.push(format!(
                "uint cb{n}_word(uint w) {{ return cb{n}[w >> 2][w & 3]; }}"
            ));
        }
        for &(table, entry) in &self.textures {
            let n = res_suffix(table, entry);
            let space = 100 + table;
            out.push(format!(
                "Texture2D<float4> tex{n} : register(t{entry}, space{space});"
            ));
        }
        if !self.textures.is_empty() {
            out.push("SamplerState smp0 : register(s0, space100);".into());
        }
        if self.uses_perm {
            // v_perm_b32: byte `sel` of {hi, lo} (bytes 0-3 are lo's), 8-11 the sign of bytes 1,
            // 3, 5, 7 repeated, 12 zero, 13 and above 0xff.
            out.push(
                "uint bx_perm_byte(uint hi, uint lo, uint sel) { sel &= 255u; if (sel >= 13u) return 255u; \
if (sel == 12u) return 0u; uint k = sel >= 8u ? (sel - 8u) * 2u + 1u : sel; \
uint b = (k < 4u ? (lo >> (k * 8u)) : (hi >> ((k - 4u) * 8u))) & 255u; \
return sel >= 8u ? ((b >> 7) * 255u) : b; }"
                    .into(),
            );
            out.push(
                "uint bx_perm(uint hi, uint lo, uint s) { return bx_perm_byte(hi, lo, s) | (bx_perm_byte(hi, lo, s >> 8) << 8) | \
(bx_perm_byte(hi, lo, s >> 16) << 16) | (bx_perm_byte(hi, lo, s >> 24) << 24); }"
                    .into(),
            );
        }
        out
    }

    fn regs(&self) -> Vec<String> {
        let mut decl = Vec::new();
        for &n in &self.used_v {
            if n == 0 && self.reads_vertex_id {
                decl.push("uint v0 = vertex_id;".to_string());
            } else if self.fetch_call && n >= 4 && self.fetch_attrs.contains(&((n - 4) / 4)) {
                decl.push(format!(
                    "uint v{n} = asuint(a{}.{});",
                    (n - 4) / 4,
                    ["x", "y", "z", "w"][usize::from((n - 4) % 4)]
                ));
            } else {
                decl.push(format!("uint v{n} = 0;"));
            }
        }
        // In the register form a constant's entry register starts at its root value; in the
        // memory form it is assigned where the shader loads it (`root_data_load`).
        let constants = self.register_constants();
        decl.extend(self.used_s.iter().map(
            |n| match constants.iter().find(|(reg, _, _)| reg == n) {
                Some((_, param, word)) => format!("uint s{n} = rootc{param}_{word};"),
                None => format!("uint s{n} = 0;"),
            },
        ));
        if self.used_scc {
            decl.push("uint scc = 0;".to_string());
        }
        for &(n, count) in &self.tmps {
            decl.extend((0..count).map(|i| format!("uint t{n}_{i} = 0;")));
        }
        decl.into_iter().map(|d| format!("    {d}")).collect()
    }
}

/// Refuses a whole-wave section whose **skipped** registers are still read afterwards.
///
/// The helper reproduces only the section's result register. Every other register the section
/// writes stops being written when its instructions are skipped, so a later read of one would
/// silently see the zero initialiser instead of the console's value. Rather than guess at live
/// ranges, this refuses — naming the register and the instruction that reads it — whenever any
/// register the section writes (other than the result, and other than the EXEC save slot the
/// section's own open instruction establishes) is read after the section.
pub fn wave_live_out_refusal(insts: &[Inst], open: usize, call: &WaveCall) -> Option<String> {
    let destination = |inst: &Inst| -> Option<u16> {
        let writes = matches!(
            inst.format,
            Format::Vop1
                | Format::Vop2
                | Format::Vop3
                | Format::Vop3p
                | Format::Sop1
                | Format::Sop2
                | Format::Sopk
                | Format::Smem
        );
        if !writes {
            return None;
        }
        match inst.ops.first()? {
            Operand::Vgpr { n, .. } | Operand::Sgpr { n, .. } => Some(*n),
            _ => None,
        }
    };
    let sources = |inst: &Inst| -> Vec<u16> {
        // Where an instruction's sources start. MUBUF/MTBUF/MIMG carry their data register at
        // operand 0 — a source for a store — so they must not be skipped like an ALU destination.
        let from = match inst.format {
            Format::Vop3 | Format::Vop3p => inst.first_src,
            Format::Mubuf | Format::Mtbuf | Format::Mimg => 0,
            _ => 1,
        };
        inst.ops
            .iter()
            .skip(from)
            .filter_map(|op| match op {
                Operand::Vgpr { n, .. } | Operand::Sgpr { n, .. } => Some(*n),
                _ => None,
            })
            .collect()
    };
    let mut written: BTreeSet<u16> = BTreeSet::new();
    for inst in &insts[open..=call.close] {
        if let Some(n) = destination(inst) {
            written.insert(n);
        }
    }
    // The open instruction's destination is the EXEC save slot: the section reads and restores it
    // itself, and it is not a value the skipped body would have computed.
    if let Some(save) = destination(&insts[open]) {
        written.remove(&save);
    }
    written.remove(&call.result_vgpr);
    for inst in &insts[call.close + 1..] {
        for n in sources(inst) {
            if written.contains(&n) {
                let reg = if n < 256 {
                    format!("register {n}")
                } else {
                    format!("{n}")
                };
                return Some(format!(
                    "whole-wave section at instruction {open} writes {reg}, which '{inst}' reads \
                     after the section; the emitted helper reproduces only the section's result"
                ));
            }
        }
    }
    None
}

/// HLSL for a translated pair, and the host pipeline description the shim needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Translation {
    pub vs_hlsl: String,
    /// The pixel-stage HLSL, or — for a compute translation — the compute entry point. The struct
    /// carries no third field: a compute shader has no vertex or pixel stage, so
    /// [`crate::translate_compute_blobs`] leaves `vs_hlsl` empty and puts the whole HLSL here.
    pub ps_hlsl: String,
    /// The `.il` text: FETCH, ATTR, `USE CB`/`USE TEX` (`USE CB <entry>` for root parameter 0,
    /// `USE CB <parameter> <entry>` for the others), `USE ROOT <parameter>` and — compute —
    /// `USE UAV <slot>` lines.
    pub layout: String,
}

pub fn build_vs(t: &Translator) -> Result<(String, Vec<String>), Unsupported> {
    let mut ins: Vec<String> = t
        .fetch_attrs
        .iter()
        .map(|k| format!("float4 a{k} : ATTR{k}"))
        .collect();
    for e in &t.inputs {
        let ty = match (e.float, e.components) {
            (true, 1) => "float".to_string(),
            (false, 1) => "uint".to_string(),
            (true, n) => format!("float{n}"),
            (false, n) => format!("uint{n}"),
        };
        ins.push(format!("{ty} in{} : ATTR{}", e.semantic, e.semantic));
    }
    if t.reads_vertex_id {
        ins.push("uint vertex_id : SV_VertexID".to_string());
    }
    let params: Vec<String> = t
        .exports
        .keys()
        .filter(|k| k.starts_with("param"))
        .cloned()
        .collect();
    let mut params = params;
    params.sort();
    let mut outs = vec!["float4 pos : SV_Position".to_string()];
    outs.extend(
        params
            .iter()
            .map(|p| format!("float4 {p} : PARAM{}", &p[5..])),
    );
    let mut src = t.resources();
    src.push(format!("struct VSOut {{ {}; }};", outs.join("; ")));
    src.push(format!("VSOut main({}) {{", ins.join(", ")));
    src.extend(t.regs());
    src.extend(t.pre_lines.iter().cloned());
    src.extend(t.lines.iter().cloned());
    src.push("    VSOut o;".into());
    let Some(pos) = t.exports.get("pos0") else {
        return refuse("VS exports no position");
    };
    src.push(format!("    o.pos = float4({});", pos.join(", ")));
    for p in &params {
        src.push(format!("    o.{p} = float4({});", t.exports[p].join(", ")));
    }
    src.push("    return o;\n}".into());
    Ok((src.join("\n") + "\n", params))
}

pub fn build_ps(t: &Translator, vs_params: &[String]) -> Result<String, Unsupported> {
    for a in &t.attrs {
        if !vs_params.contains(&format!("param{a}")) {
            return refuse(format!("PS reads attr{a} that the VS does not export"));
        }
    }
    let mut ins = vec!["float4 pos : SV_Position".to_string()];
    ins.extend(
        vs_params
            .iter()
            .map(|p| format!("float4 attr{} : PARAM{}", &p[5..], &p[5..])),
    );
    // Color export `mrtN` writes SV_TargetN; `mrtz` x writes SV_Depth; `null` writes nothing.
    let targets: Vec<(u32, &Vec<String>)> = (0..8u32)
        .filter_map(|n| t.exports.get(&format!("mrt{n}")).map(|e| (n, e)))
        .collect();
    let depth = t.exports.get("mrtz");
    let mut src = t.resources();
    if depth.is_none() && targets.len() == 1 && targets[0].0 == 0 {
        src.push(format!("float4 main({}) : SV_Target0 {{", ins.join(", ")));
        src.extend(t.regs());
        src.extend(t.pre_lines.iter().cloned());
        src.extend(t.lines.iter().cloned());
        src.push(format!(
            "    return float4({});\n}}",
            targets[0].1.join(", ")
        ));
        return Ok(src.join("\n") + "\n");
    }
    for (n, _) in &targets {
        ins.push(format!("out float4 bx_o{n} : SV_Target{n}"));
    }
    if depth.is_some() {
        ins.push("out float bx_depth : SV_Depth".to_string());
    }
    src.push(format!("void main({}) {{", ins.join(", ")));
    src.extend(t.regs());
    src.extend(t.pre_lines.iter().cloned());
    src.extend(t.lines.iter().cloned());
    for (n, e) in &targets {
        src.push(format!("    bx_o{n} = float4({});", e.join(", ")));
    }
    if let Some(z) = depth {
        src.push(format!("    bx_depth = {};", z[0]));
    }
    src.push("}".into());
    Ok(src.join("\n") + "\n")
}

/// Emit the compute entry point: `[numthreads(x, y, z)]`, the thread id in
/// `SV_DispatchThreadID`, one writable resource per `USE UAV` slot, then the body.
pub fn build_cs(t: &Translator, group: GroupSize) -> Result<String, Unsupported> {
    group.validate()?;
    let mut src = t.resources();
    src.extend(t.wave_snippets.iter().cloned());
    for (slot, kind) in &t.uavs {
        match kind {
            UavKind::ByteAddress => src.push(format!(
                "RWByteAddressBuffer bx_uav{slot} : register(u{slot}, space100);"
            )),
            UavKind::Texture2D => src.push(format!(
                "RWTexture2D<float4> bx_uav{slot} : register(u{slot}, space100);"
            )),
        }
    }
    src.push(format!(
        "[numthreads({}, {}, {})]",
        group.x, group.y, group.z
    ));
    // A whole-wave helper needs the thread's index in the group, so the entry point carries it
    // exactly when some section calls one.
    src.push(if t.wave_snippets.is_empty() {
        "void main(uint3 bx_tid : SV_DispatchThreadID) {".to_string()
    } else {
        "void main(uint3 bx_tid : SV_DispatchThreadID, uint bx_group : SV_GroupIndex) {".to_string()
    });
    src.extend(t.regs());
    src.extend(t.pre_lines.iter().cloned());
    src.extend(t.lines.iter().cloned());
    src.push("}".to_string());
    Ok(src.join("\n") + "\n")
}

/// Translates a VS/PS pair of decoded instructions.
pub fn translate_pair(vs: &[Inst], ps: &[Inst]) -> Result<Translation, Unsupported> {
    translate_pair_rooted(vs, ps, None)
}

/// Translates a VS/PS pair of decoded instructions, given the layout of the pipeline's root
/// signature when the caller knows it. Without one, every root parameter is taken for a table.
impl RootLayout {
    /// Refuse a layout whose own root descriptor or constants parameter sits in a space the
    /// translated tables occupy.
    ///
    /// A table parameter `i` puts its entry `k` at register `k` of space `100 + i`. A root
    /// descriptor or constants parameter the title declares at that same `(register, space)` would
    /// collide with an entry the shader also reads, and DXC would reject the shader — so the
    /// layout is refused here rather than producing one that cannot compile.
    pub fn collision_refusal(&self) -> Option<String> {
        let tables: Vec<usize> = self
            .parameters
            .iter()
            .enumerate()
            .filter(|(_, p)| p.kind == RootKind::Table)
            .map(|(i, _)| i)
            .collect();
        for (i, parameter) in self.parameters.iter().enumerate() {
            if parameter.kind == RootKind::Table {
                continue;
            }
            for &table in &tables {
                if u32::try_from(table).ok().map(|t| 100 + t) == Some(parameter.space) {
                    return Some(format!(
                        "root parameter {i} is declared in space {}, which root parameter {table}'s \
                         table occupies (entry k is register k of space 100 + {table}); the two \
                         would bind the same register",
                        parameter.space
                    ));
                }
            }
        }
        None
    }
}

pub fn translate_pair_rooted(
    vs: &[Inst],
    ps: &[Inst],
    root: Option<&RootLayout>,
) -> Result<Translation, Unsupported> {
    if let Some(layout) = root
        && let Some(reason) = layout.collision_refusal()
    {
        return Err(Unsupported(reason));
    }
    let translator = |stage| match root {
        Some(layout) => Translator::with_root(stage, layout.clone()),
        None => Translator::new(stage),
    };
    let mut vt = translator(Stage::Vertex);
    let mut pt = translator(Stage::Pixel);
    vt.run(vs)?;
    pt.run(ps)?;
    let (vs_hlsl, params) = build_vs(&vt)?;
    let ps_hlsl = build_ps(&pt, &params)?;
    let mut layout = String::new();
    if vt.fetch_call {
        let count = vt.fetch_attrs.iter().max().map_or(0, |m| m + 1);
        layout.push_str(&format!("FETCH {count}\n"));
    }
    for e in &vt.inputs {
        layout.push_str(&format!(
            "ATTR {} {} {} {}\n",
            e.semantic,
            dxgi(e.format),
            e.slot,
            e.offset
        ));
    }
    // `USE CB <entry>` / `USE TEX <entry>` for root parameter 0 (the prototype's lines); other
    // root parameters add the parameter first: `USE CB <root parameter> <entry>`.
    let use_line = |kind: &str, (table, entry): (u32, u32)| {
        if table == 0 {
            format!("USE {kind} {entry}\n")
        } else {
            format!("USE {kind} {table} {entry}\n")
        }
    };
    for &cb in vt.cbs.union(&pt.cbs) {
        layout.push_str(&use_line("CB", cb));
    }
    for &tex in vt.textures.union(&pt.textures) {
        layout.push_str(&use_line("TEX", tex));
    }
    // Root descriptors and constants a stage reads, declared at the title's own registers.
    let mut root_uses = vt.root_uses();
    root_uses.extend(pt.root_uses());
    for param in root_uses {
        layout.push_str(&format!("USE ROOT {param}\n"));
    }
    Ok(Translation {
        vs_hlsl,
        ps_hlsl,
        layout,
    })
}

/// FNV-1a of a blob, as 16 hex digits: the cache key of a shader.
pub fn fnv1a(data: &[u8]) -> String {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let h = data
        .iter()
        .fold(OFFSET, |h, b| (h ^ u64::from(*b)).wrapping_mul(PRIME));
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn fnv1a_matches_the_published_test_vectors() {
        // FNV-1a 64-bit reference values (the FNV authors' test suite).
        assert_eq!(super::fnv1a(b""), "cbf29ce484222325");
        assert_eq!(super::fnv1a(b"a"), "af63dc4c8601ec8c");
        assert_eq!(super::fnv1a(b"foobar"), "85944171f73967e8");
    }
}
