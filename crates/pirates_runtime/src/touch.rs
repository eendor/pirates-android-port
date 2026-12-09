//! Touch controls over the full-screen (stretched) picture.
//!
//! A finger on the picture moves the pointer, so the game highlights what is
//! under it; lifting clicks. A second finger = right click, three fingers =
//! keyboard, Android back = Esc. During the activities that use the keypad, the
//! game's own keypad is shown enlarged in the corner (it can be held, and slid
//! across). The keyboard opens by itself for name entry.
use crate::input::global_input;
use crate::scene;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const HWND: u32 = 0x0001_0002;
const REPEAT_DELAY: Duration = Duration::from_millis(250);
const REPEAT_EVERY: Duration = Duration::from_millis(60);

#[derive(Clone, Copy, Default, Debug)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

pub struct Quad {
    pub rect: Rect,
    pub color: [f32; 4],
    /// Part of the game's picture to show here: [u0, v0, u1, v1].
    pub picture: Option<[f32; 4]>,
}

pub struct Ui {
    pub game: Rect,
    pub quads: Vec<Quad>,
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Key(u32),
}

struct Button {
    rect: Rect,
    action: Action,
}

#[derive(Clone, Copy)]
enum Grab {
    /// Finger on the picture. `consumed` once it became a right click.
    Game { at: (f32, f32), consumed: bool },
    Button { action: Action, next_repeat: Instant },
    Nothing,
}

struct Touch {
    screen: (f32, f32),
    guest: (f32, f32),
    grabs: Vec<(i32, Grab)>,
    keyboard: bool,
    keyboard_changed: bool,
    scene: u8,
}

fn state() -> &'static Mutex<Touch> {
    static STATE: OnceLock<Mutex<Touch>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(Touch {
            screen: (2400.0, 1080.0),
            guest: (800.0, 600.0),
            grabs: Vec::new(),
            keyboard: false,
            keyboard_changed: false,
            scene: scene::NONE,
        })
    })
}

/// The picture is stretched over the whole screen.
fn game_rect(screen: (f32, f32)) -> Rect {
    Rect::new(0.0, 0.0, screen.0, screen.1)
}

/// The game's keypad within its 800x600 picture: the area shown enlarged, the
/// top-left corner of the "7" key and the key size.
const PAD_FROM: (f32, f32) = (636.0, 428.0);
const PAD_KEYS: (f32, f32) = (644.0, 441.0);
const PAD_CELL: (f32, f32) = (49.7, 50.0);
const PAD_ZOOM: f32 = 1.2;

/// Where the enlarged keypad sits: the bottom-right corner, over the original.
fn pad_rect(screen: (f32, f32)) -> Rect {
    let w = (800.0 - PAD_FROM.0) * screen.0 / 800.0 * PAD_ZOOM;
    let h = (600.0 - PAD_FROM.1) * screen.1 / 600.0 * PAD_ZOOM;
    Rect::new(screen.0 - w, screen.1 - h, w, h)
}

/// What number pad keys 0-9 send with NumLock off, which is what the game
/// listens for: Insert, End, Down, PgDn, Left, Clear, Right, Home, Up, PgUp.
const NUMPAD: [u32; 10] = [0x2D, 0x23, 0x28, 0x22, 0x25, 0x0C, 0x27, 0x24, 0x26, 0x21];

fn digit_of(vk: u32) -> usize {
    NUMPAD.iter().position(|&k| k == vk).unwrap_or(0)
}

fn buttons(t: &Touch) -> Vec<Button> {
    let pad = pad_rect(t.screen);
    let (kx, ky) = (pad.w / (800.0 - PAD_FROM.0), pad.h / (600.0 - PAD_FROM.1));
    scene::digits(t.scene)
        .iter()
        .map(|&d| {
            let (col, row) = (((d - 1) % 3) as f32, 2.0 - ((d - 1) / 3) as f32);
            let rect = Rect::new(
                pad.x + (PAD_KEYS.0 - PAD_FROM.0 + col * PAD_CELL.0) * kx,
                pad.y + (PAD_KEYS.1 - PAD_FROM.1 + row * PAD_CELL.1) * ky,
                PAD_CELL.0 * kx,
                PAD_CELL.1 * ky,
            );
            Button { rect, action: Action::Key(NUMPAD[d as usize]) }
        })
        .collect()
}

