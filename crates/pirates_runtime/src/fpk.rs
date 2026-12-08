use std::collections::HashMap;
use std::fs;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct FpkIndexEntry {
    pub archive_idx: usize,
    pub offset: u32,
    pub size: u32,
}

pub struct FpkVfs {
    pub archives: Vec<PathBuf>,
    pub files: HashMap<String, FpkIndexEntry>,
}

impl FpkVfs {
    pub fn new() -> Self {
        Self {
            archives: Vec::new(),
            files: HashMap::new(),
        }
    }

    pub fn mount_dir(&mut self, assets_dir: &Path) -> Result<usize, String> {
        let known_fpks = [
            "Pak0.FPK",
            "Pak1.FPK",
            "Pak2.FPK",
            "Pak3.FPK",
            "Pak4.FPK",
            "Pak5.FPK",
            "Pak6.FPK",
            "Pak7.FPK",
            "Pak8.FPK",
            "lang0.FPK",
        ];
        let fpks: Vec<PathBuf> = match fs::read_dir(assets_dir) {
            Ok(entries) => {
                let mut list: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| {
                        p.extension()
                            .and_then(|s| s.to_str())
                            .map(|s| s.eq_ignore_ascii_case("fpk"))
                            .unwrap_or(false)
                    })
                    .collect();
                list.sort();
                list
            }
            Err(_) => {
                // On scoped storage / Android 11+, readdir may return EACCES (os error 13)
                // even when direct file opens on known FPK paths succeed.
                known_fpks
                    .iter()
                    .map(|n| assets_dir.join(n))
                    .filter(|p| p.is_file())
                    .collect()
            }
        };

        let mut added = 0usize;
        for fpk_path in fpks {
            let file = fs::File::open(&fpk_path).map_err(|e| format!("open {}: {e}", fpk_path.display()))?;
            let size = file.metadata().map_err(|e| e.to_string())?.len();
            let entries = parse_index(BufReader::new(file), size)
                .map_err(|e| format!("index {}: {e}", fpk_path.display()))?;
            let archive_idx = self.archives.len();
            self.archives.push(fpk_path);
                for (name, offset, size) in entries {
                    self.files.insert(
                         name.replace('\\', "/").to_ascii_lowercase(),
                        FpkIndexEntry {
                            archive_idx,
                            offset,
                            size,
                        },
                    );
                    added += 1;
                }
        }
        Ok(added)
    }

    pub fn read_asset(&self, name: &str) -> Option<Vec<u8>> {
        let key = name.trim_start_matches(['/', '\\']).replace('\\', "/").to_ascii_lowercase();
        let entry = self.files.get(&key)?;
        let path = self.archives.get(entry.archive_idx)?;
        let mut file = fs::File::open(path).ok()?;
        file.seek(SeekFrom::Start(entry.offset as u64)).ok()?;
        let mut bytes = vec![0; entry.size as usize];
        file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    }
}

fn parse_index(mut r: impl Read, file_len: u64) -> Result<Vec<(String, u32, u32)>, &'static str> {
    fn word(r: &mut impl Read) -> Result<u32,&'static str> {
        let mut buf = [0;4];
        r.read_exact(&mut buf).map_err(|_| "truncated FPK index")?;
        Ok(u32::from_le_bytes(buf))
    }
    if word(&mut r)? != 2 { return Err("unsupported FPK version"); }
    let count = word(&mut r)? as usize;
    if count > 1_000_000 || (count as u64)*24 > file_len { return Err("invalid FPK count"); }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let nlen = word(&mut r)? as usize;
        if nlen == 0 || nlen > 512 {
            return Err("bad nlen");
        }
        let mut padded = [0;512];
        r.read_exact(&mut padded[..(nlen+3)&!3]).map_err(|_| "truncated name")?;
        let name: String = padded[..nlen]
            .iter()
            .map(|&b| b.wrapping_sub(1) as char)
            .collect();
        let _timestamp_low = word(&mut r)?;
        let _timestamp_high = word(&mut r)?;
        let size = word(&mut r)?;
        let offset = word(&mut r)?;
        if offset as u64 + size as u64 > file_len { return Err("entry outside archive"); }
        out.push((name, offset, size));
    }
    Ok(out)
}
