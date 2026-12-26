//! A bounded reader of Windows executables: what a file exports and imports, without loading it.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// The Windows loader takes no more sections.
const MAX_SECTIONS: usize = 96;
const MAX_NAMES: u32 = 1 << 20;
const MAX_DLLS: u32 = 1024;
const MAX_DLL_NAME: usize = 260;

struct Section {
    rva: u32,
    size: u32,
    offset: u32,
}

pub struct Pe {
    file: File,
    sections: Vec<Section>,
    exports: u32,
    imports: u32,
    delay_imports: u32,
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Up to `len` bytes from `at`; fewer at the end of the file.
fn read_at(file: &mut File, at: u64, len: usize) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(at)).ok()?;
    let mut out = Vec::with_capacity(len);
    file.take(len as u64).read_to_end(&mut out).ok()?;
    Some(out)
}

impl Pe {
    pub fn open(path: &Path) -> Option<Pe> {
        let mut file = File::open(path).ok()?;
        let dos = read_at(&mut file, 0, 64)?;
        if !dos.starts_with(b"MZ") {
            return None;
        }
        let nt = u64::from(u32_at(&dos, 0x3c)?);
        let head = read_at(&mut file, nt, 24)?;
        if !head.starts_with(b"PE\0\0") {
            return None;
        }
        let (count, optional_len) = (usize::from(u16_at(&head, 6)?), usize::from(u16_at(&head, 20)?));
        let optional = read_at(&mut file, nt + 24, optional_len)?;
        let dirs = match u16_at(&optional, 0)? {
            0x10b => 96,
            0x20b => 112,
            _ => return None,
        };
        let dir_count = u32_at(&optional, dirs - 4)? as usize;
        let dir = |n: usize| if n < dir_count { u32_at(&optional, dirs + n * 8).unwrap_or(0) } else { 0 };
        let table = read_at(&mut file, nt + 24 + optional_len as u64, count.min(MAX_SECTIONS) * 40)?;
        let sections = table
            .chunks_exact(40)
            .map(|s| Some(Section { rva: u32_at(s, 12)?, size: u32_at(s, 16)?, offset: u32_at(s, 20)? }))
            .collect::<Option<Vec<_>>>()?;
        let (exports, imports, delay_imports) = (dir(0), dir(1), dir(13));
        Some(Pe { file, sections, exports, imports, delay_imports })
    }

    /// Up to `len` bytes at a virtual address, within its section.
    fn read(&mut self, rva: u32, len: usize) -> Option<Vec<u8>> {
        let s = self.sections.iter().find(|s| rva >= s.rva && rva - s.rva < s.size)?;
        let skip = rva - s.rva;
        read_at(&mut self.file, u64::from(s.offset) + u64::from(skip), len.min((s.size - skip) as usize))
    }

    /// Whether `name` is among the exports. Their names are sorted, as the loader needs them to be.
    pub fn exports(&mut self, name: &str) -> bool {
        self.find_export(name).unwrap_or(false)
    }

    fn find_export(&mut self, name: &str) -> Option<bool> {
        if self.exports == 0 {
            return None;
        }
        let dir = self.read(self.exports, 40)?;
        let (count, names) = (u32_at(&dir, 24)?.min(MAX_NAMES), u32_at(&dir, 32)?);
        let want = [name.as_bytes(), b"\0"].concat();
        let (mut low, mut high) = (0, count);
        while low < high {
            let mid = low + (high - low) / 2;
            let at = u32_at(&self.read(names.checked_add(mid * 4)?, 4)?, 0)?;
            match self.read(at, want.len())?.cmp(&want) {
                std::cmp::Ordering::Equal => return Some(true),
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
            }
        }
        Some(false)
    }

    /// Lowercase names of the libraries the file is linked to, those loaded on first use included.
    pub fn imports(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        // The name of a library: its place in a descriptor of this length.
        for (table, len, name_at) in [(self.imports, 20, 12), (self.delay_imports, 32, 4)] {
            for n in 0..MAX_DLLS {
                let name = (table != 0)
                    .then(|| table.checked_add(n * len))
                    .flatten()
                    .and_then(|at| self.read(at, len as usize))
                    .and_then(|d| u32_at(&d, name_at))
                    .filter(|&rva| rva != 0)
                    .and_then(|rva| self.read(rva, MAX_DLL_NAME));
                let Some(name) = name else { break };
                let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                out.push(String::from_utf8_lossy(&name[..end]).to_ascii_lowercase());
            }
        }
        out
    }
}

