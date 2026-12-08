use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::PathBuf;

struct Section {
    name: String,
    virtual_size: u32,
    virtual_addr: u32,
    raw_size: u32,
    raw_ptr: u32,
    characteristics: u32,
}

fn read_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn rva_to_off(rva: u32, sections: &[Section]) -> Option<usize> {
    for s in sections {
        let span = s.virtual_size.max(s.raw_size);
        if rva >= s.virtual_addr && rva < s.virtual_addr + span {
            let delta = rva - s.virtual_addr;
            if delta < s.raw_size {
                return Some((s.raw_ptr + delta) as usize);
            }
        }
    }
    None
}

fn read_cstr(buf: &[u8], off: usize) -> String {
    let mut end = off;
    while end < buf.len() && buf[end] != 0 {
        end += 1;
    }
    String::from_utf8_lossy(&buf[off..end]).into_owned()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    let exe_path = args
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"..\Pirates!.exe"));
    let out_path = args
        .get(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"build\pe_manifest.json"));

    let data = fs::read(&exe_path)?;
    if data.len() < 0x100 || &data[0..2] != b"MZ" {
        return Err("Not a valid MZ executable".into());
    }

    let pe_off = read_u32(&data, 0x3C) as usize;
    if &data[pe_off..pe_off + 4] != b"PE\0\0" {
        return Err("Missing PE signature".into());
    }

    let machine = read_u16(&data, pe_off + 4);
    let num_sections = read_u16(&data, pe_off + 6) as usize;
    let timestamp = read_u32(&data, pe_off + 8);
    let opt_size = read_u16(&data, pe_off + 20) as usize;
    let opt_off = pe_off + 24;
    let opt_magic = read_u16(&data, opt_off);
    if opt_magic != 0x10B {
        return Err(format!("Expected PE32 (0x10b), got 0x{opt_magic:x}").into());
    }

    let entry_rva = read_u32(&data, opt_off + 16);
    let image_base = read_u32(&data, opt_off + 28);
    let size_of_image = read_u32(&data, opt_off + 56);
    let import_rva = read_u32(&data, opt_off + 96 + 8);

    let sec_table = opt_off + opt_size;
    let mut sections = Vec::with_capacity(num_sections);
    for i in 0..num_sections {
        let off = sec_table + i * 40;
        let name = String::from_utf8_lossy(&data[off..off + 8])
            .trim_end_matches('\0')
            .to_string();
        sections.push(Section {
            name,
            virtual_size: read_u32(&data, off + 8),
            virtual_addr: read_u32(&data, off + 12),
            raw_size: read_u32(&data, off + 16),
            raw_ptr: read_u32(&data, off + 20),
            characteristics: read_u32(&data, off + 36),
        });
    }

    // Parse Import Directory
    let mut imports: BTreeMap<String, Vec<(u32, String)>> = BTreeMap::new();
    if import_rva != 0 {
        if let Some(mut desc_off) = rva_to_off(import_rva, &sections) {
            loop {
                let ilt_rva = read_u32(&data, desc_off);
                let name_rva = read_u32(&data, desc_off + 12);
                let iat_rva = read_u32(&data, desc_off + 16);
                if ilt_rva == 0 && name_rva == 0 && iat_rva == 0 {
                    break;
                }
                let dll_name = rva_to_off(name_rva, &sections)
                    .map(|o| read_cstr(&data, o))
                    .unwrap_or_else(|| "UNKNOWN.dll".to_string());
                let thunk_rva = if ilt_rva != 0 { ilt_rva } else { iat_rva };
                let mut funcs = Vec::new();
                if let Some(mut thunk_off) = rva_to_off(thunk_rva, &sections) {
                    let mut idx = 0u32;
                    loop {
                        let val = read_u32(&data, thunk_off);
                        if val == 0 {
                            break;
                        }
                        let iat_va = image_base + iat_rva + idx * 4;
                        let fname = if (val & 0x8000_0000) != 0 {
                            format!("ord_{}", val & 0xFFFF)
                        } else if let Some(hint_off) = rva_to_off(val, &sections) {
                            read_cstr(&data, hint_off + 2)
                        } else {
                            format!("rva_0x{val:x}")
                        };
                        funcs.push((iat_va, fname));
                        thunk_off += 4;
                        idx += 1;
                    }
                }
                imports.insert(dll_name, funcs);
                desc_off += 20;
            }
        }
    }

    // Fast linear x86 call rel32 (0xE8) + common prologue scan in .text
    let mut call_targets: BTreeSet<u32> = BTreeSet::new();
    call_targets.insert(image_base + entry_rva);
    let mut text_va_start = 0u32;
    let mut text_va_end = 0u32;

    if let Some(text) = sections.iter().find(|s| s.name == ".text") {
        text_va_start = image_base + text.virtual_addr;
        text_va_end = text_va_start + text.virtual_size;
        let start = text.raw_ptr as usize;
        let len = (text.virtual_size.min(text.raw_size)) as usize;
        let slice = &data[start..start + len];
        for i in 0..slice.len().saturating_sub(5) {
            if slice[i] == 0xE8 {
                let rel = i32::from_le_bytes([
                    slice[i + 1],
                    slice[i + 2],
                    slice[i + 3],
                    slice[i + 4],
                ]);
                let next_va = text_va_start.wrapping_add((i + 5) as u32);
                let target = next_va.wrapping_add(rel as u32);
                if target >= text_va_start && target < text_va_end {
                    let t_off = (target - text_va_start) as usize;
                    // Heuristic filter: target starts with common x86 function prologues
                    let b0 = slice[t_off];
                    let b1 = *slice.get(t_off + 1).unwrap_or(&0);
                    let looks_like_fn = matches!(
                        (b0, b1),
                        (0x55, 0x8B) // push ebp; mov ebp, esp
                        | (0x53, _) | (0x56, _) | (0x57, _) // push ebx/esi/edi
                        | (0x83, 0xEC) | (0x81, 0xEC) // sub esp, imm
                        | (0x6A, _) | (0x68, _) // push imm (SEH prolog)
                        | (0xA1, _) | (0x8B, _) | (0x33, _) | (0xB8, _) | (0xE9, _)
                    );
                    if looks_like_fn {
                        call_targets.insert(target);
                    }
                }
            }
        }
    }

    // Write JSON manifest without external deps
    let mut json = String::new();
    json.push_str("{\n");
    json.push_str(&format!("  \"machine\": \"0x{machine:04x}\",\n"));
    json.push_str(&format!("  \"timestamp\": \"0x{timestamp:08x}\",\n"));
    json.push_str(&format!("  \"image_base\": \"0x{image_base:08x}\",\n"));
    json.push_str(&format!("  \"entry_va\": \"0x{:08x}\",\n", image_base + entry_rva));
    json.push_str(&format!("  \"size_of_image\": {size_of_image},\n"));
    json.push_str(&format!("  \"text_va_start\": \"0x{text_va_start:08x}\",\n"));
    json.push_str(&format!("  \"text_va_end\": \"0x{text_va_end:08x}\",\n"));
    json.push_str(&format!("  \"discovered_functions\": {},\n", call_targets.len()));

    json.push_str("  \"sections\": [\n");
    for (idx, s) in sections.iter().enumerate() {
        let comma = if idx + 1 < sections.len() { "," } else { "" };
        json.push_str(&format!(
            "    {{\"name\": \"{}\", \"va\": \"0x{:08x}\", \"vsize\": {}, \"raw\": \"0x{:08x}\", \"rsize\": {}, \"chars\": \"0x{:08x}\"}}{}\n",
            s.name, image_base + s.virtual_addr, s.virtual_size, s.raw_ptr, s.raw_size, s.characteristics, comma
        ));
    }
    json.push_str("  ],\n");

    let total_imports: usize = imports.values().map(|v| v.len()).sum();
    json.push_str(&format!("  \"import_dll_count\": {},\n", imports.len()));
    json.push_str(&format!("  \"import_symbol_count\": {total_imports},\n"));
    json.push_str("  \"imports\": {\n");
    for (d_idx, (dll, funcs)) in imports.iter().enumerate() {
        let d_comma = if d_idx + 1 < imports.len() { "," } else { "" };
        json.push_str(&format!("    \"{}\": [", dll));
        for (f_idx, (iat, name)) in funcs.iter().enumerate() {
            let f_comma = if f_idx + 1 < funcs.len() { ", " } else { "" };
            let esc = name.replace('\\', "\\\\").replace('"', "\\\"");
            json.push_str(&format!("{{\"iat\": \"0x{iat:08x}\", \"name\": \"{esc}\"}}{f_comma}"));
        }
        json.push_str(&format!("]{d_comma}\n"));
    }
    json.push_str("  },\n");

    json.push_str("  \"function_vas\": [");
    for (idx, va) in call_targets.iter().enumerate() {
        let comma = if idx + 1 < call_targets.len() { ", " } else { "" };
        json.push_str(&format!("\"0x{va:08x}\"{comma}"));
    }
    json.push_str("]\n}\n");

    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&out_path, json)?;

    println!(
        "Analyzed {} -> {} | base=0x{:08x} ep=0x{:08x} dlls={} imports={} funcs={}",
        exe_path.display(),
        out_path.display(),
        image_base,
        image_base + entry_rva,
        imports.len(),
        total_imports,
        call_targets.len()
    );
    Ok(())
}
