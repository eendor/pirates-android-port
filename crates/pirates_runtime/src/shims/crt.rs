//! C runtime and Windows services the game needs to behave for real: random
//! numbers, narrow/wide text, formatted output, files, time, the registry,
//! `mmio` and a few COM-era leftovers.
//!
//! Narrow guest strings are CP1252. Inside the host they are carried as one
//! `char` per byte, so reading and writing them back never changes them.
use super::{
    arg, guest_relative, read_guest_bytes, read_guest_cstr, resolve_guest_file, ret_cdecl,
    ret_stdcall, save_path, write_guest_cstr, GuestCpu, OpenGuestFile, ShimState,
};
use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default)]
pub(super) struct CrtState {
    /// MSVC keeps one `rand` seed per thread.
    seeds: HashMap<u32, u32>,
    /// Files written outside the save folder live in memory for this run.
    pub(super) overlay: HashMap<String, Vec<u8>>,
    /// VirtualAlloc: 64 KiB-aligned address -> (heap block, size).
    regions: BTreeMap<u32, (u32, u32)>,
    reg_keys: HashMap<u32, String>,
    reg_next: u32,
    registry: Option<BTreeMap<String, (u32, Vec<u8>)>>,
    temp_files: u32,
}

// ==================== Text ====================

const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0x81, 0x201A, 0x192, 0x201E, 0x2026, 0x2020, 0x2021, 0x2C6, 0x2030, 0x160, 0x2039, 0x152, 0x8D,
    0x17D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x2DC, 0x2122, 0x161, 0x203A,
    0x153, 0x9D, 0x17E, 0x178,
];

fn widen(b: u8) -> u16 {
    if (0x80..0xA0).contains(&b) {
        CP1252_HIGH[(b - 0x80) as usize]
    } else {
        b as u16
    }
}

fn narrow(w: u16) -> u8 {
    if w < 0x80 || (0xA0..0x100).contains(&w) {
        w as u8
    } else {
        CP1252_HIGH.iter().position(|&c| c == w).map_or(b'?', |i| 0x80 + i as u8)
    }
}

fn read_wide(cpu: &mut GuestCpu, ptr: u32) -> Vec<u16> {
    let mut out = Vec::new();
    if ptr != 0 {
        while out.len() < 65536 {
            match cpu.mem.read_u16(ptr.wrapping_add(out.len() as u32 * 2)) {
                0 => break,
                w => out.push(w),
            }
        }
    }
    out
}

fn write_units(cpu: &mut GuestCpu, dst: u32, units: &[u16]) {
    let bytes: Vec<u8> = units.iter().flat_map(|w| w.to_le_bytes()).collect();
    cpu.mem.write_bytes(dst, &bytes);
}

pub(super) fn alloc_bytes(cpu: &mut GuestCpu, bytes: &[u8]) -> u32 {
    let p = cpu.mem.alloc_zeroed(bytes.len() as u32 + 1);
    if p != 0 {
        cpu.mem.write_bytes(p, bytes);
    }
    p
}

/// The leading integer of `text`, as `atoi` reads it.
fn leading_int(text: &str) -> i32 {
    let t = text.trim_start();
    let (negative, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let value = digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0i32, |v, d| v.wrapping_mul(10).wrapping_add((d - b'0') as i32));
    if negative {
        value.wrapping_neg()
    } else {
        value
    }
}

/// The leading floating-point number of `text`, as `atof` reads it.
fn leading_float(text: &str) -> f64 {
    let t = text.trim_start();
    let b = t.as_bytes();
    let digits = |mut i: usize| {
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        i
    };
    let sign = |i: usize| i + matches!(b.get(i), Some(b'+' | b'-')) as usize;
    let mut end = digits(sign(0));
    if b.get(end) == Some(&b'.') {
        end = digits(end + 1);
    }
    if matches!(b.get(end), Some(b'e' | b'E' | b'd' | b'D')) {
        let start = sign(end + 1);
        let stop = digits(start);
        if stop > start {
            end = stop;
        }
    }
    t[..end].replace(['d', 'D'], "e").parse().unwrap_or(0.0)
}

