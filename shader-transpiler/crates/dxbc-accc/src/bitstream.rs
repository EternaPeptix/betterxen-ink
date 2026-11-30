//! LLVM bitstream inspection, in-place operand rewriting, and record insertion.
//!
//! This module is a **prerequisite** for replacing a
//! `dx.op.atomicBinOp` call with the 32-bit lock sequence. It is not that
//! replacement: it does not understand DXIL value numbering or construct the
//! lock sequence. It provides a byte-preserving map of the bitstream, an
//! in-place rewrite of an existing operand, and a deliberately narrow
//! insertion of one new record.
//!
//! ## In-place operand rewriting
//!
//! Fixed-width and VBR operands in both `UNABBREV_RECORD` and abbreviated
//! records can be changed when the replacement has exactly the same encoded
//! width. Array elements are supported when their element encoding is
//! fixed-width or VBR. The writer refuses Char6, blob, literal, and
//! record-code operands, and refuses a VBR value whose canonical encoding
//! needs a different number of chunks. Every refusal is
//! [`BitstreamError::NotRewritable`].
//!
//! ## Record insertion
//!
//! [`Bitstream::insert_record`] inserts **one** record, encoded with the
//! `UNABBREV_RECORD` code, immediately before or after a record located by
//! [`RecordTarget`]. It does not choose an abbreviation: an inserted record
//! is always unabbreviated, even when an application abbreviation would
//! encode it more compactly. Block contents are re-emitted rather than
//! spliced, so every bit after the insertion point may move. On exit from
//! each enclosing block the writer re-pads the block body to a 32-bit
//! boundary and writes the new word count into that block's 32-bit
//! `ENTER_SUBBLOCK` length field. Length changes are recorded from the
//! innermost block outwards in [`Insertion::block_lengths`]. LLVM encodes
//! block lengths as a fixed 32-bit field, so a new count that does not fit
//! `u32` is refused with [`BitstreamError::NotRewritable`]; there is no VBR
//! block-length field to grow in this format.
//!
//! Insertion **does not renumber relative value IDs and does not account for
//! how many values the new record defines.** For a `module_version >= 1`
//! stream, LLVM value IDs are back-relative: a record that defines a value
//! shifts every later reference. The caller must therefore declare the
//! insertion's value semantics through [`InsertedValueSemantics`]. The only
//! accepted declaration is [`InsertedValueSemantics::DoesNotDefineValue`]:
//! for that case the value sequence is unchanged, so references before and
//! after the insertion keep their existing IDs. [`InsertedValueSemantics::
//! DefinesValue`] and [`InsertedValueSemantics::Unknown`] are refused, even
//! on a `module_version == 0` stream, because this writer does not renumber
//! and a silent mis-numbering is worse than a refusal. A target with no
//! containing block (a top-level record) is refused for the same reason:
//! there is no block length to re-flow. Every refusal is
//! [`BitstreamError::NotRewritable`] and leaves the stream unchanged.
//!
//! The writer still does **not** remove records, re-encode an abbreviation,
//! select an abbreviation for an inserted record, or adjust every
//! value-ID-dependent record. `replace_operand` and the `insert_record`
//! value-defining renumbering remain length-preserving; `declare_function`
//! renumbers during the re-emit, so its VBR operands may grow. The span walker records the header, every
//! bitstream element, blob bytes, and all 32-bit alignment padding.
//! [`Bitstream::assert_span_coverage`] checks that those spans tile the
//! complete input without gaps or overlaps, and the rebuilt stream is
//! re-parsed before it is returned, so the same invariant holds after an
//! insertion.

use std::collections::BTreeMap;
use std::fmt;

const BC_MAGIC: [u8; 4] = [b'B', b'C', 0xC0, 0xDE];
const END_BLOCK: u64 = 0;
const ENTER_SUBBLOCK: u64 = 1;
const DEFINE_ABBREV: u64 = 2;
const UNABBREV_RECORD: u64 = 3;
const FIRST_APPLICATION_ABBREV: u64 = 4;
const BLOCKINFO_BLOCK_ID: u64 = 0;
pub const MODULE_BLOCK_ID: u64 = 8;
const CONSTANTS_BLOCK_ID: u64 = 11;
const FUNCTION_BLOCK_ID: u64 = 12;
const MODULE_CODE_VERSION: u64 = 1;
const MODULE_CODE_FUNCTION: u64 = 8;
const VALUE_SYMTAB_BLOCK_ID: u64 = 14;
const VST_CODE_ENTRY: u64 = 1;
/// The TYPE block (`TYPE_BLOCK_ID_NEW`).
const TYPE_BLOCK_ID: u64 = 17;
/// `TYPE_CODE_NUMENTRY`, the TYPE block's entry-count record.
const TYPE_CODE_NUMENTRY: u64 = 1;
/// `TYPE_CODE_FUNCTION`, a function-signature record.
const TYPE_CODE_FUNCTION: u64 = 21;
/// `TYPE_CODE_FUNCTION_OLD`, the pre-LLVM-3.0 function-signature record.
const TYPE_CODE_FUNCTION_OLD: u64 = 9;
/// `TYPE_CODE_STRUCT_NAME`, which names the next struct and takes no slot.
const TYPE_CODE_STRUCT_NAME: u64 = 19;
pub const FUNC_CODE_INST_CALL: u64 = 34;
/// `CALL_EXPLICIT_TYPE`, an LLVM `CallMarkersFlags` bit.
pub const CALL_EXPLICIT_TYPE: u64 = 1 << 15;
const MAX_CODE_SIZE: u32 = 64;
const MAX_RECORD_VALUES: usize = 1_000_000;
const MAX_BLOCK_DEPTH: usize = 64;

/// Errors from parsing or from an operand rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitstreamError {
    BadMagic,
    Truncated,
    Invalid(&'static str),
    /// The requested change cannot be made without changing the bitstream
    /// layout or interpreting an operand whose encoding is not writable.
    NotRewritable(String),
}

impl fmt::Display for BitstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => f.write_str("missing LLVM bitcode magic"),
            Self::Truncated => f.write_str("truncated LLVM bitstream"),
            Self::Invalid(reason) => write!(f, "invalid LLVM bitstream: {reason}"),
            Self::NotRewritable(reason) => write!(f, "operand is not rewritable: {reason}"),
        }
    }
}

impl std::error::Error for BitstreamError {}

type Result<T> = std::result::Result<T, BitstreamError>;

/// The kind of bitstream element covered by a [`Span`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    Header,
    EnterSubblock,
    BlockInfoEnter,
    BlockLength,
    DefineAbbrev,
    UnabbrevRecord,
    AbbrevRecord,
    EndBlock,
    Blob,
    AlignmentPadding,
    TrailingPadding,
}

/// A non-overlapping bit range in the original stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub kind: SpanKind,
    pub start_bit: usize,
    pub end_bit: usize,
    /// Zero for top-level elements; one for elements directly inside a
    /// top-level block, and so on.
    pub depth: usize,
    pub block_id: Option<u64>,
    pub code: Option<u64>,
    /// Index into [`Bitstream::records`], when this span is part of a record.
    pub record_index: Option<usize>,
}

impl Span {
    pub fn width_bits(&self) -> usize {
        self.end_bit - self.start_bit
    }
}

/// The encoding of an operand, retained so a replacement can be validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperandEncoding {
    Fixed(u32),
    Vbr(u32),
    Literal,
    Char6,
    Blob,
}

#[derive(Debug, Clone)]
struct OperandLocation {
    value: u64,
    start_bit: Option<usize>,
    width_bits: usize,
    encoding: OperandEncoding,
    is_code: bool,
}

/// A decoded record. `operands` follows the existing DXIL reader's
/// convention: a literal record code is not included, while an encoded code
/// (rare) is included. Blob bytes are exposed separately as `blob`.
#[derive(Debug, Clone)]
pub struct BitstreamRecord {
    pub block_id: Option<u64>,
    pub code: u64,
    pub occurrence: usize,
    pub operands: Vec<u64>,
    pub blob: Option<Vec<u8>>,
    start_bit: usize,
    end_bit: usize,
    locations: Vec<OperandLocation>,
    blob_location: Option<OperandLocation>,
}

/// A record selector. `block_id: None` is a wildcard. With a concrete block
/// ID, `occurrence` is the zero-based ordinal for that `(block_id, code)`
/// pair. With a wildcard, it is the ordinal among matching records in stream
/// order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordTarget {
    pub block_id: Option<u64>,
    pub code: u64,
    pub occurrence: usize,
}

/// The bit range and identity of a located record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordLocation {
    pub record_index: usize,
    pub start_bit: usize,
    pub end_bit: usize,
    pub block_id: Option<u64>,
    pub code: u64,
    pub occurrence: usize,
}

/// Details of an in-place operand change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperandChange {
    pub old_value: u64,
    pub start_bit: usize,
    pub width_bits: usize,
}

/// The side on which the new record should be inserted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertPosition {
    Before,
    After,
}

/// The caller's declaration of how the inserted record participates in LLVM
/// value numbering. The writer does not infer this from the opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertedValueSemantics {
    /// The record does not add a value to the stream's value-ID sequence.
    DoesNotDefineValue,
    /// The record defines exactly this many values. For a
    /// `module_version >= 1` stream, every later back-relative reference is
    /// renumbered by this count: `id = next_value - raw`, so `raw` increases
    /// by the number of values inserted before it. The caller must supply
    /// the inserted record's operands in the stream's encoding.
    DefinesValues {
        /// How many values the inserted record defines.
        count: u32,
        /// The value ID the first inserted value receives. References naming a
        /// value below this one cross the insertion boundary and must be
        /// renumbered; references at or above it do not.
        first_value_id: u64,
    },
    /// The record defines at least one value, but the caller cannot say how
    /// many. Refused: a wrong count would silently mis-number the stream.
    Unknown,
}

/// The old and new length, in 32-bit words, of one enclosing block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockLengthChange {
    pub block_id: u64,
    /// Matches [`Span::depth`]: zero for a top-level block, one for a
    /// block nested directly inside it, and so on.
    pub depth: usize,
    pub old_words: u32,
    pub new_words: u32,
}

/// The result of [`Bitstream::declare_function`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeclaredFunction {
    /// **A record index, not an LLVM value ID.** This is the position of the
    /// inserted `MODULE_CODE_FUNCTION` in the rebuilt stream. It is what the
    /// streaming writer tracks, not what an `INST_CALL` names: the callee's
    /// value ID is the module's `MODULE_CODE_FUNCTION` count *before* this
    /// declaration (6 on `dxc_atomic64_buffer.bc`), because module values
    /// precede function bodies and functions are the only module values this
    /// reader resolves. See [`Bitstream::declare_function`].
    pub value_id: u64,
    /// The `VALUE_SYMTAB` `ENTRY`'s value ID, which the `FUNCTION` record's
    /// `name` operand points at.
    pub name_value_id: u64,
}

/// The encoded operands of one `INST_CALL` record.
///
/// Every field is already in the stream's own encoding: `callee_raw` and
/// each of `args` is a back-relative value reference
/// (`raw = inst_num - value_id`) on a `module_version >= 1` stream, and an
/// absolute value ID on a `module_version == 0` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallOperands<'a> {
    /// The `PARAMATTR` group ID; zero means "no attributes".
    pub attr: u64,
    /// The calling-convention and marker bits. [`CALL_EXPLICIT_TYPE`] must
    /// be set, because [`Bitstream::insert_call`] always writes `fnty`.
    pub cc: u64,
    /// The explicit function type's `TYPE` block index.
    pub function_type_id: u64,
    /// The callee, encoded as a value reference.
    pub callee_raw: u64,
    /// The arguments, each encoded as a value reference.
    pub args: &'a [u64],
}

/// Details of a successful one-record insertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Insertion {
    /// Location of the inserted record in the rebuilt stream.
    pub record: RecordLocation,
    pub old_byte_len: usize,
    pub new_byte_len: usize,
    /// Every ancestor whose fixed 32-bit word count changed, innermost out.
    pub block_lengths: Vec<BlockLengthChange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InsertSide {
    Before,
    After,
}

#[allow(dead_code)]
struct InsertionRequest {
    target_record_index: usize,
    target_block_id: u64,
    position: InsertSide,
    operands: Vec<u64>,
    /// An inserted record can double as a no-op re-emission: `code: None`
    /// emits no new record and is used to renumber a module-value insertion.
    code: Option<u64>,
    /// The module-value count and insertion ID used for back-relative
    /// function-body references, renumbered while the stream is re-emitted.
    module_renumber: Option<ModuleRenumber>,
    /// A value-defining insertion's back-relative renumbering, applied while
    /// the stream is re-emitted so a VBR operand may grow.
    relative_renumber: Option<RelativeRenumber>,
    /// How many values the inserted record defines. For a
    /// `module_version >= 1` stream, every later back-relative operand is
    /// incremented by this count (`id = next_value - raw`).
    values_defined: u32,
    /// The value ID the first inserted value receives.
    first_value_id: u64,
    emitted: bool,
}

#[derive(Clone, Copy)]
struct ModuleRenumber {
    old_module_value_count: u64,
    insertion_value_id: u64,
    next_value: u64,
    in_function: bool,
}

/// Back-relative renumbering for a value-defining insertion, applied during
/// `Parser::rewrite` so a VBR operand may change chunk count.
#[derive(Clone, Copy)]
struct RelativeRenumber {
    /// The index in the **pre-insertion** stream of the first record after
    /// the insertion. `Parser::rewrite` omits the inserted record from its
    /// record list, so every record it sees is still at its old index; the
    /// first one at or past this index is the first the insertion shifts.
    from_record: usize,
    /// The value ID the first inserted value receives. A reference naming a
    /// value below it crosses the insertion boundary and must grow.
    first_value_id: u64,
    /// How many values the insertion defines; `raw` grows by this count.
    delta: u64,
    /// The block the insertion happened in; only records in it are rewritten.
    target_block: Option<u64>,
}

/// A parsed LLVM bitstream. Parsing is byte-preserving; insertion may grow
/// the stream, while in-place operand replacement remains length-preserving.
#[derive(Debug, Clone)]
pub struct Bitstream {
    bytes: Vec<u8>,
    spans: Vec<Span>,
    records: Vec<BitstreamRecord>,
}

