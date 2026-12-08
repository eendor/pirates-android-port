use std::any::Any;

use crate::mem::{GuestMem, STACK_TOP, TEB_BASE};

pub const FLAG_CF: u32 = 1 << 0;
pub const FLAG_PF: u32 = 1 << 2;
pub const FLAG_AF: u32 = 1 << 4;
pub const FLAG_ZF: u32 = 1 << 6;
pub const FLAG_SF: u32 = 1 << 7;
pub const FLAG_DF: u32 = 1 << 10;
pub const FLAG_OF: u32 = 1 << 11;

pub type DispatchCallback = fn(&mut GuestCpu, u32);

fn noop_dispatch(cpu: &mut GuestCpu, _target: u32) {
    let _ = cpu.pop32();
    cpu.eax = 0;
}

pub struct GuestCpu {
    pub eax: u32,
    pub ecx: u32,
    pub edx: u32,
    pub ebx: u32,
    pub esp: u32,
    pub ebp: u32,
    pub esi: u32,
    pub edi: u32,
    pub eip: u32,
    pub eflags: u32,
    pub fs_base: u32,

    // x87 FPU + SSE + MMX
    pub fpu_st: [f64; 8],
    pub fpu_top: usize,
    pub fpu_sw: u16,
    pub fpu_cw: u16,
    pub xmm: [[f32; 4]; 8],
    pub mm: [u64; 8],

    // Execution control & diagnostics
    pub halted: bool,
    pub exit_code: i32,
    pub steps: u64,
    pub max_steps: u64,
    pub call_depth: u32,
    pub max_call_depth: u32,
    // Cross-shard jumps are not calls on x86. The dispatcher iterates them
    // on the current native frame instead of recursing through game loops.
    pub tail: Option<u32>,
    pub last_return: u32,
    pub trace_returns: bool,
    pub return_mismatches: u64,
    pub unimplemented_hits: u64,
    pub unimpl_targets: Vec<u32>,
    pub unsupported_insns: u64,
    pub last_unsupported: Option<(u32, &'static str)>,

    pub mem: GuestMem,
    pub dispatch_cb: DispatchCallback,
    pub host_state: Option<Box<dyn Any + Send>>,
}

impl GuestCpu {
    pub fn new(entry_va: u32, dispatch_cb: DispatchCallback) -> Self {
        Self {
            eax: 0,
            ecx: 0,
            edx: 0,
            ebx: 0,
            esp: STACK_TOP - 0x100,
            ebp: STACK_TOP - 0x100,
            esi: 0,
            edi: 0,
            eip: entry_va,
            eflags: 0x0000_0202,
            fs_base: TEB_BASE,
            fpu_st: [0.0; 8],
            fpu_top: 0,
            fpu_sw: 0,
            fpu_cw: 0x037F,
            xmm: [[0.0; 4]; 8],
            mm: [0; 8],
            halted: false,
            exit_code: 0,
            steps: 0,
            max_steps: 5_000_000,
            call_depth: 0,
            max_call_depth: 512,
            tail: None,
            last_return: 0,
            trace_returns: std::env::var_os("PIRATES_TRACE_RETURNS").is_some(),
            return_mismatches: 0,
            unimplemented_hits: 0,
            unimpl_targets: Vec::new(),
            unsupported_insns: 0,
            last_unsupported: None,
            mem: GuestMem::new(),
            dispatch_cb,
            host_state: None,
        }
    }

    pub fn new_stub(entry_va: u32) -> Self {
        Self::new(entry_va, noop_dispatch)
    }

    #[inline] pub fn dispatch_call(&mut self, target: u32) {
        (self.dispatch_cb)(self, target);
    }

