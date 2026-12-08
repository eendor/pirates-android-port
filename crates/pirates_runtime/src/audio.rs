//! Pure-Rust Miles Sound System (mss32.dll) WAV/IMA-ADPCM decoder, software mixer,
//! and Android AAudio output (loaded dynamically via dlopen("libaaudio.so")).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

const OUT_RATE: u32 = 44100;

#[derive(Clone)]
pub struct DecodedSound {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>, // interleaved (mono or stereo)
}

impl DecodedSound {
    pub fn frame_count(&self) -> usize {
        let ch = (self.channels as usize).max(1);
        self.samples.len() / ch
    }
    pub fn duration_ms(&self) -> u32 {
        let frames = self.frame_count() as u64;
        let sr = (self.sample_rate as u64).max(1);
        ((frames * 1000) / sr) as u32
    }
}

const IMA_INDEX_TABLE: [i32; 16] = [
    -1, -1, -1, -1, 2, 4, 6, 8,
    -1, -1, -1, -1, 2, 4, 6, 8,
];

const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31,
    34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143,
    157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544,
    598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066,
    2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484,
    7132, 7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500,
    20350, 22385, 24623, 27086, 29794, 32767,
];

#[inline]
fn ima_decode_nibble(nibble: u8, predictor: &mut i32, step_index: &mut i32) -> i16 {
    let step = IMA_STEP_TABLE[(*step_index).clamp(0, 88) as usize];
    let mut diff = step >> 3;
    if nibble & 1 != 0 { diff += step >> 2; }
    if nibble & 2 != 0 { diff += step >> 1; }
    if nibble & 4 != 0 { diff += step; }
    if nibble & 8 != 0 {
        *predictor -= diff;
    } else {
        *predictor += diff;
    }
    *predictor = (*predictor).clamp(-32768, 32767);
    *step_index = (*step_index + IMA_INDEX_TABLE[(nibble & 15) as usize]).clamp(0, 88);
    *predictor as i16
}

pub fn decode_wav(data: &[u8]) -> Option<DecodedSound> {
    if data.len() < 44 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut fmt_tag = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut block_align = 0u16;
    let mut bits_per_sample = 0u16;
    let mut pcm_data: Option<&[u8]> = None;

    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let sz = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().ok()?) as usize;
        pos += 8;
        let end = pos.saturating_add(sz).min(data.len());
        let chunk = &data[pos..end];
        if id == b"fmt " && chunk.len() >= 16 {
            fmt_tag = u16::from_le_bytes([chunk[0], chunk[1]]);
            channels = u16::from_le_bytes([chunk[2], chunk[3]]);
            sample_rate = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            block_align = u16::from_le_bytes([chunk[12], chunk[13]]);
            bits_per_sample = u16::from_le_bytes([chunk[14], chunk[15]]);
        } else if id == b"data" {
            pcm_data = Some(chunk);
        }
        pos = end + (sz & 1);
    }

    let raw = pcm_data?;
    if channels == 0 || channels > 2 || sample_rate == 0 {
        return None;
    }

    let samples = match fmt_tag {
        1 => {
            // Uncompressed PCM
            if bits_per_sample == 16 {
                let mut out = Vec::with_capacity(raw.len() / 2);
                for pair in raw.chunks_exact(2) {
                    out.push(i16::from_le_bytes([pair[0], pair[1]]));
                }
                out
            } else if bits_per_sample == 8 {
                raw.iter().map(|&b| ((b as i16) - 128) << 8).collect()
            } else {
                return None;
            }
        }
        17 => {
            // Microsoft IMA ADPCM (4-bit)
            let ba = (block_align as usize).max(if channels == 2 { 8 } else { 4 });
            let mut out = Vec::with_capacity(raw.len() * 2);
            if channels == 1 {
                for block in raw.chunks(ba) {
                    if block.len() < 4 { break; }
                    let mut pred = i16::from_le_bytes([block[0], block[1]]) as i32;
                    let mut idx = (block[2] as i32).clamp(0, 88);
                    out.push(pred as i16);
                    for &byte in &block[4..] {
                        out.push(ima_decode_nibble(byte & 0x0F, &mut pred, &mut idx));
                        out.push(ima_decode_nibble((byte >> 4) & 0x0F, &mut pred, &mut idx));
                    }
                }
            } else {
                // Stereo Microsoft IMA ADPCM: 4-byte header L, 4-byte header R,
                // then alternating 4-byte (8 nibble) words for L and R.
                for block in raw.chunks(ba) {
                    if block.len() < 8 { break; }
                    let mut pred_l = i16::from_le_bytes([block[0], block[1]]) as i32;
                    let mut idx_l = (block[2] as i32).clamp(0, 88);
                    let mut pred_r = i16::from_le_bytes([block[4], block[5]]) as i32;
                    let mut idx_r = (block[6] as i32).clamp(0, 88);
                    out.push(pred_l as i16);
                    out.push(pred_r as i16);
                    let mut off = 8usize;
                    while off + 8 <= block.len() {
                        let mut ls = [0i16; 8];
                        let mut rs = [0i16; 8];
                        for j in 0..4 {
                            let bl = block[off + j];
                            ls[j * 2] = ima_decode_nibble(bl & 0x0F, &mut pred_l, &mut idx_l);
                            ls[j * 2 + 1] = ima_decode_nibble((bl >> 4) & 0x0F, &mut pred_l, &mut idx_l);
                            let br = block[off + 4 + j];
                            rs[j * 2] = ima_decode_nibble(br & 0x0F, &mut pred_r, &mut idx_r);
                            rs[j * 2 + 1] = ima_decode_nibble((br >> 4) & 0x0F, &mut pred_r, &mut idx_r);
                        }
                        for j in 0..8 {
                            out.push(ls[j]);
                            out.push(rs[j]);
                        }
                        off += 8;
                    }
                }
            }
            out
        }
        _ => return None,
    };

    Some(DecodedSound { sample_rate, channels, samples })
}

