use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use pirates_core::cpu::GuestCpu;
use crate::fpk::FpkVfs;
use crate::input::{global_fb, global_input, WinMsg};
use crate::lifted_iat::IAT_ENTRIES;
use pirates_core::mem::{IMAGE_BASE, THUNK_BASE};
mod bink;
mod crt;
mod draw;
mod files;
mod find;
mod threads;
mod miles;

/// Frames presented, for the hang watchdog.
pub static PRESENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Frame number + 1 whose draw calls are logged (desktop harness only).
pub static DIAG_FRAME: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct OpenGuestFile {
    pub data: files::FileData,
    pub pos: usize,
    pub host_path: Option<PathBuf>,
    /// Normalised guest path, for files kept only in memory.
    pub name: String,
    pub dirty: bool,
}

pub struct ShimState {
    pub start_time: Instant,
    pub last_error: u32,
    pub tls_slots: Vec<u32>,
    pub cmdline_ptr: u32,
    pub argv_ptr: u32,
    pub env_w_ptr: u32,
    pub env_a_ptr: u32,
    pub fmode_ptr: u32,
    pub commode_ptr: u32,
    pub adjust_fdiv_ptr: u32,
    pub argc_ptr: u32,
    pub next_handle: u32,
    pub next_thread_id: u32,
    pub strtok_ptr: u32,
    pub locale_c_ptr: u32,
    pub open_files: HashMap<u32, OpenGuestFile>,
    pub loaded_modules: HashMap<String, u32>,
    pub dyn_exports: HashMap<u32, std::sync::Arc<str>>,
    pub next_dyn_thunk: u32,
    pub hwnd_main: u32,
    cursor_display_count: i32,
    pub wnd_proc: u32,
    pub d3d9_obj: u32,
    pub d3d9_dev: u32,
    pub frame_count: u64,
    pub active_scene: i32,
    pub last_scene_frame: u64,
    pub clear_color: u32,
    pub width: u32,
    pub height: u32,
    pub framebuffer: Vec<u32>,
    draw: draw::DrawState,
    perf_draw: std::time::Duration,
    perf_mark: Option<(Instant, u64)>,
    perf_counts: (u64, u64),
    miles: miles::MilesState,
    movie: Option<bink::Movie>,
    crt: crt::CrtState,
    finds: HashMap<u32, Vec<find::Entry>>,
    next_find: u32,
    mappings: HashMap<u32, files::FileData>,
    next_mapping: u32,
    threads: threads::Scheduler,
    reported_gaps: std::collections::HashSet<u32>,
    reported_targets: usize,
    vtables: HashMap<String, u32>,
    pub game_root: PathBuf,
    pub assets_root: PathBuf,
    pub save_root: PathBuf,
    pub call_log: VecDeque<String>,
    pub call_counts: HashMap<String, u64>,
    pub vfs: FpkVfs,
}

impl ShimState {
    pub fn draw_counts(&self) -> (u64,u64) { (self.draw.submits,self.draw.triangles) }
    pub fn new() -> Self {
        let w = 800u32;
        let h = 600u32;
        Self {
            start_time: Instant::now(),
            last_error: 0,
            tls_slots: Vec::new(),
            cmdline_ptr: 0,
            argv_ptr: 0,
            env_w_ptr: 0,
            env_a_ptr: 0,
            fmode_ptr: 0,
            commode_ptr: 0,
            adjust_fdiv_ptr: 0,
            argc_ptr: 0,
            next_handle: 0x1000,
            next_thread_id: 2,
            strtok_ptr: 0,
            locale_c_ptr: 0,
            open_files: HashMap::new(),
            loaded_modules: HashMap::new(),
            dyn_exports: HashMap::new(),
            next_dyn_thunk: THUNK_BASE + 0x2000,
            hwnd_main: 0x0001_0002,
            cursor_display_count: 0,
            wnd_proc: 0,
            d3d9_obj: 0,
            d3d9_dev: 0,
            frame_count: 0,
            active_scene: 0,
            last_scene_frame: 0,
            clear_color: 0xFF0A2444,
            width: w,
            height: h,
            // Sized at boot: placeholder states made during guest callbacks
            // must stay cheap to build.
            framebuffer: Vec::new(),
            draw: draw::DrawState::default(),
            perf_draw: Default::default(),
            perf_mark: None,
            perf_counts: (0, 0),
            miles: miles::MilesState::default(),
            movie: None,
            crt: Default::default(),
            finds: HashMap::new(),
            next_find: 0,
            mappings: HashMap::new(),
            next_mapping: 0,
            threads: Default::default(),
            reported_gaps: Default::default(),
            reported_targets: 0,
            vtables: HashMap::new(),
            game_root: PathBuf::from("."),
            assets_root: PathBuf::from("Assets"),
            save_root: PathBuf::from("build/guest-saves"),
            call_log: VecDeque::new(),
            call_counts: HashMap::new(),
            vfs: FpkVfs::new(),
        }
    }

    pub fn record_call(&mut self, key: &str) {
        // Boot-trace bookkeeping for the desktop harness only.
        if cfg!(target_os = "android") || crate::NO_RASTER.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        *self.call_counts.entry(key.to_string()).or_insert(0) += 1;
        if self.call_log.len() == 256 { self.call_log.pop_front(); }
        self.call_log.push_back(key.to_string());
    }
}

/// No shader support is reported on purpose: CreateVertexShader and
/// CreatePixelShader are not implemented, and the game has fixed-function
/// paths for cards without them (its water and terrain turn to garbage if it
/// is told shaders work).
/// Screen modes offered to the game. The size named in its Config.ini must be
/// one of these, or it refuses to start.
const MODES: [(u32, u32); 6] = [(640, 480), (800, 600), (960, 600), (1024, 600), (1024, 768), (1280, 720)];

fn write_device_caps(cpu: &mut GuestCpu, dst: u32, device_type: u32, adapter: u32) {
    if dst == 0 { return; }
    for off in (0..304u32).step_by(4) { cpu.mem.write_u32(dst + off, 0); }
    for (off, value) in [
        (0, device_type), (4, adapter), (28, 0x001b_ffff), // DevCaps
        (88, 2048), (92, 2048), // MaxTextureWidth/Height
        (148, 8), (152, 8), // MaxTextureBlendStages/MaxSimultaneousTextures
        (196, 0xfffe_0000), (200, 96), (204, 0xffff_0000), // no vertex or pixel shaders
    ] { cpu.mem.write_u32(dst + off, value); }
}

fn alloc_com_object(cpu: &mut GuestCpu, shims: &mut ShimState, tag: &str, vtable_entries: usize) -> u32 {
    let obj_addr = cpu.mem.alloc_zeroed(16);
    if obj_addr == 0 { return 0; }
    if let Some(&vtbl_addr) = shims.vtables.get(tag) {
        cpu.mem.write_u32(obj_addr,vtbl_addr);
        return obj_addr;
    }
    let vtbl_addr = cpu.mem.alloc_zeroed((vtable_entries * 4) as u32);
    if vtbl_addr == 0 { cpu.mem.free(obj_addr); return 0; }
    shims.vtables.insert(tag.to_owned(), vtbl_addr);
    cpu.mem.write_u32(obj_addr, vtbl_addr);
    for i in 0..vtable_entries {
        let thunk = shims.next_dyn_thunk;
        shims.next_dyn_thunk += 4;
        shims
            .dyn_exports
            .insert(thunk, format!("COM::{tag}::slot_{i}").into());
        cpu.mem.write_u32(vtbl_addr + (i as u32) * 4, thunk);
    }
    obj_addr
}

/// Patch every IAT slot in guest memory to either a data pointer (for MSVCR71 data exports)
/// or a unique thunk address `THUNK_BASE + idx * 4`.
pub fn install_iat_thunks(cpu: &mut GuestCpu, shims: &mut ShimState) {
    let exe_str = cpu.mem.alloc_cstr("Pirates!.exe");
    shims.cmdline_ptr = cpu.mem.alloc_cstr("\"Pirates!.exe\"");
    shims.argv_ptr = cpu.mem.alloc_zeroed(8);
    cpu.mem.write_u32(shims.argv_ptr, exe_str);
    shims.env_w_ptr = cpu.mem.alloc_zeroed(16);
    shims.env_a_ptr = cpu.mem.alloc_zeroed(16);
    shims.fmode_ptr = cpu.mem.alloc_zeroed(4);
    shims.commode_ptr = cpu.mem.alloc_zeroed(4);
    shims.locale_c_ptr = cpu.mem.alloc_cstr("C");
    shims.adjust_fdiv_ptr = cpu.mem.alloc_zeroed(4);
    shims.argc_ptr = cpu.mem.alloc_zeroed(4);
    cpu.mem.write_u32(shims.argc_ptr, 1);

    for (idx, &(iat_va, dll, name)) in IAT_ENTRIES.iter().enumerate() {
        // Data imports read directly by MSVC 7.1 CRT startup
        if dll.eq_ignore_ascii_case("MSVCR71.dll") {
            match name {
                "_acmdln" => {
                    let slot = cpu.mem.alloc_zeroed(4);
                    cpu.mem.write_u32(slot, shims.cmdline_ptr);
                    cpu.mem.write_u32(iat_va, slot);
                    continue;
                }
                "_adjust_fdiv" => {
                    cpu.mem.write_u32(iat_va, shims.adjust_fdiv_ptr);
                    continue;
                }
                "_fmode" => {
                    cpu.mem.write_u32(iat_va, shims.fmode_ptr);
                    continue;
                }
                "_commode" => {
                    cpu.mem.write_u32(iat_va, shims.commode_ptr);
                    continue;
                }
                "__argc" => {
                    cpu.mem.write_u32(iat_va, shims.argc_ptr);
                    continue;
                }
                "__argv" => {
                    let slot = cpu.mem.alloc_zeroed(4);
                    cpu.mem.write_u32(slot, shims.argv_ptr);
                    cpu.mem.write_u32(iat_va, slot);
                    continue;
                }
                _ => {}
            }
        }
        let thunk_va = THUNK_BASE + (idx as u32) * 4;
        cpu.mem.write_u32(iat_va, thunk_va);
    }
}

#[inline]
fn arg(cpu: &mut GuestCpu, idx: u32) -> u32 {
    cpu.mem.read_u32(cpu.esp.wrapping_add(4 + idx * 4))
}

#[inline]
fn ret_stdcall(cpu: &mut GuestCpu, n_args: u32, ret_val: u32) {
    cpu.last_return = cpu.pop32();
    cpu.esp = cpu.esp.wrapping_add(n_args * 4);
    cpu.eax = ret_val;
}

#[inline]
fn ret_cdecl(cpu: &mut GuestCpu, ret_val: u32) {
    cpu.last_return = cpu.pop32();
    cpu.eax = ret_val;
}

/// The bytes of a NUL-terminated guest string (CP1252).
fn read_guest_bytes(cpu: &mut GuestCpu, ptr: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(64);
    if ptr != 0 {
        while bytes.len() < 65536 {
            match cpu.mem.read_u8(ptr.wrapping_add(bytes.len() as u32)) {
                0 => break,
                b => bytes.push(b),
            }
        }
    }
    bytes
}

/// A guest string as one `char` per byte, so it survives a round trip.
fn read_guest_cstr(cpu: &mut GuestCpu, ptr: u32) -> String {
    // Nearly all are plain ASCII, which needs no second copy.
    String::from_utf8(read_guest_bytes(cpu, ptr))
        .unwrap_or_else(|e| e.into_bytes().into_iter().map(char::from).collect())
}

/// Compare two guest strings ignoring ASCII case, over at most `limit` bytes.
/// The game looks things up by name all the time, so this must not copy them.
fn compare_nocase(cpu: &mut GuestCpu, a: u32, b: u32, limit: u32) -> u32 {
    for i in 0..limit.min(65536) {
        let ca = if a == 0 { 0 } else { cpu.mem.read_u8(a.wrapping_add(i)).to_ascii_lowercase() };
        let cb = if b == 0 { 0 } else { cpu.mem.read_u8(b.wrapping_add(i)).to_ascii_lowercase() };
        if ca != cb {
            return if ca < cb { u32::MAX } else { 1 };
        }
        if ca == 0 {
            break;
        }
    }
    0
}

fn write_guest_cstr(cpu: &mut GuestCpu, ptr: u32, max_len: usize, s: &str) -> u32 {
    if ptr == 0 || max_len == 0 {
        return 0;
    }
    let bytes: Vec<u8> = s.chars().map(|c| u8::try_from(c as u32).unwrap_or(b'?')).collect();
    let n = bytes.len().min(max_len - 1);
    cpu.mem.write_bytes(ptr, &bytes[..n]);
    cpu.mem.write_u8(ptr + n as u32, 0);
    n as u32
}