/// `printf` over guest memory. `wide` selects the `w` variants, where `%s` and
/// `%c` take wide text.
pub(super) fn format(cpu: &mut GuestCpu, fmt_ptr: u32, args: u32, wide: bool) -> Vec<char> {
    let fmt: Vec<char> = if wide {
        read_wide(cpu, fmt_ptr).iter().map(|&w| char::from_u32(w as u32).unwrap_or('?')).collect()
    } else {
        read_guest_bytes(cpu, fmt_ptr).iter().map(|&b| b as char).collect()
    };
    let mut out: Vec<char> = Vec::new();
    let mut i = 0;
    let mut next = 0u32;
    let mut take = |cpu: &mut GuestCpu| {
        let v = cpu.mem.read_u32(args.wrapping_add(next * 4));
        next += 1;
        v
    };
    while i < fmt.len() {
        if fmt[i] != '%' {
            out.push(fmt[i]);
            i += 1;
            continue;
        }
        i += 1;
        let at = |i: usize| fmt.get(i).copied().unwrap_or('\0');
        if at(i) == '%' {
            out.push('%');
            i += 1;
            continue;
        }
        let (mut left, mut plus, mut space, mut alt, mut zero) = (false, false, false, false, false);
        loop {
            match at(i) {
                '-' => left = true,
                '+' => plus = true,
                ' ' => space = true,
                '#' => alt = true,
                '0' => zero = true,
                _ => break,
            }
            i += 1;
        }
        let mut width = 0usize;
        if at(i) == '*' {
            let w = take(cpu) as i32;
            left |= w < 0;
            width = w.unsigned_abs() as usize;
            i += 1;
        } else {
            while let Some(d) = at(i).to_digit(10) {
                width = width * 10 + d as usize;
                i += 1;
            }
        }
        let mut precision = None;
        if at(i) == '.' {
            i += 1;
            if at(i) == '*' {
                precision = usize::try_from(take(cpu) as i32).ok();
                i += 1;
            } else {
                let mut p = 0usize;
                while let Some(d) = at(i).to_digit(10) {
                    p = p * 10 + d as usize;
                    i += 1;
                }
                precision = Some(p);
            }
        }
        // Length modifiers: h/l/w pick the text width, I64/ll a 64-bit value.
        let (mut long64, mut force_wide) = (false, None);
        match (at(i), at(i + 1), at(i + 2)) {
            ('I', '6', '4') => {
                long64 = true;
                i += 3;
            }
            ('I', '3', '2') => i += 3,
            ('l', 'l', _) => {
                long64 = true;
                i += 2;
            }
            ('l' | 'w', _, _) => {
                force_wide = Some(true);
                i += 1;
            }
            ('h', _, _) => {
                force_wide = Some(false);
                i += 1;
            }
            ('L', _, _) => i += 1,
            _ => {}
        }
        let spec = at(i);
        i += 1;

        let (prefix, body): (&str, Vec<char>) = match spec {
            's' | 'S' => {
                let p = take(cpu);
                let is_wide = force_wide.unwrap_or((spec == 's') == wide);
                let mut text: Vec<char> = if p == 0 {
                    "(null)".chars().collect()
                } else if is_wide {
                    let units = read_wide(cpu, p);
                    units
                        .iter()
                        .map(|&w| if wide { char::from_u32(w as u32).unwrap_or('?') } else { narrow(w) as char })
                        .collect()
                } else {
                    let bytes = read_guest_bytes(cpu, p);
                    bytes
                        .iter()
                        .map(|&b| if wide { char::from_u32(widen(b) as u32).unwrap_or('?') } else { b as char })
                        .collect()
                };
                text.truncate(precision.unwrap_or(usize::MAX));
                zero = false;
                ("", text)
            }
            'c' | 'C' => {
                let v = take(cpu);
                let is_wide = force_wide.unwrap_or((spec == 'c') == wide);
                let c = match (is_wide, wide) {
                    (true, true) => char::from_u32(v & 0xFFFF).unwrap_or('?'),
                    (true, false) => narrow(v as u16) as char,
                    (false, true) => char::from_u32(widen(v as u8) as u32).unwrap_or('?'),
                    (false, false) => v as u8 as char,
                };
                zero = false;
                ("", vec![c])
            }
            'd' | 'i' | 'u' | 'x' | 'X' | 'o' => {
                let raw = if long64 {
                    let low = take(cpu) as u64;
                    low | (take(cpu) as u64) << 32
                } else {
                    let v = take(cpu);
                    if matches!(spec, 'd' | 'i') {
                        v as i32 as i64 as u64
                    } else {
                        v as u64
                    }
                };
                let signed = matches!(spec, 'd' | 'i');
                let negative = signed && (raw as i64) < 0;
                let value = if negative { (raw as i64).unsigned_abs() } else { raw };
                let mut digits = match spec {
                    'x' => format!("{value:x}"),
                    'X' => format!("{value:X}"),
                    'o' => format!("{value:o}"),
                    _ => format!("{value}"),
                };
                if let Some(p) = precision {
                    zero = false;
                    if p == 0 && value == 0 {
                        digits.clear();
                    }
                    while digits.len() < p {
                        digits.insert(0, '0');
                    }
                }
                let prefix = match spec {
                    _ if negative => "-",
                    'd' | 'i' if plus => "+",
                    'd' | 'i' if space => " ",
                    'x' if alt && value != 0 => "0x",
                    'X' if alt && value != 0 => "0X",
                    'o' if alt && value != 0 => "0",
                    _ => "",
                };
                (prefix, digits.chars().collect())
            }
            'p' => ("", format!("{:08X}", take(cpu)).chars().collect()),
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let low = take(cpu) as u64;
                let value = f64::from_bits(low | (take(cpu) as u64) << 32);
                let prefix = if value.is_sign_negative() && !value.is_nan() {
                    "-"
                } else if plus {
                    "+"
                } else if space {
                    " "
                } else {
                    ""
                };
                let text = float_body(value.abs(), spec, precision, alt);
                (prefix, text.chars().collect())
            }
            'n' => {
                let dst = take(cpu);
                cpu.mem.write_u32(dst, out.len() as u32);
                continue;
            }
            other => {
                out.push('%');
                out.push(other);
                continue;
            }
        };
        let pad = width.saturating_sub(prefix.len() + body.len());
        if !left && !zero {
            out.extend(std::iter::repeat(' ').take(pad));
        }
        out.extend(prefix.chars());
        if !left && zero {
            out.extend(std::iter::repeat('0').take(pad));
        }
        out.extend(body);
        if left {
            out.extend(std::iter::repeat(' ').take(pad));
        }
    }
    out
}

