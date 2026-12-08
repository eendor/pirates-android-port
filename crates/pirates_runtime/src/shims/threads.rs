//! Guest threads and their synchronisation objects.
//!
//! Every guest thread gets an OS thread (it needs its own native stack for the
//! translated call chain), but only one executes at a time: they hand a single
//! `GuestCpu` to each other whenever the game sleeps, waits or polls for
//! messages. Translated code therefore never runs concurrently.
use super::{GuestCpu, ShimState};
use std::collections::HashMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 0x102;
const STACK_BYTES: u32 = 1 << 20;
const RETURN_SENTINEL: u32 = 0xDEAD_7EAD;

/// Index of the guest thread allowed to run.
static BATON: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

#[derive(Clone, Copy)]
pub(super) enum Object {
    Event { manual: bool, set: bool },
    Semaphore { count: i64, max: i64 },
    Mutex { owner: usize, depth: u32 },
    Thread { index: usize },
}

#[derive(Clone, Copy, PartialEq)]
enum Wake {
    Yield,
    Sleep,
    Object(u32),
    /// WaitForMultipleObjects on the thread's `waiting` list.
    Many { all: bool },
    Section(u32),
    Exit,
}

#[derive(Clone, Copy)]
pub(super) struct Block {
    wake: Wake,
    deadline: Option<Instant>,
}

#[derive(Default, Clone)]
struct Context {
    regs: [u32; 10],
    fs_base: u32,
    fpu_st: [f64; 8],
    fpu_top: usize,
    fpu_sw: u16,
    fpu_cw: u16,
    xmm: [[f32; 4]; 8],
    mm: [u64; 8],
    call_depth: u32,
    tail: Option<u32>,
    last_return: u32,
}

impl Context {
    fn save(cpu: &GuestCpu) -> Self {
        Self {
            regs: [cpu.eax, cpu.ecx, cpu.edx, cpu.ebx, cpu.esp, cpu.ebp, cpu.esi, cpu.edi, cpu.eip, cpu.eflags],
            fs_base: cpu.fs_base,
            fpu_st: cpu.fpu_st,
            fpu_top: cpu.fpu_top,
            fpu_sw: cpu.fpu_sw,
            fpu_cw: cpu.fpu_cw,
            xmm: cpu.xmm,
            mm: cpu.mm,
            call_depth: cpu.call_depth,
            tail: cpu.tail,
            last_return: cpu.last_return,
        }
    }
    fn load(&self, cpu: &mut GuestCpu) {
        [cpu.eax, cpu.ecx, cpu.edx, cpu.ebx, cpu.esp, cpu.ebp, cpu.esi, cpu.edi, cpu.eip, cpu.eflags] = self.regs;
        cpu.fs_base = self.fs_base;
        cpu.fpu_st = self.fpu_st;
        cpu.fpu_top = self.fpu_top;
        cpu.fpu_sw = self.fpu_sw;
        cpu.fpu_cw = self.fpu_cw;
        cpu.xmm = self.xmm;
        cpu.mm = self.mm;
        cpu.call_depth = self.call_depth;
        cpu.tail = self.tail;
        cpu.last_return = self.last_return;
    }
}

struct Thread {
    context: Context,
    tls: Vec<u32>,
    block: Option<Block>,
    suspended: u32,
    done: bool,
    /// Entry point and argument until the OS thread has been started.
    start: Option<(u32, u32)>,
    waiting: Vec<u32>,
    exit_code: u32,
    /// Guest stack and TEB, released when the thread ends.
    memory: Option<(u32, u32)>,
}

#[derive(Default)]
pub(super) struct Scheduler {
    threads: Vec<Thread>,
    current: usize,
    objects: HashMap<u32, Object>,
    sections: HashMap<u32, (usize, u32)>,
    next_handle: u32,
    /// Set by a shim; acted on once the shim has returned to the guest.
    pub(super) pending: Option<Block>,
}

fn main_thread() -> Thread {
    Thread {
        context: Context::default(),
        tls: Vec::new(),
        block: None,
        suspended: 0,
        done: false,
        start: None,
        waiting: Vec::new(),
        exit_code: 0,
        memory: None,
    }
}

impl Scheduler {
    pub(super) fn current_id(&self) -> u32 {
        self.current as u32 + 1
    }

    pub(super) fn create(&mut self, object: Object) -> u32 {
        self.next_handle += 4;
        let handle = 0x2000_0000 + self.next_handle;
        self.objects.insert(handle, object);
        handle
    }

    pub(super) fn close(&mut self, handle: u32) {
        self.objects.remove(&handle);
    }

