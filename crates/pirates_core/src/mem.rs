use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

pub const STACK_BASE: u32 = 0x0010_0000;
pub const STACK_SIZE: usize = 0x0010_0000; // 1 MiB
pub const STACK_TOP: u32 = STACK_BASE + STACK_SIZE as u32;

pub const IMAGE_BASE: u32 = 0x0040_0000;
pub const IMAGE_SPAN: usize = 0x0060_0000; // 6 MiB covers Pirates!.exe (SizeOfImage ~0x4F1000)

pub const HEAP_BASE: u32 = 0x1000_0000;
pub const HEAP_SIZE: usize = 0x1000_0000; // 256 MiB guest heap for Pirates! FPK assets

/// Read-only file views (MapViewOfFile). The game keeps all of its asset packs
/// mapped, far more than fits in the heap, so they are backed by host memory.
pub const VIEW_BASE: u32 = 0x4000_0000;
pub const VIEW_END: u32 = 0x7C00_0000;

pub type ViewData = std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>;

struct View {
    base: u32,
    data: ViewData,
    offset: usize,
    len: usize,
}

pub const COM_BASE: u32 = 0x7E00_0000;
pub const COM_SIZE: usize = 0x0001_0000;

pub const TEB_BASE: u32 = 0x7EFD_D000;
pub const TEB_SIZE: usize = 0x0001_0000;

pub const THUNK_BASE: u32 = 0x7F00_0000;

/// The stack, image and heap live in one host block indexed by guest address, so
/// the usual access is one comparison. Pages never touched cost no memory.
const LOW_END: u32 = HEAP_BASE + HEAP_SIZE as u32;
/// Addresses from `STACK_BASE` that any access width can use directly.
const FAST_SPAN: u32 = LOW_END - STACK_BASE - 8;

pub struct GuestMem {
    low: Vec<u8>,
    pub com_buf: Vec<u8>,
    pub teb: Vec<u8>,
    pub heap_cursor: u32,
    pub alloc_sizes: HashMap<u32, u32>,
    free_ranges: BTreeMap<u32, u32>,
    views: Vec<View>,
    pub unmapped_reads: u64,
    pub unmapped_writes: u64,
}

impl GuestMem {
    pub fn new() -> Self {
        let mut mem = Self {
            low: vec![0u8; LOW_END as usize],
            com_buf: vec![0u8; COM_SIZE],
            teb: vec![0u8; TEB_SIZE],
            heap_cursor: HEAP_BASE + 0x1000,
            alloc_sizes: HashMap::new(),
            free_ranges: BTreeMap::new(),
            views: Vec::new(),
            unmapped_reads: 0,
            unmapped_writes: 0,
        };
        // Initialize TEB: fs:[0] = 0xFFFFFFFF (SEH end), fs:[0x18] = TEB_BASE, fs:[0x30] = PEB
        mem.write_u32(TEB_BASE, 0xFFFF_FFFF);
        mem.write_u32(TEB_BASE + 0x04, STACK_TOP);
        mem.write_u32(TEB_BASE + 0x08, STACK_BASE);
        mem.write_u32(TEB_BASE + 0x18, TEB_BASE);
        mem.write_u32(TEB_BASE + 0x30, TEB_BASE + 0x1000);
        mem
    }

    pub fn load_pe_file(&mut self, path: &Path) -> Result<u32, String> {
        let data = fs::read(path).map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        self.load_pe_bytes(&data)
    }

    pub fn load_pe_bytes(&mut self, data: &[u8]) -> Result<u32, String> {
        if data.len() < 0x200 || &data[0..2] != b"MZ" {
            return Err("Invalid MZ header".into());
        }
        let pe_off = u32::from_le_bytes([data[0x3C], data[0x3D], data[0x3E], data[0x3F]]) as usize;
        if &data[pe_off..pe_off + 4] != b"PE\0\0" {
            return Err("Invalid PE signature".into());
        }
        let num_sections = u16::from_le_bytes([data[pe_off + 6], data[pe_off + 7]]) as usize;
        let opt_size = u16::from_le_bytes([data[pe_off + 20], data[pe_off + 21]]) as usize;
        let opt_off = pe_off + 24;
        let entry_rva = u32::from_le_bytes([
            data[opt_off + 16],
            data[opt_off + 17],
            data[opt_off + 18],
            data[opt_off + 19],
        ]);
        let size_of_headers = u32::from_le_bytes([
            data[opt_off + 60],
            data[opt_off + 61],
            data[opt_off + 62],
            data[opt_off + 63],
        ]) as usize;

        // Copy PE headers into IMAGE_BASE
        let image = &mut self.low[IMAGE_BASE as usize..IMAGE_BASE as usize + IMAGE_SPAN];
        let hdr_len = size_of_headers.min(data.len()).min(image.len());
        image[..hdr_len].copy_from_slice(&data[..hdr_len]);

        // Copy sections into IMAGE_BASE + VirtualAddress
        let sec_table = opt_off + opt_size;
        for i in 0..num_sections {
            let off = sec_table + i * 40;
            let va = u32::from_le_bytes([data[off + 12], data[off + 13], data[off + 14], data[off + 15]]) as usize;
            let raw_size = u32::from_le_bytes([data[off + 16], data[off + 17], data[off + 18], data[off + 19]]) as usize;
            let raw_ptr = u32::from_le_bytes([data[off + 20], data[off + 21], data[off + 22], data[off + 23]]) as usize;
            if raw_size > 0 && raw_ptr + raw_size <= data.len() && va + raw_size <= image.len() {
                image[va..va + raw_size].copy_from_slice(&data[raw_ptr..raw_ptr + raw_size]);
            }
        }

        Ok(IMAGE_BASE + entry_rva)
    }