    // 8-bit and 16-bit register accessors
    #[inline] pub fn al(&self) -> u8 { self.eax as u8 }
    #[inline] pub fn ah(&self) -> u8 { (self.eax >> 8) as u8 }
    #[inline] pub fn ax(&self) -> u16 { self.eax as u16 }
    #[inline] pub fn set_al(&mut self, v: u8) { self.eax = (self.eax & 0xFFFF_FF00) | (v as u32); }
    #[inline] pub fn set_ah(&mut self, v: u8) { self.eax = (self.eax & 0xFFFF_00FF) | ((v as u32) << 8); }
    #[inline] pub fn set_ax(&mut self, v: u16) { self.eax = (self.eax & 0xFFFF_0000) | (v as u32); }

    #[inline] pub fn cl(&self) -> u8 { self.ecx as u8 }
    #[inline] pub fn ch(&self) -> u8 { (self.ecx >> 8) as u8 }
    #[inline] pub fn cx(&self) -> u16 { self.ecx as u16 }
    #[inline] pub fn set_cl(&mut self, v: u8) { self.ecx = (self.ecx & 0xFFFF_FF00) | (v as u32); }
    #[inline] pub fn set_ch(&mut self, v: u8) { self.ecx = (self.ecx & 0xFFFF_00FF) | ((v as u32) << 8); }
    #[inline] pub fn set_cx(&mut self, v: u16) { self.ecx = (self.ecx & 0xFFFF_0000) | (v as u32); }

    #[inline] pub fn dl(&self) -> u8 { self.edx as u8 }
    #[inline] pub fn dh(&self) -> u8 { (self.edx >> 8) as u8 }
    #[inline] pub fn dx(&self) -> u16 { self.edx as u16 }
    #[inline] pub fn set_dl(&mut self, v: u8) { self.edx = (self.edx & 0xFFFF_FF00) | (v as u32); }
    #[inline] pub fn set_dh(&mut self, v: u8) { self.edx = (self.edx & 0xFFFF_00FF) | ((v as u32) << 8); }
    #[inline] pub fn set_dx(&mut self, v: u16) { self.edx = (self.edx & 0xFFFF_0000) | (v as u32); }

    #[inline] pub fn bl(&self) -> u8 { self.ebx as u8 }
    #[inline] pub fn bh(&self) -> u8 { (self.ebx >> 8) as u8 }
    #[inline] pub fn bx(&self) -> u16 { self.ebx as u16 }
    #[inline] pub fn set_bl(&mut self, v: u8) { self.ebx = (self.ebx & 0xFFFF_FF00) | (v as u32); }
    #[inline] pub fn set_bh(&mut self, v: u8) { self.ebx = (self.ebx & 0xFFFF_00FF) | ((v as u32) << 8); }
    #[inline] pub fn set_bx(&mut self, v: u16) { self.ebx = (self.ebx & 0xFFFF_0000) | (v as u32); }

    #[inline] pub fn sp(&self) -> u16 { self.esp as u16 }
    #[inline] pub fn bp(&self) -> u16 { self.ebp as u16 }
    #[inline] pub fn si(&self) -> u16 { self.esi as u16 }
    #[inline] pub fn di(&self) -> u16 { self.edi as u16 }
    #[inline] pub fn set_sp(&mut self, v: u16) { self.esp = (self.esp & 0xFFFF_0000) | (v as u32); }
    #[inline] pub fn set_bp(&mut self, v: u16) { self.ebp = (self.ebp & 0xFFFF_0000) | (v as u32); }
    #[inline] pub fn set_si(&mut self, v: u16) { self.esi = (self.esi & 0xFFFF_0000) | (v as u32); }
    #[inline] pub fn set_di(&mut self, v: u16) { self.edi = (self.edi & 0xFFFF_0000) | (v as u32); }

    #[inline]
    pub fn push32(&mut self, val: u32) {
        self.esp = self.esp.wrapping_sub(4);
        self.mem.write_u32(self.esp, val);
    }

    #[inline]
    pub fn pop32(&mut self) -> u32 {
        let val = self.mem.read_u32(self.esp);
        self.esp = self.esp.wrapping_add(4);
        val
    }

    #[inline]
    pub fn push16(&mut self, val: u16) {
        self.esp = self.esp.wrapping_sub(2);
        self.mem.write_u16(self.esp, val);
    }

