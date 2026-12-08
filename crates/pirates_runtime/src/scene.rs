//! Works out which activity the game is in from the pictures it draws. Each
//! activity shows its own keypad panel.
use crate::fpk::FpkVfs;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

pub const NONE: u8 = 0;
pub const SIGNUP: u8 = 9;

/// Texture name and the numpad digits that have a picture on its panel.
const SCENES: [(u8, &str, &[u8]); 9] = [
    (1, "keypad_nav.dds", &[1, 2, 3, 4, 5, 6, 7, 8, 9]),
    (2, "keypad_shipbattles.dds", &[1, 2, 3, 4, 5, 6, 7, 8, 9]),
    (3, "keypad_duel.dds", &[1, 2, 4, 5, 6, 7, 8]),
    (4, "keypad_dance.dds", &[1, 2, 3, 4, 6, 8]),
    (5, "keypad_landparty.dds", &[1, 3, 4, 5, 6, 7, 8, 9]),
    (6, "keypad_landbattle_a.dds", &[1, 2, 3, 4, 5, 6, 7, 8, 9]),
    (7, "keypad_landbattle_b.dds", &[1, 2, 3, 4, 6, 7, 8, 9]),
    (8, "keypad_landbattle_c.dds", &[3, 4, 5, 6, 7, 8, 9]),
    (SIGNUP, "signup_bg.dds", &[]),
];

pub struct Art {
    pub width: usize,
    pub height: usize,
    /// 0xAARRGGBB
    pub pixels: Vec<u32>,
}

static ART: OnceLock<HashMap<u8, Art>> = OnceLock::new();
static CURRENT: AtomicU8 = AtomicU8::new(NONE);
static SEEN: AtomicU8 = AtomicU8::new(NONE);
static MISSED: AtomicU32 = AtomicU32::new(0);

fn rgb565(v: u16) -> [u32; 3] {
    let (r, g, b) = ((v >> 11) as u32, (v >> 5 & 63) as u32, (v & 31) as u32);
    [(r << 3) | (r >> 2), (g << 2) | (g >> 4), (b << 3) | (b >> 2)]
}

/// DXT1 and DXT5, which is all these textures use.
fn decode_dds(data: &[u8]) -> Option<Art> {
    if data.len() < 128 || &data[..4] != b"DDS " {
        return None;
    }
    let word = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
    let (height, width) = (word(12) as usize, word(16) as usize);
    let block = match &data[84..88] {
        b"DXT1" => 8,
        b"DXT5" => 16,
        _ => return None,
    };
    if width == 0 || height == 0 || width > 2048 || height > 2048 {
        return None;
    }
    let mut pixels = vec![0u32; width * height];
    let mut at = 128;
    for by in (0..height).step_by(4) {
        for bx in (0..width).step_by(4) {
            let b = data.get(at..at + block)?;
            at += block;
            let mut alpha = [255u32; 16];
            if block == 16 {
                let (a0, a1) = (b[0] as u32, b[1] as u32);
                let bits = b[2..8].iter().rev().fold(0u64, |v, &x| v << 8 | x as u64);
                for (i, a) in alpha.iter_mut().enumerate() {
                    let code = (bits >> (3 * i) & 7) as u32;
                    *a = match code {
                        0 => a0,
                        1 => a1,
                        c if a0 > a1 => ((8 - c) * a0 + (c - 1) * a1) / 7,
                        6 => 0,
                        7 => 255,
                        c => ((6 - c) * a0 + (c - 1) * a1) / 5,
                    };
                }
            }
            let c = &b[block - 8..];
            let (v0, v1) = (u16::from_le_bytes([c[0], c[1]]), u16::from_le_bytes([c[2], c[3]]));
            let (p0, p1) = (rgb565(v0), rgb565(v1));
            let four = block == 16 || v0 > v1;
            let codes = u32::from_le_bytes(c[4..8].try_into().unwrap());
            for i in 0..16 {
                let code = codes >> (2 * i) & 3;
                let mix = |k: usize| match code {
                    0 => p0[k],
                    1 => p1[k],
                    2 if four => (2 * p0[k] + p1[k]) / 3,
                    2 => (p0[k] + p1[k]) / 2,
                    _ if four => (p0[k] + 2 * p1[k]) / 3,
                    _ => 0,
                };
                let a = if !four && code == 3 { 0 } else { alpha[i] };
                let (x, y) = (bx + i % 4, by + i / 4);
                if x < width && y < height {
                    pixels[y * width + x] = a << 24 | mix(0) << 16 | mix(1) << 8 | mix(2);
                }
            }
        }
    }
    Some(Art { width, height, pixels })
}

pub fn load(vfs: &FpkVfs) {
    ART.get_or_init(|| {
        SCENES
            .iter()
            .filter_map(|&(id, name, _)| Some((id, decode_dds(&vfs.read_asset(name)?)?)))
            .collect()
    });
}

pub fn digits(scene: u8) -> &'static [u8] {
    SCENES.iter().find(|s| s.0 == scene).map_or(&[], |s| s.2)
}

pub fn current() -> u8 {
    CURRENT.load(Ordering::Relaxed)
}

#[cfg(test)]
pub fn set_current(scene: u8) {
    CURRENT.store(scene, Ordering::Relaxed);
}

/// Mean difference over a 16x16 sample grid.
fn distance(a: &Art, width: usize, height: usize, pixels: &[u32]) -> u32 {
    let mut total = 0;
    for gy in 0..16 {
        for gx in 0..16 {
            let (x, y) = ((2 * gx + 1) * width / 32, (2 * gy + 1) * height / 32);
            let (p, q) = (a.pixels[y * width + x], pixels[y * width + x]);
            // Colour of fully transparent texels is meaningless.
            if p >> 24 < 8 && q >> 24 < 8 {
                continue;
            }
            for shift in [0, 8, 16, 24] {
                total += (p >> shift & 255).abs_diff(q >> shift & 255);
            }
        }
    }
    total / 1024
}

fn identify(width: usize, height: usize, pixels: &[u32]) -> u8 {
    let Some(art) = ART.get() else { return NONE };
    art.iter()
        .filter(|(_, a)| a.width == width && a.height == height && pixels.len() >= width * height)
        .map(|(&id, a)| (distance(a, width, height, pixels), id))
        .min()
        .filter(|best| best.0 <= 6)
        .map_or(NONE, |best| best.1)
}

/// Called for every texture the game draws with.
pub fn observe(serial: u64, width: usize, height: usize, pixels: &[u32]) {
    if !(width == 256 && height == 256 || width == 1024 && height == 1024) {
        return;
    }
    static CACHE: Mutex<Option<HashMap<u64, u8>>> = Mutex::new(None);
    let Ok(mut cache) = CACHE.lock() else { return };
    let scene = *cache
        .get_or_insert_with(HashMap::new)
        .entry(serial)
        .or_insert_with(|| identify(width, height, pixels));
    if scene != NONE {
        SEEN.store(scene, Ordering::Relaxed);
    }
}

/// Called once per presented frame.
pub fn end_frame() {
    let seen = SEEN.swap(NONE, Ordering::Relaxed);
    let previous = current();
    // Ride out the odd frame without the panel.
    let missed = if seen == NONE { MISSED.fetch_add(1, Ordering::Relaxed) + 1 } else { 0 };
    if seen != NONE || missed > 20 {
        if seen != NONE {
            MISSED.store(0, Ordering::Relaxed);
        }
        if seen != previous {
            CURRENT.store(seen, Ordering::Relaxed);
            crate::log_line(&format!("scene {previous} -> {seen}"));
        }
    }
}