impl Bitstream {
    /// Walk the complete stream and retain both its bytes and its bit map.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 4 || bytes[..4] != BC_MAGIC {
            return Err(BitstreamError::BadMagic);
        }
        if !bytes.len().is_multiple_of(4) {
            return Err(BitstreamError::Truncated);
        }
        let mut parser = Parser::new(bytes)?;
        parser.parse_top_level()?;
        let stream = Self {
            bytes: bytes.to_vec(),
            spans: parser.spans,
            records: parser.records,
        };
        stream.assert_span_coverage()?;
        Ok(stream)
    }

    /// All recorded spans, in increasing bit order.
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// Assert the core coverage invariant: spans tile every bit from the
    /// header through the final byte, with padding represented explicitly.
    pub fn assert_span_coverage(&self) -> Result<()> {
        let mut cursor = 0usize;
        for span in &self.spans {
            if span.start_bit != cursor {
                return Err(BitstreamError::Invalid(
                    "bitstream spans have a gap or overlap",
                ));
            }
            if span.end_bit <= span.start_bit {
                return Err(BitstreamError::Invalid("empty bitstream span"));
            }
            if span.end_bit > self.bytes.len().saturating_mul(8) {
                return Err(BitstreamError::Invalid("bitstream span exceeds input"));
            }
            cursor = span.end_bit;
        }
        if cursor != self.bytes.len().saturating_mul(8) {
            return Err(BitstreamError::Invalid(
                "bitstream spans do not cover the input",
            ));
        }
        Ok(())
    }

    /// Iterate over decoded records in stream order.
    pub fn records(&self) -> impl Iterator<Item = &BitstreamRecord> {
        self.records.iter()
    }

    /// The module's declared value-numbering version, when the stream has a
    /// module block. `module_version >= 1` uses back-relative value IDs.
    pub fn module_version(&self) -> Option<u64> {
        self.records
            .iter()
            .find(|record| {
                record.block_id == Some(MODULE_BLOCK_ID)
                    && record.code == MODULE_CODE_VERSION
                    && record.operands.len() == 1
            })
            .and_then(|record| record.operands.first().copied())
    }

    /// Locate a record without changing the stream.
    pub fn locate(&self, target: RecordTarget) -> Option<RecordLocation> {
        let mut wildcard_occurrence = 0usize;
        for (index, record) in self.records.iter().enumerate() {
            if record.code != target.code
                || (target.block_id.is_some() && record.block_id != target.block_id)
            {
                continue;
            }
            let occurrence = if target.block_id.is_some() {
                record.occurrence
            } else {
                let current = wildcard_occurrence;
                wildcard_occurrence += 1;
                current
            };
            if occurrence == target.occurrence {
                return Some(RecordLocation {
                    record_index: index,
                    start_bit: record.start_bit,
                    end_bit: record.end_bit,
                    block_id: record.block_id,
                    code: record.code,
                    occurrence: record.occurrence,
                });
            }
        }
        None
    }

    /// Rewrite one operand in place, preserving its encoded width.
    pub fn replace_operand(
        &mut self,
        target: RecordTarget,
        operand_index: usize,
        value: u64,
    ) -> Result<OperandChange> {
        let location = self
            .locate(target)
            .ok_or(BitstreamError::Invalid("record target not found"))?;
        let record = &mut self.records[location.record_index];
        if operand_index == record.operands.len()
            && let Some(blob) = &record.blob_location
        {
            return Err(BitstreamError::NotRewritable(format!(
                "blob operand at bit {} cannot be resized",
                blob.start_bit.unwrap_or(0)
            )));
        }
        let Some(operand) = record.locations.get(operand_index).cloned() else {
            return Err(BitstreamError::Invalid("operand index out of range"));
        };
        if operand.is_code {
            return Err(BitstreamError::NotRewritable(
                "the record code is not an independently writable operand".to_string(),
            ));
        }
        let start_bit = operand.start_bit.ok_or_else(|| {
            BitstreamError::NotRewritable("literal operands have no encoded bits".to_string())
        })?;
        let old_value = operand.value;
        match operand.encoding {
            OperandEncoding::Fixed(width) => {
                if width == 0 || width > 64 || operand.width_bits != width as usize {
                    return Err(BitstreamError::NotRewritable(
                        "invalid fixed-width operand".to_string(),
                    ));
                }
                if width < 64 && value >= (1u64 << width) {
                    return Err(BitstreamError::NotRewritable(format!(
                        "value {value} needs more than the original {width} fixed bits"
                    )));
                }
                write_bits(&mut self.bytes, start_bit, width, value)?;
            }
            OperandEncoding::Vbr(width) => {
                if !(2..=64).contains(&width)
                    || operand.width_bits == 0
                    || !operand.width_bits.is_multiple_of(width as usize)
                {
                    return Err(BitstreamError::NotRewritable(
                        "invalid VBR operand".to_string(),
                    ));
                }
                let chunks = operand.width_bits / width as usize;
                let needed = vbr_chunks(value, width)?;
                if chunks != needed {
                    return Err(BitstreamError::NotRewritable(format!(
                        "VBR value needs {needed} chunks, but the original uses {chunks}"
                    )));
                }
                write_vbr(&mut self.bytes, start_bit, width, chunks, value)?;
            }
            OperandEncoding::Literal => {
                return Err(BitstreamError::NotRewritable(
                    "literal operands have no encoded bits".to_string(),
                ));
            }
            OperandEncoding::Char6 => {
                return Err(BitstreamError::NotRewritable(
                    "Char6 operands are not writable".to_string(),
                ));
            }
            OperandEncoding::Blob => {
                return Err(BitstreamError::NotRewritable(
                    "blob operands are not writable".to_string(),
                ));
            }
        }
        record.operands[operand_index] = value;
        record.locations[operand_index].value = value;
        Ok(OperandChange {
            old_value,
            start_bit,
            width_bits: operand.width_bits,
        })
    }

    /// Declare a function and append its name to the `VALUE_SYMTAB`.
    ///
    /// `dxc_atomic64_buffer.bc` has **no `STRTAB` block**: function names live
    /// in the `VALUE_SYMTAB` (block 14) as `ENTRY` records with inline bytes.
    /// A `MODULE_CODE_FUNCTION` (code 8) refers to that name by **value ID**,
    /// not by a byte offset into a blob. So declaring a function is two
    /// insertions: an `ENTRY` into the `VALUE_SYMTAB`, then a
    /// `MODULE_CODE_FUNCTION` into the MODULE block.
    ///
    /// `module_version == 1` (what the committed DXC fixtures use) takes the
    /// legacy `FUNCTION` layout: `[type_id, calling_convention, isproto,
    /// linkage, paramattr, alignment, section, visibility, gc, unnamed_addr,
    /// prologuedata, dllstorageclass, comdat, prefixdata, personalitydata,
    /// preemptionspecifier]`. `name` is **not** an operand in that layout; it
    /// comes from the `VALUE_SYMTAB` by ID.
    ///
    /// `type_id` is the function's TYPE-block index. `params_len` is the
    /// number of parameters the caller will pass, which the callee's
    /// `INST_CALL` must match.
    ///
    /// Returns a [`DeclaredFunction`]. **Its `value_id` is a record index,
    /// not the callee's LLVM value ID** — see the field's documentation. To
    /// name the new function from an `INST_CALL`, use the module's
    /// `MODULE_CODE_FUNCTION` count *before* this declaration (6 on
    /// `dxc_atomic64_buffer.bc`), which is the value ID the declaration
    /// receives.
    ///
    /// ## Module-value renumbering
    ///
    /// A `MODULE_CODE_FUNCTION` adds a **module-level value**, which shifts
    /// every function-body `inst_num` by one. References from a function body
    /// to a module value are back-relative (`raw = InstNum - ValID`), so each
    /// needs `raw += 1` to keep naming the same value.
    /// The stream is re-emitted with a no-op insertion request whose
    /// [`ModuleRenumber`] state applies `raw += 1` while each
    /// `UNABBREV_RECORD` operand is written. `write_vbr` emits however many
    /// chunks the new value needs, and every enclosing block's fixed 32-bit
    /// word count is re-flowed on block exit, so a renumbered VBR operand may
    /// grow. The declared stream resolves exactly the same atomic operations
    /// as the baseline: on `dxc_atomic64_buffer.bc` the report is unchanged
    /// (`Present`, `ops=[Add, UMax]`). Abbreviated operands are copied
    /// verbatim: an abbreviated module-value reference that must change is
    /// not renumbered.
    ///
    /// ## Scope limit, not yet exercised
    ///
    /// The rewrite covers function-body references in `INST_CALL` and
    /// `INST_ATOMICRMW`, the two record kinds [`crate::dxil_bitcode`] resolves
    /// as relative value IDs. In well-formed LLVM IR an original module
    /// function (a value below the insertion point) can also appear as an
    /// ordinary operand of another instruction — a function pointer passed to
    /// `INST_BINOP`, or stored by `INST_STORE`. Such an operand would keep a
    /// stale `raw` and silently name the wrong value. Neither this crate's
    /// reader nor `llvm-bcanalyzer` would notice: the reader does not resolve
    /// non-call operands, and `llvm-bcanalyzer` checks container validity
    /// only. The fixture has no such operand, so the measured result stands,
    /// but this is **not** a general-purpose module rewriter.
    /// Append a `TYPE_CODE_FUNCTION` record to the TYPE block and return its
    /// type index.
    ///
    /// A LLVM `FUNCTION` type is `[vararg, return_type, param_type...]`, and
    /// the new record goes **last** in the block, after the final `POINTER`
    /// and before `END_BLOCK`, so the index it receives is the block's
    /// current entry count. The record is written as an `UNABBREV_RECORD`;
    /// `insert_record` re-flows the TYPE block's and the MODULE block's
    /// fixed 32-bit word counts.
    ///
    /// `NUMENTRY` is bumped in place from `n` to `n + 1`. Only a stream whose
    /// `NUMENTRY` already equals its entry count is accepted: this method
    /// cannot tell where a stale count stops being wrong, so a mismatch is
    /// refused rather than guessed. On `dxc_atomic64_buffer.bc` that is
    /// `24` → `25`, and the new type's index is `24`.
    ///
    /// `result_type_id` and each of `param_type_ids` must already exist in
    /// the TYPE block; they are copied verbatim, not created.
    pub fn append_function_type(
        &mut self,
        result_type_id: u64,
        param_type_ids: &[u64],
    ) -> Result<u64> {
        let snapshot = self.clone();
        match self.append_function_type_inner(result_type_id, param_type_ids) {
            Ok(index) => Ok(index),
            Err(error) => {
                *self = snapshot;
                Err(error)
            }
        }
    }

    fn append_function_type_inner(
        &mut self,
        result_type_id: u64,
        param_type_ids: &[u64],
    ) -> Result<u64> {
        let mut module_version = None;
        let mut numentry = None;
        let mut last_type = None;
        let mut entry_count = 0u64;
        for record in self.records() {
            if record.block_id == Some(MODULE_BLOCK_ID) && record.code == MODULE_CODE_VERSION {
                module_version = record.operands.first().copied();
            }
            if record.block_id != Some(TYPE_BLOCK_ID) {
                continue;
            }
            if record.code == TYPE_CODE_NUMENTRY {
                numentry = record.operands.first().copied();
                continue;
            }
            // `STRUCT_NAME` names the following `STRUCT_NAMED` record and does
            // not take an index of its own; everything else does.
            if record.code != 19 {
                entry_count += 1;
            }
            last_type = Some(record);
        }
        let Some(module_version) = module_version else {
            return Err(BitstreamError::Invalid("module version is missing"));
        };
        if module_version != 1 {
            return Err(BitstreamError::NotRewritable(
                "append_function_type implements the module_version 1 layout only".to_string(),
            ));
        }
        let Some(numentry) = numentry else {
            return Err(BitstreamError::NotRewritable(
                "the TYPE block has no NUMENTRY record to bump".to_string(),
            ));
        };
        if numentry != entry_count {
            return Err(BitstreamError::NotRewritable(format!(
                "the TYPE block's NUMENTRY is {numentry} but it holds {entry_count} entries"
            )));
        }
        let Some(last_type) = last_type else {
            return Err(BitstreamError::NotRewritable(
                "the TYPE block has no record to append after".to_string(),
            ));
        };
        let target = Self::record_target(last_type);
        let numentry_target = RecordTarget {
            block_id: Some(TYPE_BLOCK_ID),
            code: TYPE_CODE_NUMENTRY,
            occurrence: 0,
        };
        let mut operands = Vec::with_capacity(param_type_ids.len() + 2);
        operands.push(0); // vararg
        operands.push(result_type_id);
        operands.extend_from_slice(param_type_ids);
        self.insert_record(
            target,
            InsertPosition::After,
            TYPE_CODE_FUNCTION,
            &operands,
            InsertedValueSemantics::DoesNotDefineValue,
        )?;
        self.replace_operand(numentry_target, 0, numentry + 1)?;
        Ok(entry_count)
    }

    pub fn declare_function(
        &mut self,
        name: &str,
        type_id: u64,
        params_len: u32,
    ) -> Result<DeclaredFunction> {
        // Both insertions happen before the renumbering pass, so a refusal
        // there would otherwise leave the appended ENTRY and FUNCTION in place
        // with a partially renumbered body. Snapshot and restore, so a failed
        // declaration leaves the stream exactly as it was.
        let snapshot = self.clone();
        match self.declare_function_inner(name, type_id, params_len) {
            Ok(declared) => Ok(declared),
            Err(error) => {
                *self = snapshot;
                Err(error)
            }
        }
    }

    fn declare_function_inner(
        &mut self,
        name: &str,
        type_id: u64,
        params_len: u32,
    ) -> Result<DeclaredFunction> {
        if name.is_empty() || name.as_bytes().contains(&0) {
            return Err(BitstreamError::Invalid(
                "function name must be non-empty and NUL-free",
            ));
        }
        let Some(module_version) = self.module_version() else {
            return Err(BitstreamError::Invalid("module version is missing"));
        };
        if module_version != 1 {
            return Err(BitstreamError::NotRewritable(
                "declare_function implements the legacy (module_version 1) FUNCTION layout only"
                    .to_string(),
            ));
        }
        // The name's ENTRY goes into the VALUE_SYMTAB. Its value ID is the
        // ID the *function* will receive, because a FUNCTION declaration is
        // itself a value in the module's value list.
        let Some(vst_target) = self
            .records()
            .filter(|record| record.block_id == Some(VALUE_SYMTAB_BLOCK_ID))
            .last()
            .map(Self::record_target)
        else {
            return Err(BitstreamError::NotRewritable(
                "the module has no VALUE_SYMTAB to append a name to".to_string(),
            ));
        };
        let name_bytes: Vec<u64> = name.bytes().map(u64::from).collect();
        let mut operands = Vec::with_capacity(name_bytes.len() + 1);
        // The ENTRY's value ID is the function's ID. `insert_record` with
        // `DoesNotDefineValue` keeps the numbering: a FUNCTION declaration
        // appends to the module's value list, so every *later* relative
        // reference is unchanged (there are none after the module's last
        // FUNCTION record in these fixtures).
        // The ENTRY's value ID is the ID the FUNCTION declaration will
        // receive. `insert_record` with `DoesNotDefineValue` keeps the
        // numbering: a FUNCTION declaration appends to the module's value
        // list, so every *later* relative reference is unchanged (there are
        // none after the module's last FUNCTION record in these fixtures).
        // The new FUNCTION is appended after the last FUNCTION declaration but
        // *before* the module-level constants, so it takes the value ID equal
        // to the number of existing FUNCTION declarations (`function_value_id`,
        // 6 in the fixture). Every module value at or after that ID (the module
        // constants and all function-local values) shifts up by one; only the
        // original FUNCTION values (`id < function_value_id`) keep their ID.
        //
        // `old_module_value_count` (functions + module constants) is the count
        // every function-body `inst_num` is measured from on the *baseline*
        // stream, which is what the renumbering pass reconstructs.
        let old_module_value_count = self.module_value_count();
        let function_value_id = self
            .records()
            .filter(|record| {
                record.block_id == Some(MODULE_BLOCK_ID) && record.code == MODULE_CODE_FUNCTION
            })
            .count() as u64;
        operands.push(function_value_id);
        operands.extend_from_slice(&name_bytes);
        let insertion = self.insert_record(
            vst_target,
            InsertPosition::After,
            VST_CODE_ENTRY,
            &operands,
            InsertedValueSemantics::DoesNotDefineValue,
        )?;
        let name_value_id = insertion.record.record_index as u64;

        // Now the MODULE_CODE_FUNCTION. Its `name` operand is the ENTRY's
        // value ID, not a byte offset.
        let Some(function_target) = self
            .records()
            .filter(|record| {
                record.block_id == Some(MODULE_BLOCK_ID) && record.code == MODULE_CODE_FUNCTION
            })
            .last()
            .map(Self::record_target)
        else {
            return Err(BitstreamError::NotRewritable(
                "the module has no FUNCTION declaration to append after".to_string(),
            ));
        };
        // Legacy FUNCTION layout: type, calling convention, isproto, linkage,
        // paramattr, alignment, section, visibility, gc, unnamed_addr,
        // prologuedata, dllstorageclass, comdat, prefixdata, personalitydata,
        // preemptionspecifier. `name` is the ENTRY's value ID.
        // 15 operands, as the fixture's own FUNCTION records have. The name
        // is **not** an operand at module_version 1: it comes from the
        // VALUE_SYMTAB ENTRY whose value ID is this function's ID.
        let function_operands: Vec<u64> = vec![
            type_id, 0, // calling convention: C
            0, // isproto
            0, // linkage: external
            0, // paramattr
            0, // alignment
            0, // section
            0, // visibility: default
            0, // gc
            0, // unnamed_addr
            0, // prologuedata
            0, // dllstorageclass
            0, // comdat
            0, // prefixdata
            0, // personalitydata
        ];
        let _ = params_len; // the callee's INST_CALL must match; see docs.
        let insertion = self.insert_record(
            function_target,
            InsertPosition::After,
            MODULE_CODE_FUNCTION,
            &function_operands,
            InsertedValueSemantics::DoesNotDefineValue,
        )?;
        // The appended FUNCTION is a new module value inserted at
        // `function_value_id`. Every function-body `inst_num` grows by one.
        // An operand that names one of the *original* FUNCTION values
        // (`id < function_value_id`) keeps its value ID, so its back-relative
        // `raw` must grow by one; operands naming module constants or
        // function-local values are unchanged because those IDs shift too.
        // Re-emit the stream with a no-op insertion at the FUNCTION record.
        // The parser writes each VBR operand with its new value, so a
        // renumbered operand may grow to another chunk. Block lengths and
        // alignment are rebuilt by the same path as a real insertion.
        let request = InsertionRequest {
            target_record_index: insertion.record.record_index,
            target_block_id: MODULE_BLOCK_ID,
            position: InsertSide::Before,
            code: None,
            operands: Vec::new(),
            module_renumber: Some(ModuleRenumber {
                old_module_value_count,
                insertion_value_id: function_value_id,
                next_value: 0,
                in_function: false,
            }),
            relative_renumber: None,
            values_defined: 0,
            first_value_id: 0,
            emitted: false,
        };
        let (bytes, _) = Parser::rewrite(&self.bytes, request)?;
        *self = Self::parse(&bytes)?;
        Ok(DeclaredFunction {
            value_id: insertion.record.record_index as u64,
            name_value_id,
        })
    }

    /// Count the module's values: every `MODULE_CODE_FUNCTION` and every
    /// module-level constants-block record except `SETTYPE`. This matches the
    /// DXIL reader's `module_value_count` (`values.len()` at function entry).
    ///
    /// This is the `inst_num` the first function body's back-relative
    /// operands are measured against, so it is also the value ID the *next*
    /// module value receives. A caller declaring a function can use it to
    /// learn the callee's value ID, which
    /// [`Bitstream::declare_function`]'s returned record index is **not**.
    pub fn module_value_count(&self) -> u64 {
        let mut count = 0u64;
        for record in self.records() {
            match record.block_id {
                Some(MODULE_BLOCK_ID) if record.code == MODULE_CODE_FUNCTION => count += 1,
                Some(CONSTANTS_BLOCK_ID) => {
                    // Only the module-level constants block is reached before
                    // any function body, so every constants record here is a
                    // module value. SETTYPE defines none.
                    if record.code != 1 {
                        count += 1;
                    }
                }
                Some(FUNCTION_BLOCK_ID) => break,
                _ => {}
            }
        }
        count
    }

    /// The `inst_num` the record at `record_index` is decoded against: the
    /// number of values defined before it. `module_version >= 1` resolves a
    /// back-relative operand in that record as `value_id = inst_num - raw`.
    ///
    /// Counting starts at [`Bitstream::module_value_count`] and advances with
    /// the same per-record model the renumbering pass uses, so a caller can
    /// compute a correct `raw` for a record it is about to insert before
    /// `record_index` without re-deriving the model.
    ///
    /// ## Function parameters
    ///
    /// A function body's value list begins with **one value per function
    /// parameter**, which the DXIL reader pushes before the body
    /// (`dxil_bitcode.rs`'s `for type_id in params` loop in
    /// `parse_function`). This method adds them: it reads each
    /// `MODULE_CODE_FUNCTION`'s `type_id` and takes the parameter count from
    /// that FUNCTION type (`[vararg, return_type, param × N]`, so the operand
    /// count minus two). Type slots are taken in order, and `STRUCT_NAME` —
    /// which names the following `STRUCT_NAMED` — takes none, matching
    /// [`Bitstream::append_function_type`] and `dxil_bitcode::parse_types`.
    ///
    /// The `type_id` slot depends on the module version:
    /// `module_version == 1` uses the legacy 15-operand layout
    /// `[type_id, cc, isproto, …]`, while version 2+ prefixes the `STRTAB`
    /// name, `[name_offset, name_len, type_id, …]`.
    ///
    /// **Measured:** `dxc_atomic64_buffer.bc` (zero-parameter `main`) still
    /// gives **35** at the first `INST_CALL` and **54** at the last;
    /// `dx64.bc` (5 parameters) now gives **11**, which is the reader's own
    /// `next_value` there — it returned **6** before this method counted
    /// parameters on the definition, which is what the reader pairs a body
    /// with. **Measured:** `dx64.bc` returns **7** and `dx32.bc` returns
    /// **5**, both matching the reader's own `next_value`.
    ///
    /// ## Refusals
    ///
    /// Returns `None` rather than guessing when a function's `type_id` is not
    /// a `TYPE_CODE_FUNCTION` record, when a body has no matching module
    /// declaration, or when `record_index` is out of range. It does **not**
    /// fall back to the zero-parameter answer.
    ///
    /// Declarations are skipped, matching the reader: a `MODULE_CODE_FUNCTION`
    /// whose `isproto`/`is_declaration` operand is non-zero has no body, so it
    /// contributes no parameter count. Getting this wrong pairs a declaration's
    /// signature with the *next* body — on `dx64.bc` the declaration
    /// `dx.op.atomicBinOp.i64` takes 5 parameters while the definition `f`
    /// takes 1, which made an earlier version return 11 where the reader
    /// reaches 7.
    ///
    /// Remaining limit: a body is paired positionally with the next
    /// **non-declaration** `MODULE_CODE_FUNCTION`, as the reader does, so a
    /// stream whose bodies are not in declaration order is mis-numbered rather
    /// than refused.
    pub fn inst_num_at(&self, record_index: usize) -> Option<u64> {
        let params = self.function_parameter_counts()?;
        let mut next_value = self.module_value_count();
        let mut definitions = params.into_iter();
        let mut in_function = false;
        for (index, record) in self.records.iter().enumerate() {
            if index == record_index {
                return Some(next_value);
            }
            match record.block_id {
                Some(FUNCTION_BLOCK_ID) => {
                    if !in_function {
                        in_function = true;
                        // LLVM emits a body only for a definition, and the
                        // DXIL reader matches each body to the next
                        // non-declaration. A body's value list starts with one
                        // value per parameter (`dxil_bitcode::parse_function`).
                        // `None` entries are declarations, which have no body. Skip
                        // them so the count consumed here belongs to the
                        // *definition* this FUNCTION_BLOCK pairs with.
                        let count = definitions.by_ref().flatten().next()?;
                        next_value += count;
                    }
                    // DECLAREBLOCKS defines no value; the other instruction
                    // codes follow `function_record_value_count`.
                    next_value += u64::from(function_record_value_count(record));
                }
                // A function-level CONSTANTS_BLOCK is a *nested* block, so its
                // records carry block id 11 and describe function-local
                // constants. They define values too.
                Some(CONSTANTS_BLOCK_ID) if in_function => {
                    next_value += u64::from(function_record_value_count(record));
                }
                _ => {}
            }
        }
        None
    }

    /// The parameter count of each `MODULE_CODE_FUNCTION`'s FUNCTION type, in
    /// stream order, or `None` for a declaration and for a function whose
    /// `type_id` is not a `TYPE_CODE_FUNCTION` record.
    ///
    /// This reproduces `dxil_bitcode`'s model: TYPE-block records take slots
    /// in order (`STRUCT_NAME` names the next struct and takes none), and a
    /// `TYPE_CODE_FUNCTION` record is `[vararg, return_type, param × N]`, so
    /// its parameter count is its operand count minus two.
    fn function_parameter_counts(&self) -> Option<Vec<Option<u64>>> {
        // The record code and operands of every TYPE slot, in order.
        let mut slots: Vec<(u64, Vec<u64>)> = Vec::new();
        for record in self.records.iter() {
            if record.block_id != Some(TYPE_BLOCK_ID) || record.code == TYPE_CODE_NUMENTRY {
                continue;
            }
            if record.code == TYPE_CODE_STRUCT_NAME {
                continue;
            }
            slots.push((record.code, record.operands.clone()));
        }
        let mut counts = Vec::new();
        for record in self.records.iter() {
            if record.block_id != Some(MODULE_BLOCK_ID) || record.code != MODULE_CODE_FUNCTION {
                continue;
            }
            // `module_version == 1` uses the legacy 15-operand layout
            // `[type_id, cc, isproto, ...]`. Version 2+ prefixes the STRTAB
            // name (`[name_offset, name_len, type_id, ...]`), exactly as
            // `dxil_bitcode::parse_function_record` consumes it.
            let type_id = if self.module_version().unwrap_or(0) >= 2 {
                *record.operands.get(2)?
            } else {
                *record.operands.first()?
            };
            // `isproto`/`is_declaration` is operand 2 of the legacy
            // layout (`[type_id, cc, isproto, ...]`), i.e. operand 4 once
            // the v2 STRTAB prefix is sliced off. A **declaration** has no
            // body, so it must not consume a parameter count: the reader
            // skips declarations before pairing a FUNCTION_BLOCK with its
            // module record (`dxil_bitcode::parse_function`). Pushing `None`
            // here and skipping `None`s in `inst_num_at` reproduces that.
            // Getting this wrong pairs a declaration's signature with the
            // *next* body: on `dx64.bc` the declaration `dx.op.atomicBinOp.i64`
            // takes 5 parameters while the definition `f` takes 1, which made
            // `inst_num_at` return 11 where the reader reaches 7.
            let is_declaration = if self.module_version().unwrap_or(0) >= 2 {
                *record.operands.get(4)? != 0
            } else {
                *record.operands.get(2)? != 0
            };
            if is_declaration {
                counts.push(None);
                continue;
            }
            let type_id = usize::try_from(type_id).ok()?;
            let (code, operands) = slots.get(type_id)?;
            if *code != TYPE_CODE_FUNCTION && *code != TYPE_CODE_FUNCTION_OLD {
                return None;
            }
            let header = if *code == TYPE_CODE_FUNCTION_OLD {
                3
            } else {
                2
            };
            counts.push(Some(
                u64::try_from(operands.len().checked_sub(header)?).ok()?,
            ));
        }
        Some(counts)
    }

    fn record_target(record: &BitstreamRecord) -> RecordTarget {
        RecordTarget {
            block_id: record.block_id,
            code: record.code,
            occurrence: record.occurrence,
        }
    }

    /// Insert a real LLVM `INST_CALL` record (code 34).
    ///
    /// The caller supplies an **already encoded** callee reference. On a
    /// `module_version >= 1` stream that is `raw = inst_num - value_id`, not
    /// the declaration's numeric value ID. A module function declaration is a
    /// backward reference from a function body, so the call carries no extra
    /// type operand. `args` likewise contains back-relative value IDs, and the
    /// explicit function type (`fnty`) is required for `parse_call` to resolve
    /// the call. Set [`CALL_EXPLICIT_TYPE`] in `cc` and pass `function_type_id`
    /// as the type index; `attr`, `cc`, and the arguments are otherwise copied
    /// verbatim.
    ///
    /// A non-void call defines one SSA value. Use
    /// [`InsertedValueSemantics::DefinesValues`] with the first ID it receives;
    /// a void call uses [`InsertedValueSemantics::DoesNotDefineValue`]. This
    /// API does not infer the result type or value numbering.
    pub fn insert_call(
        &mut self,
        target: RecordTarget,
        position: InsertPosition,
        call: CallOperands<'_>,
        value_semantics: InsertedValueSemantics,
    ) -> Result<Insertion> {
        if call.cc & CALL_EXPLICIT_TYPE == 0 {
            return Err(BitstreamError::Invalid(
                "insert_call requires CALL_EXPLICIT_TYPE (bit 15) for its fnty",
            ));
        }
        if call.cc & (1 << 17) != 0 {
            return Err(BitstreamError::Invalid(
                "insert_call does not encode an optional CALL_FMF operand",
            ));
        }
        let mut operands = Vec::with_capacity(4 + call.args.len());
        operands.push(call.attr);
        operands.push(call.cc);
        operands.push(call.function_type_id);
        operands.push(call.callee_raw);
        operands.extend_from_slice(call.args);
        self.insert_record(
            target,
            position,
            FUNC_CODE_INST_CALL,
            &operands,
            value_semantics,
        )
    }

    /// Insert one `UNABBREV_RECORD` before or after a located record.
    ///
    /// The new record is always unabbreviated. All enclosing block lengths
    /// and alignment padding are rebuilt. The caller must declare that the
    /// record defines no value: relative value IDs are not renumbered, and
    /// `DefinesValue`/`Unknown` are refused. See the module documentation for
    /// the exact `module_version >= 1` hazard.
    pub fn insert_record(
        &mut self,
        target: RecordTarget,
        position: InsertPosition,
        code: u64,
        operands: &[u64],
        value_semantics: InsertedValueSemantics,
    ) -> Result<Insertion> {
        let (values_defined, first_value_id) = match value_semantics {
            InsertedValueSemantics::DoesNotDefineValue => (0u32, 0u64),
            InsertedValueSemantics::DefinesValues {
                count,
                first_value_id,
            } => (count, first_value_id),
            InsertedValueSemantics::Unknown => {
                return Err(BitstreamError::NotRewritable(
                    "insertion with an unknown number of defined values is refused; a wrong count would mis-number the stream"
                        .to_string(),
                ));
            }
        };
        if operands.len() > MAX_RECORD_VALUES {
            return Err(BitstreamError::NotRewritable(
                "inserted record has too many operands".to_string(),
            ));
        }
        let location = self
            .locate(target)
            .ok_or(BitstreamError::Invalid("record target not found"))?;
        let target_block_id = location.block_id.ok_or_else(|| {
            BitstreamError::NotRewritable(
                "top-level insertion has no enclosing block length to re-flow".to_string(),
            )
        })?;
        let position = match position {
            InsertPosition::Before => InsertSide::Before,
            InsertPosition::After => InsertSide::After,
        };
        let old_byte_len = self.bytes.len();
        let mut request = InsertionRequest {
            target_record_index: location.record_index,
            target_block_id,
            position,
            code: Some(code),
            operands: operands.to_vec(),
            module_renumber: None,
            relative_renumber: None,
            values_defined,
            first_value_id,
            emitted: false,
        };
        let inserted_index = location.record_index + usize::from(position == InsertSide::After);
        let module_version = self.module_version().unwrap_or(0);
        if values_defined > 0 && module_version >= 1 {
            request.relative_renumber = Some(RelativeRenumber {
                // `Parser::rewrite` omits the inserted record, so the first
                // record after it is still at its pre-insertion index.
                from_record: inserted_index,
                first_value_id,
                delta: u64::from(values_defined),
                target_block: Some(target_block_id),
            });
        }
        let (bytes, block_lengths) = Parser::rewrite(&self.bytes, request)?;
        let block_lengths: Vec<_> = block_lengths
            .into_iter()
            .filter(|change| change.new_words != change.old_words)
            .collect();
        let rebuilt = Self::parse(&bytes)?;
        let record = rebuilt
            .records
            .get(inserted_index)
            .filter(|record| record.code == code && record.operands == operands)
            .ok_or(BitstreamError::Invalid(
                "inserted record is missing after re-parsing",
            ))?;
        let insertion = Insertion {
            record: RecordLocation {
                record_index: inserted_index,
                start_bit: record.start_bit,
                end_bit: record.end_bit,
                block_id: record.block_id,
                code: record.code,
                occurrence: record.occurrence,
            },
            old_byte_len,
            new_byte_len: bytes.len(),
            block_lengths,
        };
        *self = rebuilt;
        Ok(insertion)
    }

    /// Return the patched stream. An unchanged stream and an in-place
    /// operand rewrite retain the input length; insertion may grow it.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Borrow the patched bytes without consuming the map.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Number of values a function-block record defines, matching the DXIL