    #[inline]
    pub fn pop16(&mut self) -> u16 {
        let val = self.mem.read_u16(self.esp);
        self.esp = self.esp.wrapping_add(2);
        val
    }

    #[inline] pub fn cf(&self) -> bool { (self.eflags & FLAG_CF) != 0 }
    #[inline] pub fn zf(&self) -> bool { (self.eflags & FLAG_ZF) != 0 }
    #[inline] pub fn sf(&self) -> bool { (self.eflags & FLAG_SF) != 0 }
    #[inline] pub fn of(&self) -> bool { (self.eflags & FLAG_OF) != 0 }
    #[inline] pub fn pf(&self) -> bool { (self.eflags & FLAG_PF) != 0 }
    #[inline] pub fn df(&self) -> bool { (self.eflags & FLAG_DF) != 0 }

    #[inline]
    pub fn set_flag(&mut self, mask: u32, val: bool) {
        if val { self.eflags |= mask; } else { self.eflags &= !mask; }
    }

    #[inline]
    fn update_zsp(&mut self, res: u32, bits: u32) {
        let r = res & (u32::MAX >> (32 - bits));
        // Parity of the low byte, looked up by nibble: 0x9669 has bit n set
        // when n has an even number of ones. Cheaper than counting bits.
        let byte = r & 0xFF;
        let parity = (0x9669u32 >> ((byte ^ (byte >> 4)) & 15)) & 1;
        let flags = ((r == 0) as u32 * FLAG_ZF) | (((r >> (bits - 1)) & 1) * FLAG_SF) | (parity * FLAG_PF);
        self.eflags = (self.eflags & !(FLAG_ZF | FLAG_SF | FLAG_PF)) | flags;
    }

