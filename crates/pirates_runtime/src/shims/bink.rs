//! binkw32.dll replacement. Movies are pre-converted on the PC (see
//! scripts/convert_videos.py) to NAME.mjv + NAME.wav; the game keeps driving
//! playback and skipping itself through the usual Bink calls.
use super::{arg, loose_path, read_guest_cstr, ret_stdcall, GuestCpu, ShimState};
use crate::audio::{decode_wav, global_audio};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::time::Instant;

pub(super) struct Movie {
    handle: u32,
    file: File,
    width: u32,
    height: u32,
    rate: (u32, u32),
    /// Offset and length of every JPEG.
    frames: Vec<(u64, u32)>,
    current: usize,
    started: Option<Instant>,
    voice: u32,
}

fn word(file: &mut File) -> Option<u32> {
    let mut b = [0; 4];
    file.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

fn open(cpu: &mut GuestCpu, s: &mut ShimState, name: &str) -> Option<Movie> {
    let stem = name.rsplit_once('.').map_or(name, |p| p.0);
    let mut file = File::open(loose_path(s, &format!("{stem}.mjv"))?).ok()?;
    if word(&mut file)? != u32::from_le_bytes(*b"MJV1") {
        return None;
    }
    let (width, height) = (word(&mut file)?, word(&mut file)?);
    let rate = (word(&mut file)?, word(&mut file)?.max(1));
    let count = word(&mut file)? as usize;
    if width == 0 || width > 2048 || height == 0 || height > 2048 || rate.0 == 0 || count > 200_000 {
        return None;
    }
    let mut frames = Vec::with_capacity(count);
    for _ in 0..count {
        let len = word(&mut file)?;
        let offset = file.stream_position().ok()?;
        frames.push((offset, len));
        file.seek(SeekFrom::Current(len as i64)).ok()?;
    }

    let voice = loose_path(s, &format!("{stem}.wav"))
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|d| decode_wav(&d))
        .and_then(|sound| {
            let mut mixer = global_audio().lock().ok()?;
            let handle = mixer.alloc_voice();
            mixer.voices.get_mut(&handle)?.sound = Some(sound);
            Some(handle)
        })
        .unwrap_or(0);

    // Leading fields of the BINK struct the game reads.
    let handle = cpu.mem.alloc_zeroed(1024);
    for (i, v) in [width, height, count as u32, 1, 0, rate.0, rate.1].into_iter().enumerate() {
        cpu.mem.write_u32(handle + 4 * i as u32, v);
    }
    Some(Movie { handle, file, width, height, rate, frames, current: 0, started: None, voice })
}

#[cfg(target_os = "android")]
fn decode_jpeg(data: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    use std::ffi::c_void;
    // AImageDecoder is API 30+, so resolve it at run time.
    extern "C" {
        fn dlopen(name: *const std::ffi::c_char, flag: i32) -> *mut c_void;
        fn dlsym(handle: *mut c_void, name: *const std::ffi::c_char) -> *mut c_void;
    }
    type Create = extern "C" fn(*const u8, usize, *mut *mut c_void) -> i32;
    type Decode = extern "C" fn(*mut c_void, *mut u8, usize, usize) -> i32;
    type Delete = extern "C" fn(*mut c_void);
    static API: std::sync::OnceLock<Option<(Create, Decode, Delete)>> = std::sync::OnceLock::new();
    let (create, decode, delete) = (*API.get_or_init(|| unsafe {
        let lib = dlopen(c"libjnigraphics.so".as_ptr(), 2);
        if lib.is_null() {
            return None;
        }
        let c = dlsym(lib, c"AImageDecoder_createFromBuffer".as_ptr());
        let d = dlsym(lib, c"AImageDecoder_decodeImage".as_ptr());
        let x = dlsym(lib, c"AImageDecoder_delete".as_ptr());
        if c.is_null() || d.is_null() || x.is_null() {
            return None;
        }
        Some((
            std::mem::transmute::<*mut c_void, Create>(c),
            std::mem::transmute::<*mut c_void, Decode>(d),
            std::mem::transmute::<*mut c_void, Delete>(x),
        ))
    }))?;
    let mut decoder = std::ptr::null_mut();
    if create(data.as_ptr(), data.len(), &mut decoder) != 0 {
        return None;
    }
    let mut out = vec![0u8; (width * height * 4) as usize];
    let rc = decode(decoder, out.as_mut_ptr(), width as usize * 4, out.len());
    delete(decoder);
    (rc == 0).then_some(out) // RGBA bytes
}

