//! HTTP(S) client for the standalone APK.
//!
//! The app is a NativeActivity with no DEX (`hasCode="false"`), so instead of
//! shipping an HTTP crate we attach the calling thread to the JVM and drive
//! `java.net.HttpURLConnection` directly through JNI. That gives us TLS,
//! redirects (GitHub release assets) and timeouts from the platform itself.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::ffi::{c_char, c_void, CStr, CString};
use std::fs::File;
use std::io::Write;
use std::path::Path;

// ---------------------------------------------------------------------------
// JNI function tables. Field order is the exact order of JNINativeInterface_
// and JNIInvokeInterface_ from <jni.h> (JNI 1.8). All entries are raw pointers
// and transmuted to the signature needed at the call site.
// ---------------------------------------------------------------------------

macro_rules! jni_table {
    ($($name:ident),* $(,)?) => {
        #[repr(C)]
        struct JniNativeInterface {
            $(pub $name: *const c_void,)*
        }
    };
}

jni_table!(
    reserved0, reserved1, reserved2, reserved3,
    GetVersion, DefineClass, FindClass, FromReflectedMethod, FromReflectedField,
    ToReflectedMethod, GetSuperclass, IsAssignableFrom, ToReflectedField,
    Throw, ThrowNew, ExceptionOccurred, ExceptionDescribe, ExceptionClear, FatalError,
    PushLocalFrame, PopLocalFrame, NewGlobalRef, DeleteGlobalRef, DeleteLocalRef,
    IsSameObject, NewLocalRef, EnsureLocalCapacity, AllocObject, NewObject, NewObjectV, NewObjectA,
    GetObjectClass, IsInstanceOf, GetMethodID,
    CallObjectMethod, CallObjectMethodV, CallObjectMethodA,
    CallBooleanMethod, CallBooleanMethodV, CallBooleanMethodA,
    CallByteMethod, CallByteMethodV, CallByteMethodA,
    CallCharMethod, CallCharMethodV, CallCharMethodA,
    CallShortMethod, CallShortMethodV, CallShortMethodA,
    CallIntMethod, CallIntMethodV, CallIntMethodA,
    CallLongMethod, CallLongMethodV, CallLongMethodA,
    CallFloatMethod, CallFloatMethodV, CallFloatMethodA,
    CallDoubleMethod, CallDoubleMethodV, CallDoubleMethodA,
    CallVoidMethod, CallVoidMethodV, CallVoidMethodA,
    CallNonvirtualObjectMethod, CallNonvirtualObjectMethodV, CallNonvirtualObjectMethodA,
    CallNonvirtualBooleanMethod, CallNonvirtualBooleanMethodV, CallNonvirtualBooleanMethodA,
    CallNonvirtualByteMethod, CallNonvirtualByteMethodV, CallNonvirtualByteMethodA,
    CallNonvirtualCharMethod, CallNonvirtualCharMethodV, CallNonvirtualCharMethodA,
    CallNonvirtualShortMethod, CallNonvirtualShortMethodV, CallNonvirtualShortMethodA,
    CallNonvirtualIntMethod, CallNonvirtualIntMethodV, CallNonvirtualIntMethodA,
    CallNonvirtualLongMethod, CallNonvirtualLongMethodV, CallNonvirtualLongMethodA,
    CallNonvirtualFloatMethod, CallNonvirtualFloatMethodV, CallNonvirtualFloatMethodA,
    CallNonvirtualDoubleMethod, CallNonvirtualDoubleMethodV, CallNonvirtualDoubleMethodA,
    CallNonvirtualVoidMethod, CallNonvirtualVoidMethodV, CallNonvirtualVoidMethodA,
    GetFieldID,
    GetObjectField, GetBooleanField, GetByteField, GetCharField, GetShortField,
    GetIntField, GetLongField, GetFloatField, GetDoubleField,
    SetObjectField, SetBooleanField, SetByteField, SetCharField, SetShortField,
    SetIntField, SetLongField, SetFloatField, SetDoubleField,
    GetStaticMethodID,
    CallStaticObjectMethod, CallStaticObjectMethodV, CallStaticObjectMethodA,
    CallStaticBooleanMethod, CallStaticBooleanMethodV, CallStaticBooleanMethodA,
    CallStaticByteMethod, CallStaticByteMethodV, CallStaticByteMethodA,
    CallStaticCharMethod, CallStaticCharMethodV, CallStaticCharMethodA,
    CallStaticShortMethod, CallStaticShortMethodV, CallStaticShortMethodA,
    CallStaticIntMethod, CallStaticIntMethodV, CallStaticIntMethodA,
    CallStaticLongMethod, CallStaticLongMethodV, CallStaticLongMethodA,
    CallStaticFloatMethod, CallStaticFloatMethodV, CallStaticFloatMethodA,
    CallStaticDoubleMethod, CallStaticDoubleMethodV, CallStaticDoubleMethodA,
    CallStaticVoidMethod, CallStaticVoidMethodV, CallStaticVoidMethodA,
    GetStaticFieldID,
    GetStaticObjectField, GetStaticBooleanField, GetStaticByteField, GetStaticCharField,
    GetStaticShortField, GetStaticIntField, GetStaticLongField, GetStaticFloatField, GetStaticDoubleField,
    SetStaticObjectField, SetStaticBooleanField, SetStaticByteField, SetStaticCharField,
    SetStaticShortField, SetStaticIntField, SetStaticLongField, SetStaticFloatField, SetStaticDoubleField,
    NewString, GetStringLength, GetStringChars, ReleaseStringChars,
    NewStringUTF, GetStringUTFLength, GetStringUTFChars, ReleaseStringUTFChars,
    GetArrayLength, NewObjectArray, GetObjectArrayElement, SetObjectArrayElement,
    NewBooleanArray, NewByteArray, NewCharArray, NewShortArray, NewIntArray, NewLongArray,
    NewFloatArray, NewDoubleArray,
    GetBooleanArrayElements, GetByteArrayElements, GetCharArrayElements, GetShortArrayElements,
    GetIntArrayElements, GetLongArrayElements, GetFloatArrayElements, GetDoubleArrayElements,
    ReleaseBooleanArrayElements, ReleaseByteArrayElements, ReleaseCharArrayElements, ReleaseShortArrayElements,
    ReleaseIntArrayElements, ReleaseLongArrayElements, ReleaseFloatArrayElements, ReleaseDoubleArrayElements,
    GetBooleanArrayRegion, GetByteArrayRegion, GetCharArrayRegion, GetShortArrayRegion,
    GetIntArrayRegion, GetLongArrayRegion, GetFloatArrayRegion, GetDoubleArrayRegion,
    SetBooleanArrayRegion, SetByteArrayRegion, SetCharArrayRegion, SetShortArrayRegion,
    SetIntArrayRegion, SetLongArrayRegion, SetFloatArrayRegion, SetDoubleArrayRegion,
    RegisterNatives, UnregisterNatives, MonitorEnter, MonitorExit, GetJavaVM,
    GetStringRegion, GetStringUTFRegion, GetPrimitiveArrayCritical, ReleasePrimitiveArrayCritical,
    GetStringCritical, ReleaseStringCritical, NewWeakGlobalRef, DeleteWeakGlobalRef,
    ExceptionCheck, NewDirectByteBuffer, GetDirectBufferAddress, GetDirectBufferCapacity, GetObjectRefType,
);

