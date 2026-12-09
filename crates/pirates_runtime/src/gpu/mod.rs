//! GLES3 backend for the D3D9 bridge. Transform and lighting stay on the CPU
//! (in `shims::draw`); this module rasterizes clip-space triangles.
//!
//! A render thread owns the EGL context, so the driver's work runs beside the
//! game instead of inside it. The public functions copy what they need and
//! queue it. All
//! render targets store their rows top-first (the vertex shader flips Y), so
//! uploaded textures and rendered ones sample identically.
mod gl;

use crate::touch;
use gl::*;
use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, CString};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};

/// Window published by the activity thread (0 = none). Holds one native reference.
pub static WINDOW: AtomicUsize = AtomicUsize::new(0);
/// Cleared by the activity thread, set while the EGL surface references a window.
pub static SURFACE_LIVE: AtomicBool = AtomicBool::new(false);

#[link(name = "android")]
extern "C" {
    fn ANativeWindow_release(window: *mut c_void);
    fn ANativeWindow_acquire(window: *mut c_void);
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Vert {
    pub clip: [f32; 4],
    pub color: [f32; 4], // BGRA, 0..255
    pub uv0: [f32; 2],
    pub uv1: [f32; 2],
}

#[derive(Clone, Copy)]
pub struct Target {
    /// Guest pointer identifying an offscreen surface, 0 for the backbuffer.
    pub key: u32,
    pub w: u32,
    pub h: u32,
}

pub struct Texture<'a> {
    pub key: u32,
    pub serial: u64,
    pub w: usize,
    pub h: usize,
    pub pixels: &'a [u32], // 0xAARRGGBB
}

