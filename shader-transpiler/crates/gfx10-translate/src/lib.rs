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
pub use translate::{Stage, Translation, Unsupported, translate_pair};

/// Decodes and translates a VS/PS pair given as console containers or raw code blobs.
pub fn translate_blobs(vs: &[u8], ps: &[u8]) -> Result<Translation, Unsupported> {
    let words = |blob: &[u8], what: &str| {
        container::code_words(blob).map_err(|e| Unsupported(format!("{what}: {e}")))
    };
    let vs = decode(&words(vs, "VS")?).map_err(|e| Unsupported(format!("VS decode: {e}")))?;
    let ps = decode(&words(ps, "PS")?).map_err(|e| Unsupported(format!("PS decode: {e}")))?;
    translate_pair(&vs, &ps)
}
