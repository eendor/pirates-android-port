use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug)]
struct FpkEntry {
    name: String,
    filetime: u64,
    size: u32,
    offset: u32,
}

fn read_u32(buf: &[u8], off: usize) -> Result<u32, String> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| format!("Unexpected EOF reading u32 at 0x{off:x}"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64(buf: &[u8], off: usize) -> Result<u64, String> {
    let slice = buf
        .get(off..off + 8)
        .ok_or_else(|| format!("Unexpected EOF reading u64 at 0x{off:x}"))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn parse_fpk_with_align(data: &[u8], align: usize) -> Result<(u32, Vec<FpkEntry>, usize), String> {
    let version = read_u32(data, 0)?;
    let count = read_u32(data, 4)? as usize;
    let mut pos = 8usize;
    let mut entries = Vec::with_capacity(count);

    for i in 0..count {
        let name_len = read_u32(data, pos)? as usize;
        pos += 4;
        if name_len == 0 || name_len > 512 || pos + name_len > data.len() {
            return Err(format!("Invalid name_len={name_len} at entry {i} (align={align})"));
        }
        let raw_name = &data[pos..pos + name_len];
        let name: String = raw_name
            .iter()
            .map(|&b| b.wrapping_sub(1) as char)
            .collect();
        pos += name_len;
        if align > 1 && (name_len % align) != 0 {
            pos += align - (name_len % align);
        }
        let filetime = read_u64(data, pos)?;
        let size = read_u32(data, pos + 8)?;
        let offset = read_u32(data, pos + 12)?;
        pos += 16;

        if (offset as usize).saturating_add(size as usize) > data.len() {
            return Err(format!(
                "Entry {i} ({name}) out of bounds: off=0x{offset:x} sz=0x{size:x} file=0x{:x}",
                data.len()
            ));
        }
        entries.push(FpkEntry {
            name,
            filetime,
            size,
            offset,
        });
    }
    Ok((version, entries, pos))
}

fn parse_fpk(data: &[u8]) -> Result<(u32, Vec<FpkEntry>, usize), String> {
    for align in [4usize, 2, 1] {
        if let Ok(res) = parse_fpk_with_align(data, align) {
            return Ok(res);
        }
    }
    Err("Failed to parse FPK with align 4, 2, or 1".to_string())
}

fn scan_dir(assets_dir: &Path, extract_out: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    let mut fpks: Vec<PathBuf> = fs::read_dir(assets_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("fpk"))
                .unwrap_or(false)
        })
        .collect();
    fpks.sort();

    let mut total_files = 0usize;
    let mut total_bytes = 0u64;

    for fpk_path in fpks {
        let data = fs::read(&fpk_path)?;
        match parse_fpk(&data) {
            Ok((ver, entries, header_end)) => {
                let bytes: u64 = entries.iter().map(|e| e.size as u64).sum();
                total_files += entries.len();
                total_bytes += bytes;
                let sample = entries
                    .first()
                    .map(|e| e.name.as_str())
                    .unwrap_or("<empty>");
                println!(
                    "{:<12} ver={} files={:<5} payload={:>9} B hdr_end=0x{:06x} first={}",
                    fpk_path.file_name().unwrap().to_string_lossy(),
                    ver,
                    entries.len(),
                    bytes,
                    header_end,
                    sample
                );
                if let Some(out_root) = extract_out {
                    let sub = out_root.join(fpk_path.file_stem().unwrap());
                    fs::create_dir_all(&sub)?;
                    for e in &entries {
                        let safe_rel = e.name.replace('\\', "/");
                        let dest = sub.join(safe_rel);
                        if let Some(parent) = dest.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        let start = e.offset as usize;
                        let end = start + e.size as usize;
                        fs::write(&dest, &data[start..end])?;
                    }
                }
            }
            Err(err) => {
                eprintln!(
                    "{:<12} ERROR: {err}",
                    fpk_path.file_name().unwrap().to_string_lossy()
                );
            }
        }
    }

    println!("TOTAL FPK entries: {total_files} ({total_bytes} bytes)");
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    let assets_dir = args
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"..\Assets"));
    let extract_out = args.get(2).map(PathBuf::from);
    scan_dir(&assets_dir, extract_out.as_deref())
}
