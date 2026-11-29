//! Length-preserving LLVM bitstream inspection and operand rewriting.
//!
//! This module is the **prerequisite** for replacing a
//! `dx.op.atomicBinOp` call with the 32-bit lock sequence. It is not that
//! replacement: it does not understand DXIL value numbering or construct the
//! lock sequence. It only provides a byte-preserving map of the bitstream
//! and an in-place rewrite of an existing operand.
//!
//! The supported mutation is deliberately narrow. Fixed-width and VBR
//! operands in both `UNABBREV_RECORD` and abbreviated records can be changed
//! when the replacement has exactly the same encoded width. Array elements
//! are supported when their element encoding is fixed-width or VBR. The
//! writer refuses Char6, blob, literal, and record-code operands, and refuses
//! a VBR value whose canonical encoding needs a different number of chunks.
//! Every refusal is [`BitstreamError::NotRewritable`].
//!
//! The writer does **not** insert or remove records, grow a VBR field,
//! re-flow block word counts, renumber relative value IDs, or re-encode an
//! abbreviation. Consequently `into_bytes()` always has the same length as
//! the input. The span walker records the header, every bitstream element,
//! blob bytes, and all 32-bit alignment padding. [`Bitstream::assert_span_coverage`]
//! checks that those spans tile the complete input without gaps or overlaps.

use std::collections::BTreeMap;
use std::fmt;

const BC_MAGIC: [u8; 4] = [b'B', b'C', 0xC0, 0xDE];
const END_BLOCK: u64 = 0;
const ENTER_SUBBLOCK: u64 = 1;
const DEFINE_ABBREV: u64 = 2;
const UNABBREV_RECORD: u64 = 3;
const FIRST_APPLICATION_ABBREV: u64 = 4;
const BLOCKINFO_BLOCK_ID: u64 = 0;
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

/// A parsed, byte-preserving LLVM bitstream.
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

    /// Return the patched stream. Its length is exactly the input length.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Borrow the patched bytes without consuming the map.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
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
        })
    }

    fn parse_top_level(&mut self) -> Result<()> {
        while self.bits.pos < self.bits.len_bits() {
            if self.consume_top_level_padding()? {
                break;
            }
            let start = self.bits.pos;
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
                }
                _ => {
                    self.read_abbrev_record(id, start, None, 0)?;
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
        let words = self.bits.read(32)?;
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
        self.scopes.push(Scope {
            end_bit,
            parent_code_size,
            parent_abbrevs,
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
        let record_start = RecordStart {
            start_bit: start,
            segment_start: start,
            record_index,
            block_id,
            depth,
            kind: SpanKind::UnabbrevRecord,
        };
        self.finish_record(record_start, code, values, locations, None, None)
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
        self.finish_record(record_start, code, values, locations, blob, blob_location)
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
            self.bits.jump(aligned)?;
            self.push_simple_span(
                SpanKind::AlignmentPadding,
                start,
                depth,
                block_id,
                None,
                None,
            );
        }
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

#[derive(Clone, Copy)]
struct Bits<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn len_bits(&self) -> usize {
        self.bytes.len().saturating_mul(8)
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
        let mut value = 0u64;
        for bit in 0..width as usize {
            let at = self.pos + bit;
            value |= u64::from((self.bytes[at / 8] >> (at % 8)) & 1) << bit;
        }
        self.pos = end;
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
        Ok(result)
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