// Never interpret a guest Win32 filename as an absolute host filename.
// Save writes are further restricted to the virtual My Documents tree.
fn guest_relative(raw:&str)->Option<String>{
    let p=raw.replace('\\',"/");
    if p.contains('\0')||p.starts_with("//"){return None}
    let mut path=p.trim_start_matches('/');
    if path.get(..10).is_some_and(|s|s.eq_ignore_ascii_case("c:/pirates")) &&
        (path.len()==10||path.as_bytes()[10]==b'/'){path=path[10..].trim_start_matches('/')}
    let mut parts=Vec::new();
    for c in path.split('/'){match c{""|"."=>(), ".."=>{parts.pop()?;},_ if c.contains(':')=>return None,_=>parts.push(c)}}
    Some(parts.join("/"))
}
fn save_path(st:&ShimState,path:&str)->Option<PathBuf>{
    let path=guest_relative(path)?;
    let (base,rest)=path.split_once('/').unwrap_or((&path,""));
    base.eq_ignore_ascii_case("saves").then(||st.save_root.join(rest))
}
fn case_path(base:&Path,path:&str)->Option<PathBuf>{
    let direct=base.join(path); if direct.exists(){return Some(direct)}
    let mut dir=base.to_path_buf();
    for name in path.split('/').filter(|s|!s.is_empty()){
        let p=dir.join(name);
        if p.exists(){dir=p}else{dir=fs::read_dir(dir).ok()?.flatten().find(|e|e.file_name().to_string_lossy().eq_ignore_ascii_case(name))?.path()}
    }
    Some(dir)
}
fn loose_path(st:&ShimState,raw:&str)->Option<PathBuf>{
    let rel=guest_relative(raw)?;
    if rel.is_empty(){return None}
    if let Some(p)=save_path(st,&rel){return p.exists().then_some(p)}
    let asset=rel.split_once('/').filter(|(a,_)|a.eq_ignore_ascii_case("assets")).map_or(rel.as_str(),|(_,b)|b);
    case_path(&st.game_root,&rel).or_else(||case_path(&st.assets_root,asset))
}
fn packed_key<'a>(st:&ShimState,n:&'a str)->Option<&'a str>{
    if st.vfs.files.contains_key(&n.to_ascii_lowercase()){Some(n)}else{
        n.rsplit('/').next().filter(|p|st.vfs.files.contains_key(&p.to_ascii_lowercase()))
    }
}
fn resolve_guest_file(cpu: &ShimState, raw_path: &str) -> Option<(files::FileData, Option<PathBuf>)> {
    #[cfg(debug_assertions)]
    if std::env::var_os("PIRATES_TRACE_FILES").is_some() { eprintln!("guest file: {raw_path:?}"); }
    let norm=guest_relative(raw_path)?;
    if let Some(data)=cpu.crt.overlay.get(&norm.to_ascii_lowercase()){return Some((data.clone().into(),None))}
    if let Some(p)=loose_path(cpu,&norm){let writable=p.starts_with(&cpu.save_root);return Some((files::FileData::open(&p,writable)?,Some(p)))}
    Some((cpu.vfs.read_asset(packed_key(cpu,&norm)?)?.into(),None))
}

/// Write a changed file back: to disk inside the save folder, else to memory.
fn persist(st:&mut ShimState,f:OpenGuestFile)->bool{
    if !f.dirty{return true}
    if let Some(path)=f.host_path.as_ref().filter(|p|p.starts_with(&st.save_root)){
        let Some(parent)=path.parent()else{return false};
        return fs::create_dir_all(parent).and_then(|_|fs::write(path,&*f.data)).is_ok();
    }
    st.crt.overlay.insert(f.name,f.data.to_vec());
    true
}

fn guest_sscanf(cpu: &mut GuestCpu, buf_ptr: u32, fmt_ptr: u32, args_ptr: u32) -> u32 {
    if buf_ptr == 0 || fmt_ptr == 0 {
        return (-1i32) as u32;
    }
    let input = read_guest_bytes(cpu, buf_ptr);
    let fmt = read_guest_bytes(cpu, fmt_ptr);
    let ib = &input[..];
    let fb = &fmt[..];
    let mut ii = 0usize;
    let mut fi = 0usize;
    let mut varg = 0u32;
    let mut matched = 0u32;
    let mut any_conv = false;

    let read_arg = |cpu: &mut GuestCpu, idx: u32| -> u32 {
        cpu.mem.read_u32(args_ptr.wrapping_add(idx * 4))
    };

    while fi < fb.len() {
        if fb[fi].is_ascii_whitespace() {
            while fi < fb.len() && fb[fi].is_ascii_whitespace() {
                fi += 1;
            }
            while ii < ib.len() && ib[ii].is_ascii_whitespace() {
                ii += 1;
            }
            continue;
        }
        if fb[fi] != b'%' {
            if ii < ib.len() && ib[ii] == fb[fi] {
                ii += 1;
                fi += 1;
                continue;
            } else {
                break;
            }
        }
        fi += 1;
        if fi >= fb.len() {
            break;
        }
        if fb[fi] == b'%' {
            if ii < ib.len() && ib[ii] == b'%' {
                ii += 1;
                fi += 1;
                continue;
            } else {
                break;
            }
        }

        let suppress = if fb[fi] == b'*' {
            fi += 1;
            true
        } else {
            false
        };

        let mut width: Option<usize> = None;
        while fi < fb.len() && fb[fi].is_ascii_digit() {
            width = Some(width.unwrap_or(0) * 10 + (fb[fi] - b'0') as usize);
            fi += 1;
        }

        let mut long_mod = 0i32; // -2=hh, -1=h, 0=default, 1=l, 2=ll/I64
        if fi < fb.len() {
            if fb[fi] == b'h' {
                fi += 1;
                long_mod = -1;
                if fi < fb.len() && fb[fi] == b'h' {
                    fi += 1;
                    long_mod = -2;
                }
            } else if fb[fi] == b'l' {
                fi += 1;
                long_mod = 1;
                if fi < fb.len() && fb[fi] == b'l' {
                    fi += 1;
                    long_mod = 2;
                }
            } else if fb[fi] == b'I' && fi + 2 < fb.len() && fb[fi + 1] == b'6' && fb[fi + 2] == b'4' {
                fi += 3;
                long_mod = 2;
            }
        }
        if fi >= fb.len() {
            break;
        }
        let spec = fb[fi];
        fi += 1;

        if spec == b'n' {
            if !suppress {
                let dst = read_arg(cpu, varg);
                varg += 1;
                if dst != 0 {
                    cpu.mem.write_u32(dst, ii as u32);
                }
            }
            continue;
        }

        any_conv = true;

        if !matches!(spec, b'c' | b'[') {
            while ii < ib.len() && ib[ii].is_ascii_whitespace() {
                ii += 1;
            }
        }
        if ii >= ib.len() {
            break;
        }

        let max_w = width.unwrap_or(usize::MAX);
        match spec {
            b'd' | b'i' | b'u' | b'x' | b'X' | b'o' | b'p' => {
                let start = ii;
                let mut neg = false;
                if ii - start < max_w && ii < ib.len() && (ib[ii] == b'-' || ib[ii] == b'+') {
                    neg = ib[ii] == b'-';
                    ii += 1;
                }
                let mut base: u32 = match spec {
                    b'x' | b'X' | b'p' => 16,
                    b'o' => 8,
                    b'i' => 0,
                    _ => 10,
                };
                if base == 0 || base == 16 {
                    if ii - start + 1 < max_w && ii + 1 < ib.len() && ib[ii] == b'0' && (ib[ii + 1] == b'x' || ib[ii + 1] == b'X') {
                        base = 16;
                        ii += 2;
                    } else if base == 0 {
                        if ii < ib.len() && ib[ii] == b'0' {
                            base = 8;
                        } else {
                            base = 10;
                        }
                    }
                }
                let digit_start = ii;
                let mut val: u64 = 0;
                while ii < ib.len() && (ii - start) < max_w {
                    let c = ib[ii] as char;
                    let Some(d) = c.to_digit(base) else { break };
                    val = val.wrapping_mul(base as u64).wrapping_add(d as u64);
                    ii += 1;
                }
                if ii == digit_start {
                    // Handle bare "0x" where '0' was valid in %i/%x? Fall back if start had '0'
                    if base == 16 && ii >= start + 2 && ib[ii - 2] == b'0' {
                        ii -= 1;
                        val = 0;
                    } else {
                        ii = start;
                        break;
                    }
                }
                let signed_val = if neg { (0u64).wrapping_sub(val) } else { val };
                if !suppress {
                    let dst = read_arg(cpu, varg);
                    varg += 1;
                    if dst != 0 {
                        match long_mod {
                            -2 => cpu.mem.write_u8(dst, signed_val as u8),
                            -1 => cpu.mem.write_u16(dst, signed_val as u16),
                            2 => cpu.mem.write_u64(dst, signed_val),
                            _ => cpu.mem.write_u32(dst, signed_val as u32),
                        }
                    }
                    matched += 1;
                }
            }
            b'f' | b'g' | b'e' | b'F' | b'G' | b'E' => {
                let start = ii;
                if ii < ib.len() && (ii - start) < max_w && (ib[ii] == b'-' || ib[ii] == b'+') {
                    ii += 1;
                }
                let mut has_digit = false;
                while ii < ib.len() && (ii - start) < max_w && ib[ii].is_ascii_digit() {
                    has_digit = true;
                    ii += 1;
                }
                if ii < ib.len() && (ii - start) < max_w && ib[ii] == b'.' {
                    ii += 1;
                    while ii < ib.len() && (ii - start) < max_w && ib[ii].is_ascii_digit() {
                        has_digit = true;
                        ii += 1;
                    }
                }
                if has_digit && ii < ib.len() && (ii - start) < max_w && (ib[ii] == b'e' || ib[ii] == b'E') {
                    let exp_pos = ii;
                    ii += 1;
                    if ii < ib.len() && (ii - start) < max_w && (ib[ii] == b'-' || ib[ii] == b'+') {
                        ii += 1;
                    }
                    let exp_digits = ii;
                    while ii < ib.len() && (ii - start) < max_w && ib[ii].is_ascii_digit() {
                        ii += 1;
                    }
                    if ii == exp_digits {
                        ii = exp_pos;
                    }
                }
                if !has_digit {
                    ii = start;
                    break;
                }
                let slice = std::str::from_utf8(&ib[start..ii]).unwrap_or("0");
                let fval: f64 = slice.parse().unwrap_or(0.0);
                if !suppress {
                    let dst = read_arg(cpu, varg);
                    varg += 1;
                    if dst != 0 {
                        if long_mod >= 1 {
                            cpu.mem.write_u64(dst, fval.to_bits());
                        } else {
                            cpu.mem.write_u32(dst, (fval as f32).to_bits());
                        }
                    }
                    matched += 1;
                }
            }
            b's' => {
                let start = ii;
                while ii < ib.len() && (ii - start) < max_w && !ib[ii].is_ascii_whitespace() {
                    ii += 1;
                }
                if ii == start {
                    break;
                }
                if !suppress {
                    let dst = read_arg(cpu, varg);
                    varg += 1;
                    if dst != 0 {
                        cpu.mem.write_bytes(dst, &ib[start..ii]);
                        cpu.mem.write_u8(dst.wrapping_add((ii - start) as u32), 0);
                    }
                    matched += 1;
                }
            }
            b'c' => {
                let count = width.unwrap_or(1);
                if ii + count > ib.len() {
                    break;
                }
                if !suppress {
                    let dst = read_arg(cpu, varg);
                    varg += 1;
                    if dst != 0 {
                        cpu.mem.write_bytes(dst, &ib[ii..ii + count]);
                    }
                    matched += 1;
                }
                ii += count;
            }
            b'[' => {
                let negate = if fi < fb.len() && fb[fi] == b'^' {
                    fi += 1;
                    true
                } else {
                    false
                };
                let mut set = [false; 256];
                let mut first = true;
                let mut prev: Option<u8> = None;
                while fi < fb.len() {
                    let c = fb[fi];
                    if c == b']' && !first {
                        fi += 1;
                        break;
                    }
                    first = false;
                    if c == b'-' && prev.is_some() && fi + 1 < fb.len() && fb[fi + 1] != b']' {
                        let lo = prev.unwrap();
                        let hi = fb[fi + 1];
                        if lo <= hi {
                            for b in lo..=hi {
                                set[b as usize] = true;
                            }
                        }
                        prev = None;
                        fi += 2;
                    } else {
                        set[c as usize] = true;
                        prev = Some(c);
                        fi += 1;
                    }
                }
                let start = ii;
                while ii < ib.len() && (ii - start) < max_w {
                    let in_set = set[ib[ii] as usize];
                    if in_set == negate {
                        break;
                    }
                    ii += 1;
                }
                if ii == start {
                    break;
                }
                if !suppress {
                    let dst = read_arg(cpu, varg);
                    varg += 1;
                    if dst != 0 {
                        cpu.mem.write_bytes(dst, &ib[start..ii]);
                        cpu.mem.write_u8(dst.wrapping_add((ii - start) as u32), 0);
                    }
                    matched += 1;
                }
            }
            _ => break,
        }
    }

    if matched == 0 && any_conv && ii >= ib.len() {
        (-1i32) as u32
    } else {
        matched
    }
}

/// VC7.1 `std::string(...)` for a `this` in ECX: 16 inline bytes or a pointer.
fn construct_string(cpu: &mut GuestCpu, bytes: &[u8]) {
    let this = cpu.ecx;
    let len = bytes.len() as u32;
    cpu.mem.write_bytes(this, &[0; 28]);
    if len < 16 {
        cpu.mem.write_bytes(this + 4, bytes);
        cpu.mem.write_u32(this + 24, 15);
    } else {
        let p = crt::alloc_bytes(cpu, bytes);
        cpu.mem.write_u32(this + 4, p);
        cpu.mem.write_u32(this + 24, len | 15);
    }
    cpu.mem.write_u32(this + 20, len);
    ret_stdcall(cpu, 1, this);
}