/// C's `%e` has a signed exponent of at least two digits (three under MSVC).
fn exponent_form(value: f64, precision: usize) -> String {
    let text = format!("{value:.precision$e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    format!("{mantissa}e{}{:03}", if exponent < 0 { '-' } else { '+' }, exponent.abs())
}

fn float_body(value: f64, spec: char, precision: Option<usize>, alt: bool) -> String {
    if !value.is_finite() {
        return if value.is_nan() { "1.#QNAN".into() } else { "1.#INF".into() };
    }
    let upper = spec.is_ascii_uppercase();
    let text = match spec.to_ascii_lowercase() {
        'f' => format!("{value:.*}", precision.unwrap_or(6)),
        'e' => exponent_form(value, precision.unwrap_or(6)),
        _ => {
            let p = precision.unwrap_or(6).max(1);
            let exp = if value == 0.0 {
                0
            } else {
                let rounded = format!("{value:.*e}", p - 1);
                rounded.split_once('e').and_then(|(_, e)| e.parse::<i32>().ok()).unwrap_or(0)
            };
            let mut s = if exp < -4 || exp >= p as i32 {
                exponent_form(value, p - 1)
            } else {
                format!("{value:.*}", (p as i32 - 1 - exp).max(0) as usize)
            };
            if !alt {
                let (mantissa, exponent) = match s.find('e') {
                    Some(at) => s.split_at(at),
                    None => (s.as_str(), ""),
                };
                if mantissa.contains('.') {
                    s = format!("{}{exponent}", mantissa.trim_end_matches('0').trim_end_matches('.'));
                }
            }
            s
        }
    };
    if upper {
        text.to_ascii_uppercase()
    } else {
        text
    }
}

fn multi_byte_to_wide(cpu: &mut GuestCpu, s: &mut ShimState) {
    let (page, src, len, dst, cap) = (arg(cpu, 0), arg(cpu, 2), arg(cpu, 3) as i32, arg(cpu, 4), arg(cpu, 5));
    let bytes = if len < 0 {
        let mut b = read_guest_bytes(cpu, src);
        b.push(0);
        b
    } else {
        (0..len as u32).map(|i| cpu.mem.read_u8(src.wrapping_add(i))).collect()
    };
    let units: Vec<u16> = if page == 65001 {
        String::from_utf8_lossy(&bytes).encode_utf16().collect()
    } else {
        bytes.iter().map(|&b| widen(b)).collect()
    };
    let result = if cap == 0 {
        units.len() as u32
    } else if units.len() > cap as usize {
        write_units(cpu, dst, &units[..cap as usize]);
        s.last_error = 122; // ERROR_INSUFFICIENT_BUFFER
        0
    } else {
        write_units(cpu, dst, &units);
        units.len() as u32
    };
    ret_stdcall(cpu, 6, result);
}

fn wide_to_multi_byte(cpu: &mut GuestCpu, s: &mut ShimState) {
    let (page, src, len, dst, cap) = (arg(cpu, 0), arg(cpu, 2), arg(cpu, 3) as i32, arg(cpu, 4), arg(cpu, 5));
    let units = if len < 0 {
        let mut u = read_wide(cpu, src);
        u.push(0);
        u
    } else {
        (0..len as u32).map(|i| cpu.mem.read_u16(src.wrapping_add(i * 2))).collect()
    };
    let bytes: Vec<u8> = if page == 65001 {
        String::from_utf16_lossy(&units).into_bytes()
    } else {
        units.iter().map(|&w| narrow(w)).collect()
    };
    let result = if cap == 0 {
        bytes.len() as u32
    } else if bytes.len() > cap as usize {
        cpu.mem.write_bytes(dst, &bytes[..cap as usize]);
        s.last_error = 122;
        0
    } else {
        cpu.mem.write_bytes(dst, &bytes);
        bytes.len() as u32
    };
    let used_default = arg(cpu, 7);
    if used_default != 0 {
        cpu.mem.write_u32(used_default, 0);
    }
    ret_stdcall(cpu, 8, result);
}

/// CT_CTYPE1 classification bits.
fn char_type(w: u16) -> u16 {
    let Some(c) = char::from_u32(w as u32) else { return 0 };
    let mut t = 0;
    for (bit, on) in [
        (0x001, c.is_uppercase()),
        (0x002, c.is_lowercase()),
        (0x004, c.is_ascii_digit()),
        (0x008, c.is_whitespace()),
        (0x010, c.is_ascii_punctuation()),
        (0x020, c.is_control()),
        (0x040, c == ' ' || c == '\t'),
        (0x080, c.is_ascii_hexdigit()),
        (0x100, c.is_alphabetic()),
    ] {
        if on {
            t |= bit;
        }
    }
    t
}

fn change_case(w: u16, flags: u32) -> u16 {
    let Some(c) = char::from_u32(w as u32) else { return w };
    let mapped = if flags & 0x100 != 0 {
        c.to_lowercase().next()
    } else if flags & 0x200 != 0 {
        c.to_uppercase().next()
    } else {
        None
    };
    mapped.and_then(|m| u16::try_from(m as u32).ok()).unwrap_or(w)
}

/// (virtual key | shift << 8) that types `c` on a US keyboard.
fn key_for_char(c: u8) -> u32 {
    const SHIFT: u32 = 0x100;
    match c {
        b'a'..=b'z' => (c - 32) as u32,
        b'A'..=b'Z' => SHIFT | c as u32,
        b'0'..=b'9' | b' ' => c as u32,
        8 | 9 | 13 | 27 => c as u32,
        _ => {
            const PLAIN: &[u8] = b";=,-./`[\\]'";
            const SHIFTED: &[u8] = b":+<_>?~{|}\"";
            const KEYS: [u32; 11] = [0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF, 0xC0, 0xDB, 0xDC, 0xDD, 0xDE];
            if let Some(i) = PLAIN.iter().position(|&p| p == c) {
                KEYS[i]
            } else if let Some(i) = SHIFTED.iter().position(|&p| p == c) {
                SHIFT | KEYS[i]
            } else if let Some(i) = b")!@#$%^&*(".iter().position(|&p| p == c) {
                SHIFT | (b'0' as u32 + i as u32)
            } else {
                0xFFFF_FFFF
            }
        }
    }
}

// ==================== Files ====================

#[derive(Clone, Copy, Default)]
struct Mode {
    create: bool,
    truncate: bool,
    exclusive: bool,
    append: bool,
}

/// Open or create a guest file; `Err` is the Win32 error code.
fn open_file(s: &mut ShimState, path: &str, mode: Mode) -> Result<u32, u32> {
    let name = guest_relative(path).ok_or(3u32)?;
    let found = resolve_guest_file(s, path);
    match &found {
        Some(_) if mode.exclusive => return Err(80), // ERROR_FILE_EXISTS
        None if !mode.create => return Err(2),
        _ => {}
    }
    let existed = found.is_some();
    let (data, host_path) = match found {
        Some((_, host)) if mode.truncate => (Vec::new().into(), host),
        Some(found) => found,
        None => (Vec::new().into(), None),
    };
    let host_path = host_path.or_else(|| save_path(s, &name));
    let pos = if mode.append { data.len() } else { 0 };
    let handle = s.next_handle;
    s.next_handle += 1;
    s.open_files.insert(
        handle,
        OpenGuestFile { data, pos, host_path, name: name.to_ascii_lowercase(), dirty: mode.truncate || !existed },
    );
    Ok(handle)
}

fn read_into(cpu: &mut GuestCpu, s: &mut ShimState, handle: u32, dst: u32, len: usize) -> Option<usize> {
    let f = s.open_files.get_mut(&handle)?;
    let n = len.min(f.data.len().saturating_sub(f.pos));
    if n > 0 {
        cpu.mem.write_bytes(dst, &f.data[f.pos..f.pos + n]);
        f.pos += n;
    }
    Some(n)
}

fn guest_bytes(cpu: &mut GuestCpu, src: u32, len: usize) -> Vec<u8> {
    match cpu.mem.bytes(src, len) {
        Some(b) => b.to_vec(),
        None => (0..len).map(|i| cpu.mem.read_u8(src.wrapping_add(i as u32))).collect(),
    }
}

fn create_file(cpu: &mut GuestCpu, s: &mut ShimState) {
    let name = {
        let p = arg(cpu, 0);
        read_guest_cstr(cpu, p)
    };
    let mode = match arg(cpu, 4) {
        1 => Mode { create: true, exclusive: true, ..Mode::default() },
        2 => Mode { create: true, truncate: true, ..Mode::default() },
        4 => Mode { create: true, ..Mode::default() },
        5 => Mode { truncate: true, ..Mode::default() },
        _ => Mode::default(),
    };
    let result = match open_file(s, &name, mode) {
        Ok(h) => h,
        Err(code) => {
            s.last_error = code;
            0xFFFF_FFFF
        }
    };
    ret_stdcall(cpu, 7, result);
}

fn copy_file(cpu: &mut GuestCpu, s: &mut ShimState) -> u32 {
    let (from, to) = (arg(cpu, 0), arg(cpu, 1));
    let (from, to) = (read_guest_cstr(cpu, from), read_guest_cstr(cpu, to));
    let Some((data, _)) = resolve_guest_file(s, &from) else {
        s.last_error = 2;
        return 0;
    };
    let data = data.to_vec();
    match open_file(s, &to, Mode { create: true, truncate: true, ..Mode::default() }) {
        Ok(h) => {
            let Some(mut f) = s.open_files.remove(&h) else { return 0 };
            f.data = data.into();
            super::persist(s, f) as u32
        }
        Err(code) => {
            s.last_error = code;
            0
        }
    }
}

fn delete_file(cpu: &mut GuestCpu, s: &mut ShimState) -> u32 {
    let p = arg(cpu, 0);
    let path = read_guest_cstr(cpu, p);
    let in_memory = guest_relative(&path)
        .and_then(|n| s.crt.overlay.remove(&n.to_ascii_lowercase()))
        .is_some();
    let on_disk = save_path(s, &path).is_some_and(|p| std::fs::remove_file(p).is_ok());
    if !(in_memory || on_disk) {
        s.last_error = 2;
    }
    (in_memory || on_disk) as u32
}

// ==================== Time ====================

const EPOCH_OFFSET: u64 = 116_444_736_000_000_000; // 1601 -> 1970 in 100 ns

fn filetime(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| (d.as_nanos() / 100) as u64) + EPOCH_OFFSET
}

