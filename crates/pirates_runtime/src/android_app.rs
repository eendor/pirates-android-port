#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::{c_char, c_int, c_void, CStr};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::input::global_input;
use crate::touch::{self, Phase};

// ==================== Android NDK Raw FFI (Zero external crates, 100% Pure Rust) ====================

#[repr(C)]
pub struct ARect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[repr(C)]
pub struct ANativeWindow {
    _private: [u8; 0],
}
#[repr(C)]
pub struct AInputQueue {
    _private: [u8; 0],
}
#[repr(C)]
pub struct AInputEvent {
    _private: [u8; 0],
}
#[repr(C)]
pub struct ALooper {
    _private: [u8; 0],
}
#[repr(C)]
pub struct AAssetManager {
    _private: [u8; 0],
}

#[repr(C)]
pub struct ANativeActivity {
    pub callbacks: *mut ANativeActivityCallbacks,
    pub vm: *mut c_void,
    pub env: *mut c_void,
    pub clazz: *mut c_void,
    pub internalDataPath: *const c_char,
    pub externalDataPath: *const c_char,
    pub sdkVersion: i32,
    pub instance: *mut c_void,
    pub assetManager: *mut AAssetManager,
    pub obbPath: *const c_char,
}

#[repr(C)]
pub struct ANativeActivityCallbacks {
    pub onStart: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    pub onResume: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    pub onSaveInstanceState: Option<unsafe extern "C" fn(*mut ANativeActivity, *mut usize) -> *mut c_void>,
    pub onPause: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    pub onStop: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    pub onDestroy: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    pub onWindowFocusChanged: Option<unsafe extern "C" fn(*mut ANativeActivity, c_int)>,
    pub onNativeWindowCreated: Option<unsafe extern "C" fn(*mut ANativeActivity, *mut ANativeWindow)>,
    pub onNativeWindowResized: Option<unsafe extern "C" fn(*mut ANativeActivity, *mut ANativeWindow)>,
    pub onNativeWindowRedrawNeeded: Option<unsafe extern "C" fn(*mut ANativeActivity, *mut ANativeWindow)>,
    pub onNativeWindowDestroyed: Option<unsafe extern "C" fn(*mut ANativeActivity, *mut ANativeWindow)>,
    pub onInputQueueCreated: Option<unsafe extern "C" fn(*mut ANativeActivity, *mut AInputQueue)>,
    pub onInputQueueDestroyed: Option<unsafe extern "C" fn(*mut ANativeActivity, *mut AInputQueue)>,
    pub onContentRectChanged: Option<unsafe extern "C" fn(*mut ANativeActivity, *const ARect)>,
    pub onConfigurationChanged: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    pub onLowMemory: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
}

type ALooper_callbackFunc = Option<unsafe extern "C" fn(c_int, c_int, *mut c_void) -> c_int>;

#[link(name = "android")]
extern "C" {
    fn ANativeWindow_acquire(window: *mut ANativeWindow);
    fn ANativeWindow_release(window: *mut ANativeWindow);
    fn ANativeActivity_setWindowFlags(activity: *mut ANativeActivity, addFlags: u32, removeFlags: u32);
    fn ANativeActivity_finish(activity: *mut ANativeActivity);
    fn ALooper_forThread() -> *mut ALooper;
    fn ALooper_prepare(opts: c_int) -> *mut ALooper;
    fn AInputQueue_attachLooper(queue: *mut AInputQueue, looper: *mut ALooper, ident: c_int, callback: ALooper_callbackFunc, data: *mut c_void);
    fn AInputQueue_detachLooper(queue: *mut AInputQueue);
    fn AInputQueue_getEvent(queue: *mut AInputQueue, outEvent: *mut *mut AInputEvent) -> i32;
    fn AInputQueue_preDispatchEvent(queue: *mut AInputQueue, event: *mut AInputEvent) -> i32;
    fn AInputQueue_finishEvent(queue: *mut AInputQueue, event: *mut AInputEvent, handled: c_int);
    fn AInputEvent_getType(event: *const AInputEvent) -> i32;
    fn AMotionEvent_getAction(event: *const AInputEvent) -> i32;
    fn AMotionEvent_getPointerCount(event: *const AInputEvent) -> usize;
    fn AMotionEvent_getPointerId(event: *const AInputEvent, pointer_index: usize) -> i32;
    fn AMotionEvent_getX(event: *const AInputEvent, pointer_index: usize) -> f32;
    fn AMotionEvent_getY(event: *const AInputEvent, pointer_index: usize) -> f32;
    fn AKeyEvent_getAction(event: *const AInputEvent) -> i32;
    fn AKeyEvent_getKeyCode(event: *const AInputEvent) -> i32;
    fn AKeyEvent_getMetaState(event: *const AInputEvent) -> i32;
}

