use iced_x86::{Decoder, DecoderOptions, FlowControl, Formatter, IntelFormatter, Mnemonic, OpKind};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fs;
use std::path::PathBuf;

struct PeImage {
    image_base: u32,
    entry_va: u32,
    text_va: u32,
    text_vsize: u32,
    rdata_va: u32,
    rdata_vsize: u32,
    data_va: u32,
    data_vsize: u32,
    mem: Vec<u8>,
}

fn read_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn read_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

impl PeImage {
    fn load(path: &PathBuf) -> Result<Self, Box<dyn std::error::Error>> {
        let raw = fs::read(path)?;
        let pe_off = read_u32(&raw, 0x3C) as usize;
        let num_sec = read_u16(&raw, pe_off + 6) as usize;
        let opt_size = read_u16(&raw, pe_off + 20) as usize;
        let opt_off = pe_off + 24;
        let entry_rva = read_u32(&raw, opt_off + 16);
        let image_base = read_u32(&raw, opt_off + 28);
        let size_of_image = read_u32(&raw, opt_off + 56) as usize;
        let size_of_headers = read_u32(&raw, opt_off + 60) as usize;

        let mut mem = vec![0u8; size_of_image];
        let hdr_len = size_of_headers.min(raw.len()).min(mem.len());
        mem[..hdr_len].copy_from_slice(&raw[..hdr_len]);

        let sec_table = opt_off + opt_size;
        let mut text_va = 0;
        let mut text_vsize = 0;
        let mut rdata_va = 0;
        let mut rdata_vsize = 0;
        let mut data_va = 0;
        let mut data_vsize = 0;

        for i in 0..num_sec {
            let off = sec_table + i * 40;
            let name = String::from_utf8_lossy(&raw[off..off + 8])
                .trim_end_matches('\0')
                .to_string();
            let vsize = read_u32(&raw, off + 8);
            let vaddr = read_u32(&raw, off + 12);
            let rsize = read_u32(&raw, off + 16);
            let rptr = read_u32(&raw, off + 20);
            let copy_len = (rsize.min(vsize) as usize)
                .min(raw.len().saturating_sub(rptr as usize))
                .min(mem.len().saturating_sub(vaddr as usize));
            mem[vaddr as usize..vaddr as usize + copy_len]
                .copy_from_slice(&raw[rptr as usize..rptr as usize + copy_len]);
            match name.as_str() {
                ".text" => {
                    text_va = image_base + vaddr;
                    text_vsize = vsize;
                }
                ".rdata" => {
                    rdata_va = image_base + vaddr;
                    rdata_vsize = vsize;
                }
                ".data" => {
                    data_va = image_base + vaddr;
                    data_vsize = vsize;
                }
                _ => {}
            }
        }

        Ok(Self {
            image_base,
            entry_va: image_base + entry_rva,
            text_va,
            text_vsize,
            rdata_va,
            rdata_vsize,
            data_va,
            data_vsize,
            mem,
        })
    }

    fn in_text(&self, va: u32) -> bool {
        va >= self.text_va && va < self.text_va + self.text_vsize
    }

    fn slice_at(&self, va: u32) -> Option<&[u8]> {
        if !self.in_text(va) {
            return None;
        }
        let off = (va - self.image_base) as usize;
        let end = (self.text_va + self.text_vsize - self.image_base) as usize;
        Some(&self.mem[off..end])
    }
}

