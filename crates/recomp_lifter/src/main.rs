use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic, OpKind, Register};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::env;
use std::fs;
use std::path::PathBuf;

struct PeInfo {
    image_base: u32,
    entry_va: u32,
    text_va_start: u32,
    text_va_end: u32,
    text_bytes: Vec<u8>,
    data_sections: Vec<(u32, Vec<u8>)>,
    imports: Vec<(u32, String, String)>,
}

fn read_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn read_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn read_cstr(b: &[u8], o: usize) -> String {
    let mut e = o;
    while e < b.len() && b[e] != 0 {
        e += 1;
    }
    String::from_utf8_lossy(&b[o..e]).into_owned()
}

fn load_pe(path: &PathBuf) -> Result<PeInfo, Box<dyn std::error::Error>> {
    let data = fs::read(path)?;
    let pe_off = read_u32(&data, 0x3C) as usize;
    let num_sec = read_u16(&data, pe_off + 6) as usize;
    let opt_sz = read_u16(&data, pe_off + 20) as usize;
    let opt_off = pe_off + 24;
    let entry_rva = read_u32(&data, opt_off + 16);
    let image_base = read_u32(&data, opt_off + 28);
    let import_rva = read_u32(&data, opt_off + 96 + 8);

    struct Sec {
        name: String,
        vsize: u32,
        va: u32,
        rsize: u32,
        rptr: u32,
    }
    let sec_table = opt_off + opt_sz;
    let mut secs = Vec::new();
    for i in 0..num_sec {
        let o = sec_table + i * 40;
        let name = String::from_utf8_lossy(&data[o..o + 8])
            .trim_end_matches('\0')
            .to_string();
        secs.push(Sec {
            name,
            vsize: read_u32(&data, o + 8),
            va: read_u32(&data, o + 12),
            rsize: read_u32(&data, o + 16),
            rptr: read_u32(&data, o + 20),
        });
    }

    let rva_to_off = |rva: u32| -> Option<usize> {
        for s in &secs {
            let span = s.vsize.max(s.rsize);
            if rva >= s.va && rva < s.va + span {
                let d = rva - s.va;
                if d < s.rsize {
                    return Some((s.rptr + d) as usize);
                }
            }
        }
        None
    };

    let mut imports = Vec::new();
    if import_rva != 0 {
        if let Some(mut desc) = rva_to_off(import_rva) {
            loop {
                let ilt = read_u32(&data, desc);
                let name_rva = read_u32(&data, desc + 12);
                let iat = read_u32(&data, desc + 16);
                if ilt == 0 && name_rva == 0 && iat == 0 {
                    break;
                }
                let dll = rva_to_off(name_rva)
                    .map(|o| read_cstr(&data, o))
                    .unwrap_or_else(|| "UNKNOWN.dll".to_string());
                let thunk_rva = if ilt != 0 { ilt } else { iat };
                if let Some(mut toff) = rva_to_off(thunk_rva) {
                    let mut idx = 0u32;
                    loop {
                        let v = read_u32(&data, toff);
                        if v == 0 {
                            break;
                        }
                        let iat_va = image_base + iat + idx * 4;
                        let fname = if (v & 0x8000_0000) != 0 {
                            format!("ord_{}", v & 0xFFFF)
                        } else if let Some(ho) = rva_to_off(v) {
                            read_cstr(&data, ho + 2)
                        } else {
                            format!("rva_0x{v:x}")
                        };
                        imports.push((iat_va, dll.clone(), fname));
                        toff += 4;
                        idx += 1;
                    }
                }
                desc += 20;
            }
        }
    }

    let text = secs.iter().find(|s| s.name == ".text").ok_or("No .text")?;
    let tstart = text.rptr as usize;
    let tlen = text.vsize.min(text.rsize) as usize;

    let mut data_sections = Vec::new();
    for s in &secs {
        if s.name != ".text" && s.rsize > 0 {
            let st = s.rptr as usize;
            let ln = s.vsize.min(s.rsize) as usize;
            if st + ln <= data.len() {
                data_sections.push((image_base + s.va, data[st..st + ln].to_vec()));
            }
        }
    }

    Ok(PeInfo {
        image_base,
        entry_va: image_base + entry_rva,
        text_va_start: image_base + text.va,
        text_va_end: image_base + text.va + tlen as u32,
        text_bytes: data[tstart..tstart + tlen].to_vec(),
        data_sections,
        imports,
    })
}

fn is_valid_code_start(pe: &PeInfo, va: u32) -> bool {
    if va < pe.text_va_start || va + 2 >= pe.text_va_end {
        return false;
    }
    let off = (va - pe.text_va_start) as usize;
    let b0 = pe.text_bytes[off];
    if b0 == 0xCC || b0 == 0x00 {
        return false;
    }
    let slice = &pe.text_bytes[off..(off + 32).min(pe.text_bytes.len())];
    let mut dec = Decoder::with_ip(32, slice, va as u64, DecoderOptions::NONE);
    let insn = dec.decode();
    !insn.is_invalid() && insn.mnemonic() != Mnemonic::Int3
}

fn discover_all_functions(pe: &PeInfo, seed_vas: &BTreeSet<u32>) -> BTreeSet<u32> {
    let mut funcs = seed_vas.clone();
    funcs.insert(pe.entry_va);

    // 1. Scan .rdata/.data/.rsrc aligned 32-bit pointers into .text (catches ALL .CRT$XCU initterm thunks & vtables)
    for (_, sec_bytes) in &pe.data_sections {
        for off in (0..sec_bytes.len().saturating_sub(4)).step_by(4) {
            let ptr = read_u32(sec_bytes, off);
            if ptr >= pe.text_va_start && ptr < pe.text_va_end && is_valid_code_start(pe, ptr) {
                funcs.insert(ptr);
            }
        }
    }

    // 2. Recursive descent across all discovered functions
    let mut queue: VecDeque<u32> = funcs.iter().copied().collect();
    let mut visited_blocks: BTreeSet<u32> = BTreeSet::new();

    while let Some(start_va) = queue.pop_front() {
        if start_va < pe.text_va_start || start_va >= pe.text_va_end || !visited_blocks.insert(start_va) {
            continue;
        }
        let off = (start_va - pe.text_va_start) as usize;
        let slice = &pe.text_bytes[off..];
        let mut dec = Decoder::with_ip(32, slice, start_va as u64, DecoderOptions::NONE);
        let mut count = 0usize;
        while dec.can_decode() && count < 3000 {
            let insn = dec.decode();
            count += 1;
            if insn.is_invalid() {
                break;
            }
            for op_i in 0..insn.op_count() {
                if insn.op_kind(op_i) == OpKind::Immediate32 {
                    let imm = insn.immediate32();
                    if imm >= pe.text_va_start && imm < pe.text_va_end && is_valid_code_start(pe, imm) {
                        if funcs.insert(imm) {
                            queue.push_back(imm);
                        }
                    }
                }
            }
            match insn.mnemonic() {
                Mnemonic::Call => {
                    if matches!(insn.op0_kind(), OpKind::NearBranch32 | OpKind::NearBranch16) {
                        let t = insn.near_branch32();
                        if t >= pe.text_va_start && t < pe.text_va_end && funcs.insert(t) {
                            queue.push_back(t);
                        }
                    }
                }
                Mnemonic::Jmp => {
                    // MSVC switch tables live in .text as well as .rdata.
                    // Decode their case destinations instead of treating the
                    // indirect jump as a return from the guest routine.
                    if insn.op0_kind() == OpKind::Memory && insn.memory_base() == Register::None
                        && insn.memory_index() != Register::None && insn.memory_index_scale() == 4 {
                        let table = insn.memory_displacement32();
                        if let Some(offset) = table.checked_sub(pe.text_va_start) {
                            if let Some(bytes) = pe.text_bytes.get(offset as usize..) {
                                for word in bytes.chunks_exact(4) {
                                    let dst = read_u32(word, 0);
                                    if !(pe.text_va_start..pe.text_va_end).contains(&dst) { break; }
                                    if funcs.insert(dst) { queue.push_back(dst); }
                                }
                            }
                        }
                    }
                    if matches!(insn.op0_kind(), OpKind::NearBranch32 | OpKind::NearBranch16) {
                        let t = insn.near_branch32();
                        if t >= pe.text_va_start && t < pe.text_va_end {
                            if t < start_va || t > start_va + 0x2000 {
                                if funcs.insert(t) {
                                    queue.push_back(t);
                                }
                            } else {
                                queue.push_back(t);
                            }
                        }
                    }
                    break;
                }
                Mnemonic::Ret | Mnemonic::Int3 => break,
                _ => {
                    if jcc_cond(insn.mnemonic()).is_some() {
                        let t = insn.near_branch32();
                        if t >= pe.text_va_start && t < pe.text_va_end {
                            queue.push_back(t);
                        }
                    }
                }
            }
        }
    }

    funcs
}

fn reg_read(r: Register) -> Option<(&'static str, u8)> {
    Some(match r {
        Register::EAX => ("cpu.eax", 32),
        Register::ECX => ("cpu.ecx", 32),
        Register::EDX => ("cpu.edx", 32),
        Register::EBX => ("cpu.ebx", 32),
        Register::ESP => ("cpu.esp", 32),
        Register::EBP => ("cpu.ebp", 32),
        Register::ESI => ("cpu.esi", 32),
        Register::EDI => ("cpu.edi", 32),
        Register::AX => ("cpu.ax()", 16),
        Register::CX => ("cpu.cx()", 16),
        Register::DX => ("cpu.dx()", 16),
        Register::BX => ("cpu.bx()", 16),
        Register::SP => ("cpu.sp()", 16),
        Register::BP => ("cpu.bp()", 16),
        Register::SI => ("cpu.si()", 16),
        Register::DI => ("cpu.di()", 16),
        Register::AL => ("cpu.al()", 8),
        Register::CL => ("cpu.cl()", 8),
        Register::DL => ("cpu.dl()", 8),
        Register::BL => ("cpu.bl()", 8),
        Register::AH => ("cpu.ah()", 8),
        Register::CH => ("cpu.ch()", 8),
        Register::DH => ("cpu.dh()", 8),
        Register::BH => ("cpu.bh()", 8),
        _ => return None,
    })
}