const HWND: u32 = 0x0001_0002;
static GUEST_STARTED: AtomicBool = AtomicBool::new(false);
static GUEST_BOOTED: AtomicBool = AtomicBool::new(false);
static ACTIVITY: AtomicUsize = AtomicUsize::new(0);

/// The game is gone (it quit or crashed). Close the activity and end the
/// process, so that the next launch starts the game afresh.
fn quit_app() -> ! {
    let activity = ACTIVITY.load(Ordering::SeqCst) as *mut ANativeActivity;
    if !activity.is_null() {
        // SAFETY: cleared in onDestroy; finish may be called from any thread.
        unsafe { ANativeActivity_finish(activity) };
    }
    thread::sleep(Duration::from_millis(600));
    // SAFETY: skips atexit handlers, which could wait on the live audio thread.
    unsafe { _exit(0) }
}

extern "C" {
    fn _exit(status: c_int) -> !;
}

unsafe extern "C" fn on_destroy(_act: *mut ANativeActivity) {
    ACTIVITY.store(0, Ordering::SeqCst);
    crate::ime::set_activity(ptr::null_mut(), ptr::null_mut());
}

unsafe extern "C" fn on_input_event(_fd: c_int, _events: c_int, data: *mut c_void) -> c_int {
    let queue = data as *mut AInputQueue;
    let mut ev: *mut AInputEvent = ptr::null_mut();
    while AInputQueue_getEvent(queue, &mut ev) >= 0 {
        if AInputQueue_preDispatchEvent(queue, ev) != 0 {
            continue;
        }
        let handled = handle_input_event(ev);
        AInputQueue_finishEvent(queue, ev, handled);
    }
    1
}

/// Hardware / gamepad keys to Win32 virtual keys.
fn virtual_key(code: i32) -> u32 {
    match code {
        4 | 97 | 111 => 0x1B,      // back, gamepad B, escape
        66 | 96 | 160 => 0x0D,     // enter, gamepad A
        62 | 99 => 0x20,           // space, gamepad X
        59 | 60 => 0x10,           // shift
        55 => 0xBC,                // comma
        56 => 0xBE,                // period
        69 => 0xBD,                // minus
        75 => 0xDE,                // apostrophe
        61 | 100 => 0x09,          // tab, gamepad Y
        67 => 0x08,                // backspace
        19 => 0x68,                // d-pad -> numpad
        20 => 0x62,
        21 => 0x64,
        22 => 0x66,
        23 => 0x65,
        7..=16 => 0x30 + (code - 7) as u32,  // digits
        29..=54 => 0x41 + (code - 29) as u32, // letters
        131..=142 => 0x70 + (code - 131) as u32, // F1-F12
        144..=153 => 0x60 + (code - 144) as u32, // numpad
        _ => 0,
    }
}

