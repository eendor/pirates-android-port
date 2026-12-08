//! Opens and closes Android's own soft keyboard.
//!
//! The NDK's `ANativeActivity_showSoftInput` is ignored on many devices, so
//! this asks `InputMethodManager` through raw JNI. Typed keys come back as
//! ordinary key events on the input queue.

#[cfg(not(target_os = "android"))]
pub fn show(_visible: bool) {}

#[cfg(target_os = "android")]
pub use android::{set_activity, show};

#[cfg(target_os = "android")]
mod android {
    use std::ffi::{c_char, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static VM: AtomicUsize = AtomicUsize::new(0);
    static ACTIVITY: AtomicUsize = AtomicUsize::new(0);

    type Env = *mut *const [*const c_void; 233];
    type Vm = *mut *const [*const c_void; 8];
    type Object = *mut c_void;

    /// `vm` is the process JavaVM, `activity` a global reference to it.
    pub fn set_activity(vm: *mut c_void, activity: *mut c_void) {
        VM.store(vm as usize, Ordering::SeqCst);
        ACTIVITY.store(activity as usize, Ordering::SeqCst);
    }

    macro_rules! jni {
        ($env:expr, $slot:expr, fn($($ty:ty),*) -> $ret:ty) => {
            std::mem::transmute::<*const c_void, unsafe extern "C" fn(Env $(, $ty)*) -> $ret>((**$env)[$slot])
        };
    }

    /// Calls `object.name(args)`; `None` if the method is missing or threw.
    unsafe fn call(env: Env, object: Object, name: &[u8], signature: &[u8], args: &[u64], boolean: bool) -> Option<u64> {
        if object.is_null() {
            return None;
        }
        let class = jni!(env, 31, fn(Object) -> Object)(env, object);
        let method = jni!(env, 33, fn(Object, *const c_char, *const c_char) -> Object)(
            env, class, name.as_ptr().cast(), signature.as_ptr().cast());
        let result = if method.is_null() {
            0
        } else if boolean {
            jni!(env, 39, fn(Object, Object, *const u64) -> u8)(env, object, method, args.as_ptr()) as u64
        } else {
            jni!(env, 36, fn(Object, Object, *const u64) -> Object)(env, object, method, args.as_ptr()) as u64
        };
        if jni!(env, 228, fn() -> u8)(env) != 0 {
            jni!(env, 17, fn() -> ())(env);
            return None;
        }
        (!method.is_null()).then_some(result)
    }

    unsafe fn apply(env: Env, activity: Object, visible: bool) -> Option<bool> {
        let name = jni!(env, 167, fn(*const c_char) -> Object)(env, b"input_method\0".as_ptr().cast());
        let manager = call(env, activity, b"getSystemService\0", b"(Ljava/lang/String;)Ljava/lang/Object;\0", &[name as u64], false)? as Object;
        let window = call(env, activity, b"getWindow\0", b"()Landroid/view/Window;\0", &[], false)? as Object;
        let decor = call(env, window, b"getDecorView\0", b"()Landroid/view/View;\0", &[], false)? as Object;
        // The keyboard only opens for the view that holds focus.
        let focus = call(env, activity, b"getCurrentFocus\0", b"()Landroid/view/View;\0", &[], false)? as Object;
        let view = if focus.is_null() { decor } else { focus };
        if visible {
            let shown = call(env, manager, b"showSoftInput\0", b"(Landroid/view/View;I)Z\0", &[view as u64, 0], true)?;
            Some(shown != 0)
        } else {
            let token = call(env, view, b"getWindowToken\0", b"()Landroid/os/IBinder;\0", &[], false)?;
            let hidden = call(env, manager, b"hideSoftInputFromWindow\0", b"(Landroid/os/IBinder;I)Z\0", &[token, 0], true)?;
            Some(hidden != 0)
        }
    }

    pub fn show(visible: bool) {
        let vm = VM.load(Ordering::SeqCst) as Vm;
        let activity = ACTIVITY.load(Ordering::SeqCst) as Object;
        if vm.is_null() || activity.is_null() {
            return;
        }
        // SAFETY: slots and signatures follow the JNI specification; the
        // thread is attached only for the duration of this call.
        unsafe {
            let attach = std::mem::transmute::<*const c_void, unsafe extern "C" fn(Vm, *mut Env, *mut c_void) -> i32>((**vm)[4]);
            let detach = std::mem::transmute::<*const c_void, unsafe extern "C" fn(Vm) -> i32>((**vm)[5]);
            let mut env: Env = std::ptr::null_mut();
            if attach(vm, &mut env, std::ptr::null_mut()) != 0 {
                return;
            }
            jni!(env, 19, fn(i32) -> i32)(env, 16);
            let result = apply(env, activity, visible);
            jni!(env, 20, fn(Object) -> Object)(env, std::ptr::null_mut());
            detach(vm);
            crate::log_line(&format!("soft keyboard {}: {:?}", if visible { "show" } else { "hide" }, result));
        }
    }
}