#[cfg(unix)]
fn zone_offset(unix_seconds: i64) -> i64 {
    #[repr(C)]
    struct Tm {
        fields: [i32; 9],
        gmtoff: std::ffi::c_long,
        zone: *const u8,
    }
    extern "C" {
        fn localtime_r(time: *const std::ffi::c_long, out: *mut Tm) -> *mut Tm;
    }
    let time = unix_seconds as std::ffi::c_long;
    let mut tm = Tm { fields: [0; 9], gmtoff: 0, zone: std::ptr::null() };
    // SAFETY: both pointers are valid for the duration of the call.
    if unsafe { localtime_r(&time, &mut tm) }.is_null() {
        0
    } else {
        tm.gmtoff as i64
    }
}

#[cfg(not(unix))]
fn zone_offset(_unix_seconds: i64) -> i64 {
    0
}

fn local(ft: u64) -> u64 {
    let seconds = (ft.saturating_sub(EPOCH_OFFSET) / 10_000_000) as i64;
    ft.saturating_add_signed(zone_offset(seconds) * 10_000_000)
}

/// SYSTEMTIME: year, month, weekday, day, hour, minute, second, millisecond.
fn system_time(ft: u64) -> [u16; 8] {
    let ms = ft / 10_000;
    let days = (ms / 86_400_000) as i64 - 134_774; // since 1970-01-01
    let in_day = ms % 86_400_000;
    // Civil-from-days (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + (month <= 2) as i64;
    [
        year as u16,
        month as u16,
        (days + 4).rem_euclid(7) as u16,
        day as u16,
        (in_day / 3_600_000) as u16,
        (in_day / 60_000 % 60) as u16,
        (in_day / 1000 % 60) as u16,
        (in_day % 1000) as u16,
    ]
}

fn write_system_time(cpu: &mut GuestCpu, dst: u32, ft: u64) {
    if dst != 0 {
        write_units(cpu, dst, &system_time(ft));
    }
}

/// GetDateFormatA / GetTimeFormatA with the default (en-US) pictures.
fn format_time(cpu: &mut GuestCpu, date: bool) {
    let (source, dst, cap) = (arg(cpu, 2), arg(cpu, 4), arg(cpu, 5) as usize);
    let t = if source == 0 {
        system_time(local(filetime(SystemTime::now())))
    } else {
        std::array::from_fn(|i| cpu.mem.read_u16(source + 2 * i as u32))
    };
    let text = if date {
        format!("{}/{}/{}", t[1], t[3], t[0])
    } else {
        let hour = match t[4] % 12 {
            0 => 12,
            h => h,
        };
        format!("{hour}:{:02}:{:02} {}", t[5], t[6], if t[4] < 12 { "AM" } else { "PM" })
    };
    if cap > 0 {
        write_guest_cstr(cpu, dst, cap, &text);
    }
    ret_stdcall(cpu, 6, text.len() as u32 + 1);
}

// ==================== Registry ====================

fn registry_file(s: &ShimState) -> std::path::PathBuf {
    s.save_root.join("registry.bin")
}

fn registry(s: &mut ShimState) -> &mut BTreeMap<String, (u32, Vec<u8>)> {
    let path = registry_file(s);
    s.crt.registry.get_or_insert_with(|| {
        let data = std::fs::read(path).unwrap_or_default();
        let mut at = 0;
        let mut next = |n: usize| {
            let part = data.get(at..at + n)?.to_vec();
            at += n;
            Some(part)
        };
        let mut map = BTreeMap::new();
        let mut entry = || -> Option<()> {
            let number = |b: Vec<u8>| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            let key_len = number(next(4)?) as usize;
            let key = String::from_utf8(next(key_len)?).ok()?;
            let kind = number(next(4)?);
            let len = number(next(4)?) as usize;
            map.insert(key, (kind, next(len)?));
            Some(())
        };
        while entry().is_some() {}
        map
    })
}

fn save_registry(s: &mut ShimState) {
    let mut out = Vec::new();
    for (key, (kind, data)) in registry(s) {
        out.extend((key.len() as u32).to_le_bytes());
        out.extend(key.as_bytes());
        out.extend(kind.to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    let path = registry_file(s);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, out);
}

fn open_key(cpu: &mut GuestCpu, s: &mut ShimState, out: u32) {
    let (parent, sub) = (arg(cpu, 0), arg(cpu, 1));
    let sub = read_guest_cstr(cpu, sub).to_ascii_lowercase();
    let base = s.crt.reg_keys.get(&parent).cloned().unwrap_or_else(|| format!("{parent:08x}"));
    s.crt.reg_next += 4;
    let handle = 0x4000 + s.crt.reg_next;
    s.crt.reg_keys.insert(handle, format!("{base}\\{sub}"));
    if out != 0 {
        cpu.mem.write_u32(out, handle);
    }
}

fn value_name(cpu: &mut GuestCpu, s: &ShimState) -> String {
    let (key, name) = (arg(cpu, 0), arg(cpu, 1));
    let name = read_guest_cstr(cpu, name).to_ascii_lowercase();
    format!("{}\\{name}", s.crt.reg_keys.get(&key).map_or("", String::as_str))
}

fn query_value(cpu: &mut GuestCpu, s: &mut ShimState) -> u32 {
    let name = value_name(cpu, s);
    let (kind_out, dst, size) = (arg(cpu, 3), arg(cpu, 4), arg(cpu, 5));
    let Some((kind, data)) = registry(s).get(&name).cloned() else {
        crate::log_line(&format!("REG query {name} -> missing"));
        return 2;
    };
    crate::log_line(&format!("REG query {name} -> kind={kind} len={}", data.len()));
    if kind_out != 0 {
        cpu.mem.write_u32(kind_out, kind);
    }
    if size == 0 {
        return 0;
    }
    let room = cpu.mem.read_u32(size) as usize;
    cpu.mem.write_u32(size, data.len() as u32);
    if dst == 0 {
        0
    } else if room < data.len() {
        234 // ERROR_MORE_DATA
    } else {
        cpu.mem.write_bytes(dst, &data);
        0
    }
}

// ==================== mmio ====================

fn mmio_descend(cpu: &mut GuestCpu, s: &mut ShimState) -> u32 {
    let (handle, chunk, parent, flags) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2), arg(cpu, 3));
    let riff = u32::from_le_bytes(*b"RIFF");
    let list = u32::from_le_bytes(*b"LIST");
    let (want_id, want_type) = match flags & 0x70 {
        0x10 => (Some(cpu.mem.read_u32(chunk)), None),
        0x20 => (Some(riff), Some(cpu.mem.read_u32(chunk + 8))),
        0x40 => (Some(list), Some(cpu.mem.read_u32(chunk + 8))),
        _ => (None, None),
    };
    let parent_end = (parent != 0).then(|| (cpu.mem.read_u32(parent + 12) + cpu.mem.read_u32(parent + 4)) as usize);
    let Some(f) = s.open_files.get_mut(&handle) else { return 265 };
    let end = parent_end.unwrap_or(f.data.len()).min(f.data.len());
    let word = |at: usize, data: &[u8]| data.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut at = f.pos;
    while at + 8 <= end {
        let (Some(id), Some(size)) = (word(at, &f.data), word(at + 4, &f.data)) else { break };
        let container = id == riff || id == list;
        let kind = if container { word(at + 8, &f.data).unwrap_or(0) } else { 0 };
        if want_id.map_or(true, |w| w == id) && want_type.map_or(true, |w| w == kind) {
            f.pos = at + if container { 12 } else { 8 };
            for (i, v) in [id, size, kind, at as u32 + 8, 0].into_iter().enumerate() {
                cpu.mem.write_u32(chunk + 4 * i as u32, v);
            }
            return 0;
        }
        at += 8 + size as usize + (size as usize & 1);
    }
    265 // MMIOERR_CHUNKNOTFOUND
}