    /// Returns (handle, thread id).
    pub(super) fn spawn(&mut self, start: u32, param: u32, suspended: bool) -> (u32, u32) {
        if self.threads.is_empty() {
            self.threads.push(main_thread());
        }
        let index = self.threads.len();
        self.threads.push(Thread { suspended: suspended as u32, start: Some((start, param)), ..main_thread() });
        (self.create(Object::Thread { index }), index as u32 + 1)
    }

    pub(super) fn suspend(&mut self, handle: u32, delta: i32) -> u32 {
        let Some(Object::Thread { index }) = self.objects.get(&handle).copied() else { return 0 };
        let t = &mut self.threads[index];
        let previous = t.suspended;
        t.suspended = previous.saturating_add_signed(delta);
        previous
    }

    pub(super) fn set_event(&mut self, handle: u32, value: bool) {
        if let Some(Object::Event { set, .. }) = self.objects.get_mut(&handle) {
            *set = value;
        }
    }

    pub(super) fn release_semaphore(&mut self, handle: u32, amount: u32) -> u32 {
        match self.objects.get_mut(&handle) {
            Some(Object::Semaphore { count, max }) => {
                let previous = *count;
                *count = (*count + amount as i64).min(*max);
                previous as u32
            }
            _ => 0,
        }
    }

    pub(super) fn release_mutex(&mut self, handle: u32) {
        if let Some(Object::Mutex { owner, depth }) = self.objects.get_mut(&handle) {
            if *owner == self.current && *depth > 0 {
                *depth -= 1;
            }
        }
    }

    /// Take the object for thread `who` if it is signalled.
    fn acquire(&mut self, handle: u32, who: usize) -> bool {
        let threads = &self.threads;
        match self.objects.get_mut(&handle) {
            Some(Object::Event { manual, set }) => {
                let was = *set;
                if was && !*manual {
                    *set = false;
                }
                was
            }
            Some(Object::Semaphore { count, .. }) => {
                let ok = *count > 0;
                if ok {
                    *count -= 1;
                }
                ok
            }
            Some(Object::Mutex { owner, depth }) => {
                let ok = *depth == 0 || *owner == who;
                if ok {
                    *owner = who;
                    *depth += 1;
                }
                ok
            }
            Some(Object::Thread { index }) => threads[*index].done,
            None => true,
        }
    }

    /// WaitForSingleObject: returns the result, or arranges to block.
    pub(super) fn wait(&mut self, handle: u32, milliseconds: u32) -> u32 {
        let who = self.current;
        if self.acquire(handle, who) {
            return WAIT_OBJECT_0;
        }
        if milliseconds == 0 {
            return WAIT_TIMEOUT;
        }
        let deadline = (milliseconds != u32::MAX).then(|| Instant::now() + Duration::from_millis(milliseconds as u64));
        self.pending = Some(Block { wake: Wake::Object(handle), deadline });
        WAIT_OBJECT_0 // overwritten on wake
    }

    fn signalled(&self, handle: u32, who: usize) -> bool {
        match self.objects.get(&handle) {
            Some(Object::Event { set, .. }) => *set,
            Some(Object::Semaphore { count, .. }) => *count > 0,
            Some(Object::Mutex { owner, depth }) => *depth == 0 || *owner == who,
            Some(Object::Thread { index }) => self.threads[*index].done,
            None => true,
        }
    }

    /// Satisfy a multi-object wait for thread `who` if possible.
    fn acquire_many(&mut self, handles: &[u32], all: bool, who: usize) -> Option<u32> {
        if all {
            if !handles.iter().all(|&h| self.signalled(h, who)) {
                return None;
            }
            for &h in handles {
                self.acquire(h, who);
            }
            Some(WAIT_OBJECT_0)
        } else {
            let first = handles.iter().position(|&h| self.signalled(h, who))?;
            self.acquire(handles[first], who);
            Some(WAIT_OBJECT_0 + first as u32)
        }
    }

    pub(super) fn wait_many(&mut self, handles: Vec<u32>, all: bool, milliseconds: u32) -> u32 {
        let who = self.current;
        if let Some(result) = self.acquire_many(&handles, all, who) {
            return result;
        }
        if milliseconds == 0 || self.threads.len() <= 1 {
            return WAIT_TIMEOUT;
        }
        let deadline = (milliseconds != u32::MAX).then(|| Instant::now() + Duration::from_millis(milliseconds as u64));
        self.threads[who].waiting = handles;
        self.pending = Some(Block { wake: Wake::Many { all }, deadline });
        WAIT_OBJECT_0 // overwritten on wake
    }