pub fn dispatch_thunk(cpu: &mut GuestCpu, thunk_va: u32) {
    let mut boxed = cpu
        .host_state
        .take()
        .and_then(|b| b.downcast::<ShimState>().ok())
        .expect("ShimState missing from GuestCpu.host_state");
    report_translation_gaps(cpu, &mut boxed);
    dispatch_thunk_inner(cpu, &mut boxed, thunk_va);
    let block = boxed.threads.pending.take();
    if cpu.host_state.is_none() {
        cpu.host_state = Some(boxed);
    }
    // The shim has returned to the guest, so this is a safe place to switch.
    if let Some(block) = block {
        threads::switch(cpu, block);
    }
}

fn dispatch_thunk_inner(cpu: &mut GuestCpu, shims: &mut ShimState, thunk_va: u32) {
    if thunk_va >= THUNK_BASE + 0x2000 {
        if let Some(sym) = shims.dyn_exports.get(&thunk_va).cloned() {
            shims.record_call(&sym);
            dispatch_dynamic_symbol(cpu, shims, &sym);
            return;
        }
    }

    let idx = ((thunk_va - THUNK_BASE) / 4) as usize;
    let Some(&(_iat_va, dll, name)) = IAT_ENTRIES.get(idx) else {
        ret_cdecl(cpu, 0);
        return;
    };

    if !cfg!(target_os = "android") && !crate::NO_RASTER.load(std::sync::atomic::Ordering::Relaxed) {
        shims.record_call(&format!("{dll}!{name}"));
    }
    if crt::dispatch(cpu, shims, dll, name) {
        return;
    }

    match (dll, name) {
        // ==================== KERNEL32.dll ====================
        ("KERNEL32.dll", "GetModuleHandleA") => {
            let p = arg(cpu, 0);
            if p == 0 {
                ret_stdcall(cpu, 1, IMAGE_BASE);
            } else {
                let m = read_guest_cstr(cpu, p).to_ascii_lowercase();
                let h = shims.loaded_modules.get(&m).copied().unwrap_or(IMAGE_BASE);
                ret_stdcall(cpu, 1, h);
            }
        }
        ("KERNEL32.dll", "LoadLibraryA") => {
            let p = arg(cpu, 0);
            let name_s = read_guest_cstr(cpu, p).to_ascii_lowercase();
            let next_h = 0x7100_0000 + (shims.loaded_modules.len() as u32) * 0x0010_0000;
            let h = *shims.loaded_modules.entry(name_s).or_insert(next_h);
            ret_stdcall(cpu, 1, h);
        }
        ("KERNEL32.dll", "FreeLibrary") => ret_stdcall(cpu, 1, 1),
        ("KERNEL32.dll", "GetProcAddress") => {
            let hmod = arg(cpu, 0);
            let proc_p = arg(cpu, 1);
            let proc_name = if proc_p < 0x10000 {
                format!("ord_{proc_p}")
            } else {
                read_guest_cstr(cpu, proc_p)
            };
            let dll_tag = shims
                .loaded_modules
                .iter()
                .find_map(|(k, &v)| if v == hmod { Some(k.clone()) } else { None })
                .unwrap_or_else(|| "dynamic.dll".to_string());
            let thunk = shims.next_dyn_thunk;
            shims.next_dyn_thunk += 4;
            shims
                .dyn_exports
                .insert(thunk, format!("{dll_tag}!{proc_name}").into());
            ret_stdcall(cpu, 2, thunk);
        }
        ("KERNEL32.dll", "GetModuleFileNameA") => {
            let buf = arg(cpu, 1);
            let max_len = arg(cpu, 2) as usize;
            let n = write_guest_cstr(cpu, buf, max_len, "C:\\Pirates\\Pirates!.exe");
            ret_stdcall(cpu, 3, n);
        }
        ("KERNEL32.dll", "GetCommandLineA") => {
            let p = shims.cmdline_ptr;
            ret_stdcall(cpu, 0, p);
        }
        ("KERNEL32.dll", "GetCurrentDirectoryA") => {
            let max_len = arg(cpu, 0) as usize;
            let buf = arg(cpu, 1);
            let n = write_guest_cstr(cpu, buf, max_len, "C:\\Pirates");
            ret_stdcall(cpu, 2, n);
        }
        ("KERNEL32.dll", "SetCurrentDirectoryA") => ret_stdcall(cpu, 1, 1),
        ("KERNEL32.dll", "GetFileAttributesA") => {
            let p = { let _a = arg(cpu, 0); read_guest_cstr(cpu, _a) };
            if let Some(entry)=loose_path(shims,&p) {
                ret_stdcall(cpu,1,if entry.is_dir(){0x10}else{0x80});
            } else if guest_relative(&p).as_deref().and_then(|n|packed_key(shims,n)).is_some() {
                ret_stdcall(cpu, 1, 0x80); // FILE_ATTRIBUTE_NORMAL
            } else {
                shims.last_error = 2; // ERROR_FILE_NOT_FOUND
                ret_stdcall(cpu, 1, 0xFFFF_FFFF);
            }
        }
        ("KERNEL32.dll", "CreateFileW") => {
            shims.last_error = 2;
            ret_stdcall(cpu, 7, 0xFFFF_FFFF);
        }
        ("KERNEL32.dll", "GetFileSize") => {
            let h = arg(cpu, 0);
            let high_p = arg(cpu, 1);
            if high_p != 0 {
                cpu.mem.write_u32(high_p, 0);
            }
            let sz = shims
                .open_files
                .get(&h)
                .map(|f| f.data.len() as u32)
                .unwrap_or(0xFFFF_FFFF);
            ret_stdcall(cpu, 2, sz);
        }
        ("KERNEL32.dll", "SetFilePointer") => {
            let h = arg(cpu, 0);
            let dist = arg(cpu, 1) as i32;
            let method = arg(cpu, 3);
            let new_pos = if let Some(f) = shims.open_files.get_mut(&h) {
                let base = match method {
                    0 => 0i64,
                    1 => f.pos as i64,
                    2 => f.data.len() as i64,
                    _ => 0i64,
                };
                let p = (base + dist as i64).max(0) as usize;
                f.pos = p;
                p as u32
            } else {
                0xFFFF_FFFF
            };
            ret_stdcall(cpu, 4, new_pos);
        }
        ("KERNEL32.dll", "CloseHandle") => {
            let h = arg(cpu, 0);
            shims.threads.close(h);
            shims.mappings.remove(&h);
            let ok=shims.open_files.remove(&h).map_or(true,|f|persist(shims,f));
            ret_stdcall(cpu, 1, ok as u32);
        }
        ("KERNEL32.dll", "CreateFileMappingA") => {
            // The mapping outlives the file handle, so it gets its own.
            let h = arg(cpu, 0);
            let data = shims.open_files.get(&h).map(|f| f.data.clone());
            let handle = data.map_or(0, |data| {
                shims.next_mapping += 4;
                let handle = 0x2100_0000 + shims.next_mapping;
                shims.mappings.insert(handle, data);
                handle
            });
            ret_stdcall(cpu, 6, handle);
        }
        ("KERNEL32.dll", "MapViewOfFile") => {
            let (h, offset_high, offset_low, length) = (arg(cpu, 0), arg(cpu, 2), arg(cpu, 3), arg(cpu, 4));
            let mut view = 0;
            if let Some(data) = shims.mappings.get(&h) {
                let offset = ((offset_high as u64) << 32 | offset_low as u64).min(data.len() as u64) as usize;
                let rest = data.len() - offset;
                let length = if length == 0 { rest } else { (length as usize).min(rest) };
                view = cpu.mem.map_view(std::sync::Arc::new(data.clone()), offset, length);
                if view == 0 {
                    crate::log_line(&format!("no room to map {length} bytes"));
                }
            }
            ret_stdcall(cpu, 5, view);
        }
        ("KERNEL32.dll", "UnmapViewOfFile") => {
            let view = arg(cpu, 0);
            let ok = cpu.mem.unmap_view(view);
            ret_stdcall(cpu, 1, ok as u32);
        }
        ("KERNEL32.dll", n @ ("FindFirstFileA" | "FindNextFileA" | "FindClose")) => find::dispatch(cpu, shims, n),
        ("KERNEL32.dll", "CreateDirectoryA") => {
            let ptr=arg(cpu,0); let p=read_guest_cstr(cpu,ptr);
            let ok=save_path(shims,&p).is_some_and(|dir|fs::create_dir_all(dir).is_ok());
            ret_stdcall(cpu,2,ok as u32);
        }
        ("KERNEL32.dll", "GetSystemInfo") => {
            let lp = arg(cpu, 0);
            if lp != 0 {
                for off in (0..36u32).step_by(4) {
                    cpu.mem.write_u32(lp + off, 0);
                }
                cpu.mem.write_u32(lp + 4, 4096); // dwPageSize
                cpu.mem.write_u32(lp + 8, 0x0001_0000); // lpMinimumApplicationAddress
                cpu.mem.write_u32(lp + 12, 0x7FFE_FFFF); // lpMaximumApplicationAddress
                cpu.mem.write_u32(lp + 16, 1); // dwActiveProcessorMask
                cpu.mem.write_u32(lp + 20, 1); // dwNumberOfProcessors
                cpu.mem.write_u32(lp + 24, 586); // dwProcessorType
            }
            ret_stdcall(cpu, 1, 0);
        }
        ("KERNEL32.dll", "IsProcessorFeaturePresent") => {
            let feat = arg(cpu, 0);
            // Only CMPXCHG (2) and RDTSC (8). Advertising MMX/SSE/3DNow! steers
            // the engine and D3DX into SIMD paths the lifter cannot execute.
            ret_stdcall(cpu, 1, matches!(feat, 2 | 8) as u32);
        }
        ("KERNEL32.dll", "GetUserDefaultLangID") => ret_stdcall(cpu, 0, 0x0409),
        ("KERNEL32.dll", "lstrcmpiA") => {
            let (a, b) = (arg(cpu, 0), arg(cpu, 1));
            let r = compare_nocase(cpu, a, b, u32::MAX);
            ret_stdcall(cpu, 2, r);
        }
        ("KERNEL32.dll", "OutputDebugStringA") => ret_stdcall(cpu, 1, 0),
        ("KERNEL32.dll", n @ ("Sleep" | "SleepEx")) => {
            let ms = arg(cpu, 0);
            shims.threads.sleep(ms);
            ret_stdcall(cpu, if n == "Sleep" { 1 } else { 2 }, 0);
        }
        ("KERNEL32.dll", "CreateThread") => {
            let (start, param, flags, id_out) = (arg(cpu, 2), arg(cpu, 3), arg(cpu, 4), arg(cpu, 5));
            let (handle, id) = shims.threads.spawn(start, param, flags & 4 != 0);
            if id_out != 0 {
                cpu.mem.write_u32(id_out, id);
            }
            ret_stdcall(cpu, 6, handle);
        }
        ("KERNEL32.dll", "SetThreadPriority") => ret_stdcall(cpu, 2, 1),
        ("KERNEL32.dll", n @ ("ResumeThread" | "SuspendThread")) => {
            let h = arg(cpu, 0);
            let previous = shims.threads.suspend(h, if n == "ResumeThread" { -1 } else { 1 });
            if n == "SuspendThread" && shims.threads.is_current(h) {
                shims.threads.yield_now();
            }
            ret_stdcall(cpu, 1, previous);
        }
        ("KERNEL32.dll", "GetExitCodeThread") => {
            let (h, out) = (arg(cpu, 0), arg(cpu, 1));
            let code = shims.threads.exit_code(h);
            if out != 0 {
                cpu.mem.write_u32(out, code);
            }
            ret_stdcall(cpu, 2, 1);
        }
        ("KERNEL32.dll", "ExitThread") => {
            let code = arg(cpu, 0);
            shims.threads.exit_current(code);
            ret_stdcall(cpu, 1, 0);
        }
        ("KERNEL32.dll", "CreateEventA") => {
            let (manual, set) = (arg(cpu, 1) != 0, arg(cpu, 2) != 0);
            let h = shims.threads.create(threads::Object::Event { manual, set });
            ret_stdcall(cpu, 4, h);
        }
        ("KERNEL32.dll", n @ ("SetEvent" | "ResetEvent")) => {
            let h = arg(cpu, 0);
            shims.threads.set_event(h, n == "SetEvent");
            ret_stdcall(cpu, 1, 1);
        }
        ("KERNEL32.dll", "CreateMutexA") => {
            let depth = (arg(cpu, 1) != 0) as u32;
            let owner = shims.threads.current_id() as usize - 1;
            let h = shims.threads.create(threads::Object::Mutex { owner, depth });
            ret_stdcall(cpu, 3, h);
        }
        ("KERNEL32.dll", "ReleaseMutex") => {
            let h = arg(cpu, 0);
            shims.threads.release_mutex(h);
            ret_stdcall(cpu, 1, 1);
        }
        ("KERNEL32.dll", "CreateSemaphoreA") => {
            let (count, max) = (arg(cpu, 1) as i32 as i64, arg(cpu, 2) as i32 as i64);
            let h = shims.threads.create(threads::Object::Semaphore { count, max });
            ret_stdcall(cpu, 4, h);
        }
        ("KERNEL32.dll", "ReleaseSemaphore") => {
            let (h, amount, out) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2));
            let previous = shims.threads.release_semaphore(h, amount);
            if out != 0 {
                cpu.mem.write_u32(out, previous);
            }
            ret_stdcall(cpu, 3, 1);
        }
        ("KERNEL32.dll", "WaitForSingleObject") => {
            let (h, ms) = (arg(cpu, 0), arg(cpu, 1));
            let result = shims.threads.wait(h, ms);
            ret_stdcall(cpu, 2, result);
        }
        ("KERNEL32.dll", "WaitForMultipleObjects") => {
            let (count, list, all, ms) = (arg(cpu, 0).min(64), arg(cpu, 1), arg(cpu, 2) != 0, arg(cpu, 3));
            let handles: Vec<u32> = (0..count).map(|i| cpu.mem.read_u32(list + 4 * i)).collect();
            let result = shims.threads.wait_many(handles, all, ms);
            ret_stdcall(cpu, 4, result);
        }
        ("KERNEL32.dll", "GetVersion") => ret_stdcall(cpu, 0, 0x0A28_0105),
        ("KERNEL32.dll", "GetVersionExA") => {
            let lp = arg(cpu, 0);
            if lp != 0 {
                cpu.mem.write_u32(lp + 4, 5);
                cpu.mem.write_u32(lp + 8, 1);
                cpu.mem.write_u32(lp + 12, 2600);
                cpu.mem.write_u32(lp + 16, 2);
            }
            ret_stdcall(cpu, 1, 1);
        }
        ("KERNEL32.dll", "GetStartupInfoA") => {
            let lp = arg(cpu, 0);
            if lp != 0 {
                for off in (0..68u32).step_by(4) {
                    cpu.mem.write_u32(lp + off, 0);
                }
                cpu.mem.write_u32(lp, 68);
            }
            ret_stdcall(cpu, 1, 0);
        }
        ("KERNEL32.dll", "GetStdHandle") => {
            let w = arg(cpu, 0);
            ret_stdcall(cpu, 1, w);
        }
        ("KERNEL32.dll", "GetFileType") => ret_stdcall(cpu, 1, 2),
        ("KERNEL32.dll", "GetACP") | ("KERNEL32.dll", "GetOEMCP") => ret_stdcall(cpu, 0, 1252),
        ("KERNEL32.dll", "GetCPInfo") => {
            let lp = arg(cpu, 1);
            if lp != 0 {
                cpu.mem.write_u32(lp, 1);
                cpu.mem.write_u8(lp + 4, b'?');
            }
            ret_stdcall(cpu, 2, 1);
        }
        ("KERNEL32.dll", "GetEnvironmentStringsW") => {
            let p = shims.env_w_ptr;
            ret_stdcall(cpu, 0, p);
        }
        ("KERNEL32.dll", "FreeEnvironmentStringsW") => ret_stdcall(cpu, 1, 1),
        ("KERNEL32.dll", "GetCurrentProcess") => ret_stdcall(cpu, 0, 0xFFFF_FFFF),
        ("KERNEL32.dll", "GetCurrentProcessId") => ret_stdcall(cpu, 0, 1337),
        ("KERNEL32.dll", "GetCurrentThreadId") => {
            let id = shims.threads.current_id();
            ret_stdcall(cpu, 0, id);
        }
        ("KERNEL32.dll", "GetTickCount") | ("WINMM.dll", "timeGetTime") => {
            let ms = shims.start_time.elapsed().as_millis() as u32;
            ret_stdcall(cpu, 0, ms.wrapping_add(1000));
        }
        ("KERNEL32.dll", "QueryPerformanceFrequency") => {
            let lp = arg(cpu, 0);
            if lp != 0 {
                cpu.mem.write_u64(lp, 1_000_000);
            }
            ret_stdcall(cpu, 1, 1);
        }
        ("KERNEL32.dll", "QueryPerformanceCounter") => {
            let lp = arg(cpu, 0);
            let us = shims.start_time.elapsed().as_micros() as u64;
            if lp != 0 {
                cpu.mem.write_u64(lp, us);
            }
            ret_stdcall(cpu, 1, 1);
        }
        ("KERNEL32.dll", "GetLastError") => {
            let err = shims.last_error;
            ret_stdcall(cpu, 0, err);
        }
        ("KERNEL32.dll", "SetLastError") => {
            shims.last_error = arg(cpu, 0);
            ret_stdcall(cpu, 1, 0);
        }
        ("KERNEL32.dll", "HeapCreate") => ret_stdcall(cpu, 3, 0x0001_0000),
        ("KERNEL32.dll", "GetProcessHeap") => ret_stdcall(cpu, 0, 0x0001_0000),
        ("KERNEL32.dll", "HeapDestroy") => ret_stdcall(cpu, 1, 1),
        ("KERNEL32.dll", "HeapAlloc") => {
            let flags = arg(cpu, 1);
            let size = arg(cpu, 2);
            let ptr = if (flags & 0x08) != 0 {
                cpu.mem.alloc_zeroed(size)
            } else {
                cpu.mem.alloc(size)
            };
            ret_stdcall(cpu, 3, ptr);
        }
        ("KERNEL32.dll", "HeapReAlloc") => {
            let ptr = arg(cpu, 2);
            let size = arg(cpu, 3);
            let new_ptr = cpu.mem.realloc(ptr, size);
            ret_stdcall(cpu, 4, new_ptr);
        }
        ("KERNEL32.dll", "HeapFree") => {
            let ptr = arg(cpu, 2);
            cpu.mem.free(ptr);
            ret_stdcall(cpu, 3, 1);
        }
        ("KERNEL32.dll", "InitializeCriticalSection") | ("KERNEL32.dll", "DeleteCriticalSection") => {
            ret_stdcall(cpu, 1, 0)
        }
        ("KERNEL32.dll", n @ ("EnterCriticalSection" | "LeaveCriticalSection")) => {
            let at = arg(cpu, 0);
            if n == "EnterCriticalSection" {
                shims.threads.enter_section(at);
            } else {
                shims.threads.leave_section(at);
            }
            ret_stdcall(cpu, 1, 0);
        }
        ("KERNEL32.dll", "TlsAlloc") => {
            let idx = shims.tls_slots.len() as u32;
            shims.tls_slots.push(0);
            ret_stdcall(cpu, 0, idx);
        }
        ("KERNEL32.dll", "TlsGetValue") => {
            let idx = arg(cpu, 0) as usize;
            let val = shims.tls_slots.get(idx).copied().unwrap_or(0);
            ret_stdcall(cpu, 1, val);
        }
        ("KERNEL32.dll", "TlsSetValue") => {
            let idx = arg(cpu, 0) as usize;
            let val = arg(cpu, 1);
            if let Some(slot) = shims.tls_slots.get_mut(idx) {
                *slot = val;
            }
            ret_stdcall(cpu, 2, 1);
        }
        ("KERNEL32.dll", "TlsFree") => ret_stdcall(cpu, 1, 1),
        ("KERNEL32.dll", "InterlockedExchange") => {
            let target = arg(cpu, 0);
            let val = arg(cpu, 1);
            let old = cpu.mem.read_u32(target);
            cpu.mem.write_u32(target, val);
            ret_stdcall(cpu, 2, old);
        }
        ("KERNEL32.dll", "InterlockedCompareExchange") => {
            let target = arg(cpu, 0);
            let exch = arg(cpu, 1);
            let comp = arg(cpu, 2);
            let old = cpu.mem.read_u32(target);
            if old == comp {
                cpu.mem.write_u32(target, exch);
            }
            ret_stdcall(cpu, 3, old);
        }
        ("KERNEL32.dll", "InterlockedIncrement") => {
            let target = arg(cpu, 0);
            let new_v = cpu.mem.read_u32(target).wrapping_add(1);
            cpu.mem.write_u32(target, new_v);
            ret_stdcall(cpu, 1, new_v);
        }
        ("KERNEL32.dll", "InterlockedDecrement") => {
            let target = arg(cpu, 0);
            let new_v = cpu.mem.read_u32(target).wrapping_sub(1);
            cpu.mem.write_u32(target, new_v);
            ret_stdcall(cpu, 1, new_v);
        }
        ("KERNEL32.dll", "SetHandleCount") => {
            let c = arg(cpu, 0);
            ret_stdcall(cpu, 1, c);
        }
        ("KERNEL32.dll", "SetUnhandledExceptionFilter") => ret_stdcall(cpu, 1, 0),
        ("KERNEL32.dll", "ExitProcess") => {
            cpu.exit_code = arg(cpu, 0) as i32;
            cpu.halted = true;
            ret_stdcall(cpu, 1, 0);
        }

        // ==================== USER32.dll / GDI32.dll ====================
        ("USER32.dll", "RegisterClassExA") => {
            let wndclass_p = arg(cpu, 0);
            if wndclass_p != 0 {
                shims.wnd_proc = cpu.mem.read_u32(wndclass_p + 8);
            }
            ret_stdcall(cpu, 1, 0xC001);
        }
        ("USER32.dll", "CreateWindowExA") => {
            let w = arg(cpu, 6);
            let h = arg(cpu, 7);
            if w > 0 && w < 4096 {
                shims.width = w;
            }
            if h > 0 && h < 4096 {
                shims.height = h;
            }
            let hw = shims.hwnd_main;
            // There is no user32 on Android to notify the guest that its
            // top-level window became active. Without this the game's main
            // loop intentionally sleeps and never renders.
            if let Ok(mut input) = global_input().lock() {
                let size = (shims.height << 16) | shims.width;
                let time = shims.start_time.elapsed().as_millis() as u32;
                for (msg,wparam,lparam) in [(0x0005,0,size), (0x001c,1,0), (0x0006,1,0), (0x0007,0,0)] {
                    input.msg_queue.push_back(WinMsg { hwnd: hw, msg, wparam, lparam, time, pt_x: 0, pt_y: 0 });
                }
            }
            ret_stdcall(cpu, 12, hw);
        }
        ("USER32.dll", "ShowWindow") => ret_stdcall(cpu, 2, 1),
        ("USER32.dll", "SetForegroundWindow") => ret_stdcall(cpu, 1, 1),
        ("USER32.dll", "DestroyWindow") | ("USER32.dll", "IsIconic") => ret_stdcall(cpu, 1, 0),
        ("USER32.dll", "MoveWindow") => ret_stdcall(cpu, 6, 1),
        ("USER32.dll", "AdjustWindowRectEx") | ("USER32.dll", "SystemParametersInfoA") => {
            ret_stdcall(cpu, 4, 1)
        }
        ("USER32.dll", "ScreenToClient") => ret_stdcall(cpu, 2, 1),
        ("USER32.dll", "FindWindowA") => ret_stdcall(cpu, 2, 0),
        ("USER32.dll", "LoadIconA") | ("USER32.dll", "LoadCursorA") => ret_stdcall(cpu, 2, 0x1001),
        ("USER32.dll", "LoadCursorFromFileA") | ("USER32.dll", "SetCursor") => {
            ret_stdcall(cpu, 1, 0x1001)
        }
        ("USER32.dll", "GetCursor") => ret_stdcall(cpu, 0, 0x1001),
        ("USER32.dll", "ShowCursor") => {
            // This is a signed display count, not a BOOL. The game loops
            // until ShowCursor(FALSE) reports that the cursor is hidden.
            shims.cursor_display_count = if arg(cpu, 0) != 0 {
                shims.cursor_display_count.saturating_add(1)
            } else { shims.cursor_display_count.saturating_sub(1) };
            ret_stdcall(cpu, 1, shims.cursor_display_count as u32);
        }
        ("USER32.dll", "SetClassLongA") => ret_stdcall(cpu, 3, 0),
        ("USER32.dll", "WaitMessage") => ret_stdcall(cpu, 0, 1),
        ("USER32.dll", "PeekMessageA") => {
            miles::pump_callbacks(cpu, shims);
            shims.threads.yield_now();
            let lp_msg = arg(cpu, 0);
            let remove_flags = arg(cpu, 4);
            let popped = global_input()
                .lock()
                .ok()
                .and_then(|mut inp| inp.next_message(remove_flags & 1 != 0, shims.frame_count));
            if let Some(m) = popped {
                if lp_msg != 0 {
                    cpu.mem.write_u32(lp_msg + 0, m.hwnd);
                    cpu.mem.write_u32(lp_msg + 4, m.msg);
                    cpu.mem.write_u32(lp_msg + 8, m.wparam);
                    cpu.mem.write_u32(lp_msg + 12, m.lparam);
                    cpu.mem.write_u32(lp_msg + 16, m.time);
                    cpu.mem.write_u32(lp_msg + 20, m.pt_x as u32);
                    cpu.mem.write_u32(lp_msg + 24, m.pt_y as u32);
                }
                ret_stdcall(cpu, 5, 1);
            } else {
                ret_stdcall(cpu, 5, 0);
            }
        }
        ("USER32.dll", "TranslateMessage") => ret_stdcall(cpu, 1, 1),
        ("USER32.dll", "DispatchMessageA") => {
            let lp_msg = arg(cpu, 0);
            let wp = shims.wnd_proc;
            if lp_msg != 0 && wp != 0 {
                let hwnd = cpu.mem.read_u32(lp_msg + 0);
                let msg = cpu.mem.read_u32(lp_msg + 4);
                let wparam = cpu.mem.read_u32(lp_msg + 8);
                let lparam = cpu.mem.read_u32(lp_msg + 12);
                let tmp = std::mem::replace(shims, ShimState::new());
                cpu.host_state = Some(Box::new(tmp));
                cpu.push32(lparam);
                cpu.push32(wparam);
                cpu.push32(msg);
                cpu.push32(hwnd);
                cpu.push32(0xDEAD_2020);
                cpu.dispatch_call(wp);
                if let Some(back) = cpu.host_state.take().and_then(|b| b.downcast::<ShimState>().ok()) {
                    *shims = *back;
                }
            }
            ret_stdcall(cpu, 1, 0);
        }
        ("USER32.dll", "DefWindowProcA") => ret_stdcall(cpu, 4, 0),
        ("USER32.dll", "PostQuitMessage") => {
            cpu.exit_code = arg(cpu, 0) as i32;
            cpu.halted = true;
            ret_stdcall(cpu, 1, 0);
        }
        ("USER32.dll", "GetAsyncKeyState") | ("USER32.dll", "GetKeyState") => {
            let vk = (arg(cpu, 0) & 0xFF) as usize;
            let down = global_input().lock().map(|i| i.keys[vk]).unwrap_or(false);
            ret_stdcall(cpu, 1, if down { 0x8001 } else { 0 });
        }
        ("USER32.dll", "MapVirtualKeyA") => {
            let (code, kind) = (arg(cpu, 0), arg(cpu, 1));
            let out = match kind {
                0 => crate::input::scan_code(code),
                1 | 3 => crate::input::virtual_key(code),
                2 => match code { 0x30..=0x39 | 0x41..=0x5A | 0x08 | 0x0D | 0x1B | 0x20 => code, 0x60..=0x69 => code - 0x30, _ => 0 },
                _ => 0,
            };
            ret_stdcall(cpu, 2, out);
        }
        ("USER32.dll", "GetKeyboardState") => {
            let lp = arg(cpu, 0);
            if lp != 0 {
                if let Ok(inp) = global_input().lock() {
                    for i in 0..256usize {
                        cpu.mem.write_u8(lp + i as u32, if inp.keys[i] { 0x80 } else { 0 });
                    }
                }
            }
            ret_stdcall(cpu, 1, 1);
        }
        ("USER32.dll", "SetKeyboardState") => ret_stdcall(cpu, 1, 1),
        ("USER32.dll", "SendInput") => {
            let n = arg(cpu, 0);
            ret_stdcall(cpu, 3, n);
        }
        ("GDI32.dll", "GetStockObject") => ret_stdcall(cpu, 1, 0x3001),
        ("GDI32.dll", "DeleteObject") => ret_stdcall(cpu, 1, 1),

        // ==================== ADVAPI32 / SHELL32 / OLE32 / VERSION / WINMM ====================
 // ERROR_FILE_NOT_FOUND -> uses defaults
        ("SHELL32.dll", "SHGetSpecialFolderPathA") => {
            let buf = arg(cpu, 1);
            write_guest_cstr(cpu, buf, 260, "C:\\Pirates\\Saves");
            ret_stdcall(cpu, 4, 1);
        }
        ("SHELL32.dll", "SHChangeNotify") => ret_stdcall(cpu, 4, 0),
        ("SHELL32.dll", "ShellExecuteA") => ret_stdcall(cpu, 6, 33),
        ("ole32.dll", "CoInitialize") => ret_stdcall(cpu, 1, 0),
        ("ole32.dll", "CoUninitialize") => ret_stdcall(cpu, 0, 0),
        ("ole32.dll", "CoCreateInstance") => ret_stdcall(cpu, 5, 0x8004_0154),
        ("VERSION.dll", "GetFileVersionInfoSizeA") => {
            let lpdw = arg(cpu, 1);
            if lpdw != 0 {
                cpu.mem.write_u32(lpdw, 0);
            }
            ret_stdcall(cpu, 2, 256);
        }
        ("VERSION.dll", "GetFileVersionInfoA") => {
            let len = (arg(cpu, 2) as usize).min(256);
            let dst = arg(cpu, 3);
            if dst != 0 && len >= 128 {
                for i in 0..len as u32 {
                    cpu.mem.write_u8(dst + i, 0);
                }
                // VS_FIXEDFILEINFO: DirectX 9.0c -> 4.09.00.0904
                cpu.mem.write_u32(dst + 0, 0xFEEF_04BD);
                cpu.mem.write_u32(dst + 4, 0x0001_0000);
                cpu.mem.write_u32(dst + 8, 0x0004_0009);
                cpu.mem.write_u32(dst + 12, 0x0000_0388);
                cpu.mem.write_u32(dst + 16, 0x0004_0009);
                cpu.mem.write_u32(dst + 20, 0x0000_0388);
                // Translation table at +64 (0x0409, 0x04B0)
                cpu.mem.write_u16(dst + 64, 0x0409);
                cpu.mem.write_u16(dst + 66, 0x04B0);
                // FileVersion string at +80
                write_guest_cstr(cpu, dst + 80, 32, "4.09.00.0904");
            }
            ret_stdcall(cpu, 4, 1);
        }
        ("VERSION.dll", "VerQueryValueA") => {
            let p_block = arg(cpu, 0);
            let sub_p = arg(cpu, 1);
            let lplp_buf = arg(cpu, 2);
            let pu_len = arg(cpu, 3);
            let sub = read_guest_cstr(cpu, sub_p);
            let (out_ptr, out_len) = if sub == "\\" {
                (p_block, 52u32)
            } else if sub.contains("Translation") {
                (p_block.wrapping_add(64), 4u32)
            } else {
                (p_block.wrapping_add(80), 13u32)
            };
            if lplp_buf != 0 {
                cpu.mem.write_u32(lplp_buf, out_ptr);
            }
            if pu_len != 0 {
                cpu.mem.write_u32(pu_len, out_len);
            }
            ret_stdcall(cpu, 4, 1);
        }
        ("WINMM.dll", "joyGetPosEx") => ret_stdcall(cpu, 2, 165), // JOYERR_UNPLUGGED

        // ==================== binkw32.dll & mss32.dll ====================
        ("binkw32.dll", _) => bink::dispatch(cpu, shims, name),

        ("mss32.dll", _) => miles::dispatch(cpu, shims, name),

        // ==================== MSVCP71.dll (std::string thiscall in ECX) ====================
        ("MSVCP71.dll", "??0?$basic_string@DU?$char_traits@D@std@@V?$allocator@D@2@@std@@QAE@XZ") => {
            let this = cpu.ecx;
            for off in (0..28u32).step_by(4) {
                cpu.mem.write_u32(this + off, 0);
            }
            cpu.mem.write_u32(this + 24, 15); // _Myres = 15 (SSO)
            ret_cdecl(cpu, this);
        }
        ("MSVCP71.dll", "??0?$basic_string@DU?$char_traits@D@std@@V?$allocator@D@2@@std@@QAE@PBD@Z") => {
            let source = arg(cpu, 0);
            let bytes = read_guest_bytes(cpu, source);
            construct_string(cpu, &bytes);
        }
        ("MSVCP71.dll", "??0?$basic_string@DU?$char_traits@D@std@@V?$allocator@D@2@@std@@QAE@ABV01@@Z") => {
            let other = arg(cpu, 0);
            let (len, capacity) = (cpu.mem.read_u32(other + 20), cpu.mem.read_u32(other + 24));
            let at = if capacity < 16 { other + 4 } else { cpu.mem.read_u32(other + 4) };
            // Strings may hold NULs, so copy by length.
            let bytes: Vec<u8> = (0..len.min(1 << 20)).map(|i| cpu.mem.read_u8(at + i)).collect();
            construct_string(cpu, &bytes);
        }
        ("MSVCP71.dll", "??1?$basic_string@DU?$char_traits@D@std@@V?$allocator@D@2@@std@@QAE@XZ") => {
            let this = cpu.ecx;
            let res = cpu.mem.read_u32(this + 24);
            if res >= 16 {
                let p = cpu.mem.read_u32(this + 4);
                cpu.mem.free(p);
            }
            cpu.mem.write_u32(this + 20, 0);
            cpu.mem.write_u32(this + 24, 15);
            ret_cdecl(cpu, 0);
        }
        ("MSVCP71.dll", "?_Nomemory@std@@YAXXZ") => {
            cpu.halted = true;
            ret_cdecl(cpu, 0);
        }

        // ==================== MSVCR71.dll ====================
        ("MSVCR71.dll", "_controlfp") | ("MSVCR71.dll", "_control87") => {
            ret_cdecl(cpu, 0x0008_001F);
        }
        ("MSVCR71.dll", "__set_app_type") | ("MSVCR71.dll", "__setusermatherr") => ret_cdecl(cpu, 0),
        ("MSVCR71.dll", "__p__fmode") => {
            let p = shims.fmode_ptr;
            ret_cdecl(cpu, p);
        }
        ("MSVCR71.dll", "__p__commode") => {
            let p = shims.commode_ptr;
            ret_cdecl(cpu, p);
        }
        ("MSVCR71.dll", "__p___argv") => {
            let p = shims.argv_ptr;
            ret_cdecl(cpu, p);
        }
        ("MSVCR71.dll", "__getmainargs") => {
            let argc_out = arg(cpu, 0);
            let argv_out = arg(cpu, 1);
            let env_out = arg(cpu, 2);
            if argc_out != 0 {
                cpu.mem.write_u32(argc_out, 1);
            }
            if argv_out != 0 {
                cpu.mem.write_u32(argv_out, shims.argv_ptr);
            }
            if env_out != 0 {
                cpu.mem.write_u32(env_out, shims.env_a_ptr);
            }
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_initterm") => {
            let saved = (cpu.esp, cpu.ebx, cpu.ebp, cpu.esi, cpu.edi);
            let start = arg(cpu, 0);
            let end = arg(cpu, 1);
            let mut cur = start;
            let mut ran = 0u32;
            while cur < end && ran < 2048 && !cpu.halted {
                let fn_ptr = cpu.mem.read_u32(cur);
                if fn_ptr != 0 {
                    let tmp = std::mem::replace(shims, ShimState::new());
                    cpu.host_state = Some(Box::new(tmp));
                    cpu.push32(0xDEAD_1717);
                    cpu.dispatch_call(fn_ptr);
                    // _initterm invokes void(void) initializers. Restore its
                    // host-to-guest callback frame before invoking the next.
                    (cpu.esp, cpu.ebx, cpu.ebp, cpu.esi, cpu.edi) = saved;
                    if let Some(back) = cpu.host_state.take().and_then(|b| b.downcast::<ShimState>().ok()) {
                        *shims = *back;
                    }
                    ran += 1;
                }
                cur = cur.wrapping_add(4);
            }
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_onexit") | ("MSVCR71.dll", "__dllonexit") => {
            let f = arg(cpu, 0);
            ret_cdecl(cpu, f);
        }
        ("MSVCR71.dll", "malloc") | ("MSVCR71.dll", "??2@YAPAXI@Z") | ("MSVCR71.dll", "_callnewh") => {
            let sz = arg(cpu, 0);
            let p = cpu.mem.alloc(sz);
            ret_cdecl(cpu, p);
        }
        ("MSVCR71.dll", "calloc") => {
            let n = arg(cpu, 0);
            let sz = arg(cpu, 1);
            let p = cpu.mem.alloc_zeroed(n.saturating_mul(sz));
            ret_cdecl(cpu, p);
        }
        ("MSVCR71.dll", "realloc") => {
            let ptr = arg(cpu, 0);
            let sz = arg(cpu, 1);
            let p = cpu.mem.realloc(ptr, sz);
            ret_cdecl(cpu, p);
        }
        ("MSVCR71.dll", "free") | ("MSVCR71.dll", "??3@YAXPAX@Z") | ("MSVCR71.dll", "??_V@YAXPAX@Z") => {
            let ptr = arg(cpu, 0);
            cpu.mem.free(ptr);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_msize") => {
            let ptr = arg(cpu, 0);
            let sz = cpu.mem.alloc_sizes.get(&ptr).copied().unwrap_or(0);
            ret_cdecl(cpu, sz);
        }
        ("MSVCR71.dll", "strlen") => {
            let s = arg(cpu, 0);
            let mut n = 0u32;
            while s != 0 && cpu.mem.read_u8(s.wrapping_add(n)) != 0 && n < 65536 {
                n += 1;
            }
            ret_cdecl(cpu, n);
        }
        ("MSVCR71.dll", "wcslen") => {
            let s = arg(cpu, 0);
            let mut n = 0u32;
            while s != 0 && cpu.mem.read_u16(s.wrapping_add(n * 2)) != 0 && n < 65536 {
                n += 1;
            }
            ret_cdecl(cpu, n);
        }
        ("MSVCR71.dll", "strcpy") => {
            let dst = arg(cpu, 0);
            let src = arg(cpu, 1);
            let mut i = 0u32;
            loop {
                let b = cpu.mem.read_u8(src.wrapping_add(i));
                cpu.mem.write_u8(dst.wrapping_add(i), b);
                if b == 0 || i > 65536 {
                    break;
                }
                i += 1;
            }
            ret_cdecl(cpu, dst);
        }
        ("MSVCR71.dll", "strncpy") => {
            let dst = arg(cpu, 0);
            let src = arg(cpu, 1);
            let count = arg(cpu, 2);
            let mut ended = false;
            for i in 0..count {
                let b = if ended {
                    0
                } else {
                    let v = cpu.mem.read_u8(src.wrapping_add(i));
                    if v == 0 {
                        ended = true;
                    }
                    v
                };
                cpu.mem.write_u8(dst.wrapping_add(i), b);
            }
            ret_cdecl(cpu, dst);
        }
        ("MSVCR71.dll", "strncat") => {
            let dst = arg(cpu, 0);
            let src = arg(cpu, 1);
            let count = arg(cpu, 2);
            let mut d_end = 0u32;
            while cpu.mem.read_u8(dst.wrapping_add(d_end)) != 0 && d_end < 65536 {
                d_end += 1;
            }
            let mut i = 0u32;
            while i < count {
                let b = cpu.mem.read_u8(src.wrapping_add(i));
                if b == 0 {
                    break;
                }
                cpu.mem.write_u8(dst.wrapping_add(d_end + i), b);
                i += 1;
            }
            cpu.mem.write_u8(dst.wrapping_add(d_end + i), 0);
            ret_cdecl(cpu, dst);
        }
        ("MSVCR71.dll", "strncmp") => {
            let a = arg(cpu, 0);
            let b = arg(cpu, 1);
            let n = arg(cpu, 2);
            let mut res = 0u32;
            for i in 0..n {
                let ca = cpu.mem.read_u8(a.wrapping_add(i));
                let cb = cpu.mem.read_u8(b.wrapping_add(i));
                if ca != cb || ca == 0 {
                    res = (ca as i32 - cb as i32) as u32;
                    break;
                }
            }
            ret_cdecl(cpu, res);
        }
        ("MSVCR71.dll", "_stricmp") | ("MSVCR71.dll", "_strcmpi") => {
            let (a, b) = (arg(cpu, 0), arg(cpu, 1));
            let r = compare_nocase(cpu, a, b, u32::MAX);
            ret_cdecl(cpu, r);
        }
        ("MSVCR71.dll", "_strnicmp") => {
            let (a, b, n) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2));
            let r = compare_nocase(cpu, a, b, n);
            ret_cdecl(cpu, r);
        }
        ("MSVCR71.dll", "_strupr") => {
            let p = arg(cpu, 0);
            let s = read_guest_cstr(cpu, p).to_ascii_uppercase();
            write_guest_cstr(cpu, p, s.len() + 1, &s);
            ret_cdecl(cpu, p);
        }
        ("MSVCR71.dll", "_strlwr") => {
            let p = arg(cpu, 0);
            let s = read_guest_cstr(cpu, p).to_ascii_lowercase();
            write_guest_cstr(cpu, p, s.len() + 1, &s);
            ret_cdecl(cpu, p);
        }
        ("MSVCR71.dll", "strchr") => {
            let s = arg(cpu, 0);
            let c = arg(cpu, 1) as u8;
            let mut i = 0u32;
            let mut found = 0u32;
            while s != 0 && i < 65536 {
                let b = cpu.mem.read_u8(s.wrapping_add(i));
                if b == c {
                    found = s.wrapping_add(i);
                    break;
                }
                if b == 0 {
                    break;
                }
                i += 1;
            }
            ret_cdecl(cpu, found);
        }
        ("MSVCR71.dll", "strrchr") => {
            let s = arg(cpu, 0);
            let c = arg(cpu, 1) as u8;
            let mut i = 0u32;
            let mut found = 0u32;
            while s != 0 && i < 65536 {
                let b = cpu.mem.read_u8(s.wrapping_add(i));
                if b == c {
                    found = s.wrapping_add(i);
                }
                if b == 0 {
                    break;
                }
                i += 1;
            }
            ret_cdecl(cpu, found);
        }
        ("MSVCR71.dll", "toupper") => {
            let c = (arg(cpu, 0) & 0xFF) as u8;
            ret_cdecl(cpu, c.to_ascii_uppercase() as u32);
        }
        ("MSVCR71.dll", "tolower") => {
            let c = (arg(cpu, 0) & 0xFF) as u8;
            ret_cdecl(cpu, c.to_ascii_lowercase() as u32);
        }
        ("MSVCR71.dll", "isalpha") => {
            let c = (arg(cpu, 0) & 0xFF) as u8;
            ret_cdecl(cpu, c.is_ascii_alphabetic() as u32);
        }
        ("MSVCR71.dll", "isdigit") => {
            let c = (arg(cpu, 0) & 0xFF) as u8;
            ret_cdecl(cpu, c.is_ascii_digit() as u32);
        }
        ("MSVCR71.dll", "isalnum") => {
            let c = (arg(cpu, 0) & 0xFF) as u8;
            ret_cdecl(cpu, c.is_ascii_alphanumeric() as u32);
        }
        ("MSVCR71.dll", "isspace") => {
            let c = (arg(cpu, 0) & 0xFF) as u8;
            ret_cdecl(cpu, c.is_ascii_whitespace() as u32);
        }
        ("MSVCR71.dll", "isxdigit") => {
            let c = (arg(cpu, 0) & 0xFF) as u8;
            ret_cdecl(cpu, c.is_ascii_hexdigit() as u32);
        }
        ("MSVCR71.dll", "ispunct") => {
            let c = (arg(cpu, 0) & 0xFF) as u8;
            ret_cdecl(cpu, c.is_ascii_punctuation() as u32);
        }
        ("MSVCR71.dll", "isprint") => {
            let c = (arg(cpu, 0) & 0xFF) as u8;
            ret_cdecl(cpu, (c >= 0x20 && c <= 0x7E) as u32);
        }
        ("MSVCR71.dll", "_ftol") => {
            let v = cpu.fpu_pop() as i64;
            cpu.eax = v as u32;
            cpu.edx = ((v as u64) >> 32) as u32;
            ret_cdecl(cpu, cpu.eax);
        }
        ("MSVCR71.dll", "_CIacos") => {
            let v = cpu.fpu_pop().acos();
            cpu.fpu_push(v);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_CIasin") => {
            let v = cpu.fpu_pop().asin();
            cpu.fpu_push(v);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_CIexp") => {
            let v = cpu.fpu_pop().exp();
            cpu.fpu_push(v);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_CIcosh") => {
            let v = cpu.fpu_pop().cosh();
            cpu.fpu_push(v);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_CIsinh") => {
            let v = cpu.fpu_pop().sinh();
            cpu.fpu_push(v);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_CItanh") => {
            let v = cpu.fpu_pop().tanh();
            cpu.fpu_push(v);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_CIpow") => {
            let exp = cpu.fpu_pop();
            let base = cpu.fpu_pop();
            cpu.fpu_push(base.powf(exp));
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_CIfmod") => {
            let y = cpu.fpu_pop();
            let x = cpu.fpu_pop();
            cpu.fpu_push(x % y);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "floor") => {
            let bits = (arg(cpu, 0) as u64) | ((arg(cpu, 1) as u64) << 32);
            cpu.fpu_push(f64::from_bits(bits).floor());
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "ceil") => {
            let bits = (arg(cpu, 0) as u64) | ((arg(cpu, 1) as u64) << 32);
            cpu.fpu_push(f64::from_bits(bits).ceil());
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_isnan") => {
            let bits = (arg(cpu, 0) as u64) | ((arg(cpu, 1) as u64) << 32);
            ret_cdecl(cpu, f64::from_bits(bits).is_nan() as u32);
        }
        ("MSVCR71.dll", "_finite") => {
            let bits = (arg(cpu, 0) as u64) | ((arg(cpu, 1) as u64) << 32);
            ret_cdecl(cpu, f64::from_bits(bits).is_finite() as u32);
        }
        ("MSVCR71.dll", "fseek") => {
            let h = arg(cpu, 0);
            let off = arg(cpu, 1) as i32;
            let whence = arg(cpu, 2);
            if let Some(f) = shims.open_files.get_mut(&h) {
                let base = match whence {
                    0 => 0i64,
                    1 => f.pos as i64,
                    2 => f.data.len() as i64,
                    _ => 0,
                };
                f.pos = (base + off as i64).max(0) as usize;
                ret_cdecl(cpu, 0);
            } else {
                ret_cdecl(cpu, (-1i32) as u32);
            }
        }
        ("MSVCR71.dll", "fclose") => {
            let h = arg(cpu, 0);
            let ok=shims.open_files.remove(&h).is_some_and(|f|persist(shims,f));
            ret_cdecl(cpu,if ok{0}else{u32::MAX});
        }
        ("MSVCR71.dll", "_splitpath") => {
            let [path,drv,dir,file,ext]=std::array::from_fn(|i|arg(cpu,i as u32));
            let path=read_guest_cstr(cpu,path).replace('/',"\\");
            let drive_end=if path.as_bytes().get(1)==Some(&b':'){2}else{0};
            let (drive,rest)=path.split_at(drive_end);
            let (d,name)=rest.split_at(rest.rfind('\\').map_or(0,|i|i+1));
            let (f,e)=name.split_at(name.rfind('.').unwrap_or(name.len()));
            for (out,size,s) in [(drv,3,drive),(dir,256,d),(file,256,f),(ext,256,e)] {
                if out!=0{write_guest_cstr(cpu,out,size,s);}
            }
            ret_cdecl(cpu,0);
        }
        ("MSVCR71.dll", "_makepath") => {
            let [dst,drv,dir,file,ext]=std::array::from_fn(|i|arg(cpu,i as u32));
            let mut p=read_guest_cstr(cpu,drv);
            if !p.is_empty()&&!p.ends_with(':'){p.push(':');}
            let dir=read_guest_cstr(cpu,dir);
            p.push_str(&dir);if !dir.is_empty()&&!p.ends_with(['\\','/']){p.push('\\');}
            p.push_str(&read_guest_cstr(cpu,file));let e=read_guest_cstr(cpu,ext);
            if !e.is_empty()&&!e.starts_with('.'){p.push('.');}
            p.push_str(&e);write_guest_cstr(cpu,dst,260,&p);ret_cdecl(cpu,0);
        }
        ("MSVCR71.dll", "sscanf") => {
            let buf = arg(cpu, 0);
            let fmt = arg(cpu, 1);
            let res = guest_sscanf(cpu, buf, fmt, cpu.esp.wrapping_add(12));
            ret_cdecl(cpu, res);
        }
        ("MSVCR71.dll", "_beginthreadex") => {
            let (start, param, flags, id_out) = (arg(cpu, 2), arg(cpu, 3), arg(cpu, 4), arg(cpu, 5));
            let (handle, id) = shims.threads.spawn(start, param, flags & 4 != 0);
            if id_out != 0 {
                cpu.mem.write_u32(id_out, id);
            }
            ret_cdecl(cpu, handle);
        }
        ("MSVCR71.dll", "_beginthread") => {
            let (start, param) = (arg(cpu, 0), arg(cpu, 2));
            let (handle, _) = shims.threads.spawn(start, param, false);
            ret_cdecl(cpu, handle);
        }
        ("MSVCR71.dll", "_endthreadex") | ("MSVCR71.dll", "_endthread") => {
            let code = if name == "_endthreadex" { arg(cpu, 0) } else { 0 };
            shims.threads.exit_current(code);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "modf") => {
            let bits = (arg(cpu, 0) as u64) | ((arg(cpu, 1) as u64) << 32);
            let iptr = arg(cpu, 2);
            let x = f64::from_bits(bits);
            let int_part = x.trunc();
            let frac_part = x - int_part;
            if iptr != 0 {
                cpu.mem.write_u64(iptr, int_part.to_bits());
            }
            cpu.fpu_push(frac_part);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "ldexp") => {
            let bits = (arg(cpu, 0) as u64) | ((arg(cpu, 1) as u64) << 32);
            let exp = arg(cpu, 2) as i32;
            let res = f64::from_bits(bits) * (2.0f64).powi(exp);
            cpu.fpu_push(res);
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "_fpclass") => {
            let bits = (arg(cpu, 0) as u64) | ((arg(cpu, 1) as u64) << 32);
            let x = f64::from_bits(bits);
            let cls = if x.is_nan() {
                0x0002
            } else if x.is_infinite() {
                if x.is_sign_negative() { 0x0004 } else { 0x0200 }
            } else if x == 0.0 {
                if x.is_sign_negative() { 0x0020 } else { 0x0040 }
            } else if x.is_sign_negative() {
                0x0008
            } else {
                0x0100
            };
            ret_cdecl(cpu, cls);
        }
        ("MSVCR71.dll", "setlocale") => {
            let p = shims.locale_c_ptr;
            ret_cdecl(cpu, p);
        }
        ("MSVCR71.dll", "_ismbblead") => ret_cdecl(cpu, 0),
        ("MSVCR71.dll", "fflush") => ret_cdecl(cpu, 0),
        ("MSVCR71.dll", "strpbrk") => {
            let s_ptr = arg(cpu, 0);
            let accept = { let a = arg(cpu, 1); read_guest_cstr(cpu, a) };
            let mut found = 0u32;
            if s_ptr != 0 {
                let mut i = 0u32;
                while i < 65536 {
                    let b = cpu.mem.read_u8(s_ptr.wrapping_add(i));
                    if b == 0 { break; }
                    if accept.as_bytes().contains(&b) {
                        found = s_ptr.wrapping_add(i);
                        break;
                    }
                    i += 1;
                }
            }
            ret_cdecl(cpu, found);
        }
        ("MSVCR71.dll", "strtok") => {
            let s_arg = arg(cpu, 0);
            let delim = { let a = arg(cpu, 1); read_guest_cstr(cpu, a) };
            let mut cur = if s_arg != 0 { s_arg } else { shims.strtok_ptr };
            let mut tok = 0u32;
            if cur != 0 {
                while cpu.mem.read_u8(cur) != 0 && delim.as_bytes().contains(&cpu.mem.read_u8(cur)) {
                    cur = cur.wrapping_add(1);
                }
                if cpu.mem.read_u8(cur) != 0 {
                    tok = cur;
                    while cpu.mem.read_u8(cur) != 0 && !delim.as_bytes().contains(&cpu.mem.read_u8(cur)) {
                        cur = cur.wrapping_add(1);
                    }
                    if cpu.mem.read_u8(cur) != 0 {
                        cpu.mem.write_u8(cur, 0);
                        shims.strtok_ptr = cur.wrapping_add(1);
                    } else {
                        shims.strtok_ptr = 0;
                    }
                } else {
                    shims.strtok_ptr = 0;
                }
            }
            ret_cdecl(cpu, tok);
        }
        ("MSVCR71.dll", "_strnset") => {
            let s_ptr = arg(cpu, 0);
            let ch = (arg(cpu, 1) & 0xFF) as u8;
            let count = arg(cpu, 2);
            if s_ptr != 0 {
                for i in 0..count {
                    let a = s_ptr.wrapping_add(i);
                    if cpu.mem.read_u8(a) == 0 { break; }
                    cpu.mem.write_u8(a, ch);
                }
            }
            ret_cdecl(cpu, s_ptr);
        }
        ("MSVCR71.dll", "wcschr") => {
            let s_ptr = arg(cpu, 0);
            let ch = (arg(cpu, 1) & 0xFFFF) as u16;
            let mut found = 0u32;
            if s_ptr != 0 {
                let mut i = 0u32;
                while i < 65536 {
                    let a = s_ptr.wrapping_add(i * 2);
                    let w = cpu.mem.read_u16(a);
                    if w == ch { found = a; break; }
                    if w == 0 { break; }
                    i += 1;
                }
            }
            ret_cdecl(cpu, found);
        }
        ("MSVCR71.dll", "wcsncmp") => {
            let a_ptr = arg(cpu, 0);
            let b_ptr = arg(cpu, 1);
            let n = arg(cpu, 2);
            let mut res = 0i32;
            for i in 0..n {
                let wa = cpu.mem.read_u16(a_ptr.wrapping_add(i * 2));
                let wb = cpu.mem.read_u16(b_ptr.wrapping_add(i * 2));
                if wa != wb {
                    res = if wa < wb { -1 } else { 1 };
                    break;
                }
                if wa == 0 { break; }
            }
            ret_cdecl(cpu, res as u32);
        }
        ("MSVCR71.dll", "iswdigit") => {
            let w = arg(cpu, 0) & 0xFFFF;
            ret_cdecl(cpu, (w >= b'0' as u32 && w <= b'9' as u32) as u32);
        }
        ("MSVCR71.dll", "qsort") => {
            let base = arg(cpu, 0);
            let num = arg(cpu, 1) as usize;
            let size = arg(cpu, 2) as usize;
            let cmp = arg(cpu, 3);
            if base != 0 && cmp != 0 && num > 1 && size > 0 && size <= 4096 {
                let call_cmp = |cpu: &mut GuestCpu, shims: &mut ShimState, a: u32, b: u32| -> i32 {
                    let saved = (cpu.esp, cpu.ebx, cpu.ebp, cpu.esi, cpu.edi);
                    let tmp = std::mem::replace(shims, ShimState::new());
                    cpu.host_state = Some(Box::new(tmp));
                    cpu.push32(b);
                    cpu.push32(a);
                    cpu.push32(0xDEAD_3030);
                    cpu.dispatch_call(cmp);
                    if let Some(back) = cpu.host_state.take().and_then(|b| b.downcast::<ShimState>().ok()) {
                        *shims = *back;
                    }
                    let r = cpu.eax as i32;
                    (cpu.esp, cpu.ebx, cpu.ebp, cpu.esi, cpu.edi) = saved;
                    r
                };
                let swap_elem = |cpu: &mut GuestCpu, i: usize, j: usize| {
                    if i == j { return; }
                    let ai = base.wrapping_add((i * size) as u32);
                    let aj = base.wrapping_add((j * size) as u32);
                    for k in 0..size as u32 {
                        let bi = cpu.mem.read_u8(ai.wrapping_add(k));
                        let bj = cpu.mem.read_u8(aj.wrapping_add(k));
                        cpu.mem.write_u8(ai.wrapping_add(k), bj);
                        cpu.mem.write_u8(aj.wrapping_add(k), bi);
                    }
                };
                // In-place heapsort
                let sift_down = |cpu: &mut GuestCpu, shims: &mut ShimState, mut root: usize, end: usize| {
                    while root * 2 + 1 < end {
                        let child = root * 2 + 1;
                        let mut swap_idx = root;
                        let a_swap = base.wrapping_add((swap_idx * size) as u32);
                        let a_child = base.wrapping_add((child * size) as u32);
                        if call_cmp(cpu, shims, a_swap, a_child) < 0 {
                            swap_idx = child;
                        }
                        if child + 1 < end {
                            let a_swap2 = base.wrapping_add((swap_idx * size) as u32);
                            let a_right = base.wrapping_add(((child + 1) * size) as u32);
                            if call_cmp(cpu, shims, a_swap2, a_right) < 0 {
                                swap_idx = child + 1;
                            }
                        }
                        if swap_idx == root { break; }
                        swap_elem(cpu, root, swap_idx);
                        root = swap_idx;
                    }
                };
                for start in (0..num / 2).rev() {
                    sift_down(cpu, shims, start, num);
                }
                for end in (1..num).rev() {
                    swap_elem(cpu, 0, end);
                    sift_down(cpu, shims, 0, end);
                }
            }
            ret_cdecl(cpu, 0);
        }
        ("MSVCR71.dll", "bsearch") => {
            let key = arg(cpu, 0);
            let base = arg(cpu, 1);
            let num = arg(cpu, 2) as usize;
            let size = arg(cpu, 3) as usize;
            let cmp = arg(cpu, 4);
            let mut found = 0u32;
            if base != 0 && cmp != 0 && num > 0 && size > 0 {
                let mut lo = 0usize;
                let mut hi = num;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let elem = base.wrapping_add((mid * size) as u32);
                    let saved = (cpu.esp, cpu.ebx, cpu.ebp, cpu.esi, cpu.edi);
                    let tmp = std::mem::replace(shims, ShimState::new());
                    cpu.host_state = Some(Box::new(tmp));
                    cpu.push32(elem);
                    cpu.push32(key);
                    cpu.push32(0xDEAD_3031);
                    cpu.dispatch_call(cmp);
                    if let Some(back) = cpu.host_state.take().and_then(|b| b.downcast::<ShimState>().ok()) {
                        *shims = *back;
                    }
                    let r = cpu.eax as i32;
                    (cpu.esp, cpu.ebx, cpu.ebp, cpu.esi, cpu.edi) = saved;
                    if r == 0 {
                        found = elem;
                        break;
                    } else if r < 0 {
                        hi = mid;
                    } else {
                        lo = mid + 1;
                    }
                }
            }
            ret_cdecl(cpu, found);
        }
        ("MSVCR71.dll", "exit") | ("MSVCR71.dll", "_exit") | ("MSVCR71.dll", "_amsg_exit") => {
            cpu.exit_code = arg(cpu, 0) as i32;
            cpu.halted = true;
            ret_cdecl(cpu, 0);
        }

        // ==================== Default fallback ====================
        _ => {
            if shims.reported_gaps.insert(thunk_va) {
                crate::log_line(&format!("unimplemented import {dll}!{name}"));
            }
            ret_cdecl(cpu, 0);
        }
    }
}

