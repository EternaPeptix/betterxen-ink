//! Track D: BetterXen's own GFX10.3 (RDNA 2) shader translator (roadmap, Picture stage).
//!
//! Console vertex and pixel shaders carry RDNA 2 machine code; D3DMetal needs DXIL. This crate
//! translates mechanically, one rule per instruction, with registers as variables:
//!
//! 1. [`container`]: the stage code inside a console container.
//! 2. [`decode`]: code words to instructions, with names from the generated [`opcodes`] tables.
//! 3. [`translate`]: instructions to HLSL, through family tables plus specific rules. The public
//!    DXC compiles that HLSL to DXIL.
//! 4. [`coverage`]: which instructions block the most shaders in a local folder.
//!
//! The Python prototype it ports, `scripts/console-shader/translate.py`, stays as the reference
//! for identical output. Next steps (handoff issues): more instruction families, control flow as
//! numbered blocks, texture and sampler forms, and translation inside `bx_shader_bridge.dll` at
//! first draw. See this crate's README.

pub mod container;
pub mod coverage;
pub mod decode;
pub mod inflate;
#[rustfmt::skip]
pub mod opcodes;
pub mod translate;
pub mod wave;
pub mod wave_emit;

pub use decode::{Format, Inst, Operand, decode};
pub use translate::{GroupSize, Stage, Translation, Unsupported, build_cs, translate_pair};

/// Translate one **compute** container to HLSL.
///
/// `group` is the `[numthreads]` size, which the crate **cannot** derive: the
/// decoded instruction stream carries no `numthreads` metadata, and the container
/// field that would supply it is **unmeasured** (see
/// `docs/research/wave64-lowering-design.md`: *measure, do not guess*). Callers
/// must pass it explicitly, from a measured container field or a synthetic test.
///
/// One UAV path is translated end to end: `buffer_store_dword`/`x2`/`x4`,
/// `buffer_load_dword`, `image_store` and `image_load` become one
/// `RWByteAddressBuffer` or `RWTexture2D<float4>` per `USE UAV` slot — **slot 0
/// only**, the one slot whose provenance this slice seeds — and the returned layout
/// lists only the slots the shader actually reaches. Everything else that touches
/// memory (`ds_*`, `s_barrier`, `global_*`, `flat_*`, `tbuffer_*`, atomics) is
/// **refused by name**, as is a `tfe` access, a `buffer_*` access with a register
/// `soffset`, a descriptor used both as a buffer and as a texture, and any image form
/// other than the 2-D full-`dmask` `float4` one.
///
/// The HLSL is returned in [`Translation::ps_hlsl`] with `vs_hlsl` empty: a compute
/// shader has no vertex or pixel stage, and the struct has no third field. The thread
/// id in `SV_DispatchThreadID` is declared but **not** mapped into a register, so a
/// kernel that derives its address from the console thread id refuses by name.
///
/// **Nothing is wired in**: `translate_blobs` and the shader gate are unchanged,
/// so no pipeline passes that did not before, and the emitted HLSL is
/// **uncompiled** (no DXC on this host).
pub fn translate_compute_blobs(cs: &[u8], group: GroupSize) -> Result<Translation, Unsupported> {
    let words = container::code_words(cs).map_err(|e| Unsupported(format!("CS: {e}")))?;
    let insts = decode(&words).map_err(|e| Unsupported(format!("CS decode: {e}")))?;
    let mut translator = translate::Translator::new(Stage::Compute);
    // A descriptor whose provenance is a `USE UAV <slot>` layout entry is what the
    // memory instructions resolve against. Slot 0 is the only one this slice models;
    // a descriptor that does not resolve to it is refused by name. The resource kind
    // (byte-address buffer or 2D texture) is taken from the instruction that first
    // reaches the descriptor, because the container root signature that carries the
    // real kind is not modelled yet.
    translator.sprov.insert(0, translate::Prov::Uav(0));
    translator.run(&insts)?;
    let cs_hlsl = build_cs(&translator, group)?;
    let layout: String = translator
        .uavs
        .keys()
        .map(|slot| format!("USE UAV {slot}\n"))
        .collect();
    Ok(Translation {
        vs_hlsl: String::new(),
        ps_hlsl: cs_hlsl,
        layout,
    })
}

pub fn translate_blobs(vs: &[u8], ps: &[u8]) -> Result<Translation, Unsupported> {
    let words = |blob: &[u8], what: &str| {
        container::code_words(blob).map_err(|e| Unsupported(format!("{what}: {e}")))
    };
    let vs = decode(&words(vs, "VS")?).map_err(|e| Unsupported(format!("VS decode: {e}")))?;
    let ps = decode(&words(ps, "PS")?).map_err(|e| Unsupported(format!("PS decode: {e}")))?;
    translate_pair(&vs, &ps)
}