pub struct Voice {
    pub sound: Option<DecodedSound>,
    pub pos: f64,       // frame position
    pub playing: bool,
    pub paused: bool,
    pub loop_count: i32, // 0 = infinite loop, 1 = play once, >1 = N times
    pub loops_left: i32,
    pub volume: f32,     // 0.0..=1.0
    pub pan: f32,        // 0.0 (left) .. 0.5 (center) .. 1.0 (right)
    pub rate_override: Option<u32>,
    pub attenuation: f32, // 3D distance gain
}

impl Voice {
    pub fn new() -> Self {
        Self {
            sound: None,
            pos: 0.0,
            playing: false,
            paused: false,
            loop_count: 1,
            loops_left: 1,
            volume: 1.0,
            pan: 0.5,
            rate_override: None,
            attenuation: 1.0,
        }
    }

    pub fn start(&mut self) {
        self.pos = 0.0;
        self.paused = false;
        self.loops_left = self.loop_count;
        self.playing = self.sound.is_some();
    }

    pub fn stop(&mut self) {
        self.playing = false;
        self.paused = false;
    }

    pub fn status(&self) -> u32 {
        // Miles SMP_* status: 2 = SMP_DONE, 4 = SMP_PLAYING, 8 = SMP_STOPPED
        if self.playing && !self.paused {
            4
        } else if self.paused {
            8
        } else {
            2
        }
    }

    pub fn playback_rate(&self) -> u32 {
        self.rate_override
            .or_else(|| self.sound.as_ref().map(|s| s.sample_rate))
            .unwrap_or(22050)
    }

    pub fn ms_position(&self) -> (u32, u32) {
        let Some(snd) = &self.sound else { return (0, 0); };
        let total = snd.duration_ms();
        let sr = (snd.sample_rate as f64).max(1.0);
        let cur = ((self.pos * 1000.0) / sr) as u32;
        (total, cur.min(total))
    }