fn reg_write(r: Register, expr: &str) -> Option<String> {
    Some(match r {
        Register::EAX => format!("cpu.eax = {expr};"),
        Register::ECX => format!("cpu.ecx = {expr};"),
        Register::EDX => format!("cpu.edx = {expr};"),
        Register::EBX => format!("cpu.ebx = {expr};"),
        Register::ESP => format!("cpu.esp = {expr};"),
        Register::EBP => format!("cpu.ebp = {expr};"),
        Register::ESI => format!("cpu.esi = {expr};"),
        Register::EDI => format!("cpu.edi = {expr};"),
        Register::AX => format!("cpu.set_ax({expr});"),
        Register::CX => format!("cpu.set_cx({expr});"),
        Register::DX => format!("cpu.set_dx({expr});"),
        Register::BX => format!("cpu.set_bx({expr});"),
        Register::SP => format!("cpu.set_sp({expr});"),
        Register::BP => format!("cpu.set_bp({expr});"),
        Register::SI => format!("cpu.set_si({expr});"),
        Register::DI => format!("cpu.set_di({expr});"),
        Register::AL => format!("cpu.set_al({expr});"),
        Register::CL => format!("cpu.set_cl({expr});"),
        Register::DL => format!("cpu.set_dl({expr});"),
        Register::BL => format!("cpu.set_bl({expr});"),
        Register::AH => format!("cpu.set_ah({expr});"),
        Register::CH => format!("cpu.set_ch({expr});"),
        Register::DH => format!("cpu.set_dh({expr});"),
        Register::BH => format!("cpu.set_bh({expr});"),
        _ => return None,
    })
}

fn xmm_idx(r: Register) -> Option<usize> {
    Some(match r {
        Register::XMM0 => 0, Register::XMM1 => 1, Register::XMM2 => 2, Register::XMM3 => 3,
        Register::XMM4 => 4, Register::XMM5 => 5, Register::XMM6 => 6, Register::XMM7 => 7,
        _ => return None,
    })
}

fn mm_idx(r: Register) -> Option<usize> {
    Some(match r {
        Register::MM0 => 0, Register::MM1 => 1, Register::MM2 => 2, Register::MM3 => 3,
        Register::MM4 => 4, Register::MM5 => 5, Register::MM6 => 6, Register::MM7 => 7,
        _ => return None,
    })
}

fn fpu_reg_idx(r: Register) -> Option<usize> {
    Some(match r {
        Register::ST0 => 0, Register::ST1 => 1, Register::ST2 => 2, Register::ST3 => 3,
        Register::ST4 => 4, Register::ST5 => 5, Register::ST6 => 6, Register::ST7 => 7,
        _ => return None,
    })
}

fn mem_addr_expr(insn: &Instruction) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if insn.segment_prefix() == Register::FS {
        parts.push("cpu.fs_base".to_string());
    }
    let base = insn.memory_base();
    if base != Register::None {
        let (r, sz) = reg_read(base)?;
        if sz != 32 { return None; }
        parts.push(r.to_string());
    }
    let idx = insn.memory_index();
    if idx != Register::None {
        let (r, sz) = reg_read(idx)?;
        if sz != 32 { return None; }
        let scale = insn.memory_index_scale();
        if scale == 1 {
            parts.push(r.to_string());
        } else {
            parts.push(format!("{r}.wrapping_mul({scale}u32)"));
        }
    }
    let disp = insn.memory_displacement32();
    if disp != 0 || parts.is_empty() {
        parts.push(format!("0x{disp:08x}u32"));
    }
    let mut expr = parts[0].clone();
    for p in &parts[1..] {
        expr = format!("{expr}.wrapping_add({p})");
    }
    Some(expr)
}

fn mem_bits(insn: &Instruction) -> Option<u8> {
    match insn.memory_size().size() {
        1 => Some(8),
        2 => Some(16),
        4 => Some(32),
        8 => Some(64),
        _ => None,
    }
}

fn op_bits(insn: &Instruction, op: u32) -> Option<u8> {
    match insn.op_kind(op) {
        OpKind::Register => reg_read(insn.op_register(op)).map(|(_, b)| b),
        OpKind::Memory => mem_bits(insn),
        OpKind::Immediate8 => Some(8),
        OpKind::Immediate16 => Some(16),
        OpKind::Immediate32 | OpKind::Immediate8to32 => Some(32),
        OpKind::Immediate8to16 => Some(16),
        _ => None,
    }
}

fn read_op(insn: &Instruction, op: u32, want_bits: u8) -> Option<String> {
    match insn.op_kind(op) {
        OpKind::Register => {
            let (r, b) = reg_read(insn.op_register(op))?;
            if b == want_bits { Some(r.to_string()) } else { None }
        }
        OpKind::Memory => {
            let addr = mem_addr_expr(insn)?;
            match want_bits {
                8 => Some(format!("cpu.mem.read_u8({addr})")),
                16 => Some(format!("cpu.mem.read_u16({addr})")),
                32 => Some(format!("cpu.mem.read_u32({addr})")),
                _ => None,
            }
        }
        OpKind::Immediate8 => Some(match want_bits {
            8 => format!("0x{:02x}u8", insn.immediate8()),
            16 => format!("0x{:04x}u16", insn.immediate8() as u16),
            32 => format!("0x{:08x}u32", insn.immediate8() as u32),
            _ => return None,
        }),
        OpKind::Immediate16 => Some(match want_bits {
            16 => format!("0x{:04x}u16", insn.immediate16()),
            32 => format!("0x{:08x}u32", insn.immediate16() as u32),
            _ => return None,
        }),
        OpKind::Immediate32 => Some(format!("0x{:08x}u32", insn.immediate32())),
        OpKind::Immediate8to16 => Some(format!("0x{:04x}u16", insn.immediate8to16() as u16)),
        OpKind::Immediate8to32 => Some(format!("0x{:08x}u32", insn.immediate8to32() as u32)),
        _ => None,
    }
}

fn write_op(insn: &Instruction, op: u32, bits: u8, val_expr: &str) -> Option<String> {
    match insn.op_kind(op) {
        OpKind::Register => reg_write(insn.op_register(op), val_expr),
        OpKind::Memory => {
            let addr = mem_addr_expr(insn)?;
            match bits {
                8 => Some(format!("cpu.mem.write_u8({addr}, {val_expr});")),
                16 => Some(format!("cpu.mem.write_u16({addr}, {val_expr});")),
                32 => Some(format!("cpu.mem.write_u32({addr}, {val_expr});")),
                _ => None,
            }
        }
        _ => None,
    }
}

fn jcc_cond(m: Mnemonic) -> Option<&'static str> {
    Some(match m {
        Mnemonic::Jo => "cpu.cond_o()",
        Mnemonic::Jno => "cpu.cond_no()",
        Mnemonic::Jb => "cpu.cond_b()",
        Mnemonic::Jae => "cpu.cond_ae()",
        Mnemonic::Je => "cpu.cond_e()",
        Mnemonic::Jne => "cpu.cond_ne()",
        Mnemonic::Jbe => "cpu.cond_be()",
        Mnemonic::Ja => "cpu.cond_a()",
        Mnemonic::Js => "cpu.cond_s()",
        Mnemonic::Jns => "cpu.cond_ns()",
        Mnemonic::Jp => "cpu.cond_p()",
        Mnemonic::Jnp => "cpu.cond_np()",
        Mnemonic::Jl => "cpu.cond_l()",
        Mnemonic::Jge => "cpu.cond_ge()",
        Mnemonic::Jle => "cpu.cond_le()",
        Mnemonic::Jg => "cpu.cond_g()",
        _ => return None,
    })
}

fn cmov_cond(m: Mnemonic) -> Option<&'static str> {
    Some(match m {
        Mnemonic::Cmovo => "cpu.cond_o()",
        Mnemonic::Cmovno => "cpu.cond_no()",
        Mnemonic::Cmovb => "cpu.cond_b()",
        Mnemonic::Cmovae => "cpu.cond_ae()",
        Mnemonic::Cmove => "cpu.cond_e()",
        Mnemonic::Cmovne => "cpu.cond_ne()",
        Mnemonic::Cmovbe => "cpu.cond_be()",
        Mnemonic::Cmova => "cpu.cond_a()",
        Mnemonic::Cmovs => "cpu.cond_s()",
        Mnemonic::Cmovns => "cpu.cond_ns()",
        Mnemonic::Cmovp => "cpu.cond_p()",
        Mnemonic::Cmovnp => "cpu.cond_np()",
        Mnemonic::Cmovl => "cpu.cond_l()",
        Mnemonic::Cmovge => "cpu.cond_ge()",
        Mnemonic::Cmovle => "cpu.cond_le()",
        Mnemonic::Cmovg => "cpu.cond_g()",
        _ => return None,
    })
}

fn setcc_cond(m: Mnemonic) -> Option<&'static str> {
    Some(match m {
        Mnemonic::Seto => "cpu.cond_o()",
        Mnemonic::Setno => "cpu.cond_no()",
        Mnemonic::Setb => "cpu.cond_b()",
        Mnemonic::Setae => "cpu.cond_ae()",
        Mnemonic::Sete => "cpu.cond_e()",
        Mnemonic::Setne => "cpu.cond_ne()",
        Mnemonic::Setbe => "cpu.cond_be()",
        Mnemonic::Seta => "cpu.cond_a()",
        Mnemonic::Sets => "cpu.cond_s()",
        Mnemonic::Setns => "cpu.cond_ns()",
        Mnemonic::Setp => "cpu.cond_p()",
        Mnemonic::Setnp => "cpu.cond_np()",
        Mnemonic::Setl => "cpu.cond_l()",
        Mnemonic::Setge => "cpu.cond_ge()",
        Mnemonic::Setle => "cpu.cond_le()",
        Mnemonic::Setg => "cpu.cond_g()",
        _ => return None,
    })
}