    // ALU
    #[inline]
    pub fn add32(&mut self, a: u32, b: u32) -> u32 {
        let (r, c) = a.overflowing_add(b);
        let (_, o) = (a as i32).overflowing_add(b as i32);
        self.set_flag(FLAG_CF, c); self.set_flag(FLAG_OF, o); self.update_zsp(r, 32); r
    }
    #[inline]
    pub fn add16(&mut self, a: u16, b: u16) -> u16 {
        let (r, c) = a.overflowing_add(b);
        let (_, o) = (a as i16).overflowing_add(b as i16);
        self.set_flag(FLAG_CF, c); self.set_flag(FLAG_OF, o); self.update_zsp(r as u32, 16); r
    }
    #[inline]
    pub fn add8(&mut self, a: u8, b: u8) -> u8 {
        let (r, c) = a.overflowing_add(b);
        let (_, o) = (a as i8).overflowing_add(b as i8);
        self.set_flag(FLAG_CF, c); self.set_flag(FLAG_OF, o); self.update_zsp(r as u32, 8); r
    }
    #[inline]
    pub fn adc32(&mut self, a: u32, b: u32) -> u32 {
        let cin = if self.cf() { 1u64 } else { 0u64 };
        let sum = (a as u64) + (b as u64) + cin;
        let r = sum as u32;
        self.set_flag(FLAG_CF, sum > u32::MAX as u64);
        self.set_flag(FLAG_OF, (((a ^ r) & (b ^ r)) & 0x8000_0000) != 0);
        self.update_zsp(r, 32); r
    }
    #[inline]
    pub fn adc16(&mut self, a: u16, b: u16) -> u16 {
        let sum = (a as u32) + (b as u32) + if self.cf() { 1 } else { 0 };
        let r = sum as u16;
        self.set_flag(FLAG_CF, sum > u16::MAX as u32);
        self.set_flag(FLAG_OF, (((a ^ r) & (b ^ r)) & 0x8000) != 0);
        self.update_zsp(r as u32, 16); r
    }
    #[inline]
    pub fn adc8(&mut self, a: u8, b: u8) -> u8 {
        let sum = (a as u32) + (b as u32) + if self.cf() { 1 } else { 0 };
        let r = sum as u8;
        self.set_flag(FLAG_CF, sum > u8::MAX as u32);
        self.set_flag(FLAG_OF, (((a ^ r) & (b ^ r)) & 0x80) != 0);
        self.update_zsp(r as u32, 8); r
    }
    #[inline]
    pub fn sub32(&mut self, a: u32, b: u32) -> u32 {
        let (r, c) = a.overflowing_sub(b);
        let (_, o) = (a as i32).overflowing_sub(b as i32);
        self.set_flag(FLAG_CF, c); self.set_flag(FLAG_OF, o); self.update_zsp(r, 32); r
    }
    #[inline]
    pub fn sub16(&mut self, a: u16, b: u16) -> u16 {
        let (r, c) = a.overflowing_sub(b);
        let (_, o) = (a as i16).overflowing_sub(b as i16);
        self.set_flag(FLAG_CF, c); self.set_flag(FLAG_OF, o); self.update_zsp(r as u32, 16); r
    }
    #[inline]
    pub fn sub8(&mut self, a: u8, b: u8) -> u8 {
        let (r, c) = a.overflowing_sub(b);
        let (_, o) = (a as i8).overflowing_sub(b as i8);
        self.set_flag(FLAG_CF, c); self.set_flag(FLAG_OF, o); self.update_zsp(r as u32, 8); r
    }
    #[inline]
    pub fn sbb32(&mut self, a: u32, b: u32) -> u32 {
        let sub = (b as u64) + if self.cf() { 1u64 } else { 0u64 };
        let r = (a as u64).wrapping_sub(sub) as u32;
        self.set_flag(FLAG_CF, (a as u64) < sub);
        self.set_flag(FLAG_OF, (((a ^ b) & (a ^ r)) & 0x8000_0000) != 0);
        self.update_zsp(r, 32); r
    }
    #[inline]
    pub fn sbb16(&mut self, a: u16, b: u16) -> u16 {
        let sub = (b as u32) + if self.cf() { 1 } else { 0 };
        let r = (a as u32).wrapping_sub(sub) as u16;
        self.set_flag(FLAG_CF, (a as u32) < sub);
        self.set_flag(FLAG_OF, (((a ^ b) & (a ^ r)) & 0x8000) != 0);
        self.update_zsp(r as u32, 16); r
    }
    #[inline]
    pub fn sbb8(&mut self, a: u8, b: u8) -> u8 {
        let sub = (b as u32) + if self.cf() { 1 } else { 0 };
        let r = (a as u32).wrapping_sub(sub) as u8;
        self.set_flag(FLAG_CF, (a as u32) < sub);
        self.set_flag(FLAG_OF, (((a ^ b) & (a ^ r)) & 0x80) != 0);
        self.update_zsp(r as u32, 8); r
    }
    #[inline]
    pub fn inc32(&mut self, a: u32) -> u32 { let r = a.wrapping_add(1); self.set_flag(FLAG_OF, a == 0x7FFF_FFFF); self.update_zsp(r, 32); r }
    #[inline]
    pub fn inc16(&mut self, a: u16) -> u16 { let r = a.wrapping_add(1); self.set_flag(FLAG_OF, a == 0x7FFF); self.update_zsp(r as u32, 16); r }
    #[inline]
    pub fn inc8(&mut self, a: u8) -> u8    { let r = a.wrapping_add(1); self.set_flag(FLAG_OF, a == 0x7F); self.update_zsp(r as u32, 8); r }
    #[inline]
    pub fn dec32(&mut self, a: u32) -> u32 { let r = a.wrapping_sub(1); self.set_flag(FLAG_OF, a == 0x8000_0000); self.update_zsp(r, 32); r }
    #[inline]
    pub fn dec16(&mut self, a: u16) -> u16 { let r = a.wrapping_sub(1); self.set_flag(FLAG_OF, a == 0x8000); self.update_zsp(r as u32, 16); r }
    #[inline]
    pub fn dec8(&mut self, a: u8) -> u8    { let r = a.wrapping_sub(1); self.set_flag(FLAG_OF, a == 0x80); self.update_zsp(r as u32, 8); r }