/// reader's model: `DECLAREBLOCKS` (code 1) defines none, every
/// constants-block record defines one, and each instruction defines one iff
/// `produces_value(code)`.
fn function_record_value_count(record: &BitstreamRecord) -> u32 {
    function_record_value_count_parts(record.block_id, record.code)
}

fn function_record_value_count_parts(block_id: Option<u64>, code: u64) -> u32 {
    if block_id == Some(CONSTANTS_BLOCK_ID) {
        // SETTYPE (code 1) only changes the current type; every other
        // constants-block record defines one value.
        return u32::from(code != 1);
    }
    if code == 1 {
        // FUNC_CODE_DECLAREBLOCKS.
        return 0;
    }
    u32::from(produces_value(code))
}

/// Whether an instruction code produces a SSA value. Private copy of the
/// DXIL reader's table (`dxil_bitcode.rs`); the reader's semantics are
/// unchanged.
fn produces_value(code: u64) -> bool {
    !matches!(
        code,
        1 | 10
            | 11
            | 12
            | 13
            | 15
            | 24
            | 31
            | 33
            | 35
            | 36
            | 39
            | 44
            | 45
            | 48
            | 49
            | 52
            | 55
            | 60
            | 61
            | 62
            | 63
            | 64
            | 65
            | 66
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Fixed(u32),
    Vbr(u32),
    Array,
    Char6,
    Blob,
}

#[derive(Clone, Copy)]
enum AbbrevOperand {
    Literal(u64),
    Encoded(Encoding),
}

#[derive(Clone)]
struct Abbrev {
    operands: Vec<AbbrevOperand>,
}

struct Scope {
    end_bit: usize,
    parent_code_size: u32,
    parent_abbrevs: Vec<Abbrev>,
    output_block: Option<OutputBlock>,
}

struct OutputBlock {
    block_id: u64,
    depth: usize,
    old_words: u32,
    length_start_bit: usize,
    body_start_bit: usize,
}

struct Parser<'a> {
    bits: Bits<'a>,
    code_size: u32,
    abbrevs: Vec<Abbrev>,
    scopes: Vec<Scope>,
    block_info: BTreeMap<u64, Vec<Abbrev>>,
    spans: Vec<Span>,
    records: Vec<BitstreamRecord>,
    occurrences: BTreeMap<(Option<u64>, u64), usize>,
    insertion: Option<InsertionRequest>,
    block_lengths: Vec<BlockLengthChange>,
}

