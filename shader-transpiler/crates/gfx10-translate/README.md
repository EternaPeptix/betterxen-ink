# gfx10-translate

BetterXen's own translator for console shaders (roadmap, Picture stage): GFX10.3 (RDNA 2) machine code to HLSL, which the public DXC compiles to DXIL for D3DMetal. It is mechanical: one rule per instruction, registers as variables.

**Control flow.** A shader with no branches takes the linear path and produces byte-identical HLSL to before. A shader with branches is split into **basic blocks** and emitted as a **numbered-block state machine**: `uint pc`, `while (true) { switch (pc) { case N: ... } }`, with each block assigning `pc` and `continue`-ing. This form needs no CFG reconstruction, so **irreducible flow** (a loop with two entries, e.g. short-circuit `&&` inside a loop body) translates exactly like reducible flow. `s_endpgm` clears `pc` and the loop tests it after dispatch, because `break` inside a `case` leaves only the `switch`. Exports read after the loop are declared before it.

**Conditions.** `s_cbranch_scc0`/`scc1` test the scalar condition code `scc`, which the SOPC compares (`s_cmp_eq/lg/gt/ge/lt/le_{i32,u32}`) now write as `scc = <test> ? 1u : 0u`. **Per-lane masks (`vcc`, `exec`) are *not* lowered** — a translated `if` would take both paths for every lane — so `s_cbranch_vccz`/`vccnz`/`execz`/`execnz` **refuse by name**. `s_cbranch_cdbgsys*` **refuses by name** (debug-system condition, not modelled). A branch target that is not an instruction start is refused, not guessed. `s_bitcmp*` and `s_cmp_*_u64` are not modelled.

| Module | Job |
| --- | --- |
| `container` | The stage code inside a console shader container (`XBCH` → `FSSM` → stage record). |
| `inflate` | zlib, ported from BetterXen's own `shims/xcrdapi/zlib_inflate.cpp` (no third-party dependency). |
| `decode` | Instruction words → instructions with structured operands, printed as LLVM-style text. |
| `opcodes` | **Generated.** Opcode → mnemonic per encoding format, and the buffer formats. |
| `translate` | Instructions → HLSL and the host input layout, through family tables and specific rules; also the compute lane's UAV path. |
| `wave` | **Whole-wave sections**: recognises a wave64 reduction or prefix by simulating the section over the console's 64 lanes. Nothing is emitted and nothing translates differently yet. |
| `coverage` | What blocks translation across a local folder of shaders, ranked. |

## Whole-wave recognition

A console `[WaveSize(64)]` kernel that computes an HLSL wave reduction or prefix does it in a
section that runs in **every** lane — `s_or_saveexec -1`, a DPP / `v_permlanex16` / `v_readlane` /
`v_cndmask` sequence, then the saved mask restored. Lowered to 32 lanes, the same code computes a
32-lane result, and the design note (`docs/research/wave64-lowering-design.md`) is why that has to
be re-derived rather than emulated.

`src/wave.rs` is the recognition half of that, ported in idea from
`crates/victory-shader/src/emit/wave.rs` in VIctory/Halfwave (see the audit
`docs/research/victory-halfwave-adaptation-audit.md`). It walks the decoded `Inst` stream, finds
those sections, simulates each one symbolically over 64 lanes (a constant, a fold of the per-lane
input under one associative operation, or `Unknown`) and reports `Reduction(AddU) over 64 lanes`
and the like, or refuses — naming the first instruction it could not model.

`src/wave_emit.rs` is the emission half: one `groupshared` array plus a helper per section, which
takes the thread group index, the input register and an `out` result register. The compute lane
uses both: `translate_compute_blobs` replaces each **recognised** section with a call to its helper
and skips the section's own instructions, so the entry point gains `SV_GroupIndex`; a section the
simulation does not recognise is left to the ordinary rules, which refuse its DPP instructions by
name. `translate_pair` (VS/PS) does not run either pass, the shader gate is unchanged, and the
emitted HLSL is not compiled on this host — so no pipeline passes that did not before.

## Compute

`translate_compute_blobs(cs, group)` translates **one UAV path** of a compute container:
`buffer_store_dword`/`x2`/`x4`, `buffer_load_dword`, `image_store` and `image_load` become one
`RWByteAddressBuffer` or `RWTexture2D<float4>` per root-table descriptor **slot 0** — the only slot
whose provenance this slice seeds — emitted under `[numthreads(x, y, z)]` with the thread id in
`SV_DispatchThreadID`. The group size is **not** in the instruction stream, so it is an explicit
`GroupSize` input; a zero dimension or a product above 1024 threads is refused with a stated reason.
`bx_tid` is declared but **not mapped into a register**: the console thread id arrives through
`v_mbcnt_*`/`s_getreg`, which `translate` does not model, so a kernel that derives its address from
the thread id refuses by name instead of writing every thread to address 0.

