//! The GPU code of one stage from a console shader container.
//!
//! A console container is a DXBC file whose DXIL part carries no bitcode. The console code is in
//! an `XBCH` record: magic, version, compressed size (u64), uncompressed size (u64), then a zlib
//! stream. It inflates to an `FSSM` block: a 16-byte header (magic, version, size), then offsets
//! relative to the end of that header. One of the per-stage slots at 0x18..0x78 is not
//! 0xDEADBEEF filler and locates the stage record, whose first two u64 fields are the code offset
//! and size. The code starts with 12-byte header records (a VOP3 word whose top half is 0xD580,
//! `v_nop` with a literal) before the first instruction.
//!
//! These are inferences from containers of the project-authorized target build (AGENTS.md
//! section 6), checked by the synthetic container in the tests below.

use crate::inflate::zlib_inflate;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerError {
    NoXbch,
    BadXbch(&'static str),
    NoStageRecord,
    BadCode(&'static str),
}

impl fmt::Display for ContainerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoXbch => write!(f, "container has no XBCH record"),
            Self::BadXbch(why) => write!(f, "XBCH record: {why}"),
            Self::NoStageRecord => write!(f, "FSSM block has no stage record"),
            Self::BadCode(why) => write!(f, "stage code: {why}"),
        }
    }
}

impl std::error::Error for ContainerError {}

const HEADER_RECORD_TOP: u32 = 0xD580;
const FILLER: u64 = 0xDEAD_BEEF_DEAD_BEEF;
const MAX_FSSM: usize = 64 << 20;

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// The stage code inside a console container, header records included.
pub fn container_code(blob: &[u8]) -> Result<Vec<u8>, ContainerError> {
    let at = blob
        .windows(4)
        .position(|w| w == b"XBCH")
        .ok_or(ContainerError::NoXbch)?;
    let csize = u64_at(blob, at + 8).ok_or(ContainerError::BadXbch("truncated header"))? as usize;
    let usize_ = u64_at(blob, at + 16).ok_or(ContainerError::BadXbch("truncated header"))? as usize;
    let stream = blob
        .get(at + 24..at.saturating_add(24).saturating_add(csize))
        .ok_or(ContainerError::BadXbch("compressed size past the end"))?;
    let fssm = zlib_inflate(stream, usize_.min(MAX_FSSM))
        .map_err(|_| ContainerError::BadXbch("zlib stream"))?;
    if fssm.len() != usize_ || fssm.get(..4) != Some(b"FSSM") {
        return Err(ContainerError::BadXbch("does not inflate to an FSSM block"));
    }
    const BASE: usize = 16;
    let record = (0x18..0x78)
        .step_by(8)
        .filter_map(|slot| u64_at(&fssm, slot))
        .find(|&v| v != FILLER)
        .ok_or(ContainerError::NoStageRecord)? as usize
        + BASE;
    let offset = u64_at(&fssm, record).ok_or(ContainerError::NoStageRecord)? as usize;
    let size = u64_at(&fssm, record + 8).ok_or(ContainerError::NoStageRecord)? as usize;
    let code = fssm
        .get(BASE + offset..BASE + offset + size)
        .ok_or(ContainerError::BadCode("outside the FSSM block"))?;
    if code.len() < 12 || u32_at(code, 0).map(|w| w >> 16) != Some(HEADER_RECORD_TOP) {
        return Err(ContainerError::BadCode(
            "does not start with the expected header records",
        ));
    }
    Ok(code.to_vec())
}

/// The instruction words of a stage: from a console container (`DXBC` magic) or a raw code blob,
/// with the leading 12-byte header records skipped.
pub fn code_words(blob: &[u8]) -> Result<Vec<u32>, ContainerError> {
    let code = if blob.get(..4) == Some(b"DXBC") {
        container_code(blob)?
    } else {
        blob.to_vec()
    };
    let mut at = 0;
    while at + 12 <= code.len() && u32_at(&code, at).map(|w| w >> 16) == Some(HEADER_RECORD_TOP) {
        at += 12;
    }
    Ok(code[at..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adler32(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in data {
            a = (a + u32::from(byte)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    /// zlib stream with one stored block (no compression), built by hand.
    fn stored(data: &[u8]) -> Vec<u8> {
        let len = data.len() as u16;
        let mut s = vec![0x78, 0x01, 0x01];
        s.extend_from_slice(&len.to_le_bytes());
        s.extend_from_slice(&(!len).to_le_bytes());
        s.extend_from_slice(data);
        s.extend_from_slice(&adler32(data).to_be_bytes());
        s
    }

    /// A container laid out as the module comment describes: one header record, then two
    /// instruction words, the stage record in slot 0x30.
    fn container(code_words_after_header: &[u32]) -> Vec<u8> {
        let mut code = Vec::new();
        code.extend_from_slice(&0xD580_0000u32.to_le_bytes());
        code.extend_from_slice(&[0u8; 8]);
        for w in code_words_after_header {
            code.extend_from_slice(&w.to_le_bytes());
        }
        let mut fssm = vec![0u8; 0x100];
        fssm[..4].copy_from_slice(b"FSSM");
        for slot in (0x18..0x78).step_by(8) {
            fssm[slot..slot + 8].copy_from_slice(&FILLER.to_le_bytes());
        }
        let record = 0x80usize; // relative to byte 16
        fssm[0x30..0x38].copy_from_slice(&(record as u64).to_le_bytes());
        let code_offset = 0xA0u64;
        fssm[16 + record..16 + record + 8].copy_from_slice(&code_offset.to_le_bytes());
        fssm[16 + record + 8..16 + record + 16].copy_from_slice(&(code.len() as u64).to_le_bytes());
        fssm.resize(16 + code_offset as usize, 0);
        fssm.extend_from_slice(&code);
        let stream = stored(&fssm);
        let mut blob = b"DXBC".to_vec();
        blob.extend_from_slice(&[0u8; 28]);
        blob.extend_from_slice(b"XBCH");
        blob.extend_from_slice(&1u32.to_le_bytes());
        blob.extend_from_slice(&(stream.len() as u64).to_le_bytes());
        blob.extend_from_slice(&(fssm.len() as u64).to_le_bytes());
        blob.extend_from_slice(&stream);
        blob
    }

    #[test]
    fn finds_the_stage_code_and_skips_header_records() {
        let blob = container(&[0xBF81_0000, 0x1234_5678]);
        assert_eq!(code_words(&blob).unwrap(), vec![0xBF81_0000, 0x1234_5678]);
    }

    #[test]
    fn raw_code_blobs_pass_through() {
        let mut raw = 0xD580_0000u32.to_le_bytes().to_vec();
        raw.extend_from_slice(&[0u8; 8]);
        raw.extend_from_slice(&0xBF81_0000u32.to_le_bytes());
        assert_eq!(code_words(&raw).unwrap(), vec![0xBF81_0000]);
    }

    #[test]
    fn reports_what_is_missing() {
        assert_eq!(
            code_words(b"DXBC without a record"),
            Err(ContainerError::NoXbch)
        );
        let mut blob = container(&[0xBF81_0000]);
        let at = blob.windows(4).position(|w| w == b"XBCH").unwrap();
        blob[at + 24] = 0; // break the zlib header
        assert!(matches!(code_words(&blob), Err(ContainerError::BadXbch(_))));
    }
}