    /// GetExitCodeThread: STILL_ACTIVE until the thread has finished.
    pub(super) fn exit_code(&self, handle: u32) -> u32 {
        match self.objects.get(&handle) {
            Some(Object::Thread { index }) if self.threads[*index].done => self.threads[*index].exit_code,
            Some(Object::Thread { .. }) => 259,
            _ => 0,
        }
    }

    pub(super) fn sleep(&mut self, milliseconds: u32) {
        let deadline = Some(Instant::now() + Duration::from_millis(milliseconds.min(10_000) as u64));
        self.pending = Some(Block { wake: Wake::Sleep, deadline });
    }

    pub(super) fn exit_current(&mut self, code: u32) {
        if let Some(t) = self.threads.get_mut(self.current) {
            t.exit_code = code;
        }
        self.pending = Some(Block { wake: Wake::Exit, deadline: None });
    }

    pub(super) fn is_current(&self, handle: u32) -> bool {
        matches!(self.objects.get(&handle), Some(Object::Thread { index }) if *index == self.current)
    }

    /// Give other threads a turn without blocking.
    pub(super) fn yield_now(&mut self) {
        if self.threads.len() > 1 {
            self.pending = Some(Block { wake: Wake::Yield, deadline: None });
        }
    }

    pub(super) fn enter_section(&mut self, address: u32) {
        let who = self.current;
        let entry = self.sections.entry(address).or_insert((who, 0));
        if entry.1 == 0 || entry.0 == who {
            *entry = (who, entry.1 + 1);
        } else {
            self.pending = Some(Block { wake: Wake::Section(address), deadline: None });
        }
    }

    pub(super) fn leave_section(&mut self, address: u32) {
        if let Some(entry) = self.sections.get_mut(&address) {
            if entry.0 == self.current {
                entry.1 = entry.1.saturating_sub(1);
            }
        }
    }

    /// If thread `i` may run now, consume what it was waiting for and report
    /// the value its wait call should return (None = leave eax alone).
    fn ready(&mut self, i: usize, now: Instant) -> Option<Option<u32>> {
        let t = &self.threads[i];
        if t.done || t.suspended > 0 {
            return None;
        }
        let Some(block) = t.block else { return Some(None) };
        let expired = block.deadline.is_some_and(|d| now >= d);
        match block.wake {
            Wake::Exit => None,
            Wake::Yield => Some(None),
            Wake::Sleep => expired.then_some(None),
            Wake::Object(h) => {
                if self.acquire(h, i) {
                    Some(Some(WAIT_OBJECT_0))
                } else {
                    expired.then_some(Some(WAIT_TIMEOUT))
                }
            }
            Wake::Many { all } => {
                let handles = std::mem::take(&mut self.threads[i].waiting);
                let result = self.acquire_many(&handles, all, i);
                self.threads[i].waiting = handles;
                match result {
                    Some(r) => Some(Some(r)),
                    None => expired.then_some(Some(WAIT_TIMEOUT)),
                }
            }
            Wake::Section(address) => {
                let entry = self.sections.entry(address).or_insert((i, 0));
                (entry.1 == 0).then(|| {
                    *entry = (i, 1);
                    None
                })
            }
        }
    }
}

fn scheduler(cpu: &mut GuestCpu) -> &mut Scheduler {
    &mut cpu
        .host_state
        .as_mut()
        .and_then(|b| b.downcast_mut::<ShimState>())
        .expect("ShimState missing during thread switch")
        .threads
}

fn sched_memory(cpu: &mut GuestCpu, thread: usize, memory: (u32, u32)) {
    scheduler(cpu).threads[thread].memory = Some(memory);
}

fn swap_tls(cpu: &mut GuestCpu, from: usize, to: usize) {
    let s = cpu.host_state.as_mut().and_then(|b| b.downcast_mut::<ShimState>()).expect("ShimState missing");
    let slots = s.tls_slots.len();
    s.threads.threads[from].tls = std::mem::take(&mut s.tls_slots);
    s.tls_slots = std::mem::take(&mut s.threads.threads[to].tls);
    s.tls_slots.resize(slots, 0);
}

struct Cpu(*mut GuestCpu);
// Only the baton holder dereferences it.
unsafe impl Send for Cpu {}

fn wait_for_baton(me: usize) {
    let mut current = BATON.0.lock().unwrap();
    while *current != me {
        current = BATON.1.wait(current).unwrap();
    }
}

fn pass_baton(to: usize) {
    *BATON.0.lock().unwrap() = to;
    BATON.1.notify_all();
}

