pub mod audio;
pub mod fpk;
pub mod ime;
pub mod input;
pub mod lifted_dispatch;
pub mod lifted_iat;
pub mod scene;
pub mod touch;
pub mod shims;
pub mod update;

#[cfg(target_os = "android")]
pub mod android_app;
#[cfg(target_os = "android")]
pub mod gpu;

use std::ffi::CStr;
use std::os::raw::c_char;
use std::path::Path;

use pirates_core::cpu::GuestCpu;
use pirates_core::mem::THUNK_BASE;
use shims::ShimState;

#[repr(C)]
pub struct RecompStatus {
    pub image_base: u32,
    pub entry_va: u32,
    pub discovered_functions: u32,
    pub halted: u32,
    pub steps: u64,
    pub exit_code: i32,
    pub unimplemented_hits: u64,
    pub unsupported_insns: u64,
    pub fpk_files: u32,
}

/// logcat on Android, stderr elsewhere.
pub fn log_line(msg: &str) {
    #[cfg(target_os = "android")]
    {
        #[link(name = "log")]
        extern "C" {
            fn __android_log_write(prio: i32, tag: *const c_char, text: *const c_char) -> i32;
        }
        if let Ok(text) = std::ffi::CString::new(msg) {
            unsafe { __android_log_write(4, c"PiratesRecomp".as_ptr(), text.as_ptr()) };
        }
    }
    #[cfg(not(target_os = "android"))]
    eprintln!("{msg}");
}

/// Pin the calling thread to the big-core cluster (bits 6-7) when present.
/// The guest and renderer are single-threaded hot loops; keeping them off
/// the little cores avoids migration stutter. No-op elsewhere / on failure.
#[cfg(target_os = "android")]
pub fn pin_big_cores() {
    unsafe {
        extern "C" {
            fn sched_setaffinity(pid: i32, size: usize, mask: *const u8) -> i32;
        }
        // cpu_set_t is 128 bytes; set bits 6 and 7.
        let mut mask = [0u8; 128];
        mask[0] = 0b1100_0000;
        let _ = sched_setaffinity(0, mask.len(), mask.as_ptr());
    }
}

/// `lookup_guest_fn` behind a table indexed by address, filled on first use:
/// the game makes millions of calls a second.
#[inline]
fn guest_fn(va: u32) -> Option<lifted_dispatch::GuestFn> {
    use std::sync::atomic::{AtomicPtr, Ordering};
    const SPAN: usize = 0x40_0000;
    static TABLE: [AtomicPtr<()>; SPAN] = [const { AtomicPtr::new(std::ptr::null_mut()) }; SPAN];
    let Some(slot) = TABLE.get(va.wrapping_sub(0x40_0000) as usize) else {
        return lifted_dispatch::lookup_guest_fn(va);
    };
    let known = slot.load(Ordering::Relaxed);
    if !known.is_null() {
        // SAFETY: only `GuestFn` pointers are ever stored.
        return Some(unsafe { std::mem::transmute::<*mut (), lifted_dispatch::GuestFn>(known) });
    }
    let found = lifted_dispatch::lookup_guest_fn(va)?;
    slot.store(found as *mut (), Ordering::Relaxed);
    Some(found)
}

pub fn runtime_dispatch(cpu: &mut GuestCpu, mut target: u32) {
    if cpu.halted || cpu.steps >= cpu.max_steps {
        cpu.halted = true;
        return;
    }
    if cpu.call_depth >= cpu.max_call_depth {
        cpu.halted = true;
        return;
    }
    let entry = target;
    let expected = if cpu.trace_returns { cpu.mem.read_u32(cpu.esp) } else { 0 };
    cpu.call_depth += 1;
    loop {
        if target >= THUNK_BASE {
            shims::dispatch_thunk(cpu, target);
            break;
        } else if let Some(func) = guest_fn(target) {
            // Detect active gameplay scene from Pirates!.exe's built-in keypad renderer:
            // fn_00473b70(mask, force_show, scene_id: 0..=7)
            // 0=Nav(Sailing), 1=LandParty, 2=ShipBattle, 3=Duel, 4=Dance, 5/6/7=LandBattle
            if target == 0x00473b70 {
                let scene_arg = cpu.mem.read_u32(cpu.esp.wrapping_add(12));
                if scene_arg <= 7 {
                    if let Some(st) = cpu
                        .host_state
                        .as_mut()
                        .and_then(|b| b.downcast_mut::<ShimState>())
                    {
                        st.active_scene = (scene_arg as i32) + 1;
                        st.last_scene_frame = st.frame_count;
                    }
                }
            }
            func(cpu);
        } else {
            cpu.unimplemented_hits += 1;
            if cpu.unimpl_targets.len() < 32 && !cpu.unimpl_targets.contains(&target) {
                let this = cpu.ecx;
                let vtable = cpu.mem.read_u32(this);
                log_line(&format!(
                    "call to untranslated code {target:#010x} (this {this:#x}, vtable {vtable:#x}), stack {}",
                    guest_callers(cpu, cpu.esp)
                ));
                cpu.unimpl_targets.push(target);
            }
            cpu.last_return = cpu.pop32();
            cpu.eax = 0;
            break;
        }
        match cpu.tail.take() {
            Some(t) if !cpu.halted => target = t,
            _ => break,
        }
    }
    cpu.call_depth -= 1;
    if cpu.trace_returns && !cpu.halted && cpu.last_return != expected {
        if cpu.return_mismatches < 30 {
            eprintln!("Return mismatch {entry:08x} -> {:08x}, expected {expected:08x}, last block {:08x}, step {}", cpu.last_return, cpu.eip, cpu.steps);
        }
        cpu.return_mismatches += 1;
    }
}