    #[inline]
    pub fn logic32(&mut self, r: u32) -> u32 { self.set_flag(FLAG_CF, false); self.set_flag(FLAG_OF, false); self.update_zsp(r, 32); r }
    #[inline]
    pub fn logic16(&mut self, r: u16) -> u16 { self.set_flag(FLAG_CF, false); self.set_flag(FLAG_OF, false); self.update_zsp(r as u32, 16); r }
    #[inline]
    pub fn logic8(&mut self, r: u8) -> u8    { self.set_flag(FLAG_CF, false); self.set_flag(FLAG_OF, false); self.update_zsp(r as u32, 8); r }

    // Shifts and rotates for any operand width `w`. A count of zero (after the
    // x86 five-bit mask) leaves the flags alone. 8- and 16-bit operands may be
    // shifted by their whole width or more.
    #[inline]
    fn shl_w(&mut self, a: u32, c: u8, w: u32) -> u32 {
        let cnt = (c & 31) as u32; if cnt == 0 { return a; }
        let wide = (a as u64) << cnt;
        let r = (wide & ((1u64 << w) - 1)) as u32;
        let carry = (wide >> w) & 1 != 0;
        self.set_flag(FLAG_CF, carry);
        self.set_flag(FLAG_OF, (r >> (w - 1) != 0) != carry);
        self.update_zsp(r, w); r
    }
    #[inline]
    fn shr_w(&mut self, a: u32, c: u8, w: u32) -> u32 {
        let cnt = (c & 31) as u32; if cnt == 0 { return a; }
        let r = ((a as u64) >> cnt) as u32;
        self.set_flag(FLAG_CF, ((a as u64) >> (cnt - 1)) & 1 != 0);
        self.set_flag(FLAG_OF, a >> (w - 1) != 0);
        self.update_zsp(r, w); r
    }
    #[inline]
    fn sar_w(&mut self, a: u32, c: u8, w: u32) -> u32 {
        let cnt = (c & 31) as u32; if cnt == 0 { return a; }
        let signed = (((a as u64) << (64 - w)) as i64) >> (64 - w);
        let r = ((signed >> cnt) as u64 & ((1u64 << w) - 1)) as u32;
        self.set_flag(FLAG_CF, (signed >> (cnt - 1)) & 1 != 0);
        self.set_flag(FLAG_OF, false);
        self.update_zsp(r, w); r
    }
    #[inline]
    fn rol_w(&mut self, a: u32, c: u8, w: u32) -> u32 {
        let cnt = (c & 31) as u32; if cnt == 0 { return a; }
        let n = cnt % w;
        let r = if n == 0 { a } else { (((a as u64) << n | (a as u64) >> (w - n)) & ((1u64 << w) - 1)) as u32 };
        let carry = r & 1 != 0;
        self.set_flag(FLAG_CF, carry);
        self.set_flag(FLAG_OF, (r >> (w - 1) != 0) != carry);
        r
    }
    #[inline]
    fn ror_w(&mut self, a: u32, c: u8, w: u32) -> u32 {
        let cnt = (c & 31) as u32; if cnt == 0 { return a; }
        let n = cnt % w;
        let r = if n == 0 { a } else { (((a as u64) >> n | (a as u64) << (w - n)) & ((1u64 << w) - 1)) as u32 };
        let top = r >> (w - 1) != 0;
        self.set_flag(FLAG_CF, top);
        self.set_flag(FLAG_OF, top != ((r >> (w - 2)) & 1 != 0));
        r
    }
    #[inline] pub fn shl32(&mut self, a: u32, c: u8) -> u32 { self.shl_w(a, c, 32) }
    #[inline] pub fn shr32(&mut self, a: u32, c: u8) -> u32 { self.shr_w(a, c, 32) }
    #[inline] pub fn sar32(&mut self, a: u32, c: u8) -> u32 { self.sar_w(a, c, 32) }
    #[inline] pub fn shl16(&mut self, a: u16, c: u8) -> u16 { self.shl_w(a as u32, c, 16) as u16 }
    #[inline] pub fn shr16(&mut self, a: u16, c: u8) -> u16 { self.shr_w(a as u32, c, 16) as u16 }
    #[inline] pub fn sar16(&mut self, a: u16, c: u8) -> u16 { self.sar_w(a as u32, c, 16) as u16 }
    #[inline] pub fn shl8(&mut self, a: u8, c: u8) -> u8 { self.shl_w(a as u32, c, 8) as u8 }
    #[inline] pub fn shr8(&mut self, a: u8, c: u8) -> u8 { self.shr_w(a as u32, c, 8) as u8 }
    #[inline] pub fn sar8(&mut self, a: u8, c: u8) -> u8 { self.sar_w(a as u32, c, 8) as u8 }
    #[inline] pub fn rol32(&mut self, a: u32, c: u8) -> u32 { self.rol_w(a, c, 32) }
    #[inline] pub fn ror32(&mut self, a: u32, c: u8) -> u32 { self.ror_w(a, c, 32) }
    #[inline] pub fn rol16(&mut self, a: u16, c: u8) -> u16 { self.rol_w(a as u32, c, 16) as u16 }
    #[inline] pub fn ror16(&mut self, a: u16, c: u8) -> u16 { self.ror_w(a as u32, c, 16) as u16 }
    #[inline] pub fn rol8(&mut self, a: u8, c: u8) -> u8 { self.rol_w(a as u32, c, 8) as u8 }
    #[inline] pub fn ror8(&mut self, a: u8, c: u8) -> u8 { self.ror_w(a as u32, c, 8) as u8 }
    #[inline]
    pub fn shld32(&mut self, dst: u32, src: u32, c: u8) -> u32 {
        let cnt = (c & 31) as u32; if cnt == 0 { return dst; }
        let r = (dst << cnt) | (src >> (32 - cnt));
        self.set_flag(FLAG_CF, ((dst >> (32 - cnt)) & 1) != 0);
        self.set_flag(FLAG_OF, (r ^ dst) & 0x8000_0000 != 0);
        self.update_zsp(r, 32); r
    }
    #[inline]
    pub fn shrd32(&mut self, dst: u32, src: u32, c: u8) -> u32 {
        let cnt = (c & 31) as u32; if cnt == 0 { return dst; }
        let r = (dst >> cnt) | (src << (32 - cnt));
        self.set_flag(FLAG_CF, ((dst >> (cnt - 1)) & 1) != 0);
        self.set_flag(FLAG_OF, (r ^ dst) & 0x8000_0000 != 0);
        self.update_zsp(r, 32); r
    }

