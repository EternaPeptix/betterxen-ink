//! Rebuild a `DXBC` container around an edited DXIL bitstream.
//!
//! The in-place atomic-operation rewrite lives in the parent module. This
//! module handles edits that may grow the bitstream, including
//! `dxbc_accc::bitstream::Bitstream::insert_record`.

use std::fmt;

use dxbc_accc::bitstream::Bitstream;

use crate::{CHUNK_HEADER_SIZE, DXIL_FOURCC, bitcode_region, parse_chunks, read_u32};

/// Errors from applying a bitstream edit and rebuilding its container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerEditError {
    /// The input is not a structurally valid `DXBC` container with a `DXIL`
    /// chunk and resolvable bitcode.
    InvalidContainer(String),
    /// The caller's bitstream edit failed.
    Edit(String),
    /// The edited bitstream is not a valid LLVM bitstream.
    InvalidBitstream(String),
    /// A `DXIL`, `DXBC`, or chunk-table field cannot represent the new size.
    SizeOverflow(&'static str),
    /// The rebuilt bytes failed an independent structural check.
    Validation(String),
}

impl fmt::Display for ContainerEditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidContainer(reason) => write!(f, "invalid DXBC container: {reason}"),
            Self::Edit(reason) => write!(f, "bitstream edit failed: {reason}"),
            Self::InvalidBitstream(reason) => write!(f, "invalid edited bitstream: {reason}"),
            Self::SizeOverflow(field) => write!(f, "{field} exceeds its 32-bit size field"),
            Self::Validation(reason) => write!(f, "rebuilt container failed validation: {reason}"),
        }
    }
}

impl std::error::Error for ContainerEditError {}

/// The result of applying one bitstream-level edit to a `DXBC` container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerEdit {
    /// The rebuilt `DXBC` bytes.
    pub bytes: Vec<u8>,
    /// The naked LLVM bitstream before the edit.
    pub old_bitstream_len: usize,
    /// The naked LLVM bitstream after the edit.
    pub new_bitstream_len: usize,
    /// `new_bitstream_len - old_bitstream_len`. Zero means the edit fit in
    /// existing padding and no container field or chunk offset changed.
    pub bitstream_size_delta: isize,
}

