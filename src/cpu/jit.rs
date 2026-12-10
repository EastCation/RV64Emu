//! Basic-block translation cache (a lightweight JIT).
//!
//! The interpreter used to decode every instruction on every execution. This
//! module translates a straight-line run of instructions inside one 4 KiB
//! page into a vector of pre-decoded micro-operations. The CPU executes those
//! operations directly and only falls back to the reference interpreter for
//! instructions the fast path does not model (CSRs, system instructions, FP,
//! atomics and compressed corner cases).
//!
//! Correctness relies on the RAM page generations: a block is only reused when
//! the page it was translated from has not been written since. Blocks are keyed
//! by virtual PC and additionally checked against the physical address they
//! were translated from, so an address-space switch can never run stale code.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::board::Bus;
use crate::memory::PAGE_SIZE;

use super::control::Trap;
use super::encoding::{bits, expand, signed};
use super::mmu::{Access, PAGE_MASK};
use super::{Cpu, UnhandledTrap};

/// Upper bound on the number of instructions in one translated block.
const MAX_BLOCK_OPS: usize = 512;
/// Number of pages kept in the "already prefetched" set before it is reset.
const PREFETCH_SET_LIMIT: usize = 8192;
/// Block cache is cleared once it grows past this many entries.
const BLOCK_LIMIT: usize = 131_072;
/// Sentinel page for blocks translated from the read-only firmware flash.
const FLASH_PAGE: usize = usize::MAX;
/// Direct-mapped hot-path cache in front of the `HashMap`.
const BLOCK_CACHE_BITS: usize = 18;
const BLOCK_CACHE_LEN: usize = 1 << BLOCK_CACHE_BITS;
const BLOCK_CACHE_MASK: usize = BLOCK_CACHE_LEN - 1;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Lui,
    Auipc,
    Jal,
    Jalr,
    Branch(u8),
    Load(u8),
    Store(u8),
    AluImm(u8),
    WordImm(u8),
    Alu(u8, u8),
    WordAlu(u8, u8),
    AddUw,
    ShAddUw(u8),
    ZextH,
    Fence,
}

#[derive(Clone)]
pub(super) struct FastOp {
    pub(super) pc: u64,
    pub(super) kind: Kind,
    pub(super) rd: u8,
    pub(super) rs1: u8,
    pub(super) rs2: u8,
    pub(super) imm: i64,
    pub(super) target: u64,
    pub(super) word: u32,
    pub(super) len: u8,
}

pub(super) struct Block {
    pub(super) entry_pc: u64,
    pub(super) phys_start: u64,
    pub(super) page: usize,
    pub(super) generation: u32,
    pub(super) ops: Vec<FastOp>,
}

struct Job {
    page_pc_base: u64,
    page_phys_base: u64,
    page: usize,
    generation: u32,
    start: usize,
    bytes: Vec<u8>,
}

struct Pool {
    jobs: SyncSender<Job>,
    results: Receiver<Vec<Block>>,
    _workers: Vec<JoinHandle<()>>,
    requested: HashSet<(usize, u32)>,
}

pub(super) struct Jit {
    pub(super) blocks: HashMap<u64, Rc<Block>>,
    /// Direct-mapped cache keyed by virtual PC. It removes the per-block hash
    /// lookup, which dominated the cost of the tiny blocks produced by branches.
    cache: Vec<Option<Rc<Block>>>,
    pool: Option<Pool>,
}

impl Default for Jit {
    fn default() -> Self {
        Self {
            blocks: HashMap::new(),
            cache: vec![None; BLOCK_CACHE_LEN],
            pool: None,
        }
    }
}

impl Jit {
    /// Fast path lookup for an already translated block.
    #[inline]
    pub(super) fn lookup(
        &mut self,
        pc: u64,
        phys: u64,
        ram: &crate::memory::Ram,
    ) -> Option<Rc<Block>> {
        let index = (pc as usize >> 2) & BLOCK_CACHE_MASK;
        if let Some(block) = &self.cache[index]
            && block.entry_pc == pc
            && block.phys_start == phys
            && (block.page == FLASH_PAGE
                || ram.page_generation(block.page) == Some(block.generation))
        {
            return Some(Rc::clone(block));
        }
        let block = self.blocks.get(&pc)?;
        if block.phys_start != phys
            || (block.page != FLASH_PAGE
                && ram.page_generation(block.page) != Some(block.generation))
        {
            return None;
        }
        let block = Rc::clone(block);
        self.cache[index] = Some(Rc::clone(&block));
        Some(block)
    }

