//! Minimal EGL + GLES3 bindings.
#![allow(non_snake_case)]
use std::ffi::{c_char, c_void};

pub type Handle = *mut c_void;

pub const TEXTURE_2D: u32 = 0x0DE1;
pub const TEXTURE0: u32 = 0x84C0;
pub const RGBA: u32 = 0x1908;
pub const RGBA8: i32 = 0x8058;
pub const UNSIGNED_BYTE: u32 = 0x1401;
pub const FLOAT: u32 = 0x1406;
pub const LINEAR: i32 = 0x2601;
pub const LINEAR_MIPMAP_NEAREST: i32 = 0x2701;
pub const NEAREST: i32 = 0x2600;
pub const REPEAT: i32 = 0x2901;
pub const CLAMP_TO_EDGE: i32 = 0x812F;
pub const MIRRORED_REPEAT: i32 = 0x8370;
pub const TEXTURE_MAG_FILTER: u32 = 0x2800;
pub const TEXTURE_MIN_FILTER: u32 = 0x2801;
pub const TEXTURE_WRAP_S: u32 = 0x2802;
pub const TEXTURE_WRAP_T: u32 = 0x2803;
pub const VERTEX_SHADER: u32 = 0x8B31;
pub const FRAGMENT_SHADER: u32 = 0x8B30;
pub const COMPILE_STATUS: u32 = 0x8B81;
pub const LINK_STATUS: u32 = 0x8B82;
pub const TRIANGLES: u32 = 0x0004;
pub const TRIANGLE_STRIP: u32 = 0x0005;
pub const ARRAY_BUFFER: u32 = 0x8892;
pub const ELEMENT_ARRAY_BUFFER: u32 = 0x8893;
pub const UNSIGNED_INT: u32 = 0x1405;
pub const STREAM_DRAW: u32 = 0x88E0;
pub const DEPTH_BUFFER_BIT: u32 = 0x0100;
pub const STENCIL_BUFFER_BIT: u32 = 0x0400;
pub const COLOR_BUFFER_BIT: u32 = 0x4000;
pub const CULL_FACE: u32 = 0x0B44;
pub const DEPTH_TEST: u32 = 0x0B71;
pub const STENCIL_TEST: u32 = 0x0B90;
pub const BLEND: u32 = 0x0BE2;
pub const SCISSOR_TEST: u32 = 0x0C11;
pub const FRONT: u32 = 0x0404;
pub const BACK: u32 = 0x0405;
pub const CW: u32 = 0x0900;
pub const FRAMEBUFFER: u32 = 0x8D40;
pub const READ_FRAMEBUFFER: u32 = 0x8CA8;
pub const DRAW_FRAMEBUFFER: u32 = 0x8CA9;
pub const RENDERBUFFER: u32 = 0x8D41;
pub const COLOR_ATTACHMENT0: u32 = 0x8CE0;
pub const DEPTH_STENCIL_ATTACHMENT: u32 = 0x821A;
pub const DEPTH24_STENCIL8: u32 = 0x88F0;
pub const NEVER: u32 = 0x0200;
pub const KEEP: u32 = 0x1E00;

pub const EGL_NONE: i32 = 0x3038;
pub const EGL_SURFACE_TYPE: i32 = 0x3033;
pub const EGL_WINDOW_BIT: i32 = 0x0004;
pub const EGL_PBUFFER_BIT: i32 = 0x0001;
pub const EGL_BLUE_SIZE: i32 = 0x3022;
pub const EGL_GREEN_SIZE: i32 = 0x3023;
pub const EGL_RED_SIZE: i32 = 0x3024;
pub const EGL_ALPHA_SIZE: i32 = 0x3021;
pub const EGL_RENDERABLE_TYPE: i32 = 0x3040;
pub const EGL_OPENGL_ES3_BIT: i32 = 0x0040;
pub const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;
pub const EGL_NATIVE_VISUAL_ID: i32 = 0x302E;
pub const EGL_WIDTH: i32 = 0x3057;
pub const EGL_HEIGHT: i32 = 0x3056;

#[link(name = "android")]
extern "C" {
    pub fn ANativeWindow_setBuffersGeometry(window: Handle, width: i32, height: i32, format: i32) -> i32;
}

#[link(name = "EGL")]
extern "C" {
    pub fn eglGetDisplay(display_id: Handle) -> Handle;
    pub fn eglInitialize(dpy: Handle, major: *mut i32, minor: *mut i32) -> u32;
    pub fn eglChooseConfig(dpy: Handle, attribs: *const i32, configs: *mut Handle, size: i32, count: *mut i32) -> u32;
    pub fn eglGetConfigAttrib(dpy: Handle, config: Handle, attribute: i32, value: *mut i32) -> u32;
    pub fn eglCreateWindowSurface(dpy: Handle, config: Handle, win: Handle, attribs: *const i32) -> Handle;
    pub fn eglCreatePbufferSurface(dpy: Handle, config: Handle, attribs: *const i32) -> Handle;
    pub fn eglCreateContext(dpy: Handle, config: Handle, share: Handle, attribs: *const i32) -> Handle;
    pub fn eglMakeCurrent(dpy: Handle, draw: Handle, read: Handle, ctx: Handle) -> u32;
    pub fn eglSwapBuffers(dpy: Handle, surface: Handle) -> u32;
    pub fn eglQuerySurface(dpy: Handle, surface: Handle, attribute: i32, value: *mut i32) -> u32;
    pub fn eglDestroySurface(dpy: Handle, surface: Handle) -> u32;
}