/// Every 5 s: frame rate and the share of time spent rasterizing.
/// Say once which untranslated instructions or functions the game really runs.
fn report_translation_gaps(cpu: &mut GuestCpu, s: &mut ShimState) {
    if let Some((va, mnemonic)) = cpu.last_unsupported.take() {
        if s.reported_gaps.insert(va) {
            crate::log_line(&format!("skipped instruction {mnemonic} at {va:#010x}"));
        }
    }
    while s.reported_targets < cpu.unimpl_targets.len() {
        let va = cpu.unimpl_targets[s.reported_targets];
        s.reported_targets += 1;
        if s.reported_gaps.insert(va) {
            crate::log_line(&format!("call to untranslated code at {va:#010x}"));
        }
    }
}

fn report_performance(s: &mut ShimState) {
    let (mark, frames) = *s.perf_mark.get_or_insert((Instant::now(), s.frame_count));
    let secs = mark.elapsed().as_secs_f32();
    if secs < 5.0 {
        return;
    }
    let n = (s.frame_count - frames).max(1) as f32;
    let (draws, triangles) = s.draw_counts();
    crate::log_line(&format!(
        "perf: {:.1} fps, frame {:.1} ms, draw {:.1} ms, {:.0} draws, {:.0} triangles, audio plays {}",
        n / secs,
        secs * 1000.0 / n,
        s.perf_draw.as_secs_f32() * 1000.0 / n,
        (draws - s.perf_counts.0) as f32 / n,
        (triangles - s.perf_counts.1) as f32 / n,
        crate::audio::global_audio().lock().map(|m| m.play_events).unwrap_or(0),
    ));
    s.perf_draw = Default::default();
    s.perf_counts = (draws, triangles);
    s.perf_mark = Some((Instant::now(), s.frame_count));
}