fn looks_like_func_start(mem: &[u8], off: usize) -> bool {
    if off + 2 >= mem.len() {
        return false;
    }
    let b0 = mem[off];
    let b1 = mem[off + 1];
    matches!(
        (b0, b1),
        (0x55, 0x8B)
            | (0x53, _)
            | (0x56, _)
            | (0x57, _)
            | (0x51, _)
            | (0x83, 0xEC)
            | (0x81, 0xEC)
            | (0x6A, _)
            | (0x68, _)
            | (0x8B, _)
            | (0xA1, _)
            | (0x33, _)
            | (0xB8, _)
            | (0xE9, _)
            | (0xFF, 0x25)
            | (0xD9, _)
            | (0xC3, _)
            | (0xC2, _)
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    let exe_path = args
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"..\Pirates!.exe"));
    let img = PeImage::load(&exe_path)?;

    // Dump entry point function
    let mut fmt = IntelFormatter::new();
    println!("=== OEP 0x{:08x} ===", img.entry_va);
    if let Some(bytes) = img.slice_at(img.entry_va) {
        let mut dec = Decoder::with_ip(32, bytes, img.entry_va as u64, DecoderOptions::NONE);
        for _ in 0..90 {
            if !dec.can_decode() {
                break;
            }
            let insn = dec.decode();
            let mut s = String::new();
            fmt.format(&insn, &mut s);
            println!("  0x{:08x}: {}", insn.ip(), s);
            if insn.flow_control() == FlowControl::Return {
                break;
            }
        }
    }

    // Seed function starts from OEP + .rdata/.data pointers + aligned prologues
    let mut seeds: BTreeSet<u32> = BTreeSet::new();
    seeds.insert(img.entry_va);

    for &(sec_va, sec_vsize) in &[(img.rdata_va, img.rdata_vsize), (img.data_va, img.data_vsize)] {
        let start = (sec_va - img.image_base) as usize;
        let end = start + sec_vsize as usize;
        let mut o = start;
        while o + 4 <= end {
            let val = read_u32(&img.mem, o);
            if img.in_text(val) {
                let toff = (val - img.image_base) as usize;
                if looks_like_func_start(&img.mem, toff) {
                    seeds.insert(val);
                }
            }
            o += 4;
        }
    }

    // Recursive descent across all seeds and discovered call/branch targets
    let mut visited_insns: BTreeSet<u32> = BTreeSet::new();
    let mut func_entries: BTreeSet<u32> = seeds.clone();
    let mut work: VecDeque<u32> = seeds.iter().copied().collect();
    let mut mnemonics: BTreeMap<String, usize> = BTreeMap::new();
    let mut invalid_count = 0usize;

    while let Some(mut pc) = work.pop_front() {
        if visited_insns.contains(&pc) || !img.in_text(pc) {
            continue;
        }
        let Some(bytes) = img.slice_at(pc) else { continue };
        let mut dec = Decoder::with_ip(32, bytes, pc as u64, DecoderOptions::NONE);
        while dec.can_decode() {
            pc = dec.ip() as u32;
            if visited_insns.contains(&pc) || !img.in_text(pc) {
                break;
            }
            let insn = dec.decode();
            if insn.is_invalid() {
                invalid_count += 1;
                break;
            }
            visited_insns.insert(pc);
            *mnemonics.entry(format!("{:?}", insn.mnemonic())).or_insert(0) += 1;

            // Check memory/immediate operands for code pointers (e.g. push offset callback)
            for i in 0..insn.op_count() {
                if insn.op_kind(i) == OpKind::Immediate32 {
                    let imm = insn.immediate32();
                    if img.in_text(imm) {
                        let toff = (imm - img.image_base) as usize;
                        if looks_like_func_start(&img.mem, toff) && func_entries.insert(imm) {
                            work.push_back(imm);
                        }
                    }
                }
            }

            match insn.flow_control() {
                FlowControl::Call => {
                    let tgt = insn.near_branch32();
                    if tgt != 0 && img.in_text(tgt) {
                        func_entries.insert(tgt);
                        if !visited_insns.contains(&tgt) {
                            work.push_back(tgt);
                        }
                    }
                }
                FlowControl::ConditionalBranch => {
                    let tgt = insn.near_branch32();
                    if tgt != 0 && img.in_text(tgt) && !visited_insns.contains(&tgt) {
                        work.push_back(tgt);
                    }
                }
                FlowControl::UnconditionalBranch => {
                    let tgt = insn.near_branch32();
                    if tgt != 0 && img.in_text(tgt) && !visited_insns.contains(&tgt) {
                        work.push_back(tgt);
                    }
                    break;
                }
                FlowControl::Return
                | FlowControl::IndirectBranch
                | FlowControl::Exception
                | FlowControl::Interrupt => {
                    break;
                }
                _ => {}
            }
        }
    }

    let mut ranked: Vec<_> = mnemonics.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));

    println!("\n=== CFG / ISA SUMMARY ===");
    println!("Discovered function entries: {}", func_entries.len());
    println!("Decoded reachable instructions: {}", visited_insns.len());
    println!("Unique mnemonics: {} (invalid stops: {})", ranked.len(), invalid_count);
    println!("Top 60 mnemonics:");
    for (m, c) in ranked.iter().take(60) {
        println!("  {m:<14} {c}");
    }
    println!("Remaining mnemonics (61..):");
    let rest: Vec<String> = ranked.iter().skip(60).map(|(m, c)| format!("{m}({c})")).collect();
    println!("  {}", rest.join(", "));
    Ok(())
}