fn lift_insn(
    insn: &Instruction,
    func_start: u32,
    func_end: u32,
    local_labels: &BTreeSet<u32>,
) -> Option<String> {
    let next_va = insn.next_ip32();
    let m = insn.mnemonic();

    if let Some(cond) = jcc_cond(m) {
        let tgt = insn.near_branch32();
        let edge = |va| if local_labels.contains(&va) {
            format!("pc = 0x{va:08x}; continue;")
        } else {
            format!("cpu.tail = Some(0x{va:08x}); return;")
        };
        return Some(format!("if {cond} {{ {} }} else {{ {} }}", edge(tgt), edge(next_va)));
    }

    if is_loop(m) {
        let tgt = insn.near_branch32();
        let edge = |va| if local_labels.contains(&va) {
            format!("pc = 0x{va:08x}; continue;")
        } else {
            format!("cpu.tail = Some(0x{va:08x}); return;")
        };
        let test = match m {
            Mnemonic::Jecxz => "cpu.ecx == 0",
            Mnemonic::Loope => "{ cpu.ecx = cpu.ecx.wrapping_sub(1); cpu.ecx != 0 && cpu.zf() }",
            Mnemonic::Loopne => "{ cpu.ecx = cpu.ecx.wrapping_sub(1); cpu.ecx != 0 && !cpu.zf() }",
            _ => "{ cpu.ecx = cpu.ecx.wrapping_sub(1); cpu.ecx != 0 }",
        };
        return Some(format!("if {test} {{ {} }} else {{ {} }}", edge(tgt), edge(next_va)));
    }

    if let Some(cond) = cmov_cond(m) {
        let b = op_bits(insn, 0)?;
        let src = read_op(insn, 1, b)?;
        let w = write_op(insn, 0, b, "v")?;
        return Some(format!("if {cond} {{ let v = {src}; {w} }}"));
    }

    if let Some(cond) = setcc_cond(m) {
        let w = write_op(insn, 0, 8, "v")?;
        return Some(format!("{{ let v = if {cond} {{ 1u8 }} else {{ 0u8 }}; {w} }}"));
    }

    match m {
        Mnemonic::Nop | Mnemonic::Wait | Mnemonic::Fninit | Mnemonic::Fnclex | Mnemonic::Emms | Mnemonic::Femms | Mnemonic::Ffree => Some(String::new()),
        Mnemonic::Cld => Some("cpu.set_flag(FLAG_DF, false);".to_string()),
        Mnemonic::Std => Some("cpu.set_flag(FLAG_DF, true);".to_string()),
        Mnemonic::Clc => Some("cpu.set_flag(FLAG_CF, false);".to_string()),
        Mnemonic::Stc => Some("cpu.set_flag(FLAG_CF, true);".to_string()),
        Mnemonic::Cmc => Some("cpu.eflags ^= FLAG_CF;".to_string()),
        Mnemonic::Sahf => Some("cpu.sahf();".to_string()),
        Mnemonic::Lahf => Some("cpu.lahf();".to_string()),
        Mnemonic::Cpuid => Some("cpu.cpuid();".to_string()),
        Mnemonic::Rdtsc => Some("{ let t = cpu.steps.wrapping_mul(100); cpu.eax = t as u32; cpu.edx = (t >> 32) as u32; }".to_string()),
        Mnemonic::Int3 => Some("cpu.halted = true; return;".to_string()),

        Mnemonic::Jmp => {
            if matches!(insn.op0_kind(), OpKind::NearBranch32 | OpKind::NearBranch16) {
                let tgt = insn.near_branch32();
                if tgt >= func_start && tgt < func_end && local_labels.contains(&tgt) {
                    Some(format!("pc = 0x{tgt:08x}; continue;"))
                } else {
                    Some(format!("cpu.tail = Some(0x{tgt:08x}); return;"))
                }
            } else {
                let tgt = read_op(insn, 0, 32)?;
                Some(format!("{{ let t = {tgt}; if t >= 0x{func_start:08x} && t < 0x{func_end:08x} {{ pc = t; continue; }} cpu.tail = Some(t); return; }}"))
            }
        }

        Mnemonic::Call => {
            if matches!(insn.op0_kind(), OpKind::NearBranch32 | OpKind::NearBranch16) {
                let tgt = insn.near_branch32();
                Some(format!("cpu.push32(0x{next_va:08x}); cpu.dispatch_call(0x{tgt:08x}); if cpu.halted {{ return; }}"))
            } else {
                let tgt = read_op(insn, 0, 32)?;
                Some(format!("{{ let t = {tgt}; cpu.push32(0x{next_va:08x}); cpu.dispatch_call(t); if cpu.halted {{ return; }} }}"))
            }
        }

        Mnemonic::Ret => {
            if insn.op_count() == 1 {
                let imm = insn.immediate16() as u32;
                Some(format!("cpu.last_return = cpu.pop32(); cpu.esp = cpu.esp.wrapping_add({imm}u32); return;"))
            } else {
                Some("cpu.last_return = cpu.pop32(); return;".to_string())
            }
        }

        Mnemonic::Push => {
            let b = op_bits(insn, 0)?;
            if b == 32 {
                let v = read_op(insn, 0, 32)?;
                Some(format!("{{ let v = {v}; cpu.push32(v); }}"))
            } else if b == 16 {
                let v = read_op(insn, 0, 16)?;
                Some(format!("{{ let v = {v}; cpu.push16(v); }}"))
            } else if b == 8 {
                let v = insn.immediate8to32() as u32;
                Some(format!("cpu.push32(0x{v:08x}u32);"))
            } else { None }
        }

        Mnemonic::Pop => {
            let b = op_bits(insn, 0)?;
            if b == 32 {
                let w = write_op(insn, 0, 32, "v")?;
                Some(format!("{{ let v = cpu.pop32(); {w} }}"))
            } else if b == 16 {
                let w = write_op(insn, 0, 16, "v")?;
                Some(format!("{{ let v = cpu.pop16(); {w} }}"))
            } else { None }
        }

        Mnemonic::Pushad => Some("{ let sp = cpu.esp; cpu.push32(cpu.eax); cpu.push32(cpu.ecx); cpu.push32(cpu.edx); cpu.push32(cpu.ebx); cpu.push32(sp); cpu.push32(cpu.ebp); cpu.push32(cpu.esi); cpu.push32(cpu.edi); }".to_string()),
        Mnemonic::Popad => Some("{ cpu.edi = cpu.pop32(); cpu.esi = cpu.pop32(); cpu.ebp = cpu.pop32(); let _ = cpu.pop32(); cpu.ebx = cpu.pop32(); cpu.edx = cpu.pop32(); cpu.ecx = cpu.pop32(); cpu.eax = cpu.pop32(); }".to_string()),
        Mnemonic::Pushfd => Some("cpu.push32(cpu.eflags);".to_string()),
        Mnemonic::Popfd => Some("cpu.eflags = cpu.pop32();".to_string()),
        Mnemonic::Leave => Some("cpu.esp = cpu.ebp; cpu.ebp = cpu.pop32();".to_string()),
        Mnemonic::Cdq => Some("cpu.edx = if (cpu.eax as i32) < 0 { 0xFFFF_FFFF } else { 0 };".to_string()),
        Mnemonic::Cwde => Some("cpu.eax = (cpu.ax() as i16) as i32 as u32;".to_string()),
        Mnemonic::Cbw => Some("cpu.set_ax((cpu.al() as i8) as i16 as u16);".to_string()),
        Mnemonic::Cwd => Some("cpu.set_dx(if (cpu.ax() as i16) < 0 { 0xFFFF } else { 0 });".to_string()),

        Mnemonic::Bswap => {
            let r = insn.op_register(0);
            let (rr, b) = reg_read(r)?;
            if b != 32 { return None; }
            let w = reg_write(r, "v.swap_bytes()")?;
            Some(format!("{{ let v = {rr}; {w} }}"))
        }

        Mnemonic::Mov => {
            if insn.op0_kind() == OpKind::Register
                && insn.op1_kind() == OpKind::Register
                && insn.op_register(0) == insn.op_register(1)
            {
                return Some(String::new());
            }
            let b = op_bits(insn, 0)?;
            let src = read_op(insn, 1, b)?;
            let w = write_op(insn, 0, b, "v")?;
            Some(format!("{{ let v = {src}; {w} }}"))
        }

        Mnemonic::Movzx => {
            let db = op_bits(insn, 0)?;
            let sb = op_bits(insn, 1)?;
            let src = read_op(insn, 1, sb)?;
            let cast = match db { 16 => "s as u16", 32 => "s as u32", _ => return None };
            let w = write_op(insn, 0, db, "v")?;
            Some(format!("{{ let s = {src}; let v = {cast}; {w} }}"))
        }

        Mnemonic::Movsx => {
            let db = op_bits(insn, 0)?;
            let sb = op_bits(insn, 1)?;
            let src = read_op(insn, 1, sb)?;
            let cast = match (sb, db) {
                (8, 16) => "(s as i8) as i16 as u16",
                (8, 32) => "(s as i8) as i32 as u32",
                (16, 32) => "(s as i16) as i32 as u32",
                _ => return None,
            };
            let w = write_op(insn, 0, db, "v")?;
            Some(format!("{{ let s = {src}; let v = {cast}; {w} }}"))
        }

        Mnemonic::Lea => {
            let mut flat = *insn;
            flat.set_segment_prefix(Register::None);
            let addr = mem_addr_expr(&flat)?;
            let w = write_op(insn, 0, 32, "a")?;
            Some(format!("{{ let a = {addr}; {w} }}"))
        }

        Mnemonic::Xchg => {
            if insn.op0_kind() == OpKind::Register
                && insn.op1_kind() == OpKind::Register
                && insn.op_register(0) == insn.op_register(1)
            {
                return Some(String::new());
            }
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let bv = read_op(insn, 1, b)?;
            let wa = write_op(insn, 0, b, "vb")?;
            let wb = write_op(insn, 1, b, "va")?;
            Some(format!("{{ let va = {a}; let vb = {bv}; {wa} {wb} }}"))
        }

        Mnemonic::Xadd => {
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let bv = read_op(insn, 1, b)?;
            let fn_name = match b { 8 => "add8", 16 => "add16", 32 => "add32", _ => return None };
            let wa = write_op(insn, 0, b, "r")?;
            let wb = write_op(insn, 1, b, "va")?;
            Some(format!("{{ let va = {a}; let vb = {bv}; let r = cpu.{fn_name}(va, vb); {wa} {wb} }}"))
        }

        Mnemonic::Cmpxchg => {
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let bv = read_op(insn, 1, b)?;
            let fn_name = match b { 8 => "sub8", 16 => "sub16", 32 => "sub32", _ => return None };
            let acc = match b { 8 => "cpu.al()", 16 => "cpu.ax()", 32 => "cpu.eax", _ => return None };
            let wa = write_op(insn, 0, b, "vb")?;
            let wacc = match b {
                8 => reg_write(Register::AL, "va")?,
                16 => reg_write(Register::AX, "va")?,
                32 => reg_write(Register::EAX, "va")?,
                _ => return None,
            };
            Some(format!("{{ let va = {a}; let vb = {bv}; let ac = {acc}; let _ = cpu.{fn_name}(ac, va); if cpu.cond_e() {{ {wa} }} else {{ {wacc} }} }}"))
        }

        Mnemonic::Add | Mnemonic::Sub | Mnemonic::Adc | Mnemonic::Sbb => {
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let bv = read_op(insn, 1, b)?;
            let fn_name = match (m, b) {
                (Mnemonic::Add, 8) => "add8", (Mnemonic::Add, 16) => "add16", (Mnemonic::Add, 32) => "add32",
                (Mnemonic::Sub, 8) => "sub8", (Mnemonic::Sub, 16) => "sub16", (Mnemonic::Sub, 32) => "sub32",
                (Mnemonic::Adc, 8) => "adc8", (Mnemonic::Adc, 16) => "adc16", (Mnemonic::Adc, 32) => "adc32",
                (Mnemonic::Sbb, 8) => "sbb8", (Mnemonic::Sbb, 16) => "sbb16", (Mnemonic::Sbb, 32) => "sbb32",
                _ => return None,
            };
            let w = write_op(insn, 0, b, "r")?;
            Some(format!("{{ let a = {a}; let b = {bv}; let r = cpu.{fn_name}(a, b); {w} }}"))
        }

        Mnemonic::Cmp => {
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let bv = read_op(insn, 1, b)?;
            let fn_name = match b { 8 => "sub8", 16 => "sub16", 32 => "sub32", _ => return None };
            Some(format!("{{ let a = {a}; let b = {bv}; let _ = cpu.{fn_name}(a, b); }}"))
        }

        Mnemonic::Inc | Mnemonic::Dec => {
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let fn_name = match (m, b) {
                (Mnemonic::Inc, 8) => "inc8", (Mnemonic::Inc, 16) => "inc16", (Mnemonic::Inc, 32) => "inc32",
                (Mnemonic::Dec, 8) => "dec8", (Mnemonic::Dec, 16) => "dec16", (Mnemonic::Dec, 32) => "dec32",
                _ => return None,
            };
            let w = write_op(insn, 0, b, "r")?;
            Some(format!("{{ let a = {a}; let r = cpu.{fn_name}(a); {w} }}"))
        }

        Mnemonic::Neg => {
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let fn_name = match b { 8 => "sub8", 16 => "sub16", 32 => "sub32", _ => return None };
            let w = write_op(insn, 0, b, "r")?;
            Some(format!("{{ let a = {a}; let r = cpu.{fn_name}(0, a); {w} }}"))
        }

        Mnemonic::Not => {
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let w = write_op(insn, 0, b, "r")?;
            Some(format!("{{ let a = {a}; let r = !a; {w} }}"))
        }

        Mnemonic::And | Mnemonic::Or | Mnemonic::Xor => {
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let bv = read_op(insn, 1, b)?;
            let op_sym = match m { Mnemonic::And => "&", Mnemonic::Or => "|", _ => "^" };
            let lfn = match b { 8 => "logic8", 16 => "logic16", 32 => "logic32", _ => return None };
            let w = write_op(insn, 0, b, "r")?;
            Some(format!("{{ let a = {a}; let b = {bv}; let r = cpu.{lfn}(a {op_sym} b); {w} }}"))
        }

        Mnemonic::Test => {
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let bv = read_op(insn, 1, b)?;
            let lfn = match b { 8 => "logic8", 16 => "logic16", 32 => "logic32", _ => return None };
            Some(format!("{{ let a = {a}; let b = {bv}; let _ = cpu.{lfn}(a & b); }}"))
        }

        Mnemonic::Shl | Mnemonic::Shr | Mnemonic::Sar | Mnemonic::Rol | Mnemonic::Ror => {
            let b = op_bits(insn, 0)?;
            let a = read_op(insn, 0, b)?;
            let cnt = if insn.op1_kind() == OpKind::Register { "cpu.cl()".to_string() } else { format!("0x{:02x}u8", insn.immediate8()) };
            let sfn = match (m, b) {
                (Mnemonic::Shl, 32) => "shl32", (Mnemonic::Shr, 32) => "shr32", (Mnemonic::Sar, 32) => "sar32",
                (Mnemonic::Rol, 32) => "rol32", (Mnemonic::Ror, 32) => "ror32",
                (Mnemonic::Shl, 16) => "shl16", (Mnemonic::Shr, 16) => "shr16", (Mnemonic::Sar, 16) => "sar16",
                (Mnemonic::Shl, 8) => "shl8", (Mnemonic::Shr, 8) => "shr8", (Mnemonic::Sar, 8) => "sar8",
                (Mnemonic::Rol, 8) => "rol8", (Mnemonic::Ror, 8) => "ror8",
                (Mnemonic::Rol, 16) => "rol16", (Mnemonic::Ror, 16) => "ror16",
                _ => return None,
            };
            let w = write_op(insn, 0, b, "r")?;
            Some(format!("{{ let a = {a}; let c = {cnt}; let r = cpu.{sfn}(a, c); {w} }}"))
        }

        Mnemonic::Shld | Mnemonic::Shrd => {
            if op_bits(insn, 0) != Some(32) { return None; }
            let dst = read_op(insn, 0, 32)?;
            let src = read_op(insn, 1, 32)?;
            let cnt = if insn.op2_kind() == OpKind::Register { "cpu.cl()".to_string() } else { format!("0x{:02x}u8", insn.immediate8()) };
            let sfn = if m == Mnemonic::Shld { "shld32" } else { "shrd32" };
            let w = write_op(insn, 0, 32, "r")?;
            Some(format!("{{ let d = {dst}; let s = {src}; let c = {cnt}; let r = cpu.{sfn}(d, s, c); {w} }}"))
        }

        Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc => {
            if op_bits(insn, 0) != Some(32) { return None; }
            let a = read_op(insn, 0, 32)?;
            let bit = read_op(insn, 1, op_bits(insn, 1)?)?;
            match m {
                Mnemonic::Bt => Some(format!("{{ let a = {a}; let k = ({bit} as u32) & 31; cpu.set_flag(FLAG_CF, ((a >> k) & 1) != 0); }}")),
                Mnemonic::Bts => {
                    let w = write_op(insn, 0, 32, "r")?;
                    Some(format!("{{ let a = {a}; let k = ({bit} as u32) & 31; cpu.set_flag(FLAG_CF, ((a >> k) & 1) != 0); let r = a | (1u32 << k); {w} }}"))
                }
                Mnemonic::Btr => {
                    let w = write_op(insn, 0, 32, "r")?;
                    Some(format!("{{ let a = {a}; let k = ({bit} as u32) & 31; cpu.set_flag(FLAG_CF, ((a >> k) & 1) != 0); let r = a & !(1u32 << k); {w} }}"))
                }
                Mnemonic::Btc => {
                    let w = write_op(insn, 0, 32, "r")?;
                    Some(format!("{{ let a = {a}; let k = ({bit} as u32) & 31; cpu.set_flag(FLAG_CF, ((a >> k) & 1) != 0); let r = a ^ (1u32 << k); {w} }}"))
                }
                _ => None,
            }
        }

        Mnemonic::Bsf | Mnemonic::Bsr => {
            if op_bits(insn, 0) != Some(32) { return None; }
            let src = read_op(insn, 1, 32)?;
            let w = write_op(insn, 0, 32, "idx")?;
            let expr = if m == Mnemonic::Bsf { "v.trailing_zeros()" } else { "31u32 - v.leading_zeros()" };
            Some(format!("{{ let v = {src}; if v == 0 {{ cpu.set_flag(FLAG_ZF, true); }} else {{ cpu.set_flag(FLAG_ZF, false); let idx = {expr}; {w} }} }}"))
        }

        Mnemonic::Mul => {
            let b = op_bits(insn, 0)?;
            let rhs = read_op(insn, 0, b)?;
            match b {
                32 => Some(format!("{{ let rhs = {rhs}; cpu.mul32(rhs); }}")),
                16 => Some(format!("{{ let rhs = {rhs}; cpu.mul16(rhs); }}")),
                8 => Some(format!("{{ let rhs = {rhs}; cpu.mul8(rhs); }}")),
                _ => None,
            }
        }

        Mnemonic::Imul => {
            let bits = op_bits(insn, 0)?;
            if !matches!(bits, 8 | 16 | 32) { return None; }
            if insn.op_count() == 1 {
                let rhs = read_op(insn, 0, bits)?;
                let f = match bits { 32 => "imul1_32", 16 => "imul1_16", _ => "imul1_8" };
                Some(format!("{{ let rhs = {rhs}; cpu.{f}(rhs); }}"))
            } else {
                let (x, y) = if insn.op_count() == 3 { (1, 2) } else { (0, 1) };
                let a = read_op(insn, x, bits)?;
                let b = read_op(insn, y, bits)?;
                let w = write_op(insn, 0, bits, "r")?;
                Some(format!("{{ let a = ({a}) as u32; let b = ({b}) as u32; let r = cpu.imul_trunc(a, b, {bits}) as u{bits}; {w} }}"))
            }
        }

        Mnemonic::Div => {
            if op_bits(insn, 0) == Some(32) {
                let rhs = read_op(insn, 0, 32)?;
                Some(format!("{{ let rhs = {rhs}; cpu.div32(rhs); }}"))
            } else { None }
        }

        Mnemonic::Idiv => {
            if op_bits(insn, 0) == Some(32) {
                let rhs = read_op(insn, 0, 32)?;
                Some(format!("{{ let rhs = {rhs}; cpu.idiv32(rhs); }}"))
            } else { None }
        }

        // String ops
        Mnemonic::Movsd if insn.code() == iced_x86::Code::Movsd_m32_m32 => {
            if insn.has_rep_prefix() {
                Some("{ let step: u32 = if cpu.df() { (-4i32) as u32 } else { 4 }; while cpu.ecx != 0 { let v = cpu.mem.read_u32(cpu.esi); cpu.mem.write_u32(cpu.edi, v); cpu.esi = cpu.esi.wrapping_add(step); cpu.edi = cpu.edi.wrapping_add(step); cpu.ecx -= 1; } }".to_string())
            } else {
                Some("{ let step: u32 = if cpu.df() { (-4i32) as u32 } else { 4 }; let v = cpu.mem.read_u32(cpu.esi); cpu.mem.write_u32(cpu.edi, v); cpu.esi = cpu.esi.wrapping_add(step); cpu.edi = cpu.edi.wrapping_add(step); }".to_string())
            }
        }
        Mnemonic::Movsw => {
            if insn.has_rep_prefix() {
                Some("{ let step: u32 = if cpu.df() { (-2i32) as u32 } else { 2 }; while cpu.ecx != 0 { let v = cpu.mem.read_u16(cpu.esi); cpu.mem.write_u16(cpu.edi, v); cpu.esi = cpu.esi.wrapping_add(step); cpu.edi = cpu.edi.wrapping_add(step); cpu.ecx -= 1; } }".to_string())
            } else {
                Some("{ let step: u32 = if cpu.df() { (-2i32) as u32 } else { 2 }; let v = cpu.mem.read_u16(cpu.esi); cpu.mem.write_u16(cpu.edi, v); cpu.esi = cpu.esi.wrapping_add(step); cpu.edi = cpu.edi.wrapping_add(step); }".to_string())
            }
        }
        Mnemonic::Movsb => {
            if insn.has_rep_prefix() {
                Some("{ let step: u32 = if cpu.df() { (-1i32) as u32 } else { 1 }; while cpu.ecx != 0 { let v = cpu.mem.read_u8(cpu.esi); cpu.mem.write_u8(cpu.edi, v); cpu.esi = cpu.esi.wrapping_add(step); cpu.edi = cpu.edi.wrapping_add(step); cpu.ecx -= 1; } }".to_string())
            } else {
                Some("{ let step: u32 = if cpu.df() { (-1i32) as u32 } else { 1 }; let v = cpu.mem.read_u8(cpu.esi); cpu.mem.write_u8(cpu.edi, v); cpu.esi = cpu.esi.wrapping_add(step); cpu.edi = cpu.edi.wrapping_add(step); }".to_string())
            }
        }
        Mnemonic::Stosd => {
            if insn.has_rep_prefix() {
                Some("{ let step: u32 = if cpu.df() { (-4i32) as u32 } else { 4 }; while cpu.ecx != 0 { cpu.mem.write_u32(cpu.edi, cpu.eax); cpu.edi = cpu.edi.wrapping_add(step); cpu.ecx -= 1; } }".to_string())
            } else {
                Some("{ let step: u32 = if cpu.df() { (-4i32) as u32 } else { 4 }; cpu.mem.write_u32(cpu.edi, cpu.eax); cpu.edi = cpu.edi.wrapping_add(step); }".to_string())
            }
        }
        Mnemonic::Stosw => {
            if insn.has_rep_prefix() {
                Some("{ let step: u32 = if cpu.df() { (-2i32) as u32 } else { 2 }; let a = cpu.ax(); while cpu.ecx != 0 { cpu.mem.write_u16(cpu.edi, a); cpu.edi = cpu.edi.wrapping_add(step); cpu.ecx -= 1; } }".to_string())
            } else {
                Some("{ let step: u32 = if cpu.df() { (-2i32) as u32 } else { 2 }; let a = cpu.ax(); cpu.mem.write_u16(cpu.edi, a); cpu.edi = cpu.edi.wrapping_add(step); }".to_string())
            }
        }
        Mnemonic::Stosb => {
            if insn.has_rep_prefix() {
                Some("{ let step: u32 = if cpu.df() { (-1i32) as u32 } else { 1 }; let a = cpu.al(); while cpu.ecx != 0 { cpu.mem.write_u8(cpu.edi, a); cpu.edi = cpu.edi.wrapping_add(step); cpu.ecx -= 1; } }".to_string())
            } else {
                Some("{ let step: u32 = if cpu.df() { (-1i32) as u32 } else { 1 }; let a = cpu.al(); cpu.mem.write_u8(cpu.edi, a); cpu.edi = cpu.edi.wrapping_add(step); }".to_string())
            }
        }
        Mnemonic::Cmpsb | Mnemonic::Cmpsw | Mnemonic::Cmpsd | Mnemonic::Scasb | Mnemonic::Scasw | Mnemonic::Scasd
            if !(0..insn.op_count()).any(|i| insn.op_kind(i) == OpKind::Register && xmm_idx(insn.op_register(i)).is_some()) =>
        {
            let (bytes, bits) = match m {
                Mnemonic::Cmpsb | Mnemonic::Scasb => (1u32, 8u32),
                Mnemonic::Cmpsw | Mnemonic::Scasw => (2, 16),
                _ => (4, 32),
            };
            let compare = matches!(m, Mnemonic::Cmpsb | Mnemonic::Cmpsw | Mnemonic::Cmpsd);
            let first = if compare {
                format!("cpu.mem.read_u{bits}(cpu.esi)")
            } else {
                match bits { 8 => "cpu.al()", 16 => "cpu.ax()", _ => "cpu.eax" }.to_string()
            };
            let advance = if compare { "cpu.esi = cpu.esi.wrapping_add(step); " } else { "" };
            let one = format!("let a = {first}; let b = cpu.mem.read_u{bits}(cpu.edi); let _ = cpu.sub{bits}(a, b); {advance}cpu.edi = cpu.edi.wrapping_add(step);");
            let step = format!("let step: u32 = if cpu.df() {{ (-{bytes}i32) as u32 }} else {{ {bytes} }};");
            Some(if insn.has_repe_prefix() || insn.has_repne_prefix() {
                let stop = if insn.has_repne_prefix() { "cpu.zf()" } else { "!cpu.zf()" };
                format!("{{ {step} while cpu.ecx != 0 {{ {one} cpu.ecx -= 1; if {stop} {{ break; }} }} }}")
            } else {
                format!("{{ {step} {one} }}")
            })
        }
        Mnemonic::Lodsb | Mnemonic::Lodsw | Mnemonic::Lodsd => {
            let (bytes, store) = match m {
                Mnemonic::Lodsb => (1u32, "{ let v = cpu.mem.read_u8(cpu.esi); cpu.set_al(v); }"),
                Mnemonic::Lodsw => (2, "{ let v = cpu.mem.read_u16(cpu.esi); cpu.set_ax(v); }"),
                _ => (4, "cpu.eax = cpu.mem.read_u32(cpu.esi);"),
            };
            let one = format!("{store} cpu.esi = cpu.esi.wrapping_add(step);");
            let step = format!("let step: u32 = if cpu.df() {{ (-{bytes}i32) as u32 }} else {{ {bytes} }};");
            Some(if insn.has_rep_prefix() {
                format!("{{ {step} while cpu.ecx != 0 {{ {one} cpu.ecx -= 1; }} }}")
            } else {
                format!("{{ {step} {one} }}")
            })
        }

        // ==================== x87 FPU ====================
        Mnemonic::Fldz => Some("cpu.fpu_push(0.0);".to_string()),
        Mnemonic::Fld1 => Some("cpu.fpu_push(1.0);".to_string()),
        Mnemonic::Fldpi => Some("cpu.fpu_push(std::f64::consts::PI);".to_string()),
        Mnemonic::Fldl2e => Some("cpu.fpu_push(std::f64::consts::LOG2_E);".to_string()),
        Mnemonic::Fldl2t => Some("cpu.fpu_push(std::f64::consts::LOG2_10);".to_string()),
        Mnemonic::Fldlg2 => Some("cpu.fpu_push(std::f64::consts::LOG10_2);".to_string()),
        Mnemonic::Fldln2 => Some("cpu.fpu_push(std::f64::consts::LN_2);".to_string()),
        Mnemonic::Fnstsw => Some("cpu.set_ax(cpu.fpu_sw);".to_string()),
        Mnemonic::Fnstcw => {
            let addr = mem_addr_expr(insn)?;
            Some(format!("{{ let a = {addr}; cpu.mem.write_u16(a, cpu.fpu_cw); }}"))
        }
        Mnemonic::Fldcw => {
            let addr = mem_addr_expr(insn)?;
            Some(format!("{{ let a = {addr}; cpu.fpu_cw = cpu.mem.read_u16(a); }}"))
        }
        Mnemonic::Fchs => Some("{ let v = -cpu.fpu_get(0); cpu.fpu_set(0, v); }".to_string()),
        Mnemonic::Fabs => Some("{ let v = cpu.fpu_get(0).abs(); cpu.fpu_set(0, v); }".to_string()),
        Mnemonic::Fsqrt => Some("{ let v = cpu.fpu_get(0).sqrt(); cpu.fpu_set(0, v); }".to_string()),
        Mnemonic::Fsin => Some("{ let v = cpu.fpu_get(0).sin(); cpu.fpu_set(0, v); }".to_string()),
        Mnemonic::Fcos => Some("{ let v = cpu.fpu_get(0).cos(); cpu.fpu_set(0, v); }".to_string()),
        Mnemonic::Fsincos => Some("{ let v = cpu.fpu_get(0); cpu.fpu_set(0, v.sin()); cpu.fpu_push(v.cos()); }".to_string()),
        Mnemonic::Fpatan => Some("{ let x = cpu.fpu_pop(); let y = cpu.fpu_get(0); cpu.fpu_set(0, y.atan2(x)); }".to_string()),
        Mnemonic::Fptan => Some("{ let v = cpu.fpu_get(0); cpu.fpu_set(0, v.tan()); cpu.fpu_push(1.0); }".to_string()),
        Mnemonic::Frndint => Some("{ let v = cpu.fpu_rint(cpu.fpu_get(0)); cpu.fpu_set(0, v); }".to_string()),
        Mnemonic::Fscale => Some("{ let v = cpu.fpu_get(0) * 2.0f64.powf(cpu.fpu_get(1).trunc()); cpu.fpu_set(0, v); }".to_string()),
        Mnemonic::Fyl2x => Some("{ let x = cpu.fpu_pop(); let y = cpu.fpu_get(0); cpu.fpu_set(0, y * x.log2()); }".to_string()),
        Mnemonic::F2xm1 => Some("{ let v = cpu.fpu_get(0).exp2() - 1.0; cpu.fpu_set(0, v); }".to_string()),
        Mnemonic::Fxch => {
            let idx = if insn.op_count() >= 1 { fpu_reg_idx(insn.op_register(insn.op_count() - 1)).unwrap_or(1) } else { 1 };
            Some(format!("{{ let a = cpu.fpu_get(0); let b = cpu.fpu_get({idx}); cpu.fpu_set(0, b); cpu.fpu_set({idx}, a); }}"))
        }
        Mnemonic::Fld => {
            if insn.op0_kind() == OpKind::Memory {
                let addr = mem_addr_expr(insn)?;
                match insn.memory_size().size() {
                    4 => Some(format!("{{ let a = {addr}; let v = f32::from_bits(cpu.mem.read_u32(a)) as f64; cpu.fpu_push(v); }}")),
                    8 => Some(format!("{{ let a = {addr}; let v = f64::from_bits(cpu.mem.read_u64(a)); cpu.fpu_push(v); }}")),
                    _ => None,
                }
            } else if let Some(idx) = fpu_reg_idx(insn.op_register(0)) {
                Some(format!("{{ let v = cpu.fpu_get({idx}); cpu.fpu_push(v); }}"))
            } else { None }
        }
        Mnemonic::Fild => {
            let addr = mem_addr_expr(insn)?;
            match insn.memory_size().size() {
                2 => Some(format!("{{ let a = {addr}; let v = (cpu.mem.read_u16(a) as i16) as f64; cpu.fpu_push(v); }}")),
                4 => Some(format!("{{ let a = {addr}; let v = (cpu.mem.read_u32(a) as i32) as f64; cpu.fpu_push(v); }}")),
                8 => Some(format!("{{ let a = {addr}; let v = (cpu.mem.read_u64(a) as i64) as f64; cpu.fpu_push(v); }}")),
                _ => None,
            }
        }
        Mnemonic::Fst => {
            if insn.op0_kind() == OpKind::Memory {
                let addr = mem_addr_expr(insn)?;
                match insn.memory_size().size() {
                    4 => Some(format!("{{ let a = {addr}; let v = cpu.fpu_get(0) as f32; cpu.mem.write_u32(a, v.to_bits()); }}")),
                    8 => Some(format!("{{ let a = {addr}; let v = cpu.fpu_get(0); cpu.mem.write_u64(a, v.to_bits()); }}")),
                    _ => None,
                }
            } else if let Some(idx) = fpu_reg_idx(insn.op_register(0)) {
                Some(format!("{{ let v = cpu.fpu_get(0); cpu.fpu_set({idx}, v); }}"))
            } else { None }
        }
        Mnemonic::Fstp => {
            if insn.op0_kind() == OpKind::Memory {
                let addr = mem_addr_expr(insn)?;
                match insn.memory_size().size() {
                    4 => Some(format!("{{ let a = {addr}; let v = cpu.fpu_pop() as f32; cpu.mem.write_u32(a, v.to_bits()); }}")),
                    8 => Some(format!("{{ let a = {addr}; let v = cpu.fpu_pop(); cpu.mem.write_u64(a, v.to_bits()); }}")),
                    _ => None,
                }
            } else if let Some(idx) = fpu_reg_idx(insn.op_register(0)) {
                Some(format!("{{ let v = cpu.fpu_get(0); cpu.fpu_set({idx}, v); let _ = cpu.fpu_pop(); }}"))
            } else { None }
        }
        Mnemonic::Fist => {
            let addr = mem_addr_expr(insn)?;
            match insn.memory_size().size() {
                2 => Some(format!("{{ let a = {addr}; let v = cpu.fpu_rint(cpu.fpu_get(0)) as i16 as u16; cpu.mem.write_u16(a, v); }}")),
                4 => Some(format!("{{ let a = {addr}; let v = cpu.fpu_rint(cpu.fpu_get(0)) as i32 as u32; cpu.mem.write_u32(a, v); }}")),
                _ => None,
            }
        }
        Mnemonic::Fistp => {
            let addr = mem_addr_expr(insn)?;
            match insn.memory_size().size() {
                2 => Some(format!("{{ let a = {addr}; let v = {{ let x = cpu.fpu_pop(); cpu.fpu_rint(x) }} as i16 as u16; cpu.mem.write_u16(a, v); }}")),
                4 => Some(format!("{{ let a = {addr}; let v = {{ let x = cpu.fpu_pop(); cpu.fpu_rint(x) }} as i32 as u32; cpu.mem.write_u32(a, v); }}")),
                8 => Some(format!("{{ let a = {addr}; let v = {{ let x = cpu.fpu_pop(); cpu.fpu_rint(x) }} as i64 as u64; cpu.mem.write_u64(a, v); }}")),
                _ => None,
            }
        }
        Mnemonic::Fiadd | Mnemonic::Fisub | Mnemonic::Fisubr | Mnemonic::Fimul | Mnemonic::Fidiv | Mnemonic::Fidivr => {
            let addr = mem_addr_expr(insn)?;
            let rhs_stmt = match insn.memory_size().size() {
                2 => "let rhs = (cpu.mem.read_u16(a) as i16) as f64;",
                4 => "let rhs = (cpu.mem.read_u32(a) as i32) as f64;",
                _ => return None,
            };
            let op_c = match m { Mnemonic::Fiadd => "+", Mnemonic::Fisub | Mnemonic::Fisubr => "-", Mnemonic::Fimul => "*", _ => "/" };
            if matches!(m, Mnemonic::Fisubr | Mnemonic::Fidivr) {
                Some(format!("{{ let a = {addr}; {rhs_stmt} let r = rhs {op_c} cpu.fpu_get(0); cpu.fpu_set(0, r); }}"))
            } else {
                Some(format!("{{ let a = {addr}; {rhs_stmt} let r = cpu.fpu_get(0) {op_c} rhs; cpu.fpu_set(0, r); }}"))
            }
        }
        Mnemonic::Fadd | Mnemonic::Fsub | Mnemonic::Fsubr | Mnemonic::Fmul | Mnemonic::Fdiv | Mnemonic::Fdivr => {
            let op_c = match m { Mnemonic::Fadd => "+", Mnemonic::Fsub | Mnemonic::Fsubr => "-", Mnemonic::Fmul => "*", _ => "/" };
            let rev = matches!(m, Mnemonic::Fsubr | Mnemonic::Fdivr);
            if insn.op0_kind() == OpKind::Memory {
                let addr = mem_addr_expr(insn)?;
                let rhs_stmt = match insn.memory_size().size() {
                    4 => "let rhs = f32::from_bits(cpu.mem.read_u32(a)) as f64;",
                    8 => "let rhs = f64::from_bits(cpu.mem.read_u64(a));",
                    _ => return None,
                };
                if rev {
                    Some(format!("{{ let a = {addr}; {rhs_stmt} let r = rhs {op_c} cpu.fpu_get(0); cpu.fpu_set(0, r); }}"))
                } else {
                    Some(format!("{{ let a = {addr}; {rhs_stmt} let r = cpu.fpu_get(0) {op_c} rhs; cpu.fpu_set(0, r); }}"))
                }
            } else {
                let dst = fpu_reg_idx(insn.op_register(0)).unwrap_or(0);
                let src = if insn.op_count() > 1 { fpu_reg_idx(insn.op_register(1)).unwrap_or(0) } else { 0 };
                if rev {
                    Some(format!("{{ let r = cpu.fpu_get({src}) {op_c} cpu.fpu_get({dst}); cpu.fpu_set({dst}, r); }}"))
                } else {
                    Some(format!("{{ let r = cpu.fpu_get({dst}) {op_c} cpu.fpu_get({src}); cpu.fpu_set({dst}, r); }}"))
                }
            }
        }
        Mnemonic::Faddp | Mnemonic::Fsubp | Mnemonic::Fsubrp | Mnemonic::Fmulp | Mnemonic::Fdivp | Mnemonic::Fdivrp => {
            let op_c = match m { Mnemonic::Faddp => "+", Mnemonic::Fsubp | Mnemonic::Fsubrp => "-", Mnemonic::Fmulp => "*", _ => "/" };
            let rev = matches!(m, Mnemonic::Fsubrp | Mnemonic::Fdivrp);
            let dst = if insn.op_count() >= 1 { fpu_reg_idx(insn.op_register(0)).unwrap_or(1) } else { 1 };
            if rev {
                Some(format!("{{ let r = cpu.fpu_get(0) {op_c} cpu.fpu_get({dst}); cpu.fpu_set({dst}, r); let _ = cpu.fpu_pop(); }}"))
            } else {
                Some(format!("{{ let r = cpu.fpu_get({dst}) {op_c} cpu.fpu_get(0); cpu.fpu_set({dst}, r); let _ = cpu.fpu_pop(); }}"))
            }
        }
        Mnemonic::Fcom | Mnemonic::Fucom => {
            if insn.op0_kind() == OpKind::Memory {
                let addr = mem_addr_expr(insn)?;
                let rhs_stmt = match insn.memory_size().size() {
                    4 => "let b = f32::from_bits(cpu.mem.read_u32(a)) as f64;",
                    8 => "let b = f64::from_bits(cpu.mem.read_u64(a));",
                    _ => return None,
                };
                Some(format!("{{ let a = {addr}; {rhs_stmt} let st0 = cpu.fpu_get(0); cpu.fpu_compare(st0, b); }}"))
            } else {
                let idx = if insn.op_count() >= 1 { fpu_reg_idx(insn.op_register(insn.op_count() - 1)).unwrap_or(1) } else { 1 };
                Some(format!("{{ let a = cpu.fpu_get(0); let b = cpu.fpu_get({idx}); cpu.fpu_compare(a, b); }}"))
            }
        }
        Mnemonic::Fcomp | Mnemonic::Fucomp => {
            if insn.op0_kind() == OpKind::Memory {
                let addr = mem_addr_expr(insn)?;
                let rhs_stmt = match insn.memory_size().size() {
                    4 => "let b = f32::from_bits(cpu.mem.read_u32(addr)) as f64;",
                    8 => "let b = f64::from_bits(cpu.mem.read_u64(addr));",
                    _ => return None,
                };
                Some(format!("{{ let addr = {addr}; {rhs_stmt} let a = cpu.fpu_pop(); cpu.fpu_compare(a, b); }}"))
            } else {
                let idx = if insn.op_count() >= 1 { fpu_reg_idx(insn.op_register(insn.op_count() - 1)).unwrap_or(1) } else { 1 };
                Some(format!("{{ let b = cpu.fpu_get({idx}); let a = cpu.fpu_pop(); cpu.fpu_compare(a, b); }}"))
            }
        }
        Mnemonic::Fcompp | Mnemonic::Fucompp => {
            Some("{ let a = cpu.fpu_pop(); let b = cpu.fpu_pop(); cpu.fpu_compare(a, b); }".to_string())
        }
        Mnemonic::Fcomi | Mnemonic::Fucomi | Mnemonic::Fcomip | Mnemonic::Fucomip => {
            let idx = if insn.op_count() >= 2 { fpu_reg_idx(insn.op_register(1)).unwrap_or(1) } else { 1 };
            let pop = matches!(m, Mnemonic::Fcomip | Mnemonic::Fucomip);
            if pop {
                Some(format!("{{ let b = cpu.fpu_get({idx}); let a = cpu.fpu_pop(); cpu.fpu_compare_eflags(a, b); }}"))
            } else {
                Some(format!("{{ let a = cpu.fpu_get(0); let b = cpu.fpu_get({idx}); cpu.fpu_compare_eflags(a, b); }}"))
            }
        }

        // ==================== SSE & MMX ====================
        Mnemonic::Movaps | Mnemonic::Movups => {
            if insn.op0_kind() == OpKind::Register && insn.op1_kind() == OpKind::Register {
                let d = xmm_idx(insn.op_register(0))?;
                let s = xmm_idx(insn.op_register(1))?;
                if d == s { return Some(String::new()); }
                Some(format!("cpu.xmm[{d}] = cpu.xmm[{s}];"))
            } else if insn.op0_kind() == OpKind::Register && insn.op1_kind() == OpKind::Memory {
                let d = xmm_idx(insn.op_register(0))?;
                let addr = mem_addr_expr(insn)?;
                Some(format!("{{ let a = {addr}; for i in 0..4usize {{ cpu.xmm[{d}][i] = f32::from_bits(cpu.mem.read_u32(a.wrapping_add((i * 4) as u32))); }} }}"))
            } else if insn.op0_kind() == OpKind::Memory && insn.op1_kind() == OpKind::Register {
                let s = xmm_idx(insn.op_register(1))?;
                let addr = mem_addr_expr(insn)?;
                Some(format!("{{ let a = {addr}; for i in 0..4usize {{ let v = cpu.xmm[{s}][i].to_bits(); cpu.mem.write_u32(a.wrapping_add((i * 4) as u32), v); }} }}"))
            } else { None }
        }
        Mnemonic::Movss => {
            if insn.op0_kind() == OpKind::Register && insn.op1_kind() == OpKind::Register {
                let d = xmm_idx(insn.op_register(0))?;
                let s = xmm_idx(insn.op_register(1))?;
                if d == s { return Some(String::new()); }
                Some(format!("cpu.xmm[{d}][0] = cpu.xmm[{s}][0];"))
            } else if insn.op0_kind() == OpKind::Register && insn.op1_kind() == OpKind::Memory {
                let d = xmm_idx(insn.op_register(0))?;
                let addr = mem_addr_expr(insn)?;
                Some(format!("{{ let a = {addr}; let v = f32::from_bits(cpu.mem.read_u32(a)); cpu.xmm[{d}] = [v, 0.0, 0.0, 0.0]; }}"))
            } else if insn.op0_kind() == OpKind::Memory && insn.op1_kind() == OpKind::Register {
                let s = xmm_idx(insn.op_register(1))?;
                let addr = mem_addr_expr(insn)?;
                Some(format!("{{ let a = {addr}; let v = cpu.xmm[{s}][0].to_bits(); cpu.mem.write_u32(a, v); }}"))
            } else { None }
        }
        Mnemonic::Addps | Mnemonic::Subps | Mnemonic::Mulps | Mnemonic::Divps => {
            let op_c = match m { Mnemonic::Addps => "+", Mnemonic::Subps => "-", Mnemonic::Mulps => "*", _ => "/" };
            let d = xmm_idx(insn.op_register(0))?;
            if insn.op1_kind() == OpKind::Register {
                let s = xmm_idx(insn.op_register(1))?;
                Some(format!("for i in 0..4usize {{ cpu.xmm[{d}][i] = cpu.xmm[{d}][i] {op_c} cpu.xmm[{s}][i]; }}"))
            } else if insn.op1_kind() == OpKind::Memory {
                let addr = mem_addr_expr(insn)?;
                Some(format!("{{ let a = {addr}; for i in 0..4usize {{ let v = f32::from_bits(cpu.mem.read_u32(a.wrapping_add((i * 4) as u32))); cpu.xmm[{d}][i] = cpu.xmm[{d}][i] {op_c} v; }} }}"))
            } else { None }
        }
        Mnemonic::Addss | Mnemonic::Subss | Mnemonic::Mulss | Mnemonic::Divss => {
            let op_c = match m { Mnemonic::Addss => "+", Mnemonic::Subss => "-", Mnemonic::Mulss => "*", _ => "/" };
            let d = xmm_idx(insn.op_register(0))?;
            if insn.op1_kind() == OpKind::Register {
                let s = xmm_idx(insn.op_register(1))?;
                Some(format!("cpu.xmm[{d}][0] = cpu.xmm[{d}][0] {op_c} cpu.xmm[{s}][0];"))
            } else if insn.op1_kind() == OpKind::Memory {
                let addr = mem_addr_expr(insn)?;
                Some(format!("{{ let a = {addr}; let v = f32::from_bits(cpu.mem.read_u32(a)); cpu.xmm[{d}][0] = cpu.xmm[{d}][0] {op_c} v; }}"))
            } else { None }
        }
        Mnemonic::Xorps => {
            let d = xmm_idx(insn.op_register(0))?;
            if insn.op1_kind() == OpKind::Register {
                let s = xmm_idx(insn.op_register(1))?;
                Some(format!("for i in 0..4usize {{ cpu.xmm[{d}][i] = f32::from_bits(cpu.xmm[{d}][i].to_bits() ^ cpu.xmm[{s}][i].to_bits()); }}"))
            } else { None }
        }
        Mnemonic::Movq => {
            if insn.op0_kind() == OpKind::Register && insn.op1_kind() == OpKind::Register {
                if let (Some(d), Some(s)) = (mm_idx(insn.op_register(0)), mm_idx(insn.op_register(1))) {
                    if d == s { return Some(String::new()); }
                    return Some(format!("cpu.mm[{d}] = cpu.mm[{s}];"));
                }
            } else if insn.op0_kind() == OpKind::Register && insn.op1_kind() == OpKind::Memory {
                if let Some(d) = mm_idx(insn.op_register(0)) {
                    let addr = mem_addr_expr(insn)?;
                    return Some(format!("{{ let a = {addr}; cpu.mm[{d}] = cpu.mem.read_u64(a); }}"));
                }
            } else if insn.op0_kind() == OpKind::Memory && insn.op1_kind() == OpKind::Register {
                if let Some(s) = mm_idx(insn.op_register(1)) {
                    let addr = mem_addr_expr(insn)?;
                    return Some(format!("{{ let a = {addr}; let v = cpu.mm[{s}]; cpu.mem.write_u64(a, v); }}"));
                }
            }
            None
        }
        Mnemonic::Movlps | Mnemonic::Movhps => {
            let base_i = if m == Mnemonic::Movlps { 0 } else { 2 };
            let b1 = base_i + 1;
            if insn.op0_kind() == OpKind::Register && insn.op1_kind() == OpKind::Memory {
                let d = xmm_idx(insn.op_register(0))?;
                let addr = mem_addr_expr(insn)?;
                Some(format!("{{ let a = {addr}; cpu.xmm[{d}][{base_i}] = f32::from_bits(cpu.mem.read_u32(a)); cpu.xmm[{d}][{b1}] = f32::from_bits(cpu.mem.read_u32(a.wrapping_add(4))); }}"))
            } else if insn.op0_kind() == OpKind::Memory && insn.op1_kind() == OpKind::Register {
                let s = xmm_idx(insn.op_register(1))?;
                let addr = mem_addr_expr(insn)?;
                Some(format!("{{ let a = {addr}; let v0 = cpu.xmm[{s}][{base_i}].to_bits(); let v1 = cpu.xmm[{s}][{b1}].to_bits(); cpu.mem.write_u32(a, v0); cpu.mem.write_u32(a.wrapping_add(4), v1); }}"))
            } else { None }
        }

        _ => None,
    }
}