    #[inline]
    pub fn mul32(&mut self, rhs: u32) {
        let res = (self.eax as u64) * (rhs as u64);
        self.eax = res as u32; self.edx = (res >> 32) as u32;
        let ov = self.edx != 0; self.set_flag(FLAG_CF, ov); self.set_flag(FLAG_OF, ov);
    }
    #[inline]
    pub fn mul16(&mut self, rhs: u16) {
        let res = (self.ax() as u32) * (rhs as u32);
        self.set_ax(res as u16); self.set_dx((res >> 16) as u16);
        let ov = (res >> 16) != 0; self.set_flag(FLAG_CF, ov); self.set_flag(FLAG_OF, ov);
    }
    #[inline]
    pub fn mul8(&mut self, rhs: u8) {
        let res = (self.al() as u16) * (rhs as u16);
        self.set_ax(res);
        let ov = (res >> 8) != 0; self.set_flag(FLAG_CF, ov); self.set_flag(FLAG_OF, ov);
    }
    #[inline]
    pub fn imul1_32(&mut self, rhs: u32) {
        let res = (self.eax as i32 as i64) * (rhs as i32 as i64);
        self.eax = res as u32; self.edx = ((res as u64) >> 32) as u32;
        let ov = (res as i32 as i64) != res; self.set_flag(FLAG_CF, ov); self.set_flag(FLAG_OF, ov);
    }
    #[inline]
    pub fn imul1_16(&mut self, rhs: u16) {
        let res = (self.ax() as i16 as i32) * (rhs as i16 as i32);
        self.set_ax(res as u16); self.set_dx((res >> 16) as u16);
        let ov = res != res as i16 as i32; self.set_flag(FLAG_CF, ov); self.set_flag(FLAG_OF, ov);
    }
    #[inline]
    pub fn imul1_8(&mut self, rhs: u8) {
        let res = (self.al() as i8 as i16) * (rhs as i8 as i16);
        self.set_ax(res as u16);
        let ov = res != res as i8 as i16; self.set_flag(FLAG_CF, ov); self.set_flag(FLAG_OF, ov);
    }
    /// Two- and three-operand IMUL: the product truncated to `bits`, with
    /// CF and OF reporting that something was lost.
    #[inline]
    pub fn imul_trunc(&mut self, a: u32, b: u32, bits: u32) -> u32 {
        let signed = |v: u32| (((v << (32 - bits)) as i32) >> (32 - bits)) as i64;
        let product = signed(a) * signed(b);
        let r = (product as u64 & ((1u64 << bits) - 1)) as u32;
        let ov = signed(r) != product; self.set_flag(FLAG_CF, ov); self.set_flag(FLAG_OF, ov);
        r
    }
    #[inline]
    pub fn div32(&mut self, rhs: u32) {
        if rhs == 0 { return; }
        let num = ((self.edx as u64) << 32) | (self.eax as u64);
        self.eax = (num / rhs as u64) as u32; self.edx = (num % rhs as u64) as u32;
    }
    #[inline]
    pub fn idiv32(&mut self, rhs: u32) {
        let d = rhs as i32 as i64; if d == 0 { return; }
        let num = (((self.edx as u64) << 32) | (self.eax as u64)) as i64;
        self.eax = num.wrapping_div(d) as u32; self.edx = num.wrapping_rem(d) as u32;
    }