fn dispatch_dynamic_symbol(cpu: &mut GuestCpu, shims: &mut ShimState, sym: &str) {
    if draw::dispatch(cpu, shims, sym) { return; }
    if sym.ends_with("!WTSRegisterSessionNotification") {
        ret_stdcall(cpu, 2, 1);
        return;
    }
    if sym.ends_with("!Direct3DCreate9") {
        let obj = alloc_com_object(cpu, shims, "IDirect3D9", 18);
        shims.d3d9_obj = obj;
        ret_stdcall(cpu, 1, obj);
        return;
    }
    if sym.starts_with("COM::IDirect3D9::slot_") {
        let slot: usize = sym.rsplit('_').next().and_then(|s| s.parse().ok()).unwrap_or(0);
        match slot {
            0 => {
                // QueryInterface(this, riid, ppv)
                let ppv = arg(cpu, 2);
                let this = arg(cpu, 0);
                if ppv != 0 {
                    cpu.mem.write_u32(ppv, this);
                }
                ret_stdcall(cpu, 3, 0);
            }
            1 => ret_stdcall(cpu, 1, 1), // AddRef
            2 => ret_stdcall(cpu, 1, 0), // Release
            4 => ret_stdcall(cpu, 1, 1), // GetAdapterCount -> 1
            5 => {
                // GetAdapterIdentifier(this, adapter, flags, pIdentifier)
                let p_id = arg(cpu, 3);
                if p_id != 0 {
                    write_guest_cstr(cpu, p_id, 512, "adreno_gles3.dll");
                    write_guest_cstr(cpu, p_id + 512, 512, "Adreno GLES3 Recomp Bridge");
                    cpu.mem.write_u32(p_id + 1072, 0x10DE); // VendorId
                    cpu.mem.write_u32(p_id + 1076, 0x0330); // DeviceId
                }
                ret_stdcall(cpu, 4, 0);
            }
            6 => ret_stdcall(cpu, 3, MODES.len() as u32), // GetAdapterModeCount(this, adapter, format)
            7 => {
                // EnumAdapterModes(this, adapter, format, mode, pMode)
                let mode = MODES.get(arg(cpu, 3) as usize);
                let p_mode = arg(cpu, 4);
                if let (Some(&(w, h)), true) = (mode, p_mode != 0) {
                    cpu.mem.write_u32(p_mode, w);
                    cpu.mem.write_u32(p_mode + 4, h);
                    cpu.mem.write_u32(p_mode + 8, 60);
                    cpu.mem.write_u32(p_mode + 12, 22); // D3DFMT_X8R8G8B8
                }
                ret_stdcall(cpu, 5, if mode.is_some() { 0 } else { 0x8876_086c });
            }
            8 => {
                // GetAdapterDisplayMode(this, adapter, pMode)
                let p_mode = arg(cpu, 2);
                if p_mode != 0 {
                    cpu.mem.write_u32(p_mode, 800);
                    cpu.mem.write_u32(p_mode + 4, 600);
                    cpu.mem.write_u32(p_mode + 8, 60);
                    cpu.mem.write_u32(p_mode + 12, 22); // D3DFMT_X8R8G8B8
                }
                ret_stdcall(cpu, 3, 0);
            }
            3 | 15 => ret_stdcall(cpu, 2, 0), // RegisterSoftwareDevice, GetAdapterMonitor
            9 | 12 => ret_stdcall(cpu, 6, 0),
            10 | 11 => ret_stdcall(cpu, 7, 0),
            13 => ret_stdcall(cpu, 5, 0),
            14 => {
                // GetDeviceCaps(this, adapter, type, pCaps)
                let p_caps = arg(cpu, 3);
                let (device_type, adapter) = (arg(cpu, 2), arg(cpu, 1));
                write_device_caps(cpu, p_caps, device_type, adapter);
                ret_stdcall(cpu, 4, 0);
            }
            16 => {
                // CreateDevice(this, adapter, type, hwnd, flags, pp, ppDev)
                let pp_dev = arg(cpu, 6);
                let dev = alloc_com_object(cpu, shims, "IDirect3DDevice9", 120);
                shims.d3d9_dev = dev;
                if pp_dev != 0 {
                    cpu.mem.write_u32(pp_dev, dev);
                }
                ret_stdcall(cpu, 7, 0);
            }
            _ => ret_stdcall(cpu, 1, 0),
        }
        return;
    }
    if sym.starts_with("COM::IDirect3DDevice9::slot_") {
        let slot: usize = sym.rsplit('_').next().and_then(|s| s.parse().ok()).unwrap_or(0);
        match slot {
            0 => {
                let this = arg(cpu, 0);
                let ppv = arg(cpu, 2);
                if ppv != 0 { cpu.mem.write_u32(ppv, this); }
                ret_stdcall(cpu, 3, 0);
            }
            1 => ret_stdcall(cpu, 1, 1),
            2 => ret_stdcall(cpu, 1, 0),
            3 => ret_stdcall(cpu, 1, 0), // TestCooperativeLevel
            4 => ret_stdcall(cpu, 1, 256 * 1024 * 1024), // GetAvailableTextureMem
            5 => ret_stdcall(cpu, 1, 0),
            6 => {
                let pp = arg(cpu, 1);
                if pp != 0 { cpu.mem.write_u32(pp, shims.d3d9_obj); }
                ret_stdcall(cpu, 2, 0);
            }
            7 => {
                let p_caps = arg(cpu, 1);
                write_device_caps(cpu, p_caps, 1, 0);
                ret_stdcall(cpu, 2, 0);
            }
            8 => {
                let p_mode = arg(cpu, 2);
                if p_mode != 0 {
                    cpu.mem.write_u32(p_mode, shims.width);
                    cpu.mem.write_u32(p_mode + 4, shims.height);
                    cpu.mem.write_u32(p_mode + 8, 60);
                    cpu.mem.write_u32(p_mode + 12, 22);
                }
                ret_stdcall(cpu, 3, 0);
            }
            16 => ret_stdcall(cpu, 2, 0), // Reset
            17 => {
                // Present(this, src, dst, hwnd, dirty)
                shims.frame_count += 1;
                PRESENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                report_performance(shims);
                crate::scene::load(&shims.vfs);
                crate::scene::end_frame();
                shims.threads.yield_now();
                let scene_now = if shims.active_scene > 0
                    && shims.frame_count.saturating_sub(shims.last_scene_frame) <= 3
                {
                    shims.active_scene
                } else {
                    0
                };
                #[cfg(target_os = "android")]
                {
                    let _ = scene_now;
                    crate::gpu::present();
                }
                #[cfg(not(target_os = "android"))]
                if let Ok(mut fb) = global_fb().lock() {
                    fb.width = shims.width;
                    fb.height = shims.height;
                    fb.frame_seq = shims.frame_count;
                    fb.detected_scene = scene_now;
                    if fb.pixels.len() != shims.framebuffer.len() {
                        fb.pixels.resize(shims.framebuffer.len(), shims.clear_color);
                    }
                    fb.pixels.copy_from_slice(&shims.framebuffer);
                }
                ret_stdcall(cpu, 5, 0);
            }
            18 => {
                let pp = arg(cpu, 4);
                let surf = alloc_com_object(cpu, shims, "IDirect3DSurface9", 20);
                if pp != 0 { cpu.mem.write_u32(pp, surf); }
                ret_stdcall(cpu, 5, 0);
            }
            21 => ret_stdcall(cpu, 4, 0), // SetGammaRamp(this,swap,flags,ramp)
            23 => {
                let pp = arg(cpu, 7);
                let tex = alloc_com_object(cpu, shims, "IDirect3DTexture9", 24);
                for (offset, index) in [(4, 1), (8, 2), (12, 5)] {
                    let value = arg(cpu, index);
                    cpu.mem.write_u32(tex + offset, value);
                }
                if pp != 0 { cpu.mem.write_u32(pp, tex); }
                ret_stdcall(cpu, 9, 0);
            }
            26 => {
                let pp = arg(cpu, 5);
                let vb = alloc_com_object(cpu, shims, "IDirect3DVertexBuffer9", 16);
                if pp != 0 { cpu.mem.write_u32(pp, vb); }
                ret_stdcall(cpu, 7, 0);
            }
            27 => {
                let pp = arg(cpu, 5);
                let ib = alloc_com_object(cpu, shims, "IDirect3DIndexBuffer9", 16);
                if pp != 0 { cpu.mem.write_u32(pp, ib); }
                ret_stdcall(cpu, 7, 0);
            }
            29 => {
                let (w,h,fmt,out) = (arg(cpu,1), arg(cpu,2), arg(cpu,3), arg(cpu,7));
                let surf = alloc_com_object(cpu, shims, "IDirect3DSurface9", 17);
                cpu.mem.write_u32(surf + 4, w);
                cpu.mem.write_u32(surf + 8, h);
                cpu.mem.write_u32(surf + 12, fmt);
                if out != 0 { cpu.mem.write_u32(out, surf); }
                ret_stdcall(cpu, 9, 0);
            }
            37..=40 => {
                if slot == 38 || slot == 40 {
                    let pp = arg(cpu, if slot == 38 { 2 } else { 1 });
                    let surf = alloc_com_object(cpu, shims, "IDirect3DSurface9", 20);
                    cpu.mem.write_u32(surf + 4, shims.width);
                    cpu.mem.write_u32(surf + 8, shims.height);
                    cpu.mem.write_u32(surf + 12, if slot == 40 { 75 } else { 22 });
                    if pp != 0 { cpu.mem.write_u32(pp, surf); }
                }
                ret_stdcall(cpu, if slot == 37 || slot == 38 { 3 } else { 2 }, 0);
            }
            41 | 42 => ret_stdcall(cpu, 1, 0), // BeginScene / EndScene
            43 => {
                // Clear(this, count, rects, flags, color, z, stencil)
                let color = arg(cpu, 4);
                shims.clear_color = color;
                shims.framebuffer.fill(color);
                ret_stdcall(cpu, 7, 0);
            }
            44 | 45 | 46 | 47 | 48 | 49 | 50 | 51 | 57 | 58 | 65 | 67 | 69 | 87 | 89 | 92 | 94 | 100 | 104 | 107 => {
                let n = match slot {
                    47 | 48 | 49 | 50 | 89 | 92 | 104 | 107 => 2,
                    100 => 5,
                    67 | 69 | 94 => 4,
                    _ => 3,
                };
                ret_stdcall(cpu, n, 0);
            }
            _ => ret_stdcall(cpu, draw::DEVICE_ARGS.get(slot).copied().unwrap_or(1), 0x8876086c),
        }
        return;
    }
    if sym == "COM::IDirect3DTexture9::slot_18" {
        let (tex, level, out) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2));
        if out == 0 { ret_stdcall(cpu, 3, 0x8876086c); return; }
        let surf = alloc_com_object(cpu, shims, "IDirect3DSurface9", 17);
        for off in [4, 8, 12] {
            let value = cpu.mem.read_u32(tex + off);
            cpu.mem.write_u32(surf + off, if off == 12 { value } else { (value >> level.min(31)).max(1) });
        }
        cpu.mem.write_u32(out, surf);
        ret_stdcall(cpu, 3, 0);
        return;
    }
    if sym == "COM::IDirect3DSurface9::slot_13" {
        let (surf, out, rect) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2));
        let w = cpu.mem.read_u32(surf + 4);
        let h = cpu.mem.read_u32(surf + 8);
        if out == 0 || rect != 0 || !(1..=2048).contains(&w) || !(1..=2048).contains(&h) {
            ret_stdcall(cpu, 4, 0x8876086c);
        } else {
            let pitch = w * 4;
            let buf = cpu.mem.alloc_zeroed(pitch * h);
            cpu.mem.write_u32(out, pitch);
            cpu.mem.write_u32(out + 4, buf);
            ret_stdcall(cpu, 4, 0);
        }
        return;
    }
    if sym == "COM::IDirect3DSurface9::slot_12" {
        // IDirect3DSurface9::GetDesc(this, D3DSURFACE_DESC*)
        let desc = arg(cpu, 1);
        if desc != 0 {
            let surf = arg(cpu, 0);
            let (w,h,fmt) = (cpu.mem.read_u32(surf+4), cpu.mem.read_u32(surf+8), cpu.mem.read_u32(surf+12));
            for (i, v) in [fmt, 1, if fmt == 75 {2} else {1}, 0, 0, 0, w, h].iter().enumerate() {
                cpu.mem.write_u32(desc + i as u32 * 4, *v);
            }
        }
        ret_stdcall(cpu, 2, 0);
        return;
    }
    if let Some(method) = sym.strip_prefix("COM::IDirect3D") {
        // Textures, surfaces and buffers. Every method must remove exactly its
        // own arguments, whether or not it does anything.
        let slot: usize = sym.rsplit('_').next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let texture = method.starts_with("Texture9");
        let buffer = method.contains("Buffer9");
        let counts: &[u32] = if texture {
            &[3, 1, 1, 2, 5, 4, 2, 2, 1, 1, 1, 2, 1, 1, 2, 1, 1, 3, 3, 5, 2, 2]
        } else if buffer {
            &[3, 1, 1, 2, 5, 4, 2, 2, 1, 1, 1, 5, 1, 2]
        } else {
            &[3, 1, 1, 2, 5, 4, 2, 2, 1, 1, 1, 3, 2, 4, 1, 2, 2]
        };
        match slot {
            0 => {
                let (this, ppv) = (arg(cpu, 0), arg(cpu, 2));
                if ppv != 0 { cpu.mem.write_u32(ppv, this); }
                ret_stdcall(cpu, 3, 0);
            }
            1 => ret_stdcall(cpu, 1, 1),
            11 if buffer => {
                let size = arg(cpu, 2).max(4096);
                let ppb = arg(cpu, 3);
                let buf = cpu.mem.alloc_zeroed(size);
                if ppb != 0 { cpu.mem.write_u32(ppb, buf); }
                ret_stdcall(cpu, 5, 0);
            }
            19 if texture => {
                let p_lr = arg(cpu, 2);
                if p_lr != 0 {
                    let buf = cpu.mem.alloc_zeroed(256 * 256 * 4);
                    cpu.mem.write_u32(p_lr, 256 * 4);
                    cpu.mem.write_u32(p_lr + 4, buf);
                }
                ret_stdcall(cpu, 5, 0);
            }
            _ => ret_stdcall(cpu, counts.get(slot).copied().unwrap_or(1), 0),
        }
        return;
    }
    ret_cdecl(cpu, 0);
}