#[link(name = "GLESv3")]
extern "C" {
    pub fn glGetError() -> u32;
    pub fn glViewport(x: i32, y: i32, w: i32, h: i32);
    pub fn glScissor(x: i32, y: i32, w: i32, h: i32);
    pub fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    pub fn glClearDepthf(d: f32);
    pub fn glClearStencil(s: i32);
    pub fn glClear(mask: u32);
    pub fn glEnable(cap: u32);
    pub fn glDisable(cap: u32);
    pub fn glBlendFunc(src: u32, dst: u32);
    pub fn glDepthFunc(func: u32);
    pub fn glDepthMask(flag: u8);
    pub fn glDepthRangef(near: f32, far: f32);
    pub fn glColorMask(r: u8, g: u8, b: u8, a: u8);
    pub fn glStencilFunc(func: u32, reference: i32, mask: u32);
    pub fn glStencilOp(fail: u32, zfail: u32, zpass: u32);
    pub fn glStencilFuncSeparate(face: u32, func: u32, reference: i32, mask: u32);
    pub fn glStencilOpSeparate(face: u32, fail: u32, zfail: u32, zpass: u32);
    pub fn glStencilMask(mask: u32);
    pub fn glCullFace(mode: u32);
    pub fn glFrontFace(mode: u32);
    pub fn glGenTextures(n: i32, out: *mut u32);
    pub fn glDeleteTextures(n: i32, names: *const u32);
    pub fn glActiveTexture(unit: u32);
    pub fn glBindTexture(target: u32, texture: u32);
    pub fn glTexParameteri(target: u32, name: u32, value: i32);
    pub fn glTexImage2D(target: u32, level: i32, internal: i32, w: i32, h: i32, border: i32, format: u32, ty: u32, data: *const c_void);
    pub fn glTexSubImage2D(target: u32, level: i32, x: i32, y: i32, w: i32, h: i32, format: u32, ty: u32, data: *const c_void);
    pub fn glReadPixels(x: i32, y: i32, w: i32, h: i32, format: u32, ty: u32, data: *mut c_void);
    pub fn glGenerateMipmap(target: u32);
    pub fn glCreateShader(kind: u32) -> u32;
    pub fn glShaderSource(shader: u32, count: i32, strings: *const *const c_char, lengths: *const i32);
    pub fn glCompileShader(shader: u32);
    pub fn glGetShaderiv(shader: u32, name: u32, out: *mut i32);
    pub fn glGetShaderInfoLog(shader: u32, max: i32, len: *mut i32, log: *mut u8);
    pub fn glCreateProgram() -> u32;
    pub fn glAttachShader(program: u32, shader: u32);
    pub fn glLinkProgram(program: u32);
    pub fn glGetProgramiv(program: u32, name: u32, out: *mut i32);
    pub fn glUseProgram(program: u32);
    pub fn glGetUniformLocation(program: u32, name: *const c_char) -> i32;
    pub fn glUniform1i(loc: i32, v: i32);
    pub fn glUniform1f(loc: i32, v: f32);
    pub fn glUniform3fv(loc: i32, count: i32, v: *const f32);
    pub fn glUniform4fv(loc: i32, count: i32, v: *const f32);
    pub fn glUniformMatrix4fv(loc: i32, count: i32, transpose: u8, v: *const f32);
    pub fn glDisableVertexAttribArray(index: u32);
    pub fn glUniform3i(loc: i32, a: i32, b: i32, c: i32);
    pub fn glUniform4f(loc: i32, a: f32, b: f32, c: f32, d: f32);
    pub fn glGenBuffers(n: i32, out: *mut u32);
    pub fn glBindBuffer(target: u32, buffer: u32);
    pub fn glBufferData(target: u32, size: isize, data: *const c_void, usage: u32);
    pub fn glGenVertexArrays(n: i32, out: *mut u32);
    pub fn glBindVertexArray(array: u32);
    pub fn glEnableVertexAttribArray(index: u32);
    pub fn glVertexAttribPointer(index: u32, size: i32, ty: u32, normalized: u8, stride: i32, offset: *const c_void);
    pub fn glDrawArrays(mode: u32, first: i32, count: i32);
    pub fn glDrawElements(mode: u32, count: i32, ty: u32, indices: *const c_void);
    pub fn glGenFramebuffers(n: i32, out: *mut u32);
    pub fn glDeleteFramebuffers(n: i32, names: *const u32);
    pub fn glBindFramebuffer(target: u32, framebuffer: u32);
    pub fn glFramebufferTexture2D(target: u32, attachment: u32, textarget: u32, texture: u32, level: i32);
    pub fn glGenRenderbuffers(n: i32, out: *mut u32);
    pub fn glDeleteRenderbuffers(n: i32, names: *const u32);
    pub fn glBindRenderbuffer(target: u32, buffer: u32);
    pub fn glRenderbufferStorage(target: u32, format: u32, w: i32, h: i32);
    pub fn glFramebufferRenderbuffer(target: u32, attachment: u32, rbtarget: u32, buffer: u32);
    pub fn glBlitFramebuffer(sx0: i32, sy0: i32, sx1: i32, sy1: i32, dx0: i32, dy0: i32, dx1: i32, dy1: i32, mask: u32, filter: u32);
}