Four inferences hold that up, and each is an assumption to measure rather than a contract. The
**resource kind** of a descriptor comes from the first instruction that reaches it, because the
container root signature — the only place the real kind is written — is not modelled yet; a slot
reached both as a buffer and as a texture is refused. A `buffer_*` **address** is taken to be a byte
address with `V#` base 0 and stride 1, because the host root signature replaces the `V#`; a register
`soffset` or offset is refused. An **image** must be the 2-D full-`dmask` `float4` form that an
`RWTexture2D<float4>` texel is, so any other dim, `dmask`, array, msaa or 16-bit form is refused.
**Cache and ordering controls are dropped** — `glc`, `slc` and `dlc` have no per-instruction
counterpart on a host UAV access, and `s_waitcnt` is ignored because every modelled access is
synchronous; `s_barrier` is refused rather than dropped. A `tfe` access is refused (its status
register is not modelled), and so is everything else that touches memory (`ds_*`, `s_barrier`,
`global_*`, `flat_*`, `tbuffer_*`, atomics), plus the vertex/pixel shapes (`v_interp_*`, `exp`,
`tbuffer_*`) in a compute shader.

**Nothing is wired in:** the shader gate is unchanged, so no pipeline passes that did not pass
before, and no DXC compiles the emitted HLSL on this host. `tests/compute.rs` checks the emitted text
against these rules, not that the HLSL is valid.

## Use

```sh
bx-cli shader coverage <folder>                          # *_VS.* / *_PS.* console shaders, on your machine
bx-cli shader translate <vs> <ps> --out <dir>            # <vs key>_<ps key>.vs.hlsl / .ps.hlsl / .il
cargo run -p gfx10-translate --example listing -- <shader>   # decoded listing
cargo run -p gfx10-translate --example why -- PS <shader>... # why each shader is refused
```

Game shaders stay on your machine: never commit a shader, a listing, or anything else from the target build (AGENTS.md Section 6).

## Adding an instruction

1. Run `bx-cli shader coverage` on your shaders and take the top blocker no open pull request covers (AGENTS.md Section 0, Step 3).
2. If it fits a family (`VOP2_UINT`, `VOP2_FLOAT`, `VOP1_FLOAT`, `SOP2_UINT` in `src/translate.rs`), add one row. Otherwise add an arm in `Translator::step`.
3. Write the expected HLSL from the instruction's definition, not from your code, and add a test in `tests/translate.rs` with the instruction words from `llvm-mc -show-encoding`.
4. Check the instruction's semantics against the console compiler's listing for a shader of our own (`shader-transpiler/corpus/`, source rank 2) where the ISA reference is unclear.

## Where the facts come from

- **Opcode names and buffer formats:** `scripts/console-shader/gen_opcodes.py` asks the public LLVM disassembler (`llvm-mc`, Apache-2.0 WITH LLVM-exception) to name every opcode value of every format: gfx1030 first, gaps filled from gfx1010. The console compiler also emits a few GFX10.1 instructions (`v_mac_f32`, `v_mad_f32`, `v_madak_f32`, `v_madmk_f32`) that LLVM knows only there. Only the facts are committed; LLVM is not.
- **Encoding layouts:** AMD's public RDNA 2 instruction set reference. `tests/llvm_vectors.txt` (from `scripts/console-shader/gen_llvm_vectors.py`) holds 129 instructions encoded and printed by `llvm-mc`. The decoder must print the same text for each, up to runs of spaces (llvm-mc prints two after the mnemonic of an NSA image instruction).
- **Translation rules:** a port of the Python prototype `scripts/console-shader/translate.py`, kept as the reference. `tests/goldens/` holds small shaders of our own, assembled by `llvm-mc` and translated by the prototype (`scripts/console-shader/gen_translate_goldens.py`). The Rust output must be identical.
- **Container layout and the shader model:** inferences from the target build (module comments), AGENTS.md Section 6.

## Differences from the prototype

- `s_movk_i32` sign-extends its 16-bit immediate. The prototype read it unsigned.
- Output modifiers (`clamp`, `mul:`/`div:`, `op_sel`, `abs`) are refused on every VOP3 instruction, not only on `_e64` forms.
- `v_fma_mix*` with `op_sel_hi` all zero (all 32-bit sources) is accepted. The prototype refused it.
- **New rules:**
  - the multiply-add family (`v_mac_f32`, `v_mad_f32`, `v_madak/madmk_f32`, `v_fmaak/fmamk_f32`);
  - 32-lane execution-mask bookkeeping (`s_mov_b32 sN, exec_lo`, `s_wqm_b32`, `s_and_b32 exec_lo, exec_lo, sN`);
  - compressed exports with a disabled half.
- **Cache keys use standard FNV-1a 64.** The prototype's offset basis is missing its last digit (`1469598103934665603`), so its keys differ. The shim's cache lookup must use the same function as this crate when translation moves into `bx_shader_bridge.dll`.