fn hit(t: &Touch, x: f32, y: f32) -> Option<Action> {
    buttons(t).iter().find(|b| b.rect.contains(x, y)).map(|b| b.action)
}

fn key(vk: u32, down: bool) {
    if let Ok(mut input) = global_input().lock() {
        input.set_key(HWND, vk, down, 0);
    }
}

fn pointer_msg(action: i32, pos: (f32, f32), right: bool) {
    if let Ok(mut input) = global_input().lock() {
        input.set_pointer(HWND, action, pos.0 as i32, pos.1 as i32, right, 0);
    }
}

fn click(pos: (f32, f32), right: bool) {
    pointer_msg(0, pos, right);
    pointer_msg(1, pos, right);
}

impl Touch {
    fn to_guest(&self, x: f32, y: f32) -> (f32, f32) {
        let pad = pad_rect(self.screen);
        let (u, v) = if !scene::digits(self.scene).is_empty() && pad.contains(x, y) {
            // On the enlarged keypad: the same spot on the game's own.
            let (u0, v0) = (PAD_FROM.0 / 800.0, PAD_FROM.1 / 600.0);
            (u0 + (x - pad.x) / pad.w * (1.0 - u0), v0 + (y - pad.y) / pad.h * (1.0 - v0))
        } else {
            let g = game_rect(self.screen);
            ((x - g.x) / g.w, (y - g.y) / g.h)
        };
        (
            (u * self.guest.0).clamp(0.0, self.guest.0 - 1.0),
            (v * self.guest.1).clamp(0.0, self.guest.1 - 1.0),
        )
    }

    fn press(&mut self, action: Action) {
        let Action::Key(vk) = action;
        crate::log_line(&format!("keypad {}", digit_of(vk)));
        key(vk, true);
    }

    fn release(&mut self, action: Action) {
        let Action::Key(vk) = action;
        key(vk, false);
    }

    fn down(&mut self, id: i32, x: f32, y: f32) {
        self.grabs.retain(|g| g.0 != id);
        let hit = hit(self, x, y);
        let fingers = self.grabs.iter().filter(|g| matches!(g.1, Grab::Game { .. } | Grab::Nothing)).count();
        let grab = if fingers >= 2 {
            // Third finger: (re)open the keyboard, also after "back" hid it.
            self.keyboard = true;
            self.keyboard_changed = true;
            Grab::Nothing
        } else if let Some(action) = hit {
            self.press(action);
            Grab::Button { action, next_repeat: Instant::now() + REPEAT_DELAY }
        } else if let Some(first) = self.grabs.iter_mut().find_map(|g| match &mut g.1 {
            Grab::Game { at, consumed } if !*consumed => {
                *consumed = true;
                Some(*at)
            }
            _ => None,
        }) {
            // Second finger: right click where the first one is.
            let pos = self.to_guest(first.0, first.1);
            click(pos, true);
            Grab::Nothing
        } else {
            // Hover immediately so menus highlight under the finger.
            pointer_msg(2, self.to_guest(x, y), false);
            Grab::Game { at: (x, y), consumed: false }
        };
        self.grabs.push((id, grab));
    }

    fn moved(&mut self, id: i32, x: f32, y: f32) {
        let Some(index) = self.grabs.iter().position(|g| g.0 == id) else { return };
        match self.grabs[index].1 {
            Grab::Game { consumed, .. } if !consumed => {
                pointer_msg(2, self.to_guest(x, y), false);
                self.grabs[index].1 = Grab::Game { at: (x, y), consumed };
            }
            // Slide across the pad without lifting.
            Grab::Button { action: Action::Key(old), .. } => {
                if let Some(Action::Key(new)) = hit(self, x, y) {
                    if new != old {
                        key(old, false);
                        key(new, true);
                        self.grabs[index].1 =
                            Grab::Button { action: Action::Key(new), next_repeat: Instant::now() + REPEAT_DELAY };
                    }
                }
            }
            _ => {}
        }
    }

    fn up(&mut self, id: i32, x: f32, y: f32, cancelled: bool) {
        let Some(index) = self.grabs.iter().position(|g| g.0 == id) else { return };
        match self.grabs.remove(index).1 {
            Grab::Game { consumed, .. } if !consumed && !cancelled => {
                click(self.to_guest(x, y), false);
            }
            Grab::Button { action, .. } => self.release(action),
            _ => {}
        }
    }

