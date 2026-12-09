//! Fixed-function D3D9 resource and draw bridge. Guest pointers are offsets
//! in GuestMem, never pointers to host allocations.
use super::{alloc_com_object, arg, ret_stdcall, GuestCpu, ShimState};
use std::collections::HashMap;

const INVALID: u32 = 0x8876086c;
const NO_MEMORY: u32 = 0x8876017c;
const DXT1: u32 = u32::from_le_bytes(*b"DXT1");
const DXT3: u32 = u32::from_le_bytes(*b"DXT3");
const DXT5: u32 = u32::from_le_bytes(*b"DXT5");
const IDENTITY: [f32; 16] = [1.,0.,0.,0., 0.,1.,0.,0., 0.,0.,1.,0., 0.,0.,0.,1.];

// IDirect3DDevice9 stdcall words, including `this`. Unsupported methods
// still have to unwind their real arguments or they corrupt the guest stack.
pub(super) const DEVICE_ARGS:[u32;119]=[
    3,1,1,1,1,1,2,2,3,2,4,4,2,3,3,1,2,5,5,3,2,4,3,9,10,8,7,7,9,9,5,3,
    3,3,6,4,7,3,3,2,2,1,1,7,3,3,3,2,2,2,2,3,3,3,3,3,3,3,3,3,1,2,2,2,
    3,3,4,4,4,4,2,3,3,2,2,2,2,2,1,2,1,4,7,5,9,7,3,2,2,2,2,3,2,2,4,4,
    4,4,4,4,5,5,3,3,2,2,3,2,2,4,4,4,4,4,4,4,4,2,3
];

#[derive(Clone, Copy)]
struct Level { w:u32, h:u32, fmt:u32, ptr:u32, pitch:u32, usage:u32, pool:u32 }
impl Level {
    fn layout(w:u32,h:u32,fmt:u32) -> Option<(u32,u32)> {
        if !(1..=4096).contains(&w) || !(1..=4096).contains(&h) {return None}
        let b = match fmt {
            DXT1 => 8, DXT3|DXT5 => 16,
            20 => 3, 21|22|32|33|75|77 => 4, 23..=26|51|70|80 => 2, 28|50 => 1, _ => return None
        };
        let (pitch,rows) = if matches!(fmt,DXT1|DXT3|DXT5) { (w.div_ceil(4)*b, h.div_ceil(4)) } else { (w*b,h) };
        Some((pitch,pitch*rows))
    }
    fn new(cpu:&mut GuestCpu,w:u32,h:u32,fmt:u32,usage:u32,pool:u32) -> Result<Self,u32> {
        let (pitch,n)=Self::layout(w,h,fmt).ok_or(INVALID)?;
        let ptr=cpu.mem.alloc_zeroed(n);
        if ptr==0 {return Err(NO_MEMORY)}
        Ok(Self{w,h,fmt,ptr,pitch,usage,pool})
    }
    fn desc(self,cpu:&mut GuestCpu,out:u32)->u32 {
        if out==0 {return INVALID}
        for (i,v) in [self.fmt,1,self.usage,self.pool,0,0,self.w,self.h].into_iter().enumerate(){
            cpu.mem.write_u32(out+4*i as u32,v);
        }
        0
    }
    fn lock(self,cpu:&mut GuestCpu,out:u32,rect:u32)->u32 {
        if out==0{return INVALID}
        let off = if rect==0 {0} else {
            let [l,t,r,b]=std::array::from_fn(|i|cpu.mem.read_u32(rect+i as u32*4));
            if l>=r||t>=b||r>self.w||b>self.h{return INVALID}
            if matches!(self.fmt,DXT1|DXT3|DXT5){
                if (l|t)%4!=0{return INVALID}
                (t/4)*self.pitch+(l/4)*if self.fmt==DXT1{8}else{16}
            } else {t*self.pitch+l*(self.pitch/self.w)}
        };
        cpu.mem.write_u32(out,self.pitch);
        cpu.mem.write_u32(out+4,self.ptr+off);
        0
    }
}

