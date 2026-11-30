//! Runtime texture and shader-compiler libraries staged for runs of the target build (ADR 0010).
//!
//! Console textures use tiled layouts and BCPack compression. BetterXen does not reimplement
//! either: a run of the target build loads Microsoft's PC builds of the GDK's XG library
//! (`xg_xs.dll`, in place of BetterXen's `xg_xs` shim) and BCPack decoder (`BCPack.dll`, named to
//! `XCRDAPI.dll` through `BX_BCPACK_DLL`) from the GDK configured on this machine. Nothing from
//! the GDK is committed or shipped.
//!
//! The libraries are recognised by what they export, never by their place in the GDK: an
//! x86-64 PE32+ file named `xg_xs.dll` that exports `XGComputeTexture2DLayout` and does not
//! import `xmem.dll` (the console build does), and one named `BCPack.dll` that exports
//! `BCPackDecompress`. Conformance tests keep BetterXen's own shim: the GDK's are staged only
//! for the configured target build, or with `--gdk-libraries`.
//!
//! `d3d12_xs` compiles the HLSL of translated console shaders with `dxcompiler.dll` (#720, #757).
//! `dxcompiler.dll` is taken first from the configured BetterXen-built open-source DXC folder
//! (`--dxc-dir` / `BX_DXC_DIR`), falling back to the GDK's PC `dxcompiler.dll` only if no
//! open-source build is configured. It is recognised as an x86-64 PE32+ file named
//! `dxcompiler.dll` that exports `DxcCreateInstance`; `dxil.dll` is not needed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use bx_probe::probe_pe32_plus;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GdkLibraries {
    pub xg: Option<PathBuf>,
    pub bcpack: Option<PathBuf>,
    /// The PC `dxcompiler.dll` (open-source DXC first, GDK fallback).
    pub dxc: Option<PathBuf>,
}

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle)
}

/// Whether `bytes` are the PC build of the GDK's XG library.
pub fn is_pc_xg(bytes: &[u8]) -> bool {
    let Ok(summary) = probe_pe32_plus(bytes) else {
        return false;
    };
    contains(bytes, b"XGComputeTexture2DLayout\0")
        && contains(bytes, b"XGCreateTextureComputer\0")
        && !summary
            .imports
            .keys()
            .any(|dll| dll.eq_ignore_ascii_case("xmem.dll"))
}

/// Whether `bytes` are the GDK's BCPack decoder.
pub fn is_bcpack(bytes: &[u8]) -> bool {
    probe_pe32_plus(bytes).is_ok() && contains(bytes, b"BCPackDecompress\0")
}

/// Whether `bytes` are a PC `dxcompiler.dll` (x86-64 PE32+ exporting `DxcCreateInstance`).
pub fn is_dxc(bytes: &[u8]) -> bool {
    probe_pe32_plus(bytes).is_ok() && contains(bytes, b"DxcCreateInstance\0")
}

/// Finds `dxcompiler.dll` under `dir` (bounded depth), recognised by name and `DxcCreateInstance`.
pub fn find_dxc(dir: &Path) -> Option<PathBuf> {
    let mut dxc = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if depth < 14 {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name != "dxcompiler.dll" {
                continue;
            }
            if fs::read(&path).is_ok_and(|bytes| is_dxc(&bytes)) {
                dxc.push(path);
            }
        }
    }
    dxc.sort();
    dxc.into_iter().next()
}

/// Finds the libraries under `root` (bounded depth). When the GDK holds several builds,
/// the first by path order is used, so the choice is the same on every run.
pub fn find(root: &Path) -> GdkLibraries {
    let mut xg = Vec::new();
    let mut bcpack = Vec::new();
    let mut dxc = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if depth < 14 {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !matches!(name.as_str(), "xg_xs.dll" | "bcpack.dll" | "dxcompiler.dll") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            if name == "xg_xs.dll" && is_pc_xg(&bytes) {
                xg.push(path);
            } else if name == "bcpack.dll" && is_bcpack(&bytes) {
                bcpack.push(path);
            } else if name == "dxcompiler.dll" && is_dxc(&bytes) {
                dxc.push(path);
            }
        }
    }
    xg.sort();
    bcpack.sort();
    dxc.sort();
    GdkLibraries {
        xg: xg.into_iter().next(),
        bcpack: bcpack.into_iter().next(),
        dxc: dxc.into_iter().next(),
    }
}