    /// Auto-repeat for steering. Other keys toggle things, so one touch must
    /// be one press.
    fn tick(&mut self) {
        let now = Instant::now();
        for (_, grab) in &mut self.grabs {
            let Grab::Button { action: Action::Key(vk), next_repeat } = grab else { continue };
            if !matches!(digit_of(*vk), 4 | 6) || now < *next_repeat {
                continue;
            }
            *next_repeat = now + REPEAT_EVERY;
            if let Ok(mut input) = global_input().lock() {
                // Don't pile repeats up while the game is busy.
                if input.msg_queue.len() < 8 {
                    input.set_key(HWND, *vk, true, 0);
                }
            }
        }
    }
}

pub enum Phase {
    Down,
    Move,
    Up,
    Cancel,
}

/// A finger event in screen pixels.
/// Enter finishes name entry. The keyboard would otherwise stay over the
/// choices that follow on the same screen.
pub fn enter_pressed() {
    if scene::current() != scene::SIGNUP {
        return;
    }
    if let Ok(mut t) = state().lock() {
        if !t.keyboard {
            return;
        }
        t.keyboard = false;
        t.keyboard_changed = true;
    }
}

pub fn pointer(id: i32, phase: Phase, x: f32, y: f32) {
    let Ok(mut t) = state().lock() else { return };
    match phase {
        Phase::Down => t.down(id, x, y),
        Phase::Move => t.moved(id, x, y),
        Phase::Up => t.up(id, x, y, false),
        Phase::Cancel => t.up(id, x, y, true),
    }
}

/// 4x5 bitmap glyphs, one byte per row, bit 3 = leftmost pixel.
fn glyph(c: char) -> [u8; 5] {
    match c {
        'A' => [0b0110, 0b1001, 0b1111, 0b1001, 0b1001],
        'B' => [0b1110, 0b1001, 0b1110, 0b1001, 0b1110],
        'C' => [0b0111, 0b1000, 0b1000, 0b1000, 0b0111],
        'D' => [0b1110, 0b1001, 0b1001, 0b1001, 0b1110],
        'E' => [0b1111, 0b1000, 0b1110, 0b1000, 0b1111],
        'F' => [0b1111, 0b1000, 0b1110, 0b1000, 0b1000],
        'G' => [0b0111, 0b1000, 0b1011, 0b1001, 0b0111],
        'H' => [0b1001, 0b1001, 0b1111, 0b1001, 0b1001],
        'I' => [0b1111, 0b0110, 0b0110, 0b0110, 0b1111],
        'J' => [0b0111, 0b0001, 0b0001, 0b1001, 0b0110],
        'K' => [0b1001, 0b1010, 0b1100, 0b1010, 0b1001],
        'L' => [0b1000, 0b1000, 0b1000, 0b1000, 0b1111],
        'M' => [0b1001, 0b1111, 0b1111, 0b1001, 0b1001],
        'N' => [0b1001, 0b1101, 0b1011, 0b1001, 0b1001],
        'O' => [0b0110, 0b1001, 0b1001, 0b1001, 0b0110],
        'P' => [0b1110, 0b1001, 0b1110, 0b1000, 0b1000],
        'R' => [0b1110, 0b1001, 0b1110, 0b1010, 0b1001],
        'S' => [0b0111, 0b1000, 0b0110, 0b0001, 0b1110],
        'T' => [0b1111, 0b0110, 0b0110, 0b0110, 0b0110],
        'U' => [0b1001, 0b1001, 0b1001, 0b1001, 0b0110],
        'V' => [0b1001, 0b1001, 0b1001, 0b0110, 0b0110],
        'W' => [0b1001, 0b1001, 0b1111, 0b1111, 0b1001],
        'X' => [0b1001, 0b0110, 0b0110, 0b0110, 0b1001],
        'Y' => [0b1001, 0b1001, 0b0110, 0b0110, 0b0110],
        'Z' => [0b1111, 0b0001, 0b0110, 0b1000, 0b1111],
        '0' => [0b0110, 0b1001, 0b1011, 0b1001, 0b0110],
        '1' => [0b0110, 0b0010, 0b0010, 0b0010, 0b0111],
        '2' => [0b0110, 0b1001, 0b0011, 0b0100, 0b1111],
        '3' => [0b1110, 0b0001, 0b0110, 0b0001, 0b1110],
        '4' => [0b0001, 0b0011, 0b0101, 0b1111, 0b0001],
        '5' => [0b1111, 0b1000, 0b1110, 0b0001, 0b1110],
        '6' => [0b0110, 0b1000, 0b1110, 0b1001, 0b0110],
        '7' => [0b1111, 0b0001, 0b0010, 0b0100, 0b0100],
        '8' => [0b0110, 0b1001, 0b0110, 0b1001, 0b0110],
        '9' => [0b0110, 0b1001, 0b0111, 0b0001, 0b0110],
        '.' => [0, 0, 0, 0, 0b0110],
        '/' => [0b0001, 0b0010, 0b0010, 0b0100, 0b1000],
        '%' => [0b1100, 0b1101, 0b0010, 0b1011, 0b0011],
        '(' => [0b0010, 0b0100, 0b1000, 0b0100, 0b0010],
        ')' => [0b0100, 0b0010, 0b0001, 0b0010, 0b0100],
        ':' => [0, 0b0110, 0, 0b0110, 0],
        '-' => [0, 0, 0b0111, 0, 0],
        _ => [0; 5],
    }
}