unsafe fn handle_input_event(ev: *const AInputEvent) -> c_int {
    match AInputEvent_getType(ev) {
        1 => {
            let vk = virtual_key(AKeyEvent_getKeyCode(ev));
            let action = AKeyEvent_getAction(ev);
            if AKeyEvent_getKeyCode(ev) == 4 {
                crate::log_line(&format!("back key, action {action}"));
            }
            if vk == 0 || action > 1 {
                return 0;
            }
            if let Ok(mut input) = global_input().lock() {
                // Soft keyboards report capitals only through the meta state.
                if vk != 0x10 {
                    input.keys[0x10] = AKeyEvent_getMetaState(ev) & 1 != 0;
                }
                input.set_key(HWND, vk, action == 0, 0);
            }
            if vk == 0x0D && action == 1 {
                touch::enter_pressed();
            }
            1
        }
        2 => {
            let raw = AMotionEvent_getAction(ev);
            let index = ((raw >> 8) & 0xFF) as usize;
            let count = AMotionEvent_getPointerCount(ev);
            let send = |i: usize, phase: Phase| {
                touch::pointer(AMotionEvent_getPointerId(ev, i), phase, AMotionEvent_getX(ev, i), AMotionEvent_getY(ev, i));
            };
            match raw & 0xFF {
                0 | 5 if index < count => send(index, Phase::Down),
                1 | 6 if index < count => send(index, Phase::Up),
                2 => (0..count).for_each(|i| send(i, Phase::Move)),
                3 => (0..count).for_each(|i| send(i, Phase::Cancel)),
                _ => {}
            }
            1
        }
        _ => 0,
    }
}

/// A raw JavaVM pointer is only used to attach this thread for HTTP downloads.
struct VmPtr(*mut c_void);
// SAFETY: the JavaVM lives for the whole process; we attach/detach per call.
unsafe impl Send for VmPtr {}

impl VmPtr {
    // A method keeps the closure capturing the whole (Send) wrapper rather
    // than just the raw-pointer field.
    fn get(&self) -> *mut c_void { self.0 }
}

fn spawn_guest_thread(vm: *mut c_void, ext_dir: String, int_dir: String) {
    if GUEST_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let vm = VmPtr(vm);
    std::panic::set_hook(Box::new(|info| crate::log_line(&format!("PANIC: {info}"))));
    thread::Builder::new()
        .name("pirates_guest".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            crate::pin_big_cores();
            // The APK ships no game data. Fetch it (or a newer version) from
            // the configured mirrors, then boot immediately.
            let ext_path = PathBuf::from(&ext_dir);
            let int_path = PathBuf::from(&int_dir);
            let updated = match crate::update::ensure_installed(vm.get(), &ext_path, &int_path) {
                Ok(root) => Some(root),
                Err(e) => {
                    crate::log_line(&format!("Game data update failed: {e}"));
                    None
                }
            };
            let mut candidates = Vec::new();
            if let Some(root) = updated { candidates.push(root); }
            candidates.extend([
                ext_path.join("pirates_game"),
                PathBuf::from(&int_dir),
                PathBuf::from(&ext_dir),
                PathBuf::from("/sdcard/Android/data/com.pirates.recomp/files"),
                PathBuf::from("/sdcard/Pirates"),
                PathBuf::from("/data/local/tmp/pirates_game"),
            ]);
            let mut found_exe = None;
            for dir in &candidates {
                let exe = dir.join("Pirates!.exe");
                if exe.is_file() {
                    let assets = if dir.join("Assets").join("Assets").join("Pak0.FPK").is_file() {
                        dir.join("Assets").join("Assets")
                    } else {
                        dir.join("Assets")
                    };
                    // stat() sometimes succeeds on a scoped-storage path
                    // which cannot actually be opened by the app's UID.
                    if std::fs::File::open(&exe).is_ok() && std::fs::File::open(assets.join("Pak0.FPK")).is_ok() {
                        found_exe = Some((exe, assets));
                        break;
                    }
                }
            }
            match found_exe {
                Some((exe, assets)) => {
                    crate::log_line(&format!("Booting recompiled Pirates!.exe from {} (assets={})", exe.display(), assets.display()));
                    // mount_dir tries known archive names when Android denies readdir.
                    let assets_opt = assets.is_dir().then_some(assets.as_path());
                    GUEST_BOOTED.store(true, Ordering::SeqCst);
                    let run = std::panic::AssertUnwindSafe(|| crate::boot_from_paths(&exe, assets_opt, u64::MAX));
                    let Ok(result) = std::panic::catch_unwind(run) else { quit_app() };
                    match result {
                        Ok(cpu) => {
                            crate::log_line(&format!(
                                "Guest exited: steps={} exit_code={} unimpl={} unsup={}",
                                cpu.steps, cpu.exit_code, cpu.unimplemented_hits, cpu.unsupported_insns
                            ));
                            if !cpu.unimpl_targets.is_empty() {
                                crate::log_line(&format!("Unimplemented guest targets: {:08x?}", cpu.unimpl_targets));
                            }
                        }
                        Err(e) => crate::log_line(&format!("Guest boot error: {e}")),
                    }
                    quit_app();
                }
                None => {
                    crate::log_line(&format!(
                        "No readable game install: need Pirates!.exe and Assets/Pak0.FPK in {int_dir} or {ext_dir}"
                    ));
                }
            }
        })
        .ok();
}