#[cfg(test)]
mod argument_counts {
    use super::*;

    /// Prints how many argument dwords each stand-in removes from the stack,
    /// for comparison with the real signatures (build/check_args.py).
    #[test]
    #[ignore]
    fn print() {
        let mut cpu = GuestCpu::new_stub(0);
        let mut state = Box::new(ShimState::new());
        state.save_root = std::env::temp_dir().join("pirates_argument_probe");
        state.game_root = state.save_root.clone();
        install_iat_thunks(&mut cpu, &mut state);
        let base = cpu.esp - 0x1000;
        let setup = |cpu: &mut GuestCpu| {
            cpu.esp = base;
            for i in 0..24 {
                cpu.mem.write_u32(base + i * 4, if i == 0 { 0x1234_5678 } else { 0 });
            }
            cpu.ecx = 0;
            cpu.halted = false;
        };
        let popped = |cpu: &GuestCpu| (cpu.esp as i64 - base as i64) / 4 - 1;
        for (index, &(_, dll, name)) in IAT_ENTRIES.iter().enumerate() {
            setup(&mut cpu);
            // These never return to their caller.
            if matches!(name, "ExitProcess" | "ExitThread" | "exit" | "_exit" | "_endthreadex" | "longjmp" | "_CxxThrowException") {
                continue;
            }
            eprintln!("calling {dll} {name}");
            dispatch_thunk_inner(&mut cpu, &mut state, THUNK_BASE + index as u32 * 4);
            state.threads.pending.take();
            println!("ARGS {dll} {name} {}", popped(&cpu));
        }
        for (tag, slots) in [
            ("IDirect3D9", 17),
            ("IDirect3DDevice9", 119),
            ("IDirect3DTexture9", 22),
            ("IDirect3DSurface9", 17),
            ("IDirect3DVertexBuffer9", 14),
            ("IDirect3DIndexBuffer9", 14),
        ] {
            let object = alloc_com_object(&mut cpu, &mut state, tag, slots);
            for slot in 0..slots {
                setup(&mut cpu);
                cpu.mem.write_u32(base + 4, object);
                eprintln!("calling {tag} {slot}");
                dispatch_dynamic_symbol(&mut cpu, &mut state, &format!("COM::{tag}::slot_{slot}"));
                println!("ARGS {tag} {slot} {}", popped(&cpu));
            }
        }
    }
}