#[derive(Clone, Copy)]
struct Buffer { ptr:u32, size:u32, fmt:u32, usage:u32, pool:u32, fvf:u32, idx:bool }
enum Data { Buffer(Buffer), Texture(Vec<Level>), Surface(Level), Decl(Layout) }
struct Object { refs:u32, data:Data }
#[derive(Default, Clone, Copy)]
struct Stream { buf:u32, offset:u32, stride:u32 }
struct Decoded { w:usize,h:usize,pixels:Vec<u32>,#[cfg_attr(not(target_os="android"),allow(dead_code))]serial:u64 }
fn next_serial()->u64{
    static N:std::sync::atomic::AtomicU64=std::sync::atomic::AtomicU64::new(1);
    N.fetch_add(1,std::sync::atomic::Ordering::Relaxed)
}
/// Drop any GPU copy of a guest surface.
fn forget(_ptr:u32){
    #[cfg(target_os="android")]
    crate::gpu::invalidate(_ptr);
}

pub(super) struct DrawState {
    res:HashMap<u32,Object>,
    owners:HashMap<u32,usize>,
    decoded:HashMap<u32,Decoded>,
    streams:[Stream;16], indices:u32, tex:[u32;8], fvf:u32, vdecl:u32,
    world:[f32;16],view:[f32;16],proj:[f32;16],tex_mat:[[f32;16];2],
    vp:Option<(u32,u32,u32,u32,f32,f32)>,
    rs:[u32;256], depth:Vec<f32>, rt:u32, primary:u32, ds:u32,
    stage:[[u32;33];8], sampler:[[u32;14];16], material:[u32;17], material_set:bool,
    lights:HashMap<u32,[u32;26]>, enabled_lights:HashMap<u32,u32>,
    pub submits:u64, pub triangles:u64,
    /// The GPU has drawn on the screen since its guest memory was last written.
    screen_stale:bool,
}
impl Default for DrawState {
    fn default()->Self {
        let mut rs=[0;256];
        rs[7]=1;   // ZENABLE
        rs[14]=1;  // ZWRITEENABLE
        rs[19]=2;  // SRCBLEND = ONE
        rs[20]=1;  // DESTBLEND = ZERO
        rs[22]=3;  // CULLMODE = CCW
        rs[23]=4;  // ZFUNC = LESSEQUAL
        rs[25]=8;  // ALPHAFUNC = ALWAYS
        rs[60]=0xFFFF_FFFF; // TEXTUREFACTOR
        rs[137]=1; // LIGHTING
        rs[168]=0xF; // COLORWRITEENABLE
        rs[53]=1; rs[54]=1; rs[55]=1; rs[56]=8; // stencil: keep / always
        rs[58]=0xFFFF_FFFF; rs[59]=0xFFFF_FFFF;
        rs[186]=1; rs[187]=1; rs[188]=1; rs[189]=8;
        rs[141]=1; // COLORVERTEX
        rs[145]=1; // DIFFUSEMATERIALSOURCE = COLOR1
        let mut stage=[[0;33];8];
        stage[0][1]=4; // COLOROP = MODULATE
        stage[0][2]=2; // COLORARG1 = TEXTURE
        stage[0][3]=1; // COLORARG2 = CURRENT
        stage[0][4]=2; // ALPHAOP = SELECTARG1
        stage[0][5]=2; // ALPHAARG1 = TEXTURE
        stage[0][6]=1; // ALPHAARG2 = CURRENT
        for s in 1..8 { stage[s][1]=1; stage[s][4]=1; } // DISABLE
        for s in 0..8 { stage[s][11]=s as u32; } // TEXCOORDINDEX
        let mut sampler=[[0;14];16];
        for s in 0..16 { sampler[s][1]=1; sampler[s][2]=1; } // ADDRESSU/V = WRAP
        Self{res:HashMap::new(),owners:HashMap::new(),decoded:HashMap::new(),streams:[Stream::default();16],
            indices:0,tex:[0;8],fvf:0,vdecl:0,world:IDENTITY,view:IDENTITY,proj:IDENTITY,
            tex_mat:[IDENTITY,IDENTITY],vp:None,rs,
            depth:Vec::new(),rt:0,primary:0,ds:0,submits:0,triangles:0,screen_stale:true,
            stage,sampler,material:[0;17],material_set:false,lights:HashMap::new(),enabled_lights:HashMap::new()}
    }
}
impl DrawState {
    fn level(&self,handle:u32,index:u32)->Option<Level>{
        match &self.res.get(&handle)?.data {
            Data::Texture(m)=>m.get(index as usize).copied(),
            Data::Surface(l) if index==0=>Some(*l),_=>None
        }
    }
    fn buffer(&self,h:u32)->Option<Buffer>{match self.res.get(&h)?.data {Data::Buffer(b)=>Some(b),_=>None}}
    fn decl(&self,h:u32)->Option<Layout>{match self.res.get(&h)?.data {Data::Decl(l)=>Some(l),_=>None}}
    fn retain(&mut self,id:u32)->u32{
        if let Some(o)=self.res.get_mut(&id){o.refs+=1;o.refs}else{0}
    }
    fn release(&mut self,cpu:&mut GuestCpu,id:u32)->u32{
        let Some(o)=self.res.get_mut(&id) else {return 0};
        o.refs-=1;
        if o.refs!=0{return o.refs}
        let mut drop_level=|l:Level|{
            if let Some(n)=self.owners.get_mut(&l.ptr) {
                *n-=1;
                if *n==0 { self.owners.remove(&l.ptr); self.decoded.remove(&l.ptr); forget(l.ptr); cpu.mem.free(l.ptr); }
            }
        };
        match self.res.remove(&id).unwrap().data {
            Data::Buffer(b)=>cpu.mem.free(b.ptr),
            Data::Texture(t)=>t.into_iter().for_each(drop_level),
            Data::Surface(l)=>drop_level(l),
            Data::Decl(_)=>{},
        }
        cpu.mem.free(id);0
    }
}

pub(super) fn reset_backbuffer(cpu: &mut GuestCpu, s: &mut ShimState) {
    let old_p = s.draw.primary;
    let old_rt = s.draw.rt;
    let old_ds = s.draw.ds;
    if old_rt != 0 && old_rt == old_p {
        s.draw.rt = 0;
        s.draw.release(cpu, old_rt);
    }
    if old_p != 0 {
        s.draw.primary = 0;
        s.draw.release(cpu, old_p);
    }
    if old_ds != 0 {
        s.draw.ds = 0;
        s.draw.release(cpu, old_ds);
    }
    s.draw.vp = None;
    let count = (s.width * s.height) as usize;
    s.framebuffer.resize(count, s.clear_color);
    s.draw.depth.resize(count, 1.0);
}

fn object(cpu:&mut GuestCpu,s:&mut ShimState,tag:&str,slots:usize,data:Data)->u32{
    let id=alloc_com_object(cpu,s,tag,slots);
    if id==0 { return 0 }
    let mut own=|l:&Level|*s.draw.owners.entry(l.ptr).or_default()+=1;
    match &data{Data::Texture(t)=>t.iter().for_each(own),Data::Surface(l)=>own(l),_=>{}}
    s.draw.res.insert(id,Object{refs:1,data});id
}
fn surface(cpu:&mut GuestCpu,s:&mut ShimState,l:Level)->u32{object(cpu,s,"IDirect3DSurface9",17,Data::Surface(l))}
fn store(cpu:&mut GuestCpu,out:u32,id:u32)->u32{
    if out==0{return INVALID}
    cpu.mem.write_u32(out,id);if id==0{NO_MEMORY}else{0}
}
fn create_buffer(cpu:&mut GuestCpu,s:&mut ShimState,a:&[u32;9],idx:bool)->u32{
    if a[5]==0||a[1]==0||a[1]>64*1024*1024{return INVALID}
    let ptr=cpu.mem.alloc_zeroed(a[1]);if ptr==0{return NO_MEMORY}
    let b=Buffer{ptr,size:a[1],fmt:if idx{a[3]}else{100},usage:a[2],pool:a[4],fvf:if idx{0}else{a[3]},idx};
    let id=object(cpu,s,if idx{"IDirect3DIndexBuffer9"}else{"IDirect3DVertexBuffer9"},14,Data::Buffer(b));
    if id==0 { cpu.mem.free(ptr); }
    store(cpu,a[5],id)
}
fn create_texture(cpu:&mut GuestCpu,s:&mut ShimState,a:&[u32;9])->u32{
    if a[7]==0 {return INVALID}
    let (w,h)=(a[1],a[2]);
    if Level::layout(w,h,a[5]).is_none(){cpu.mem.write_u32(a[7],0);return INVALID}
    let max=w.max(h).ilog2()+1;
    let count=if a[3]==0{max}else{a[3].min(max)};
    let mut levels=Vec::new();
    for n in 0..count{
        match Level::new(cpu,(w>>n).max(1),(h>>n).max(1),a[5],a[4],a[6]){
            Ok(l)=>levels.push(l),Err(e)=>{for l in levels{cpu.mem.free(l.ptr)} return e}
        }
    }
    let id=object(cpu,s,"IDirect3DTexture9",22,Data::Texture(levels));
    store(cpu,a[7],id)
}
fn create_vertex_decl(cpu:&mut GuestCpu,s:&mut ShimState,elems:u32,out:u32)->u32{
    if elems==0||out==0{return INVALID}
    let mut layout = Layout{transformed:false,normal:None,diffuse:None,uv0:None,uv1:None,required:0};
    for i in 0..32u32 {
        let p = elems + i*8;
        let stream = cpu.mem.read_u16(p);
        if stream == 0xFF { break; }
        let off = cpu.mem.read_u16(p+2) as usize;
        let ty = cpu.mem.read_u8(p+4);
        let usage = cpu.mem.read_u8(p+6);
        let usage_idx = cpu.mem.read_u8(p+7);
        let sz = match ty { 0=>4, 1=>8, 2=>12, 3=>16, 4|5|6|8=>4, 7|9=>8, _=>4 };
        if stream == 0 {
            layout.required = layout.required.max(off + sz);
            match usage {
                0 => layout.transformed = false,
                9 => layout.transformed = true,
                3 => layout.normal = Some(off),
                10 if usage_idx == 0 => layout.diffuse = Some(off),
                5 if usage_idx == 0 => layout.uv0 = Some(off),
                5 if usage_idx == 1 => layout.uv1 = Some(off),
                _ => {}
            }
        }
    }
    let id = object(cpu,s,"IDirect3DVertexDeclaration9",5,Data::Decl(layout));
    store(cpu,out,id)
}

fn resource(cpu:&mut GuestCpu,s:&mut ShimState,ty:&str,n:u32,a:&[u32;9])->Option<(u32,u32)>{
    let id=a[0];
    if !s.draw.res.contains_key(&id){return None}
    Some(match n{
        1=>(1,s.draw.retain(id)),2=>(1,s.draw.release(cpu,id)),
        3=>(2,store(cpu,a[1],s.d3d9_dev)),
        11 if ty.ends_with("Buffer9")=>{
            let b=s.draw.buffer(id)?;
            let ok=a[3]!=0 && a[1]<b.size && a[2]<=b.size-a[1];
            if ok{cpu.mem.write_u32(a[3],b.ptr+a[1])}
            (5,if ok{0}else{INVALID})
        }
        12 if ty.ends_with("Buffer9")=>(1,0),
        13 if ty.ends_with("Buffer9")=>{
            let b=s.draw.buffer(id)?;
            if a[1]!=0{
                let vals=[b.fmt,if b.idx{7}else{6},b.usage,b.pool,b.size,b.fvf];
                for (i,v) in vals.iter().take(if b.idx{5}else{6}).enumerate(){cpu.mem.write_u32(a[1]+4*i as u32,*v)}
            }
            (2,if a[1]!=0{0}else{INVALID})
        }
        13 if ty=="IDirect3DTexture9"=>{let count=match &s.draw.res.get(&id)?.data{Data::Texture(t)=>t.len(),_=>0};(1,count as u32)}
        17 if ty=="IDirect3DTexture9"=>(3,s.draw.level(id,a[1]).map_or(INVALID,|l|l.desc(cpu,a[2]))),
        18 if ty=="IDirect3DTexture9"=>{
            let view=s.draw.level(id,a[1]).filter(|_|a[2]!=0).map(|l|surface(cpu,s,l)).unwrap_or(0);
            (3,store(cpu,a[2],view))
        }
        19 if ty=="IDirect3DTexture9"=>(5,s.draw.level(id,a[1]).map_or(INVALID,|l|{
            #[cfg(target_os="android")]
            fetch_from_gpu(cpu,l,l);
            l.lock(cpu,a[2],a[3])
        })),
        20 if ty=="IDirect3DTexture9"=>{if let Some(l)=s.draw.level(id,a[1]){s.draw.decoded.remove(&l.ptr);forget(l.ptr);} (2,0)}
        12 if ty=="IDirect3DSurface9"=>(2,s.draw.level(id,0)?.desc(cpu,a[1])),
        13 if ty=="IDirect3DSurface9"=>{
            // Unlocking shows this memory, so it must hold the current picture.
            if id==s.draw.primary && s.draw.screen_stale{
                capture_screen(cpu,s,id);
                s.draw.screen_stale=false;
            }
            #[cfg(target_os="android")]
            if id!=s.draw.primary{let l=s.draw.level(id,0)?;fetch_from_gpu(cpu,l,l);}
            (4,s.draw.level(id,0)?.lock(cpu,a[1],a[2]))
        }
        14 if ty=="IDirect3DSurface9"=>{let l=s.draw.level(id,0)?;s.draw.decoded.remove(&l.ptr);forget(l.ptr);if id==s.draw.primary{show_written(cpu,s,l)}(1,0)}
        _=>return None
    })
}

fn primary(cpu:&mut GuestCpu,s:&mut ShimState)->Result<u32,u32>{
    if s.draw.primary==0 {
        let l=Level::new(cpu,s.width,s.height,22,1,0)?;
        s.draw.primary=surface(cpu,s,l);
        if s.draw.primary==0{return Err(NO_MEMORY)}
    }
    Ok(s.draw.primary)
}
fn target(cpu:&mut GuestCpu,s:&mut ShimState)->Result<u32,u32>{
    if s.draw.rt==0 { primary(cpu,s) } else { Ok(s.draw.rt) }
}
fn replace_ref(cpu:&mut GuestCpu,d:&mut DrawState,old:u32,new:u32){
    if new!=old{d.retain(new);d.release(cpu,old);}
}
/// The picture on the back buffer. On the phone it exists only in video
/// memory until it is asked for.
fn screen_pixels(s:&mut ShimState)->&[u32]{
    #[cfg(target_os="android")]
    if let Some(p)=crate::gpu::read_backbuffer(s.width,s.height){s.framebuffer=p;}
    s.framebuffer.resize((s.width*s.height) as usize,0xff000000);
    &s.framebuffer
}
/// Copy the screen into a 32-bit surface's guest memory.
fn capture_screen(cpu:&mut GuestCpu,s:&mut ShimState,dst:u32)->u32{
    let Some(l)=s.draw.level(dst,0)else{return INVALID};
    if !matches!(l.fmt,21|22){return INVALID}
    let (w,h)=(s.width as usize,s.height as usize);
    let pixels=screen_pixels(s);
    let mut line=Vec::with_capacity(l.w as usize*4);
    for y in 0..l.h as usize{
        line.clear();
        let row=&pixels[(y*h/l.h as usize).min(h-1)*w..][..w];
        for x in 0..l.w as usize{line.extend(row[(x*w/l.w as usize).min(w-1)].to_le_bytes());}
        cpu.mem.write_bytes(l.ptr+y as u32*l.pitch,&line);
    }
    if dst!=s.draw.primary{s.draw.decoded.remove(&l.ptr);forget(l.ptr);}
    0
}
/// The guest wrote the screen's pixels itself (movies do): put them on screen.
fn show_written(cpu:&GuestCpu,s:&mut ShimState,l:Level){
    if let Some(d)=decode(cpu,l){
        s.framebuffer=d.pixels;
        #[cfg(target_os="android")]
        crate::gpu::upload_backbuffer(l.w,l.h,&s.framebuffer);
    }
}

/// A surface the GPU drew or copied into holds its picture only in video
/// memory. Bring it into guest memory before the game reads it there.
#[cfg(target_os="android")]
fn fetch_from_gpu(cpu:&mut GuestCpu,from:Level,to:Level)->bool{
    if !matches!(to.fmt,21..=25){return false}
    let Some((w,h,pixels))=crate::gpu::read_target(from.ptr)else{return false};
    static SAID:std::sync::atomic::AtomicU32=std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1,std::sync::atomic::Ordering::Relaxed)<40{
        crate::log_line(&format!("picture read back from the GPU: {w}x{h} into {}x{} fmt {}",to.w,to.h,to.fmt));
    }
    let mut line=Vec::with_capacity(to.w as usize*4);
    for y in 0..to.h{
        line.clear();
        let row=&pixels[((y*h/to.h).min(h-1)*w) as usize..][..w as usize];
        for x in 0..to.w{
            let c=row[(x*w/to.w).min(w-1) as usize];
            let (a,r,g,b)=(c>>24,c>>16&255,c>>8&255,c&255);
            match to.fmt{
                21|22=>line.extend(c.to_le_bytes()),
                23=>line.extend((((r>>3)<<11|(g>>2)<<5|b>>3) as u16).to_le_bytes()),
                _=>line.extend((((a>>7)<<15|(r>>3)<<10|(g>>3)<<5|b>>3) as u16).to_le_bytes()),
            }
        }
        cpu.mem.write_bytes(to.ptr+y*to.pitch,&line);
    }
    true
}