pub struct Draw<'a> {
    pub target: Target,
    pub viewport: (u32, u32, u32, u32, f32, f32),
    pub rs: &'a [u32; 256],
    pub stage0: &'a [u32; 33],
    pub stage1: &'a [u32; 33],
    pub samplers: [&'a [u32; 14]; 2],
    pub textures: [Option<Texture<'a>>; 2],
    /// Guest pointers of the bound textures (they may be render targets).
    pub texture_keys: [u32; 2],
    pub geometry: Geometry<'a>,
}

pub enum Geometry<'a> {
    /// Vertices already in clip space, as a triangle list.
    Screen { verts: &'a [Vert], indices: &'a [u32] },
    /// The guest's own vertex data; the vertex shader transforms and lights it.
    Model(Model<'a>),
}

pub struct Model<'a> {
    /// D3D primitive types 4, 5 and 6 have the same numbers in GL.
    pub mode: u32,
    pub count: u32,
    pub verts: std::borrow::Cow<'a, [u8]>,
    pub stride: u32,
    /// Byte offsets within a vertex.
    pub normal: Option<usize>,
    pub diffuse: Option<usize>,
    pub uv0: Option<usize>,
    pub uv1: Option<usize>,
    /// Index data counted from the first vertex in `verts`; true = 32-bit.
    pub indices: Option<(std::borrow::Cow<'a, [u8]>, bool)>,
    pub transform: Transform,
}

#[derive(Clone, Copy)]
pub struct Transform {
    pub mvp: [f32; 16],
    pub world: [f32; 16],
    pub texture: Option<[f32; 16]>,
    pub lighting: bool,
    /// Everything that doesn't depend on the vertex: emissive and ambient.
    pub ambient: [f32; 3],
    pub material: [f32; 4],
    pub vertex_is_material: bool,
    /// Show the material color as it is (a scene with no usable lighting).
    pub fallback: bool,
    pub light_count: usize,
    /// xyz is the direction to a directional light (w = 1) or a position (w = 0).
    pub light_vectors: [[f32; 4]; 8],
    pub light_colors: [[f32; 3]; 8],
}

const VS: &str = "#version 300 es
layout(location=0) in vec4 aPos;
layout(location=1) in vec4 aColor; // BGRA
layout(location=2) in vec2 aUv0;
layout(location=3) in vec2 aUv1;
layout(location=4) in vec3 aNormal;
uniform int uModel;
uniform mat4 uMvp; uniform mat4 uWorld; uniform mat4 uTexMat;
uniform int uTexXform; uniform int uHasUv1; uniform int uHasColor;
uniform int uLighting; uniform int uVertexIsMaterial; uniform int uFallback;
uniform vec3 uAmbient; uniform vec4 uMaterial;
uniform int uLightCount; uniform vec4 uLightVec[8]; uniform vec3 uLightColor[8];
out vec4 vColor; out vec2 vUv0; out vec2 vUv1;
void main(){
  vec4 clip;
  if(uModel == 0){
    clip = aPos;
    vColor = clamp(aColor.zyxw / 255.0, 0.0, 1.0);
    vUv0 = aUv0; vUv1 = aUv1;
  } else {
    vec4 p = vec4(aPos.xyz, 1.0);
    clip = uMvp * p;
    vec4 own = uHasColor != 0 ? aColor.zyxw : vec4(1.0);
    if(uLighting != 0){
      vec4 d = uVertexIsMaterial != 0 ? own : uMaterial;
      vec3 c = uAmbient;
      if(uLightCount > 0){
        vec3 at = (uWorld * p).xyz;
        vec3 n = mat3(uWorld) * aNormal;
        n /= max(length(n), 1e-6);
        for(int i = 0; i < uLightCount; i++){
          vec3 l = uLightVec[i].xyz;
          if(uLightVec[i].w == 0.0){ l -= at; l /= max(length(l), 1e-5); }
          c += d.rgb * uLightColor[i] * max(dot(n, l), 0.0);
        }
      }
      if(uFallback != 0) c = d.rgb;
      vColor = clamp(vec4(c, d.a), 0.0, 1.0);
    } else {
      vColor = own;
    }
    vec2 uv = aUv0;
    if(uTexXform != 0) uv = (uTexMat * vec4(uv, 1.0, 1.0)).xy;
    vUv0 = uv;
    vUv1 = uHasUv1 != 0 ? aUv1 : uv;
  }
  gl_Position = vec4(clip.x, -clip.y, 2.0*clip.z - clip.w, clip.w);
}
";

const FS: &str = "#version 300 es
precision highp float;
precision highp int;
in vec4 vColor; in vec2 vUv0; in vec2 vUv1;
uniform sampler2D uTex0; uniform sampler2D uTex1;
uniform ivec3 uC0; uniform ivec3 uA0; uniform ivec3 uC1; uniform ivec3 uA1;
uniform ivec3 uTex; // x/y: 0 none, 1 BGRA upload, 2 rendered RGBA
uniform vec4 uFactor;
uniform int uAlphaFunc; uniform float uAlphaRef;
out vec4 oColor;
vec4 pick(int arg, vec4 cur, vec4 tex){
  int s = arg & 15;
  vec4 v = s==0 ? vColor : s==2 ? tex : s==3 ? uFactor : cur;
  if((arg & 32) != 0) v = v.aaaa;
  if((arg & 16) != 0) v = 1.0 - v;
  return v;
}
vec3 colorOp(int op, vec3 a, vec3 b, vec4 cur, vec4 tex){
  if(op==2) return a;
  if(op==3) return b;
  if(op==4) return a*b;
  if(op==5) return a*b*2.0;
  if(op==6) return a*b*4.0;
  if(op==7) return a+b;
  if(op==8) return a+b-0.5;
  if(op==10) return a-b;
  if(op==12) return mix(b, a, vColor.a);
  if(op==13) return mix(b, a, tex.a);
  if(op==14) return mix(b, a, uFactor.a);
  if(op==16) return mix(b, a, cur.a);
  return a;
}
float alphaOp(int op, float a, float b){
  if(op==3) return b;
  if(op==4) return a*b;
  if(op==5) return a*b*2.0;
  if(op==7) return a+b;
  if(op==10) return a-b;
  return a;
}
vec4 stage(ivec3 c, ivec3 a, vec4 cur, vec4 tex){
  vec4 r = cur;
  if(c.x > 1) r.rgb = colorOp(c.x, pick(c.y,cur,tex).rgb, pick(c.z,cur,tex).rgb, cur, tex);
  if(a.x > 1) r.a = alphaOp(a.x, pick(a.y,cur,tex).a, pick(a.z,cur,tex).a);
  return clamp(r, 0.0, 1.0);
}
void main(){
  vec4 t0 = vec4(1.0);
  if(uTex.x != 0){ t0 = texture(uTex0, vUv0); if(uTex.x==1) t0 = t0.bgra; }
  vec4 col = stage(uC0, uA0, vColor, t0);
  if(uTex.y != 0 && uC1.x > 1){
    vec4 t1 = texture(uTex1, vUv1); if(uTex.y==1) t1 = t1.bgra;
    col = stage(uC1, uA1, col, t1);
  }
  if(uAlphaFunc != 8){
    float a = floor(col.a*255.0 + 0.5);
    int f = uAlphaFunc;
    bool pass = f==2 ? a<uAlphaRef : f==3 ? a==uAlphaRef : f==4 ? a<=uAlphaRef
      : f==5 ? a>uAlphaRef : f==6 ? a!=uAlphaRef : f==7 ? a>=uAlphaRef : false;
    if(!pass) discard;
  }
  oColor = col;
}
";

const UI_VS: &str = "#version 300 es
layout(location=0) in vec4 aPosUv;
out vec2 vUv;
void main(){ vUv = aPosUv.zw; gl_Position = vec4(aPosUv.xy, 0.0, 1.0); }
";
const UI_FS: &str = "#version 300 es
precision mediump float;
in vec2 vUv;
uniform sampler2D uTex;
uniform vec4 uColor;
uniform int uTextured;
out vec4 oColor;
void main(){
  if(uTextured==1) oColor = vec4(texture(uTex, vUv).rgb, 1.0);
  else oColor = uColor;
}
";

struct Cached {
    name: u32,
    serial: u64,
}

struct Fbo {
    fbo: u32,
    color: u32,
    depth: u32,
    w: u32,
    h: u32,
}

#[derive(Default)]
struct Uniforms {
    c0: i32,
    a0: i32,
    c1: i32,
    a1: i32,
    tex: i32,
    factor: i32,
    alpha_func: i32,
    alpha_ref: i32,
    ui_color: i32,
    ui_textured: i32,
    model: i32,
    mvp: i32,
    world: i32,
    tex_mat: i32,
    tex_xform: i32,
    has_uv1: i32,
    has_color: i32,
    lighting: i32,
    vertex_is_material: i32,
    fallback: i32,
    ambient: i32,
    material: i32,
    light_count: i32,
    light_vec: i32,
    light_color: i32,
}

struct Gpu {
    display: Handle,
    config: Handle,
    context: Handle,
    pbuffer: Handle,
    surface: Handle,
    window: usize,
    visual: i32,
    program: u32,
    ui_program: u32,
    u: Uniforms,
    vao: u32,
    vbo: u32,
    ebo: u32,
    ui_vao: u32,
    ui_vbo: u32,
    model_vao: u32,
    model_vbo: u32,
    model_ebo: u32,
    textures: HashMap<u32, Cached>,
    targets: HashMap<u32, Fbo>,
}

type Command = Box<dyn FnOnce(&mut Gpu) + Send>;

/// The game's side of the queue.
struct Front {
    queue: Sender<Command>,
    shown: Receiver<()>,
    /// Frames queued but not yet on screen.
    waiting: u32,
    /// Mirrors of what the render thread holds, so questions need no round trip.
    targets: HashSet<u32>,
    textures: HashMap<u32, u64>,
    shown_tx: Sender<()>,
}

static GAME_SIDE: OnceLock<Mutex<Front>> = OnceLock::new();

fn front() -> std::sync::MutexGuard<'static, Front> {
    GAME_SIDE
        .get_or_init(|| {
            let (queue, commands) = channel::<Command>();
            let (shown_tx, shown) = channel();
            std::thread::Builder::new()
                .name("render".into())
                .spawn(move || render(commands))
                .expect("render thread");
            Mutex::new(Front { queue, shown, waiting: 0, targets: HashSet::new(), textures: HashMap::new(), shown_tx })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn render(commands: Receiver<Command>) {
    crate::pin_big_cores();
    let Some(mut gpu) = (unsafe { Gpu::new() }) else { return };
    loop {
        match commands.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(command) => command(&mut gpu),
            // Idle: let go of a window the activity has taken away.
            Err(RecvTimeoutError::Timeout) => unsafe {
                gpu.sync_surface();
            },
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn send(front: &Front, command: impl FnOnce(&mut Gpu) + Send + 'static) {
    let _ = front.queue.send(Box::new(command));
}

unsafe fn compile(kind: u32, source: &str) -> u32 {
    let shader = glCreateShader(kind);
    let text = CString::new(source).unwrap();
    let ptr = text.as_ptr();
    glShaderSource(shader, 1, &ptr, std::ptr::null());
    glCompileShader(shader);
    let mut ok = 0;
    glGetShaderiv(shader, COMPILE_STATUS, &mut ok);
    if ok == 0 {
        let mut log = [0u8; 1024];
        let mut len = 0;
        glGetShaderInfoLog(shader, log.len() as i32, &mut len, log.as_mut_ptr());
        crate::log_line(&format!("shader error: {}", String::from_utf8_lossy(&log[..len as usize])));
    }
    shader
}

unsafe fn link(vs: &str, fs: &str) -> u32 {
    let program = glCreateProgram();
    glAttachShader(program, compile(VERTEX_SHADER, vs));
    glAttachShader(program, compile(FRAGMENT_SHADER, fs));
    glLinkProgram(program);
    let mut ok = 0;
    glGetProgramiv(program, LINK_STATUS, &mut ok);
    if ok == 0 {
        crate::log_line("program link failed");
    }
    program
}

unsafe fn location(program: u32, name: &str) -> i32 {
    let text = CString::new(name).unwrap();
    glGetUniformLocation(program, text.as_ptr())
}

unsafe fn new_texture(w: u32, h: u32, data: *const c_void) -> u32 {
    let mut name = 0;
    glGenTextures(1, &mut name);
    glBindTexture(TEXTURE_2D, name);
    glTexImage2D(TEXTURE_2D, 0, RGBA8, w as i32, h as i32, 0, RGBA, UNSIGNED_BYTE, data);
    glTexParameteri(TEXTURE_2D, TEXTURE_MIN_FILTER, LINEAR);
    glTexParameteri(TEXTURE_2D, TEXTURE_MAG_FILTER, LINEAR);
    glTexParameteri(TEXTURE_2D, TEXTURE_WRAP_S, CLAMP_TO_EDGE);
    glTexParameteri(TEXTURE_2D, TEXTURE_WRAP_T, CLAMP_TO_EDGE);
    name
}

fn blend_factor(d3d: u32) -> u32 {
    match d3d {
        1 => 0,
        2 => 1,
        3 => 0x0300,
        4 => 0x0301,
        5 => 0x0302,
        6 => 0x0303,
        7 => 0x0304,
        8 => 0x0305,
        9 => 0x0306,
        10 => 0x0307,
        11 => 0x0308,
        _ => 1,
    }
}

fn compare_func(d3d: u32) -> u32 {
    NEVER + d3d.clamp(1, 8) - 1
}

fn stencil_op(d3d: u32) -> u32 {
    match d3d {
        2 => 0,      // ZERO
        3 => 0x1E01, // REPLACE
        4 => 0x1E02, // INCRSAT
        5 => 0x1E03, // DECRSAT
        6 => 0x150A, // INVERT
        7 => 0x8507, // INCR (wrap)
        8 => 0x8508, // DECR (wrap)
        _ => KEEP,
    }
}

impl Gpu {
    unsafe fn new() -> Option<Self> {
        let display = eglGetDisplay(null_mut());
        if display.is_null() || eglInitialize(display, null_mut(), null_mut()) == 0 {
            crate::log_line("EGL initialize failed");
            return None;
        }
        let attribs = [
            EGL_SURFACE_TYPE, EGL_WINDOW_BIT | EGL_PBUFFER_BIT,
            EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT,
            EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
            EGL_NONE,
        ];
        let (mut config, mut count) = (null_mut(), 0);
        eglChooseConfig(display, attribs.as_ptr(), &mut config, 1, &mut count);
        let mut visual = 0;
        eglGetConfigAttrib(display, config, EGL_NATIVE_VISUAL_ID, &mut visual);
        let context = eglCreateContext(display, config, null_mut(), [EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE].as_ptr());
        let pbuffer = eglCreatePbufferSurface(display, config, [EGL_WIDTH, 1, EGL_HEIGHT, 1, EGL_NONE].as_ptr());
        if context.is_null() || eglMakeCurrent(display, pbuffer, pbuffer, context) == 0 {
            crate::log_line("EGL context creation failed");
            return None;
        }

        let program = link(VS, FS);
        let ui_program = link(UI_VS, UI_FS);
        let u = Uniforms {
            c0: location(program, "uC0"),
            a0: location(program, "uA0"),
            c1: location(program, "uC1"),
            a1: location(program, "uA1"),
            tex: location(program, "uTex"),
            factor: location(program, "uFactor"),
            alpha_func: location(program, "uAlphaFunc"),
            alpha_ref: location(program, "uAlphaRef"),
            ui_color: location(ui_program, "uColor"),
            ui_textured: location(ui_program, "uTextured"),
            model: location(program, "uModel"),
            mvp: location(program, "uMvp"),
            world: location(program, "uWorld"),
            tex_mat: location(program, "uTexMat"),
            tex_xform: location(program, "uTexXform"),
            has_uv1: location(program, "uHasUv1"),
            has_color: location(program, "uHasColor"),
            lighting: location(program, "uLighting"),
            vertex_is_material: location(program, "uVertexIsMaterial"),
            fallback: location(program, "uFallback"),
            ambient: location(program, "uAmbient"),
            material: location(program, "uMaterial"),
            light_count: location(program, "uLightCount"),
            light_vec: location(program, "uLightVec"),
            light_color: location(program, "uLightColor"),
        };
        glUseProgram(program);
        glUniform1i(location(program, "uTex0"), 0);
        glUniform1i(location(program, "uTex1"), 1);

        let (mut vaos, mut vbos) = ([0u32; 2], [0u32; 2]);
        glGenVertexArrays(2, vaos.as_mut_ptr());
        glGenBuffers(2, vbos.as_mut_ptr());
        glBindVertexArray(vaos[0]);
        glBindBuffer(ARRAY_BUFFER, vbos[0]);
        let stride = std::mem::size_of::<Vert>() as i32;
        for (index, size, offset) in [(0, 4, 0), (1, 4, 16), (2, 2, 32), (3, 2, 40)] {
            glEnableVertexAttribArray(index);
            glVertexAttribPointer(index, size, FLOAT, 0, stride, offset as *const c_void);
        }
        // The index buffer binding belongs to the vertex array object.
        let mut ebo = 0;
        glGenBuffers(1, &mut ebo);
        glBindBuffer(ELEMENT_ARRAY_BUFFER, ebo);
        let (mut model_vao, mut model_vbo, mut model_ebo) = (0, 0, 0);
        glGenVertexArrays(1, &mut model_vao);
        glGenBuffers(1, &mut model_vbo);
        glGenBuffers(1, &mut model_ebo);
        glBindVertexArray(model_vao);
        glBindBuffer(ELEMENT_ARRAY_BUFFER, model_ebo);
        glBindVertexArray(vaos[1]);
        glBindBuffer(ARRAY_BUFFER, vbos[1]);
        glEnableVertexAttribArray(0);
        glVertexAttribPointer(0, 4, FLOAT, 0, 16, std::ptr::null());
        crate::log_line("GLES3 renderer ready");

        Some(Self {
            display,
            config,
            context,
            pbuffer,
            surface: null_mut(),
            window: 0,
            visual,
            program,
            ui_program,
            u,
            vao: vaos[0],
            vbo: vbos[0],
            ebo,
            ui_vao: vaos[1],
            ui_vbo: vbos[1],
            model_vao,
            model_vbo,
            model_ebo,
            textures: HashMap::new(),
            targets: HashMap::new(),
        })
    }

    /// Follow the activity's window: drop a dead surface, create a new one.
    unsafe fn sync_surface(&mut self) -> bool {
        let wanted = WINDOW.load(Ordering::SeqCst);
        if wanted != self.window {
            self.drop_surface();
            if wanted != 0 {
                let win = wanted as Handle;
                ANativeWindow_acquire(win);
                ANativeWindow_setBuffersGeometry(win, 0, 0, self.visual);
                let surface = eglCreateWindowSurface(self.display, self.config, win, std::ptr::null());
                if surface.is_null() || eglMakeCurrent(self.display, surface, surface, self.context) == 0 {
                    crate::log_line("window surface creation failed");
                    eglMakeCurrent(self.display, self.pbuffer, self.pbuffer, self.context);
                    ANativeWindow_release(win);
                    return false;
                }
                self.surface = surface;
                self.window = wanted;
                SURFACE_LIVE.store(true, Ordering::SeqCst);
            }
        }
        !self.surface.is_null()
    }

    unsafe fn drop_surface(&mut self) {
        if !self.surface.is_null() {
            eglMakeCurrent(self.display, self.pbuffer, self.pbuffer, self.context);
            eglDestroySurface(self.display, self.surface);
            ANativeWindow_release(self.window as Handle);
        }
        self.surface = null_mut();
        self.window = 0;
        SURFACE_LIVE.store(false, Ordering::SeqCst);
    }

    /// Bind (creating on demand) the framebuffer behind a D3D render target.
    unsafe fn bind_target(&mut self, t: Target) {
        if let Some(f) = self.targets.get(&t.key) {
            if f.w == t.w && f.h == t.h {
                glBindFramebuffer(FRAMEBUFFER, f.fbo);
                return;
            }
        }
        self.drop_target(t.key);
        glActiveTexture(TEXTURE0);
        let color = new_texture(t.w, t.h, std::ptr::null());
        let (mut depth, mut fbo) = (0, 0);
        glGenRenderbuffers(1, &mut depth);
        glBindRenderbuffer(RENDERBUFFER, depth);
        glRenderbufferStorage(RENDERBUFFER, DEPTH24_STENCIL8, t.w as i32, t.h as i32);
        glGenFramebuffers(1, &mut fbo);
        glBindFramebuffer(FRAMEBUFFER, fbo);
        glFramebufferTexture2D(FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, color, 0);
        glFramebufferRenderbuffer(FRAMEBUFFER, DEPTH_STENCIL_ATTACHMENT, RENDERBUFFER, depth);
        glDisable(SCISSOR_TEST);
        glColorMask(1, 1, 1, 1);
        glDepthMask(1);
        glStencilMask(0xFF);
        glClearColor(0.0, 0.0, 0.0, 1.0);
        glClearDepthf(1.0);
        glClearStencil(0);
        glClear(COLOR_BUFFER_BIT | DEPTH_BUFFER_BIT | STENCIL_BUFFER_BIT);
        self.targets.insert(t.key, Fbo { fbo, color, depth, w: t.w, h: t.h });
    }

    unsafe fn drop_target(&mut self, key: u32) {
        if let Some(f) = self.targets.remove(&key) {
            glDeleteFramebuffers(1, &f.fbo);
            glDeleteTextures(1, &f.color);
            glDeleteRenderbuffers(1, &f.depth);
        }
    }

    /// Returns the shader's texture mode for one unit.
    unsafe fn bind_texture(&mut self, unit: u32, key: u32, tex: Option<&Texture>, sampler: &[u32; 14]) -> i32 {
        glActiveTexture(TEXTURE0 + unit);
        let wrap = |m: u32| match m {
            2 => MIRRORED_REPEAT,
            3 | 4 => CLAMP_TO_EDGE,
            _ => REPEAT,
        };
        if key != 0 {
            if let Some(f) = self.targets.get(&key) {
                glBindTexture(TEXTURE_2D, f.color);
                glTexParameteri(TEXTURE_2D, TEXTURE_WRAP_S, wrap(sampler[1]));
                glTexParameteri(TEXTURE_2D, TEXTURE_WRAP_T, wrap(sampler[2]));
                return 2;
            }
        }
        let Some(t) = tex else { return 0 };
        let stale = self.textures.get(&t.key).map_or(true, |c| c.serial != t.serial);
        if stale && t.pixels.is_empty() {
            return 0;
        }
        if stale {
            if let Some(old) = self.textures.remove(&t.key) {
                glDeleteTextures(1, &old.name);
            }
            let name = new_texture(t.w as u32, t.h as u32, t.pixels.as_ptr().cast());
            glGenerateMipmap(TEXTURE_2D);
            self.textures.insert(t.key, Cached { name, serial: t.serial });
        } else {
            glBindTexture(TEXTURE_2D, self.textures[&t.key].name);
        }
        // D3DSAMP_MAGFILTER = 5, MINFILTER = 6 (1 = point).
        glTexParameteri(TEXTURE_2D, TEXTURE_MAG_FILTER, if sampler[5] == 1 { NEAREST } else { LINEAR });
        glTexParameteri(TEXTURE_2D, TEXTURE_MIN_FILTER, if sampler[6] == 1 { NEAREST } else { LINEAR_MIPMAP_NEAREST });
        glTexParameteri(TEXTURE_2D, TEXTURE_WRAP_S, wrap(sampler[1]));
        glTexParameteri(TEXTURE_2D, TEXTURE_WRAP_T, wrap(sampler[2]));
        1
    }

    unsafe fn draw(&mut self, d: &Draw) {
        self.bind_target(d.target);
        glUseProgram(self.program);
        let (vx, vy, vw, vh, zmin, zmax) = d.viewport;
        glViewport(vx as i32, vy as i32, vw as i32, vh as i32);
        glDisable(SCISSOR_TEST);
        glDepthRangef(zmin, zmax);

        let rs = d.rs;
        if rs[7] != 0 {
            glEnable(DEPTH_TEST);
            glDepthFunc(compare_func(rs[23]));
            glDepthMask((rs[14] != 0) as u8);
        } else {
            glDisable(DEPTH_TEST);
        }
        // D3D culls by on-screen winding. Our Y flip mirrors the picture in GL
        // window space, so with CW as GL's front face: D3DCULL_CW = back,
        // D3DCULL_CCW = front.
        match rs[22] {
            2 | 3 => {
                glEnable(CULL_FACE);
                glFrontFace(CW);
                glCullFace(if rs[22] == 2 { BACK } else { FRONT });
            }
            _ => glDisable(CULL_FACE),
        }
        if rs[27] != 0 {
            glEnable(BLEND);
            glBlendFunc(blend_factor(rs[19]), blend_factor(rs[20]));
        } else {
            glDisable(BLEND);
        }
        let mask = rs[168];
        // The screen is X8R8G8B8: it has no alpha to write. Copies of it are
        // drawn blended (pop-up backgrounds), so it must stay opaque.
        let alpha = if d.target.key == 0 { 0 } else { (mask >> 3 & 1) as u8 };
        glColorMask((mask & 1) as u8, (mask >> 1 & 1) as u8, (mask >> 2 & 1) as u8, alpha);
        if rs[52] != 0 {
            glEnable(STENCIL_TEST);
            glStencilFunc(compare_func(rs[56]), rs[57] as i32, rs[58]);
            glStencilOp(stencil_op(rs[53]), stencil_op(rs[54]), stencil_op(rs[55]));
            glStencilMask(rs[59]);
            if rs[185] != 0 {
                // Two-sided: CCW faces use the D3DRS_CCW_* state.
                glStencilFuncSeparate(BACK, compare_func(rs[189]), rs[57] as i32, rs[58]);
                glStencilOpSeparate(BACK, stencil_op(rs[186]), stencil_op(rs[187]), stencil_op(rs[188]));
            }
        } else {
            glDisable(STENCIL_TEST);
        }

        let mut modes = [0; 2];
        for unit in 0..2 {
            modes[unit] = self.bind_texture(unit as u32, d.texture_keys[unit], d.textures[unit].as_ref(), d.samplers[unit]);
        }
        let (s0, s1) = (d.stage0, d.stage1);
        // An unbound texture turns a MODULATE with TEXTURE into its other argument.
        glUniform3i(self.u.c0, s0[1] as i32, s0[2] as i32, s0[3] as i32);
        glUniform3i(self.u.a0, s0[4] as i32, s0[5] as i32, s0[6] as i32);
        glUniform3i(self.u.c1, s1[1] as i32, s1[2] as i32, s1[3] as i32);
        glUniform3i(self.u.a1, s1[4] as i32, s1[5] as i32, s1[6] as i32);
        glUniform3i(self.u.tex, modes[0], modes[1], 0);
        let f = rs[60];
        glUniform4f(
            self.u.factor,
            (f >> 16 & 255) as f32 / 255.0,
            (f >> 8 & 255) as f32 / 255.0,
            (f & 255) as f32 / 255.0,
            (f >> 24) as f32 / 255.0,
        );
        glUniform1i(self.u.alpha_func, if rs[15] != 0 { rs[25] as i32 } else { 8 });
        glUniform1f(self.u.alpha_ref, (rs[24] & 255) as f32);

        match &d.geometry {
            Geometry::Screen { verts, indices } => {
                glUniform1i(self.u.model, 0);
                glBindVertexArray(self.vao);
                glBindBuffer(ARRAY_BUFFER, self.vbo);
                glBufferData(ARRAY_BUFFER, std::mem::size_of_val(*verts) as isize, verts.as_ptr().cast(), STREAM_DRAW);
                glBindBuffer(ELEMENT_ARRAY_BUFFER, self.ebo);
                glBufferData(ELEMENT_ARRAY_BUFFER, std::mem::size_of_val(*indices) as isize, indices.as_ptr().cast(), STREAM_DRAW);
                glDrawElements(TRIANGLES, indices.len() as i32, UNSIGNED_INT, std::ptr::null());
            }
            Geometry::Model(m) => self.draw_model(m),
        }
        // Asking for errors can stall the driver, so only watch the first draws.
        static CHECKED: AtomicUsize = AtomicUsize::new(0);
        if CHECKED.load(Ordering::Relaxed) < 2000 {
            CHECKED.fetch_add(1, Ordering::Relaxed);
            let error = glGetError();
            if error != 0 {
                crate::log_line(&format!("GL error {error:#x} after draw"));
            }
        }
    }

    unsafe fn draw_model(&mut self, m: &Model) {
        let t = &m.transform;
        let u = &self.u;
        glUniform1i(u.model, 1);
        glUniformMatrix4fv(u.mvp, 1, 0, t.mvp.as_ptr());
        glUniformMatrix4fv(u.world, 1, 0, t.world.as_ptr());
        glUniform1i(u.tex_xform, t.texture.is_some() as i32);
        if let Some(matrix) = &t.texture {
            glUniformMatrix4fv(u.tex_mat, 1, 0, matrix.as_ptr());
        }
        glUniform1i(u.has_uv1, m.uv1.is_some() as i32);
        glUniform1i(u.has_color, m.diffuse.is_some() as i32);
        glUniform1i(u.lighting, t.lighting as i32);
        if t.lighting {
            glUniform1i(u.vertex_is_material, t.vertex_is_material as i32);
            glUniform1i(u.fallback, t.fallback as i32);
            glUniform3fv(u.ambient, 1, t.ambient.as_ptr());
            glUniform4fv(u.material, 1, t.material.as_ptr());
            glUniform1i(u.light_count, t.light_count as i32);
            if t.light_count > 0 {
                glUniform4fv(u.light_vec, t.light_count as i32, t.light_vectors.as_ptr().cast());
                glUniform3fv(u.light_color, t.light_count as i32, t.light_colors.as_ptr().cast());
            }
        }
        glBindVertexArray(self.model_vao);
        glBindBuffer(ARRAY_BUFFER, self.model_vbo);
        glBufferData(ARRAY_BUFFER, m.verts.len() as isize, m.verts.as_ptr().cast(), STREAM_DRAW);
        let attributes = [
            (0, 3, FLOAT, 0, Some(0)),
            (1, 4, UNSIGNED_BYTE, 1, m.diffuse),
            (2, 2, FLOAT, 0, m.uv0),
            (3, 2, FLOAT, 0, m.uv1),
            (4, 3, FLOAT, 0, m.normal),
        ];
        for (index, size, kind, normalized, offset) in attributes {
            match offset {
                Some(offset) => {
                    glEnableVertexAttribArray(index);
                    glVertexAttribPointer(index, size, kind, normalized, m.stride as i32, offset as *const c_void);
                }
                None => glDisableVertexAttribArray(index),
            }
        }
        match &m.indices {
            Some((data, wide)) => {
                glBindBuffer(ELEMENT_ARRAY_BUFFER, self.model_ebo);
                glBufferData(ELEMENT_ARRAY_BUFFER, data.len() as isize, data.as_ptr().cast(), STREAM_DRAW);
                let kind = if *wide { UNSIGNED_INT } else { 0x1403 }; // UNSIGNED_SHORT
                glDrawElements(m.mode, m.count as i32, kind, std::ptr::null());
            }
            None => glDrawArrays(m.mode, 0, m.count as i32),
        }
    }

    /// Show the backbuffer stretched over the screen, then the touch controls.
    unsafe fn present(&mut self) {
        if !self.sync_surface() {
            return;
        }
        let (mut sw, mut sh) = (0, 0);
        eglQuerySurface(self.display, self.surface, EGL_WIDTH, &mut sw);
        eglQuerySurface(self.display, self.surface, EGL_HEIGHT, &mut sh);
        if sw <= 0 || sh <= 0 {
            return;
        }
        let frame = self.targets.get(&0).map(|f| (f.color, f.w, f.h));

        glBindFramebuffer(FRAMEBUFFER, 0);
        glViewport(0, 0, sw, sh);
        for cap in [DEPTH_TEST, CULL_FACE, STENCIL_TEST, SCISSOR_TEST, BLEND] {
            glDisable(cap);
        }
        glColorMask(1, 1, 1, 1);
        glClearColor(0.0, 0.0, 0.0, 1.0);
        glClear(COLOR_BUFFER_BIT);
        glUseProgram(self.ui_program);
        glBindVertexArray(self.ui_vao);
        glBindBuffer(ARRAY_BUFFER, self.ui_vbo);

        let ndc = |x: f32, y: f32| (x / sw as f32 * 2.0 - 1.0, 1.0 - y / sh as f32 * 2.0);
        let (fw, fh) = frame.map_or((800, 600), |f| (f.1, f.2));
        let ui = touch::frame(sw as f32, sh as f32, fw as f32, fh as f32);
        if let Some((color, _, _)) = frame {
            let r = ui.game;
            let (x0, y0) = ndc(r.x, r.y);
            let (x1, y1) = ndc(r.x + r.w, r.y + r.h);
            glActiveTexture(TEXTURE0);
            glBindTexture(TEXTURE_2D, color);
            glTexParameteri(TEXTURE_2D, TEXTURE_WRAP_S, CLAMP_TO_EDGE);
            glTexParameteri(TEXTURE_2D, TEXTURE_WRAP_T, CLAMP_TO_EDGE);
            glUniform1i(self.u.ui_textured, 1);
            // Row 0 of the texture is the top of the picture.
            let q: [f32; 16] = [x0, y0, 0.0, 0.0, x0, y1, 0.0, 1.0, x1, y0, 1.0, 0.0, x1, y1, 1.0, 1.0];
            glBufferData(ARRAY_BUFFER, 64, q.as_ptr().cast(), STREAM_DRAW);
            glDrawArrays(TRIANGLE_STRIP, 0, 4);
        }
        glEnable(BLEND);
        glBlendFunc(0x0302, 0x0303);
        for q in &ui.quads {
            let (x0, y0) = ndc(q.rect.x, q.rect.y);
            let (x1, y1) = ndc(q.rect.x + q.rect.w, q.rect.y + q.rect.h);
            let [u0, v0, u1, v1] = q.picture.unwrap_or([0.0; 4]);
            match (q.picture, frame) {
                (Some(_), Some((color, _, _))) => {
                    glBindTexture(TEXTURE_2D, color);
                    glUniform1i(self.u.ui_textured, 1);
                }
                (Some(_), None) => continue,
                (None, _) => glUniform1i(self.u.ui_textured, 0),
            }
            glUniform4f(self.u.ui_color, q.color[0], q.color[1], q.color[2], q.color[3]);
            let data: [f32; 16] = [x0, y0, u0, v0, x0, y1, u0, v1, x1, y0, u1, v0, x1, y1, u1, v1];
            glBufferData(ARRAY_BUFFER, 64, data.as_ptr().cast(), STREAM_DRAW);
            glDrawArrays(TRIANGLE_STRIP, 0, 4);
        }
        if eglSwapBuffers(self.display, self.surface) == 0 {
            self.drop_surface();
        }
    }
}

/// Target key of the picture being uploaded; no guest surface lives there.
const STAGING: u32 = u32::MAX;

/// The guest copied CPU pixels (0xAARRGGBB) straight onto the screen.
pub fn upload_backbuffer(w: u32, h: u32, pixels: &[u32]) {
    let rgba: Vec<u32> = pixels.iter().map(|p| p.swap_bytes().rotate_right(8)).collect();
    let mut f = front();
    f.targets.extend([STAGING, 0]);
    send(&f, move |g| unsafe {
        // Writing straight into the screen's texture lost the picture on this
        // phone once something was drawn over it (movie subtitles). Upload to
        // a spare surface and copy that onto the screen as a drawing step.
        g.bind_target(Target { key: STAGING, w, h });
        glActiveTexture(TEXTURE0);
        glBindTexture(TEXTURE_2D, g.targets[&STAGING].color);
        glTexSubImage2D(TEXTURE_2D, 0, 0, 0, w as i32, h as i32, RGBA, UNSIGNED_BYTE, rgba.as_ptr().cast());
        let from = g.targets[&STAGING].fbo;
        g.bind_target(Target { key: 0, w, h });
        let to = g.targets[&0].fbo;
        glDisable(SCISSOR_TEST);
        glColorMask(1, 1, 1, 1);
        glBindFramebuffer(READ_FRAMEBUFFER, from);
        glBindFramebuffer(DRAW_FRAMEBUFFER, to);
        let (w, h) = (w as i32, h as i32);
        glBlitFramebuffer(0, 0, w, h, 0, 0, w, h, COLOR_BUFFER_BIT, LINEAR as u32);
    });
}

/// The picture of a render target as 0xAARRGGBB rows, top first. Waits for the
/// queued drawing to finish.
pub fn read_target(key: u32) -> Option<(u32, u32, Vec<u32>)> {
    let (answer, result) = channel();
    send(&front(), move |g| unsafe {
        let picture = g.targets.get(&key).map(|f| (f.fbo, f.w, f.h)).map(|(fbo, w, h)| {
            let mut out = vec![0u32; (w * h) as usize];
            glBindFramebuffer(FRAMEBUFFER, fbo);
            glReadPixels(0, 0, w as i32, h as i32, RGBA, UNSIGNED_BYTE, out.as_mut_ptr().cast());
            for p in &mut out {
                *p = (*p & 0xff00_ff00) | ((*p & 0xff) << 16) | ((*p >> 16) & 0xff);
            }
            (w, h, out)
        });
        let _ = answer.send(picture);
    });
    result.recv().ok().flatten()
}

/// The screen picture. It has no alpha: it is always opaque.
pub fn read_backbuffer(w: u32, h: u32) -> Option<Vec<u32>> {
    let (tw, th, mut pixels) = read_target(0)?;
    pixels.iter_mut().for_each(|p| *p |= 0xff00_0000);
    (tw == w && th == h).then_some(pixels)
}

pub fn draw(d: &Draw) {
    let mut f = front();
    f.targets.insert(d.target.key);
    let textures: [Option<(u32, u64, usize, usize, Vec<u32>)>; 2] = std::array::from_fn(|unit| {
        let t = d.textures[unit].as_ref()?;
        // Pixels travel only when the render thread doesn't have them yet.
        let rendered = d.texture_keys[unit] != 0 && f.targets.contains(&d.texture_keys[unit]);
        let fresh = !rendered && f.textures.insert(t.key, t.serial) != Some(t.serial);
        Some((t.key, t.serial, t.w, t.h, if fresh { t.pixels.to_vec() } else { Vec::new() }))
    });
    let (target, viewport, texture_keys) = (d.target, d.viewport, d.texture_keys);
    let (rs, stage0, stage1) = (*d.rs, *d.stage0, *d.stage1);
    let samplers = [*d.samplers[0], *d.samplers[1]];
    let mut screen = (Vec::new(), Vec::new());
    let mut model = None;
    match &d.geometry {
        Geometry::Screen { verts, indices } => screen = (verts.to_vec(), indices.to_vec()),
        Geometry::Model(m) => {
            model = Some(Model {
                mode: m.mode,
                count: m.count,
                verts: std::borrow::Cow::Owned(m.verts.to_vec()),
                stride: m.stride,
                normal: m.normal,
                diffuse: m.diffuse,
                uv0: m.uv0,
                uv1: m.uv1,
                indices: m.indices.as_ref().map(|(data, wide)| (std::borrow::Cow::Owned(data.to_vec()), *wide)),
                transform: m.transform,
            })
        }
    }
    send(&f, move |g| unsafe {
        let textures = [0, 1].map(|unit| {
            textures[unit].as_ref().map(|(key, serial, w, h, pixels)| Texture { key: *key, serial: *serial, w: *w, h: *h, pixels })
        });
        let geometry = match model {
            Some(m) => Geometry::Model(m),
            None => Geometry::Screen { verts: &screen.0, indices: &screen.1 },
        };
        g.draw(&Draw {
            target,
            viewport,
            rs: &rs,
            stage0: &stage0,
            stage1: &stage1,
            samplers: [&samplers[0], &samplers[1]],
            textures,
            texture_keys,
            geometry,
        });
    });
}

/// D3D Clear: flags 1 = color, 2 = depth, 4 = stencil. Rects are x0,y0,x1,y1.
pub fn clear(target: Target, rects: &[[u32; 4]], flags: u32, color: u32, depth: f32, stencil: u32) {
    let rects = rects.to_vec();
    let mut f = front();
    f.targets.insert(target.key);
    send(&f, move |g| unsafe {
        g.bind_target(target);
        glColorMask(1, 1, 1, 1);
        glDepthMask(1);
        glStencilMask(0xFF);
        glClearColor(
            (color >> 16 & 255) as f32 / 255.0,
            (color >> 8 & 255) as f32 / 255.0,
            (color & 255) as f32 / 255.0,
            if target.key == 0 { 1.0 } else { (color >> 24) as f32 / 255.0 },
        );
        glClearDepthf(depth);
        glClearStencil(stencil as i32);
        let mask = if flags & 1 != 0 { COLOR_BUFFER_BIT } else { 0 }
            | if flags & 2 != 0 { DEPTH_BUFFER_BIT } else { 0 }
            | if flags & 4 != 0 { STENCIL_BUFFER_BIT } else { 0 };
        if rects.is_empty() {
            glDisable(SCISSOR_TEST);
            glClear(mask);
        } else {
            glEnable(SCISSOR_TEST);
            for r in &rects {
                glScissor(r[0] as i32, r[1] as i32, r[2].saturating_sub(r[0]) as i32, r[3].saturating_sub(r[1]) as i32);
                glClear(mask);
            }
            glDisable(SCISSOR_TEST);
        }
    });
}

/// Copy between render targets (StretchRect and friends).
pub fn copy(src: Target, dst: Target) -> bool {
    let mut f = front();
    if !f.targets.contains(&src.key) {
        return false;
    }
    f.targets.insert(dst.key);
    send(&f, move |g| unsafe {
        let Some(from) = g.targets.get(&src.key).map(|f| (f.fbo, f.w, f.h)) else { return };
        g.bind_target(dst);
        let to = g.targets[&dst.key].fbo;
        glDisable(SCISSOR_TEST);
        glBindFramebuffer(READ_FRAMEBUFFER, from.0);
        glBindFramebuffer(DRAW_FRAMEBUFFER, to);
        glBlitFramebuffer(0, 0, from.1 as i32, from.2 as i32, 0, 0, dst.w as i32, dst.h as i32, COLOR_BUFFER_BIT, LINEAR as u32);
    });
    true
}

/// The guest rewrote or released a surface: forget any GPU copy.
pub fn invalidate(key: u32) {
    if key == 0 {
        return;
    }
    let mut f = front();
    // Most invalidated surfaces never reached the GPU.
    let target = f.targets.remove(&key);
    let texture = f.textures.remove(&key).is_some();
    if !target && !texture {
        return;
    }
    send(&f, move |g| unsafe {
        if let Some(c) = g.textures.remove(&key) {
            glDeleteTextures(1, &c.name);
        }
        g.drop_target(key);
    });
}

pub fn present() {
    // Backgrounded: hold the guest here so the game pauses.
    while crate::audio::SUSPENDED.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let mut f = front();
    let done = f.shown_tx.clone();
    send(&f, move |g| unsafe {
        g.present();
        let _ = done.send(());
    });
    f.waiting += 1;
    // Let the game get at most three frames ahead of the screen, so a frame
    // that finishes just after a vsync does not stall a whole extra frame.
    while f.waiting > 3 {
        if f.shown.recv().is_err() {
            break;
        }
        f.waiting -= 1;
    }
}