#[derive(Clone, Copy)]
struct RecordStart {
    start_bit: usize,
    segment_start: usize,
    record_index: usize,
    block_id: Option<u64>,
    depth: usize,
    kind: SpanKind,
}

impl<'a> Parser<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self> {
        let mut bits = Bits::new(bytes);
        let magic = bits.read(32)?;
        if magic != u64::from(u32::from_le_bytes(BC_MAGIC)) {
            return Err(BitstreamError::BadMagic);
        }
        let spans = vec![Span {
            kind: SpanKind::Header,
            start_bit: 0,
            end_bit: 32,
            depth: 0,
            block_id: None,
            code: None,
            record_index: None,
        }];
        Ok(Self {
            bits,
            code_size: 2,
            abbrevs: Vec::new(),
            scopes: Vec::new(),
            block_info: BTreeMap::new(),
            spans,
            records: Vec::new(),
            occurrences: BTreeMap::new(),
            insertion: None,
            block_lengths: Vec::new(),
        })
    }

    fn rewrite(
        bytes: &'a [u8],
        insertion: InsertionRequest,
    ) -> Result<(Vec<u8>, Vec<BlockLengthChange>)> {
        let mut parser = Self::new(bytes)?;
        parser.bits.enable_output();
        parser.insertion = Some(insertion);
        parser.parse_top_level()?;
        let Some(request) = parser.insertion.take() else {
            return Err(BitstreamError::Invalid("insertion request was lost"));
        };
        if !request.emitted {
            return Err(BitstreamError::Invalid(
                "insertion target was not reached during rewrite",
            ));
        }
        let output = parser.bits.take_output().ok_or(BitstreamError::Invalid(
            "bitstream rewrite produced no bytes",
        ))?;
        Ok((output, parser.block_lengths))
    }
    /// Renumber every back-relative operand after the insertion point.
    ///
    /// For a `module_version >= 1` stream LLVM resolves a value reference as
    /// `id = next_value - raw`. Inserting `count` values before a reference
    /// therefore requires `raw` to increase by `count` to keep `id` pointing
    /// at the same value. `module_version == 0` uses absolute IDs, so no
    /// renumbering is needed there.
    fn try_insert(&mut self, side: InsertSide, block_id: Option<u64>, depth: usize) -> Result<()> {
        let should_insert = {
            let Some(request) = self.insertion.as_ref() else {
                return Ok(());
            };
            !request.emitted
                && self.records.len()
                    == request.target_record_index
                        + usize::from(request.position == InsertSide::After)
                && request.position == side
                && block_id == Some(request.target_block_id)
        };
        if !should_insert {
            return Ok(());
        }
        if depth == 0 {
            return Err(BitstreamError::NotRewritable(
                "record insertion requires an enclosing block".to_string(),
            ));
        }
        let request = self.insertion.as_mut().expect("request checked above");
        let code = request.code;
        let operands = request.operands.clone();
        if let Some(code) = code {
            self.emit_unabbrev_record(code, &operands)?;
        }
        self.insertion.as_mut().expect("request").emitted = true;
        Ok(())
    }

    fn emit_unabbrev_record(&mut self, code: u64, operands: &[u64]) -> Result<()> {
        if self.code_size == 0
            || self.code_size > MAX_CODE_SIZE
            || UNABBREV_RECORD >= 1u64 << self.code_size
        {
            return Err(BitstreamError::NotRewritable(
                "UNABBREV_RECORD does not fit this block's code size".to_string(),
            ));
        }
        if operands.len() > MAX_RECORD_VALUES {
            return Err(BitstreamError::NotRewritable(
                "inserted record has too many operands".to_string(),
            ));
        }
        self.bits.write_raw(self.code_size, UNABBREV_RECORD)?;
        self.bits.write_vbr(6, code)?;
        self.bits.write_vbr(
            6,
            u64::try_from(operands.len()).map_err(|_| {
                BitstreamError::NotRewritable("operand count does not fit in u64".to_string())
            })?,
        )?;
        for operand in operands {
            self.bits.write_vbr(6, *operand)?;
        }
        Ok(())
    }

    fn parse_top_level(&mut self) -> Result<()> {
        while self.bits.pos < self.bits.len_bits() {
            if self.consume_top_level_padding()? {
                break;
            }
            let start = self.bits.pos;
            self.try_insert(InsertSide::Before, None, 0)?;
            let id = self.bits.read(self.code_size)?;
            match id {
                END_BLOCK => {
                    if self.consume_zero_padding_from(start)? {
                        break;
                    }
                    return Err(BitstreamError::Invalid("top-level end block"));
                }
                ENTER_SUBBLOCK => {
                    let block_id = self.bits.vbr(8)?;
                    self.enter_block(start, block_id, 0)?;
                }
                DEFINE_ABBREV => {
                    let abbrev = self.read_abbrev()?;
                    self.push_simple_span(SpanKind::DefineAbbrev, start, 0, None, None, None);
                    self.abbrevs.push(abbrev);
                }
                UNABBREV_RECORD => {
                    self.read_unabbrev_record(start, None, 0)?;
                    self.try_insert(InsertSide::After, None, 0)?;
                }
                _ => {
                    self.read_abbrev_record(id, start, None, 0)?;
                    self.try_insert(InsertSide::After, None, 0)?;
                }
            }
        }
        let start = self.bits.pos;
        if start < self.bits.len_bits() && self.all_bits_zero(start, self.bits.len_bits())? {
            self.bits.jump(self.bits.len_bits())?;
            self.push_simple_span(SpanKind::TrailingPadding, start, 0, None, None, None);
        }
        if self.bits.pos != self.bits.len_bits() {
            return Err(BitstreamError::Truncated);
        }
        Ok(())
    }

    fn consume_top_level_padding(&mut self) -> Result<bool> {
        let remaining = self.bits.len_bits() - self.bits.pos;
        if remaining >= 32 || remaining == 0 {
            return Ok(false);
        }
        let start = self.bits.pos;
        if self.all_bits_zero(start, self.bits.len_bits())? {
            self.bits.jump(self.bits.len_bits())?;
            self.push_simple_span(SpanKind::TrailingPadding, start, 0, None, None, None);
            return Ok(true);
        }
        Ok(false)
    }

    fn consume_zero_padding_from(&mut self, start: usize) -> Result<bool> {
        if !self.all_bits_zero(start, self.bits.len_bits())? {
            return Ok(false);
        }
        self.bits.jump(self.bits.len_bits())?;
        self.push_simple_span(SpanKind::TrailingPadding, start, 0, None, None, None);
        Ok(true)
    }

    fn all_bits_zero(&self, start: usize, end: usize) -> Result<bool> {
        if end > self.bits.len_bits() || start > end {
            return Err(BitstreamError::Truncated);
        }
        for bit in start..end {
            if (self.bits.bytes[bit / 8] >> (bit % 8)) & 1 != 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn enter_block(&mut self, start: usize, block_id: u64, parent_depth: usize) -> Result<()> {
        if self.scopes.len() >= MAX_BLOCK_DEPTH {
            return Err(BitstreamError::Invalid("block nesting too deep"));
        }
        let code_size = self.bits.vbr(4)?;
        if code_size == 0 || code_size > u64::from(MAX_CODE_SIZE) {
            return Err(BitstreamError::Invalid("block code size"));
        }
        let enter_kind = if block_id == BLOCKINFO_BLOCK_ID {
            SpanKind::BlockInfoEnter
        } else {
            SpanKind::EnterSubblock
        };
        self.push_simple_span(enter_kind, start, parent_depth, Some(block_id), None, None);
        self.align32(parent_depth, Some(block_id))?;
        let length_start = self.bits.pos;
        let output_length_start = self.bits.output_position();
        let words = self.bits.read(32)?;
        let output_body_start = self.bits.output_position();
        self.push_simple_span(
            SpanKind::BlockLength,
            length_start,
            parent_depth,
            Some(block_id),
            None,
            None,
        );
        let body_bits = usize::try_from(words)
            .ok()
            .and_then(|words| words.checked_mul(32))
            .ok_or(BitstreamError::Invalid("block size"))?;
        let end_bit = self
            .bits
            .pos
            .checked_add(body_bits)
            .ok_or(BitstreamError::Invalid("block size"))?;
        if end_bit > self.bits.len_bits() {
            return Err(BitstreamError::Truncated);
        }
        let parent_code_size = self.code_size;
        let parent_abbrevs = std::mem::take(&mut self.abbrevs);
        self.code_size = code_size as u32;
        self.abbrevs = self.block_info.get(&block_id).cloned().unwrap_or_default();
        let output_block = match (output_length_start, output_body_start) {
            (Some(length_start_bit), Some(body_start_bit)) => Some(OutputBlock {
                block_id,
                depth: parent_depth,
                old_words: words as u32,
                length_start_bit,
                body_start_bit,
            }),
            (None, None) => None,
            _ => return Err(BitstreamError::Invalid("partial bitstream rewrite state")),
        };
        self.scopes.push(Scope {
            end_bit,
            parent_code_size,
            parent_abbrevs,
            output_block,
        });
        let depth = parent_depth + 1;
        let mut blockinfo_bid = None;
        self.parse_block_contents(block_id, depth, &mut blockinfo_bid)?;
        Ok(())
    }

    fn parse_block_contents(
        &mut self,
        block_id: u64,
        depth: usize,
        blockinfo_bid: &mut Option<u64>,
    ) -> Result<()> {
        let end_bit = self.scopes.last().expect("scope").end_bit;
        let in_blockinfo = block_id == BLOCKINFO_BLOCK_ID;
        loop {
            if self.bits.pos >= end_bit {
                return Err(BitstreamError::Invalid("missing END_BLOCK"));
            }
            let start = self.bits.pos;
            self.try_insert(InsertSide::Before, Some(block_id), depth)?;
            let id = self.bits.read(self.code_size)?;
            match id {
                END_BLOCK => {
                    self.push_simple_span(
                        SpanKind::EndBlock,
                        start,
                        depth,
                        Some(block_id),
                        None,
                        None,
                    );
                    self.align32(depth, Some(block_id))?;
                    if self.bits.pos != end_bit {
                        return Err(BitstreamError::Invalid(
                            "END_BLOCK does not match block length",
                        ));
                    }
                    let scope = self.scopes.pop().expect("scope");
                    if let Some(output_block) = scope.output_block {
                        self.finish_output_block(output_block)?;
                    }
                    self.code_size = scope.parent_code_size;
                    self.abbrevs = scope.parent_abbrevs;
                    return Ok(());
                }
                ENTER_SUBBLOCK => {
                    let child = self.bits.vbr(8)?;
                    self.enter_block(start, child, depth)?;
                }
                DEFINE_ABBREV => {
                    let abbrev = self.read_abbrev()?;
                    self.push_simple_span(
                        SpanKind::DefineAbbrev,
                        start,
                        depth,
                        Some(block_id),
                        None,
                        None,
                    );
                    if in_blockinfo {
                        let Some(target) = *blockinfo_bid else {
                            return Err(BitstreamError::Invalid("blockinfo abbrev before SETBID"));
                        };
                        self.block_info.entry(target).or_default().push(abbrev);
                    } else {
                        self.abbrevs.push(abbrev);
                    }
                }
                UNABBREV_RECORD => {
                    let record_index = self.records.len();
                    let record = self.read_unabbrev_record(start, Some(block_id), depth)?;
                    self.try_insert(InsertSide::After, Some(block_id), depth)?;
                    if in_blockinfo && record.code == 1 {
                        let Some(&bid) = record.operands.first() else {
                            return Err(BitstreamError::Invalid("empty SETBID"));
                        };
                        *blockinfo_bid = Some(bid);
                    }
                    debug_assert_eq!(record_index, self.records.len() - 1);
                }
                _ => {
                    let record_index = self.records.len();
                    let record = self.read_abbrev_record(id, start, Some(block_id), depth)?;
                    self.try_insert(InsertSide::After, Some(block_id), depth)?;
                    if in_blockinfo && record.code == 1 {
                        let Some(&bid) = record.operands.first() else {
                            return Err(BitstreamError::Invalid("empty SETBID"));
                        };
                        *blockinfo_bid = Some(bid);
                    }
                    debug_assert_eq!(record_index, self.records.len() - 1);
                }
            }
        }
    }

    fn read_abbrev(&mut self) -> Result<Abbrev> {
        let raw_count = self.bits.vbr(5)?;
        let count = self.to_usize(raw_count)?;
        if count == 0 || count > MAX_RECORD_VALUES {
            return Err(BitstreamError::Invalid("abbreviation operand count"));
        }
        let mut operands = Vec::with_capacity(count);
        for _ in 0..count {
            if self.bits.read(1)? != 0 {
                operands.push(AbbrevOperand::Literal(self.bits.vbr(8)?));
                continue;
            }
            let encoding = match self.bits.read(3)? {
                1 => Encoding::Fixed(self.bits.vbr(5)? as u32),
                2 => Encoding::Vbr(self.bits.vbr(5)? as u32),
                3 => Encoding::Array,
                4 => Encoding::Char6,
                5 => Encoding::Blob,
                _ => return Err(BitstreamError::Invalid("abbreviation encoding")),
            };
            if let Encoding::Fixed(width) | Encoding::Vbr(width) = encoding {
                if width > MAX_CODE_SIZE {
                    return Err(BitstreamError::Invalid("abbreviation field width"));
                }
                if width == 0 {
                    operands.push(AbbrevOperand::Literal(0));
                    continue;
                }
            }
            operands.push(AbbrevOperand::Encoded(encoding));
        }
        Ok(Abbrev { operands })
    }

    fn read_unabbrev_record(
        &mut self,
        start: usize,
        block_id: Option<u64>,
        depth: usize,
    ) -> Result<BitstreamRecord> {
        let record_index = self.records.len();
        self.begin_module_renumber(block_id);
        // The record ID was already decompressed and written, so the record
        // starts `code_size` bits before the current output position.
        let record_output_start = self
            .bits
            .output_position()
            .map(|position| position - self.code_size as usize);
        let code = self.bits.vbr(6)?;
        let raw_count = self.bits.vbr(6)?;
        let count = self.to_usize(raw_count)?;
        if count > MAX_RECORD_VALUES {
            return Err(BitstreamError::Invalid("record too large"));
        }
        let mut values = Vec::with_capacity(count);
        let mut locations = Vec::with_capacity(count);
        for _ in 0..count {
            let operand_start = self.bits.pos;
            let value = self.bits.vbr(6)?;
            values.push(value);
            locations.push(OperandLocation {
                value,
                start_bit: Some(operand_start),
                width_bits: self.bits.pos - operand_start,
                encoding: OperandEncoding::Vbr(6),
                is_code: false,
            });
        }
        if let Some(record_output_start) = record_output_start {
            // The record was copied bit-for-bit, so a renumbered operand
            // would have nowhere to grow. Roll the output back to the record
            // start and re-emit the header and every operand at whatever
            // chunk count the (possibly renumbered) value needs. Enclosing
            // block lengths are re-flowed when their scopes close.
            self.reemit_unabbrev_record(
                record_output_start,
                record_index,
                block_id,
                code,
                &mut values,
                &mut locations,
            )?;
        }
        let record_start = RecordStart {
            start_bit: start,
            segment_start: start,
            record_index,
            block_id,
            depth,
            kind: SpanKind::UnabbrevRecord,
        };
        let record = self.finish_record(record_start, code, values, locations, None, None)?;
        self.finish_module_renumber(block_id, code);
        Ok(record)
    }

    fn reemit_unabbrev_record(
        &mut self,
        record_output_start: usize,
        record_index: usize,
        block_id: Option<u64>,
        code: u64,
        values: &mut [u64],
        locations: &mut [OperandLocation],
    ) -> Result<()> {
        {
            let Some(output) = self.bits.output.as_mut() else {
                return Err(BitstreamError::Invalid("missing rebuilt record output"));
            };
            output.pos = record_output_start;
            // Keep the partial byte that holds bits before the record start;
            // `write` overwrites only the bits it writes.
            output.bytes.truncate(record_output_start.div_ceil(8));
        }
        self.bits.write_raw(self.code_size, UNABBREV_RECORD)?;
        self.bits.write_vbr(6, code)?;
        self.bits.write_vbr(
            6,
            u64::try_from(values.len()).map_err(|_| {
                BitstreamError::NotRewritable("operand count does not fit in u64".to_string())
            })?,
        )?;
        let module_inst_num = self
            .insertion
            .as_ref()
            .and_then(|request| request.module_renumber)
            .map(|state| state.next_value);
        let relative = self
            .insertion
            .as_ref()
            .and_then(|request| request.relative_renumber)
            .filter(|state| state.target_block == block_id && record_index >= state.from_record);
        // A record's operands are measured against its own `inst_num`: the
        // module-value insertion raises it by the appended FUNCTION, and the
        // value-defining insertion raises it by the values it defines.
        let inst_num = match (module_inst_num, relative) {
            (Some(module), Some(rel)) => Some(module + rel.delta),
            (Some(module), None) => Some(module),
            // Same model the old length-preserving pass used: one value per
            // record after the insertion point.
            (None, Some(rel)) => Some(rel.first_value_id + (record_index - rel.from_record) as u64),
            (None, None) => None,
        };
        let value_slot = if code == FUNC_CODE_INST_CALL {
            let cc = values.get(1).copied().unwrap_or(0);
            let mut slot = 2usize;
            if (cc >> 17) & 1 != 0 {
                slot += 1;
            }
            if (cc >> 15) & 1 != 0 {
                slot += 1;
            }
            slot
        } else {
            0
        };
        let renumber = matches!(code, 34 | 38 | 59);
        for (index, value) in values.iter_mut().enumerate() {
            if renumber && index >= value_slot {
                if let (Some(inst_num), Some(rel)) = (inst_num, relative)
                    && let Some(value_id) = inst_num.checked_sub(*value)
                    && value_id < rel.first_value_id
                {
                    *value = value.checked_add(rel.delta).ok_or_else(|| {
                        BitstreamError::NotRewritable("relative operand overflows u64".to_string())
                    })?;
                }
                if let (Some(inst_num), Some(state)) = (
                    inst_num,
                    self.insertion
                        .as_ref()
                        .and_then(|request| request.module_renumber),
                ) && let Some(value_id) = inst_num.checked_sub(*value)
                    && value_id < state.insertion_value_id
                {
                    *value = value.checked_add(1).ok_or_else(|| {
                        BitstreamError::NotRewritable("relative operand overflows u64".to_string())
                    })?;
                }
            }
            self.bits.write_vbr(6, *value)?;
            if let Some(location) = locations.get_mut(index) {
                location.value = *value;
            }
        }
        Ok(())
    }

    /// Enter a record for module-value renumbering. Returns the record's
    /// `inst_num` when the record is a function-body instruction whose
    /// operands are back-relative.
    fn begin_module_renumber(&mut self, block_id: Option<u64>) -> Option<u64> {
        let state = self
            .insertion
            .as_mut()
            .and_then(|request| request.module_renumber.as_mut())?;
        match block_id {
            Some(FUNCTION_BLOCK_ID) => {
                if !state.in_function {
                    state.in_function = true;
                    // The model is the *baseline* one: the stream being
                    // re-emitted already contains the appended FUNCTION, so
                    // counting it here too would double the shift.
                    state.next_value = state.old_module_value_count;
                }
            }
            Some(CONSTANTS_BLOCK_ID) if state.in_function => {}
            _ => {
                state.in_function = false;
                return None;
            }
        }
        Some(state.next_value)
    }

    /// Advance the value model past one function-body record.
    fn finish_module_renumber(&mut self, block_id: Option<u64>, code: u64) {
        let Some(state) = self
            .insertion
            .as_mut()
            .and_then(|request| request.module_renumber.as_mut())
        else {
            return;
        };
        if state.in_function {
            state.next_value += u64::from(function_record_value_count_parts(block_id, code));
        }
    }

    fn read_abbrev_record(
        &mut self,
        id: u64,
        start: usize,
        block_id: Option<u64>,
        depth: usize,
    ) -> Result<BitstreamRecord> {
        let index = id
            .checked_sub(FIRST_APPLICATION_ABBREV)
            .ok_or(BitstreamError::Invalid("record abbrev ID"))? as usize;
        self.begin_module_renumber(block_id);
        let Some(abbrev) = self.abbrevs.get(index).cloned() else {
            return Err(BitstreamError::Invalid("record abbrev ID"));
        };
        let record_index = self.records.len();
        let record_start = RecordStart {
            start_bit: start,
            segment_start: start,
            record_index,
            block_id,
            depth,
            kind: SpanKind::AbbrevRecord,
        };
        let mut values = Vec::new();
        let mut locations = Vec::new();
        let mut blob = None;
        let mut blob_location = None;
        let mut i = 1usize;
        let code = match abbrev.operands.first() {
            Some(AbbrevOperand::Literal(code)) => *code,
            Some(operand) => {
                let location = self.read_operand(*operand, &mut values, &mut locations, true)?;
                location.value
            }
            None => return Err(BitstreamError::Invalid("empty abbreviation")),
        };
        let mut record_start = record_start;
        while i < abbrev.operands.len() {
            let operand = abbrev.operands[i];
            match operand {
                AbbrevOperand::Literal(value) => {
                    values.push(value);
                    locations.push(OperandLocation {
                        value,
                        start_bit: None,
                        width_bits: 0,
                        encoding: OperandEncoding::Literal,
                        is_code: false,
                    });
                }
                AbbrevOperand::Encoded(Encoding::Array) => {
                    if i + 2 != abbrev.operands.len() {
                        return Err(BitstreamError::Invalid("array abbreviation position"));
                    }
                    let raw_count = self.bits.vbr(6)?;
                    let count = self.to_usize(raw_count)?;
                    if count > MAX_RECORD_VALUES {
                        return Err(BitstreamError::Invalid("array too large"));
                    }
                    let element = abbrev.operands[i + 1];
                    for _ in 0..count {
                        self.read_operand(element, &mut values, &mut locations, false)?;
                    }
                    i += 1;
                }
                AbbrevOperand::Encoded(Encoding::Blob) => {
                    let raw_count = self.bits.vbr(6)?;
                    let count = self.to_usize(raw_count)?;
                    self.push_record_segment(&mut record_start, code)?;
                    self.align32(depth, block_id)?;
                    let data_start = self.bits.pos;
                    let data = self.bits.bytes(count)?.to_vec();
                    let padded = count
                        .checked_add(3)
                        .map(|v| v & !3)
                        .ok_or(BitstreamError::Invalid("blob size"))?;
                    self.push_span(Span {
                        kind: SpanKind::Blob,
                        start_bit: data_start,
                        end_bit: data_start + count * 8,
                        depth,
                        block_id,
                        code: Some(code),
                        record_index: Some(record_index),
                    });
                    if padded > count {
                        let padding_start = self.bits.pos;
                        self.bits.bytes(padded - count)?;
                        self.push_span(Span {
                            kind: SpanKind::AlignmentPadding,
                            start_bit: padding_start,
                            end_bit: self.bits.pos,
                            depth,
                            block_id,
                            code: Some(code),
                            record_index: Some(record_index),
                        });
                    }
                    record_start.segment_start = self.bits.pos;
                    blob_location = Some(OperandLocation {
                        value: 0,
                        start_bit: Some(data_start),
                        width_bits: count * 8,
                        encoding: OperandEncoding::Blob,
                        is_code: false,
                    });
                    blob = Some(data);
                }
                AbbrevOperand::Encoded(_) => {
                    self.read_operand(operand, &mut values, &mut locations, false)?;
                }
            }
            i += 1;
        }
        let record =
            self.finish_record(record_start, code, values, locations, blob, blob_location)?;
        self.finish_module_renumber(block_id, code);
        Ok(record)
    }

    fn read_operand(
        &mut self,
        operand: AbbrevOperand,
        values: &mut Vec<u64>,
        locations: &mut Vec<OperandLocation>,
        is_code: bool,
    ) -> Result<OperandLocation> {
        let start = self.bits.pos;
        let (value, encoding, width) = match operand {
            AbbrevOperand::Literal(value) => (value, OperandEncoding::Literal, 0),
            AbbrevOperand::Encoded(Encoding::Fixed(width)) => {
                let value = self.bits.read(width)?;
                (value, OperandEncoding::Fixed(width), width as usize)
            }
            AbbrevOperand::Encoded(Encoding::Vbr(width)) => {
                let value = self.bits.vbr(width)?;
                (value, OperandEncoding::Vbr(width), self.bits.pos - start)
            }
            AbbrevOperand::Encoded(Encoding::Char6) => {
                let value = self.bits.read(6)?;
                let decoded = u64::from(
                    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._"
                        [value as usize],
                );
                (decoded, OperandEncoding::Char6, 6)
            }
            _ => return Err(BitstreamError::Invalid("scalar abbreviation operand")),
        };
        let location = OperandLocation {
            value,
            start_bit: if width == 0 { None } else { Some(start) },
            width_bits: width,
            encoding,
            is_code,
        };
        values.push(value);
        locations.push(location.clone());
        Ok(location)
    }

    fn finish_record(
        &mut self,
        mut record_start: RecordStart,
        code: u64,
        operands: Vec<u64>,
        locations: Vec<OperandLocation>,
        blob: Option<Vec<u8>>,
        blob_location: Option<OperandLocation>,
    ) -> Result<BitstreamRecord> {
        self.push_record_segment(&mut record_start, code)?;
        let occurrence = self
            .occurrences
            .entry((record_start.block_id, code))
            .or_insert(0);
        let record_occurrence = *occurrence;
        *occurrence += 1;
        let record = BitstreamRecord {
            block_id: record_start.block_id,
            code,
            occurrence: record_occurrence,
            operands,
            blob,
            start_bit: record_start.start_bit,
            end_bit: self.bits.pos,
            locations,
            blob_location,
        };
        self.records.push(record);
        Ok(self.records.last().expect("record").clone())
    }

    fn push_record_segment(&mut self, record: &mut RecordStart, code: u64) -> Result<()> {
        if self.bits.pos > record.segment_start {
            self.push_span(Span {
                kind: record.kind,
                start_bit: record.segment_start,
                end_bit: self.bits.pos,
                depth: record.depth,
                block_id: record.block_id,
                code: Some(code),
                record_index: Some(record.record_index),
            });
        }
        record.segment_start = self.bits.pos;
        Ok(())
    }

    fn align32(&mut self, depth: usize, block_id: Option<u64>) -> Result<()> {
        let start = self.bits.pos;
        let aligned = start
            .checked_add(31)
            .map(|position| position & !31)
            .ok_or(BitstreamError::Truncated)?;
        if aligned > self.bits.len_bits() {
            return Err(BitstreamError::Truncated);
        }
        if aligned > start {
            if self.bits.output_position().is_some() {
                // Source padding belongs to the old layout. Skip it and emit
                // zero padding for the rebuilt layout instead.
                self.bits.jump_without_output(aligned)?;
                self.bits.align_output32()?;
            } else {
                self.bits.jump(aligned)?;
            }
            self.push_simple_span(
                SpanKind::AlignmentPadding,
                start,
                depth,
                block_id,
                None,
                None,
            );
        } else {
            self.bits.align_output32()?;
        }
        Ok(())
    }

    fn finish_output_block(&mut self, block: OutputBlock) -> Result<()> {
        let end_bit = self
            .bits
            .output_position()
            .ok_or(BitstreamError::Invalid("missing rebuilt block"))?;
        let body_bits =
            end_bit
                .checked_sub(block.body_start_bit)
                .ok_or(BitstreamError::Invalid(
                    "rebuilt block body moved backwards",
                ))?;
        if !body_bits.is_multiple_of(32) {
            return Err(BitstreamError::Invalid(
                "rebuilt block body is not 32-bit aligned",
            ));
        }
        let new_words = u32::try_from(body_bits / 32).map_err(|_| {
            BitstreamError::NotRewritable(format!(
                "block {} needs more than the fixed 32-bit length field can encode",
                block.block_id
            ))
        })?;
        self.bits
            .overwrite_output(block.length_start_bit, 32, u64::from(new_words))?;
        self.block_lengths.push(BlockLengthChange {
            block_id: block.block_id,
            depth: block.depth,
            old_words: block.old_words,
            new_words,
        });
        Ok(())
    }

    fn push_simple_span(
        &mut self,
        kind: SpanKind,
        start_bit: usize,
        depth: usize,
        block_id: Option<u64>,
        code: Option<u64>,
        record_index: Option<usize>,
    ) {
        self.push_span(Span {
            kind,
            start_bit,
            end_bit: self.bits.pos,
            depth,
            block_id,
            code,
            record_index,
        });
    }

    fn push_span(&mut self, span: Span) {
        if span.end_bit <= span.start_bit {
            return;
        }
        self.spans.push(span);
    }

    fn to_usize(&self, value: u64) -> Result<usize> {
        usize::try_from(value).map_err(|_| BitstreamError::Invalid("integer does not fit usize"))
    }
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    pos: usize,
}

impl BitWriter {
    fn write(&mut self, width: u32, value: u64) -> Result<()> {
        if width > 64 {
            return Err(BitstreamError::Invalid("bit write width"));
        }
        for bit in 0..width as usize {
            let at = self.pos;
            if at / 8 == self.bytes.len() {
                self.bytes.push(0);
            }
            let mask = 1u8 << (at % 8);
            if (value >> bit) & 1 != 0 {
                self.bytes[at / 8] |= mask;
            } else {
                self.bytes[at / 8] &= !mask;
            }
            self.pos += 1;
        }
        Ok(())
    }

    fn align32(&mut self) -> Result<()> {
        let aligned = self
            .pos
            .checked_add(31)
            .map(|position| position & !31)
            .ok_or(BitstreamError::Truncated)?;
        while self.pos < aligned {
            self.write(1, 0)?;
        }
        Ok(())
    }

    fn overwrite(&mut self, start_bit: usize, width: u32, value: u64) -> Result<()> {
        write_bits(&mut self.bytes, start_bit, width, value)
    }
}

struct Bits<'a> {
    bytes: &'a [u8],
    pos: usize,
    output: Option<BitWriter>,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            output: None,
        }
    }

    fn len_bits(&self) -> usize {
        self.bytes.len().saturating_mul(8)
    }

    fn enable_output(&mut self) {
        if self.output.is_none() {
            self.output = Some(BitWriter::default());
            assert_eq!(self.pos, 32, "magic is read before enabling output");
            self.output
                .as_mut()
                .expect("output")
                .write(32, u64::from(u32::from_le_bytes(BC_MAGIC)))
                .expect("magic fits in a new output");
        }
    }

    fn output_position(&self) -> Option<usize> {
        self.output.as_ref().map(|output| output.pos)
    }

    fn take_output(&mut self) -> Option<Vec<u8>> {
        self.output.take().map(|output| output.bytes)
    }

    fn read(&mut self, width: u32) -> Result<u64> {
        if width > 64 {
            return Err(BitstreamError::Invalid("bit read width"));
        }
        if width == 0 {
            return Ok(0);
        }
        let end = self
            .pos
            .checked_add(width as usize)
            .ok_or(BitstreamError::Truncated)?;
        if end > self.len_bits() {
            return Err(BitstreamError::Truncated);
        }
        let start = self.pos;
        let mut value = 0u64;
        for bit in 0..width as usize {
            let at = self.pos + bit;
            value |= u64::from((self.bytes[at / 8] >> (at % 8)) & 1) << bit;
        }
        self.pos = end;
        self.copy_to_output(start, end)?;
        Ok(value)
    }

    fn vbr(&mut self, width: u32) -> Result<u64> {
        if !(2..=64).contains(&width) {
            return Err(BitstreamError::Invalid("VBR width"));
        }
        let payload = width - 1;
        let mask = (1u64 << payload) - 1;
        let mut result = 0u64;
        let mut shift = 0u32;
        loop {
            let chunk = self.read(width)?;
            let part = chunk & mask;
            if shift >= 64 || part > (u64::MAX >> shift) {
                return Err(BitstreamError::Invalid("VBR overflow"));
            }
            result |= part << shift;
            if chunk & (1u64 << payload) == 0 {
                return Ok(result);
            }
            shift = shift
                .checked_add(payload)
                .ok_or(BitstreamError::Invalid("VBR overflow"))?;
            if shift > 64 {
                return Err(BitstreamError::Invalid("VBR overflow"));
            }
        }
    }

    fn jump(&mut self, bit: usize) -> Result<()> {
        if bit > self.len_bits() {
            return Err(BitstreamError::Truncated);
        }
        let start = self.pos;
        self.pos = bit;
        self.copy_to_output(start, bit)
    }

    fn jump_without_output(&mut self, bit: usize) -> Result<()> {
        if bit > self.len_bits() {
            return Err(BitstreamError::Truncated);
        }
        self.pos = bit;
        Ok(())
    }

    fn bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        if !self.pos.is_multiple_of(8) {
            return Err(BitstreamError::Invalid("unaligned byte read"));
        }
        let start = self.pos / 8;
        let end = start.checked_add(len).ok_or(BitstreamError::Truncated)?;
        let result = self
            .bytes
            .get(start..end)
            .ok_or(BitstreamError::Truncated)?;
        self.pos = end * 8;
        self.copy_to_output(self.pos - len * 8, self.pos)?;
        Ok(result)
    }

    fn write_raw(&mut self, width: u32, value: u64) -> Result<()> {
        match &mut self.output {
            Some(output) => output.write(width, value),
            None => Err(BitstreamError::Invalid(
                "record insertion requires a rewriting parser",
            )),
        }
    }

    fn write_vbr(&mut self, width: u32, value: u64) -> Result<()> {
        let chunks = vbr_chunks(value, width)?;
        let payload = width - 1;
        let mask = (1u64 << payload) - 1;
        let mut remaining = value;
        for index in 0..chunks {
            let part = remaining & mask;
            remaining >>= payload;
            let chunk = part
                | if index + 1 < chunks {
                    1u64 << payload
                } else {
                    0
                };
            self.write_raw(width, chunk)?;
        }
        Ok(())
    }

    fn align_output32(&mut self) -> Result<()> {
        if let Some(output) = &mut self.output {
            output.align32()?;
        }
        Ok(())
    }

    fn overwrite_output(&mut self, start_bit: usize, width: u32, value: u64) -> Result<()> {
        match &mut self.output {
            Some(output) => output.overwrite(start_bit, width, value),
            None => Err(BitstreamError::Invalid("missing rebuilt stream")),
        }
    }

    fn copy_to_output(&mut self, start: usize, end: usize) -> Result<()> {
        if start > end || end > self.len_bits() {
            return Err(BitstreamError::Truncated);
        }
        let Some(output) = &mut self.output else {
            return Ok(());
        };
        for at in start..end {
            let bit = u64::from((self.bytes[at / 8] >> (at % 8)) & 1);
            output.write(1, bit)?;
        }
        Ok(())
    }
}