fn copy_surface_bytes(cpu:&mut GuestCpu,s:&mut ShimState,src_h:u32,dst_h:u32)->u32{
    let (Some(sl),Some(dl))=(s.draw.level(src_h,0),s.draw.level(dst_h,0)) else {return INVALID};
    // Off the phone's GPU path the screen has to be fetched before copying it.
    #[cfg(not(target_os="android"))]
    if src_h==s.draw.primary{capture_screen(cpu,s,src_h);}
    #[cfg(target_os="android")]
    {
        let key=|h:u32,l:Level|crate::gpu::Target{key:if h==s.draw.primary{0}else{l.ptr},w:l.w,h:l.h};
        s.draw.screen_stale|=dst_h==s.draw.primary;
        if crate::gpu::copy(key(src_h,sl),key(dst_h,dl)){return 0}
    }
    if let (Some((_,ssz)),Some((_,dsz)))=(Level::layout(sl.w,sl.h,sl.fmt),Level::layout(dl.w,dl.h,dl.fmt)) {
        if sl.fmt==dl.fmt && sl.w==dl.w && sl.h==dl.h && ssz==dsz {
            if let Some(bytes)=cpu.mem.bytes(sl.ptr,ssz as usize).map(|b|b.to_vec()) {
                cpu.mem.write_bytes(dl.ptr,&bytes);
                s.draw.decoded.remove(&dl.ptr);
                forget(dl.ptr);
                return 0;
            }
        }
    }
    if let Some(dec)=decode(cpu,sl) {
        let dst_off = dst_h != s.draw.primary;
        if !dst_off {
            let dims = (dl.w*dl.h) as usize;
            s.framebuffer.resize(dims,0);
            for y in 0..dl.h as usize {
                let sy = (y * dec.h / dl.h as usize).min(dec.h-1);
                for x in 0..dl.w as usize {
                    let sx = (x * dec.w / dl.w as usize).min(dec.w-1);
                    s.framebuffer[y*dl.w as usize+x] = dec.pixels[sy*dec.w+sx];
                }
            }
            #[cfg(target_os="android")]
            crate::gpu::upload_backbuffer(dl.w,dl.h,&s.framebuffer);
        } else {
            let mut out = vec![0u32;(dl.w*dl.h) as usize];
            for y in 0..dl.h as usize {
                let sy = (y * dec.h / dl.h as usize).min(dec.h-1);
                for x in 0..dl.w as usize {
                    let sx = (x * dec.w / dl.w as usize).min(dec.w-1);
                    out[y*dl.w as usize+x] = dec.pixels[sy*dec.w+sx];
                }
            }
            forget(dl.ptr);
            s.draw.decoded.insert(dl.ptr, Decoded{w:dl.w as usize,h:dl.h as usize,pixels:out,serial:next_serial()});
        }
        return 0;
    }
    0
}

fn modify_device(cpu:&mut GuestCpu,s:&mut ShimState,n:u32,a:&[u32;9])->Option<(u32,u32)>{
    Some(match n{
        18|38=>{let p=if n==18{a[4]}else{a[2]};
            let hr=match if n==18{primary(cpu,s)}else{target(cpu,s)}{Ok(id)=>{s.draw.retain(id);store(cpu,p,id)},Err(e)=>e};
            (if n==18{5}else{3},hr)}
        23=>(9,create_texture(cpu,s,a)),26|27=>(7,create_buffer(cpu,s,a,n==27)),
        28|29=>{let hr=match Level::new(cpu,a[1],a[2],a[3],if n==29{2}else{1},0){
            Ok(l)=>{let id=surface(cpu,s,l);store(cpu,a[7],id)},Err(e)=>e};(9,hr)}
        30=>(5,copy_surface_bytes(cpu,s,a[1],a[3])), // UpdateSurface
        31=>(3,copy_surface_bytes(cpu,s,a[1],a[2])), // UpdateTexture
        32=>{ // GetRenderTargetData(this, renderTarget, destSurface)
            // The destination is memory the game reads, so a copy that stays
            // on the GPU is no use to it.
            #[cfg(target_os="android")]
            if a[1]!=s.draw.primary{
                if let (Some(from),Some(to))=(s.draw.level(a[1],0),s.draw.level(a[2],0)){
                    if fetch_from_gpu(cpu,from,to){s.draw.decoded.remove(&to.ptr);forget(to.ptr);return Some((3,0))}
                }
            }
            let hr=if a[1]==s.draw.primary{capture_screen(cpu,s,a[2])}else{copy_surface_bytes(cpu,s,a[1],a[2])};
            (3,hr)
        }
        33=>(3,capture_screen(cpu,s,a[2])), // GetFrontBufferData(this, swapChain, destSurface)
        34=>(6,copy_surface_bytes(cpu,s,a[1],a[3])), // StretchRect
        35=>{ // ColorFill(this, surf, rect, color)
            s.draw.screen_stale|=a[1]==s.draw.primary;
            if let Some(l)=s.draw.level(a[1],0) {
                #[cfg(target_os="android")]
                crate::gpu::clear(crate::gpu::Target{key:if a[1]==s.draw.primary{0}else{l.ptr},w:l.w,h:l.h},&[],1,a[3],1.0,0);
                let count=(l.w*l.h) as usize;
                if a[1]==s.draw.primary { s.framebuffer.resize(count,a[3]); s.framebuffer.fill(a[3]); }
                else { s.draw.decoded.insert(l.ptr, Decoded{w:l.w as usize,h:l.h as usize,pixels:vec![a[3];count],serial:next_serial()}); }
            }
            (4,0)
        }
        36=>{ // CreateOffscreenPlainSurface(this, w, h, fmt, pool, ppSurf, shared)
            let hr=match Level::new(cpu,a[1],a[2],a[3],0,a[4]){
                Ok(l)=>{let id=surface(cpu,s,l);store(cpu,a[5],id)},Err(e)=>e};(7,hr)
        }
        37=>{let hr=if a[1]==0&&s.draw.level(a[2],0).is_some(){
            let old=s.draw.rt;replace_ref(cpu,&mut s.draw,old,a[2]);s.draw.rt=a[2];s.draw.vp=None;0
        }else{INVALID};(3,hr)}
        39=>{let old=s.draw.ds;replace_ref(cpu,&mut s.draw,old,a[1]);s.draw.ds=a[1];(2,0)}
        40=>{if s.draw.ds==0{
            if let Ok(l)=Level::new(cpu,s.width,s.height,75,2,0){s.draw.ds=surface(cpu,s,l);}
        } let id=s.draw.ds;s.draw.retain(id);(2,store(cpu,a[1],id))}
        43=>(7,clear(cpu,s,a)),
        44=>{let m=std::array::from_fn(|i|f32::from_bits(cpu.mem.read_u32(a[2]+i as u32*4)));
            match a[1]{2=>s.draw.view=m,3=>s.draw.proj=m,16=>s.draw.tex_mat[0]=m,17=>s.draw.tex_mat[1]=m,256=>s.draw.world=m,_=>{}} (3,0)}
        45=>{let m=match a[1]{2=>&s.draw.view,3=>&s.draw.proj,16=>&s.draw.tex_mat[0],17=>&s.draw.tex_mat[1],_=>&s.draw.world};
            if a[2]!=0{for (i,&v) in m.iter().enumerate(){cpu.mem.write_u32(a[2]+i as u32*4,v.to_bits());}} (3,0)}
        47=>{let v:[u32;6]=std::array::from_fn(|i|cpu.mem.read_u32(a[1]+i as u32*4));
            s.draw.vp=Some((v[0],v[1],v[2],v[3],f32::from_bits(v[4]),f32::from_bits(v[5])));(2,0)}
        48=>{let vp=s.draw.vp.unwrap_or((0,0,s.width,s.height,0.,1.));
            if a[1]!=0{
                for (i,v) in [vp.0,vp.1,vp.2,vp.3,vp.4.to_bits(),vp.5.to_bits()].into_iter().enumerate(){
                    cpu.mem.write_u32(a[1]+i as u32*4,v);
                }
            } (2,0)}
        49=>{s.draw.material=std::array::from_fn(|i|cpu.mem.read_u32(a[1]+4*i as u32));s.draw.material_set=true;(2,0)}
        50=>{if a[1]!=0{for (i,&v) in s.draw.material.iter().enumerate(){cpu.mem.write_u32(a[1]+4*i as u32,v);}} (2,0)}
        51=>{s.draw.lights.insert(a[1],std::array::from_fn(|i|cpu.mem.read_u32(a[2]+4*i as u32)));(3,0)}
        53=>{s.draw.enabled_lights.insert(a[1],a[2]);(3,0)}
        57=>{if let Some(r)=s.draw.rs.get_mut(a[1] as usize){*r=a[2];}(3,0)}
        58=>{if let Some(&r)=s.draw.rs.get(a[1] as usize){cpu.mem.write_u32(a[2],r);}(3,0)}
        65=>{let st=a[1] as usize; if st<8{let old=s.draw.tex[st];replace_ref(cpu,&mut s.draw,old,a[2]);s.draw.tex[st]=a[2];}(3,0)}
        66..=69=>{let state=if n<68{s.draw.stage.get_mut(a[1] as usize).and_then(|v|v.get_mut(a[2] as usize))}
            else{s.draw.sampler.get_mut(a[1] as usize).and_then(|v|v.get_mut(a[2] as usize))};
            if let Some(v)=state{if n%2==0{cpu.mem.write_u32(a[3],*v)}else{*v=a[3]};(4,0)}else{(4,INVALID)}}
        86=>(3,create_vertex_decl(cpu,s,a[1],a[2])),
        87=>{s.draw.vdecl=a[1];(2,0)}
        89=>{s.draw.fvf=a[1];s.draw.vdecl=0;(2,0)}
        92|107=>(2,0),
        100=>{if a[1]>=16{return Some((5,INVALID))}
            let i=a[1] as usize;let old=s.draw.streams[i].buf;replace_ref(cpu,&mut s.draw,old,a[2]);
            s.draw.streams[i]=Stream{buf:a[2],offset:a[3],stride:a[4]};(5,0)}
        104=>{let old=s.draw.indices;replace_ref(cpu,&mut s.draw,old,a[1]);s.draw.indices=a[1];(2,0)}
        81..=84=>{
            let t=std::time::Instant::now();
            let hr=submit(cpu,s,n,a);
            s.perf_draw+=t.elapsed();
            if hr!=0&&super::DIAG_FRAME.load(std::sync::atomic::Ordering::Relaxed)==s.frame_count+1{
                eprintln!("REJECT n={n} args={a:?} fvf={:x} decl={:x} stream={:x}/{}/{} idx={:x}",s.draw.fvf,s.draw.vdecl,s.draw.streams[0].buf,s.draw.streams[0].offset,s.draw.streams[0].stride,s.draw.indices);
            }
            (match n{81=>4,82=>7,83=>5,_=>9},hr)
        }
        _=>return None
    })
}