#[repr(C)]
struct JniInvokeInterface {
    reserved0: *const c_void,
    reserved1: *const c_void,
    reserved2: *const c_void,
    DestroyJavaVM: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    AttachCurrentThread: Option<unsafe extern "C" fn(*mut c_void, *mut *mut c_void, *mut c_void) -> i32>,
    DetachCurrentThread: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    GetEnv: Option<unsafe extern "C" fn(*mut c_void, *mut *mut c_void, i32) -> i32>,
    AttachCurrentThreadAsDaemon: Option<unsafe extern "C" fn(*mut c_void, *mut *mut c_void, *mut c_void) -> i32>,
}

#[repr(C)]
struct JavaVMAttachArgs {
    version: i32,
    name: *const c_char,
    group: *mut c_void,
}

const JNI_VERSION_1_6: i32 = 0x0001_0006;
const JNI_OK: i32 = 0;

unsafe fn fnptr<T>(p: *const c_void) -> T {
    std::mem::transmute_copy(&p)
}

// ---------------------------------------------------------------------------
// Small JNI wrapper
// ---------------------------------------------------------------------------

struct Jni<'a> {
    env: *mut c_void,
    fns: &'a JniNativeInterface,
    refs: RefCell<Vec<*mut c_void>>,
}

impl<'a> Jni<'a> {
    fn new(env: *mut c_void, fns: &'a JniNativeInterface) -> Self {
        Self { env, fns, refs: RefCell::new(Vec::new()) }
    }

    fn keep(&self, obj: *mut c_void) -> *mut c_void {
        if !obj.is_null() { self.refs.borrow_mut().push(obj); }
        obj
    }