    #[inline]
    pub(super) fn insert(&mut self, block: Block) {
        let block = Rc::new(block);
        self.cache[(block.entry_pc as usize >> 2) & BLOCK_CACHE_MASK] = Some(Rc::clone(&block));
        self.blocks.insert(block.entry_pc, block);
    }
    pub(super) fn configure(&mut self, threads: usize) {
        self.blocks.clear();
        self.cache.fill(None);
        self.pool = None;
        let workers = threads.saturating_sub(1);
        if workers == 0 {
            return;
        }
        let (job_tx, job_rx) = sync_channel::<Job>(64);
        let job_rx = Arc::new(Mutex::new(job_rx));
        let (result_tx, result_rx) = sync_channel::<Vec<Block>>(64);
        let mut handles = Vec::new();
        for index in 0..workers {
            let job_rx = Arc::clone(&job_rx);
            let result_tx = result_tx.clone();
            let handle = thread::Builder::new()
                .name(format!("rv64-jit-{index}"))
                .spawn(move || {
                    loop {
                        let job = match job_rx.lock().unwrap().recv() {
                            Ok(job) => job,
                            Err(_) => return,
                        };
                        let blocks = prefill_page(
                            &job.bytes,
                            job.page_pc_base,
                            job.page_phys_base,
                            job.page,
                            job.generation,
                            job.start,
                        );
                        if result_tx.send(blocks).is_err() {
                            return;
                        }
                    }
                });
            match handle {
                Ok(handle) => handles.push(handle),
                Err(_) => break,
            }
        }
        if handles.is_empty() {
            return;
        }
        self.pool = Some(Pool {
            jobs: job_tx,
            results: result_rx,
            _workers: handles,
            requested: HashSet::new(),
        });
    }