pub(super) fn dispatch(cpu:&mut GuestCpu,s:&mut ShimState,sym:&str)->bool{
    let Some((ty,slot))=sym.strip_prefix("COM::").and_then(|v|v.split_once("::slot_"))else{return false};
    if !ty.starts_with("IDirect3D") || ty=="IDirect3D9"{return false}
    let Ok(slot)=slot.parse::<u32>()else{return false};
    let a=std::array::from_fn(|i|arg(cpu,i as u32));
    // Name the calls that matter when a picture goes missing: the first few of
    // each kind of screen copy or surface fill.
    {
        static SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let device=ty=="IDirect3DDevice9";
        if (device && matches!(slot,30..=35)) && SEEN.fetch_add(1,std::sync::atomic::Ordering::Relaxed)<400 {
            let describe=|h:u32|s.draw.level(h,0).map_or(String::new(),|l|format!(" [{}{}x{} fmt {}]",if h==s.draw.primary{"screen "}else{""},l.w,l.h,l.fmt));
            crate::log_line(&format!("surface call {ty} {slot}:{}{}{}",describe(a[if device{1}else{0}]),describe(a[2]),describe(a[3])));
        }
    }
    let out=if ty=="IDirect3DDevice9"{modify_device(cpu,s,slot,&a)}else{resource(cpu,s,ty,slot,&a)};
    if let Some((words,hr))=out{ret_stdcall(cpu,words,hr);true}else{false}
}

#[inline]
fn color565(v:u16)->u32 {
    let (r,g,b)=(u32::from(v>>11),u32::from(v>>5&63),u32::from(v&31));
    0xff000000 | (r*255/31)<<16 | (g*255/63)<<8 | b*255/31
}
#[inline]
fn mix(a:u32,b:u32,aw:u32,bw:u32)->u32 {
    (0..4).fold(0,|c,i|{let n=i*8;c|(((((a>>n)&255)*aw+((b>>n)&255)*bw)/(aw+bw))<<n)})
}
fn decode(cpu:&GuestCpu,l:Level)->Option<Decoded>{
    let (_,size)=Level::layout(l.w,l.h,l.fmt)?;
    let src=cpu.mem.bytes(l.ptr,size as usize)?;
    let mut pixels=vec![0;l.w as usize*l.h as usize];
    if matches!(l.fmt,DXT1|DXT3|DXT5){
        let bytes=if l.fmt==DXT1{8}else{16};
        for by in 0..l.h.div_ceil(4) as usize{for bx in 0..l.w.div_ceil(4) as usize{
            let block=&src[by*l.pitch as usize+bx*bytes..][..bytes];
            let rgb=&block[bytes-8..];
            let lo=u16::from_le_bytes([rgb[0],rgb[1]]);
            let hi=u16::from_le_bytes([rgb[2],rgb[3]]);
            let (c,d)=(color565(lo),color565(hi));
            let colors=if lo>hi||bytes==16{[c,d,mix(c,d,2,1),mix(c,d,1,2)]}else{[c,d,mix(c,d,1,1),0]};
            let index=u32::from_le_bytes(rgb[4..8].try_into().ok()?);
            let alpha=u64::from_le_bytes(block[..8].try_into().ok()?);
            for i in 0..16 {
                let (x,y)=(bx*4+i%4,by*4+i/4);if x>=l.w as usize||y>=l.h as usize{continue}
                let mut col=colors[((index>>(i*2))&3)as usize];
                if bytes==16{
                    let a=if l.fmt==DXT3{((alpha>>(i*4))as u32&15)*17}else{
                        let k=((alpha>>(16+i*3))as u32)&7;
                        let (a,b)=(block[0] as u32,block[1] as u32);
                        match k {0=>a,1=>b,_ if a>b=>((8-k)*a+(k-1)*b)/7,6=>0,7=>255,_=>((6-k)*a+(k-1)*b)/5}
                    };col=col&0xffffff|a<<24;
                }
                pixels[y*l.w as usize+x]=col;
            }
        }}
    }else{
        for (i,dst) in pixels.iter_mut().enumerate(){
            *dst=match l.fmt{
                21|22|32|33=>{let mut c=u32::from_le_bytes(src[4*i..4*i+4].try_into().ok()?);
                    if l.fmt>=32 {c=(c&0xff00ff00)|((c&255)<<16)|((c>>16)&255)}
                    if l.fmt==22||l.fmt==33{c|=0xff000000} c}
                20=>0xff000000 | ((src[3*i+2] as u32)<<16) |((src[3*i+1] as u32)<<8)|src[3*i] as u32,
                23..=26=>{let v=u16::from_le_bytes([src[2*i],src[2*i+1]]);
                    if l.fmt==23{color565(v)}else if l.fmt==26{
                        let v=v as u32;((v>>12)*17)<<24|((v>>8&15)*17)<<16|((v>>4&15)*17)<<8|(v&15)*17
                    }else{let v=v as u32;let a=if l.fmt==24||v&0x8000!=0{255}else{0};
                        a<<24|((v>>10&31)*255/31)<<16|((v>>5&31)*255/31)<<8|(v&31)*255/31}}
                28=>((src[i] as u32)<<24)|0xffffff,
                50=>0xff000000|(src[i] as u32)*0x010101,
                51=>((src[2*i+1] as u32)<<24)|(src[2*i] as u32)*0x010101,
                _=>return None
            }
        }
    }
    Some(Decoded{w:l.w as usize,h:l.h as usize,pixels,serial:next_serial()})
}
fn clear(cpu:&mut GuestCpu,s:&mut ShimState,a:&[u32;9])->u32{
    let Ok(handle)=target(cpu,s)else{return INVALID};
    let Some(l)=s.draw.level(handle,0)else{return INVALID};
    let count=(l.w*l.h)as usize;
    let offscreen=handle!=s.draw.primary;
    #[cfg(target_os="android")]
    {
        let rects:Vec<[u32;4]>=if a[2]==0{Vec::new()}else{(0..a[1].min(4096)).map(|i|{
            std::array::from_fn(|k|(cpu.mem.read_u32(a[2].wrapping_add(i*16+k as u32*4)) as i32).max(0) as u32)
        }).collect()};
        s.draw.screen_stale|=!offscreen;
        crate::gpu::clear(crate::gpu::Target{key:if offscreen{l.ptr}else{0},w:l.w,h:l.h},&rects,a[3],a[4],f32::from_bits(a[5]),a[6]);
        if !offscreen && a[3]&1!=0{s.clear_color=a[4]}
        return 0;
    }
    #[allow(unreachable_code)]
    let dst=if offscreen{
        &mut s.draw.decoded.entry(l.ptr).or_insert_with(||Decoded{w:l.w as usize,h:l.h as usize,pixels:vec![0;count],serial:next_serial()}).pixels
    }else{s.framebuffer.resize(count,0);&mut s.framebuffer};
    let fill=|dst:&mut [u32],depth:&mut [f32],i:std::ops::Range<usize>|{
        if a[3]&1!=0 {dst[i.clone()].fill(a[4]);}
        if a[3]&2!=0 {depth[i].fill(f32::from_bits(a[5]));}
    };
    s.draw.depth.resize(count,1.);
    if a[1]==0{fill(dst,&mut s.draw.depth,0..count)}
    else if a[2]!=0&&a[1]<=4096{
        for i in 0..a[1]{let p=a[2].wrapping_add(i*16);
            let [x0,y0,x1,y1]=std::array::from_fn(|i|(cpu.mem.read_u32(p.wrapping_add(i as u32*4)) as i32).max(0) as u32);
            let (x0,x1)=(x0.min(l.w),x1.min(l.w));if x0>=x1{continue}
            for y in y0.min(l.h)..y1.min(l.h){fill(dst,&mut s.draw.depth,(y*l.w+x0)as usize..(y*l.w+x1)as usize)}
        }
    }else{return INVALID}
    if !offscreen && a[3]&1!=0{s.clear_color=a[4]}
    0
}

#[derive(Debug,Clone,Copy)]
struct ClipVert { clip:[f32;4], color:[f32;4], u0:f32, v0:f32, u1:f32, v1:f32 }
#[derive(Debug,Clone,Copy)]
struct Vertex { x:f32, y:f32, z:f32, q:f32, color:[f32;4], u0:f32, v0:f32, u1:f32, v1:f32 }

#[inline]
fn transform(v:[f32;4],m:&[f32;16])->[f32;4]{
    [
        v[0]*m[0]+v[1]*m[4]+v[2]*m[8]+v[3]*m[12],
        v[0]*m[1]+v[1]*m[5]+v[2]*m[9]+v[3]*m[13],
        v[0]*m[2]+v[1]*m[6]+v[2]*m[10]+v[3]*m[14],
        v[0]*m[3]+v[1]*m[7]+v[2]*m[11]+v[3]*m[15],
    ]
}
#[inline]
fn mul_mat(a:&[f32;16],b:&[f32;16])->[f32;16]{
    let mut r=[0.0f32;16];
    for row in 0..4 {
        for col in 0..4 {
            r[row*4+col] = a[row*4]*b[col] + a[row*4+1]*b[4+col] + a[row*4+2]*b[8+col] + a[row*4+3]*b[12+col];
        }
    }
    r
}

#[derive(Clone,Copy)]
struct Layout { transformed:bool, normal:Option<usize>, diffuse:Option<usize>, uv0:Option<usize>, uv1:Option<usize>, required:usize }
impl Layout{
    fn parse(fvf:u32)->Option<Self>{
        let pos_bits = fvf & 0x000e;
        let (transformed, mut off) = match pos_bits {
            0x002 => (false, 12),
            0x004 => (true, 16),
            0x006 => (false, 16), // XYZB1
            0x008 => (false, 20), // XYZB2
            0x00a => (false, 24), // XYZB3
            0x00c => (false, 28), // XYZB4
            0x00e => (false, 32), // XYZB5
            _ => return None,
        };
        let normal = (fvf & 0x10 != 0).then_some(off);
        if normal.is_some() { off += 12; }
        if fvf & 0x20 != 0 { off += 4; }
        let diffuse = (fvf & 0x40 != 0).then_some(off);
        if diffuse.is_some() { off += 4; }
        if fvf & 0x80 != 0 { off += 4; }
        let mut uv0 = None;
        let mut uv1 = None;
        let n = (fvf >> 8) & 15;
        if n > 8 { return None; }
        for i in 0..n {
            let dims = [2, 3, 4, 1][((fvf >> (16 + i * 2)) & 3) as usize];
            if i == 0 && dims >= 2 { uv0 = Some(off); }
            if i == 1 && dims >= 2 { uv1 = Some(off); }
            off += 4 * dims;
        }
        Some(Self{transformed,normal,diffuse,uv0,uv1,required:off})
    }
}

struct LightInfo {
    ty: u32,
    dr: f32, dg: f32, db: f32,
    ar: f32, ag: f32, ab: f32,
    pos: [f32; 3],
    dir: [f32; 3],
}

fn collect_lights(s: &DrawState) -> Vec<LightInfo> {
    let mut out = Vec::new();
    for (&idx, &en) in &s.enabled_lights {
        if en == 0 { continue; }
        if let Some(l) = s.lights.get(&idx) {
            let f = |i: usize| f32::from_bits(l[i]);
            let (dx, dy, dz) = (f(16), f(17), f(18));
            let dlen = (dx*dx + dy*dy + dz*dz).sqrt().max(1e-6);
            out.push(LightInfo {
                ty: l[0],
                dr: f(1), dg: f(2), db: f(3),
                ar: f(9), ag: f(10), ab: f(11),
                pos: [f(13), f(14), f(15)],
                dir: [-dx / dlen, -dy / dlen, -dz / dlen],
            });
        }
    }
    out
}