    pub fn alloc(&mut self, size: u32) -> u32 {
        let Some(n) = size.max(16).checked_add(15) else { return 0; };
        let aligned = n & !15;
        if let Some((ptr, bytes)) = self.free_ranges.iter().find_map(|(&p,&n)| (n >= aligned).then_some((p,n))) {
            self.free_ranges.remove(&ptr);
            if bytes > aligned { self.free_ranges.insert(ptr + aligned, bytes - aligned); }
            self.alloc_sizes.insert(ptr, aligned);
            return ptr;
        }
        let ptr = self.heap_cursor;
        let Some(end) = ptr.checked_add(aligned) else { return 0; };
        if end > LOW_END {
            return 0;
        }
        self.heap_cursor = end;
        self.alloc_sizes.insert(ptr, aligned);
        ptr
    }

    pub fn alloc_zeroed(&mut self, size: u32) -> u32 {
        let ptr = self.alloc(size);
        if ptr != 0 {
            let off = ptr as usize;
            if let Some(block) = self.low.get_mut(off..off + size as usize) {
                block.fill(0);
            }
        }
        ptr
    }

    pub fn alloc_cstr(&mut self, s: &str) -> u32 {
        let bytes = s.as_bytes();
        let ptr = self.alloc_zeroed((bytes.len() + 1) as u32);
        if ptr != 0 {
            self.write_bytes(ptr, bytes);
            self.write_u8(ptr + bytes.len() as u32, 0);
        }
        ptr
    }

    pub fn realloc(&mut self, ptr: u32, new_size: u32) -> u32 {
        if ptr == 0 {
            return self.alloc(new_size);
        }
        let old_size = self.alloc_sizes.get(&ptr).copied().unwrap_or(0);
        if new_size == 0 { self.free(ptr); return 0; }
        if new_size <= old_size { return ptr; }
        let new_ptr = self.alloc(new_size);
        if new_ptr != 0 && old_size > 0 {
            let copy_len = old_size.min(new_size) as usize;
            let (src, dst) = (ptr as usize, new_ptr as usize);
            if src + copy_len <= self.low.len() && dst + copy_len <= self.low.len() {
                self.low.copy_within(src..src + copy_len, dst);
            }
            self.free(ptr);
        }
        new_ptr
    }

    pub fn free(&mut self, ptr: u32) {
        let Some(mut size) = self.alloc_sizes.remove(&ptr) else { return; };
        let mut addr = ptr;
        if let Some((&p,&n)) = self.free_ranges.range(..ptr).next_back() {
            if p + n == addr {
                self.free_ranges.remove(&p);
                addr = p;
                size += n;
            }
        }
        if let Some(n) = self.free_ranges.remove(&(addr + size)) { size += n; }
        if addr + size == self.heap_cursor { self.heap_cursor = addr; }
        else { self.free_ranges.insert(addr, size); }
    }

    /// Expose `len` bytes of `data` from `offset` to the guest; 0 if no room.
    pub fn map_view(&mut self, data: ViewData, offset: usize, len: usize) -> u32 {
        let total = (*data).as_ref().len();
        if offset > total || len > total - offset {
            return 0;
        }
        // First gap, keeping the list sorted by address. 64 KiB granularity.
        let span = |n: usize| ((n.max(1) as u64) + 0xFFFF) & !0xFFFF;
        let mut base = VIEW_BASE as u64;
        let mut index = 0;
        while let Some(v) = self.views.get(index) {
            if base + span(len) <= v.base as u64 {
                break;
            }
            base = v.base as u64 + span(v.len);
            index += 1;
        }
        if base + span(len) > VIEW_END as u64 {
            return 0;
        }
        self.views.insert(index, View { base: base as u32, data, offset, len });
        base as u32
    }

    pub fn unmap_view(&mut self, base: u32) -> bool {
        let before = self.views.len();
        self.views.retain(|v| v.base != base);
        before != self.views.len()
    }

    #[inline(never)]
    fn resolve_view(&self, addr: u32, len: usize) -> Option<&[u8]> {
        let index = self.views.partition_point(|v| v.base <= addr).checked_sub(1)?;
        let v = &self.views[index];
        let at = (addr - v.base) as usize;
        if at + len > v.len {
            return None;
        }
        Some(&(*v.data).as_ref()[v.offset + at..v.offset + at + len])
    }