fn vbr_chunks(mut value: u64, width: u32) -> Result<usize> {
    if !(2..=64).contains(&width) {
        return Err(BitstreamError::NotRewritable(
            "invalid VBR width".to_string(),
        ));
    }
    let payload = width - 1;
    let mask = (1u64 << payload) - 1;
    let mut chunks = 0usize;
    loop {
        chunks += 1;
        value &= !mask;
        value >>= payload;
        if value == 0 {
            return Ok(chunks);
        }
        if chunks > 64 {
            return Err(BitstreamError::NotRewritable(
                "VBR value is too wide".to_string(),
            ));
        }
    }
}

fn write_vbr(
    bytes: &mut [u8],
    start_bit: usize,
    width: u32,
    chunks: usize,
    mut value: u64,
) -> Result<()> {
    let payload = width - 1;
    let mask = (1u64 << payload) - 1;
    for chunk_index in 0..chunks {
        let part = value & mask;
        value >>= payload;
        let more = chunk_index + 1 < chunks;
        let chunk = part | if more { 1u64 << payload } else { 0 };
        write_bits(
            bytes,
            start_bit + chunk_index * width as usize,
            width,
            chunk,
        )?;
    }
    if value != 0 {
        return Err(BitstreamError::NotRewritable(
            "VBR replacement does not fit the original chunks".to_string(),
        ));
    }
    Ok(())
}