    /// Move any blocks produced by the translation workers into the cache.
    pub(super) fn drain(&mut self) {
        let Some(pool) = &mut self.pool else {
            return;
        };
        loop {
            match pool.results.try_recv() {
                Ok(batch) => {
                    for block in batch {
                        let index = (block.entry_pc as usize >> 2) & BLOCK_CACHE_MASK;
                        let block = Rc::new(block);
                        self.cache[index] = Some(Rc::clone(&block));
                        self.blocks.entry(block.entry_pc).or_insert(block);
                    }
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        if self.blocks.len() > BLOCK_LIMIT {
            self.blocks.clear();
            self.cache.fill(None);
        }
    }

    /// Ask a worker thread to translate the rest of `page` ahead of time.
    pub(super) fn prefetch(
        &mut self,
        ram: &crate::memory::Ram,
        page: usize,
        generation: u32,
        page_phys_base: u64,
        page_pc_base: u64,
        start: usize,
    ) {
        let Some(pool) = &mut self.pool else {
            return;
        };
        if !pool.requested.insert((page, generation)) {
            return;
        }
        if pool.requested.len() > PREFETCH_SET_LIMIT {
            pool.requested.clear();
            pool.requested.insert((page, generation));
        }
        let Some(bytes) = ram.slice(page_phys_base, PAGE_SIZE).map(<[u8]>::to_vec) else {
            return;
        };
        let _ = pool.jobs.try_send(Job {
            page_pc_base,
            page_phys_base,
            page,
            generation,
            start,
            bytes,
        });
    }

}

impl Drop for Jit {
    fn drop(&mut self) {
        // Dropping the job sender makes the workers exit their receive loop.
        self.pool = None;
    }
}

/// Decode the straight-line run of instructions starting at `phys_start`.
pub(super) fn decode_block(
    bytes: &[u8],
    entry_pc: u64,
    phys_start: u64,
    page: usize,
    generation: u32,
) -> Option<Block> {
    let page_base = entry_pc & !PAGE_MASK;
    let mut offset = (phys_start & PAGE_MASK) as usize;
    let mut pc = entry_pc;
    let mut ops = Vec::new();

    while ops.len() < MAX_BLOCK_OPS {
        let Some((op, control)) = build_op(bytes, offset, pc) else {
            break;
        };
        let len = op.len as usize;
        ops.push(op);
        let next_pc = pc.wrapping_add(len as u64);
        if control {
            break;
        }
        // A block never crosses a page so a single generation check covers it.
        if next_pc & !PAGE_MASK != page_base {
            break;
        }
        offset += len;
        pc = next_pc;
    }

    if ops.is_empty() {
        return None;
    }
    Some(Block {
        entry_pc,
        phys_start,
        page,
        generation,
        ops,
    })
}

/// Translate the linear fall-through path from `start` to the end of the page.
fn prefill_page(
    bytes: &[u8],
    page_pc_base: u64,
    page_phys_base: u64,
    page: usize,
    generation: u32,
    start: usize,
) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut offset = start;
    while offset < bytes.len() {
        let entry_pc = page_pc_base + offset as u64;
        let phys_start = page_phys_base + offset as u64;
        let Some(block) = decode_block(bytes, entry_pc, phys_start, page, generation) else {
            break;
        };
        let Some(last) = block.ops.last() else {
            break;
        };
        let next = (last.pc.wrapping_add(last.len as u64) - page_pc_base) as usize;
        blocks.push(block);
        if next <= offset {
            break;
        }
        offset = next;
    }
    blocks
}

#[allow(clippy::type_complexity)]
fn build_op(bytes: &[u8], offset: usize, pc: u64) -> Option<(FastOp, bool)> {
    let low = u32::from(*bytes.get(offset)?) | (u32::from(*bytes.get(offset + 1)?) << 8);
    if low & 3 != 3 {
        let word = expand(low as u16)?;
        return build_word(word, 2, pc);
    }
    let raw = bytes.get(offset..offset.checked_add(4)?)?;
    let word = u32::from_le_bytes(raw.try_into().ok()?);
    build_word(word, 4, pc)
}

#[allow(clippy::type_complexity)]
fn build_word(word: u32, len: u8, pc: u64) -> Option<(FastOp, bool)> {
    let opcode = word & 0x7f;
    let rd = bits(word, 7, 5) as u8;
    let funct = bits(word, 12, 3);
    let rs1 = bits(word, 15, 5) as u8;
    let rs2 = bits(word, 20, 5) as u8;
    let high = word >> 25;
    let imm12 = signed(u64::from(word >> 20), 12) as i64;

    let mut op = FastOp {
        pc,
        kind: Kind::Fence,
        rd,
        rs1,
        rs2,
        imm: 0,
        target: 0,
        word,
        len,
    };
    let mut control = false;

    match opcode {
        0x37 => {
            op.kind = Kind::Lui;
            op.imm = signed(u64::from(word & 0xffff_f000), 32) as i64;
        }
        0x17 => {
            op.kind = Kind::Auipc;
            op.imm = signed(u64::from(word & 0xffff_f000), 32) as i64;
        }
        0x6f => {
            let offset = bits(word, 31, 1) << 20
                | bits(word, 12, 8) << 12
                | bits(word, 20, 1) << 11
                | bits(word, 21, 10) << 1;
            op.kind = Kind::Jal;
            op.target = pc.wrapping_add(signed(u64::from(offset), 21));
            control = true;
        }
        0x67 if funct == 0 => {
            op.kind = Kind::Jalr;
            op.imm = imm12;
            control = true;
        }
        0x63 => {
            if !matches!(funct, 0 | 1 | 4 | 5 | 6 | 7) {
                return None;
            }
            let offset = bits(word, 31, 1) << 12
                | bits(word, 7, 1) << 11
                | bits(word, 25, 6) << 5
                | bits(word, 8, 4) << 1;
            op.kind = Kind::Branch(funct as u8);
            op.target = pc.wrapping_add(signed(u64::from(offset), 13));
            control = true;
        }
        0x03 => {
            if !matches!(funct, 0..=6) {
                return None;
            }
            op.kind = Kind::Load(funct as u8);
            op.imm = imm12;
        }
        0x23 => {
            if !matches!(funct, 0..=3) {
                return None;
            }
            let offset = bits(word, 25, 7) << 5 | bits(word, 7, 5);
            op.kind = Kind::Store(funct as u8);
            op.imm = signed(u64::from(offset), 12) as i64;
        }
        0x13 => {
            super::alu_immediate(funct, word >> 20, 0)?;
            op.kind = Kind::AluImm(funct as u8);
        }
        0x1b => {
            super::word_immediate(funct, word >> 20, 0)?;
            op.kind = Kind::WordImm(funct as u8);
        }
        0x33 => {
            super::alu(funct, high, 0, 0)?;
            op.kind = Kind::Alu(funct as u8, high as u8);
        }
        0x3b => {
            // The Zba/Zbs word forms handled before `word_alu` in the interpreter.
            if high == 0x04 && funct == 0 {
                op.kind = Kind::AddUw;
            } else if high == 0x10 && matches!(funct, 2 | 4 | 6) {
                op.kind = Kind::ShAddUw((funct / 2) as u8);
            } else if high == 0x04 && funct == 4 && rs2 == 0 {
                op.kind = Kind::ZextH;
            } else {
                super::word_alu(funct, high, 0, 0)?;
                op.kind = Kind::WordAlu(funct as u8, high as u8);
            }
        }
        0x0f if funct <= 1 => op.kind = Kind::Fence,
        _ => return None,
    }

    Some((op, control))
}

impl Cpu {
    pub(crate) fn set_jit_threads(&mut self, threads: usize) {
        self.jit.configure(threads);
    }

    /// Count an instruction that needs the reference interpreter.
    fn slow_step<W: Write + Send>(
        &mut self,
        bus: &Bus<W>,
    ) -> Result<(), UnhandledTrap> {
        self.stat_slow += 1;
        self.irq_dirty = true;
        self.step(bus)
    }

    /// Execute up to `limit` guest instructions on this hart before returning.
    ///
    /// The machine gives each hart a sizeable quantum so the block cache and
    /// branch predictor stay hot; switching harts after every basic block made
    /// SMP guests markedly slower than a single hart.
    pub(crate) fn execute_blocks<W: Write + Send>(
        &mut self,
        bus: &Bus<W>,
        limit: u64,
    ) -> Result<u64, UnhandledTrap> {
        let mut executed = 0u64;
        // Collect finished translations once per quantum rather than after every
        // tiny block.
        self.jit.drain();
        let mut irq = bus.interrupts(self.hart);
        self.irq_dirty = false;
        let mut since_refresh = 0u32;
        while executed < limit {
            if self.irq_dirty || since_refresh >= 32 {
                irq = bus.interrupts(self.hart);
                self.irq_dirty = false;
                since_refresh = 0;
            }
            let count = self.execute_block(bus, limit - executed, irq)?;
            if count == 0 {
                break;
            }
            executed += count;
            since_refresh += 1;
            if bus.should_stop() {
                break;
            }
        }
        Ok(executed)
    }

    /// Execute one basic block, or a single trapping instruction.
    ///
    /// Returns the number of instructions retired (including a faulting one).
    #[inline(always)]
    fn execute_block<W: Write + Send>(
        &mut self,
        bus: &Bus<W>,
        limit: u64,
        irq: u64,
    ) -> Result<u64, UnhandledTrap> {
        if limit == 0 {
            return Ok(0);
        }
        if irq != 0 {
            // A WFI wakes on any pending line, even when it is masked.
            self.idle = false;
        }
        if let Some(trap) = self.pending_interrupt(irq) {
            self.advance_cycle();
            self.take_trap(trap)?;
            return Ok(1);
        }

        let pc = self.pc;
        let phys = match self.translate(&bus.ram, pc, Access::Fetch) {
            Ok(phys) => phys,
            Err(_) => {
                self.slow_step(bus)?;
                return Ok(1);
            }
        };
        let block = match self.jit.lookup(pc, phys, &bus.ram) {
            Some(block) => block,
            None => {
                if let Some(page) = bus.ram.page_of(phys) {
                    let generation = bus.ram.page_generation(page).unwrap_or(0);
                    let Some(block) = self.compile_block(bus, pc, phys, page, generation) else {
                        self.slow_step(bus)?;
                        return Ok(1);
                    };
                    self.stat_compiles += 1;
                    let page_pc_base = pc & !PAGE_MASK;
                    let page_phys_base = phys & !PAGE_MASK;
                    let start = (phys & PAGE_MASK) as usize;
                    self.jit.insert(block);
                    self.jit.prefetch(
                        &bus.ram,
                        page,
                        generation,
                        page_phys_base,
                        page_pc_base,
                        start,
                    );
                } else {
                    let Some(bytes) = bus.code_page(phys & !PAGE_MASK) else {
                        self.slow_step(bus)?;
                        return Ok(1);
                    };
                    let Some(block) = decode_block(&bytes, pc, phys, FLASH_PAGE, 0) else {
                        self.slow_step(bus)?;
                        return Ok(1);
                    };
                    self.stat_compiles += 1;
                    self.jit.insert(block);
                }
                match self.jit.lookup(pc, phys, &bus.ram) {
                    Some(block) => block,
                    None => {
                        self.slow_step(bus)?;
                        return Ok(1);
                    }
                }
            }
        };

        let mut count = 0u64;
        let mut fault = None;
        for op in &block.ops {
            if count >= limit {
                break;
            }
            match self.execute_fast(bus, op) {
                Ok(ended) => {
                    count += 1;
                    if ended {
                        break;
                    }
                }
                Err(trap) => {
                    fault = Some(trap);
                    count += 1;
                    break;
                }
            }
            // A store may have patched the code page this block came from. Stop
            // so the next lookup re-translates the modified instructions.
            if matches!(op.kind, Kind::Store(_))
                && block.page != FLASH_PAGE
                && bus.ram.page_generation(block.page) != Some(block.generation)
            {
                break;
            }
        }

        // No CSR instruction can appear inside a fast block, so the counters can
        // be updated once per block instead of once per retired instruction.
        if count != 0 {
            self.stat_blocks += 1;
            self.stat_ops += count;
            self.retire_many(count);
        }

        if let Some(trap) = fault {
            if crate::diag::ipi_trace()
                && matches!(trap.cause(), 8 | 9 | 11)
                && self.registers[17] == 0x48_53_4d
            {
                eprintln!(
                    "[ecall] h{} HSM fn={:#x} a0={:#x} pc={:#x} t={:.3}s",
                    self.hart,
                    self.registers[16],
                    self.registers[10],
                    self.pc,
                    bus.guest_seconds()
                );
            }
            self.take_trap(trap)?;
            return Ok(count.max(1));
        }
        if count == 0 {
            self.slow_step(bus)?;
            return Ok(1);
        }
        Ok(count)
    }

    fn compile_block<W: Write + Send>(
        &mut self,
        bus: &Bus<W>,
        pc: u64,
        phys: u64,
        page: usize,
        generation: u32,
    ) -> Option<Block> {
        let page_phys_base = phys & !PAGE_MASK;
        // Copy the page before decoding so another hart writing guest memory
        // cannot mutate the bytes underneath the decoder.
        let bytes = bus.ram.slice(page_phys_base, PAGE_SIZE)?.to_vec();
        decode_block(&bytes, pc, phys, page, generation)
    }

    #[inline(always)]
    fn execute_fast<W: Write + Send>(
        &mut self,
        bus: &Bus<W>,
        op: &FastOp,
    ) -> Result<bool, Trap> {
        let left = self.registers[op.rs1 as usize];
        let right = self.registers[op.rs2 as usize];
        let rd = op.rd as usize;
        match op.kind {
            Kind::Lui => {
                if rd != 0 {
                    self.registers[rd] = op.imm as u64;
                }
            }
            Kind::Auipc => {
                if rd != 0 {
                    self.registers[rd] = op.pc.wrapping_add(op.imm as u64);
                }
            }
            Kind::Jal => {
                if rd != 0 {
                    self.registers[rd] = op.pc.wrapping_add(u64::from(op.len));
                }
                self.pc = op.target;
                return Ok(true);
            }
            Kind::Jalr => {
                let target = left.wrapping_add(op.imm as u64) & !1;
                if rd != 0 {
                    self.registers[rd] = op.pc.wrapping_add(u64::from(op.len));
                }
                self.pc = target;
                return Ok(true);
            }
            Kind::Branch(funct) => {
                if branch_taken(funct, left, right) {
                    self.pc = op.target;
                    return Ok(true);
                }
            }
            Kind::Load(funct) => {
                let address = left.wrapping_add(op.imm as u64);
                let width = load_width(funct);
                let value = self.load(bus, address, width)?;
                let value = if funct < 4 {
                    signed(value, (width.bytes() * 8) as u32)
                } else {
                    value
                };
                if rd != 0 {
                    self.registers[rd] = value;
                }
            }
            Kind::Store(funct) => {
                let address = left.wrapping_add(op.imm as u64);
                self.store(bus, address, store_width(funct), right)?;
            }
            Kind::AluImm(funct) => {
                let value = super::alu_immediate(u32::from(funct), op.word >> 20, left)
                    .ok_or_else(|| Trap::illegal(op.word))?;
                if rd != 0 {
                    self.registers[rd] = value;
                }
            }
            Kind::WordImm(funct) => {
                let value = super::word_immediate(u32::from(funct), op.word >> 20, left as u32)
                    .ok_or_else(|| Trap::illegal(op.word))?;
                if rd != 0 {
                    self.registers[rd] = value;
                }
            }
            Kind::Alu(funct, high) => {
                let value = super::alu(u32::from(funct), u32::from(high), left, right)
                    .ok_or_else(|| Trap::illegal(op.word))?;
                if rd != 0 {
                    self.registers[rd] = value;
                }
            }
            Kind::WordAlu(funct, high) => {
                let value = super::word_alu(u32::from(funct), u32::from(high), left as u32, right as u32)
                    .ok_or_else(|| Trap::illegal(op.word))?;
                if rd != 0 {
                    self.registers[rd] = value;
                }
            }
            Kind::AddUw => {
                if rd != 0 {
                    self.registers[rd] = u64::from(left as u32).wrapping_add(right);
                }
            }
            Kind::ShAddUw(shift) => {
                if rd != 0 {
                    self.registers[rd] =
                        (u64::from(left as u32) << shift).wrapping_add(right);
                }
            }
            Kind::ZextH => {
                if rd != 0 {
                    self.registers[rd] = left & 0xffff;
                }
            }
            Kind::Fence => {
                // RISC-V `fence` must provide StoreLoad ordering, which x86 TSO
                // does not give for free. A seq-cst fence emits the needed
                // barrier and stops the host compiler from moving guest loads
                // and stores across it; without it SMP spinlocks/RCU can
                // livelock because a hart never observes a peer's flag.
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.pc = op.pc.wrapping_add(u64::from(op.len));
        Ok(false)
    }
}

#[inline]
fn branch_taken(funct: u8, left: u64, right: u64) -> bool {
    match funct {
        0 => left == right,
        1 => left != right,
        4 => (left as i64) < (right as i64),
        5 => (left as i64) >= (right as i64),
        6 => left < right,
        _ => left >= right,
    }
}

#[inline]
fn load_width(funct: u8) -> crate::memory::Width {
    match funct {
        0 | 4 => crate::memory::Width::Byte,
        1 | 5 => crate::memory::Width::Half,
        2 | 6 => crate::memory::Width::Word,
        _ => crate::memory::Width::Double,
    }
}

#[inline]
fn store_width(funct: u8) -> crate::memory::Width {
    match funct {
        0 => crate::memory::Width::Byte,
        1 => crate::memory::Width::Half,
        2 => crate::memory::Width::Word,
        _ => crate::memory::Width::Double,
    }
}