#[inline]
fn shade_vertex(
    s: &DrawState,
    world_pos: [f32; 3],
    world_n: Option<[f32; 3]>,
    v_diffuse: Option<u32>,
    lights: &[LightInfo],
) -> [f32; 4] {
    let lighting = s.rs[137] != 0;
    let color_vertex = s.rs[141] != 0;
    if !lighting {
        let c = v_diffuse.unwrap_or(0xFFFF_FFFF);
        return [
            (c & 255) as f32,
            ((c >> 8) & 255) as f32,
            ((c >> 16) & 255) as f32,
            ((c >> 24) & 255) as f32,
        ];
    }
    // Material colors (D3DMATERIAL9: Diffuse[0..4], Ambient[4..8], Specular[8..12], Emissive[12..16])
    let mf = |i: usize| f32::from_bits(s.material[i]);
    let (mdr, mdg, mdb, mda) = if s.material_set {
        (mf(0), mf(1), mf(2), mf(3))
    } else {
        (1.0, 1.0, 1.0, 1.0)
    };
    let (mar, mag, mab) = if s.material_set { (mf(4), mf(5), mf(6)) } else { (1.0, 1.0, 1.0) };
    let (mer, meg, meb) = if s.material_set { (mf(12), mf(13), mf(14)) } else { (0.0, 0.0, 0.0) };

    let (dr, dg, db, da) = if let Some(vc) = v_diffuse {
        if color_vertex && s.rs[145] == 1 {
            (
                ((vc >> 16) & 255) as f32 / 255.0,
                ((vc >> 8) & 255) as f32 / 255.0,
                (vc & 255) as f32 / 255.0,
                ((vc >> 24) & 255) as f32 / 255.0,
            )
        } else {
            (mdr, mdg, mdb, mda)
        }
    } else {
        (mdr, mdg, mdb, mda)
    };

    let ga = s.rs[139];
    let gar = ((ga >> 16) & 255) as f32 / 255.0;
    let gag = ((ga >> 8) & 255) as f32 / 255.0;
    let gab = (ga & 255) as f32 / 255.0;

    let mut r = mer + mar * gar;
    let mut g = meg + mag * gag;
    let mut b = meb + mab * gab;

    if let Some(wn) = world_n {
        for lt in lights {
            r += mar * lt.ar;
            g += mag * lt.ag;
            b += mab * lt.ab;
            let ndotl = if lt.ty == 3 {
                (wn[0]*lt.dir[0] + wn[1]*lt.dir[1] + wn[2]*lt.dir[2]).max(0.0)
            } else {
                let vx = lt.pos[0] - world_pos[0];
                let vy = lt.pos[1] - world_pos[1];
                let vz = lt.pos[2] - world_pos[2];
                let d = (vx*vx + vy*vy + vz*vz).sqrt().max(1e-5);
                ((wn[0]*vx + wn[1]*vy + wn[2]*vz) / d).max(0.0)
            };
            r += dr * lt.dr * ndotl;
            g += dg * lt.dg * ndotl;
            b += db * lt.db * ndotl;
        }
        // Keep dimly lit meshes visible if scene uses unemulated shader/light rigs
        if lights.is_empty() && r + g + b < 0.01 {
            r = dr; g = dg; b = db;
        }
    } else {
        // Untransformed lit quad without normal (e.g. D3DFVF_XYZ fade/backdrop quad)
        for lt in lights {
            r += mar * lt.ar;
            g += mag * lt.ag;
            b += mab * lt.ab;
        }
        if r + g + b < 0.001 && mer + meg + meb < 0.001 && ga == 0 {
            r = dr; g = dg; b = db;
        }
    }
    // Stored in BGRA order to match D3D9 ARGB (channel 0 = B, 1 = G, 2 = R, 3 = A)
    [
        (b.clamp(0.0, 1.0) * 255.0),
        (g.clamp(0.0, 1.0) * 255.0),
        (r.clamp(0.0, 1.0) * 255.0),
        (da.clamp(0.0, 1.0) * 255.0),
    ]
}

#[inline]
fn compare<T:PartialOrd>(f:u32,a:T,b:T)->bool{match f{1=>false,2=>a<b,3=>a==b,4=>a<=b,5=>a>b,6=>a!=b,7=>a>=b,_=>true}}

#[inline]
fn sample_tex(t: &Decoded, u: f32, v: f32, addr_u: u32, addr_v: u32) -> u32 {
    let uu = match addr_u {
        3 | 4 => u.clamp(0.0, 0.999_99),
        2 => {
            let m = u.rem_euclid(2.0);
            if m > 1.0 { 2.0 - m } else { m }
        }
        _ => u.rem_euclid(1.0),
    };
    let vv = match addr_v {
        3 | 4 => v.clamp(0.0, 0.999_99),
        2 => {
            let m = v.rem_euclid(2.0);
            if m > 1.0 { 2.0 - m } else { m }
        }
        _ => v.rem_euclid(1.0),
    };
    let tx = ((uu * t.w as f32) as usize).min(t.w - 1);
    let ty = ((vv * t.h as f32) as usize).min(t.h - 1);
    unsafe { *t.pixels.get_unchecked(ty * t.w + tx) }
}

#[inline]
fn eval_arg(arg: u32, diffuse: u32, current: u32, tex: u32, tfactor: u32) -> u32 {
    let mut val = match arg & 0x0F {
        0 => diffuse,
        1 => current,
        2 => tex,
        3 => tfactor,
        _ => current,
    };
    if arg & 0x20 != 0 {
        let a = (val >> 24) & 255;
        val = (a << 24) | (a << 16) | (a << 8) | a;
    }
    if arg & 0x10 != 0 {
        val = !val;
    }
    val
}

#[inline]
fn combine_stage(
    op_c: u32, a1_c: u32, a2_c: u32,
    op_a: u32, a1_a: u32, a2_a: u32,
    diffuse: u32, current: u32, tex: u32, tfactor: u32,
) -> u32 {
    let rgb = if op_c <= 1 {
        current
    } else {
        let c1 = eval_arg(a1_c, diffuse, current, tex, tfactor);
        let c2 = eval_arg(a2_c, diffuse, current, tex, tfactor);
        match op_c {
            2 => c1,
            3 => c2,
            4 => { // MODULATE
                let r = (((c1 >> 16) & 255) * ((c2 >> 16) & 255) / 255) << 16;
                let g = (((c1 >> 8) & 255) * ((c2 >> 8) & 255) / 255) << 8;
                let b = (c1 & 255) * (c2 & 255) / 255;
                r | g | b
            }
            5 => { // MODULATE2X
                let r = ((((c1 >> 16) & 255) * ((c2 >> 16) & 255) * 2 / 255).min(255)) << 16;
                let g = ((((c1 >> 8) & 255) * ((c2 >> 8) & 255) * 2 / 255).min(255)) << 8;
                let b = ((c1 & 255) * (c2 & 255) * 2 / 255).min(255);
                r | g | b
            }
            6 => { // MODULATE4X
                let r = ((((c1 >> 16) & 255) * ((c2 >> 16) & 255) * 4 / 255).min(255)) << 16;
                let g = ((((c1 >> 8) & 255) * ((c2 >> 8) & 255) * 4 / 255).min(255)) << 8;
                let b = ((c1 & 255) * (c2 & 255) * 4 / 255).min(255);
                r | g | b
            }
            7 => { // ADD
                let r = (((c1 >> 16) & 255) + ((c2 >> 16) & 255)).min(255) << 16;
                let g = (((c1 >> 8) & 255) + ((c2 >> 8) & 255)).min(255) << 8;
                let b = ((c1 & 255) + (c2 & 255)).min(255);
                r | g | b
            }
            10 => { // SUBTRACT
                let r = ((c1 >> 16) & 255).saturating_sub((c2 >> 16) & 255) << 16;
                let g = ((c1 >> 8) & 255).saturating_sub((c2 >> 8) & 255) << 8;
                let b = (c1 & 255).saturating_sub(c2 & 255);
                r | g | b
            }
            12 | 13 | 14 | 16 => {
                let fa = match op_c {
                    12 => (diffuse >> 24) & 255,
                    13 => (tex >> 24) & 255,
                    14 => (tfactor >> 24) & 255,
                    _ => (current >> 24) & 255,
                };
                let ia = 255 - fa;
                let r = ((((c1 >> 16) & 255) * fa + ((c2 >> 16) & 255) * ia) / 255) << 16;
                let g = ((((c1 >> 8) & 255) * fa + ((c2 >> 8) & 255) * ia) / 255) << 8;
                let b = ((c1 & 255) * fa + (c2 & 255) * ia) / 255;
                r | g | b
            }
            _ => c1,
        }
    };
    let a = if op_a <= 1 {
        (current >> 24) & 255
    } else {
        let a1 = (eval_arg(a1_a, diffuse, current, tex, tfactor) >> 24) & 255;
        let a2 = (eval_arg(a2_a, diffuse, current, tex, tfactor) >> 24) & 255;
        match op_a {
            2 => a1,
            3 => a2,
            4 => (a1 * a2) / 255,
            5 => (a1 * a2 * 2 / 255).min(255),
            7 => (a1 + a2).min(255),
            10 => a1.saturating_sub(a2),
            _ => a1,
        }
    };
    (rgb & 0x00FF_FFFF) | (a << 24)
}

#[inline]
fn blend_pixel(col: u32, d: u32, src_b: u32, dst_b: u32) -> u32 {
    if src_b == 5 && dst_b == 6 {
        // Fast path: standard SRCALPHA / INVSRCALPHA (99% of Pirates! blends)
        let sa = (col >> 24) & 255;
        if sa == 0 { return d; }
        if sa == 255 { return col; }
        let ia = 255 - sa;
        let r = (((col >> 16) & 255) * sa + ((d >> 16) & 255) * ia) / 255;
        let g = (((col >> 8) & 255) * sa + ((d >> 8) & 255) * ia) / 255;
        let b = ((col & 255) * sa + (d & 255) * ia) / 255;
        return 0xFF00_0000 | (r << 16) | (g << 8) | b;
    }
    if src_b == 5 && dst_b == 2 {
        // Additive SRCALPHA / ONE
        let sa = (col >> 24) & 255;
        let r = ((((col >> 16) & 255) * sa / 255) + ((d >> 16) & 255)).min(255);
        let g = ((((col >> 8) & 255) * sa / 255) + ((d >> 8) & 255)).min(255);
        let b = (((col & 255) * sa / 255) + (d & 255)).min(255);
        return 0xFF00_0000 | (r << 16) | (g << 8) | b;
    }
    let factor = |f: u32, j: u32| -> u32 {
        match f {
            1 => 0,
            2 => 255,
            3 => (col >> j) & 255,
            4 => 255 - ((col >> j) & 255),
            5 => col >> 24,
            6 => 255 - (col >> 24),
            7 => d >> 24,
            8 => 255 - (d >> 24),
            9 => (d >> j) & 255,
            10 => 255 - ((d >> j) & 255),
            _ => 255,
        }
    };
    let mut blended = 0u32;
    for j in [0, 8, 16, 24] {
        blended |= (((((col >> j) & 255) * factor(src_b, j) + ((d >> j) & 255) * factor(dst_b, j)) / 255).min(255)) << j;
    }
    blended
}