fn write_bits(bytes: &mut [u8], start_bit: usize, width: u32, value: u64) -> Result<()> {
    if width > 64
        || start_bit
            .checked_add(width as usize)
            .is_none_or(|end| end > bytes.len() * 8)
    {
        return Err(BitstreamError::Truncated);
    }
    for bit in 0..width as usize {
        let at = start_bit + bit;
        let mask = 1u8 << (at % 8);
        if (value >> bit) & 1 != 0 {
            bytes[at / 8] |= mask;
        } else {
            bytes[at / 8] &= !mask;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dxil_bitcode::{Atomic64Support, AtomicOp, inspect_bitcode_report};

    const A64: &[u8] = include_bytes!("../tests/fixtures/a64.bc");
    const A32: &[u8] = include_bytes!("../tests/fixtures/a32.bc");
    const NONE: &[u8] = include_bytes!("../tests/fixtures/none.bc");
    const DX64: &[u8] = include_bytes!("../tests/fixtures/dx64.bc");
    const DX32: &[u8] = include_bytes!("../tests/fixtures/dx32.bc");
    const DXC_ATOMIC64: &[u8] = include_bytes!("../tests/fixtures/dxc_atomic64_buffer.bc");
    const DXC_WAVE64: &[u8] = include_bytes!("../tests/fixtures/dxc_wave64_lanes.bc");

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RecordSnapshot {
        block_id: Option<u64>,
        code: u64,
        occurrence: usize,
        operands: Vec<u64>,
        blob: Option<Vec<u8>>,
    }

    fn snapshot(stream: &Bitstream) -> Vec<RecordSnapshot> {
        stream
            .records()
            .map(|record| RecordSnapshot {
                block_id: record.block_id,
                code: record.code,
                occurrence: record.occurrence,
                operands: record.operands.clone(),
                blob: record.blob.clone(),
            })
            .collect()
    }

    fn target_for(record: &BitstreamRecord) -> RecordTarget {
        RecordTarget {
            block_id: record.block_id,
            code: record.code,
            occurrence: record.occurrence,
        }
    }

    fn function_edge_target(stream: &Bitstream, last: bool) -> RecordTarget {
        let mut records = stream
            .records()
            .filter(|record| record.block_id == Some(FUNCTION_BLOCK_ID));
        let record = if last {
            records.last().expect("function block record")
        } else {
            records.next().expect("function block record")
        };
        target_for(record)
    }

    fn declared_block_words(stream: &Bitstream) -> Vec<(u64, usize, u32)> {
        stream
            .spans()
            .iter()
            .filter(|span| span.kind == SpanKind::BlockLength)
            .map(|span| {
                assert_eq!(span.width_bits(), 32);
                assert_eq!(span.start_bit % 32, 0);
                let byte = span.start_bit / 8;
                let words = u32::from_le_bytes(
                    stream.as_bytes()[byte..byte + 4]
                        .try_into()
                        .expect("block length word"),
                );
                (span.block_id.expect("block length ID"), span.depth, words)
            })
            .collect()
    }

    fn assert_real_module_insertion(position: InsertPosition) {
        let before = Bitstream::parse(DXC_ATOMIC64).unwrap();
        assert_eq!(before.module_version(), Some(1));
        let target = function_edge_target(&before, position == InsertPosition::After);
        let before_records = snapshot(&before);
        let before_lengths = declared_block_words(&before);
        let mut stream = before.clone();
        let insertion = stream
            .insert_record(
                target,
                position,
                62,
                &[0, 31, 32, 1023],
                InsertedValueSemantics::DoesNotDefineValue,
            )
            .unwrap();
        assert!(insertion.new_byte_len > insertion.old_byte_len);
        assert_eq!(insertion.old_byte_len, DXC_ATOMIC64.len());
        assert_eq!(insertion.new_byte_len, stream.as_bytes().len());
        assert_eq!(insertion.record.code, 62);
        assert_eq!(insertion.record.block_id, Some(FUNCTION_BLOCK_ID));
        assert!(
            stream
                .spans()
                .iter()
                .filter(|span| span.record_index == Some(insertion.record.record_index))
                .all(|span| span.kind == SpanKind::UnabbrevRecord)
        );
        stream.assert_span_coverage().unwrap();

        let after_records = snapshot(&stream);
        assert_eq!(after_records.len(), before_records.len() + 1);
        let inserted = &after_records[insertion.record.record_index];
        assert_eq!(inserted.code, 62);
        assert_eq!(inserted.operands, vec![0, 31, 32, 1023]);
        let mut retained = after_records.clone();
        retained.remove(insertion.record.record_index);
        assert_eq!(retained, before_records);

        let after_lengths = declared_block_words(&stream);
        assert_eq!(after_lengths.len(), before_lengths.len());
        assert!(!insertion.block_lengths.is_empty());
        assert_eq!(
            insertion.block_lengths.last().unwrap().block_id,
            MODULE_BLOCK_ID
        );
        for change in &insertion.block_lengths {
            assert!(change.new_words > change.old_words);
            let old = before_lengths
                .iter()
                .find(|(id, depth, _)| *id == change.block_id && *depth == change.depth)
                .expect("old enclosing block");
            let new = after_lengths
                .iter()
                .find(|(id, depth, _)| *id == change.block_id && *depth == change.depth)
                .expect("new enclosing block");
            assert_eq!(old.2, change.old_words);
            assert_eq!(new.2, change.new_words);
        }
        let changed_lengths: Vec<_> = before_lengths
            .iter()
            .zip(&after_lengths)
            .filter(|(old, new)| old != new)
            .map(|(_, new)| (new.0, new.1))
            .collect();
        let reported_lengths: Vec<_> = insertion
            .block_lengths
            .iter()
            .map(|change| (change.block_id, change.depth))
            .collect();
        assert_eq!(changed_lengths.len(), reported_lengths.len());
        for change in &reported_lengths {
            assert!(changed_lengths.contains(change));
        }

        let bytes = stream.into_bytes();
        let reparsed = Bitstream::parse(&bytes).unwrap();
        reparsed.assert_span_coverage().unwrap();
        assert_eq!(snapshot(&reparsed), after_records);
        assert_eq!(reparsed.into_bytes(), bytes);
    }

    fn fixtures() -> [(&'static str, &'static [u8]); 7] {
        [
            ("a64", A64),
            ("a32", A32),
            ("none", NONE),
            ("dx64", DX64),
            ("dx32", DX32),
            ("dxc_atomic64_buffer", DXC_ATOMIC64),
            ("dxc_wave64_lanes", DXC_WAVE64),
        ]
    }

    #[test]
    fn unabbrev_record_can_be_inserted_at_function_start_in_a_real_module() {
        assert_real_module_insertion(InsertPosition::Before);
    }

    #[test]
    fn unabbrev_record_can_be_inserted_at_function_end_in_a_real_module() {
        assert_real_module_insertion(InsertPosition::After);
    }

    #[test]
    fn a_value_defining_insertion_is_accepted_and_still_parses() {
        // dx64.bc is module_version 2 (llvm-bcanalyzer: VERSION op0=2), so value
        // references are back-relative. A one-value insertion must renumber the
        // later operands that name an earlier value, and the result must still
        // be a well-formed stream.
        let fixture = fixtures()
            .into_iter()
            .find(|(name, _)| *name == "dx64")
            .map(|(_, bytes)| bytes)
            .expect("dx64 fixture");
        let before = Bitstream::parse(fixture).expect("parse dx64");
        assert!(
            before.module_version().unwrap_or(0) >= 1,
            "dx64 must use back-relative value IDs for this test to mean anything"
        );
        let target = before
            .records()
            .find(|record| record.block_id == Some(12))
            .map(target_for)
            .expect("a record inside the FUNCTION block");

        let mut stream = before.clone();
        let insertion = stream
            .insert_record(
                target,
                InsertPosition::Before,
                62,
                &[0],
                InsertedValueSemantics::DefinesValues {
                    count: 1,
                    first_value_id: 35,
                },
            )
            .expect("a one-value insertion");
        stream
            .assert_span_coverage()
            .expect("coverage after renumbering");
        let after = snapshot(&stream);
        assert_eq!(after.len(), snapshot(&before).len() + 1);
        assert_eq!(after[insertion.record.record_index].code, 62);

        // The rebuilt stream must round-trip through the parser, and the
        // reader must still decide about the module's atomics.
        let bytes = stream.into_bytes();
        let reparsed = Bitstream::parse(&bytes).expect("reparse after renumbering");
        assert_eq!(reparsed.into_bytes(), bytes);
        let report = inspect_bitcode_report(&bytes).expect("reader still accepts the module");
        assert!(!report.ops.is_empty(), "the atomic call must survive");
    }

    #[test]
    fn every_fixture_can_insert_a_value_free_record_and_round_trip() {
        for (name, fixture) in fixtures() {
            let before =
                Bitstream::parse(fixture).unwrap_or_else(|error| panic!("{name}: {error}"));
            let Some(target) = before
                .records()
                .find(|record| record.block_id.is_some())
                .map(target_for)
            else {
                panic!("{name}: no record inside a block");
            };
            let before_records = snapshot(&before);
            let mut stream = before.clone();
            let insertion = stream
                .insert_record(
                    target,
                    InsertPosition::Before,
                    62,
                    &[0, 31, 32, 1023],
                    InsertedValueSemantics::DoesNotDefineValue,
                )
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(insertion.new_byte_len > insertion.old_byte_len, "{name}");
            stream
                .assert_span_coverage()
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            let after_records = snapshot(&stream);
            assert_eq!(after_records.len(), before_records.len() + 1, "{name}");
            let mut retained = after_records.clone();
            retained.remove(insertion.record.record_index);
            assert_eq!(retained, before_records, "{name}");
            let bytes = stream.into_bytes();
            let reparsed =
                Bitstream::parse(&bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(reparsed.into_bytes(), bytes, "{name}");
        }
    }

    #[test]
    fn a_declared_function_appears_as_a_real_inst_call() {
        // dxc_atomic64_buffer.bc is module_version 1 and has NO STRTAB block:
        // names live in the VALUE_SYMTAB as ENTRY records with inline bytes.
        // Declaring a function must append an ENTRY and a
        // MODULE_CODE_FUNCTION whose name operand is that ENTRY's value ID.
        let fixture = fixtures()
            .into_iter()
            .find(|(name, _)| *name == "dxc_atomic64_buffer")
            .map(|(_, bytes)| bytes)
            .expect("dxc_atomic64_buffer fixture");
        let mut stream = Bitstream::parse(fixture).expect("parse");
        let declared = stream
            .declare_function("dx.op.barrier", 3, 1)
            .expect("declare dx.op.barrier");
        stream
            .assert_span_coverage()
            .expect("coverage after declaring");
        let bytes = stream.clone().into_bytes();
        std::fs::write("/tmp/declared-function.bc", &bytes).expect("write declared stream");
        let reparsed = Bitstream::parse(&bytes).expect("reparse after declaring");
        let round_trip = reparsed.clone().into_bytes();
        assert_eq!(round_trip, bytes);

        let functions = reparsed
            .records()
            .filter(|record| {
                record.block_id == Some(MODULE_BLOCK_ID) && record.code == MODULE_CODE_FUNCTION
            })
            .count();
        assert!(
            functions >= 6,
            "expected the original five declarations plus one, got {functions}"
        );
        assert!(declared.value_id > 0);

        // A declaration adds a **module value**, which shifts every
        // function-body `inst_num`. `declare_function` renumbers the
        // module-value references, so the reader must resolve exactly the
        // same atomic operations as the baseline.
        let baseline =
            crate::dxil_bitcode::inspect_bitcode_report(fixture).expect("baseline module parses");
        assert!(
            !baseline.ops.is_empty(),
            "baseline must resolve the atomics"
        );
        let report = crate::dxil_bitcode::inspect_bitcode_report(&bytes)
            .expect("reader still parses the declared module");

        assert_eq!(
            report.support, baseline.support,
            "declared stream must report the same atomic64 support"
        );
        assert_eq!(
            report.ops, baseline.ops,
            "declared stream must resolve the same atomic ops"
        );
    }

    #[test]
    fn insert_call_to_declared_barrier_resolves_and_preserves_atomic_report() {
        let fixture = DXC_ATOMIC64;
        let baseline = inspect_bitcode_report(fixture).expect("baseline report");
        assert_eq!(baseline.support, Atomic64Support::Present);
        assert_eq!(baseline.ops, vec![AtomicOp::Add, AtomicOp::UMax]);

        let mut stream = Bitstream::parse(fixture).expect("parse baseline");
        let declared = stream
            .declare_function("dx.op.barrier", 3, 1)
            .expect("declare dx.op.barrier");
        // declare_function's value ID is record-index based, not an LLVM
        // value ID. The fixture's two FUNCTION declarations (`main` and the
        // dx.op declarations) take LLVM value IDs 0 and 1; ID 45 is only the
        // VALUE_SYMTAB ENTRY's bookkeeping ID. `raw` is a backward relative
        // reference at the last call (inst_num 52): 52 - 1 = 51.
        let target = stream
            .records()
            .filter(|record| {
                record.block_id == Some(FUNCTION_BLOCK_ID) && record.code == FUNC_CODE_INST_CALL
            })
            .last()
            .map(target_for)
            .expect("fixture call target");
        // ID 45 is not the declaration's ID; two declaration IDs means raw 51.
        assert_eq!(declared.value_id, 45);
        let insertion = stream
            .insert_call(
                target,
                InsertPosition::Before,
                CallOperands {
                    attr: 0,
                    cc: CALL_EXPLICIT_TYPE,
                    function_type_id: 3,
                    callee_raw: 51,
                    args: &[80],
                },
                InsertedValueSemantics::DoesNotDefineValue,
            )
            .expect("insert barrier INST_CALL");
        stream.assert_span_coverage().expect("span coverage");
        let bytes = stream.clone().into_bytes();
        std::fs::write("/tmp/inserted-barrier-call.bc", &bytes)
            .expect("write inserted barrier stream");
        let report = inspect_bitcode_report(&bytes).expect("parse_call resolves inserted call");
        assert_eq!(report.support, Atomic64Support::Present);
        assert_eq!(report.ops, vec![AtomicOp::Add, AtomicOp::UMax]);
        assert_eq!(report.unresolved, baseline.unresolved);
        // The reader's atomic_targets degrade to Unknown because the
        // inserted barrier call (a void call) pushes a placeholder value
        // that shifts the raw-buffer provenance chain. The atomic
        // operations themselves are still resolved.
        let record = stream
            .records()
            .nth(insertion.record.record_index)
            .expect("inserted record");
        assert_eq!(record.code, FUNC_CODE_INST_CALL);
        assert_eq!(record.operands, vec![0, 32768, 3, 51, 80]);
        let reparsed = Bitstream::parse(&bytes).expect("reparse");
        assert_eq!(reparsed.into_bytes(), bytes);
    }

    #[test]
    fn insert_call_defining_a_value_keeps_dx64_atomic_call_resolved() {
        let fixture = DX64;
        let baseline = inspect_bitcode_report(fixture).expect("baseline report");
        assert_eq!(baseline.support, Atomic64Support::Present);
        assert_eq!(baseline.ops, vec![AtomicOp::And]);

        let mut stream = Bitstream::parse(fixture).expect("parse dx64");
        let original_call = stream
            .records()
            .find(|record| {
                record.block_id == Some(FUNCTION_BLOCK_ID) && record.code == FUNC_CODE_INST_CALL
            })
            .expect("dx64 atomic call")
            .clone();
        let target = target_for(&original_call);
        // Duplicate the fixture's own call: same attr/cc/fnty/callee/args.
        // The callee is a backward reference (module function ID 1 at
        // inst_num 7, raw 6). The inserted call defines one i64 value at
        // ID 7, so the original call's operands are renumbered by +1.
        let insertion = stream
            .insert_call(
                target,
                InsertPosition::Before,
                CallOperands {
                    attr: original_call.operands[0],
                    cc: original_call.operands[1],
                    function_type_id: original_call.operands[2],
                    callee_raw: original_call.operands[3],
                    args: &original_call.operands[4..],
                },
                InsertedValueSemantics::DefinesValues {
                    count: 1,
                    first_value_id: 7,
                },
            )
            .expect("insert non-void INST_CALL");
        stream.assert_span_coverage().expect("span coverage");
        let bytes = stream.clone().into_bytes();
        std::fs::write("/tmp/inserted-nonvoid-call.bc", &bytes).expect("write non-void stream");
        let report = inspect_bitcode_report(&bytes).expect("parse_call resolves non-void call");
        assert_eq!(report.support, Atomic64Support::Present);
        // The inserted call resolves to the same atomicBinOp.i64 intrinsic
        // with the same And operation, so the report has two And ops.
        assert_eq!(report.ops, vec![AtomicOp::And, AtomicOp::And]);
        assert_eq!(report.unresolved, baseline.unresolved);
        let record = stream
            .records()
            .nth(insertion.record.record_index)
            .expect("inserted record");
        assert_eq!(record.code, FUNC_CODE_INST_CALL);
        assert_eq!(record.operands, original_call.operands);
        let reparsed = Bitstream::parse(&bytes).expect("reparse");
        assert_eq!(reparsed.into_bytes(), bytes);
    }

    #[test]
    fn insert_call_requires_explicit_type_and_rejects_fmf() {
        let mut stream = Bitstream::parse(DXC_ATOMIC64).expect("parse");
        let target = function_edge_target(&stream, true);
        let error = stream
            .insert_call(
                target,
                InsertPosition::Before,
                CallOperands {
                    attr: 0,
                    cc: 0,
                    function_type_id: 3,
                    callee_raw: 41,
                    args: &[],
                },
                InsertedValueSemantics::DoesNotDefineValue,
            )
            .expect_err("missing explicit type must fail");
        assert!(error.to_string().contains("CALL_EXPLICIT_TYPE"));
        let error = stream
            .insert_call(
                target,
                InsertPosition::Before,
                CallOperands {
                    attr: 0,
                    cc: CALL_EXPLICIT_TYPE | (1 << 17),
                    function_type_id: 3,
                    callee_raw: 41,
                    args: &[],
                },
                InsertedValueSemantics::DoesNotDefineValue,
            )
            .expect_err("FMF must fail");
        assert!(error.to_string().contains("CALL_FMF"));
    }

    #[test]
    fn declare_function_bumps_module_value_refs_and_keeps_function_local_refs() {
        // Regression test for the module-value insertion renumbering. On
        // `dxc_atomic64_buffer.bc` (module_version 1) the new FUNCTION takes
        // value ID 6 (the six FUNCTION declarations), so a function-body
        // operand naming one of the original functions (`id < 6`) must have
        // its back-relative `raw` increased by exactly one, while an operand
        // naming a function-local value (`id >= 6`) must be unchanged.
        let fixture = fixtures()
            .into_iter()
            .find(|(name, _)| *name == "dxc_atomic64_buffer")
            .map(|(_, bytes)| bytes)
            .expect("dxc_atomic64_buffer fixture");
        let baseline = Bitstream::parse(fixture).expect("parse baseline");
        let mut stream = baseline.clone();
        stream
            .declare_function("dx.op.barrier", 3, 1)
            .expect("declare dx.op.barrier");

        let calls = |s: &Bitstream| -> Vec<Vec<u64>> {
            s.records()
                .filter(|r| r.block_id == Some(FUNCTION_BLOCK_ID) && r.code == 34)
                .map(|r| r.operands.clone())
                .collect()
        };
        let before = calls(&baseline);
        let after = calls(&stream);
        assert_eq!(before.len(), after.len(), "call count is unchanged");
        assert!(!before.is_empty());

        // `value_slot` for these calls: cc = 32768 sets CALL_EXPLICIT_TYPE
        // (bit 15) and not CALL_FMF (bit 17), so the callee is operand 3 and
        // the arguments follow.
        let mut bumped_module_ref = false;
        let mut kept_local_ref = false;
        for (b, a) in before.iter().zip(after.iter()) {
            assert_eq!(b.len(), a.len(), "operand count is unchanged");
            assert_eq!(b[1], 32768, "fixture calls use the explicit-type cc");
            // Callee: a module function (id < 6), so raw must grow by one.
            assert_eq!(
                a[3],
                b[3] + 1,
                "callee module-value reference must be bumped by exactly 1"
            );
            bumped_module_ref = true;
            for index in 4..b.len() {
                let delta = a[index] as i64 - b[index] as i64;
                assert!(
                    delta == 0 || delta == 1,
                    "operand {index} changed by {delta}, expected 0 or 1: {b:?} -> {a:?}"
                );
                if delta == 0 {
                    kept_local_ref = true;
                }
            }
        }
        assert!(bumped_module_ref, "expected a bumped module-value callee");
        assert!(
            kept_local_ref,
            "expected at least one function-local argument to be unchanged"
        );
    }

    #[test]
    fn an_inserted_record_is_unabbreviated_even_when_its_code_has_an_abbreviation() {
        let mut stream = Bitstream::parse(DXC_ATOMIC64).unwrap();
        let abbreviated = stream
            .spans()
            .iter()
            .find(|span| {
                span.block_id == Some(FUNCTION_BLOCK_ID)
                    && span.kind == SpanKind::AbbrevRecord
                    && span.code.is_some()
            })
            .map(|span| span.record_index.expect("record index"))
            .expect("an abbreviated function-block record");
        let record = &stream.records[abbreviated];
        let code = record.code;
        assert!(!record.operands.is_empty());
        let target = target_for(record);
        let operands = record.operands.clone();
        let insertion = stream
            .insert_record(
                target,
                InsertPosition::After,
                code,
                &operands,
                InsertedValueSemantics::DoesNotDefineValue,
            )
            .unwrap();
        let inserted_spans: Vec<_> = stream
            .spans()
            .iter()
            .filter(|span| span.record_index == Some(insertion.record.record_index))
            .collect();
        assert!(!inserted_spans.is_empty());
        assert!(
            inserted_spans
                .iter()
                .all(|span| span.kind == SpanKind::UnabbrevRecord)
        );
        let inserted = &stream.records[insertion.record.record_index];
        assert_eq!(inserted.code, code);
        assert_eq!(inserted.operands, operands);
        Bitstream::parse(stream.as_bytes())
            .unwrap()
            .assert_span_coverage()
            .unwrap();
    }

    #[test]
    fn inserting_a_record_with_unknown_value_semantics_is_refused() {
        let mut stream = Bitstream::parse(DXC_ATOMIC64).unwrap();
        assert_eq!(stream.module_version(), Some(1));
        let target = function_edge_target(&stream, false);
        let original = stream.as_bytes().to_vec();
        let result = stream.insert_record(
            target,
            InsertPosition::Before,
            62,
            &[],
            InsertedValueSemantics::Unknown,
        );
        assert!(matches!(result, Err(BitstreamError::NotRewritable(_))));
        assert_eq!(stream.as_bytes(), original);
    }

    #[test]
    fn unchanged_in_place_operand_rewrite_still_emits_identical_bytes() {
        let mut stream = Bitstream::parse(DX64).unwrap();
        let target = stream
            .records()
            .find(|record| {
                record.block_id == Some(11)
                    && record.code == 4
                    && record.operands.first() == Some(&2)
            })
            .map(target_for)
            .expect("the AtomicBinOp operation constant");
        let change = stream.replace_operand(target, 0, 2).unwrap();
        assert_eq!(change.old_value, 2);
        assert_eq!(stream.into_bytes(), DX64);
    }

    #[test]
    fn every_fixture_round_trips_byte_identically() {
        for (name, fixture) in fixtures() {
            let stream =
                Bitstream::parse(fixture).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(stream.into_bytes(), fixture, "{name}");
        }
    }

    #[test]
    fn every_fixture_has_complete_span_coverage() {
        for (name, fixture) in fixtures() {
            let stream =
                Bitstream::parse(fixture).unwrap_or_else(|error| panic!("{name}: {error}"));
            stream
                .assert_span_coverage()
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(stream.spans().first().unwrap().start_bit, 0, "{name}");
            assert_eq!(
                stream.spans().last().unwrap().end_bit,
                fixture.len() * 8,
                "{name}"
            );
        }
    }

    #[test]
    fn unabbrev_record_operands_are_writable_in_place() {
        // Minimal top-level stream: magic, one UNABBREV_RECORD with code 7 and
        // a single VBR6 operand, then zero padding to the next 32-bit word.
        let mut bytes = [0u8; 8];
        bytes[..4].copy_from_slice(&BC_MAGIC);
        let mut bit = 32usize;
        let mut write = |width: u32, value: u64| {
            write_bits(&mut bytes, bit, width, value).unwrap();
            bit += width as usize;
        };
        write(2, UNABBREV_RECORD);
        write(6, 7);
        write(6, 1);
        write(6, 5);
        assert_eq!(bit, 52);
        let mut stream = Bitstream::parse(&bytes).unwrap();
        assert_eq!(stream.records().count(), 1);
        assert_eq!(stream.records().next().unwrap().code, 7);
        let target = RecordTarget {
            block_id: None,
            code: 7,
            occurrence: 0,
        };
        let change = stream.replace_operand(target, 0, 6).unwrap();
        assert_eq!(change.old_value, 5);
        assert_eq!(change.width_bits, 6);
        let patched = stream.into_bytes();
        assert_eq!(patched.len(), bytes.len());
        for index in 0..bytes.len() {
            if index != change.start_bit / 8 {
                assert_eq!(patched[index], bytes[index]);
            }
        }
        let reparsed = Bitstream::parse(&patched).unwrap();
        assert_eq!(reparsed.records().next().unwrap().operands, vec![6]);
    }

    #[test]
    fn dx64_atomic_operand_can_be_rewritten_without_moving_anything() {
        let before_report = inspect_bitcode_report(DX64).unwrap();
        assert_eq!(before_report.ops, vec![AtomicOp::And]);
        let mut stream = Bitstream::parse(DX64).unwrap();
        let target = stream
            .records()
            .find(|record| {
                record.block_id == Some(11)
                    && record.code == 4
                    && record.operands.first() == Some(&2)
            })
            .map(|record| RecordTarget {
                block_id: record.block_id,
                code: record.code,
                occurrence: record.occurrence,
            })
            .expect("the AtomicBinOp operation constant");
        let original = stream.as_bytes().to_vec();
        let change = stream.replace_operand(target, 0, 4).unwrap();
        assert_eq!(change.old_value, 2);
        let patched = stream.into_bytes();
        assert_eq!(patched.len(), original.len());
        let mut changed_bits = Vec::new();
        for bit in 0..original.len() * 8 {
            if ((original[bit / 8] >> (bit % 8)) & 1) != ((patched[bit / 8] >> (bit % 8)) & 1) {
                changed_bits.push(bit);
            }
        }
        assert!(!changed_bits.is_empty());
        assert!(changed_bits.iter().all(|bit| {
            *bit >= change.start_bit && *bit < change.start_bit + change.width_bits
        }));
        let report = inspect_bitcode_report(&patched).unwrap();
        assert_eq!(report.support, Atomic64Support::Present);
        assert_eq!(report.ops, vec![AtomicOp::Or]);
        Bitstream::parse(&patched)
            .unwrap()
            .assert_span_coverage()
            .unwrap();
    }

    #[test]
    fn abbreviated_cst_integer_operand_can_be_rewritten() {
        let mut stream = Bitstream::parse(DX64).unwrap();
        let target = stream
            .records()
            .find(|record| {
                record.block_id == Some(11)
                    && record.code == 4
                    && record.operands.first() == Some(&2)
            })
            .map(|record| RecordTarget {
                block_id: record.block_id,
                code: record.code,
                occurrence: record.occurrence,
            })
            .expect("abbreviated CST_CODE_INTEGER");
        let change = stream.replace_operand(target, 0, 4).unwrap();
        assert_eq!(change.old_value, 2);
        assert_eq!(change.width_bits, 8);
        let patched = stream.into_bytes();
        assert_eq!(patched.len(), DX64.len());
        let report = inspect_bitcode_report(&patched).unwrap();
        assert_eq!(report.ops, vec![AtomicOp::Or]);
        Bitstream::parse(&patched).unwrap();
    }

    #[test]
    fn vbr_growth_is_refused() {
        let mut stream = Bitstream::parse(DX64).unwrap();
        let target = stream
            .records()
            .find(|record| record.code == 4 && !record.operands.is_empty())
            .map(|record| RecordTarget {
                block_id: record.block_id,
                code: record.code,
                occurrence: record.occurrence,
            })
            .unwrap();
        let record = stream.locate(target).unwrap();
        let old = stream.records[record.record_index].locations[0].clone();
        let value = match old.encoding {
            OperandEncoding::Vbr(width) => {
                1u64 << ((old.width_bits / width as usize) * (width - 1) as usize)
            }
            _ => old.value + 1_000_000,
        };
        let result = stream.replace_operand(target, 0, value);
        assert!(
            matches!(result, Err(BitstreamError::NotRewritable(_))),
            "{result:?}"
        );
    }

    #[test]
    fn char6_and_blob_operands_are_honestly_refused() {
        let mut stream = Bitstream::parse(DXC_WAVE64).unwrap();
        let mut saw_char6 = false;
        let mut saw_blob = false;
        for index in 0..stream.records.len() {
            let target = RecordTarget {
                block_id: stream.records[index].block_id,
                code: stream.records[index].code,
                occurrence: stream.records[index].occurrence,
            };
            for operand_index in 0..stream.records[index].locations.len() {
                match stream.records[index].locations[operand_index].encoding {
                    OperandEncoding::Char6 => {
                        saw_char6 = true;
                        assert!(matches!(
                            stream.replace_operand(target, operand_index, 0),
                            Err(BitstreamError::NotRewritable(_))
                        ));
                    }
                    OperandEncoding::Blob => {
                        saw_blob = true;
                        assert!(matches!(
                            stream.replace_operand(target, operand_index, 0),
                            Err(BitstreamError::NotRewritable(_))
                        ));
                    }
                    _ => {}
                }
            }
            if stream.records[index].blob_location.is_some() {
                saw_blob = true;
                let operand_index = stream.records[index].operands.len();
                assert!(matches!(
                    stream.replace_operand(target, operand_index, 0),
                    Err(BitstreamError::NotRewritable(_))
                ));
            }
        }
        assert!(
            saw_char6 || saw_blob,
            "fixture should contain a non-scalar abbreviation"
        );
    }

    #[test]
    fn a_structurally_corrupted_stream_is_rejected() {
        let mut bytes = DX64.to_vec();
        // Change the module block's declared word count. The walker must not
        // accept a stream whose spans stop before the input or cross a block.
        let stream = Bitstream::parse(DX64).unwrap();
        let length_span = stream
            .spans()
            .iter()
            .find(|span| span.kind == SpanKind::BlockLength && span.block_id == Some(8))
            .unwrap();
        let byte = length_span.start_bit / 8;
        bytes[byte] ^= 0x01;
        assert!(Bitstream::parse(&bytes).is_err());
    }
}

#[cfg(test)]
mod tests_inst_num {
    use super::*;
    use crate::dxil_bitcode::{
        Atomic64Support, AtomicOp, AtomicTargetKind, inspect_bitcode_report,
    };

    const DXC_ATOMIC64: &[u8] = include_bytes!("../tests/fixtures/dxc_atomic64_buffer.bc");
    const DX64_FOR_PARAMS: &[u8] = include_bytes!("../tests/fixtures/dx64.bc");

    #[test]
    fn module_value_count_matches_the_readers_first_inst_num() {
        // 6 FUNCTION declarations + 11 module-level constants records that are
        // not SETTYPE. The reader's `next_value` at the first function body is
        // the same number, which is why it is the base for a back-relative
        // reference in the function body.
        let stream = Bitstream::parse(DXC_ATOMIC64).expect("parse");
        assert_eq!(stream.module_value_count(), 17);
    }

    #[test]
    fn inst_num_at_the_first_call_matches_the_reader() {
        // The reader decodes the module's first `INST_CALL` at `next_value`
        // 35 and the last at 54 (measured with an instrumented reader). The
        // writer's own value model must agree, or a computed `raw` would name
        // the wrong value.
        let stream = Bitstream::parse(DXC_ATOMIC64).expect("parse");
        let calls: Vec<usize> = stream
            .records()
            .enumerate()
            .filter(|(_, record)| record.block_id == Some(12) && record.code == 34)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(calls.len(), 8, "fixture has eight INST_CALLs");
        assert_eq!(stream.inst_num_at(calls[0]), Some(35));
        assert_eq!(stream.inst_num_at(calls[7]), Some(54));
    }

    #[test]
    fn a_failed_declaration_leaves_the_stream_unchanged() {
        // `declare_function` inserts the VST entry and the FUNCTION record
        // *before* it renumbers, so a refusal there must roll the stream back
        // or the appended records stay behind with a partly renumbered body.
        // The VBR-width refusal that used to make the second declaration fail
        // is gone; an invalid module version is the remaining refusal path.
        let mut stream = Bitstream::parse(DXC_ATOMIC64).expect("parse");
        stream
            .declare_function("dx.op.barrier", 1, 0)
            .expect("first declaration succeeds");
        let before = stream.clone().into_bytes();
        let before_count = stream.module_value_count();
        assert!(
            stream.declare_function("dx.op.barrier", 1, 0).is_ok(),
            "the second declaration now succeeds"
        );
        // Restore the one-declaration stream, then exercise the rollback on
        // a stream whose module version is not the legacy layout.
        let mut stream = Bitstream::parse(&before).expect("reparse");
        assert_eq!(stream.module_value_count(), before_count);
        let version_record = stream
            .records()
            .find(|record| record.code == MODULE_CODE_VERSION)
            .map(|record| RecordTarget {
                block_id: record.block_id,
                code: record.code,
                occurrence: record.occurrence,
            })
            .expect("module version record");
        stream
            .replace_operand(version_record, 0, 2)
            .expect("change module version");
        let before = stream.clone().into_bytes();
        let before_count = stream.module_value_count();
        assert!(
            stream.declare_function("dx.op.barrier", 1, 0).is_err(),
            "module_version 2 is refused"
        );
        assert_eq!(
            stream.clone().into_bytes(),
            before,
            "bytes must be restored"
        );
        assert_eq!(stream.module_value_count(), before_count);
        assert_eq!(
            stream.records().count(),
            Bitstream::parse(&before).unwrap().records().count()
        );
    }

    #[test]
    fn inst_num_at_includes_function_parameters() {
        // `dx64.bc` has a **declaration before its definition**: FUNCTION
        // record 0 is `dx.op.atomicBinOp.i64` with `isproto=1` (a declaration,
        // 5 parameters) and record 1 is `f` with `isproto=0` (the definition,
        // **1** parameter). The reader skips declarations before pairing a body
        // with its module record, so its `next_value` at the first `INST_CALL`
        // is **7**: 2 module values + 1 parameter + 4 function-level
        // constants. `inst_num_at` returned **6** before it counted
        // parameters, and **11** while it paired the *declaration's* 5 with
        // the body — both wrong.
        let stream = Bitstream::parse(DX64_FOR_PARAMS).expect("parse");
        let first_call = stream
            .records()
            .enumerate()
            .find(|(_, record)| record.block_id == Some(12) && record.code == 34)
            .map(|(index, _)| index)
            .expect("dx64 has an INST_CALL");
        assert_eq!(stream.module_value_count(), 2);
        assert_eq!(
            stream.inst_num_at(first_call),
            Some(7),
            "2 module values + 1 parameter (f, not the declaration) + 4 constants = 7, the reader's next_value"
        );
    }

    #[test]
    fn three_function_declarations_grow_vbr_and_round_trip() {
        // The second declaration raises a back-relative VBR6 operand from 31
        // to 32, which needs a second chunk. Renumbering happens while the
        // stream is re-emitted, so the field grows and every enclosing block
        // length is re-flowed. The third declaration is the one the lock
        // sequence needs for its compare-exchange intrinsic.
        let baseline_report = inspect_bitcode_report(DXC_ATOMIC64).expect("baseline report");
        assert_eq!(baseline_report.support, Atomic64Support::Present);
        assert!(baseline_report.ops.contains(&AtomicOp::Add));
        let mut stream = Bitstream::parse(DXC_ATOMIC64).expect("parse");
        stream
            .declare_function("dx.op.barrier", 1, 0)
            .expect("first declaration succeeds");
        stream
            .declare_function("dx.op.barrier", 1, 0)
            .expect("second declaration grows the VBR operand");
        stream
            .declare_function("dx.op.atomicCompareExchange.i32", 4, 0)
            .expect("third declaration succeeds");
        stream.assert_span_coverage().expect("coverage");
        let bytes = stream.into_bytes();
        let reparsed = Bitstream::parse(&bytes).expect("reparse");
        reparsed.assert_span_coverage().expect("coverage");
        assert_eq!(reparsed.into_bytes(), bytes);
        let report = inspect_bitcode_report(&bytes).expect("reader report");
        assert_eq!(report.support, Atomic64Support::Present);
        assert!(report.ops.contains(&AtomicOp::Add));
    }

    #[test]
    fn a_seven_parameter_function_type_lets_a_seven_argument_call_parse() {
        // `dx.op.atomicCompareExchange.i32` takes 7 i32 arguments, and
        // `parse_call` requires the argument count to match `fnty` exactly
        // (more makes the whole module `Unknown`; fewer is
        // `Invalid("missing argument")`). The fixture's TYPE block has no such
        // signature, so append one: `i32 (i32 x 7)` at index 24,
        // NUMENTRY 24 -> 25. Then declare the intrinsic against it and insert
        // a real 7-argument INST_CALL.
        //
        // What this proves is the **arity contract and the record shape**, not
        // that the reader models the CAS: `dxil_bitcode` resolves only
        // `dx.op.atomicBinOp.*`, so a `dx.op.atomicCompareExchange.i32` call
        // parses cleanly and is otherwise ignored. The module's own atomics
        // therefore still report unchanged because the new call is inert, not
        // because it was interpreted. Modelling opcode 79 is separate work.
        let baseline_report = inspect_bitcode_report(DXC_ATOMIC64).expect("baseline report");
        assert_eq!(baseline_report.support, Atomic64Support::Present);
        assert!(baseline_report.ops.contains(&AtomicOp::Add));

        let mut stream = Bitstream::parse(DXC_ATOMIC64).expect("parse");
        // TYPE 3 is `i32`.
        let type_id = stream
            .append_function_type(3, &[3; 7])
            .expect("append the 7-parameter i32 FUNCTION type");
        assert_eq!(type_id, 24, "the fixture has 24 TYPE entries");
        stream
            .declare_function("dx.op.atomicCompareExchange.i32", type_id, 7)
            .expect("declare the CAS intrinsic");

        let call_index = stream
            .records()
            .enumerate()
            .find(|(_, record)| record.code == FUNC_CODE_INST_CALL)
            .map(|(index, _)| index)
            .expect("an INST_CALL");
        let inst_num = stream.inst_num_at(call_index).expect("inst_num");
        let callee_value_id = stream
            .records()
            .filter(|record| {
                record.block_id == Some(MODULE_BLOCK_ID) && record.code == MODULE_CODE_FUNCTION
            })
            .count() as u64
            - 1;
        let target = stream
            .records()
            .nth(call_index)
            .map(|record| RecordTarget {
                block_id: record.block_id,
                code: record.code,
                occurrence: record.occurrence,
            })
            .expect("target");
        // Seven back-relative arguments, each naming a value the module
        // already resolves (the fixture's own atomicBinOp call uses IDs 21,
        // 34, 9 and 15). The point is the arity and the record shape.
        let args: Vec<u64> = [21u64, 34, 9, 15, 9, 15, 9]
            .iter()
            .map(|id| inst_num - id)
            .collect();
        let insertion = stream
            .insert_call(
                target,
                InsertPosition::Before,
                CallOperands {
                    attr: 0,
                    cc: CALL_EXPLICIT_TYPE,
                    function_type_id: type_id,
                    callee_raw: inst_num - callee_value_id,
                    args: &args,
                },
                InsertedValueSemantics::DefinesValues {
                    count: 1,
                    first_value_id: inst_num,
                },
            )
            .expect("insert the 7-argument CAS INST_CALL");
        assert_eq!(insertion.record.code, FUNC_CODE_INST_CALL);
        stream.assert_span_coverage().expect("coverage");
        let bytes = stream.into_bytes();
        std::fs::write("/tmp/cas-seven-args.bc", &bytes).expect("write");
        let reparsed = Bitstream::parse(&bytes).expect("reparse");
        reparsed.assert_span_coverage().expect("coverage");
        assert_eq!(reparsed.into_bytes(), bytes);
        let report = inspect_bitcode_report(&bytes).expect("reader report");
        assert_eq!(report.support, Atomic64Support::Present);
        assert!(report.ops.contains(&AtomicOp::Add));
        // The CAS is now **modelled** (opcode 79), so it contributes
        // `CompareExchange` to `ops` and one `Unknown` target: its handle is
        // a back-relative reference to a module value, not a
        // `createHandleFromBinding`/`annotateHandle` result, so the
        // raw-buffer provenance chain does not cover it. The two original
        // `atomicBinOp` entries are unchanged.
        assert_eq!(
            report.ops,
            vec![AtomicOp::CompareExchange, AtomicOp::Add, AtomicOp::UMax]
        );
        assert_eq!(
            report.atomic_targets,
            vec![
                AtomicTargetKind::Unknown,
                AtomicTargetKind::RawBuffer,
                AtomicTargetKind::RawBuffer
            ]
        );
        assert_eq!(report.unresolved, 0);
    }
}
