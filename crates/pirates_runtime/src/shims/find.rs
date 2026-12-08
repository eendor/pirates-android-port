//! FindFirstFileA / FindNextFileA / FindClose over the game, asset and save
//! folders. The engine discovers loose files (movies, sounds, ...) this way.
use super::{arg, case_path, guest_relative, read_guest_cstr, ret_stdcall, save_path, GuestCpu, ShimState};
use std::collections::BTreeMap;

pub(super) struct Entry {
    name: String,
    directory: bool,
    size: u64,
}

fn matches(pattern: &[u8], name: &[u8]) -> bool {
    match pattern.first() {
        None => name.is_empty(),
        Some(b'*') => matches(&pattern[1..], name) || (!name.is_empty() && matches(pattern, &name[1..])),
        Some(b'?') => !name.is_empty() && matches(&pattern[1..], &name[1..]),
        Some(c) => name.first().is_some_and(|n| n.eq_ignore_ascii_case(c)) && matches(&pattern[1..], &name[1..]),
    }
}

fn search(s: &ShimState, query: &str) -> Vec<Entry> {
    let Some(path) = guest_relative(query) else { return Vec::new() };
    let (dir, mask) = path.rsplit_once('/').unwrap_or(("", &path));
    // DOS rule: "*.*" also matches names without a dot.
    let mask = if mask == "*.*" { "*" } else { mask };

    let mut roots = Vec::new();
    if let Some(p) = save_path(s, dir) {
        roots.push(p);
    } else {
        roots.extend(case_path(&s.game_root, dir));
        let asset = match dir.split_once('/') {
            Some((a, rest)) if a.eq_ignore_ascii_case("assets") => rest,
            _ if dir.eq_ignore_ascii_case("assets") => "",
            _ => dir,
        };
        roots.extend(case_path(&s.assets_root, asset));
    }

    let mut found = BTreeMap::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else { continue };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !matches(mask.as_bytes(), name.as_bytes()) {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            found
                .entry(name.to_ascii_lowercase())
                .or_insert(Entry { name, directory: meta.is_dir(), size: meta.len() });
        }
    }
    found.into_values().collect()
}

fn write_data(cpu: &mut GuestCpu, ptr: u32, e: &Entry) {
    cpu.mem.write_bytes(ptr, &[0; 320]); // WIN32_FIND_DATAA
    cpu.mem.write_u32(ptr, if e.directory { 0x10 } else { 0x80 });
    cpu.mem.write_u32(ptr + 28, (e.size >> 32) as u32);
    cpu.mem.write_u32(ptr + 32, e.size as u32);
    let name = e.name.as_bytes();
    cpu.mem.write_bytes(ptr + 44, &name[..name.len().min(259)]);
}

pub(super) fn dispatch(cpu: &mut GuestCpu, s: &mut ShimState, name: &str) {
    match name {
        "FindFirstFileA" => {
            let (query, data) = (arg(cpu, 0), arg(cpu, 1));
            let query = read_guest_cstr(cpu, query);
            let mut list = search(s, &query);
            if std::env::var_os("PIRATES_TRACE_FILES").is_some() {
                eprintln!("find {query:?}: {} match(es)", list.len());
            }
            if list.is_empty() {
                s.last_error = 2; // ERROR_FILE_NOT_FOUND
                return ret_stdcall(cpu, 2, 0xFFFF_FFFF);
            }
            list.reverse();
            let first = list.pop().unwrap();
            write_data(cpu, data, &first);
            s.next_find = s.next_find.wrapping_add(4);
            let handle = 0x7F00_0000 | (s.next_find & 0x00FF_FFFF);
            s.finds.insert(handle, list);
            ret_stdcall(cpu, 2, handle);
        }
        "FindNextFileA" => {
            let (handle, data) = (arg(cpu, 0), arg(cpu, 1));
            match s.finds.get_mut(&handle).and_then(|l| l.pop()) {
                Some(e) => {
                    write_data(cpu, data, &e);
                    ret_stdcall(cpu, 2, 1);
                }
                None => {
                    s.last_error = 18; // ERROR_NO_MORE_FILES
                    ret_stdcall(cpu, 2, 0);
                }
            }
        }
        _ => {
            let handle = arg(cpu, 0);
            s.finds.remove(&handle);
            ret_stdcall(cpu, 1, 1);
        }
    }
}