    fn check(&self, op: &str) -> Result<(), String> {
        unsafe {
            let check: unsafe extern "C" fn(*mut c_void) -> u8 = fnptr(self.fns.ExceptionCheck);
            if check(self.env) == 0 { return Ok(()); }
            let describe: unsafe extern "C" fn(*mut c_void) = fnptr(self.fns.ExceptionDescribe);
            let clear: unsafe extern "C" fn(*mut c_void) = fnptr(self.fns.ExceptionClear);
            describe(self.env);
            clear(self.env);
            Err(format!("JNI exception during {op}"))
        }
    }

    fn find_class(&self, name: &CStr) -> Result<*mut c_void, String> {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void = fnptr(self.fns.FindClass);
            let cls = self.keep(f(self.env, name.as_ptr()));
            if cls.is_null() { self.check("FindClass")?; return Err(format!("class {} not found", name.to_string_lossy())); }
            Ok(cls)
        }
    }

    fn method(&self, cls: *mut c_void, name: &CStr, sig: &CStr) -> Result<*mut c_void, String> {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_char, *const c_char) -> *mut c_void = fnptr(self.fns.GetMethodID);
            let id = f(self.env, cls, name.as_ptr(), sig.as_ptr());
            if id.is_null() { self.check("GetMethodID")?; return Err(format!("method {} {} not found", name.to_string_lossy(), sig.to_string_lossy())); }
            Ok(id)
        }
    }

    fn string(&self, s: &str) -> Result<*mut c_void, String> {
        let c = CString::new(s).map_err(|e| e.to_string())?;
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void = fnptr(self.fns.NewStringUTF);
            let obj = self.keep(f(self.env, c.as_ptr()));
            if obj.is_null() { self.check("NewStringUTF")?; return Err("NewStringUTF failed".into()); }
            Ok(obj)
        }
    }

    fn new_object(&self, cls: *mut c_void, ctor: *mut c_void, args: &[u64]) -> Result<*mut c_void, String> {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const u64) -> *mut c_void = fnptr(self.fns.NewObjectA);
            let p = if args.is_empty() { std::ptr::null() } else { args.as_ptr() };
            let obj = self.keep(f(self.env, cls, ctor, p));
            if obj.is_null() { self.check("NewObjectA")?; return Err("NewObjectA failed".into()); }
            Ok(obj)
        }
    }

    fn call_obj(&self, obj: *mut c_void, id: *mut c_void, args: &[u64]) -> Result<*mut c_void, String> {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const u64) -> *mut c_void = fnptr(self.fns.CallObjectMethodA);
            let p = if args.is_empty() { std::ptr::null() } else { args.as_ptr() };
            let out = self.keep(f(self.env, obj, id, p));
            self.check("CallObjectMethodA")?;
            Ok(out)
        }
    }

    fn call_int(&self, obj: *mut c_void, id: *mut c_void, args: &[u64]) -> Result<i32, String> {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const u64) -> i32 = fnptr(self.fns.CallIntMethodA);
            let p = if args.is_empty() { std::ptr::null() } else { args.as_ptr() };
            let out = f(self.env, obj, id, p);
            self.check("CallIntMethodA")?;
            Ok(out)
        }
    }

    fn call_void(&self, obj: *mut c_void, id: *mut c_void, args: &[u64]) -> Result<(), String> {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const u64) = fnptr(self.fns.CallVoidMethodA);
            let p = if args.is_empty() { std::ptr::null() } else { args.as_ptr() };
            f(self.env, obj, id, p);
            self.check("CallVoidMethodA")
        }
    }

    fn byte_array(&self, len: usize) -> Result<*mut c_void, String> {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, i32) -> *mut c_void = fnptr(self.fns.NewByteArray);
            let arr = self.keep(f(self.env, len as i32));
            if arr.is_null() { self.check("NewByteArray")?; return Err("NewByteArray failed".into()); }
            Ok(arr)
        }
    }

    fn set_byte_array(&self, arr: *mut c_void, buf: &[u8]) -> Result<(), String> {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32, *const u8) = fnptr(self.fns.SetByteArrayRegion);
            f(self.env, arr, 0, buf.len() as i32, buf.as_ptr());
            self.check("SetByteArrayRegion")
        }
    }

    fn get_byte_array(&self, arr: *mut c_void, buf: &mut [u8]) -> Result<(), String> {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32, *mut u8) = fnptr(self.fns.GetByteArrayRegion);
            f(self.env, arr, 0, buf.len() as i32, buf.as_mut_ptr());
            self.check("GetByteArrayRegion")
        }
    }

    fn array_len(&self, arr: *mut c_void) -> Result<usize, String> {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32 = fnptr(self.fns.GetArrayLength);
            let n = f(self.env, arr);
            self.check("GetArrayLength")?;
            Ok(n.max(0) as usize)
        }
    }
}

