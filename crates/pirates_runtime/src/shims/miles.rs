//! mss32.dll (Miles Sound System) bridge onto the software mixer in `crate::audio`.
//! All exports are stdcall; float parameters travel as raw bits on the stack and
//! float results return in x87 ST0.
use super::{arg, resolve_guest_file, ret_stdcall, GuestCpu, ShimState};
use crate::audio::{decode_wav, ensure_backend_started, global_audio, Voice};
use std::collections::HashMap;

const DIG_DRIVER: u32 = 0x4D10;
const PROVIDER: u32 = 0x4D20;
const LISTENER: u32 = 0x4D30;

#[derive(Default)]
pub(super) struct MilesState {
    provider_name: u32,
    eos: HashMap<u32, u32>,
    listener: [f32; 3],
    /// Per 3D sample: position and (max, min) distance.
    spatial: HashMap<u32, ([f32; 3], f32, f32)>,
    in_callback: bool,
}

fn with_voice<R: Default>(handle: u32, f: impl FnOnce(&mut Voice) -> R) -> R {
    global_audio()
        .lock()
        .ok()
        .and_then(|mut m| m.voices.get_mut(&handle).map(f))
        .unwrap_or_default()
}

fn alloc_voice() -> u32 {
    global_audio().lock().map(|mut m| m.alloc_voice()).unwrap_or(0)
}

/// Load a RIFF image that lives in guest memory; its own header gives the size.
fn load_image(cpu: &mut GuestCpu, handle: u32, ptr: u32) -> u32 {
    if ptr == 0 || cpu.mem.read_u32(ptr) != u32::from_le_bytes(*b"RIFF") {
        crate::log_line(&format!("AIL load_image: not RIFF (ptr {ptr:#x})"));
        return 0;
    }
    let len = (cpu.mem.read_u32(ptr + 4) as usize).saturating_add(8);
    let Some(sound) = cpu.mem.bytes(ptr, len).and_then(decode_wav) else {
        crate::log_line(&format!("AIL load_image: decode failed (len {len})"));
        return 0;
    };
    with_voice(handle, |v| {
        v.stop();
        v.sound = Some(sound);
        v.pos = 0.0;
        v.rate_override = None;
        1
    })
}

fn respatialize(state: &MilesState, handle: u32) {
    let Some(&(pos, _max, min)) = state.spatial.get(&handle) else { return };
    let d: [f32; 3] = std::array::from_fn(|i| pos[i] - state.listener[i]);
    let dist = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    let attn = if dist > min && min > 0.0 { min / dist } else { 1.0 };
    let pan = if dist > 1e-3 { 0.5 + 0.4 * d[0] / dist } else { 0.5 };
    with_voice(handle, |v| {
        v.attenuation = attn.clamp(0.0, 1.0);
        v.pan = pan;
    });
}

/// Run end-of-sample callbacks on the guest thread (Miles used a timer thread).
pub(super) fn pump_callbacks(cpu: &mut GuestCpu, s: &mut ShimState) {
    if s.miles.in_callback {
        return;
    }
    let done = match global_audio().lock() {
        Ok(mut m) => std::mem::take(&mut m.finished),
        Err(_) => return,
    };
    for handle in done {
        let Some(&callback) = s.miles.eos.get(&handle) else { continue };
        if callback == 0 {
            continue;
        }
        s.miles.in_callback = true;
        let saved = (cpu.eax, cpu.ecx, cpu.edx);
        let state = std::mem::replace(s, ShimState::new());
        cpu.host_state = Some(Box::new(state));
        cpu.push32(handle);
        cpu.push32(0xDEAD_3030);
        cpu.dispatch_call(callback);
        if let Some(back) = cpu.host_state.take().and_then(|b| b.downcast::<ShimState>().ok()) {
            *s = *back;
        }
        (cpu.eax, cpu.ecx, cpu.edx) = saved;
        s.miles.in_callback = false;
    }
}