// ==================== NativeActivity Entrypoint & Callbacks ====================

unsafe extern "C" fn on_window_created(act: *mut ANativeActivity, win: *mut ANativeWindow) {
    ANativeWindow_acquire(win);
    crate::gpu::WINDOW.store(win as usize, Ordering::SeqCst);

    let path = |p: *const c_char, fallback: &str| {
        if p.is_null() { fallback.to_string() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
    };
    let ext = path((*act).externalDataPath, "/sdcard/Android/data/com.pirates.recomp/files");
    let int = path((*act).internalDataPath, "");
    spawn_guest_thread((*act).vm, ext, int);
    // Present frames (download progress bar) until the guest boots and
    // starts presenting its own frames.
    thread::spawn(|| {
        while !GUEST_BOOTED.load(Ordering::SeqCst) {
            crate::gpu::present();
            thread::sleep(Duration::from_millis(33));
        }
    });
}

unsafe extern "C" fn on_window_destroyed(_act: *mut ANativeActivity, win: *mut ANativeWindow) {
    crate::gpu::WINDOW.store(0, Ordering::SeqCst);
    // Give the renderer a moment to let go before the system reclaims it.
    let start = Instant::now();
    while crate::gpu::SURFACE_LIVE.load(Ordering::SeqCst) && start.elapsed() < Duration::from_millis(700) {
        thread::sleep(Duration::from_millis(10));
    }
    ANativeWindow_release(win);
}

unsafe extern "C" fn on_pause(_act: *mut ANativeActivity) {
    crate::audio::SUSPENDED.store(true, Ordering::SeqCst);
}

unsafe extern "C" fn on_resume(_act: *mut ANativeActivity) {
    crate::audio::SUSPENDED.store(false, Ordering::SeqCst);
}

unsafe extern "C" fn on_input_queue_created(_act: *mut ANativeActivity, queue: *mut AInputQueue) {
    let mut looper = ALooper_forThread();
    if looper.is_null() {
        looper = ALooper_prepare(1);
    }
    AInputQueue_attachLooper(queue, looper, 1, Some(on_input_event), queue as *mut c_void);
}

unsafe extern "C" fn on_input_queue_destroyed(_act: *mut ANativeActivity, queue: *mut AInputQueue) {
    AInputQueue_detachLooper(queue);
}

#[no_mangle]
pub unsafe extern "C" fn ANativeActivity_onCreate(
    activity: *mut ANativeActivity,
    _saved_state: *mut c_void,
    _saved_state_size: usize,
) {
    crate::log_line("ANativeActivity_onCreate");
    // AWINDOW_FLAG_FULLSCREEN (0x400) | AWINDOW_FLAG_KEEP_SCREEN_ON (0x80)
    ANativeActivity_setWindowFlags(activity, 0x480, 0);
    crate::ime::set_activity((*activity).vm, (*activity).clazz);
    ACTIVITY.store(activity as usize, Ordering::SeqCst);
    let cb = &mut *(*activity).callbacks;
    cb.onNativeWindowCreated = Some(on_window_created);
    cb.onNativeWindowDestroyed = Some(on_window_destroyed);
    cb.onInputQueueCreated = Some(on_input_queue_created);
    cb.onInputQueueDestroyed = Some(on_input_queue_destroyed);
    cb.onPause = Some(on_pause);
    cb.onResume = Some(on_resume);
    cb.onDestroy = Some(on_destroy);
}