    pub fn set_ms_position(&mut self, ms: u32) {
        if let Some(snd) = &self.sound {
            let max_f = snd.frame_count().saturating_sub(1) as f64;
            let f = (ms as f64) * (snd.sample_rate as f64) / 1000.0;
            self.pos = f.clamp(0.0, max_f);
        }
    }
}

pub struct AudioMixer {
    pub voices: HashMap<u32, Voice>,
    pub next_handle: u32,
    pub started_backend: bool,
    pub play_events: u64,
    /// Voices that ran to completion since the guest last looked.
    pub finished: Vec<u32>,
}

impl AudioMixer {
    pub fn new() -> Self {
        Self {
            voices: HashMap::new(),
            next_handle: 0x5000,
            started_backend: false,
            play_events: 0,
            finished: Vec::new(),
        }
    }

    pub fn alloc_voice(&mut self) -> u32 {
        let h = self.next_handle;
        self.next_handle += 1;
        self.voices.insert(h, Voice::new());
        h
    }

    pub fn mix_i16(&mut self, out: &mut [i16]) {
        let frames = out.len() / 2;
        let mut acc = vec![0.0f32; frames * 2];

        let finished = &mut self.finished;
        for (&handle, v) in self.voices.iter_mut() {
            if !v.playing || v.paused {
                continue;
            }
            let Some(snd) = &v.sound else {
                v.playing = false;
                continue;
            };
            let total_frames = snd.frame_count();
            if total_frames == 0 {
                v.playing = false;
                continue;
            }
            let rate = v.rate_override.unwrap_or(snd.sample_rate) as f64;
            let step = (rate / OUT_RATE as f64).clamp(0.1, 8.0);
            let vol = v.volume.clamp(0.0, 1.5) * v.attenuation;
            let pan = v.pan.clamp(0.0, 1.0);
            let gl = vol * ((1.0 - pan) * 2.0).min(1.0);
            let gr = vol * (pan * 2.0).min(1.0);
            let ch = snd.channels as usize;

            for i in 0..frames {
                let idx = v.pos as usize;
                if idx >= total_frames {
                    if v.loop_count == 0 {
                        v.pos = v.pos % (total_frames as f64);
                    } else if v.loops_left > 1 {
                        v.loops_left -= 1;
                        v.pos = v.pos % (total_frames as f64);
                    } else {
                        v.playing = false;
                        finished.push(handle);
                        break;
                    }
                }
                let fidx = (v.pos as usize).min(total_frames - 1);
                let (sl, sr) = if ch == 1 {
                    let s = snd.samples[fidx] as f32;
                    (s, s)
                } else {
                    (snd.samples[fidx * 2] as f32, snd.samples[fidx * 2 + 1] as f32)
                };
                acc[i * 2] += sl * gl;
                acc[i * 2 + 1] += sr * gr;
                v.pos += step;
            }
        }

        for (dst, &val) in out.iter_mut().zip(acc.iter()) {
            *dst = val.clamp(-32767.0, 32767.0) as i16;
        }
    }
}

/// Set while the Android activity is not visible: voices freeze and output is silent.
pub static SUSPENDED: AtomicBool = AtomicBool::new(false);

pub fn global_audio() -> &'static Mutex<AudioMixer> {
    static AUDIO: OnceLock<Mutex<AudioMixer>> = OnceLock::new();
    AUDIO.get_or_init(|| Mutex::new(AudioMixer::new()))
}