/// Centred one-line text made of small coloured quads (no font assets needed).
fn add_text(quads: &mut Vec<Quad>, text: &str, cx: f32, y: f32, px: f32, color: [f32; 4]) {
    let step = px * 5.0;
    let total_w = text.chars().count() as f32 * step - px;
    let mut x = cx - total_w / 2.0;
    for c in text.chars() {
        if c != ' ' {
            for (row, &bits) in glyph(c).iter().enumerate() {
                for col in 0..4 {
                    if bits & (0b1000 >> col) != 0 {
                        quads.push(Quad {
                            rect: Rect::new(x + col as f32 * px, y + row as f32 * px, px * 0.92, px * 0.92),
                            color,
                            picture: None,
                        });
                    }
                }
            }
        }
        x += step;
    }
}

/// Called once per presented frame: advances timers and describes the overlay.
pub fn frame(sw: f32, sh: f32, guest_w: f32, guest_h: f32) -> Ui {
    let game = game_rect((sw, sh));
    let Ok(mut t) = state().lock() else { return Ui { game, quads: Vec::new() } };
    t.screen = (sw, sh);
    t.guest = (guest_w, guest_h);
    let current = scene::current();
    if current != t.scene {
        // Name entry brings the keyboard up; leaving it puts it away.
        if current == scene::SIGNUP {
            t.keyboard = true;
            t.keyboard_changed = true;
        } else if t.scene == scene::SIGNUP {
            t.keyboard = false;
            t.keyboard_changed = true;
        }
        // Release pad keys that are about to disappear.
        let held: Vec<i32> = t.grabs.iter().filter(|g| matches!(g.1, Grab::Button { .. })).map(|g| g.0).collect();
        for id in held {
            t.up(id, 0.0, 0.0, true);
        }
        t.scene = current;
    }
    t.tick();

    let mut quads = Vec::new();
    if !scene::digits(t.scene).is_empty() {
        let uv = [PAD_FROM.0 / 800.0, PAD_FROM.1 / 600.0, 1.0, 1.0];
        quads.push(Quad { rect: pad_rect(t.screen), color: [1.0; 4], picture: Some(uv) });
    }
    quads.extend(
        buttons(&t)
            .iter()
            .filter(|b| t.grabs.iter().any(|g| matches!(g.1, Grab::Button { action, .. } if action == b.action)))
            .map(|b| Quad { rect: b.rect, color: [1.0, 0.85, 0.35, 0.35], picture: None }),
    );
    if crate::update::downloading() {
        // First-launch game-data download: a bar so the black screen before
        // the guest boots reads as "working", not "crashed".
        let (done, total) = crate::update::progress();
        let bw = t.screen.0 * 0.6;
        let bh = 28.0;
        let bx = (t.screen.0 - bw) / 2.0;
        let by = t.screen.1 * 0.62;
        quads.push(Quad {
            rect: Rect::new(bx, by, bw, bh),
            color: [0.12, 0.12, 0.12, 0.92],
            picture: None,
        });
        if total > 0 && done > 0 {
            let frac = (done as f32 / total as f32).clamp(0.0, 1.0);
            quads.push(Quad {
                rect: Rect::new(bx + 3.0, by + 3.0, (bw - 6.0) * frac, bh - 6.0),
                color: [0.25, 0.35 + 0.5 * frac, 0.35, 0.98],
                picture: None,
            });
        }
        let px = (t.screen.0 / 2400.0 * 15.0).max(7.0);
        let cx = t.screen.0 / 2.0;
        let (title, sub): (&str, String) = if total == 0 {
            ("CHECKING FOR UPDATES", "PLEASE KEEP THE SCREEN ON".to_string())
        } else {
            let pct = if total > 0 { done * 100 / total } else { 0 };
            let sub = format!(
                "{} MB / {} MB ({}%)",
                done / (1024 * 1024),
                total / (1024 * 1024),
                pct
            );
            if done < total {
                ("DOWNLOADING GAME DATA", sub)
            } else {
                ("VERIFYING GAME DATA", sub)
            }
        };
        add_text(&mut quads, title, cx, by - px * 7.0, px, [1.0, 1.0, 1.0, 0.98]);
        add_text(&mut quads, &sub, cx, by + bh + px * 1.5, px * 0.72, [0.82, 0.82, 0.82, 0.95]);
    }
    let keyboard = std::mem::take(&mut t.keyboard_changed).then_some(t.keyboard);
    // Calling into Java can take a while; do it without holding the lock.
    drop(t);
    if let Some(visible) = keyboard {
        crate::ime::show(visible);
    }
    Ui { game, quads }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain() -> Vec<(u32, u32, u32)> {
        let mut input = global_input().lock().unwrap();
        input.msg_queue.drain(..).map(|m| (m.msg, m.wparam, m.lparam)).collect()
    }

    // One test: the touch and input states are process-wide.
    #[test]
    fn gestures_reach_the_guest() {
        frame(2400.0, 1080.0, 800.0, 600.0);
        drain();
        // Centre of the screen is the centre of the 800x600 picture.
        pointer(0, Phase::Down, 1200.0, 540.0);
        pointer(0, Phase::Up, 1200.0, 540.0);
        let centre = (300 << 16) | 400;
        let got = drain();
        assert!(got.iter().any(|m| m.0 == 0x201 && m.2 == centre), "{got:?}");
        assert!(got.iter().any(|m| m.0 == 0x202), "{got:?}");

        // Second finger is a right click, and the first no longer left-clicks.
        pointer(0, Phase::Down, 1200.0, 540.0);
        pointer(1, Phase::Down, 1300.0, 540.0);
        pointer(1, Phase::Up, 1300.0, 540.0);
        pointer(0, Phase::Up, 1200.0, 540.0);
        let got = drain();
        assert!(got.iter().any(|m| m.0 == 0x204) && !got.iter().any(|m| m.0 == 0x201), "{got:?}");

        // Menus show nothing; each activity shows exactly its own keys.
        assert!(buttons(&state().lock().unwrap()).is_empty());
        for id in 1..=8u8 {
            scene::set_current(id);
            frame(2400.0, 1080.0, 800.0, 600.0);
            let list: Vec<_> = buttons(&state().lock().unwrap()).iter().map(|b| (b.rect, b.action)).collect();
            assert_eq!(list.len(), scene::digits(id).len());
            for (rect, action) in list {
                let Action::Key(vk) = action;
                pointer(0, Phase::Down, rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
                pointer(0, Phase::Up, rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
                let got = drain();
                assert!(got.iter().any(|m| m.0 == 0x100 && m.1 == vk), "{vk:#x}: {got:?}");
                assert!(got.iter().any(|m| m.0 == 0x101 && m.1 == vk), "{vk:#x}: {got:?}");
            }
        }
        // Name entry opens the keyboard by itself, and leaving closes it.
        scene::set_current(scene::SIGNUP);
        frame(2400.0, 1080.0, 800.0, 600.0);
        assert!(state().lock().unwrap().keyboard);
        scene::set_current(scene::NONE);
        frame(2400.0, 1080.0, 800.0, 600.0);
        assert!(!state().lock().unwrap().keyboard);
    }
}