/// Resolves runtime libraries, preferring BetterXen-built open-source `dxcompiler.dll` under
/// `dxc_dir` and falling back to the GDK's `dxcompiler.dll` under `gdk_root` only if needed.
pub fn resolve(dxc_dir: Option<&Path>, gdk_root: Option<&Path>) -> GdkLibraries {
    let mut libs = gdk_root.map(find).unwrap_or_default();
    if let Some(dxc) = dxc_dir.and_then(find_dxc) {
        libs.dxc = Some(dxc);
    }
    libs
}

/// Builds `out` as a copy of the shim folder's files with the runtime libraries added: the
/// GDK's `xg_xs.dll` replaces BetterXen's shim, `dxcompiler.dll` is staged beside it, and
/// `BCPack.dll` sits beside it. Returns the path of the staged `BCPack.dll`, when there is one.
pub fn merge_shims(shims: &Path, libs: &GdkLibraries, out: &Path) -> io::Result<Option<PathBuf>> {
    fs::create_dir_all(out)?;
    for entry in fs::read_dir(shims)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            fs::copy(entry.path(), out.join(entry.file_name()))?;
        }
    }
    if let Some(xg) = &libs.xg {
        fs::copy(xg, out.join("xg_xs.dll"))?;
    }
    if let Some(dxc) = &libs.dxc {
        fs::copy(dxc, out.join("dxcompiler.dll"))?;
    }
    match &libs.bcpack {
        Some(bcpack) => {
            let staged = out.join("BCPack.dll");
            fs::copy(bcpack, &staged)?;
            Ok(Some(staged))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal x86-64 PE32+ image with no sections, followed by `tail`. Import tables are
    /// not modelled, so "imports xmem.dll" is covered by `is_pc_xg` on a real probe only.
    fn pe(tail: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 0x200];
        b[0..2].copy_from_slice(b"MZ");
        b[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        b[0x40..0x44].copy_from_slice(b"PE\0\0");
        b[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes()); // machine
        b[0x54..0x56].copy_from_slice(&240u16.to_le_bytes()); // SizeOfOptionalHeader
        b[0x58..0x5A].copy_from_slice(&0x020Bu16.to_le_bytes()); // PE32+
        b[0x58 + 108..0x58 + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
        b.extend_from_slice(tail);
        b
    }

    #[test]
    fn recognises_the_libraries_by_their_exports() {
        assert!(is_pc_xg(&pe(
            b"XGCreateTextureComputer\0XGComputeTexture2DLayout\0"
        )));
        // BetterXen's own shim exports only what titles import.
        assert!(!is_pc_xg(&pe(
            b"XGCreateTextureComputer\0XGSuggestSwizzleMode\0"
        )));
        assert!(!is_pc_xg(
            b"XGCreateTextureComputer\0XGComputeTexture2DLayout\0"
        ));
        assert!(is_bcpack(&pe(b"BCPackCompress\0BCPackDecompress\0")));
        assert!(!is_bcpack(&pe(b"BCPackCompress\0")));
        assert!(is_dxc(&pe(b"DxcCreateInstance\0DxcCreateInstance2\0")));
        assert!(!is_dxc(&pe(b"DxcCreateInstance2\0")));
        assert!(!is_dxc(b"DxcCreateInstance\0"));
    }

    #[test]
    fn finds_by_content_and_merges_beside_the_shims() {
        let root = std::env::temp_dir().join(format!("bx-gdk-libs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let gdk = root.join("gdk");
        fs::create_dir_all(gdk.join("a/b")).unwrap();
        fs::create_dir_all(gdk.join("c")).unwrap();
        fs::write(
            gdk.join("a/b/xg_xs.dll"),
            pe(b"XGCreateTextureComputer\0XGComputeTexture2DLayout\0"),
        )
        .unwrap();
        fs::write(gdk.join("c/xg_xs.dll"), pe(b"XGCreateTextureComputer\0")).unwrap(); // not the PC library
        fs::write(gdk.join("c/BCPack.dll"), pe(b"BCPackDecompress\0")).unwrap();
        // The PC compiler; a console compiler has another name, and dxil.dll is not needed.
        fs::write(gdk.join("a/dxcompiler.dll"), pe(b"DxcCreateInstance\0")).unwrap();
        fs::write(gdk.join("a/dxil.dll"), pe(b"DxcCreateInstance\0dxil")).unwrap();
        fs::write(gdk.join("c/dxcompiler_xs.dll"), pe(b"DxcCreateInstance\0")).unwrap();
        let libs = find(&gdk);
        assert_eq!(libs.dxc, Some(gdk.join("a/dxcompiler.dll")));
        assert_eq!(libs.xg, Some(gdk.join("a/b/xg_xs.dll")));
        assert_eq!(libs.bcpack, Some(gdk.join("c/BCPack.dll")));

        let shims = root.join("shims");
        fs::create_dir_all(&shims).unwrap();
        fs::write(shims.join("xg_xs.dll"), b"shim").unwrap();
        fs::write(shims.join("d3d12_xs.dll"), b"d3d12").unwrap();
        let out = root.join("out");
        let staged = merge_shims(&shims, &libs, &out).unwrap();
        assert_eq!(staged, Some(out.join("BCPack.dll")));
        assert_eq!(fs::read(out.join("d3d12_xs.dll")).unwrap(), b"d3d12");
        assert_eq!(
            fs::read(out.join("xg_xs.dll")).unwrap(),
            fs::read(gdk.join("a/b/xg_xs.dll")).unwrap()
        );
        assert_eq!(fs::read(shims.join("xg_xs.dll")).unwrap(), b"shim");
        assert_eq!(
            fs::read(out.join("dxcompiler.dll")).unwrap(),
            fs::read(gdk.join("a/dxcompiler.dll")).unwrap()
        );
        assert!(!out.join("dxil.dll").exists());
        assert!(!out.join("dxcompiler_xs.dll").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn open_source_dxc_takes_precedence_over_gdk_fallback() {
        let root = std::env::temp_dir().join(format!("bx-dxc-prec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let gdk = root.join("gdk");
        let dxc_dir = root.join("open-source-dxc");
        let empty_dir = root.join("empty");
        fs::create_dir_all(&gdk).unwrap();
        fs::create_dir_all(&dxc_dir).unwrap();
        fs::create_dir_all(&empty_dir).unwrap();

        fs::write(
            gdk.join("xg_xs.dll"),
            pe(b"XGCreateTextureComputer\0XGComputeTexture2DLayout\0"),
        )
        .unwrap();
        fs::write(gdk.join("dxcompiler.dll"), pe(b"DxcCreateInstance\0gdk")).unwrap();
        fs::write(
            dxc_dir.join("dxcompiler.dll"),
            pe(b"DxcCreateInstance\0oss"),
        )
        .unwrap();
        // A file without DxcCreateInstance is ignored.
        fs::write(empty_dir.join("dxcompiler.dll"), pe(b"NotDxc\0")).unwrap();

        // Open-source DXC wins over GDK fallback.
        let libs = resolve(Some(&dxc_dir), Some(&gdk));
        assert_eq!(libs.dxc, Some(dxc_dir.join("dxcompiler.dll")));
        assert_eq!(libs.xg, Some(gdk.join("xg_xs.dll")));

        // Without dxc_dir (or with an invalid one), GDK dxcompiler.dll is used as fallback.
        let fallback = resolve(None, Some(&gdk));
        assert_eq!(fallback.dxc, Some(gdk.join("dxcompiler.dll")));
        let invalid_dxc = resolve(Some(&empty_dir), Some(&gdk));
        assert_eq!(invalid_dxc.dxc, Some(gdk.join("dxcompiler.dll")));

        // Open-source DXC works even without a GDK.
        let oss_only = resolve(Some(&dxc_dir), None);
        assert_eq!(oss_only.dxc, Some(dxc_dir.join("dxcompiler.dll")));
        assert_eq!(oss_only.xg, None);
        assert_eq!(oss_only.bcpack, None);

        let _ = fs::remove_dir_all(&root);
    }
}