fn triangle(
    dst: &mut [u32],
    depth: &mut [f32],
    w: usize,
    h: usize,
    p: [Vertex; 3],
    tex0: Option<&Decoded>,
    tex1: Option<&Decoded>,
    rs: &[u32; 256],
    st0: &[u32; 33],
    st1: &[u32; 33],
    samp0: &[u32; 14],
    samp1: &[u32; 14],
) -> bool {
    let [a, b, c] = p;
    let area = (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
    if !area.is_finite() || area.abs() < 1e-6 || (rs[22] == 2 && area > 0.0) || (rs[22] == 3 && area < 0.0) {
        return false;
    }
    let xmin = a.x.min(b.x).min(c.x).ceil().max(0.0) as usize;
    let ymin = a.y.min(b.y).min(c.y).ceil().max(0.0) as usize;
    let xmax = (a.x.max(b.x).max(c.x).floor() as isize).min(w as isize - 1);
    let ymax = (a.y.max(b.y).max(c.y).floor() as isize).min(h as isize - 1);
    if xmax < 0 || ymax < 0 || xmin > xmax as usize || ymin > ymax as usize {
        return false;
    }
    let xmax = xmax as usize;
    let ymax = ymax as usize;

    let recip = 1.0 / area;
    let z_en = rs[7] != 0;
    let z_wr = z_en && rs[14] != 0;
    let z_func = rs[23];
    let a_test = rs[15] != 0;
    let a_ref = rs[24] & 255;
    let a_func = rs[25];
    let a_blend = rs[27] != 0;
    let src_b = rs[19];
    let dst_b = rs[20];
    let tfactor = rs[60];

    let op0_c = if tex0.is_none() && ((st0[2] & 15) == 2 || (st0[3] & 15) == 2) {
        if st0[1] == 4 { 3 } else { st0[1] } // fallback if unbound texture referenced
    } else {
        st0[1]
    };
    let op0_a = if tex0.is_none() && ((st0[5] & 15) == 2 || (st0[6] & 15) == 2) {
        if st0[4] == 4 { 3 } else { st0[4] }
    } else {
        st0[4]
    };
    let use_st1 = tex1.is_some() && st1[1] > 1;
    let addr0_u = samp0[1];
    let addr0_v = samp0[2];
    let addr1_u = samp1[1];
    let addr1_v = samp1[2];

    let flat_q = (a.q - b.q).abs() < 1e-6 && (b.q - c.q).abs() < 1e-6;

    // Incremental edge coefficients: E_bc(x, y) = (c.x - b.x)*(y - b.y) - (c.y - b.y)*(x - b.x)
    let e0_dx = -(c.y - b.y) * recip;
    let e0_dy = (c.x - b.x) * recip;
    let e1_dx = -(a.y - c.y) * recip;
    let e1_dy = (a.x - c.x) * recip;

    let mut row_l0 = ((c.x - b.x) * (ymin as f32 - b.y) - (c.y - b.y) * (xmin as f32 - b.x)) * recip;
    let mut row_l1 = ((a.x - c.x) * (ymin as f32 - c.y) - (a.y - c.y) * (xmin as f32 - c.x)) * recip;

    let mut wrote = false;
    for y in ymin..=ymax {
        let mut l0 = row_l0;
        let mut l1 = row_l1;
        let row_base = y * w;
        for x in xmin..=xmax {
            let l2 = 1.0 - l0 - l1;
            if l0 >= -1e-5 && l1 >= -1e-5 && l2 >= -1e-5 {
                let i = row_base + x;
                let z = a.z * l0 + b.z * l1 + c.z * l2;
                let z_ok = if z_en {
                    z >= -0.001 && z <= 1.001 && compare(z_func, z.clamp(0.0, 1.0), depth[i])
                } else {
                    true
                };
                if z_ok {
                    let (w0, w1, w2) = if flat_q {
                        (l0, l1, l2)
                    } else {
                        let q0 = l0 * a.q;
                        let q1 = l1 * b.q;
                        let q2 = l2 * c.q;
                        let den = q0 + q1 + q2;
                        if den <= 0.0 {
                            l0 += e0_dx; l1 += e1_dx;
                            continue;
                        }
                        let inv = 1.0 / den;
                        (q0 * inv, q1 * inv, q2 * inv)
                    };

                    let cb = (a.color[0]*w0 + b.color[0]*w1 + c.color[0]*w2).clamp(0.0, 255.0) as u32;
                    let cg = (a.color[1]*w0 + b.color[1]*w1 + c.color[1]*w2).clamp(0.0, 255.0) as u32;
                    let cr = (a.color[2]*w0 + b.color[2]*w1 + c.color[2]*w2).clamp(0.0, 255.0) as u32;
                    let ca = (a.color[3]*w0 + b.color[3]*w1 + c.color[3]*w2).clamp(0.0, 255.0) as u32;
                    let vcol = (ca << 24) | (cr << 16) | (cg << 8) | cb;

                    let t0_px = match tex0 {
                        Some(t) => sample_tex(t, a.u0*w0 + b.u0*w1 + c.u0*w2, a.v0*w0 + b.v0*w1 + c.v0*w2, addr0_u, addr0_v),
                        None => 0xFFFF_FFFF,
                    };

                    let mut col = combine_stage(
                        op0_c, st0[2], st0[3],
                        op0_a, st0[5], st0[6],
                        vcol, vcol, t0_px, tfactor,
                    );

                    if use_st1 {
                        if let Some(t1) = tex1 {
                            let t1_px = sample_tex(t1, a.u1*w0 + b.u1*w1 + c.u1*w2, a.v1*w0 + b.v1*w1 + c.v1*w2, addr1_u, addr1_v);
                            col = combine_stage(
                                st1[1], st1[2], st1[3],
                                st1[4], st1[5], st1[6],
                                vcol, col, t1_px, tfactor,
                            );
                        }
                    }

                    if !a_test || compare(a_func, col >> 24, a_ref) {
                        if a_blend {
                            col = blend_pixel(col, dst[i], src_b, dst_b);
                        }
                        dst[i] = col;
                        if z_wr {
                            depth[i] = z.clamp(0.0, 1.0);
                        }
                        wrote = true;
                    }
                }
            }
            l0 += e0_dx;
            l1 += e1_dx;
        }
        row_l0 += e0_dy;
        row_l1 += e1_dy;
    }
    wrote
}

fn project_clip_vert(cv: ClipVert, vp: (u32, u32, u32, u32, f32, f32)) -> Option<Vertex> {
    let w = cv.clip[3];
    if w <= 1e-5 { return None; }
    let q = 1.0 / w;
    let x = vp.0 as f32 + (1.0 + cv.clip[0] * q) * vp.2 as f32 * 0.5;
    let y = vp.1 as f32 + (1.0 - cv.clip[1] * q) * vp.3 as f32 * 0.5;
    let z = vp.4 + (vp.5 - vp.4) * cv.clip[2] * q;
    if !(x.is_finite() && y.is_finite() && z.is_finite() && q.is_finite()) {
        return None;
    }
    Some(Vertex { x, y, z, q, color: cv.color, u0: cv.u0, v0: cv.v0, u1: cv.u1, v1: cv.v1 })
}

fn clip_and_draw_3d(
    tri: [ClipVert; 3],
    vp: (u32, u32, u32, u32, f32, f32),
    dst: &mut [u32],
    depth: &mut [f32],
    w: usize,
    h: usize,
    tex0: Option<&Decoded>,
    tex1: Option<&Decoded>,
    rs: &[u32; 256],
    st0: &[u32; 33],
    st1: &[u32; 33],
    samp0: &[u32; 14],
    samp1: &[u32; 14],
) -> u64 {
    const W_NEAR: f32 = 0.01;
    let mut poly = [tri[0], tri[1], tri[2], tri[0]];
    let mut count = 0usize;
    let inside = |v: &ClipVert| v.clip[3] >= W_NEAR;
    for i in 0..3 {
        let a = tri[i];
        let b = tri[(i + 1) % 3];
        let ia = inside(&a);
        let ib = inside(&b);
        if ia {
            poly[count] = a;
            count += 1;
        }
        if ia != ib {
            let t = (W_NEAR - a.clip[3]) / (b.clip[3] - a.clip[3]);
            let lerp = |u: f32, v: f32| u + (v - u) * t;
            poly[count] = ClipVert {
                clip: [
                    lerp(a.clip[0], b.clip[0]),
                    lerp(a.clip[1], b.clip[1]),
                    lerp(a.clip[2], b.clip[2]),
                    W_NEAR,
                ],
                color: [
                    lerp(a.color[0], b.color[0]),
                    lerp(a.color[1], b.color[1]),
                    lerp(a.color[2], b.color[2]),
                    lerp(a.color[3], b.color[3]),
                ],
                u0: lerp(a.u0, b.u0),
                v0: lerp(a.v0, b.v0),
                u1: lerp(a.u1, b.u1),
                v1: lerp(a.v1, b.v1),
            };
            count += 1;
        }
    }
    if count < 3 { return 0; }
    let mut drawn = 0u64;
    let Some(v0) = project_clip_vert(poly[0], vp) else { return 0; };
    for i in 1..(count - 1) {
        if let (Some(v1), Some(v2)) = (project_clip_vert(poly[i], vp), project_clip_vert(poly[i + 1], vp)) {
            if triangle(dst, depth, w, h, [v0, v1, v2], tex0, tex1, rs, st0, st1, samp0, samp1) {
                drawn += 1;
            }
        }
    }
    drawn
}

/// Build each vertex a draw uses once, and list its triangles over them.
/// `number` gives the vertex at a position in the draw; a triangle with a
/// vertex that cannot be read or built is left out.
fn index_triangles<V>(prim_type:u32,prims:u32,number:impl Fn(u32)->Option<u32>,mut build:impl FnMut(u32)->Option<V>)->(Vec<V>,Vec<u32>){
    const UNSEEN:u32=u32::MAX;
    const BAD:u32=u32::MAX-1;
    let count=if prim_type==4{prims*3}else{prims+2};
    let numbers:Vec<Option<u32>>=(0..count).map(number).collect();
    let (mut lo,mut hi)=(u32::MAX,0);
    for &j in numbers.iter().flatten(){lo=lo.min(j);hi=hi.max(j);}
    let (mut verts,mut tris)=(Vec::new(),Vec::with_capacity(prims as usize*3));
    if lo>hi||hi-lo>=1<<22{return (verts,tris)}
    let mut made=vec![UNSEEN;(hi-lo+1) as usize];
    'next: for i in 0..prims{
        let corners=match prim_type{4=>[3*i,3*i+1,3*i+2],5 if i%2==1=>[i+1,i,i+2],5=>[i,i+1,i+2],_=>[0,i+1,i+2]};
        let mut tri=[0u32;3];
        for (out,at) in tri.iter_mut().zip(corners){
            let Some(j)=numbers[at as usize]else{continue 'next};
            let slot=&mut made[(j-lo) as usize];
            if *slot==UNSEEN{*slot=match build(j){Some(v)=>{verts.push(v);verts.len() as u32-1}None=>BAD};}
            if *slot==BAD{continue 'next}
            *out=*slot;
        }
        tris.extend(tri);
    }
    (verts,tris)
}

/// The lighting state the vertex shader needs; the same rules as `shade_vertex`.
#[cfg(target_os="android")]
fn gpu_transform(d:&DrawState,layout:&Layout,mvp:[f32;16])->crate::gpu::Transform{
    let lighting=d.rs[137]!=0;
    let lights=if lighting{collect_lights(d)}else{Vec::new()};
    let mf=|i:usize,unset:f32|if d.material_set{f32::from_bits(d.material[i])}else{unset};
    let material=[mf(0,1.),mf(1,1.),mf(2,1.),mf(3,1.)];
    let matte=[mf(4,1.),mf(5,1.),mf(6,1.)];
    let emissive=[mf(12,0.),mf(13,0.),mf(14,0.)];
    let global=d.rs[139];
    let mut ambient=[0f32;3];
    for k in 0..3{
        let light:f32=lights.iter().map(|l|[l.ar,l.ag,l.ab][k]).sum();
        ambient[k]=emissive[k]+matte[k]*(((global>>(16-8*k))&255) as f32/255.+light);
    }
    let sum:f32=ambient.iter().sum();
    let fallback=if layout.normal.is_some(){lights.is_empty()&&sum<0.01}
        else{sum<0.001&&emissive.iter().sum::<f32>()<0.001&&global==0};
    let light_count=if layout.normal.is_some(){lights.len().min(8)}else{0};
    let (mut light_vectors,mut light_colors)=([[0f32;4];8],[[0f32;3];8]);
    for (i,l) in lights.iter().take(light_count).enumerate(){
        let v=if l.ty==3{l.dir}else{l.pos};
        light_vectors[i]=[v[0],v[1],v[2],if l.ty==3{1.}else{0.}];
        light_colors[i]=[l.dr,l.dg,l.db];
    }
    crate::gpu::Transform{
        mvp,world:d.world,
        texture:((d.stage[0][24]&0xFF)!=0).then_some(d.tex_mat[0]),
        lighting,ambient,material,
        vertex_is_material:layout.diffuse.is_some()&&d.rs[141]!=0&&d.rs[145]==1,
        fallback,light_count,light_vectors,light_colors,
    }
}

/// Hand a 3D draw's vertices to the GPU as they are. None when they don't fit
/// what GL accepts; the CPU path takes those.
#[cfg(target_os="android")]
#[allow(clippy::too_many_arguments)]
fn gpu_model<'a>(cpu:&'a GuestCpu,layout:&Layout,uv:(Option<usize>,Option<usize>),mode:u32,count:u32,
    (ptr,stride,sz):(u32,u32,u32),indices:Option<(u32,u32)>,start:u32,base:i64,transform:crate::gpu::Transform)->Option<crate::gpu::Model<'a>>{
    let aligned=[layout.normal,layout.diffuse,uv.0,uv.1].iter().flatten().all(|o|o%4==0);
    if stride%4!=0||stride>2048||!aligned||count==0{return None}
    let (first,last,list)=match indices{
        None=>(i64::from(start),i64::from(start)+i64::from(count)-1,None),
        Some((ip,isize))=>{
            let raw=cpu.mem.bytes(ip,(count*isize) as usize)?;
            let wide=isize==4;
            // Plain loops over one width each, so the compiler can vectorize.
            fn range<const N:usize>(raw:&[u8],read:impl Fn([u8;N])->u32)->(u32,u32){
                raw.chunks_exact(N).fold((u32::MAX,0),|(lo,hi),c|{let v=read(c.try_into().unwrap());(lo.min(v),hi.max(v))})
            }
            let (lo,hi)=if wide{range::<4>(raw,u32::from_le_bytes)}else{range::<2>(raw,|b|u32::from(u16::from_le_bytes(b)))};
            let data:std::borrow::Cow<[u8]>=if lo==0{raw.into()}else{
                let mut out=vec![0u8;raw.len()];
                if wide{
                    for (o,c) in out.chunks_exact_mut(4).zip(raw.chunks_exact(4)){o.copy_from_slice(&(u32::from_le_bytes(c.try_into().unwrap())-lo).to_le_bytes())}
                }else{
                    let lo=lo as u16;
                    for (o,c) in out.chunks_exact_mut(2).zip(raw.chunks_exact(2)){o.copy_from_slice(&u16::from_le_bytes([c[0],c[1]]).wrapping_sub(lo).to_le_bytes())}
                }
                out.into()
            };
            (base+i64::from(lo),base+i64::from(hi),Some((data,wide)))
        }
    };
    if first<0||last-first>=1<<22{return None}
    let begin=u64::try_from(first).ok()?*u64::from(stride);
    let length=(last-first) as u64*u64::from(stride)+layout.required as u64;
    if begin+length>u64::from(sz){return None}
    let verts=cpu.mem.bytes(ptr.checked_add(u32::try_from(begin).ok()?)?,usize::try_from(length).ok()?)?;
    Some(crate::gpu::Model{mode,count,verts:verts.into(),stride,normal:layout.normal,diffuse:layout.diffuse,uv0:uv.0,uv1:uv.1,indices:list,transform})
}