/// Values on the guest stack that look like return addresses.
/// Set by the desktop harness to time the game and shims without rasterizing.
pub static NO_RASTER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn guest_callers(cpu: &GuestCpu, esp: u32) -> String {
    let found: Vec<String> = (0..2048u32)
        .filter_map(|i| cpu.mem.bytes(esp.wrapping_add(i * 4), 4))
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .filter(|v| (0x0040_1000..0x006c_0000).contains(v))
        .take(24)
        .map(|v| format!("{v:x}"))
        .collect();
    found.join(" ")
}

/// Report where the game is whenever it stops presenting frames, so a freeze
/// can be located from the log.
fn watch_for_hangs(cpu: &GuestCpu) {
    struct Peek(*const GuestCpu);
    // SAFETY: only used for the volatile, read-only snapshot below.
    unsafe impl Send for Peek {}
    let peek = Peek(cpu);
    std::thread::spawn(move || {
        let peek = peek;
        let mut last = 0;
        let mut quiet = 0u32;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let frames = shims::PRESENTS.load(std::sync::atomic::Ordering::Relaxed);
            let paused = audio::SUSPENDED.load(std::sync::atomic::Ordering::Relaxed);
            quiet = if frames == last && frames > 0 && !paused { quiet + 1 } else { 0 };
            last = frames;
            // After 6 s, and every 30 s while it lasts.
            if quiet >= 3 && (quiet - 3) % 15 == 0 {
                // SAFETY: the CPU outlives the game; a torn read only garbles the report.
                let (eip, esp, cpu) = unsafe {
                    (std::ptr::read_volatile(&(*peek.0).eip), std::ptr::read_volatile(&(*peek.0).esp), &*peek.0)
                };
                log_line(&format!("no new frame for {} s: at {eip:#x}, stack {}", quiet * 2, guest_callers(cpu, esp)));
            }
        }
    });
}

pub fn boot_from_paths(
    exe_path: &Path,
    assets_dir: Option<&Path>,
    max_steps: u64,
) -> Result<Box<GuestCpu>, String> {
    let mut cpu = Box::new(GuestCpu::new(lifted_iat::ENTRY_VA, runtime_dispatch));
    cpu.max_steps = max_steps;

    let entry_va = cpu.mem.load_pe_file(exe_path)?;
    cpu.eip = entry_va;

    let mut st = Box::new(ShimState::new());
    st.framebuffer = vec![st.clear_color; (st.width * st.height) as usize];
    if let Some(parent) = exe_path.parent() {
        st.game_root = parent.to_path_buf();
        #[cfg(target_os="android")]
        { st.save_root=parent.join("Saves"); }
    }
    if let Some(dir) = assets_dir {
        if dir.is_dir() {
            st.assets_root = dir.to_path_buf();
            let _ = st.vfs.mount_dir(dir)?;
        }
    }

    shims::install_iat_thunks(&mut cpu, &mut st);
    cpu.host_state = Some(st);

    watch_for_hangs(&cpu);

    // Push sentinel return address for OEP and run
    cpu.push32(0xDEAD_0000);
    cpu.dispatch_call(entry_va);

    Ok(cpu)
}

#[no_mangle]
pub extern "C" fn pirates_recomp_probe() -> RecompStatus {
    RecompStatus {
        image_base: lifted_iat::IMAGE_BASE,
        entry_va: lifted_iat::ENTRY_VA,
        discovered_functions: lifted_iat::DISCOVERED_FUNCTIONS as u32,
        halted: 0,
        steps: 0,
        exit_code: 0,
        unimplemented_hits: 0,
        unsupported_insns: 0,
        fpk_files: 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pirates_recomp_boot_c(
    exe_path_c: *const c_char,
    assets_dir_c: *const c_char,
    max_steps: u64,
) -> RecompStatus {
    let exe_str = if exe_path_c.is_null() {
        return pirates_recomp_probe();
    } else {
        CStr::from_ptr(exe_path_c).to_string_lossy()
    };

    let assets_owned = if assets_dir_c.is_null() {
        None
    } else {
        Some(CStr::from_ptr(assets_dir_c).to_string_lossy().into_owned())
    };

    match boot_from_paths(
        Path::new(exe_str.as_ref()),
        assets_owned.as_deref().map(Path::new),
        max_steps,
    ) {
        Ok(cpu) => {
            let fpk_files = cpu
                .host_state
                .as_ref()
                .and_then(|b| b.downcast_ref::<ShimState>())
                .map(|s| s.vfs.files.len() as u32)
                .unwrap_or(0);
            RecompStatus {
                image_base: lifted_iat::IMAGE_BASE,
                entry_va: cpu.eip,
                discovered_functions: lifted_iat::DISCOVERED_FUNCTIONS as u32,
                halted: if cpu.halted { 1 } else { 0 },
                steps: cpu.steps,
                exit_code: cpu.exit_code,
                unimplemented_hits: cpu.unimplemented_hits,
                unsupported_insns: cpu.unsupported_insns,
                fpk_files,
            }
        }
        Err(_) => RecompStatus {
            image_base: lifted_iat::IMAGE_BASE,
            entry_va: lifted_iat::ENTRY_VA,
            discovered_functions: lifted_iat::DISCOVERED_FUNCTIONS as u32,
            halted: 1,
            steps: 0,
            exit_code: -1,
            unimplemented_hits: 0,
            unsupported_insns: 0,
            fpk_files: 0,
        },
    }
}