/// Hand the CPU to thread `next`, starting its OS thread if necessary.
fn resume(cpu: &mut GuestCpu, from: usize, next: usize, result: Option<u32>) {
    swap_tls(cpu, from, next);
    let sched = scheduler(cpu);
    sched.current = next;
    sched.threads[next].block = None;
    if let Some((start, param)) = sched.threads[next].start.take() {
        let stack = cpu.mem.alloc_zeroed(STACK_BYTES);
        let teb = cpu.mem.alloc_zeroed(0x1000);
        cpu.mem.write_u32(teb, 0xFFFF_FFFF); // empty SEH chain
        cpu.mem.write_u32(teb + 4, stack + STACK_BYTES);
        cpu.mem.write_u32(teb + 8, stack);
        cpu.mem.write_u32(teb + 0x18, teb);
        let mut context = Context::save(cpu);
        context.regs = [0, 0, 0, 0, stack + STACK_BYTES - 16, 0, 0, 0, start, 0x202];
        context.fs_base = teb;
        context.fpu_top = 0;
        context.fpu_sw = 0;
        context.fpu_cw = 0x027F;
        context.call_depth = 0;
        context.tail = None;
        context.load(cpu);
        sched_memory(cpu, next, (stack, teb));
        cpu.push32(param);
        cpu.push32(RETURN_SENTINEL);
        let pointer = Cpu(cpu as *mut GuestCpu);
        crate::log_line(&format!("guest thread {} starts at {start:#x}", next + 1));
        std::thread::Builder::new()
            .name(format!("guest-{}", next + 1))
            .stack_size(64 << 20)
            .spawn(move || {
                let pointer = pointer;
                wait_for_baton(next);
                // SAFETY: this thread holds the baton until it passes it on.
                let cpu = unsafe { &mut *pointer.0 };
                cpu.dispatch_call(start);
                scheduler(cpu).threads[next].exit_code = cpu.eax;
                finish(cpu, next);
            })
            .expect("cannot start guest thread");
    } else {
        sched.threads[next].context.clone().load(cpu);
    }
    // What the wait call it was blocked in returns.
    if let Some(value) = result {
        cpu.eax = value;
    }
    #[cfg(target_os = "android")]
    crate::gpu::release_thread();
    pass_baton(next);
}

/// Next runnable thread after `me`, preferring others over `me` itself.
fn pick(cpu: &mut GuestCpu, me: usize) -> Option<(usize, Option<u32>)> {
    let halted = cpu.halted;
    let sched = scheduler(cpu);
    let count = sched.threads.len();
    let now = Instant::now();
    (1..=count).map(|k| (me + k) % count).find_map(|i| {
        if halted && !sched.threads[i].done {
            return Some((i, None));
        }
        sched.ready(i, now).map(|result| (i, result))
    })
}

fn finish(cpu: &mut GuestCpu, me: usize) {
    crate::log_line(&format!("guest thread {} finished", me + 1));
    let thread = &mut scheduler(cpu).threads[me];
    thread.done = true;
    // Nothing runs on this guest stack again.
    if let Some((stack, teb)) = thread.memory.take() {
        cpu.mem.free(stack);
        cpu.mem.free(teb);
    }
    loop {
        if let Some((next, result)) = pick(cpu, me) {
            resume(cpu, me, next, result);
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Block the running thread as requested, running others meanwhile.
pub(super) fn switch(cpu: &mut GuestCpu, block: Block) {
    let sched = scheduler(cpu);
    if sched.threads.len() <= 1 {
        // Nothing else can ever signal us: honour timed sleeps and move on.
        if let Some(deadline) = block.deadline {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
        return;
    }
    let me = sched.current;
    if block.wake == Wake::Exit {
        finish(cpu, me);
        loop {
            std::thread::park();
        }
    }
    sched.threads[me].block = Some(block);
    let started = Instant::now();
    loop {
        match pick(cpu, me) {
            Some((next, result)) if next == me => {
                scheduler(cpu).threads[me].block = None;
                if let Some(value) = result {
                    cpu.eax = value;
                }
                return;
            }
            Some((next, result)) => {
                scheduler(cpu).threads[me].context = Context::save(cpu);
                resume(cpu, me, next, result);
                wait_for_baton(me);
                return;
            }
            None => {
                if started.elapsed() > Duration::from_secs(5) {
                    crate::log_line("guest threads are all blocked; releasing the current one");
                    scheduler(cpu).threads[me].block = None;
                    cpu.eax = WAIT_OBJECT_0;
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}
