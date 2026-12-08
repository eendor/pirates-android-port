use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub struct WinMsg {
    pub hwnd: u32,
    pub msg: u32,
    pub wparam: u32,
    pub lparam: u32,
    pub time: u32,
    pub pt_x: i32,
    pub pt_y: i32,
}

const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_CHAR: u32 = 0x0102;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;

/// PC keyboard scan code (set 1) for each virtual key the port can send. Games
/// read it from the key message, so a message without one is easily ignored.
const SCAN_CODES: [(u8, u8); 58] = [
    (0x08, 0x0E), (0x09, 0x0F), (0x0D, 0x1C), (0x10, 0x2A), (0x11, 0x1D), (0x12, 0x38), (0x1B, 0x01), (0x20, 0x39),
    (0x21, 0x49), (0x22, 0x51), (0x23, 0x4F), (0x24, 0x47), (0x25, 0x4B), (0x26, 0x48), (0x27, 0x4D), (0x28, 0x50),
    (b'1', 0x02), (b'2', 0x03), (b'3', 0x04), (b'4', 0x05), (b'5', 0x06), (b'6', 0x07), (b'7', 0x08), (b'8', 0x09),
    (b'9', 0x0A), (b'0', 0x0B), (b'Q', 0x10), (b'W', 0x11), (b'E', 0x12), (b'R', 0x13), (b'T', 0x14), (b'Y', 0x15),
    (b'U', 0x16), (b'I', 0x17), (b'O', 0x18), (b'P', 0x19), (b'A', 0x1E), (b'S', 0x1F), (b'D', 0x20), (b'F', 0x21),
    (b'G', 0x22), (b'H', 0x23), (b'J', 0x24), (b'K', 0x25), (b'L', 0x26), (b'Z', 0x2C), (b'X', 0x2D), (b'C', 0x2E),
    (b'V', 0x2F), (0x60, 0x52), (0x61, 0x4F), (0x62, 0x50), (0x63, 0x51), (0x64, 0x4B), (0x65, 0x4C), (0x66, 0x4D),
    (0x67, 0x47), (0x68, 0x48),
];
const MORE_SCAN_CODES: [(u8, u8); 8] = [(0x0C, 0x4C), (0x2D, 0x52), (0x69, 0x49), (b'B', 0x30), (b'N', 0x31), (b'M', 0x32), (0xBD, 0x0C), (0xBE, 0x34)];

pub fn scan_code(vk: u32) -> u32 {
    SCAN_CODES.iter().chain(&MORE_SCAN_CODES).find(|k| u32::from(k.0) == vk).map_or(0, |k| u32::from(k.1))
}

pub fn virtual_key(scan: u32) -> u32 {
    // The cursor keys come before the number pad keys that share their codes.
    SCAN_CODES.iter().chain(&MORE_SCAN_CODES).find(|k| u32::from(k.1) == scan).map_or(0, |k| u32::from(k.0))
}

/// Win32-style input. Key state changes when the guest *receives* a message, and
/// a release is held back until the guest has had a chance to see the press, so
/// a tap shorter than one game frame is never lost. A press likewise waits until
/// the guest has drawn a frame with the pointer in place: it works out what is
/// under the pointer once per frame.
pub struct InputState {
    pub keys: [bool; 256],
    pub mouse_x: i32,
    pub mouse_y: i32,
    pub left_down: bool,
    pub right_down: bool,
    pub msg_queue: VecDeque<WinMsg>,
    pressed_at: [Option<(Instant, u64)>; 256],
    /// Last pointer position delivered, and when it changed.
    pointer_seen: (u32, Instant, u64),
}

impl InputState {
    pub fn new() -> Self {
        Self {
            keys: [false; 256],
            mouse_x: 400,
            mouse_y: 300,
            left_down: false,
            right_down: false,
            msg_queue: VecDeque::new(),
            pressed_at: [None; 256],
            pointer_seen: (u32::MAX, Instant::now(), 0),
        }
    }

    fn push(&mut self, hwnd: u32, msg: u32, wparam: u32, lparam: u32, time: u32) {
        let (pt_x, pt_y) = (self.mouse_x, self.mouse_y);
        self.msg_queue.push_back(WinMsg { hwnd, msg, wparam, lparam, time, pt_x, pt_y });
    }