fn u32_size(value: usize, field: &'static str) -> Result<u32, ContainerEditError> {
    u32::try_from(value).map_err(|_| ContainerEditError::SizeOverflow(field))
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) -> Result<(), ContainerEditError> {
    let destination = bytes.get_mut(offset..offset + 4).ok_or_else(|| {
        ContainerEditError::Validation("size field lies outside the rebuilt container".into())
    })?;
    destination.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn checked_offset(offset: usize, delta: isize) -> Result<usize, ContainerEditError> {
    let signed =
        isize::try_from(offset).map_err(|_| ContainerEditError::SizeOverflow("chunk offset"))?;
    usize::try_from(signed + delta).map_err(|_| ContainerEditError::SizeOverflow("chunk offset"))
}

/// Apply `edit` to the naked LLVM bitstream in the container's `DXIL` chunk.
///
/// `edit` receives the bitstream without the `DxilProgramHeader` and must
/// return its complete replacement. A typical closure calls
/// [`Bitstream::insert_record`] and then [`Bitstream::into_bytes`]. The
/// edited stream is parsed and its span coverage checked before any container
/// bytes are built.
///
/// If the bitstream length is unchanged, the original container layout is
/// retained byte-for-byte outside the edited bitstream. If it grows, the
/// `DXIL` payload, `DxilProgramHeader::SizeInUint32`, `BitcodeSize`, `DXIL`
/// chunk `Size`, `DXBC` total size at byte 24, and every displaced chunk
/// offset are updated. All chunks, including those after `DXIL`, are retained
/// in table order.
///
/// The 16-byte digest at bytes 4..20 is **left stale**. Nothing in the tree
/// establishes what it covers, so recomputing it would be a guess;
/// `dxil-wave32` records the same limitation.
///
/// This function does not emit the atomic lock sequence and does not relax
/// `insert_record`'s value-numbering restrictions. It only carries a
/// bitstream edit through the container format.
pub fn edit_dxil_bitstream<E, F>(bytes: &[u8], edit: F) -> Result<ContainerEdit, ContainerEditError>
where
    E: fmt::Display,
    F: FnOnce(&[u8]) -> Result<Vec<u8>, E>,
{
    let chunks = parse_chunks(bytes)
        .ok_or_else(|| ContainerEditError::InvalidContainer("chunk table did not parse".into()))?;
    let dxil_index = chunks
        .iter()
        .position(|chunk| chunk.fourcc == DXIL_FOURCC)
        .ok_or_else(|| ContainerEditError::InvalidContainer("missing DXIL chunk".into()))?;
    let dxil = &chunks[dxil_index];
    let region = bitcode_region(dxil.payload).ok_or_else(|| {
        ContainerEditError::InvalidContainer("DXIL bitcode region did not parse".into())
    })?;
    let old_bitstream = &dxil.payload[region.start..region.start + region.len];
    Bitstream::parse(old_bitstream)
        .and_then(|stream| stream.assert_span_coverage().map(|()| stream))
        .map_err(|error| ContainerEditError::InvalidBitstream(error.to_string()))?;
    let new_bitstream =
        edit(old_bitstream).map_err(|error| ContainerEditError::Edit(error.to_string()))?;
    // `BitcodeSize` and every container size field are 32-bit. Check the
    // edited stream before parsing so an oversize edit is a size refusal.
    u32_size(new_bitstream.len(), "DXIL BitcodeSize")?;
    Bitstream::parse(&new_bitstream)
        .and_then(|stream| stream.assert_span_coverage().map(|()| stream))
        .map_err(|error| ContainerEditError::InvalidBitstream(error.to_string()))?;

    let old_bitstream_len = old_bitstream.len();
    let new_bitstream_len = new_bitstream.len();
    let delta = isize::try_from(new_bitstream_len)
        .ok()
        .and_then(|new| isize::try_from(old_bitstream_len).ok().map(|old| new - old))
        .ok_or(ContainerEditError::SizeOverflow("bitstream size delta"))?;

    if delta == 0 {
        let payload_start = dxil.header_offset + CHUNK_HEADER_SIZE;
        let start = payload_start + region.start;
        let mut rebuilt = bytes.to_vec();
        rebuilt[start..start + new_bitstream_len].copy_from_slice(&new_bitstream);
        validate_container(bytes, &rebuilt, &new_bitstream, dxil_index, 0)?;
        return Ok(ContainerEdit {
            bytes: rebuilt,
            old_bitstream_len,
            new_bitstream_len,
            bitstream_size_delta: 0,
        });
    }

    let old_payload_len = dxil.payload.len();
    let new_payload_len = old_payload_len
        .checked_sub(region.len)
        .and_then(|prefix_and_suffix| prefix_and_suffix.checked_add(new_bitstream_len))
        .ok_or(ContainerEditError::SizeOverflow("DXIL payload"))?;
    let new_dxil_size = u32_size(new_payload_len, "DXIL chunk Size")?;
    let new_bitcode_size = u32_size(new_bitstream_len, "DXIL BitcodeSize")?;

    let mut rebuilt = Vec::new();
    let dxil_payload_start = dxil.header_offset + CHUNK_HEADER_SIZE;
    let dxil_end = dxil_payload_start + old_payload_len;
    rebuilt.extend_from_slice(&bytes[..dxil_payload_start]);
    rebuilt.extend_from_slice(&dxil.payload[..region.start]);
    rebuilt.extend_from_slice(&new_bitstream);
    rebuilt.extend_from_slice(&dxil.payload[region.start + region.len..]);
    rebuilt.extend_from_slice(&bytes[dxil_end..]);

    let new_total_size = u32_size(rebuilt.len(), "DXBC total size")?;
    write_u32(&mut rebuilt, 24, new_total_size)?;
    write_u32(&mut rebuilt, dxil.header_offset + 4, new_dxil_size)?;

    // A bare-bitcode fixture has no program header. Real DXIL chunks do;
    // update both sizes that describe the grown bitcode.
    if region.start != 0 {
        if new_payload_len % 4 != 0 {
            return Err(ContainerEditError::Validation(
                "grown DXIL program is not 32-bit aligned".into(),
            ));
        }
        let program_size = u32_size(new_payload_len / 4, "SizeInUint32")?;
        write_u32(&mut rebuilt, dxil_payload_start + 4, program_size)?;
        write_u32(&mut rebuilt, dxil_payload_start + 20, new_bitcode_size)?;
    }

    let chunk_count = read_u32(bytes, 28)
        .ok_or_else(|| ContainerEditError::InvalidContainer("missing chunk count".into()))?
        as usize;
    for (index, chunk) in chunks.iter().enumerate() {
        let new_offset = if index <= dxil_index {
            chunk.header_offset
        } else {
            checked_offset(chunk.header_offset, delta)?
        };
        let new_offset = u32_size(new_offset, "chunk offset")?;
        write_u32(&mut rebuilt, 32 + index * 4, new_offset)?;
    }
    debug_assert_eq!(chunk_count, chunks.len());

    validate_container(bytes, &rebuilt, &new_bitstream, dxil_index, delta)?;
    Ok(ContainerEdit {
        bytes: rebuilt,
        old_bitstream_len,
        new_bitstream_len,
        bitstream_size_delta: delta,
    })
}

fn validate_container(
    original: &[u8],
    rebuilt: &[u8],
    expected_bitstream: &[u8],
    dxil_index: usize,
    delta: isize,
) -> Result<(), ContainerEditError> {
    // Use dxbc-accc's parser, not only this crate's chunk walker.
    let inspection = dxbc_accc::inspect_dxbc(rebuilt)
        .map_err(|error| ContainerEditError::Validation(error.to_string()))?;
    if inspection.container_size as usize != rebuilt.len()
        || read_u32(rebuilt, 24) != Some(rebuilt.len() as u32)
    {
        return Err(ContainerEditError::Validation(
            "DXBC total size does not match the buffer".into(),
        ));
    }
    if rebuilt.get(4..20) != original.get(4..20) {
        return Err(ContainerEditError::Validation(
            "the stale DXBC digest was modified".into(),
        ));
    }
    let before = parse_chunks(original).ok_or_else(|| {
        ContainerEditError::Validation("input chunk table no longer parses".into())
    })?;
    let after = parse_chunks(rebuilt).ok_or_else(|| {
        ContainerEditError::Validation("rebuilt chunk table did not parse".into())
    })?;
    if before.len() != after.len() || inspection.chunks.len() != after.len() {
        return Err(ContainerEditError::Validation("chunk count changed".into()));
    }
    for (index, (old, new)) in before.iter().zip(&after).enumerate() {
        if old.fourcc != new.fourcc
            || inspection.chunks[index].fourcc != *new.fourcc
            || inspection.chunks[index].offset as usize != new.header_offset
            || inspection.chunks[index].size as usize != new.payload.len()
            || rebuilt[new.header_offset..new.header_offset + 4] != new.fourcc[..]
        {
            return Err(ContainerEditError::Validation(format!(
                "chunk {index} FourCC, size, or table offset is inconsistent"
            )));
        }
        let expected_offset = if index <= dxil_index {
            old.header_offset
        } else {
            checked_offset(old.header_offset, delta)?
        };
        if new.header_offset != expected_offset {
            return Err(ContainerEditError::Validation(format!(
                "chunk {index} moved by the wrong delta"
            )));
        }
        if index != dxil_index && old.payload != new.payload {
            return Err(ContainerEditError::Validation(format!(
                "non-DXIL chunk {index} changed"
            )));
        }
    }
    let new_dxil = &after[dxil_index];
    let region = bitcode_region(new_dxil.payload).ok_or_else(|| {
        ContainerEditError::Validation("rebuilt DXIL bitcode region is invalid".into())
    })?;
    if &new_dxil.payload[region.start..region.start + region.len] != expected_bitstream {
        return Err(ContainerEditError::Validation(
            "DXIL chunk does not contain the edited bitstream".into(),
        ));
    }
    if region.start != 0 {
        let expected_program_words = u32_size(new_dxil.payload.len() / 4, "SizeInUint32")?;
        if read_u32(new_dxil.payload, 4) != Some(expected_program_words) {
            return Err(ContainerEditError::Validation(
                "SizeInUint32 does not match the DXIL payload".into(),
            ));
        }
        if read_u32(new_dxil.payload, 20) != u32_size(expected_bitstream.len(), "BitcodeSize").ok()
        {
            return Err(ContainerEditError::Validation(
                "BitcodeSize does not match the edited bitstream".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use dxbc_accc::bitstream::{
        Bitstream, BitstreamRecord, InsertPosition, InsertedValueSemantics, RecordTarget,
    };

    use super::*;
    use crate::tests::{dxil_program, fixture, real_container_with_dxil};
    use crate::{AtomicOp, Rewrite, rewrite_atomic64_operation};

    const FUNCTION_BLOCK_ID: u64 = 12;
    const INSERTED_CODE: u64 = 62;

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

    fn function_target(stream: &Bitstream) -> RecordTarget {
        stream
            .records()
            .find(|record| record.block_id == Some(FUNCTION_BLOCK_ID))
            .map(target_for)
            .expect("FUNCTION block record")
    }

    fn insert_function_record(
        bitstream: &[u8],
        operands: &[u64],
    ) -> Result<(Vec<u8>, usize), dxbc_accc::bitstream::BitstreamError> {
        let mut stream = Bitstream::parse(bitstream)?;
        let target = function_target(&stream);
        let insertion = stream.insert_record(
            target,
            InsertPosition::Before,
            INSERTED_CODE,
            operands,
            InsertedValueSemantics::DoesNotDefineValue,
        )?;
        Ok((stream.into_bytes(), insertion.record.record_index))
    }

    fn container_with_chunks(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let table_end = 32 + chunks.len() * 4;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"DXBC");
        bytes.extend_from_slice(&[0xA5; 16]);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
        let mut offset = table_end;
        for (_, payload) in chunks {
            bytes.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += CHUNK_HEADER_SIZE + payload.len();
        }
        for (fourcc, payload) in chunks {
            bytes.extend_from_slice(*fourcc);
            bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            bytes.extend_from_slice(payload);
        }
        let total = bytes.len() as u32;
        bytes[24..28].copy_from_slice(&total.to_le_bytes());
        bytes
    }

    #[test]
    fn growing_function_insertion_rebuilds_a_real_dxil_container() {
        let bitcode = fixture("dxc_atomic64_buffer");
        let original = real_container_with_dxil(&bitcode);
        let (expected_bitstream, inserted_index) = insert_function_record(&bitcode, &[0]).unwrap();
        assert_eq!(expected_bitstream.len(), bitcode.len() + 4);
        let before_records = snapshot(&Bitstream::parse(&bitcode).unwrap());

        let edited = edit_dxil_bitstream(&original, |old| {
            insert_function_record(old, &[0]).map(|(bytes, _)| bytes)
        })
        .unwrap();
        assert_eq!(edited.bitstream_size_delta, 4);
        assert_eq!(edited.old_bitstream_len, bitcode.len());
        assert_eq!(edited.new_bitstream_len, expected_bitstream.len());
        assert_eq!(edited.bytes.len(), original.len() + 4);
        assert_eq!(read_u32(&edited.bytes, 24), Some(edited.bytes.len() as u32));
        assert_eq!(&edited.bytes[4..20], &original[4..20]);

        let info = dxbc_accc::inspect_dxbc(&edited.bytes).unwrap();
        assert_eq!(info.container_size as usize, edited.bytes.len());
        assert_eq!(info.chunks.len(), 1);
        assert_eq!(info.dxil_size, 24 + expected_bitstream.len() as u32);
        let dxil = &info.chunks[0];
        assert_eq!(dxil.fourcc, *DXIL_FOURCC);
        let payload_start = dxil.offset as usize + CHUNK_HEADER_SIZE;
        let payload = &edited.bytes[payload_start..payload_start + dxil.size as usize];
        assert_eq!(read_u32(payload, 4), Some(payload.len() as u32 / 4));
        assert_eq!(read_u32(payload, 20), Some(expected_bitstream.len() as u32));
        let actual_bitstream = dxbc_accc::dxil_bitcode_bytes(&edited.bytes)
            .unwrap()
            .unwrap();
        assert_eq!(actual_bitstream, expected_bitstream);
        let stream = Bitstream::parse(actual_bitstream).unwrap();
        stream.assert_span_coverage().unwrap();
        let after_records = snapshot(&stream);
        assert_eq!(after_records.len(), before_records.len() + 1);
        assert_eq!(after_records[inserted_index].code, INSERTED_CODE);
        assert_eq!(after_records[inserted_index].operands, vec![0]);
        let mut retained = after_records;
        retained.remove(inserted_index);
        assert_eq!(retained, before_records);
    }

    #[test]
    fn a_zero_operand_insertion_fits_padding_and_short_circuits() {
        // Measured on the committed fixture: code 62 with no operands fits
        // existing FUNCTION/MODULE padding. The byte length and every
        // container size/offset field stay unchanged.
        let bitcode = fixture("dxc_atomic64_buffer");
        let original = real_container_with_dxil(&bitcode);
        let (expected_bitstream, inserted_index) = insert_function_record(&bitcode, &[]).unwrap();
        assert_eq!(expected_bitstream.len(), bitcode.len());
        let edited = edit_dxil_bitstream(&original, |old| {
            insert_function_record(old, &[]).map(|(bytes, _)| bytes)
        })
        .unwrap();
        assert_eq!(edited.bitstream_size_delta, 0);
        assert_eq!(edited.bytes.len(), original.len());
        assert_eq!(read_u32(&edited.bytes, 24), read_u32(&original, 24));
        assert_eq!(&edited.bytes[4..20], &original[4..20]);
        let info = dxbc_accc::inspect_dxbc(&edited.bytes).unwrap();
        assert_eq!(info.chunks[0].offset, 36);
        assert_eq!(info.dxil_size, 24 + bitcode.len() as u32);
        let stream = Bitstream::parse(
            dxbc_accc::dxil_bitcode_bytes(&edited.bytes)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        stream.assert_span_coverage().unwrap();
        assert_eq!(stream.as_bytes(), expected_bitstream);
        assert_eq!(
            stream.records().nth(inserted_index).unwrap().code,
            INSERTED_CODE
        );
    }

    #[test]
    fn a_later_chunk_moves_by_the_growth_delta() {
        let bitcode = fixture("dx64");
        let dxil = dxil_program(&bitcode);
        let trailing_payload = b"later chunk payload";
        let original = container_with_chunks(&[(DXIL_FOURCC, &dxil), (b"TST0", trailing_payload)]);
        let old_info = dxbc_accc::inspect_dxbc(&original).unwrap();
        let (expected_bitstream, _) = insert_function_record(&bitcode, &[0]).unwrap();
        assert!(expected_bitstream.len() > bitcode.len());
        let delta = expected_bitstream.len() - bitcode.len();

        let edited = edit_dxil_bitstream(&original, |old| {
            insert_function_record(old, &[0]).map(|(bytes, _)| bytes)
        })
        .unwrap();
        let info = dxbc_accc::inspect_dxbc(&edited.bytes).unwrap();
        assert_eq!(info.chunks.len(), 2);
        assert_eq!(info.chunks[0].offset, old_info.chunks[0].offset);
        assert_eq!(info.chunks[1].fourcc, *b"TST0");
        assert_eq!(
            info.chunks[1].offset,
            old_info.chunks[1].offset + delta as u32
        );
        let trailing_offset = info.chunks[1].offset as usize;
        assert_eq!(&edited.bytes[trailing_offset..trailing_offset + 4], b"TST0");
        let payload_start = trailing_offset + CHUNK_HEADER_SIZE;
        assert_eq!(
            &edited.bytes[payload_start..payload_start + trailing_payload.len()],
            trailing_payload
        );
        assert_eq!(read_u32(&edited.bytes, 24), Some(edited.bytes.len() as u32));
        assert_eq!(&edited.bytes[4..20], &original[4..20]);
        assert_eq!(
            dxbc_accc::dxil_bitcode_bytes(&edited.bytes)
                .unwrap()
                .unwrap(),
            expected_bitstream
        );
    }

    #[test]
    fn an_edit_that_overflows_a_u32_size_is_refused() {
        let bitcode = fixture("dx64");
        let original = real_container_with_dxil(&bitcode);
        let error = edit_dxil_bitstream(&original, |_old| {
            Ok::<_, Infallible>(vec![0u8; u32::MAX as usize + 1])
        })
        .unwrap_err();
        assert!(
            matches!(error, ContainerEditError::SizeOverflow(_)),
            "{error}"
        );
        assert!(error.to_string().contains("32-bit"), "{error}");
    }

    #[test]
    fn the_in_place_atomic_rewrite_remains_byte_identical() {
        let original = real_container_with_dxil(&fixture("dx64"));
        match rewrite_atomic64_operation(&original, AtomicOp::And) {
            Rewrite::Rewritten { bytes, containers } => {
                assert_eq!(containers, 1);
                assert_eq!(bytes, original);
            }
            other => panic!("expected byte-identical in-place rewrite, got {other}"),
        }
    }
}