/// Emit one Rust function per distinct instruction form the game executes, so
/// each translation can be compared against a reference CPU.
fn write_instruction_forms(pe: &PeInfo, func_vas: &BTreeSet<u32>, dir: &PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let mut seen = BTreeSet::new();
    let mut code = String::from("// Generated by recomp_lifter: one function per instruction form.\nuse pirates_core::cpu::{GuestCpu, FLAG_CF, FLAG_DF, FLAG_ZF};\n");
    let mut list = String::new();
    let mut table = Vec::new();
    let labels = BTreeSet::new();
    for &start in func_vas {
        for insn in function_body(pe, func_vas, start) {
            if is_branch(&insn) || matches!(insn.mnemonic(), Mnemonic::Call | Mnemonic::Jmp | Mnemonic::Ret | Mnemonic::Int3) {
                continue;
            }
            let mut key = format!("{:?} {} {}", insn.code(), insn.has_rep_prefix(), insn.has_repne_prefix());
            for i in 0..insn.op_count() {
                match insn.op_kind(i) {
                    OpKind::Register => key.push_str(&format!(" {:?}", insn.op_register(i))),
                    OpKind::Memory => key.push_str(&format!(" [{:?}+{:?}]{:?}", insn.memory_base(), insn.memory_index(), insn.segment_prefix())),
                    OpKind::Immediate8 if matches!(insn.mnemonic(), Mnemonic::Shl | Mnemonic::Shr | Mnemonic::Sar | Mnemonic::Rol | Mnemonic::Ror | Mnemonic::Rcl | Mnemonic::Rcr | Mnemonic::Shld | Mnemonic::Shrd) => key.push_str(&format!(" #{}", insn.immediate8())),
                    kind => key.push_str(&format!(" {kind:?}")),
                }
            }
            if !seen.insert(key) {
                continue;
            }
            let Some(stmt) = lift_insn(&insn, start, start, &labels) else { continue };
            if stmt.contains("return") || stmt.contains("dispatch_call") {
                continue;
            }
            let off = (insn.ip32() - pe.text_va_start) as usize;
            let bytes: String = pe.text_bytes[off..off + insn.len()].iter().map(|b| format!("{b:02x}")).collect();
            let id = table.len();
            code.push_str(&format!("fn f{id}(cpu: &mut GuestCpu) {{\n    {stmt}\n}}\n"));
            list.push_str(&format!("{id} {:08x} {bytes} {:?}\n", insn.ip32(), insn.mnemonic()));
            table.push(format!("f{id}"));
        }
    }
    code.push_str(&format!("pub static FORMS: &[fn(&mut GuestCpu)] = &[{}];\n", table.join(",")));
    fs::write(dir.join("forms.rs"), code)?;
    fs::write(dir.join("forms.txt"), list)?;
    println!("{} instruction forms", table.len());
    Ok(())
}