/// The desktop harness shows movies only when told to decode through ffmpeg.
#[cfg(not(target_os = "android"))]
fn decode_jpeg(data: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    std::env::var_os("PIRATES_FFMPEG")?;
    let mut child = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "mjpeg", "-i", "-", "-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(data).ok()?;
    let out = child.wait_with_output().ok()?.stdout;
    (out.len() == (width * height * 4) as usize).then_some(out)
}

/// BinkCopyToBuffer(bink, dest, pitch, dest_height, x, y, flags)
fn copy_frame(cpu: &mut GuestCpu, m: &mut Movie, dest: u32, pitch: u32, rows: u32, x: u32, y: u32) {
    let Some(&(offset, len)) = m.frames.get(m.current) else { return };
    let mut jpeg = vec![0; len as usize];
    if m.file.seek(SeekFrom::Start(offset)).is_err() || m.file.read_exact(&mut jpeg).is_err() {
        return;
    }
    let decoded = decode_jpeg(&jpeg, m.width, m.height);
    // A line every few seconds, so a black movie can be told apart from a
    // frame that is black in the movie itself.
    if m.current % 150 == 30 {
        let brightness = decoded.as_ref().map(|p| p.chunks_exact(4).map(|c| c[1] as u64).sum::<u64>() / (p.len() as u64 / 4));
        crate::log_line(&format!("movie frame {}: brightness {brightness:?}, into {dest:#x} pitch {pitch}", m.current));
    }
    let Some(rgba) = decoded else { return };
    let wide = pitch / m.width.max(1) >= 4;
    let bpp = if wide { 4 } else { 2 };
    let copy_w = m.width.min((pitch / bpp).saturating_sub(x));
    let mut line = Vec::with_capacity((copy_w * bpp) as usize);
    for row in 0..m.height.min(rows) {
        line.clear();
        let src = &rgba[(row * m.width * 4) as usize..][..(copy_w * 4) as usize];
        for p in src.chunks_exact(4) {
            if wide {
                line.extend([p[2], p[1], p[0], 255]);
            } else {
                let v = ((p[0] as u16 >> 3) << 11) | ((p[1] as u16 >> 2) << 5) | (p[2] as u16 >> 3);
                line.extend(v.to_le_bytes());
            }
        }
        cpu.mem.write_bytes(dest + (y + row) * pitch + x * bpp, &line);
    }
}

pub(super) fn dispatch(cpu: &mut GuestCpu, s: &mut ShimState, name: &str) {
    let (base, bytes) = name.rsplit_once('@').unwrap_or((name, "0"));
    let words = bytes.parse::<u32>().unwrap_or(0) / 4;
    let a: [u32; 7] = std::array::from_fn(|i| if (i as u32) < words { arg(cpu, i as u32) } else { 0 });

    let ret = match base {
        "_BinkOpen" => {
            let path = read_guest_cstr(cpu, a[0]);
            let movie = open(cpu, s, &path);
            let handle = movie.as_ref().map_or(0, |m| m.handle);
            crate::log_line(&format!("movie {path}: {}", if handle == 0 { "not converted" } else { "playing" }));
            s.movie = movie;
            handle
        }
        "_BinkSetSoundSystem" => 1,
        _ => match s.movie.as_mut().filter(|m| m.handle == a[0]) {
            None => 0,
            Some(m) => match base {
                // Nonzero means "not time for this frame yet".
                "_BinkWait" => {
                    let start = *m.started.get_or_insert_with(|| {
                        if let Ok(mut mixer) = global_audio().lock() {
                            if let Some(v) = mixer.voices.get_mut(&m.voice) {
                                v.start();
                            }
                        }
                        Instant::now()
                    });
                    let due = m.current as f64 * m.rate.1 as f64 / m.rate.0 as f64;
                    let early = start.elapsed().as_secs_f64() < due;
                    if early {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    early as u32
                }
                "_BinkCopyToBuffer" => {
                    copy_frame(cpu, m, a[1], a[2], a[3], a[4], a[5]);
                    0
                }
                "_BinkNextFrame" => {
                    m.current = (m.current + 1) % m.frames.len().max(1);
                    cpu.mem.write_u32(m.handle + 12, m.current as u32 + 1);
                    cpu.mem.write_u32(m.handle + 16, m.current as u32);
                    0
                }
                "_BinkClose" => {
                    if let Ok(mut mixer) = global_audio().lock() {
                        mixer.voices.remove(&m.voice);
                    }
                    cpu.mem.free(m.handle);
                    s.movie = None;
                    0
                }
                _ => 0,
            },
        },
    };
    ret_stdcall(cpu, words, ret);
}