// ==================== Dispatch ====================

/// Handle an import implemented here; false if it belongs elsewhere.
pub(super) fn dispatch(cpu: &mut GuestCpu, s: &mut ShimState, dll: &str, name: &str) -> bool {
    match dll {
        "MSVCR71.dll" => msvcr(cpu, s, name),
        "KERNEL32.dll" => kernel(cpu, s, name),
        "USER32.dll" => user(cpu, s, name),
        "ADVAPI32.dll" => advapi(cpu, s, name),
        "WINMM.dll" => winmm(cpu, s, name),
        "OLEAUT32.dll" => oleaut(cpu, name),
        "ole32.dll" if name == "CoCreateGuid" => {
            let out = arg(cpu, 0);
            let mut x = filetime(SystemTime::now()) | 1;
            for i in 0..4 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                cpu.mem.write_u32(out + 4 * i, x as u32);
            }
            ret_stdcall(cpu, 1, 0);
            true
        }
        _ => false,
    }
}

fn msvcr(cpu: &mut GuestCpu, s: &mut ShimState, name: &str) -> bool {
    match name {
        "rand" => {
            let seed = s.crt.seeds.entry(s.threads.current_id()).or_insert(1);
            *seed = seed.wrapping_mul(214_013).wrapping_add(2_531_011);
            let value = (*seed >> 16) & 0x7FFF;
            ret_cdecl(cpu, value);
        }
        "srand" => {
            let seed = arg(cpu, 0);
            s.crt.seeds.insert(s.threads.current_id(), seed);
            ret_cdecl(cpu, 0);
        }
        "atoi" => {
            let p = arg(cpu, 0);
            let v = leading_int(&read_guest_cstr(cpu, p));
            ret_cdecl(cpu, v as u32);
        }
        "_wtoi" => {
            let p = arg(cpu, 0);
            let text: String = read_wide(cpu, p).iter().map(|&w| narrow(w) as char).collect();
            ret_cdecl(cpu, leading_int(&text) as u32);
        }
        "atof" => {
            let p = arg(cpu, 0);
            let v = leading_float(&read_guest_cstr(cpu, p));
            cpu.fpu_push(v);
            ret_cdecl(cpu, 0);
        }
        "sprintf" | "vsprintf" => {
            let (dst, fmt) = (arg(cpu, 0), arg(cpu, 1));
            let args = if name == "vsprintf" { arg(cpu, 2) } else { cpu.esp.wrapping_add(12) };
            let mut bytes: Vec<u8> = format(cpu, fmt, args, false).iter().map(|&c| c as u8).collect();
            let n = bytes.len();
            bytes.push(0);
            cpu.mem.write_bytes(dst, &bytes);
            ret_cdecl(cpu, n as u32);
        }
        "_snprintf" | "_vsnprintf" => {
            let (dst, cap, fmt) = (arg(cpu, 0), arg(cpu, 1) as usize, arg(cpu, 2));
            let args = if name == "_vsnprintf" { arg(cpu, 3) } else { cpu.esp.wrapping_add(16) };
            let mut bytes: Vec<u8> = format(cpu, fmt, args, false).iter().map(|&c| c as u8).collect();
            let n = bytes.len();
            if n < cap {
                bytes.push(0);
            }
            bytes.truncate(cap);
            cpu.mem.write_bytes(dst, &bytes);
            ret_cdecl(cpu, if n > cap { u32::MAX } else { n as u32 });
        }
        "swprintf" | "vswprintf" => {
            let (dst, fmt) = (arg(cpu, 0), arg(cpu, 1));
            let args = if name == "vswprintf" { arg(cpu, 2) } else { cpu.esp.wrapping_add(12) };
            let text: String = format(cpu, fmt, args, true).into_iter().collect();
            let mut units: Vec<u16> = text.encode_utf16().collect();
            let n = units.len();
            units.push(0);
            write_units(cpu, dst, &units);
            ret_cdecl(cpu, n as u32);
        }
        "memcpy" | "memmove" => {
            let (dst, src, len) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2) as usize);
            if len > 0 && len <= 0x1000_0000 {
                let data = guest_bytes(cpu, src, len);
                cpu.mem.write_bytes(dst, &data);
            }
            ret_cdecl(cpu, dst);
        }
        "memset" => {
            let (dst, value, len) = (arg(cpu, 0), arg(cpu, 1) as u8, arg(cpu, 2) as usize);
            if len > 0 && len <= 0x1000_0000 {
                cpu.mem.write_bytes(dst, &vec![value; len]);
            }
            ret_cdecl(cpu, dst);
        }
        "strstr" => {
            let (hay, needle) = (arg(cpu, 0), arg(cpu, 1));
            let (h, n) = (read_guest_bytes(cpu, hay), read_guest_bytes(cpu, needle));
            let found = if n.is_empty() {
                Some(0)
            } else {
                h.windows(n.len()).position(|w| w == n)
            };
            ret_cdecl(cpu, found.map_or(0, |at| hay + at as u32));
        }
        "_strdup" => {
            let p = arg(cpu, 0);
            let bytes = read_guest_bytes(cpu, p);
            let copy = alloc_bytes(cpu, &bytes);
            ret_cdecl(cpu, copy);
        }
        "_itoa" => {
            let (value, dst, radix) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2).clamp(2, 36));
            let negative = radix == 10 && (value as i32) < 0;
            let mut v = if negative { (value as i32).unsigned_abs() } else { value };
            let mut text = Vec::new();
            loop {
                text.extend(char::from_digit(v % radix, radix));
                v /= radix;
                if v == 0 {
                    break;
                }
            }
            if negative {
                text.push('-');
            }
            let text: String = text.into_iter().rev().collect();
            write_guest_cstr(cpu, dst, 40, &text);
            ret_cdecl(cpu, dst);
        }
        "fopen" => {
            let (path, mode) = (arg(cpu, 0), arg(cpu, 1));
            let (path, mode) = (read_guest_cstr(cpu, path), read_guest_cstr(cpu, mode));
            let m = match mode.chars().next() {
                Some('w') => Mode { create: true, truncate: true, ..Mode::default() },
                Some('a') => Mode { create: true, append: true, ..Mode::default() },
                _ => Mode::default(),
            };
            let h = open_file(s, &path, m).unwrap_or(0);
            ret_cdecl(cpu, h);
        }
        "tmpfile" => {
            s.crt.temp_files += 1;
            let path = format!("tmpfile{}.tmp", s.crt.temp_files);
            let h = open_file(s, &path, Mode { create: true, truncate: true, ..Mode::default() }).unwrap_or(0);
            ret_cdecl(cpu, h);
        }
        "_open" => {
            let (path, flags) = (arg(cpu, 0), arg(cpu, 1));
            let path = read_guest_cstr(cpu, path);
            let m = Mode {
                create: flags & 0x100 != 0,
                truncate: flags & 0x200 != 0,
                exclusive: flags & 0x400 != 0,
                append: flags & 0x8 != 0,
            };
            let h = open_file(s, &path, m).unwrap_or(u32::MAX);
            ret_cdecl(cpu, h);
        }
        "_write" => {
            let (h, src, len) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2));
            let written = write_file(cpu, s, h, src, len as usize);
            ret_cdecl(cpu, if written { len } else { u32::MAX });
        }
        "_close" => {
            let h = arg(cpu, 0);
            let ok = s.open_files.remove(&h).is_some_and(|f| super::persist(s, f));
            ret_cdecl(cpu, if ok { 0 } else { u32::MAX });
        }
        "fread" => {
            let (dst, size, count, h) = (arg(cpu, 0), arg(cpu, 1) as usize, arg(cpu, 2) as usize, arg(cpu, 3));
            let n = read_into(cpu, s, h, dst, size.saturating_mul(count)).unwrap_or(0);
            ret_cdecl(cpu, n.checked_div(size).unwrap_or(0) as u32);
        }
        "fwrite" => {
            let (src, size, count, h) = (arg(cpu, 0), arg(cpu, 1) as usize, arg(cpu, 2), arg(cpu, 3));
            let ok = write_file(cpu, s, h, src, size.saturating_mul(count as usize));
            ret_cdecl(cpu, if ok { count } else { 0 });
        }
        // std::exception, laid out as {vtable, what, owns-what}.
        "??0exception@@QAE@XZ" => {
            let this = cpu.ecx;
            cpu.mem.write_bytes(this, &[0; 12]);
            ret_cdecl(cpu, this);
        }
        "??0exception@@QAE@ABV0@@Z" => {
            let (this, other) = (cpu.ecx, arg(cpu, 0));
            let copy = guest_bytes(cpu, other, 12);
            cpu.mem.write_bytes(this, &copy);
            ret_stdcall(cpu, 1, this);
        }
        "_CxxThrowException" => {
            let (object, info) = (arg(cpu, 0), arg(cpu, 1));
            crate::log_line(&format!("guest threw a C++ exception (object {object:#x}, type {info:#x})"));
            ret_stdcall(cpu, 2, 0);
        }
        "_purecall" | "__security_error_handler" | "?terminate@@YAXXZ" | "longjmp" => {
            crate::log_line(&format!("guest runtime failure: {name} called from {:#x}", arg_return(cpu)));
            cpu.exit_code = 3;
            cpu.halted = true;
            ret_cdecl(cpu, 0);
        }
        _ => return false,
    }
    true
}