/// A minimal executable with one section that holds the export and import tables.
#[cfg(test)]
pub(crate) fn synthetic(exports: &[&str], imports: &[&str], delay_imports: &[&str], wide: bool) -> Vec<u8> {
    const RVA: u32 = 0x1000;
    const OFFSET: u32 = 0x400;
    fn put(data: &mut Vec<u8>, bytes: &[u8]) -> u32 {
        let at = RVA + data.len() as u32;
        data.extend_from_slice(bytes);
        at
    }
    fn names(data: &mut Vec<u8>, list: &[&str]) -> Vec<u32> {
        list.iter().map(|n| put(data, &[n.as_bytes(), b"\0"].concat())).collect()
    }
    fn le(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    let mut data = vec![0u8; 16];
    let mut sorted = exports.to_vec();
    sorted.sort_unstable();
    let at = names(&mut data, &sorted);
    let table = put(&mut data, &le(&at));
    let n = at.len() as u32;
    let export_dir = if n == 0 { 0 } else { put(&mut data, &le(&[0, 0, 0, 0, 1, n, n, 0, table, 0])) };
    let at = names(&mut data, imports);
    let descriptors: Vec<u32> = at.iter().flat_map(|&name| [1, 0, 0, name, 1]).chain([0; 5]).collect();
    let import_dir = put(&mut data, &le(&descriptors));
    let at = names(&mut data, delay_imports);
    let descriptors: Vec<u32> = at.iter().flat_map(|&name| [1, name, 0, 0, 0, 0, 0, 0]).chain([0; 8]).collect();
    let delay_dir = put(&mut data, &le(&descriptors));

    let dirs = if wide { 112 } else { 96 };
    let mut optional = vec![0u8; dirs + 16 * 8];
    optional[..2].copy_from_slice(&(if wide { 0x20bu16 } else { 0x10b }).to_le_bytes());
    optional[dirs - 4..dirs].copy_from_slice(&16u32.to_le_bytes());
    for (n, rva) in [(0, export_dir), (1, import_dir), (13, delay_dir)] {
        optional[dirs + n * 8..dirs + n * 8 + 4].copy_from_slice(&rva.to_le_bytes());
    }
    let mut out = vec![0u8; 0x80];
    out[..2].copy_from_slice(b"MZ");
    out[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    out.extend_from_slice(b"PE\0\0");
    out.extend_from_slice(&[0x64, 0x86, 1, 0]);
    out.extend_from_slice(&[0; 12]);
    out.extend_from_slice(&(optional.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0; 2]);
    out.extend_from_slice(&optional);
    out.extend_from_slice(b".rdata\0\0");
    out.extend(le(&[data.len() as u32, RVA, data.len() as u32, OFFSET, 0, 0, 0, 0]));
    out.resize(OFFSET as usize, 0);
    out.extend(data);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("cua-pe-{name}-{}.exe", std::process::id()));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn exports_and_imports_are_read_from_both_formats() {
        for wide in [true, false] {
            let list = ["uv_run", "GetHandleVerifier", "GetHandle", "napi_open", "Aa", "zz"];
            let p = write("tables", &synthetic(&list, &["KERNEL32.dll", "Chrome_ELF.dll"], &["libcef.dll"], wide));
            let mut pe = Pe::open(&p).expect("a PE file");
            for name in list {
                assert!(pe.exports(name), "{name}");
            }
            for name in ["GetHandleVerifie", "GetHandleVerifierX", "", "a", "zzz"] {
                assert!(!pe.exports(name), "{name}");
            }
            assert_eq!(pe.imports(), ["kernel32.dll", "chrome_elf.dll", "libcef.dll"]);
            drop(pe);
            let mut bare = Pe::open(&{ std::fs::write(&p, synthetic(&[], &[], &[], wide)).unwrap(); p.clone() }).unwrap();
            assert!(!bare.exports("uv_run") && bare.imports().is_empty());
            drop(bare);
            std::fs::remove_file(&p).unwrap();
        }
    }

    #[test]
    fn a_broken_file_is_no_reason_to_panic_or_to_read_without_end() {
        let whole = synthetic(&["GetHandleVerifier", "uv_run"], &["a.dll"], &[], true);
        let p = write("broken", b"");
        let probe = |bytes: &[u8]| {
            std::fs::write(&p, bytes).unwrap();
            Pe::open(&p).map(|mut pe| (pe.exports("uv_run"), pe.imports().len()))
        };
        assert_eq!(probe(&whole), Some((true, 1)));
        for len in 0..whole.len() {
            probe(&whole[..len]);
        }
        // Every field of the headers and the tables, set to extremes.
        for at in (0x3c..0x200).chain(0x400..whole.len()).step_by(4) {
            for value in [u32::MAX, 0x7fff_ffff, 0x1000, 0] {
                let mut bad = whole.clone();
                let end = (at + 4).min(bad.len());
                bad[at..end].copy_from_slice(&value.to_le_bytes()[..end - at]);
                assert!(probe(&bad).is_none_or(|(_, dlls)| dlls <= 2 * MAX_DLLS as usize));
            }
        }
        assert_eq!(probe(b"#!/bin/sh"), None);
        std::fs::remove_file(&p).unwrap();
    }
}