/// Longest run of instructions emitted as one Rust function.
const MAX_INSNS: usize = 2048;

/// The instructions emitted for the function starting at `start`.
fn function_body(pe: &PeInfo, func_vas: &BTreeSet<u32>, start: u32) -> Vec<Instruction> {
    let limit = func_vas
        .range(start + 1..)
        .next()
        .copied()
        .unwrap_or(pe.text_va_end)
        .min(start.saturating_add(16384))
        .min(pe.text_va_end);
    let slice = &pe.text_bytes[(start - pe.text_va_start) as usize..];
    let mut decoder = Decoder::with_ip(32, slice, start as u64, DecoderOptions::NONE);
    let mut insns = Vec::new();
    while decoder.can_decode() {
        // Heuristic entries sometimes point inside an instruction.
        // Only split the sequential stream at a real instruction boundary.
        let ip = decoder.ip() as u32;
        if ip >= limit && func_vas.contains(&ip) { break; }
        let insn = decoder.decode();
        if insn.is_invalid() { break; }
        if insn.mnemonic() == Mnemonic::Int3 && !insns.is_empty() { break; }
        insns.push(insn);
        if insns.len() >= MAX_INSNS { break; }
    }
    insns
}

fn is_branch(insn: &Instruction) -> bool {
    (insn.mnemonic() == Mnemonic::Jmp || jcc_cond(insn.mnemonic()).is_some() || is_loop(insn.mnemonic()))
        && matches!(insn.op0_kind(), OpKind::NearBranch32 | OpKind::NearBranch16)
}