fn arg_return(cpu: &mut GuestCpu) -> u32 {
    cpu.mem.read_u32(cpu.esp)
}

fn write_file(cpu: &mut GuestCpu, s: &mut ShimState, handle: u32, src: u32, len: usize) -> bool {
    let bytes = guest_bytes(cpu, src, len);
    let Some(f) = s.open_files.get_mut(&handle) else { return false };
    let end = f.pos + bytes.len();
    let data = f.data.owned_mut();
    if end > data.len() {
        data.resize(end, 0);
    }
    data[f.pos..end].copy_from_slice(&bytes);
    f.pos = end;
    f.dirty = true;
    true
}

fn kernel(cpu: &mut GuestCpu, s: &mut ShimState, name: &str) -> bool {
    match name {
        "MultiByteToWideChar" => multi_byte_to_wide(cpu, s),
        "WideCharToMultiByte" => wide_to_multi_byte(cpu, s),
        "GetStringTypeW" | "GetStringTypeA" => {
            // The A variant has a leading locale argument.
            let first = (name == "GetStringTypeA") as u32;
            let (kind, src, len, out) = (arg(cpu, first), arg(cpu, first + 1), arg(cpu, first + 2) as i32, arg(cpu, first + 3));
            let units: Vec<u16> = match (name, len < 0) {
                ("GetStringTypeW", true) => read_wide(cpu, src),
                ("GetStringTypeW", false) => (0..len as u32).map(|i| cpu.mem.read_u16(src + 2 * i)).collect(),
                (_, true) => read_guest_bytes(cpu, src).into_iter().map(widen).collect(),
                (_, false) => (0..len as u32).map(|i| widen(cpu.mem.read_u8(src + i))).collect(),
            };
            let types: Vec<u16> = units.iter().map(|&w| if kind == 1 { char_type(w) } else { 0 }).collect();
            write_units(cpu, out, &types);
            ret_stdcall(cpu, first + 4, 1);
        }
        "LCMapStringW" | "LCMapStringA" => {
            let wide = name == "LCMapStringW";
            let (flags, src, len, dst, cap) = (arg(cpu, 1), arg(cpu, 2), arg(cpu, 3) as i32, arg(cpu, 4), arg(cpu, 5));
            let mut units: Vec<u16> = match (wide, len < 0) {
                (true, true) => read_wide(cpu, src),
                (true, false) => (0..len as u32).map(|i| cpu.mem.read_u16(src + 2 * i)).collect(),
                (false, true) => read_guest_bytes(cpu, src).into_iter().map(widen).collect(),
                (false, false) => (0..len as u32).map(|i| widen(cpu.mem.read_u8(src + i))).collect(),
            };
            if len < 0 {
                units.push(0);
            }
            let mapped: Vec<u16> = units.iter().map(|&w| change_case(w, flags)).collect();
            let result = if cap == 0 {
                mapped.len() as u32
            } else {
                let n = mapped.len().min(cap as usize);
                if wide {
                    write_units(cpu, dst, &mapped[..n]);
                } else {
                    let bytes: Vec<u8> = mapped[..n].iter().map(|&w| narrow(w)).collect();
                    cpu.mem.write_bytes(dst, &bytes);
                }
                n as u32
            };
            ret_stdcall(cpu, 6, result);
        }
        "CreateFileA" => create_file(cpu, s),
        "ReadFile" => {
            let (h, dst, len, out) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2) as usize, arg(cpu, 3));
            let read = read_into(cpu, s, h, dst, len);
            if out != 0 {
                cpu.mem.write_u32(out, read.unwrap_or(0) as u32);
            }
            ret_stdcall(cpu, 5, read.is_some() as u32);
        }
        "WriteFile" => {
            let (h, src, len, out) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2), arg(cpu, 3));
            // Handles that are not files (the standard streams) swallow output.
            write_file(cpu, s, h, src, len as usize);
            if out != 0 {
                cpu.mem.write_u32(out, len);
            }
            ret_stdcall(cpu, 5, 1);
        }
        "SetEndOfFile" => {
            let h = arg(cpu, 0);
            let ok = s.open_files.get_mut(&h).map(|f| {
                let pos = f.pos;
                f.data.owned_mut().resize(pos, 0);
                f.dirty = true;
            });
            ret_stdcall(cpu, 1, ok.is_some() as u32);
        }
        "DeleteFileA" => {
            let r = delete_file(cpu, s);
            ret_stdcall(cpu, 1, r);
        }
        "CopyFileA" => {
            let fail_if_exists = arg(cpu, 2) != 0;
            let to = arg(cpu, 1);
            let to = read_guest_cstr(cpu, to);
            let r = if fail_if_exists && resolve_guest_file(s, &to).is_some() {
                s.last_error = 80;
                0
            } else {
                copy_file(cpu, s)
            };
            ret_stdcall(cpu, 3, r);
        }
        "CopyFileExA" => {
            let r = copy_file(cpu, s);
            ret_stdcall(cpu, 6, r);
        }
        "GetTempFileNameA" => {
            let (dir, prefix, unique, out) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2), arg(cpu, 3));
            let (dir, prefix) = (read_guest_cstr(cpu, dir), read_guest_cstr(cpu, prefix));
            s.crt.temp_files += 1;
            let n = if unique != 0 { unique } else { s.crt.temp_files };
            let path = format!("{}\\{prefix}{n:04X}.tmp", dir.trim_end_matches(['\\', '/']));
            write_guest_cstr(cpu, out, 260, &path);
            ret_stdcall(cpu, 4, n);
        }
        "GetFullPathNameA" => {
            let (name_p, cap, dst, file_part) = (arg(cpu, 0), arg(cpu, 1) as usize, arg(cpu, 2), arg(cpu, 3));
            let name = read_guest_cstr(cpu, name_p);
            let full = if name.get(1..2) == Some(":") {
                name
            } else {
                format!("C:\\Pirates\\{}", name.trim_start_matches(['.', '\\', '/']))
            };
            let n = write_guest_cstr(cpu, dst, cap, &full);
            if file_part != 0 {
                let at = full.rfind(['\\', '/']).map_or(0, |i| full[..=i].chars().count());
                cpu.mem.write_u32(file_part, dst + at as u32);
            }
            ret_stdcall(cpu, 4, n);
        }
        "GetLocalTime" | "GetSystemTime" => {
            let mut ft = filetime(SystemTime::now());
            if name == "GetLocalTime" {
                ft = local(ft);
            }
            let out = arg(cpu, 0);
            write_system_time(cpu, out, ft);
            ret_stdcall(cpu, 1, 0);
        }
        "GetSystemTimeAsFileTime" => {
            let out = arg(cpu, 0);
            cpu.mem.write_u64(out, filetime(SystemTime::now()));
            ret_stdcall(cpu, 1, 0);
        }
        "GetFileTime" => {
            let h = arg(cpu, 0);
            let modified = s
                .open_files
                .get(&h)
                .and_then(|f| f.host_path.as_ref())
                .and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
                .map_or(filetime(UNIX_EPOCH), filetime);
            for i in 1..4 {
                let out = arg(cpu, i);
                if out != 0 {
                    cpu.mem.write_u64(out, modified);
                }
            }
            ret_stdcall(cpu, 4, 1);
        }
        "FileTimeToLocalFileTime" => {
            let (src, dst) = (arg(cpu, 0), arg(cpu, 1));
            let ft = cpu.mem.read_u64(src);
            cpu.mem.write_u64(dst, local(ft));
            ret_stdcall(cpu, 2, 1);
        }
        "FileTimeToSystemTime" => {
            let (src, dst) = (arg(cpu, 0), arg(cpu, 1));
            let ft = cpu.mem.read_u64(src);
            write_system_time(cpu, dst, ft);
            ret_stdcall(cpu, 2, 1);
        }
        "CompareFileTime" => {
            let (a, b) = (arg(cpu, 0), arg(cpu, 1));
            let order = cpu.mem.read_u64(a).cmp(&cpu.mem.read_u64(b));
            ret_stdcall(cpu, 2, order as i32 as u32);
        }
        "GetDateFormatA" => format_time(cpu, true),
        "GetTimeFormatA" => format_time(cpu, false),
        "VirtualAlloc" => {
            let (addr, size) = (arg(cpu, 0), arg(cpu, 1));
            let result = if addr != 0 {
                // Committing pages of a region reserved earlier.
                let inside = s.crt.regions.range(..=addr).next_back().is_some_and(|(&base, &(_, len))| addr - base < len.max(1));
                if inside {
                    addr & !0xFFF
                } else {
                    0
                }
            } else {
                let block = cpu.mem.alloc_zeroed(size.saturating_add(0x10000));
                if block == 0 {
                    0
                } else {
                    let aligned = (block + 0xFFFF) & !0xFFFF;
                    s.crt.regions.insert(aligned, (block, size));
                    aligned
                }
            };
            ret_stdcall(cpu, 4, result);
        }
        "VirtualFree" => {
            let (addr, size, kind) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2));
            if kind & 0x8000 != 0 {
                if let Some((block, _)) = s.crt.regions.remove(&addr) {
                    cpu.mem.free(block);
                }
            } else {
                // Decommitted pages read back as zero when committed again.
                let whole = s.crt.regions.get(&addr).map(|r| r.1);
                let len = if size == 0 { whole.unwrap_or(0) } else { size };
                cpu.mem.write_bytes(addr, &vec![0; len as usize]);
            }
            ret_stdcall(cpu, 3, 1);
        }
        _ => return false,
    }
    true
}