impl Drop for Jni<'_> {
    fn drop(&mut self) {
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void) = fnptr(self.fns.DeleteLocalRef);
            for &r in self.refs.borrow().iter() {
                f(self.env, r);
            }
        }
    }
}

struct Attached {
    vm: *mut c_void,
    env: *mut c_void,
    attached: bool,
}

impl Attached {
    fn new(vm: *mut c_void) -> Result<Self, String> {
        if vm.is_null() { return Err("no JavaVM (not running as an Android app)".into()); }
        unsafe {
            let vtbl = *(vm as *const *const JniInvokeInterface);
            let attach = vtbl.as_ref().and_then(|v| v.AttachCurrentThread)
                .ok_or("JavaVM has no AttachCurrentThread")?;
            let mut args = JavaVMAttachArgs { version: JNI_VERSION_1_6, name: std::ptr::null(), group: std::ptr::null_mut() };
            let mut env: *mut c_void = std::ptr::null_mut();
            let rc = attach(vm, &mut env, &mut args as *mut _ as *mut c_void);
            if rc != JNI_OK || env.is_null() { return Err(format!("AttachCurrentThread failed ({rc})")); }
            Ok(Self { vm, env, attached: true })
        }
    }

    fn env(&self) -> Result<(*mut c_void, &JniNativeInterface), String> {
        unsafe {
            let fns_ptr = *(self.env as *const *const JniNativeInterface);
            let fns = fns_ptr.as_ref().ok_or("null JNI function table")?;
            Ok((self.env, fns))
        }
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        if self.attached {
            unsafe {
                let vtbl = *(self.vm as *const *const JniInvokeInterface);
                if let Some(detach) = vtbl.as_ref().and_then(|v| v.DetachCurrentThread) {
                    detach(self.vm);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// GET implementation
// ---------------------------------------------------------------------------

fn java_method_ids(j: &Jni) -> Result<JavaIds, String> {
    let url = j.find_class(c"java/net/URL")?;
    let conn = j.find_class(c"java/net/URLConnection")?;
    let http = j.find_class(c"java/net/HttpURLConnection")?;
    let input = j.find_class(c"java/io/InputStream")?;
    Ok(JavaIds {
        url_ctor: j.method(url, c"<init>", c"(Ljava/lang/String;)V")?,
        open: j.method(url, c"openConnection", c"()Ljava/net/URLConnection;")?,
        connect_timeout: j.method(conn, c"setConnectTimeout", c"(I)V")?,
        read_timeout: j.method(conn, c"setReadTimeout", c"(I)V")?,
        request_property: j.method(conn, c"setRequestProperty", c"(Ljava/lang/String;Ljava/lang/String;)V")?,
        input_stream: j.method(conn, c"getInputStream", c"()Ljava/io/InputStream;")?,
        content_length: j.method(conn, c"getContentLength", c"()I")?,
        request_method: j.method(http, c"setRequestMethod", c"(Ljava/lang/String;)V")?,
        response_code: j.method(http, c"getResponseCode", c"()I")?,
        disconnect: j.method(http, c"disconnect", c"()V")?,
        read: j.method(input, c"read", c"([B)I")?,
        close: j.method(input, c"close", c"()V")?,
    })
}

struct JavaIds {
    url_ctor: *mut c_void,
    open: *mut c_void,
    connect_timeout: *mut c_void,
    read_timeout: *mut c_void,
    request_property: *mut c_void,
    input_stream: *mut c_void,
    content_length: *mut c_void,
    request_method: *mut c_void,
    response_code: *mut c_void,
    disconnect: *mut c_void,
    read: *mut c_void,
    close: *mut c_void,
}

/// Download progress for the on-screen bar: bytes received / Content-Length (0 = unknown).
pub static DL_BYTES: AtomicU64 = AtomicU64::new(0);
pub static DL_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Download `url` into `dest` (streamed to disk) or into a Vec when dest is None.
/// Returns the collected bytes when streaming is not used.
pub fn http_get(vm: *mut c_void, url: &str, dest: Option<&Path>, max_bytes: u64) -> Result<Vec<u8>, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = (vm, url, dest, max_bytes);
        return Err("HTTP downloads are only available in the Android build".into());
    }
    #[cfg(target_os = "android")]
    {
        use crate::log_line;
        let attached = Attached::new(vm)?;
        let (env, fns) = attached.env()?;
        let j = Jni::new(env, fns);
        let ids = java_method_ids(&j)?;

        let jurl = j.string(url)?;
        let url_obj = j.new_object(j.find_class(c"java/net/URL")?, ids.url_ctor, &[jurl as u64])?;
        let conn = j.call_obj(url_obj, ids.open, &[])?;
        if conn.is_null() { return Err("openConnection returned null".into()); }
        j.call_void(conn, ids.connect_timeout, &[15_000u64])?;
        j.call_void(conn, ids.read_timeout, &[30_000u64])?;

        let ua_key = j.string("User-Agent")?;
        let ua_val = j.string("PiratesRecomp/0.3.1 (Android)")?;
        j.call_void(conn, ids.request_property, &[ua_key as u64, ua_val as u64])?;

        let method = j.string("GET")?;
        j.call_void(conn, ids.request_method, &[method as u64])?;

        let code = j.call_int(conn, ids.response_code, &[])?;
        if !(200..400).contains(&code) {
            let _ = j.call_void(conn, ids.disconnect, &[]);
            return Err(format!("HTTP {code} for {url}"));
        }
        let content_len = j.call_int(conn, ids.content_length, &[])?;
        DL_BYTES.store(0, Ordering::Relaxed);
        DL_TOTAL.store(if content_len > 0 { content_len as u64 } else { 0 }, Ordering::Relaxed);
        if content_len > 0 && content_len as u64 > max_bytes {
            let _ = j.call_void(conn, ids.disconnect, &[]);
            return Err(format!("response too large ({content_len} bytes)"));
        }

        let stream = j.call_obj(conn, ids.input_stream, &[])?;
        if stream.is_null() { return Err("getInputStream returned null".into()); }
        let buffer = j.byte_array(64 * 1024)?;

        let mut file = match dest {
            Some(p) => Some(File::create(p).map_err(|e| format!("create {}: {e}", p.display()))?),
            None => None,
        };
        let mut collected: Vec<u8> = Vec::new();
        let mut total = 0u64;
        let mut next_report = 16u64 * 1024 * 1024;
        loop {
            let n = j.call_int(stream, ids.read, &[buffer as u64])?;
            if n < 0 { break; }
            if n == 0 { continue; } // Android InputStream.read can return 0 for a non-blocking source.
            let n = n as usize;
            let mut chunk = vec![0u8; n];
            j.get_byte_array(buffer, &mut chunk)?;
            total += n as u64;
            DL_BYTES.store(total, Ordering::Relaxed);
            if total > max_bytes { return Err(format!("download exceeded {max_bytes} bytes")); }
            if let Some(f) = file.as_mut() {
                f.write_all(&chunk).map_err(|e| e.to_string())?;
            } else {
                collected.extend_from_slice(&chunk);
            }
            if total >= next_report {
                log_line(&format!("Downloaded {:.1} MB{}", total as f64 / (1024.0 * 1024.0),
                    if content_len > 0 { format!(" / {:.1} MB", content_len as f64 / (1024.0 * 1024.0)) } else { String::new() }));
                next_report += 16 * 1024 * 1024;
            }
        }
        if let Some(f) = file.as_mut() { f.flush().map_err(|e| e.to_string())?; }
        let _ = j.call_void(stream, ids.close, &[]);
        let _ = j.call_void(conn, ids.disconnect, &[]);
        log_line(&format!("Download finished: {total} bytes from {url}"));
        Ok(collected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jni_table_layout_matches_jni_h() {
        assert_eq!(std::mem::size_of::<JniNativeInterface>(), 233 * std::mem::size_of::<*const c_void>());
        assert_eq!(std::mem::offset_of!(JniNativeInterface, GetMethodID), 33 * 8);
        assert_eq!(std::mem::offset_of!(JniNativeInterface, CallObjectMethodA), 36 * 8);
        assert_eq!(std::mem::offset_of!(JniNativeInterface, DeleteLocalRef), 23 * 8);
        assert_eq!(std::mem::offset_of!(JniNativeInterface, NewObjectA), 30 * 8);
        assert_eq!(std::mem::offset_of!(JniNativeInterface, NewStringUTF), 167 * 8);
        assert_eq!(std::mem::offset_of!(JniNativeInterface, GetByteArrayRegion), 200 * 8);
        assert_eq!(std::mem::offset_of!(JniNativeInterface, SetByteArrayRegion), 208 * 8);
        assert_eq!(std::mem::offset_of!(JniNativeInterface, DeleteWeakGlobalRef), 227 * 8);
        assert_eq!(std::mem::offset_of!(JniNativeInterface, ExceptionCheck), 228 * 8);
    }
}
