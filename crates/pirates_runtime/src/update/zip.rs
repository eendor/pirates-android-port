//! Tiny stored-entry ZIP reader. The release archive is built with ZIP_STORED
//! because the FPK payload is already compressed, so no deflate decoder is needed.

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    pub local_offset: u64,
    pub method: u16,
}

fn u16at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn read_at(file: &mut File, offset: u64, buf: &mut [u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    file.read_exact(buf).map_err(|e| e.to_string())
}

pub fn read_entries(path: &Path) -> Result<Vec<Entry>, String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let len = file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    if len < 22 { return Err("file too small to be a ZIP".into()); }

    // Find the End Of Central Directory record (signature 0x06054b50).
    let tail_len = 22 + 65_535usize;
    let tail_start = len.saturating_sub(tail_len as u64);
    let tail_size = (len - tail_start) as usize;
    let mut tail = vec![0u8; tail_size];
    read_at(&mut file, tail_start, &mut tail)?;
    let eocd = (0..=tail_size - 22)
        .rev()
        .find(|&i| u32at(&tail, i) == 0x0605_4b50)
        .ok_or("ZIP end-of-central-directory not found")?;
    let _eocd_abs = tail_start + eocd as u64;

    let count = u16at(&tail, eocd + 10) as usize;
    let cd_size = u32at(&tail, eocd + 12) as u64;
    let cd_offset = u32at(&tail, eocd + 16) as u64;
    if count == 0 || count == 0xffff || cd_offset == 0xffff_ffff || cd_size == 0xffff_ffff {
        return Err("ZIP64 / empty archives are not supported".into());
    }

    let mut cd = vec![0u8; cd_size as usize];
    read_at(&mut file, cd_offset, &mut cd)?;
    let mut out = Vec::with_capacity(count);
    let mut pos = 0usize;
    for _ in 0..count {
        if pos + 46 > cd.len() || u32at(&cd, pos) != 0x0201_4b50 {
            return Err("bad ZIP central directory entry".into());
        }
        let method = u16at(&cd, pos + 10);
        let size = u32at(&cd, pos + 24) as u64;
        let name_len = u16at(&cd, pos + 28) as usize;
        let extra_len = u16at(&cd, pos + 30) as usize;
        let comment_len = u16at(&cd, pos + 32) as usize;
        let local_offset = u32at(&cd, pos + 42) as u64;
        let name_end = pos + 46 + name_len;
        if name_end > cd.len() { return Err("truncated ZIP name".into()); }
        let name = String::from_utf8_lossy(&cd[pos + 46..name_end]).into_owned();
        out.push(Entry { name, size, local_offset, method });
        pos = name_end + extra_len + comment_len;
        if pos > cd.len() { return Err("bad ZIP central directory length".into()); }
    }
    Ok(out)
}

pub(crate) fn safe_path(dest: &Path, name: &str) -> Result<PathBuf, String> {
    let normalized = name.replace('\\', "/");
    if normalized.is_empty() || normalized.starts_with('/') {
        return Err(format!("unsafe ZIP path: {name}"));
    }
    let mut out = dest.to_path_buf();
    for component in Path::new(&normalized).components() {
        match component {
            Component::Normal(part) => out.push(part),
            _ => return Err(format!("unsafe ZIP path: {name}")),
        }
    }
    Ok(out)
}

/// Extract all entries into `dest`, reporting (bytes_done, bytes_total).
pub fn extract_stored<F: FnMut(u64, u64)>(path: &Path, dest: &Path, mut progress: F) -> Result<Vec<Entry>, String> {
    let entries = read_entries(path)?;
    let total: u64 = entries.iter().map(|e| e.size).sum();
    let mut done = 0u64;
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;

    for entry in &entries {
        if entry.method != 0 {
            return Err(format!("{} uses compression method {} (only stored is supported)", entry.name, entry.method));
        }
        let target = safe_path(dest, &entry.name)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let mut local = [0u8; 30];
        read_at(&mut file, entry.local_offset, &mut local)?;
        if u32at(&local, 0) != 0x0403_4b50 { return Err("bad ZIP local header".into()); }
        let name_len = u16at(&local, 26) as u64;
        let extra_len = u16at(&local, 28) as u64;
        let data_offset = entry.local_offset + 30 + name_len + extra_len;
        file.seek(SeekFrom::Start(data_offset)).map_err(|e| e.to_string())?;

        let mut writer = BufWriter::with_capacity(256 * 1024,
            File::create(&target).map_err(|e| format!("create {}: {e}", target.display()))?);
        let mut remaining = entry.size;
        let mut buf = [0u8; 256 * 1024];
        let mut last_report = done;
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            let n = file.read(&mut buf[..want]).map_err(|e| e.to_string())?;
            if n == 0 { return Err(format!("truncated ZIP entry {}", entry.name)); }
            writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            remaining -= n as u64;
            done += n as u64;
            if done - last_report >= 16 * 1024 * 1024 {
                progress(done, total);
                last_report = done;
            }
        }
        writer.flush().map_err(|e| e.to_string())?;
        progress(done, total);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal() {
        assert!(safe_path(Path::new("/stage"), "../evil").is_err());
        assert!(safe_path(Path::new("/stage"), "/abs").is_err());
        assert!(safe_path(Path::new("/stage"), "Assets/Pak0.FPK").is_ok());
    }
}