fn user(cpu: &mut GuestCpu, _s: &mut ShimState, name: &str) -> bool {
    match name {
        "VkKeyScanA" => {
            let c = arg(cpu, 0) as u8;
            ret_stdcall(cpu, 1, key_for_char(c));
        }
        "MessageBoxA" => {
            let (text, caption) = (arg(cpu, 1), arg(cpu, 2));
            let (text, caption) = (read_guest_cstr(cpu, text), read_guest_cstr(cpu, caption));
            crate::log_line(&format!("game message box \"{caption}\": {text}"));
            let kind = arg(cpu, 3) & 0xF;
            // OK for plain boxes, otherwise the affirmative button.
            ret_stdcall(cpu, 4, if kind >= 3 { 6 } else { 1 });
        }
        "wsprintfA" => {
            let (dst, fmt) = (arg(cpu, 0), arg(cpu, 1));
            let args = cpu.esp.wrapping_add(12);
            let mut bytes: Vec<u8> = format(cpu, fmt, args, false).iter().map(|&c| c as u8).collect();
            bytes.truncate(1023);
            let n = bytes.len();
            bytes.push(0);
            cpu.mem.write_bytes(dst, &bytes);
            ret_cdecl(cpu, n as u32);
        }
        _ => return false,
    }
    true
}