    pub fn bytes(&self, addr: u32, len: usize) -> Option<&[u8]> { self.resolve(addr, len) }

    #[inline]
    fn in_low(addr: u32, len: usize) -> bool {
        addr >= STACK_BASE && addr as u64 + len as u64 <= LOW_END as u64
    }

    #[inline]
    fn resolve(&self, addr: u32, len: usize) -> Option<&[u8]> {
        if Self::in_low(addr, len) {
            Some(&self.low[addr as usize..addr as usize + len])
        } else if addr >= TEB_BASE && ((addr - TEB_BASE) as usize) + len <= self.teb.len() {
            let o = (addr - TEB_BASE) as usize;
            Some(&self.teb[o..o + len])
        } else if addr >= COM_BASE && ((addr - COM_BASE) as usize) + len <= self.com_buf.len() {
            let o = (addr - COM_BASE) as usize;
            Some(&self.com_buf[o..o + len])
        } else {
            self.resolve_view(addr, len)
        }
    }

    #[inline]
    fn resolve_mut(&mut self, addr: u32, len: usize) -> Option<&mut [u8]> {
        if Self::in_low(addr, len) {
            Some(&mut self.low[addr as usize..addr as usize + len])
        } else if addr >= TEB_BASE && ((addr - TEB_BASE) as usize) + len <= self.teb.len() {
            let o = (addr - TEB_BASE) as usize;
            Some(&mut self.teb[o..o + len])
        } else if addr >= COM_BASE && ((addr - COM_BASE) as usize) + len <= self.com_buf.len() {
            let o = (addr - COM_BASE) as usize;
            Some(&mut self.com_buf[o..o + len])
        } else {
            None
        }
    }

    #[cold]
    #[inline(never)]
    fn read_other<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        let mut out = [0u8; N];
        match self.resolve(addr, N) {
            Some(s) => out.copy_from_slice(s),
            None => self.unmapped_reads += 1,
        }
        out
    }

    #[cold]
    #[inline(never)]
    fn write_other<const N: usize>(&mut self, addr: u32, val: [u8; N]) {
        match self.resolve_mut(addr, N) {
            Some(s) => s.copy_from_slice(&val),
            None => self.unmapped_writes += 1,
        }
    }

    #[inline(always)]
    fn read<const N: usize>(&mut self, addr: u32) -> [u8; N] {
        if addr.wrapping_sub(STACK_BASE) < FAST_SPAN {
            // SAFETY: `low` is LOW_END bytes and the check leaves 8 spare.
            unsafe { self.low.as_ptr().add(addr as usize).cast::<[u8; N]>().read_unaligned() }
        } else {
            self.read_other(addr)
        }
    }

    #[inline(always)]
    fn write<const N: usize>(&mut self, addr: u32, val: [u8; N]) {
        if addr.wrapping_sub(STACK_BASE) < FAST_SPAN {
            // SAFETY: as in `read`.
            unsafe { self.low.as_mut_ptr().add(addr as usize).cast::<[u8; N]>().write_unaligned(val) }
        } else {
            self.write_other(addr, val)
        }
    }

    #[inline(always)]
    pub fn read_u8(&mut self, addr: u32) -> u8 {
        u8::from_le_bytes(self.read(addr))
    }

    #[inline(always)]
    pub fn write_u8(&mut self, addr: u32, val: u8) {
        self.write(addr, val.to_le_bytes())
    }

    #[inline(always)]
    pub fn read_u16(&mut self, addr: u32) -> u16 {
        u16::from_le_bytes(self.read(addr))
    }

    #[inline(always)]
    pub fn write_u16(&mut self, addr: u32, val: u16) {
        self.write(addr, val.to_le_bytes())
    }

    #[inline(always)]
    pub fn read_u32(&mut self, addr: u32) -> u32 {
        u32::from_le_bytes(self.read(addr))
    }

    #[inline(always)]
    pub fn write_u32(&mut self, addr: u32, val: u32) {
        self.write(addr, val.to_le_bytes())
    }

    #[inline(always)]
    pub fn read_u64(&mut self, addr: u32) -> u64 {
        u64::from_le_bytes(self.read(addr))
    }

    #[inline(always)]
    pub fn write_u64(&mut self, addr: u32, val: u64) {
        self.write(addr, val.to_le_bytes())
    }

    pub fn write_bytes(&mut self, addr: u32, data: &[u8]) {
        if let Some(s) = self.resolve_mut(addr, data.len()) {
            s.copy_from_slice(data);
        } else {
            for (i, &b) in data.iter().enumerate() {
                self.write_u8(addr.wrapping_add(i as u32), b);
            }
        }
    }

    pub fn read_cstr(&mut self, addr: u32) -> String {
        if addr == 0 {
            return String::new();
        }
        let mut out = Vec::new();
        for i in 0..1024u32 {
            let b = self.read_u8(addr.wrapping_add(i));
            if b == 0 {
                break;
            }
            out.push(b);
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}