fn submit(cpu:&mut GuestCpu,s:&mut ShimState,n:u32,a:&[u32;9])->u32{
    s.draw.submits+=1;
    let (indexed,up)=(n==82||n==84,n>=83);
    let (start,prims)=match n{81=>(a[2],a[3]),82=>(a[5],a[6]),83=>(0,a[2]),_=>(0,a[4])};
    if !(4..=6).contains(&a[1])||prims>1_000_000{return INVALID}
    let vcount=if a[1]==4{prims*3}else{prims+2};
    let stream=s.draw.streams[0];
    let mut layout = if s.draw.vdecl != 0 {
        match s.draw.decl(s.draw.vdecl) { Some(l) => l, None => return INVALID }
    } else {
        match Layout::parse(s.draw.fvf) { Some(l) => l, None => return INVALID }
    };
    let (ptr,stride,sz)=if up{(if indexed{a[7]}else{a[3]},if indexed{a[8]}else{a[4]},u32::MAX)}
    else if let Some(b)=s.draw.buffer(stream.buf){if stream.offset>b.size{return INVALID}
        (b.ptr+stream.offset,stream.stride,b.size-stream.offset)}else{return INVALID};
    if stride<layout.required as u32||stride>4096||ptr==0{return INVALID}
    let indices=if indexed {
        let (ip,fmt,len)=if up{(a[5],a[6],u32::MAX)}else if let Some(b)=s.draw.buffer(s.draw.indices){(b.ptr,b.fmt,b.size)}else{return INVALID};
        let isize=match fmt{101=>2,102=>4,_=>return INVALID};
        let Some(end)=start.checked_add(vcount).and_then(|v|v.checked_mul(isize)) else{return INVALID};
        if end>len{return INVALID}
        Some((ip+start*isize,isize))
    }else{None};
    let Ok(handle)=target(cpu,s)else{return INVALID};let Some(l)=s.draw.level(handle,0)else{return INVALID};
    let wv = mul_mat(&s.draw.world, &s.draw.view);
    let mvp = mul_mat(&wv, &s.draw.proj);
    let vp=s.draw.vp.unwrap_or((0,0,l.w,l.h,0.,1.));

    let t0_lvl = s.draw.level(s.draw.tex[0], 0).filter(|t| t.ptr != l.ptr);
    let t1_lvl = s.draw.level(s.draw.tex[1], 0).filter(|t| t.ptr != l.ptr);
    if let Some(t)=t0_lvl{if !s.draw.decoded.contains_key(&t.ptr){if let Some(buf)=decode(cpu,t){s.draw.decoded.insert(t.ptr,buf);}}}
    if let Some(t)=t1_lvl{if !s.draw.decoded.contains_key(&t.ptr){if let Some(buf)=decode(cpu,t){s.draw.decoded.insert(t.ptr,buf);}}}

    let lights = if !layout.transformed && s.draw.rs[137] != 0 { collect_lights(&s.draw) } else { Vec::new() };
    let tex0_xform = (s.draw.stage[0][24] & 0xFF) != 0;
    let tex0_mat = s.draw.tex_mat[0];
    // D3DTSS_TEXCOORDINDEX picks which vertex UV set each stage samples.
    let pick=|stage:usize|if s.draw.stage[stage][11]&0xffff==1{layout.uv1.or(layout.uv0)}else{layout.uv0};
    let (uv_a,uv_b)=(pick(0),pick(1));
    let world_mat = s.draw.world;

    let offscreen=handle!=s.draw.primary;
    s.draw.screen_stale|=!offscreen;
    // The software rasterizer has no stencil buffer: skip passes that depend on it.
    // Benchmarking: leave out rasterizing, to time the game and shims alone.
    #[cfg(not(target_os="android"))]
    if crate::NO_RASTER.load(std::sync::atomic::Ordering::Relaxed) || s.draw.rs[168]&7==0 || (s.draw.rs[52]!=0 && s.draw.rs[56]!=8) || (s.draw.rs[27]!=0 && s.draw.rs[19]==1 && s.draw.rs[20]==2) {
        if up{replace_ref(cpu,&mut s.draw,stream.buf,0);s.draw.streams[0]=Stream::default();
            if indexed{let old=s.draw.indices;replace_ref(cpu,&mut s.draw,old,0);s.draw.indices=0}}
        return 0;
    }
    let dims=(l.w*l.h)as usize;
    let mut off=if offscreen && cfg!(not(target_os="android")){s.draw.decoded.remove(&l.ptr).unwrap_or_else(||Decoded{w:l.w as usize,h:l.h as usize,pixels:vec![0;dims],serial:next_serial()})}
        else{Decoded{w:0,h:0,pixels:Vec::new(),serial:0}};
    let dst=if offscreen{&mut off.pixels}else{s.framebuffer.resize(dims,0);&mut s.framebuffer};
    // Detached while rasterizing so the vertex closures can borrow s.draw.
    let mut depth=std::mem::take(&mut s.draw.depth);
    depth.resize(dims,1.);

    let tex0 = t0_lvl.and_then(|t| s.draw.decoded.get(&t.ptr));
    if let Some(t)=tex0{crate::scene::observe(t.serial,t.w,t.h,&t.pixels);}
    let tex1 = t1_lvl.and_then(|t| s.draw.decoded.get(&t.ptr));
    #[cfg(target_os="android")]
    let (mut gpu_verts, mut gpu_tris): (Vec<crate::gpu::Vert>, Vec<u32>) = Default::default();

    let number = |i: u32| -> Option<u32> {
        if let Some((ip,isize))=indices{
            let bytes=cpu.mem.bytes(ip.checked_add(i*isize)?,isize as usize)?;
            let raw=if isize==2{u16::from_le_bytes(bytes.try_into().ok()?)as u32}else{u32::from_le_bytes(bytes.try_into().ok()?)};
            u32::try_from(raw as i64+if up{0}else{a[2] as i32 as i64}).ok()
        }else{start.checked_add(i)}
    };
    let read_vbytes = |j: u32| -> Option<&[u8]> {
        let off=j.checked_mul(stride)?;
        if off.checked_add(layout.required as u32)?>sz{return None}
        cpu.mem.bytes(ptr.checked_add(off)?,layout.required)
    };

    if super::DIAG_FRAME.load(std::sync::atomic::Ordering::Relaxed)==s.frame_count+1{
        let ti=|h:u32|s.draw.level(h,0).map(|l|format!("{h:x}:{}x{}:{}",l.w,l.h,l.fmt)).unwrap_or(format!("{h:x}:-"));
        let st=&s.draw.stage;
        eprintln!("DRAW n={n} pt={} prims={prims} fvf={:x} decl={:x} xf={} t0={} t1={} rt={} ab={}({},{}) light={} st0={},{},{}/{},{},{} tci={} ttf={} st1={},{},{} drawnbuf={}",
            a[1],s.draw.fvf,s.draw.vdecl,layout.transformed,ti(s.draw.tex[0]),ti(s.draw.tex[1]),handle!=s.draw.primary,
            s.draw.rs[27],s.draw.rs[19],s.draw.rs[20],s.draw.rs[137],st[0][1],st[0][2],st[0][3],st[0][4],st[0][5],st[0][6],st[0][11],st[0][24],st[1][1],st[1][2],st[1][3],stride);
        if let Some(t)=s.draw.level(s.draw.tex[0],0).and_then(|l|s.draw.decoded.get(&l.ptr)){
            let mut ppm=format!("P6
{} {}
255
",t.w,t.h).into_bytes();
            for &p in &t.pixels{ppm.extend([(p>>16)as u8,(p>>8)as u8,p as u8]);}
            let _=std::fs::write(format!("build/tex_{:x}.ppm",s.draw.tex[0]),ppm);
        }
        let b=cpu.mem.bytes(ptr,(stride*4) as usize).unwrap_or(&[]);
        for v in b.chunks_exact(stride as usize){
            let w:Vec<String>=v.chunks_exact(4).enumerate().map(|(i,c)|{let u=u32::from_le_bytes(c.try_into().unwrap());if i==3&&stride==24{format!("{u:08x}")}else{format!("{}",f32::from_bits(u))}}).collect();
            eprintln!("   v {}",w.join(" "));
        }
    }
    // Some models keep normals in a separate stream from positions; reading
    // them at the declared offset in stream 0 yields zeroes, which shades
    // the model pure black. Treat all-zero normals as absent and fall back
    // to unlit material colour so the texture still shows.
    #[allow(unused_mut, unused_variables)]
    let mut force_unlit = false;
    if let Some(off) = layout.normal {
        let sample = vcount.min(16);
        let mut all_zero = sample > 0;
        for i in 0..sample {
            match cpu.mem.bytes(ptr.wrapping_add(i * stride).wrapping_add(off as u32), 12) {
                Some(b) if b.iter().any(|&x| x != 0) => { all_zero = false; break; }
                _ => {}
            }
        }
        if all_zero {
            layout.normal = None;
            force_unlit = true;
        }
    }
    let mut drawn=0u64;
    #[cfg(target_os="android")]
    let model=if layout.transformed{None}else{
        let mut transform = gpu_transform(&s.draw,&layout,mvp);
        if force_unlit { transform.fallback = true; }
        gpu_model(cpu,&layout,(uv_a,uv_b),a[1],vcount,(ptr,stride,sz),indices,start,
            if up{0}else{i64::from(a[2] as i32)},transform)
    };
    #[cfg(target_os="android")]
    let on_gpu=model.is_some();
    #[cfg(not(target_os="android"))]
    let on_gpu=false;
    if on_gpu {
    } else if layout.transformed {
        let build_2d = |i: u32| -> Option<Vertex> {
            let bytes = read_vbytes(i)?;
            let word = |o: usize| u32::from_le_bytes(bytes[o..o+4].try_into().unwrap());
            let f = |o: usize| f32::from_bits(word(o));
            let (x, y, z, rhw) = (f(0), f(4), f(8), f(12));
            let q = if rhw.is_finite() && rhw > 1e-6 { rhw } else { 1.0 };
            let c = layout.diffuse.map(word).unwrap_or(u32::MAX);
            let (mut u0, mut v0) = uv_a.map(|o| (f(o), f(o+4))).unwrap_or((0.0, 0.0));
            if tex0_xform {
                let tu = u0*tex0_mat[0] + v0*tex0_mat[4] + tex0_mat[8] + tex0_mat[12];
                let tv = u0*tex0_mat[1] + v0*tex0_mat[5] + tex0_mat[9] + tex0_mat[13];
                u0 = tu; v0 = tv;
            }
            let (u1, v1) = uv_b.map(|o| (f(o), f(o+4))).unwrap_or((u0, v0));
            if !(x.is_finite() && y.is_finite() && z.is_finite() && u0.is_finite() && v0.is_finite()) { return None; }
            Some(Vertex {
                x, y, z, q,
                color: [(c & 255) as f32, ((c >> 8) & 255) as f32, ((c >> 16) & 255) as f32, ((c >> 24) & 255) as f32],
                u0, v0, u1, v1,
            })
        };
        let (verts,tris) = index_triangles(a[1],prims,number,build_2d);
        #[cfg(target_os="android")]
        {
            // Pre-transformed: undo the screen mapping (D3D9 samples at integer pixels).
            gpu_verts = verts.iter().map(|v|{
                let w=1.0/v.q;
                crate::gpu::Vert{clip:[((v.x+0.5)/l.w as f32*2.0-1.0)*w,(1.0-(v.y+0.5)/l.h as f32*2.0)*w,v.z*w,w],
                    color:v.color,uv0:[v.u0,v.v0],uv1:[v.u1,v.v1]}
            }).collect();
            gpu_tris = tris;
        }
        #[cfg(not(target_os="android"))]
        for t in tris.chunks_exact(3) {
            let corners=[verts[t[0] as usize],verts[t[1] as usize],verts[t[2] as usize]];
            if triangle(dst,&mut depth,l.w as usize,l.h as usize,corners,tex0,tex1,&s.draw.rs,&s.draw.stage[0],&s.draw.stage[1],&s.draw.sampler[0],&s.draw.sampler[1]){drawn+=1}
        }
    } else {
        let build_3d = |i: u32| -> Option<ClipVert> {
            let bytes = read_vbytes(i)?;
            let word = |o: usize| u32::from_le_bytes(bytes[o..o+4].try_into().unwrap());
            let f = |o: usize| f32::from_bits(word(o));
            let pos = [f(0), f(4), f(8), 1.0];
            let clip = transform(pos, &mvp);
            let wp = transform(pos, &world_mat);
            let wn = layout.normal.map(|o| {
                let (nx, ny, nz) = (f(o), f(o+4), f(o+8));
                let tx = nx*world_mat[0] + ny*world_mat[4] + nz*world_mat[8];
                let ty = nx*world_mat[1] + ny*world_mat[5] + nz*world_mat[9];
                let tz = nx*world_mat[2] + ny*world_mat[6] + nz*world_mat[10];
                let len = (tx*tx + ty*ty + tz*tz).sqrt().max(1e-6);
                [tx / len, ty / len, tz / len]
            });
            let color = shade_vertex(&s.draw, [wp[0], wp[1], wp[2]], wn, layout.diffuse.map(word), &lights);
            let (mut u0, mut v0) = uv_a.map(|o| (f(o), f(o+4))).unwrap_or((0.0, 0.0));
            if tex0_xform {
                let tu = u0*tex0_mat[0] + v0*tex0_mat[4] + tex0_mat[8] + tex0_mat[12];
                let tv = u0*tex0_mat[1] + v0*tex0_mat[5] + tex0_mat[9] + tex0_mat[13];
                u0 = tu; v0 = tv;
            }
            let (u1, v1) = uv_b.map(|o| (f(o), f(o+4))).unwrap_or((u0, v0));
            Some(ClipVert { clip, color, u0, v0, u1, v1 })
        };
        let (verts,tris) = index_triangles(a[1],prims,number,build_3d);
        #[cfg(target_os="android")]
        {
            gpu_verts = verts.iter().map(|v|crate::gpu::Vert{clip:v.clip,color:v.color,uv0:[v.u0,v.v0],uv1:[v.u1,v.v1]}).collect();
            gpu_tris = tris;
        }
        #[cfg(not(target_os="android"))]
        for t in tris.chunks_exact(3) {
            drawn += clip_and_draw_3d(
                [verts[t[0] as usize],verts[t[1] as usize],verts[t[2] as usize]], vp, dst, &mut depth, l.w as usize, l.h as usize,
                tex0, tex1, &s.draw.rs, &s.draw.stage[0], &s.draw.stage[1], &s.draw.sampler[0], &s.draw.sampler[1],
            );
        }
    }

    #[cfg(target_os="android")]
    {
        drawn=if on_gpu{u64::from(prims)}else{(gpu_tris.len()/3) as u64};
        fn texture(lvl:Option<Level>,t:Option<&Decoded>)->Option<crate::gpu::Texture<'_>>{
            lvl.zip(t).map(|(l,t)|crate::gpu::Texture{key:l.ptr,serial:t.serial,w:t.w,h:t.h,pixels:&t.pixels})
        }
        let transformed=layout.transformed;
        crate::gpu::draw(&crate::gpu::Draw{
            target:crate::gpu::Target{key:if offscreen{l.ptr}else{0},w:l.w,h:l.h},
            viewport:if transformed{(0,0,l.w,l.h,0.0,1.0)}else{vp},
            rs:&s.draw.rs,stage0:&s.draw.stage[0],stage1:&s.draw.stage[1],
            samplers:[&s.draw.sampler[0],&s.draw.sampler[1]],
            textures:[texture(t0_lvl,tex0),texture(t1_lvl,tex1)],
            texture_keys:[t0_lvl.map_or(0,|t|t.ptr),t1_lvl.map_or(0,|t|t.ptr)],
            geometry:match model{
                Some(m)=>crate::gpu::Geometry::Model(m),
                None=>crate::gpu::Geometry::Screen{verts:&gpu_verts,indices:&gpu_tris},
            },
        });
    }
    s.draw.depth=depth;
    s.draw.triangles+=drawn;
    if offscreen && !off.pixels.is_empty(){s.draw.decoded.insert(l.ptr,off);}
    if up{replace_ref(cpu,&mut s.draw,stream.buf,0);s.draw.streams[0]=Stream::default();
        if indexed{let old=s.draw.indices;replace_ref(cpu,&mut s.draw,old,0);s.draw.indices=0}}
    0
}
