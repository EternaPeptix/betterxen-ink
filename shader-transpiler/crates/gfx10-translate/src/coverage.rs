//! Translator coverage over a local folder of console shaders.
//!
//! Each file is one stage: a console container or a raw code blob, named `*_VS.*` or `*_PS.*`
//! (other files are skipped). Every shader is decoded and translated on its own; the first
//! reason it is refused counts as its blocker. A shader counts as translated when its HLSL is
//! built. The ranked list says which instruction or feature to add next. Shaders come from a collaborator's own runs and stay on their machine.

use crate::container::code_words;
use crate::decode::decode;
use crate::translate::{GroupSize, Stage, Translator, build_cs, build_ps, build_vs};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Coverage {
    pub shaders: usize,
    pub translated: usize,
    /// Blocker -> shaders it stops.
    pub blockers: BTreeMap<String, usize>,
}

impl Coverage {
    /// Blockers, most frequent first.
    pub fn ranked(&self) -> Vec<(&str, usize)> {
        let mut v: Vec<(&str, usize)> = self
            .blockers
            .iter()
            .map(|(k, n)| (k.as_str(), *n))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        v
    }
}

/// The blocker key of a refusal: the instruction name when one was refused, else the reason
/// with register numbers and constants folded so similar cases count together.
pub fn blocker_key(reason: &str) -> String {
    if let Some(rest) = reason.strip_prefix("instruction '") {
        return rest.split([' ', '\'']).next().unwrap_or(rest).to_string();
    }
    let mut out = String::new();
    let mut chars = reason.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            while chars.peek().is_some_and(|d| d.is_ascii_alphanumeric()) {
                chars.next();
            }
            out.push('#');
        } else {
            out.push(c);
        }
    }
    out.chars().take(80).collect()
}

/// Why one stage does not translate, or `None` when it does.
pub fn stage_blocker(blob: &[u8], stage: Stage) -> Option<String> {
    let words = match code_words(blob) {
        Ok(w) => w,
        Err(e) => return Some(format!("container: {e}")),
    };
    let insts = match decode(&words) {
        Ok(i) => i,
        Err(e) => return Some(blocker_key(&format!("decode: {e}"))),
    };
    let mut t = Translator::new(stage);
    if let Err(e) = t.run(&insts) {
        return Some(blocker_key(&e.0));
    }
    // Counted as translated only when the stage's HLSL is produced: a pixel shader's inputs are
    // taken from the attributes it reads.
    let built = match stage {
        Stage::Vertex => build_vs(&t).map(|_| ()),
        Stage::Pixel => {
            let params: Vec<String> = t.attrs.iter().map(|a| format!("param{a}")).collect();
            build_ps(&t, &params).map(|_| ())
        }
        // The console thread-group size is not in the instruction stream: a 1x1x1 group only
        // builds the HLSL here (compute blobs are not scanned yet).
        Stage::Compute => build_cs(&t, GroupSize { x: 1, y: 1, z: 1 }).map(|_| ()),
    };
    built.err().map(|e| blocker_key(&format!("build: {}", e.0)))
}

pub fn scan(dir: &Path) -> io::Result<Coverage> {
    let mut cov = Coverage::default();
    let mut paths: Vec<_> = fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    paths.sort();
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stage = if name.contains("_VS.") {
            Stage::Vertex
        } else if name.contains("_PS.") {
            Stage::Pixel
        } else {
            continue;
        };
        let blob = fs::read(&path)?;
        cov.shaders += 1;
        match stage_blocker(&blob, stage) {
            None => cov.translated += 1,
            Some(key) => *cov.blockers.entry(key).or_default() += 1,
        }
    }
    Ok(cov)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocker_keys_group_similar_reasons() {
        assert_eq!(
            blocker_key("instruction 'v_cmp_lt_f32_e32 vcc_lo, v1, v2'"),
            "v_cmp_lt_f32_e32"
        );
        assert_eq!(
            blocker_key("descriptor load from 's[12:13]' (provenance Sgpr(12))"),
            "descriptor load from 's[#:#]' (provenance Sgpr(#))"
        );
    }
}