fn is_loop(m: Mnemonic) -> bool {
    matches!(m, Mnemonic::Loop | Mnemonic::Loope | Mnemonic::Loopne | Mnemonic::Jecxz)
}

/// Add an entry for every place control can leave a function body for code
/// that is not already one: branches out of it, and the continuation of a body
/// cut off for length. Splitting one body can expose more, hence the loop.
fn add_continuations(pe: &PeInfo, func_vas: &mut BTreeSet<u32>) {
    loop {
        let mut extra = BTreeSet::new();
        for &start in func_vas.iter() {
            let insns = function_body(pe, func_vas, start);
            let Some(last) = insns.last() else { continue };
            let end = last.next_ip32();
            let boundaries: BTreeSet<u32> = insns.iter().map(|i| i.ip32()).collect();
            let mut need = |t: u32| {
                if (pe.text_va_start..pe.text_va_end).contains(&t) && !func_vas.contains(&t) {
                    extra.insert(t);
                }
            };
            for insn in insns.iter().filter(|i| is_branch(i)) {
                let t = insn.near_branch32();
                // Targets inside the body but between its instructions need
                // their own decoding too.
                if !boundaries.contains(&t) {
                    need(t);
                }
            }
            if insns.len() >= MAX_INSNS && !matches!(last.mnemonic(), Mnemonic::Ret | Mnemonic::Jmp) {
                need(end);
            }
        }
        if extra.is_empty() { break; }
        func_vas.extend(extra);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    let exe_path = args.get(1).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"..\Pirates!.exe"));
    let manifest_path = args.get(2).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"build\pe_manifest.json"));
    let crates_dir = PathBuf::from("crates");
    let runtime_src = crates_dir.join("pirates_runtime").join("src");

    let pe = load_pe(&exe_path)?;
    let raw_manifest = fs::read_to_string(&manifest_path)?;

    let mut seed_vas: BTreeSet<u32> = BTreeSet::new();
    seed_vas.insert(pe.entry_va);
    // These startup tail jumps cross a discovered function boundary. Their
    // destinations need dispatcher entries even though neither is a CALL.
    for target in [0x004abb10, 0x005f0be2] {
        if (pe.text_va_start..pe.text_va_end).contains(&target) {
            seed_vas.insert(target);
        }
    }
    if let Some(start) = raw_manifest.find("\"function_vas\": [") {
        let rest = &raw_manifest[start + 17..];
        if let Some(end) = rest.find(']') {
            for tok in rest[..end].split(',') {
                let s = tok.trim().trim_matches('"');
                if let Some(hex) = s.strip_prefix("0x") {
                    if let Ok(va) = u32::from_str_radix(hex, 16) {
                        if va >= pe.text_va_start && va < pe.text_va_end {
                            seed_vas.insert(va);
                        }
                    }
                }
            }
        }
    }

    let mut func_vas = discover_all_functions(&pe, &seed_vas);
    add_continuations(&pe, &mut func_vas);
    if let Some(dir) = args.get(3) {
        return write_instruction_forms(&pe, &func_vas, &PathBuf::from(dir));
    }

    // 1. Emit crates/pirates_runtime/src/lifted_iat.rs
    let mut iat_src = String::new();
    iat_src.push_str("// AUTO-GENERATED IAT TABLE & PE CONSTANTS (100% Pure Rust)\n");
    iat_src.push_str(&format!("pub const IMAGE_BASE: u32 = 0x{:08x};\n", pe.image_base));
    iat_src.push_str(&format!("pub const ENTRY_VA: u32 = 0x{:08x};\n", pe.entry_va));
    iat_src.push_str(&format!("pub const DISCOVERED_FUNCTIONS: usize = {};\n\n", func_vas.len()));
    iat_src.push_str("pub static IAT_ENTRIES: &[(u32, &str, &str)] = &[\n");
    for (iat_va, dll, name) in &pe.imports {
        let esc = name.replace('\\', "\\\\").replace('"', "\\\"");
        iat_src.push_str(&format!("    (0x{iat_va:08x}, \"{dll}\", \"{esc}\"),\n"));
    }
    iat_src.push_str("];\n");
    fs::write(runtime_src.join("lifted_iat.rs"), iat_src)?;

    // 2. Emit 16 independent pure-Rust shard crates (pirates_lifted_00 .. pirates_lifted_15)
    let vas_vec: Vec<u32> = func_vas.iter().copied().collect();
    let num_shards = 16usize;
    let shard_size = (vas_vec.len() + num_shards - 1) / num_shards;
    let mut total_insns = 0u64;
    let mut lifted_insns = 0u64;
    let mut unsupported_counts: HashMap<String, u64> = HashMap::new();
    let mut shard_names: Vec<String> = Vec::new();

    for (shard_idx, chunk) in vas_vec.chunks(shard_size.max(1)).enumerate() {
        let crate_name = format!("pirates_lifted_{shard_idx:02}");
        let crate_dir = crates_dir.join(&crate_name);
        let src_dir = crate_dir.join("src");
        fs::create_dir_all(&src_dir)?;
        shard_names.push(crate_name.clone());

        let cargo_toml = format!(
            "[package]\nname = \"{crate_name}\"\nversion.workspace = true\nedition.workspace = true\n\n[dependencies]\npirates_core = {{ path = \"../pirates_core\" }}\n"
        );
        fs::write(crate_dir.join("Cargo.toml"), cargo_toml)?;

        let mut code = String::with_capacity(1024 * 1024);
        code.push_str("#![allow(unused_mut, unused_parens, unused_variables, unused_assignments, unreachable_code, non_snake_case, dead_code, unused_imports, clippy::all)]\n");
        code.push_str("use pirates_core::cpu::{GuestCpu, FLAG_CF, FLAG_DF, FLAG_ZF};\n\n");

        let min_va = *chunk.first().unwrap_or(&0);
        let max_va = *chunk.last().unwrap_or(&0);
        let mut table_entries: Vec<(u32, String)> = Vec::with_capacity(chunk.len());

        for &fva in chunk.iter() {
            let insns = function_body(&pe, &func_vas, fva);
            let next_fva = insns.last().map_or(fva, |i| i.next_ip32());

            let mut labels: BTreeSet<u32> = BTreeSet::new();
            labels.insert(fva);
            for insn in insns.iter().filter(|i| is_branch(i)) {
                let t = insn.near_branch32();
                if t >= fva && t < next_fva { labels.insert(t); }
                if insn.mnemonic() != Mnemonic::Jmp {
                    let n = insn.next_ip32();
                    if n >= fva && n < next_fva { labels.insert(n); }
                }
            }

            let fn_name = format!("fn_{fva:08x}");
            table_entries.push((fva, fn_name.clone()));

            code.push_str(&format!("pub fn {fn_name}(cpu: &mut GuestCpu) {{\n"));
            code.push_str(&format!("    let mut pc: u32 = 0x{fva:08x};\n"));
            code.push_str("    loop {\n");
            code.push_str("        cpu.eip = pc;\n");
            code.push_str("        if cpu.halted { return; }\n");
            code.push_str("        match pc {\n");

            let mut idx = 0usize;
            while idx < insns.len() {
                let blk_va = insns[idx].ip32();
                if !labels.contains(&blk_va) {
                    idx += 1;
                    continue;
                }
                code.push_str(&format!("            0x{blk_va:08x} => {{\n"));
                let mut terminated = false;
                while idx < insns.len() {
                    let insn = &insns[idx];
                    if insn.ip32() != blk_va && labels.contains(&insn.ip32()) {
                        code.push_str(&format!("                pc = 0x{:08x}; continue;\n", insn.ip32()));
                        terminated = true;
                        break;
                    }
                    total_insns += 1;
                    match lift_insn(insn, fva, next_fva, &labels) {
                        Some(mut stmt) => {
                            lifted_insns += 1;
                            // The game's three frame limiters (cmp eax, 30 or 31 ms): no cap.
                            if matches!(insn.ip32(), 0x0043_9b60 | 0x0047_2890 | 0x0048_e5b1) {
                                stmt = stmt.replace("0x0000001eu32", "0x00000000u32").replace("0x0000001fu32", "0x00000000u32");
                            }
                            // The delay helpers behind the other limiters take the
                            // duration in edi: clamp it to 16 ms so pacing targets 60 fps.
                            if matches!(insn.ip32(), 0x0043_9b40 | 0x0048_e57c) {
                                stmt.push_str(" cpu.edi = cpu.edi.min(16);");
                            }
                            if insn.ip32() == 0x0047_2870 {
                                stmt.push_str(" cpu.ebx = cpu.ebx.min(16);");
                            }
                            if !stmt.is_empty() {
                                code.push_str("                ");
                                code.push_str(&stmt);
                                code.push('\n');
                            }
                            if matches!(insn.mnemonic(), Mnemonic::Ret | Mnemonic::Jmp | Mnemonic::Int3)
                                || jcc_cond(insn.mnemonic()).is_some()
                                || is_loop(insn.mnemonic())
                            {
                                terminated = true;
                                idx += 1;
                                break;
                            }
                        }
                        None => {
                            let mnem = format!("{:?}", insn.mnemonic());
                            *unsupported_counts.entry(mnem.clone()).or_insert(0) += 1;
                            code.push_str(&format!("                cpu.unsupported_insn(0x{:08x}, \"{mnem}\");\n", insn.ip32()));
                        }
                    }
                    idx += 1;
                }
                if !terminated {
                    // A discovered entry can split a single x86 routine. If
                    // execution reaches that boundary naturally, continue
                    // without pushing a return address (x86 fallthrough).
                    if insns[idx - 1].next_ip32() == next_fva && func_vas.contains(&next_fva) {
                        code.push_str(&format!("                cpu.tail = Some(0x{next_fva:08x});\n"));
                    }
                    code.push_str("                return;\n");
                }
                code.push_str("            }\n");
            }

            code.push_str(&format!("            _ => {{ if pc != 0x{fva:08x} {{ cpu.tail = Some(pc); }} return; }},\n"));
            code.push_str("        }\n");
            code.push_str("    }\n");
            code.push_str("}\n\n");
        }

        code.push_str(&format!("pub const MIN_VA: u32 = 0x{min_va:08x};\n"));
        code.push_str(&format!("pub const MAX_VA: u32 = 0x{max_va:08x};\n"));
        code.push_str("pub type GuestFn = fn(&mut GuestCpu);\n");
        code.push_str("pub static TABLE: &[(u32, GuestFn)] = &[\n");
        for (va, name) in &table_entries {
            code.push_str(&format!("    (0x{va:08x}, {name}),\n"));
        }
        code.push_str("];\n\n");
        code.push_str("#[inline]\npub fn lookup(va: u32) -> Option<GuestFn> {\n");
        code.push_str("    if va < MIN_VA || va > MAX_VA { return None; }\n");
        code.push_str("    TABLE.binary_search_by_key(&va, |&(a, _)| a).ok().map(|i| TABLE[i].1)\n");
        code.push_str("}\n");

        fs::write(src_dir.join("lib.rs"), code)?;
    }

    // 3. Emit crates/pirates_runtime/src/lifted_dispatch.rs
    let mut disp = String::new();
    disp.push_str("// AUTO-GENERATED PURE-RUST MULTI-CRATE DISPATCHER\n");
    disp.push_str("use pirates_core::cpu::GuestCpu;\n\n");
    disp.push_str("pub type GuestFn = fn(&mut GuestCpu);\n\n");
    disp.push_str("#[inline]\npub fn lookup_guest_fn(va: u32) -> Option<GuestFn> {\n");
    for s in &shard_names {
        disp.push_str(&format!("    if va <= {s}::MAX_VA {{ return {s}::lookup(va); }}\n"));
    }
    disp.push_str("    None\n}\n");
    fs::write(runtime_src.join("lifted_dispatch.rs"), disp)?;

    let pct = if total_insns > 0 { (lifted_insns as f64 / total_insns as f64) * 100.0 } else { 0.0 };
    let mut top_unsup: Vec<(String, u64)> = unsupported_counts.into_iter().collect();
    top_unsup.sort_by(|a, b| b.1.cmp(&a.1));
    top_unsup.truncate(10);

    println!(
        "Pure-Rust Lifted {} funcs into {} parallel crates | insns={} lifted={} ({:.2}%) | top unsupported: {:?}",
        vas_vec.len(),
        shard_names.len(),
        total_insns,
        lifted_insns,
        pct,
        top_unsup
    );
    Ok(())
}