    /// Next message for PeekMessage/GetMessage. `frame` is the guest frame count.
    pub fn next_message(&mut self, remove: bool, frame: u64) -> Option<WinMsg> {
        let m = *self.msg_queue.front()?;
        let (vk, down) = match m.msg {
            WM_KEYDOWN => (m.wparam as usize & 255, Some(true)),
            WM_KEYUP => (m.wparam as usize & 255, Some(false)),
            WM_LBUTTONDOWN => (1, Some(true)),
            WM_LBUTTONUP => (1, Some(false)),
            WM_RBUTTONDOWN => (2, Some(true)),
            WM_RBUTTONUP => (2, Some(false)),
            _ => (0, None),
        };
        if matches!(m.msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN) {
            let (_, at, moved_frame) = self.pointer_seen;
            if frame < moved_frame + 2 && at.elapsed() < Duration::from_millis(250) {
                return None;
            }
        }
        if down == Some(false) {
            if let Some((at, pressed_frame)) = self.pressed_at[vk] {
                let held = at.elapsed();
                let seen = frame >= pressed_frame + 2 && held >= Duration::from_millis(60);
                if !seen && held < Duration::from_millis(350) {
                    return None;
                }
            }
        }
        if remove {
            self.msg_queue.pop_front();
            if m.msg == WM_MOUSEMOVE && m.lparam != self.pointer_seen.0 {
                self.pointer_seen = (m.lparam, Instant::now(), frame);
            }
            if let Some(down) = down {
                self.keys[vk] = down;
                self.pressed_at[vk] = down.then(|| (Instant::now(), frame));
            }
        }
        Some(m)
    }

    pub fn set_key(&mut self, hwnd: u32, vk: u32, down: bool, time: u32) {
        self.set_key_char(hwnd, vk, None, down, time);
    }

    pub fn set_key_char(&mut self, hwnd: u32, vk: u32, explicit_ch: Option<u32>, down: bool, time: u32) {
        if vk >= 256 {
            return;
        }
        let msg = if down { WM_KEYDOWN } else { WM_KEYUP };
        // Bit 30: the key was already down (an auto-repeat).
        let repeat = if self.keys[vk as usize] { 0x4000_0000 } else { 0 };
        let scan = scan_code(vk) << 16;
        self.push(hwnd, msg, vk, scan | if down { 1 | repeat } else { 0xC000_0001 }, time);
        if down {
            let shift = self.keys[0x10]; // VK_SHIFT
            let ch = explicit_ch.or_else(|| match vk {
                0x08 | 0x0D | 0x1B | 0x20 | 0x30..=0x39 => Some(vk),
                0x41..=0x5A => Some(if shift { vk } else { vk + 32 }),
                0x60..=0x69 => Some(b'0' as u32 + (vk - 0x60)),
                0xBD => Some(b'-' as u32),
                0xBE => Some(b'.' as u32),
                0xDE => Some(b'\'' as u32),
                _ => None,
            });
            if let Some(c) = ch {
                self.push(hwnd, WM_CHAR, c, 1 | scan, time);
            }
        }
    }

    /// action: 0 = button down, 1 = button up, anything else = move.
    pub fn set_pointer(&mut self, hwnd: u32, action: i32, x: i32, y: i32, right: bool, time: u32) {
        self.mouse_x = x.clamp(0, 4095);
        self.mouse_y = y.clamp(0, 4095);
        let lparam = ((self.mouse_y as u32 & 0xFFFF) << 16) | (self.mouse_x as u32 & 0xFFFF);
        let held = u32::from(self.left_down) | (u32::from(self.right_down) << 1);
        match action {
            0 => {
                // Move first so hover state updates before the click.
                self.push(hwnd, WM_MOUSEMOVE, held, lparam, time);
                if right {
                    self.right_down = true;
                    self.push(hwnd, WM_RBUTTONDOWN, held | 2, lparam, time);
                } else {
                    self.left_down = true;
                    self.push(hwnd, WM_LBUTTONDOWN, held | 1, lparam, time);
                }
            }
            1 => {
                if right {
                    self.right_down = false;
                    self.push(hwnd, WM_RBUTTONUP, held & !2, lparam, time);
                } else {
                    self.left_down = false;
                    self.push(hwnd, WM_LBUTTONUP, held & !1, lparam, time);
                }
            }
            // A sliding finger reports far faster than the game draws: keep
            // only the newest position.
            _ => match self.msg_queue.back_mut().filter(|m| m.msg == WM_MOUSEMOVE) {
                Some(m) => {
                    (m.lparam, m.wparam, m.pt_x, m.pt_y) = (lparam, held, self.mouse_x, self.mouse_y);
                }
                None => self.push(hwnd, WM_MOUSEMOVE, held, lparam, time),
            },
        }
    }
}

pub fn global_input() -> &'static Mutex<InputState> {
    static INSTANCE: OnceLock<Mutex<InputState>> = OnceLock::new();
    INSTANCE.get_or_init(|| Mutex::new(InputState::new()))
}

pub struct FramebufferShared {
    pub width: u32,
    pub height: u32,
    pub frame_seq: u64,
    pub detected_scene: i32,
    pub pixels: Vec<u32>,
}

pub fn global_fb() -> &'static Mutex<FramebufferShared> {
    static FB: OnceLock<Mutex<FramebufferShared>> = OnceLock::new();
    FB.get_or_init(|| {
        Mutex::new(FramebufferShared {
            width: 800,
            height: 600,
            frame_seq: 0,
            detected_scene: 0,
            pixels: vec![0xFF0A2444; 800 * 600],
        })
    })
}