fn advapi(cpu: &mut GuestCpu, s: &mut ShimState, name: &str) -> bool {
    match name {
        "RegOpenKeyA" => {
            let out = arg(cpu, 2);
            open_key(cpu, s, out);
            ret_stdcall(cpu, 3, 0);
        }
        "RegOpenKeyExA" => {
            let out = arg(cpu, 4);
            open_key(cpu, s, out);
            ret_stdcall(cpu, 5, 0);
        }
        "RegCreateKeyExA" => {
            let (out, disposition) = (arg(cpu, 7), arg(cpu, 8));
            open_key(cpu, s, out);
            if disposition != 0 {
                cpu.mem.write_u32(disposition, 1);
            }
            ret_stdcall(cpu, 9, 0);
        }
        "RegQueryValueExA" => {
            let r = query_value(cpu, s);
            ret_stdcall(cpu, 6, r);
        }
        "RegSetValueExA" => {
            let key = value_name(cpu, s);
            let (kind, src, len) = (arg(cpu, 3), arg(cpu, 4), arg(cpu, 5) as usize);
            let data = guest_bytes(cpu, src, len.min(0x10000));
            registry(s).insert(key, (kind, data));
            save_registry(s);
            ret_stdcall(cpu, 6, 0);
        }
        "RegCloseKey" => {
            let h = arg(cpu, 0);
            s.crt.reg_keys.remove(&h);
            ret_stdcall(cpu, 1, 0);
        }
        _ => return false,
    }
    true
}

fn winmm(cpu: &mut GuestCpu, s: &mut ShimState, name: &str) -> bool {
    match name {
        "mmioOpenA" => {
            let p = arg(cpu, 0);
            let path = read_guest_cstr(cpu, p);
            let h = open_file(s, &path, Mode::default()).unwrap_or(0);
            ret_stdcall(cpu, 3, h);
        }
        "mmioClose" => {
            let h = arg(cpu, 0);
            s.open_files.remove(&h);
            ret_stdcall(cpu, 2, 0);
        }
        "mmioRead" => {
            let (h, dst, len) = (arg(cpu, 0), arg(cpu, 1), arg(cpu, 2));
            let n = read_into(cpu, s, h, dst, len as usize).map_or(u32::MAX, |n| n as u32);
            ret_stdcall(cpu, 3, n);
        }
        "mmioSeek" => {
            let (h, offset, origin) = (arg(cpu, 0), arg(cpu, 1) as i32 as i64, arg(cpu, 2));
            let pos = s.open_files.get_mut(&h).map_or(u32::MAX, |f| {
                let base = match origin {
                    1 => f.pos as i64,
                    2 => f.data.len() as i64,
                    _ => 0,
                };
                f.pos = (base + offset).max(0) as usize;
                f.pos as u32
            });
            ret_stdcall(cpu, 3, pos);
        }
        "mmioDescend" => {
            let r = mmio_descend(cpu, s);
            ret_stdcall(cpu, 4, r);
        }
        "mmioStringToFOURCCA" => {
            let (p, flags) = (arg(cpu, 0), arg(cpu, 1));
            let mut text = read_guest_bytes(cpu, p);
            text.resize(4, b' ');
            if flags & 0x10 != 0 {
                text.make_ascii_uppercase();
            }
            ret_stdcall(cpu, 2, u32::from_le_bytes([text[0], text[1], text[2], text[3]]));
        }
        _ => return false,
    }
    true
}

/// SysStringLen, VariantInit and VariantClear, imported by ordinal.
fn oleaut(cpu: &mut GuestCpu, name: &str) -> bool {
    let p = arg(cpu, 0);
    let result = match name {
        "ord_7" if p == 0 => 0,
        "ord_7" => cpu.mem.read_u32(p - 4) / 2,
        "ord_8" | "ord_9" => {
            cpu.mem.write_bytes(p, &[0; 16]);
            0
        }
        _ => return false,
    };
    ret_stdcall(cpu, 1, result);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_stop_at_the_first_wrong_character() {
        assert_eq!(leading_int("  -12abc"), -12);
        assert_eq!(leading_int("x1"), 0);
        assert_eq!(leading_float(" 1.5f"), 1.5);
        assert_eq!(leading_float("-2e3;"), -2000.0);
        assert_eq!(leading_float("7e"), 7.0);
    }

    #[test]
    fn floats_print_like_msvc() {
        assert_eq!(float_body(0.0001, 'g', None, false), "0.0001");
        assert_eq!(float_body(100.0, 'g', None, false), "100");
        assert_eq!(float_body(1234567.0, 'g', None, false), "1.23457e+006");
        assert_eq!(float_body(2.5, 'f', Some(1), false), "2.5");
    }

    #[test]
    fn dates_come_out_of_filetimes() {
        // 2004-11-01 00:00:00 UTC, a Monday.
        let t = system_time(EPOCH_OFFSET + 1_099_267_200 * 10_000_000);
        assert_eq!(&t[..4], &[2004, 11, 1, 1]);
    }

    #[test]
    fn code_page_round_trips() {
        for b in 0..=255u8 {
            assert_eq!(narrow(widen(b)), b);
        }
    }
}