pub fn parse_miles_volume(raw: u32) -> f32 {
    if raw == 0 {
        return 0.0;
    }
    if raw <= 127 {
        return (raw as f32) / 127.0;
    }
    let f = f32::from_bits(raw);
    if f.is_finite() && (0.0..=2.0).contains(&f) {
        f.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

pub fn parse_miles_pan(raw: u32) -> f32 {
    if raw <= 127 {
        return (raw as f32) / 127.0;
    }
    let f = f32::from_bits(raw);
    if f.is_finite() && (0.0..=1.0).contains(&f) {
        f
    } else {
        0.5
    }
}

pub fn ensure_backend_started() {
    if let Ok(mut m) = global_audio().lock() {
        if m.started_backend {
            return;
        }
        m.started_backend = true;
    }
    #[cfg(target_os = "android")]
    android_aaudio::start();
    // Desktop harness: consume voices in real time so playback state advances.
    #[cfg(not(target_os = "android"))]
    std::thread::spawn(|| {
        let mut buf = vec![0i16; 441 * 2];
        let mut loud = 0u64;
        let mut next = std::time::Instant::now();
        loop {
            if let Ok(mut m) = global_audio().lock() {
                m.mix_i16(&mut buf);
            }
            if buf.iter().any(|s| s.unsigned_abs() > 64) {
                loud += 1;
                if std::env::var_os("PIRATES_TRACE_AUDIO").is_some() && loud % 200 == 1 {
                    eprintln!("audio: {loud} non-silent 10ms blocks");
                }
            }
            next += std::time::Duration::from_millis(10);
            std::thread::sleep(next.saturating_duration_since(std::time::Instant::now()));
        }
    });
}

#[cfg(target_os = "android")]
mod android_aaudio {
    use super::{global_audio, Ordering, OUT_RATE, SUSPENDED};
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::ptr;

    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }

    type AAudioDataCallback = extern "C" fn(
        stream: *mut c_void,
        user_data: *mut c_void,
        audio_data: *mut c_void,
        num_frames: i32,
    ) -> i32;

    extern "C" fn data_callback(
        _stream: *mut c_void,
        _user_data: *mut c_void,
        audio_data: *mut c_void,
        num_frames: i32,
    ) -> i32 {
        if audio_data.is_null() || num_frames <= 0 {
            return 0; // AAUDIO_CALLBACK_RESULT_CONTINUE
        }
        let samples = unsafe {
            std::slice::from_raw_parts_mut(audio_data as *mut i16, (num_frames as usize) * 2)
        };
        if SUSPENDED.load(Ordering::Relaxed) {
            samples.fill(0);
        } else if let Ok(mut mixer) = global_audio().lock() {
            mixer.mix_i16(samples);
        } else {
            samples.fill(0);
        }
        0 // AAUDIO_CALLBACK_RESULT_CONTINUE
    }

    fn log(msg: &str) {
        if let (Ok(tag), Ok(txt)) = (CString::new("PiratesRecomp"), CString::new(msg)) {
            unsafe { __android_log_write(4, tag.as_ptr(), txt.as_ptr()); }
        }
    }

    /// The output device went away (headphones pulled, Bluetooth switched).
    /// A stream cannot be reopened from its own callback, so hand off.
    extern "C" fn error_callback(stream: *mut c_void, _user_data: *mut c_void, error: i32) {
        log(&format!("Audio: stream error {error}, reopening"));
        let stream = stream as usize;
        std::thread::spawn(move || {
            close(stream as *mut c_void);
            std::thread::sleep(std::time::Duration::from_millis(250));
            start();
        });
    }

    fn close(stream: *mut c_void) {
        // SAFETY: the stream was opened by `start` and is closed only once.
        unsafe {
            let lib = dlopen(b"libaaudio.so\0".as_ptr().cast(), 1);
            if lib.is_null() {
                return;
            }
            let p = dlsym(lib, b"AAudioStream_close\0".as_ptr().cast());
            if !p.is_null() {
                std::mem::transmute::<*mut c_void, extern "C" fn(*mut c_void) -> i32>(p)(stream);
            }
        }
    }

    /// With no output stream, still consume voices in real time: the game
    /// waits for sounds to finish before moving on.
    fn run_silent() {
        std::thread::spawn(|| {
            log("Audio: running without output");
            let mut buf = vec![0i16; 441 * 2];
            let mut next = std::time::Instant::now();
            loop {
                if !SUSPENDED.load(Ordering::Relaxed) {
                    if let Ok(mut mixer) = global_audio().lock() {
                        mixer.mix_i16(&mut buf);
                    }
                }
                next += std::time::Duration::from_millis(10);
                std::thread::sleep(next.saturating_duration_since(std::time::Instant::now()));
            }
        });
    }

    pub fn start() {
        if !open() {
            run_silent();
        }
    }

    fn open() -> bool {
        unsafe {
            let lib_name = CString::new("libaaudio.so").unwrap();
            let lib = dlopen(lib_name.as_ptr(), 1 /* RTLD_LAZY */);
            if lib.is_null() {
                log("Audio: libaaudio.so not available");
                return false;
            }
            macro_rules! sym {
                ($name:expr, $ty:ty) => {{
                    let cs = CString::new($name).unwrap();
                    let p = dlsym(lib, cs.as_ptr());
                    if p.is_null() {
                        log(&format!("Audio: missing symbol {}", $name));
                        return false;
                    }
                    std::mem::transmute::<*mut c_void, $ty>(p)
                }};
            }

            let create_builder: extern "C" fn(*mut *mut c_void) -> i32 =
                sym!("AAudio_createStreamBuilder", _);
            let set_direction: extern "C" fn(*mut c_void, i32) =
                sym!("AAudioStreamBuilder_setDirection", _);
            let set_sample_rate: extern "C" fn(*mut c_void, i32) =
                sym!("AAudioStreamBuilder_setSampleRate", _);
            let set_channel_count: extern "C" fn(*mut c_void, i32) =
                sym!("AAudioStreamBuilder_setChannelCount", _);
            let set_format: extern "C" fn(*mut c_void, i32) =
                sym!("AAudioStreamBuilder_setFormat", _);
            let set_sharing: extern "C" fn(*mut c_void, i32) =
                sym!("AAudioStreamBuilder_setSharingMode", _);
            let set_perf: extern "C" fn(*mut c_void, i32) =
                sym!("AAudioStreamBuilder_setPerformanceMode", _);
            let set_cb: extern "C" fn(*mut c_void, AAudioDataCallback, *mut c_void) =
                sym!("AAudioStreamBuilder_setDataCallback", _);
            let open_stream: extern "C" fn(*mut c_void, *mut *mut c_void) -> i32 =
                sym!("AAudioStreamBuilder_openStream", _);
            let delete_builder: extern "C" fn(*mut c_void) -> i32 =
                sym!("AAudioStreamBuilder_delete", _);
            let request_start: extern "C" fn(*mut c_void) -> i32 =
                sym!("AAudioStream_requestStart", _);

            let mut builder: *mut c_void = ptr::null_mut();
            if create_builder(&mut builder) != 0 || builder.is_null() {
                log("Audio: AAudio_createStreamBuilder failed");
                return false;
            }
            set_direction(builder, 0); // AAUDIO_DIRECTION_OUTPUT
            set_sample_rate(builder, OUT_RATE as i32);
            set_channel_count(builder, 2);
            set_format(builder, 1); // AAUDIO_FORMAT_PCM_I16
            set_sharing(builder, 1); // AAUDIO_SHARING_MODE_SHARED
            set_perf(builder, 10); // AAUDIO_PERFORMANCE_MODE_NONE: avoids underruns while the CPU is busy
            set_cb(builder, data_callback, ptr::null_mut());
            let set_error_cb: extern "C" fn(*mut c_void, extern "C" fn(*mut c_void, *mut c_void, i32), *mut c_void) =
                sym!("AAudioStreamBuilder_setErrorCallback", _);
            set_error_cb(builder, error_callback, ptr::null_mut());

            let mut stream: *mut c_void = ptr::null_mut();
            let rc = open_stream(builder, &mut stream);
            delete_builder(builder);
            if rc != 0 || stream.is_null() {
                log(&format!("Audio: AAudioStreamBuilder_openStream failed ({rc})"));
                return false;
            }
            let src = request_start(stream);
            if src == 0 {
                log("Audio: AAudio 44.1kHz stereo mixer started");
            } else {
                log(&format!("Audio: AAudioStream_requestStart failed ({src})"));
                close(stream);
            }
            src == 0
        }
    }
}