pub(super) fn dispatch(cpu: &mut GuestCpu, s: &mut ShimState, name: &str) {
    let (base, bytes) = name.rsplit_once('@').unwrap_or((name, "0"));
    let words = bytes.parse::<u32>().unwrap_or(0) / 4;
    let a: [u32; 7] = std::array::from_fn(|i| if (i as u32) < words { arg(cpu, i as u32) } else { 0 });
    let f = |i: usize| f32::from_bits(a[i]);
    let handle = a[0];

    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOGGED: AtomicUsize = AtomicUsize::new(0);
        let short = base.trim_start_matches("_AIL_");
        let interesting = matches!(
            short,
            "startup"
                | "open_digital_driver"
                | "allocate_sample_handle"
                | "allocate_3D_sample_handle"
                | "set_named_sample_file"
                | "set_3D_sample_file"
                | "start_sample"
                | "start_3D_sample"
                | "start_stream"
                | "set_sample_volume_pan"
                | "set_stream_volume_pan"
        );
        if interesting && LOGGED.fetch_add(1, Ordering::Relaxed) < 300 {
            crate::log_line(&format!("AIL {short} h={handle:#x} a1={:#x} a2={:#x}", a[1], a[2]));
        }
    }
    let ret = match base.trim_start_matches("_AIL_") {
        "startup" => {
            ensure_backend_started();
            1
        }
        "open_digital_driver" => DIG_DRIVER,
        "enumerate_3D_providers" => {
            if cpu.mem.read_u32(a[0]) != 0 {
                0
            } else {
                if s.miles.provider_name == 0 {
                    s.miles.provider_name = cpu.mem.alloc_cstr("Miles Fast 2D Positional Audio");
                }
                cpu.mem.write_u32(a[0], 1);
                cpu.mem.write_u32(a[1], PROVIDER);
                cpu.mem.write_u32(a[2], s.miles.provider_name);
                1
            }
        }
        "open_3D_provider" => 0, // M3D_NOERR
        "open_3D_listener" => LISTENER,
        "allocate_sample_handle" | "allocate_3D_sample_handle" => alloc_voice(),
        "release_sample_handle" | "release_3D_sample_handle" | "close_stream" => {
            if let Ok(mut m) = global_audio().lock() {
                m.voices.remove(&handle);
            }
            s.miles.eos.remove(&handle);
            s.miles.spatial.remove(&handle);
            0
        }
        "init_sample" => {
            with_voice(handle, |v| *v = Voice::new());
            0
        }
        "set_named_sample_file" => load_image(cpu, handle, a[2]),
        "set_3D_sample_file" => load_image(cpu, handle, a[1]),
        "open_stream" => {
            let path = super::read_guest_cstr(cpu, a[1]);
            let sound = resolve_guest_file(s, &path).and_then(|(data, _)| decode_wav(&data));
            crate::log_line(&format!("AIL open_stream {path:?} -> {}", sound.is_some()));
            match sound {
                Some(sound) => {
                    let h = alloc_voice();
                    with_voice(h, |v| v.sound = Some(sound));
                    h
                }
                None => 0,
            }
        }
        "start_sample" | "start_3D_sample" | "start_stream" => {
            respatialize(&s.miles, handle);
            if let Ok(mut m) = global_audio().lock() {
                m.finished.retain(|&h| h != handle);
                m.play_events += 1;
                if let Some(v) = m.voices.get_mut(&handle) {
                    v.start();
                }
            }
            0
        }
        "stop_sample" | "stop_3D_sample" => {
            with_voice(handle, |v| v.paused = v.playing);
            0
        }
        "resume_sample" | "resume_3D_sample" => {
            with_voice(handle, |v| v.paused = false);
            0
        }
        "pause_stream" => {
            with_voice(handle, |v| v.paused = a[1] != 0 && v.playing);
            0
        }
        "end_sample" | "end_3D_sample" => {
            with_voice(handle, |v| v.stop());
            0
        }
        "sample_status" | "3D_sample_status" => with_voice(handle, |v| v.status()),
        "set_sample_volume_pan" | "set_stream_volume_pan" => {
            with_voice(handle, |v| {
                v.volume = f(1).clamp(0.0, 1.0);
                v.pan = f(2).clamp(0.0, 1.0);
            });
            0
        }
        "set_3D_sample_volume" => {
            with_voice(handle, |v| v.volume = f(1).clamp(0.0, 1.0));
            0
        }
        "sample_volume_pan" | "stream_volume_pan" => {
            let (vol, pan) = with_voice(handle, |v| (v.volume, v.pan));
            if a[1] != 0 {
                cpu.mem.write_u32(a[1], vol.to_bits());
            }
            if a[2] != 0 {
                cpu.mem.write_u32(a[2], pan.to_bits());
            }
            0
        }
        "3D_sample_volume" => {
            let vol = with_voice(handle, |v| v.volume);
            cpu.fpu_push(vol as f64);
            0
        }
        "sample_playback_rate" | "3D_sample_playback_rate" | "stream_playback_rate" => {
            with_voice(handle, |v| v.playback_rate())
        }
        "set_sample_playback_rate" | "set_3D_sample_playback_rate" | "set_stream_playback_rate" => {
            with_voice(handle, |v| v.rate_override = (a[1] > 0).then_some(a[1]));
            0
        }
        "sample_loop_count" | "3D_sample_loop_count" | "stream_loop_count" => {
            with_voice(handle, |v| v.loops_left.max(0) as u32)
        }
        "set_sample_loop_count" | "set_3D_sample_loop_count" | "set_stream_loop_count" => {
            with_voice(handle, |v| {
                v.loop_count = a[1] as i32;
                v.loops_left = a[1] as i32;
            });
            0
        }
        "sample_ms_position" | "stream_ms_position" => {
            let (total, cur) = with_voice(handle, |v| v.ms_position());
            if a[1] != 0 {
                cpu.mem.write_u32(a[1], total);
            }
            if a[2] != 0 {
                cpu.mem.write_u32(a[2], cur);
            }
            0
        }
        "set_stream_ms_position" => {
            with_voice(handle, |v| v.set_ms_position(a[1]));
            0
        }
        "register_EOS_callback" | "register_3D_EOS_callback" | "register_stream_callback" => {
            s.miles.eos.insert(handle, a[1]).unwrap_or(0)
        }
        "set_3D_position" => {
            let pos = [f(1), f(2), f(3)];
            if handle == LISTENER {
                s.miles.listener = pos;
                let all: Vec<u32> = s.miles.spatial.keys().copied().collect();
                for h in all {
                    respatialize(&s.miles, h);
                }
            } else {
                s.miles.spatial.entry(handle).or_insert((pos, 1000.0, 1.0)).0 = pos;
                respatialize(&s.miles, handle);
            }
            0
        }
        "set_3D_sample_distances" => {
            let e = s.miles.spatial.entry(handle).or_insert(([0.0; 3], 1000.0, 1.0));
            e.1 = f(1);
            e.2 = f(2);
            respatialize(&s.miles, handle);
            0
        }
        _ => {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static UNHANDLED: AtomicUsize = AtomicUsize::new(0);
            if UNHANDLED.fetch_add(1, Ordering::Relaxed) < 100 {
                crate::log_line(&format!("AIL unhandled {}", base.trim_start_matches("_AIL_")));
            }
            0
        }
    };
    ret_stdcall(cpu, words, ret);
}