    #[inline]
    pub fn cpuid(&mut self) {
        match self.eax {
            0 => { self.eax = 1; self.ebx = 0x756e_6547; self.edx = 0x4965_6e69; self.ecx = 0x6c65_746e; }
            1 => { self.eax = 0x0000_0683; self.ebx = 0; self.ecx = 0; self.edx = (1<<0)|(1<<4)|(1<<15); } // x87 only: SIMD paths are not lifted
            _ => { self.eax = 0; self.ebx = 0; self.ecx = 0; self.edx = 0; }
        }
    }

    #[inline] pub fn cond_o(&self) -> bool { self.of() }
    #[inline] pub fn cond_no(&self) -> bool { !self.of() }
    #[inline] pub fn cond_b(&self) -> bool { self.cf() }
    #[inline] pub fn cond_ae(&self) -> bool { !self.cf() }
    #[inline] pub fn cond_e(&self) -> bool { self.zf() }
    #[inline] pub fn cond_ne(&self) -> bool { !self.zf() }
    #[inline] pub fn cond_be(&self) -> bool { self.cf() || self.zf() }
    #[inline] pub fn cond_a(&self) -> bool { !self.cf() && !self.zf() }
    #[inline] pub fn cond_s(&self) -> bool { self.sf() }
    #[inline] pub fn cond_ns(&self) -> bool { !self.sf() }
    #[inline] pub fn cond_p(&self) -> bool { self.pf() }
    #[inline] pub fn cond_np(&self) -> bool { !self.pf() }
    #[inline] pub fn cond_l(&self) -> bool { self.sf() != self.of() }
    #[inline] pub fn cond_ge(&self) -> bool { self.sf() == self.of() }
    #[inline] pub fn cond_le(&self) -> bool { self.zf() || (self.sf() != self.of()) }
    #[inline] pub fn cond_g(&self) -> bool { !self.zf() && (self.sf() == self.of()) }

