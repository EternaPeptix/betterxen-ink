//! Track A / F: Clean-room PE32+ static import & compatibility classifier.
//!
//! Categorizes PE32+ imported DLLs by BetterXen ownership track (A-E) without
//! executing the binary or embedding any title-specific metadata.

use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ShimTrack {
    WineBuiltin,
    TrackAWin32Bridge,
    TrackBMemoryStorage,
    TrackCGraphics,
    TrackEPlatformAudio,
    BundledOrUnknown,
}

impl fmt::Display for ShimTrack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WineBuiltin => write!(f, "Wine / CrossOver built-in"),
            Self::TrackAWin32Bridge => write!(f, "Track A (win32_bridge)"),
            Self::TrackBMemoryStorage => write!(f, "Track B (xmem / XCRDAPI)"),
            Self::TrackCGraphics => write!(f, "Track C (d3d12_xs / xg_xs)"),
            Self::TrackEPlatformAudio => write!(f, "Track E (xgameruntime / GameInput / audio)"),
            Self::BundledOrUnknown => write!(f, "Bundled / Third-party"),
        }
    }
}

pub fn classify_dll(dll_name: &str) -> ShimTrack {
    let lower = dll_name.to_ascii_lowercase();
    match lower.as_str() {
        "d3d12_xs.dll" | "d3d12_x.dll" | "xg_xs.dll" | "xg_x.dll" => ShimTrack::TrackCGraphics,
        "xmem.dll" | "xcrdapi.dll" | "dstorage.dll" | "dstoragecore.dll" => {
            ShimTrack::TrackBMemoryStorage
        }
        "xgameruntime.dll" | "gameinput.dll" | "acphal.dll" | "xapu.dll" | "chad.dll" => {
            ShimTrack::TrackEPlatformAudio
        }
        s if s.starts_with("api-ms-win-core-psm-appnotify-")
            || s.starts_with("ext-ms-win-rtcore-ntuser-") =>
        {
            ShimTrack::TrackAWin32Bridge
        }
        s if s.starts_with("api-ms-win-")
            || matches!(
                s,
                "kernel32.dll"
                    | "ntdll.dll"
                    | "user32.dll"
                    | "gdi32.dll"
                    | "advapi32.dll"
                    | "bcrypt.dll"
                    | "crypt32.dll"
                    | "ws2_32.dll"
                    | "winhttp.dll"
                    | "ole32.dll"
                    | "rpcrt4.dll"
                    | "mfplat.dll"
                    | "mfreadwrite.dll"
                    | "xaudio2_9.dll"
                    | "msvcp140.dll"
                    | "vcruntime140.dll"
                    | "vcruntime140_1.dll"
                    | "ucrtbase.dll"
            ) =>
        {
            ShimTrack::WineBuiltin
        }
        _ => ShimTrack::BundledOrUnknown,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeSummary {
    pub image_base: u64,
    pub size_of_image: u32,
    pub entry_point_rva: u32,
    pub section_count: u16,
    pub imports: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    NotPe32Plus(&'static str),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPe32Plus(msg) => write!(f, "invalid PE32+ image: {msg}"),
        }
    }
}

impl std::error::Error for ProbeError {}

fn u16_le(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn u32_le(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn u64_le(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_cstr(b: &[u8], off: usize) -> Option<String> {
    let tail = b.get(off..)?;
    let end = tail.iter().position(|&c| c == 0)?;
    Some(String::from_utf8_lossy(&tail[..end]).into_owned())
}

struct Section {
    vaddr: u32,
    vsize: u32,
    raw_ptr: u32,
    raw_size: u32,
}

fn rva_to_off(sections: &[Section], rva: u32) -> Option<usize> {
    rva_to_off_bounded(sections, rva).map(|(off, _)| off)
}

/// Map an RVA to a file offset and report how many raw bytes remain in that
/// section from the mapped offset. The bound lets callers walk a table without
/// leaving the section that contains it.
fn rva_to_off_bounded(sections: &[Section], rva: u32) -> Option<(usize, usize)> {
    for s in sections {
        let span = s.vsize.max(s.raw_size);
        if rva >= s.vaddr && rva < s.vaddr.saturating_add(span) {
            let delta = rva - s.vaddr;
            if delta < s.raw_size {
                let off = (s.raw_ptr as usize).checked_add(delta as usize)?;
                let remaining = (s.raw_size as usize).checked_sub(delta as usize)?;
                return Some((off, remaining));
            }
        }
    }
    None
}

/// Parse PE32+ headers and standard import directory from raw image bytes.
pub fn probe_pe32_plus(bytes: &[u8]) -> Result<PeSummary, ProbeError> {
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        return Err(ProbeError::NotPe32Plus("missing MZ header"));
    }
    let pe_off = u32_le(bytes, 0x3C).ok_or(ProbeError::NotPe32Plus("missing e_lfanew"))? as usize;
    if bytes.get(pe_off..pe_off + 4) != Some(b"PE\0\0") {
        return Err(ProbeError::NotPe32Plus("missing PE signature"));
    }
    let coff = pe_off + 4;
    let machine = u16_le(bytes, coff).ok_or(ProbeError::NotPe32Plus("truncated COFF"))?;
    if machine != 0x8664 {
        return Err(ProbeError::NotPe32Plus("not x86-64 machine"));
    }
    let section_count = u16_le(bytes, coff + 2).ok_or(ProbeError::NotPe32Plus("sections"))?;
    let opt_size = u16_le(bytes, coff + 16).ok_or(ProbeError::NotPe32Plus("opt_size"))? as usize;
    let opt = coff + 20;
    let magic = u16_le(bytes, opt).ok_or(ProbeError::NotPe32Plus("opt magic"))?;
    if magic != 0x020B {
        return Err(ProbeError::NotPe32Plus("not PE32+ (0x020B)"));
    }

    let entry_point_rva = u32_le(bytes, opt + 16).ok_or(ProbeError::NotPe32Plus("entry"))?;
    let image_base = u64_le(bytes, opt + 24).ok_or(ProbeError::NotPe32Plus("image_base"))?;
    let size_of_image = u32_le(bytes, opt + 56).ok_or(ProbeError::NotPe32Plus("size_of_image"))?;
    let num_rvas = u32_le(bytes, opt + 108).ok_or(ProbeError::NotPe32Plus("num_rvas"))?;

    // The import data directory is entry index 1, an 8-byte RVA/size pair at
    // optional-header offset 112 + 8. Microsoft's PE format requires probes to
    // honour both NumberOfRvaAndSizes and SizeOfOptionalHeader, so the entry is
    // validated while the optional header is read: a short optional header must
    // not let the read fall through into the section table.
    const IMPORT_DIR_INDEX: u32 = 1;
    const IMPORT_DIR_OFF: usize = 112 + 8;
    let mut import_dir: Option<(u32, u32)> = None;
    if num_rvas > IMPORT_DIR_INDEX {
        let entry = bytes
            .get(opt + IMPORT_DIR_OFF..opt + IMPORT_DIR_OFF + 8)
            .ok_or(ProbeError::NotPe32Plus("truncated import directory"))?;
        if IMPORT_DIR_OFF + 8 > opt_size {
            return Err(ProbeError::NotPe32Plus(
                "import directory outside SizeOfOptionalHeader",
            ));
        }
        let rva = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
        let size = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
        import_dir = Some((rva, size));
    }

    let sec_base = opt + opt_size;
    let section_table_size = (section_count as usize)
        .checked_mul(40)
        .ok_or(ProbeError::NotPe32Plus("section table size overflow"))?;
    bytes
        .get(sec_base..sec_base + section_table_size)
        .ok_or(ProbeError::NotPe32Plus("truncated section table"))?;
    let mut sections = Vec::with_capacity(section_count as usize);
    for i in 0..section_count as usize {
        let so = sec_base + i * 40;
        let vsize = u32_le(bytes, so + 8).ok_or(ProbeError::NotPe32Plus("sec vsize"))?;
        let vaddr = u32_le(bytes, so + 12).ok_or(ProbeError::NotPe32Plus("sec vaddr"))?;
        let raw_size = u32_le(bytes, so + 16).ok_or(ProbeError::NotPe32Plus("sec raw_size"))?;
        let raw_ptr = u32_le(bytes, so + 20).ok_or(ProbeError::NotPe32Plus("sec raw_ptr"))?;
        sections.push(Section {
            vaddr,
            vsize,
            raw_ptr,
            raw_size,
        });
    }

    let mut imports: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some((imp_rva, imp_size)) = import_dir
        && imp_rva != 0
        && let Some((mut desc_off, section_bytes_left)) = rva_to_off_bounded(&sections, imp_rva)
    {
        // Bound the 20-byte IMAGE_IMPORT_DESCRIPTOR walk by BOTH the
        // declared directory Size and the section's raw bytes, whichever
        // ends first, so descriptors past the directory are not reported.
        let mut desc_bytes_left = section_bytes_left.min(imp_size as usize);
        while desc_bytes_left >= 20 {
            let (Some(orig_thunk), Some(name_rva), Some(first_thunk)) = (
                u32_le(bytes, desc_off),
                u32_le(bytes, desc_off + 12),
                u32_le(bytes, desc_off + 16),
            ) else {
                break;
            };
            if orig_thunk == 0 && name_rva == 0 && first_thunk == 0 {
                break;
            }
            if let Some(name_off) = rva_to_off(&sections, name_rva)
                && let Some(dll) = read_cstr(bytes, name_off)
            {
                let thunk_rva = if orig_thunk != 0 {
                    orig_thunk
                } else {
                    first_thunk
                };
                let mut syms = Vec::new();
                if let Some(mut toff) = rva_to_off(&sections, thunk_rva) {
                    while let Some(entry) = u64_le(bytes, toff) {
                        if entry == 0 {
                            break;
                        }
                        if (entry & (1u64 << 63)) != 0 {
                            syms.push(format!("ORDINAL:{}", entry & 0xFFFF));
                        } else if let Some(hint_off) =
                            rva_to_off(&sections, (entry & 0x7FFF_FFFF) as u32)
                            && let Some(sym) = read_cstr(bytes, hint_off + 2)
                        {
                            syms.push(sym);
                        }
                        toff += 8;
                    }
                }
                imports.entry(dll).or_default().extend(syms);
            }
            desc_off += 20;
            desc_bytes_left -= 20;
        }
    }

    Ok(PeSummary {
        image_base,
        size_of_image,
        entry_point_rva,
        section_count,
        imports,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PE_OFF: usize = 0x80;
    const COFF: usize = PE_OFF + 4;
    const OPT: usize = COFF + 20;
    const OPT_SIZE: usize = 0xF0;
    const SEC: usize = OPT + OPT_SIZE;
    const SECTION_RVA: u32 = 0x1000;
    const RAW_PTR: u32 = 0x200;

    fn put_u16(bytes: &mut [u8], off: usize, value: u16) {
        bytes[off..off + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(bytes: &mut [u8], off: usize, value: u32) {
        bytes[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u64(bytes: &mut [u8], off: usize, value: u64) {
        bytes[off..off + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn write_section(bytes: &mut [u8], base: usize, rva: u32, raw_ptr: u32, raw_size: u32) {
        bytes[base..base + 8].copy_from_slice(b".rdata\0\0");
        put_u32(bytes, base + 8, raw_size);
        put_u32(bytes, base + 12, rva);
        put_u32(bytes, base + 16, raw_size);
        put_u32(bytes, base + 20, raw_ptr);
    }

    fn minimal_pe32_plus() -> Vec<u8> {
        let mut bytes = vec![0u8; 0x400];
        bytes[0..2].copy_from_slice(b"MZ");
        put_u32(&mut bytes, 0x3C, PE_OFF as u32);
        bytes[PE_OFF..PE_OFF + 4].copy_from_slice(b"PE\0\0");
        put_u16(&mut bytes, COFF, 0x8664);
        put_u16(&mut bytes, COFF + 2, 1);
        put_u16(&mut bytes, COFF + 16, OPT_SIZE as u16);
        put_u16(&mut bytes, OPT, 0x020B);
        put_u32(&mut bytes, OPT + 16, 0x1234);
        put_u64(&mut bytes, OPT + 24, 0x0000_0001_4000_0000);
        put_u32(&mut bytes, OPT + 56, 0x2000);
        put_u32(&mut bytes, OPT + 108, 16);
        write_section(&mut bytes, SEC, SECTION_RVA, RAW_PTR, 0x200);
        bytes
    }

    fn two_import_pe32_plus() -> Vec<u8> {
        let mut bytes = minimal_pe32_plus();
        let import_rva = SECTION_RVA;
        put_u32(&mut bytes, OPT + 112 + 8, import_rva);
        put_u32(&mut bytes, OPT + 112 + 12, 0x140);

        // Two descriptors followed by the required all-zero terminator.
        put_u32(&mut bytes, RAW_PTR as usize, SECTION_RVA + 0x80);
        put_u32(&mut bytes, RAW_PTR as usize + 12, SECTION_RVA + 0x40);
        put_u32(&mut bytes, RAW_PTR as usize + 16, SECTION_RVA + 0x80);
        put_u32(&mut bytes, RAW_PTR as usize + 20, SECTION_RVA + 0xA0);
        put_u32(&mut bytes, RAW_PTR as usize + 32, SECTION_RVA + 0x50);
        put_u32(&mut bytes, RAW_PTR as usize + 36, SECTION_RVA + 0xA0);

        bytes[RAW_PTR as usize + 0x40..RAW_PTR as usize + 0x4A].copy_from_slice(b"ALPHA.DLL\0");
        bytes[RAW_PTR as usize + 0x50..RAW_PTR as usize + 0x59].copy_from_slice(b"BETA.DLL\0");

        put_u64(
            &mut bytes,
            RAW_PTR as usize + 0x80,
            u64::from(SECTION_RVA + 0x60),
        );
        put_u64(&mut bytes, RAW_PTR as usize + 0x88, 0);
        put_u64(&mut bytes, RAW_PTR as usize + 0xA0, (1u64 << 63) | 7);
        put_u64(&mut bytes, RAW_PTR as usize + 0xA8, 0);

        put_u16(&mut bytes, RAW_PTR as usize + 0x60, 0x1234);
        bytes[RAW_PTR as usize + 0x62..RAW_PTR as usize + 0x6C].copy_from_slice(b"NamedFunc\0");
        bytes
    }

    /// Two sections: an import-descriptor section holding exactly two
    /// descriptors and no terminator, and a data section for names and thunks.
    /// Ellipsis bytes just past the descriptor section spell a third valid
    /// descriptor, so an unbounded walk reports a DLL that is not imported.
    fn import_table_without_terminator_pe32_plus() -> Vec<u8> {
        const DATA_RVA: u32 = SECTION_RVA + 0x1000;
        const DATA_PTR: u32 = 0x300;

        let mut bytes = minimal_pe32_plus();
        put_u16(&mut bytes, COFF + 2, 2);
        write_section(&mut bytes, SEC, SECTION_RVA, RAW_PTR, 40);
        write_section(&mut bytes, SEC + 40, DATA_RVA, DATA_PTR, 0x100);
        put_u32(&mut bytes, OPT + 112 + 8, SECTION_RVA);
        // Declare the directory to cover the whole descriptor section, so the
        // section bound (not the Size) is what this fixture exercises.
        put_u32(&mut bytes, OPT + 112 + 12, 40);

        for (base, dll_rva, thunk_rva) in [
            (RAW_PTR as usize, DATA_RVA, DATA_RVA + 0x80),
            (RAW_PTR as usize + 20, DATA_RVA + 0x20, DATA_RVA + 0xA0),
        ] {
            put_u32(&mut bytes, base, thunk_rva);
            put_u32(&mut bytes, base + 12, dll_rva);
            put_u32(&mut bytes, base + 16, thunk_rva);
        }

        // A third, entirely valid descriptor just past the section boundary.
        put_u32(&mut bytes, RAW_PTR as usize + 40, DATA_RVA + 0xC0);
        put_u32(&mut bytes, RAW_PTR as usize + 52, DATA_RVA + 0x40);
        put_u32(&mut bytes, RAW_PTR as usize + 56, DATA_RVA + 0xC0);

        for (delta, name) in [
            (0x00, &b"ONE.DLL\0"[..]),
            (0x20, &b"TWO.DLL\0"[..]),
            (0x40, &b"THREE.DLL\0"[..]),
        ] {
            let off = DATA_PTR as usize + delta;
            bytes[off..off + name.len()].copy_from_slice(name);
        }
        for (delta, ordinal) in [(0x80, 1u64), (0xA0, 2), (0xC0, 3)] {
            let off = DATA_PTR as usize + delta;
            put_u64(&mut bytes, off, (1u64 << 63) | ordinal);
            put_u64(&mut bytes, off + 8, 0);
        }
        bytes
    }

    #[test]
    fn classifies_tracks_accurately() {
        assert_eq!(classify_dll("d3d12_xs.dll"), ShimTrack::TrackCGraphics);
        assert_eq!(classify_dll("xg_xs.dll"), ShimTrack::TrackCGraphics);
        assert_eq!(classify_dll("xmem.dll"), ShimTrack::TrackBMemoryStorage);
        assert_eq!(classify_dll("XCRDAPI.dll"), ShimTrack::TrackBMemoryStorage);
        assert_eq!(
            classify_dll("xgameruntime.dll"),
            ShimTrack::TrackEPlatformAudio
        );
        assert_eq!(classify_dll("AcpHal.dll"), ShimTrack::TrackEPlatformAudio);
        assert_eq!(
            classify_dll("api-ms-win-core-psm-appnotify-l1-1-0.dll"),
            ShimTrack::TrackAWin32Bridge
        );
        assert_eq!(
            classify_dll("ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0.dll"),
            ShimTrack::TrackAWin32Bridge
        );
        assert_eq!(classify_dll("KERNEL32.dll"), ShimTrack::WineBuiltin);
    }

    #[test]
    fn parses_minimal_pe32_plus_without_imports() {
        let summary = probe_pe32_plus(&minimal_pe32_plus()).unwrap();
        assert_eq!(summary.entry_point_rva, 0x1234);
        assert_eq!(summary.image_base, 0x0000_0001_4000_0000);
        assert_eq!(summary.size_of_image, 0x2000);
        assert_eq!(summary.section_count, 1);
        assert!(summary.imports.is_empty());
    }

    #[test]
    fn parses_named_and_ordinal_imports_from_two_dlls() {
        let summary = probe_pe32_plus(&two_import_pe32_plus()).unwrap();
        let expected = BTreeMap::from([
            ("ALPHA.DLL".to_owned(), vec!["NamedFunc".to_owned()]),
            ("BETA.DLL".to_owned(), vec!["ORDINAL:7".to_owned()]),
        ]);
        assert_eq!(summary.imports, expected);
    }

    #[test]
    fn rejects_truncation_at_every_header_boundary() {
        let image = minimal_pe32_plus();
        for len in 0..=0x100 {
            let result = std::panic::catch_unwind(|| probe_pe32_plus(&image[..len]));
            assert!(result.is_ok(), "panic at truncation 0x{len:X}");
            assert!(result.unwrap().is_err(), "accepted truncation 0x{len:X}");
        }
    }

    #[test]
    fn rejects_section_rva_mapping_that_would_wrap_u32() {
        let mut image = minimal_pe32_plus();
        put_u32(&mut image, OPT + 112 + 8, SECTION_RVA + 1);
        put_u32(&mut image, SEC + 20, u32::MAX);
        let result = std::panic::catch_unwind(|| probe_pe32_plus(&image));
        assert!(result.is_ok(), "raw pointer addition panicked");
        assert!(result.unwrap().unwrap().imports.is_empty());
    }

    #[test]
    fn rejects_section_count_larger_than_file() {
        let mut image = minimal_pe32_plus();
        put_u16(&mut image, COFF + 2, u16::MAX);
        assert_eq!(
            probe_pe32_plus(&image).unwrap_err(),
            ProbeError::NotPe32Plus("truncated section table")
        );
    }

    #[test]
    fn rejects_pe32_magic() {
        let mut image = minimal_pe32_plus();
        put_u16(&mut image, OPT, 0x010B);
        assert_eq!(
            probe_pe32_plus(&image).unwrap_err(),
            ProbeError::NotPe32Plus("not PE32+ (0x020B)")
        );
    }

    #[test]
    fn import_directory_outside_all_sections_is_safe() {
        let mut image = minimal_pe32_plus();
        put_u32(&mut image, OPT + 112 + 8, 0x8000);
        let summary = probe_pe32_plus(&image).unwrap();
        assert!(summary.imports.is_empty());
    }

    #[test]
    fn rejects_truncated_import_directory() {
        let mut image = minimal_pe32_plus();
        // An empty section table that fits, an optional header long enough to
        // declare the import entry, and a file cut after two of the entry's
        // RVA bytes.
        put_u16(&mut image, COFF + 2, 0);
        put_u16(&mut image, COFF + 16, 0xE0);
        image.truncate(OPT + 112 + 8 + 2);
        assert_eq!(
            probe_pe32_plus(&image).unwrap_err(),
            ProbeError::NotPe32Plus("truncated import directory")
        );
    }

    #[test]
    fn bounds_unterminated_import_descriptor_walk() {
        let summary = probe_pe32_plus(&import_table_without_terminator_pe32_plus()).unwrap();
        let expected = BTreeMap::from([
            ("ONE.DLL".to_owned(), vec!["ORDINAL:1".to_owned()]),
            ("TWO.DLL".to_owned(), vec!["ORDINAL:2".to_owned()]),
        ]);
        assert_eq!(summary.imports, expected);
    }

    /// (a) A short SizeOfOptionalHeader puts the import data-directory entry
    /// past the end of the optional header, so its 8 bytes would otherwise be
    /// read from the section table. The entry index is still within
    /// NumberOfRvaAndSizes, so only the SizeOfOptionalHeader check rejects it.
    #[test]
    fn rejects_import_directory_outside_short_optional_header() {
        let mut image = two_import_pe32_plus();
        // Import entry spans optional-header offsets 120..128; declare the
        // optional header to end at 120, inside the entry.
        put_u16(&mut image, COFF + 16, 120);
        assert_eq!(
            probe_pe32_plus(&image).unwrap_err(),
            ProbeError::NotPe32Plus("import directory outside SizeOfOptionalHeader")
        );

        // One byte short of the full 8-byte entry is still out of range.
        let mut image = two_import_pe32_plus();
        put_u16(&mut image, COFF + 16, 127);
        assert_eq!(
            probe_pe32_plus(&image).unwrap_err(),
            ProbeError::NotPe32Plus("import directory outside SizeOfOptionalHeader")
        );

        // Exactly 128 bytes covers the whole entry, so the import directory is
        // read normally. The section table now starts at OPT + 128, so write it
        // there for this size.
        let mut image = two_import_pe32_plus();
        put_u16(&mut image, COFF + 16, 128);
        write_section(&mut image, OPT + 128, SECTION_RVA, RAW_PTR, 0x200);
        let summary = probe_pe32_plus(&image).unwrap();
        assert!(summary.imports.contains_key("ALPHA.DLL"));
        assert!(summary.imports.contains_key("BETA.DLL"));
    }

    /// NumberOfRvaAndSizes == 1 means only entry 0 (export) is declared, so the
    /// import entry (index 1) must not be probed even though its bytes are
    /// present and inside SizeOfOptionalHeader.
    #[test]
    fn ignores_import_directory_beyond_number_of_rva_and_sizes() {
        let mut image = two_import_pe32_plus();
        put_u32(&mut image, OPT + 108, 1);
        let summary = probe_pe32_plus(&image).unwrap();
        assert!(summary.imports.is_empty());
    }

    /// (b) The declared import directory Size is shorter than the containing
    /// section, so descriptors past the declared size must not be reported even
    /// though they are valid and inside the section's raw bytes.
    #[test]
    fn bounds_import_descriptor_walk_by_declared_directory_size() {
        // Size 40 covers exactly the two real descriptors; the third valid
        // descriptor at +40 lies outside the directory but inside the section.
        let mut image = import_table_without_terminator_pe32_plus();
        put_u32(&mut image, OPT + 112 + 12, 40);
        let summary = probe_pe32_plus(&image).unwrap();
        let expected = BTreeMap::from([
            ("ONE.DLL".to_owned(), vec!["ORDINAL:1".to_owned()]),
            ("TWO.DLL".to_owned(), vec!["ORDINAL:2".to_owned()]),
        ]);
        assert_eq!(summary.imports, expected);
        assert!(!summary.imports.contains_key("THREE.DLL"));

        // Size 20 reports only the first descriptor.
        let mut image = import_table_without_terminator_pe32_plus();
        put_u32(&mut image, OPT + 112 + 12, 20);
        let summary = probe_pe32_plus(&image).unwrap();
        let expected = BTreeMap::from([("ONE.DLL".to_owned(), vec!["ORDINAL:1".to_owned()])]);
        assert_eq!(summary.imports, expected);

        // A size that is not a multiple of 20 stops before the next descriptor
        // would exceed the directory.
        let mut image = import_table_without_terminator_pe32_plus();
        put_u32(&mut image, OPT + 112 + 12, 39);
        let summary = probe_pe32_plus(&image).unwrap();
        let expected = BTreeMap::from([("ONE.DLL".to_owned(), vec!["ORDINAL:1".to_owned()])]);
        assert_eq!(summary.imports, expected);
    }
}
