use std::env;
use std::path::PathBuf;

use pirates_recomp::input::{global_fb, global_input};
use pirates_recomp::shims::ShimState;

const HWND: u32 = 0x0001_0002;

fn shot(path: &str) {
    let (w, h, seq, px) = {
        let fb = global_fb().lock().unwrap();
        (fb.width, fb.height, fb.frame_seq, fb.pixels.clone())
    };
    let mut ppm = format!("P6
{w} {h}
255
").into_bytes();
    for p in px {
        ppm.extend([(p >> 16) as u8, (p >> 8) as u8, p as u8]);
    }
    std::fs::write(path, ppm).expect("write shot");
    eprintln!("shot {path} frame={seq}");
}

/// PIRATES_SCRIPT: one command per line, run on a side thread.
///   wait SECONDS | tap X Y | move X Y | key VK | text STRING | shot FILE | quit
fn run_script(script: String) {
    std::thread::spawn(move || {
        let nap = |s: f64| std::thread::sleep(std::time::Duration::from_secs_f64(s));
        for line in script.lines() {
            let mut it = line.split_whitespace();
            let Some(cmd) = it.next() else { continue };
            let rest: Vec<&str> = it.collect();
            let n = |i: usize| rest.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
            match cmd {
                "wait" => nap(n(0)),
                "tap" => {
                    let (x, y) = (n(0) as i32, n(1) as i32);
                    global_input().lock().unwrap().set_pointer(HWND, 0, x, y, false, 0);
                    nap(0.05);
                    global_input().lock().unwrap().set_pointer(HWND, 1, x, y, false, 0);
                }
                "move" => global_input().lock().unwrap().set_pointer(HWND, 2, n(0) as i32, n(1) as i32, false, 0),
                "key" => {
                    let vk = n(0) as u32;
                    global_input().lock().unwrap().set_key(HWND, vk, true, 0);
                    nap(0.05);
                    global_input().lock().unwrap().set_key(HWND, vk, false, 0);
                }
                "shot" => shot(rest[0]),
                "raster" => pirates_recomp::NO_RASTER.store(n(0) as i32 == 0, std::sync::atomic::Ordering::Relaxed),
                "diag" => {
                    let next = global_fb().lock().unwrap().frame_seq + 2;
                    pirates_recomp::shims::DIAG_FRAME.store(next + 1, std::sync::atomic::Ordering::Relaxed);
                }
                "quit" => std::process::exit(0),
                other => eprintln!("unknown script command {other}"),
            }
        }
    });
}

fn main() {
    if std::env::var_os("PIRATES_NO_RASTER").is_some() {
        pirates_recomp::NO_RASTER.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let args: Vec<String> = env::args().collect();
    let exe = args
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"..\Pirates!.exe"));
    let assets = args
        .get(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"..\Assets"));
    let max_steps: u64 = args
        .get(3)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500_000);

    if let Ok(path) = std::env::var("PIRATES_SCRIPT") {
        run_script(std::fs::read_to_string(path).expect("read script"));
    }

    match pirates_recomp::boot_from_paths(&exe, Some(&assets), max_steps) {
        Ok(cpu) => {
            let st = cpu
                .host_state
                .as_ref()
                .and_then(|b| b.downcast_ref::<ShimState>())
                .expect("ShimState missing");
            println!("=== Pirates! Pure-Rust Recomp Boot Trace ===");
            println!(
                "last_block=0x{:08x} heap_cursor=0x{:08x} return_mismatches={}",
                cpu.eip, cpu.mem.heap_cursor, cpu.return_mismatches
            );
            println!(
                "steps={} halted={} exit_code={} unimpl_calls={} unsup_insns={} fpk_files={}",
                cpu.steps,
                cpu.halted,
                cpu.exit_code,
                cpu.unimplemented_hits,
                cpu.unsupported_insns,
                st.vfs.files.len()
            );
            println!(
                "regs: eax=0x{:08x} ebx=0x{:08x} ecx=0x{:08x} edx=0x{:08x} esp=0x{:08x} ebp=0x{:08x}",
                cpu.eax, cpu.ebx, cpu.ecx, cpu.edx, cpu.esp, cpu.ebp
            );
            if let Some((va, mnem)) = cpu.last_unsupported {
                println!("last_unsupported: 0x{va:08x} ({mnem})");
            }
            if !cpu.unimpl_targets.is_empty() {
                let hexes: Vec<String> = cpu.unimpl_targets.iter().map(|v| format!("0x{v:08x}")).collect();
                println!("unimpl_targets ({}): [{}]", cpu.unimpl_targets.len(), hexes.join(", "));
            }
            println!(
                "d3d9_obj=0x{:08x} d3d9_dev=0x{:08x} d3d9_frames={} clear_color=0x{:08x} unmapped_reads={} unmapped_writes={}",
                st.d3d9_obj, st.d3d9_dev, st.frame_count, st.clear_color, cpu.mem.unmapped_reads, cpu.mem.unmapped_writes
            );
            let (submits,triangles)=st.draw_counts();
            let fb=pirates_recomp::input::global_fb().lock().unwrap();
            let different=fb.pixels.first().map_or(0, |first|fb.pixels.iter().filter(|p|*p!=first).count());
            println!("draws={submits} rasterized_triangles={triangles} presented_seq={} nonuniform_pixels={different}",fb.frame_seq);
            if fb.frame_seq!=0 {
                if let Some(out)=args.get(4) {
                    let mut ppm=format!("P6\n{} {}\n255\n",fb.width,fb.height).into_bytes();
                    for &p in &fb.pixels {ppm.extend([(p>>16)as u8,(p>>8)as u8,p as u8]);}
                    std::fs::write(out,ppm).expect("write presented frame");
                }
            }
            drop(fb);
            let mut counts: Vec<_> = st.call_counts.iter().collect();
            counts.sort_by(|a, b| a.0.cmp(b.0));
            println!("--- All Unique Shim Calls ({}) ---", counts.len());
            for (k, v) in counts.iter() {
                println!("  {v:5} x {k}");
            }
            println!("--- Last {} Shim Calls ---", st.call_log.len().min(30));
            let start = st.call_log.len().saturating_sub(30);
            for (i, c) in st.call_log.iter().enumerate().skip(start) {
                println!("  [{i:03}] {c}");
            }
        }
        Err(e) => {
            eprintln!("Boot failed: {e}");
            std::process::exit(1);
        }
    }
}