    #[inline] pub fn fpu_push(&mut self, val: f64) { self.fpu_top = (self.fpu_top + 7) & 7; self.fpu_st[self.fpu_top] = val; }
    #[inline] pub fn fpu_pop(&mut self) -> f64 { let v = self.fpu_st[self.fpu_top]; self.fpu_top = (self.fpu_top + 1) & 7; v }
    #[inline] pub fn fpu_get(&self, i: usize) -> f64 { self.fpu_st[(self.fpu_top + i) & 7] }
    #[inline] pub fn fpu_set(&mut self, i: usize, val: f64) { let idx = (self.fpu_top + i) & 7; self.fpu_st[idx] = val; }

    /// Round according to the x87 control word's RC field.
    #[inline] pub fn fpu_rint(&self, v: f64) -> f64 {
        match (self.fpu_cw >> 10) & 3 {
            0 => v.round_ties_even(),
            1 => v.floor(),
            2 => v.ceil(),
            _ => v.trunc(),
        }
    }

    #[inline]
    pub fn fpu_compare(&mut self, a: f64, b: f64) {
        self.fpu_sw &= !0x4500;
        if a.is_nan() || b.is_nan() { self.fpu_sw |= 0x4500; }
        else if a < b { self.fpu_sw |= 0x0100; }
        else if a == b { self.fpu_sw |= 0x4000; }
    }

    #[inline]
    pub fn fpu_compare_eflags(&mut self, a: f64, b: f64) {
        self.set_flag(FLAG_OF, false);
        self.set_flag(FLAG_SF, false);
        if a.is_nan() || b.is_nan() {
            self.set_flag(FLAG_ZF, true); self.set_flag(FLAG_PF, true); self.set_flag(FLAG_CF, true);
        } else if a < b {
            self.set_flag(FLAG_ZF, false); self.set_flag(FLAG_PF, false); self.set_flag(FLAG_CF, true);
        } else if a == b {
            self.set_flag(FLAG_ZF, true); self.set_flag(FLAG_PF, false); self.set_flag(FLAG_CF, false);
        } else {
            self.set_flag(FLAG_ZF, false); self.set_flag(FLAG_PF, false); self.set_flag(FLAG_CF, false);
        }
    }

    #[inline]
    pub fn sahf(&mut self) {
        let ah = self.ah() as u32;
        let mask = FLAG_SF | FLAG_ZF | FLAG_AF | FLAG_PF | FLAG_CF;
        self.eflags = (self.eflags & !mask) | (ah & mask);
    }

    #[inline]
    pub fn lahf(&mut self) {
        let mask = FLAG_SF | FLAG_ZF | FLAG_AF | FLAG_PF | FLAG_CF;
        self.set_ah(((self.eflags & mask) | 0x02) as u8);
    }

    #[inline]
    pub fn unsupported_insn(&mut self, va: u32, mnem: &'static str) {
        self.unsupported_insns += 1;
        self.last_unsupported = Some((va, mnem));
    }
}

#[cfg(test)]
mod flag_tests {
    use super::*;

    #[test]
    fn zero_sign_and_parity_match_their_definitions() {
        let mut cpu = GuestCpu::new_stub(0);
        let values = (0..=0x1FFFFu32).chain((0..32).flat_map(|n| [1u32 << n, !(1u32 << n)])).chain([u32::MAX]);
        for v in values {
            for bits in [8u32, 16, 32] {
                cpu.eflags = u32::MAX;
                cpu.update_zsp(v, bits);
                let r = v & (u32::MAX >> (32 - bits));
                assert_eq!(cpu.zf(), r == 0, "{v:#x}/{bits}");
                assert_eq!(cpu.sf(), r >> (bits - 1) & 1 != 0, "{v:#x}/{bits}");
                assert_eq!(cpu.pf(), (r as u8).count_ones() % 2 == 0, "{v:#x}/{bits}");
                assert!(cpu.cf() && cpu.of() && cpu.df(), "other flags changed");
            }
        }
    }
}
