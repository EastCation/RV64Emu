mod control;
pub(crate) mod encoding;
mod fp;
mod jit;
mod mmu;

use std::fmt;
use std::io::Write;

use crate::board::Bus;
use crate::memory::{Ram, Width};
use control::{Privilege, Trap};
use encoding::{bits, signed};
use mmu::{Access, PAGE_MASK, Tlb};

pub(crate) struct Cpu {
    pub(crate) registers: [u64; 32],
    pub(crate) pc: u64,
    /// Hardware thread id, as reported to the guest through a0 and the device tree.
    pub(crate) hart: usize,
    privilege: Privilege,
    csrs: [u64; 4096],
    floating: [u64; 32],
    tlb: Tlb,
    /// Load reservation for LR/SC: physical address, width and the value that
    /// LR observed (SC becomes a host compare-exchange on that value).
    reservation: Option<(u64, Width, u64)>,
    jit: jit::Jit,
    /// Set after a WFI and cleared when an interrupt line becomes pending. The
    /// board uses it to park idle harts instead of spinning on the wait loop.
    idle: bool,
    /// Interrupt inputs must be re-read from the bus after a CSR write or trap.
    pub(super) irq_dirty: bool,
    pub(crate) stat_slow: u64,
    pub(crate) stat_blocks: u64,
    pub(crate) stat_ops: u64,
    pub(crate) stat_compiles: u64,
    pub(crate) stat_tlb_miss: u64,
    pub(crate) slow_opcode: [u64; 128],
}

#[derive(Debug)]
pub(crate) struct UnhandledTrap {
    pub(crate) pc: u64,
    pub(crate) cause: u64,
    pub(crate) value: u64,
}

impl fmt::Display for UnhandledTrap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "guest trap {:#x} at PC {:#x}, tval={:#x}; no trap vector installed",
            self.cause, self.pc, self.value
        )
    }
}

impl std::error::Error for UnhandledTrap {}

impl Cpu {
    pub(crate) fn set_hart(&mut self, hart: usize) {
        self.hart = hart;
    }

    pub(crate) fn new(entry: u64) -> Self {
        Self {
            registers: [0; 32],
            pc: entry,
            hart: 0,
            privilege: Privilege::Machine,
            csrs: [0; 4096],
            floating: [0; 32],
            tlb: Tlb::default(),
            reservation: None,
            jit: jit::Jit::default(),
            idle: false,
            irq_dirty: true,
            stat_slow: 0,
            stat_blocks: 0,
            stat_ops: 0,
            stat_compiles: 0,
            stat_tlb_miss: 0,
            slow_opcode: [0; 128],
        }
    }

    pub(crate) fn idle(&self) -> bool {
        self.idle
    }

    /// Compact hart state for the stall diagnostics: program counter,
    /// privilege, `satp`, `mie` and whether the hart sits in WFI.
    pub(crate) fn snapshot(&self) -> (u64, u64, u64, u64, bool) {
        (
            self.pc,
            self.privilege as u64,
            self.csrs[control::SATP],
            self.csrs[control::MIE],
            self.idle,
        )
    }

    pub(crate) fn step(&mut self, bus: &Bus<impl Write + Send>) -> Result<(), UnhandledTrap> {
        self.advance_cycle();
        let irq = bus.interrupts(self.hart);
        if irq != 0 {
            self.idle = false;
        }
        if let Some(trap) = self.pending_interrupt(irq) {
            return self.take_trap(trap);
        }

        match self.fetch(bus) {
            Ok((instruction, original, len)) => {
                self.slow_opcode[(instruction & 0x7f) as usize] += 1;
                match self.execute(bus, instruction, original, len) {
                    Ok(()) => {
                        self.retire(instruction);
                        Ok(())
                    }
                    Err(trap) => self.take_trap(trap),
                }
            }
            Err(trap) => self.take_trap(trap),
        }
    }

    fn fetch(&mut self, bus: &Bus<impl Write + Send>) -> Result<(u32, u32, u64), Trap> {
        if !Width::Half.aligned(self.pc) {
            return Err(Trap::new(0, self.pc));
        }

        let access = Access::Fetch;
        let physical = self.translate(&bus.ram, self.pc, access)?;
        let high_address = self.pc.wrapping_add(2);
        let same_page = high_address & PAGE_MASK != 0;
        // In RAM, read both halves at once if the instruction cannot cross a
        // page boundary. A compressed instruction never needs the second page.
        let word = if same_page {
            bus.ram.read(physical, Width::Word)
        } else {
            None
        };
        let low = match word {
            Some(word) => word as u16,
            None => bus
                .fetch_half(physical)
                .ok_or_else(|| access.access_fault(self.pc))?,
        };
        if low & 3 != 3 {
            let expanded = encoding::expand(low).ok_or(Trap::illegal(u32::from(low)))?;
            return Ok((expanded, u32::from(low), 2));
        }

        if let Some(word) = word {
            return Ok((word as u32, word as u32, 4));
        }
        let physical_high = if same_page {
            physical + 2
        } else {
            self.translate(&bus.ram, high_address, access)?
        };
        let high = bus
            .fetch_half(physical_high)
            .ok_or_else(|| access.access_fault(high_address))?;
        let instruction = u32::from(high) << 16 | u32::from(low);
        Ok((instruction, instruction, 4))
    }

    fn execute(
        &mut self,
        bus: &Bus<impl Write + Send>,
        instruction: u32,
        original: u32,
        len: u64,
    ) -> Result<(), Trap> {
        let opcode = instruction & 0x7f;
        let rd = bits(instruction, 7, 5) as usize;
        let funct = bits(instruction, 12, 3);
        let left = self.registers[bits(instruction, 15, 5) as usize];
        let rs2 = bits(instruction, 20, 5) as usize;
        let right = self.registers[rs2];
        let high = instruction >> 25;
        let immediate = signed(u64::from(instruction >> 20), 12);
        let illegal = Trap::illegal(original);
        let mut next_pc = self.pc.wrapping_add(len);

        let result = match opcode {
            0x37 => Some(signed(u64::from(instruction & 0xffff_f000), 32)),
            0x17 => Some(
                self.pc
                    .wrapping_add(signed(u64::from(instruction & 0xffff_f000), 32)),
            ),
            0x6f => {
                let offset = bits(instruction, 31, 1) << 20
                    | bits(instruction, 12, 8) << 12
                    | bits(instruction, 20, 1) << 11
                    | bits(instruction, 21, 10) << 1;
                let link = next_pc;
                next_pc = self.pc.wrapping_add(signed(u64::from(offset), 21));
                Some(link)
            }
            0x67 if funct == 0 => {
                let link = next_pc;
                next_pc = left.wrapping_add(immediate) & !1;
                Some(link)
            }
            0x63 => {
                let branch = match funct {
                    0 => left == right,
                    1 => left != right,
                    4 => (left as i64) < (right as i64),
                    5 => (left as i64) >= (right as i64),
                    6 => left < right,
                    7 => left >= right,
                    _ => return Err(illegal),
                };
                if branch {
                    let offset = bits(instruction, 31, 1) << 12
                        | bits(instruction, 7, 1) << 11
                        | bits(instruction, 25, 6) << 5
                        | bits(instruction, 8, 4) << 1;
                    next_pc = self.pc.wrapping_add(signed(u64::from(offset), 13));
                }
                None
            }
            0x03 => {
                let width = match funct {
                    0 | 4 => Width::Byte,
                    1 | 5 => Width::Half,
                    2 | 6 => Width::Word,
                    3 => Width::Double,
                    _ => return Err(illegal),
                };
                let address = left.wrapping_add(immediate);
                let value = self.load(bus, address, width)?;
                if funct < 4 {
                    Some(signed(value, (width.bytes() * 8) as u32))
                } else {
                    Some(value)
                }
            }
            0x23 => {
                let width = match funct {
                    0 => Width::Byte,
                    1 => Width::Half,
                    2 => Width::Word,
                    3 => Width::Double,
                    _ => return Err(illegal),
                };
                let offset = bits(instruction, 25, 7) << 5 | bits(instruction, 7, 5);
                let address = left.wrapping_add(signed(u64::from(offset), 12));
                self.store(bus, address, width, right)?;
                None
            }
            0x07 | 0x27 => {
                self.floating_memory(bus, instruction, illegal)?;
                None
            }
            0x13 => Some(alu_immediate(funct, instruction >> 20, left).ok_or(illegal)?),
            0x1b => Some(word_immediate(funct, instruction >> 20, left as u32).ok_or(illegal)?),
            0x33 => Some(alu(funct, high, left, right).ok_or(illegal)?),
            0x3b if high == 0x04 && funct == 0 => Some(u64::from(left as u32).wrapping_add(right)),
            0x3b if high == 0x10 && matches!(funct, 2 | 4 | 6) => {
                Some((u64::from(left as u32) << (funct / 2)).wrapping_add(right))
            }
            0x3b if high == 0x04 && funct == 4 && rs2 == 0 => Some(left & 0xffff),
            0x3b => Some(word_alu(funct, high, left as u32, right as u32).ok_or(illegal)?),
            0x2f => Some(self.atomic(bus, instruction, left, right)?),
            0x43 | 0x47 | 0x4b | 0x4f | 0x53 => self.floating_op(instruction, illegal)?,
            // Devices complete synchronously and the interpreter has no instruction cache.
            0x0f if funct <= 1 => None,
            0x73 => self.system(bus, instruction, &mut next_pc)?,
            _ => return Err(illegal),
        };

        if let Some(value) = result.filter(|_| rd != 0) {
            self.registers[rd] = value;
        }
        self.pc = next_pc;
        Ok(())
    }

    fn load(&mut self, bus: &Bus<impl Write + Send>, address: u64, width: Width) -> Result<u64, Trap> {
        let access = Access::Load;
        if !width.aligned(address) {
            let size = width.bytes();
            let (first, split, second) = self.unaligned_ram(&bus.ram, address, size, access)?;
            let mut value = [0; 8];
            value[..split].copy_from_slice(bus.ram.slice(first, split).unwrap());
            if let Some(second) = second {
                value[split..size].copy_from_slice(bus.ram.slice(second, size - split).unwrap());
            }
            return Ok(u64::from_le_bytes(value));
        }
        let physical = self.translate(&bus.ram, address, access)?;
        bus.read(physical, width)
            .ok_or_else(|| access.access_fault(address))
    }

    fn store(
        &mut self,
        bus: &Bus<impl Write + Send>,
        address: u64,
        width: Width,
        value: u64,
    ) -> Result<(), Trap> {
        let access = Access::Store;
        if width.aligned(address) {
            let physical = self.translate(&bus.ram, address, access)?;
            bus.write(physical, width, value)
                .ok_or_else(|| access.access_fault(address))?;
        } else {
            let size = width.bytes();
            let (first, split, second) = self.unaligned_ram(&bus.ram, address, size, access)?;
            let bytes = value.to_le_bytes();
            bus.ram
                .slice_mut(first, split)
                .unwrap()
                .copy_from_slice(&bytes[..split]);
            if let Some(second) = second {
                bus.ram
                    .slice_mut(second, size - split)
                    .unwrap()
                    .copy_from_slice(&bytes[split..size]);
            }
        }
        self.reservation = None;
        Ok(())
    }

    fn unaligned_ram(
        &mut self,
        ram: &Ram,
        address: u64,
        size: usize,
        access: Access,
    ) -> Result<(u64, usize, Option<u64>), Trap> {
        let misaligned = Trap::new(if access == Access::Load { 4 } else { 6 }, address);
        let split = size.min((PAGE_MASK + 1 - (address & PAGE_MASK)) as usize);
        let first = self.translate(ram, address, access)?;
        ram.slice(first, split).ok_or(misaligned)?;
        let second = if split < size {
            let physical = self.translate(ram, address.wrapping_add(split as u64), access)?;
            ram.slice(physical, size - split).ok_or(misaligned)?;
            Some(physical)
        } else {
            None
        };
        Ok((first, split, second))
    }

    fn atomic(
        &mut self,
        bus: &Bus<impl Write + Send>,
        instruction: u32,
        address: u64,
        operand: u64,
    ) -> Result<u64, Trap> {
        let width = match bits(instruction, 12, 3) {
            2 => Width::Word,
            3 => Width::Double,
            _ => return Err(Trap::illegal(instruction)),
        };
        let operation = instruction >> 27;
        let is_load = operation == 2;
        if !matches!(operation, 0..=4 | 8 | 12 | 16 | 20 | 24 | 28)
            || (is_load && bits(instruction, 20, 5) != 0)
        {
            return Err(Trap::illegal(instruction));
        }
        if !width.aligned(address) {
            return Err(Trap::new(if is_load { 4 } else { 6 }, address));
        }
        let access = if is_load { Access::Load } else { Access::Store };
        let physical = self.translate(&bus.ram, address, access)?;
        let fault = access.access_fault(address);
        let width_bits = (width.bytes() * 8) as u32;

        if is_load {
            // LR: the observed value is also the expected value for a later SC,
            // which makes SC a host-level compare-exchange.
            let previous = bus.ram.atomic_load(physical, width).ok_or(fault)?;
            self.reservation = Some((physical, width, previous));
            return Ok(signed(previous, width_bits));
        }

        if operation == 3 {
            let Some((reserved, reserved_width, expected)) = self.reservation.take() else {
                return Ok(1);
            };
            if reserved != physical || reserved_width != width {
                return Ok(1);
            }
            let Some((_, stored)) = bus.ram.atomic_sc(physical, width, expected, operand) else {
                return Ok(1);
            };
            return Ok(u64::from(!stored));
        }

        // AMO: a true host atomic read-modify-write. A plain release store from
        // another hart can no longer interleave inside the read and the write.
        let previous = bus.ram.atomic_rmw(physical, width, operation, operand).ok_or(fault)?;
        Ok(signed(previous, width_bits))
    }
}

fn alu_immediate(funct: u32, encoded: u32, left: u64) -> Option<u64> {
    let immediate = signed(u64::from(encoded), 12);
    let shift = encoded & 63;
    let value = match funct {
        0 => left.wrapping_add(immediate),
        1 => match encoded {
            0x600 => u64::from(left.leading_zeros()),
            0x601 => u64::from(left.trailing_zeros()),
            0x602 => u64::from(left.count_ones()),
            0x604 => signed(left, 8),
            0x605 => signed(left, 16),
            _ => match encoded >> 6 {
                0 => left << shift,
                0x0a => left | (1 << shift),
                0x12 => left & !(1 << shift),
                0x1a => left ^ (1 << shift),
                _ => return None,
            },
        },
        2 => u64::from((left as i64) < (immediate as i64)),
        3 => u64::from(left < immediate),
        4 => left ^ immediate,
        5 => match encoded {
            0x287 => u64::from_le_bytes(
                left.to_le_bytes()
                    .map(|byte| if byte == 0 { 0 } else { 0xff }),
            ),
            0x6b8 => left.swap_bytes(),
            _ => match encoded >> 6 {
                0 => left >> shift,
                0x10 => ((left as i64) >> shift) as u64,
                0x12 => (left >> shift) & 1,
                0x18 => left.rotate_right(shift),
                _ => return None,
            },
        },
        6 => left | immediate,
        7 => left & immediate,
        _ => return None,
    };
    Some(value)
}

fn word_immediate(funct: u32, encoded: u32, left: u32) -> Option<u64> {
    let shift = encoded & 31;
    let value = match (funct, encoded >> 5) {
        (0, _) => left.wrapping_add(signed(u64::from(encoded), 12) as u32),
        (1, 0) => left << shift,
        (1, 4 | 5) => return Some(u64::from(left) << (encoded & 63)),
        (1, 0x30) => match encoded {
            0x600 => left.leading_zeros(),
            0x601 => left.trailing_zeros(),
            0x602 => left.count_ones(),
            _ => return None,
        },
        (5, 0) => left >> shift,
        (5, 0x20) => ((left as i32) >> shift) as u32,
        (5, 0x30) => left.rotate_right(shift),
        _ => return None,
    };
    Some(signed(u64::from(value), 32))
}

fn alu(funct: u32, high: u32, left: u64, right: u64) -> Option<u64> {
    let value = match (high, funct) {
        (0, 0) => left.wrapping_add(right),
        (0x20, 0) => left.wrapping_sub(right),
        (0, 1) => left << (right & 63),
        (0, 2) => u64::from((left as i64) < (right as i64)),
        (0, 3) => u64::from(left < right),
        (0, 4) => left ^ right,
        (0, 5) => left >> (right & 63),
        (0x20, 5) => ((left as i64) >> (right & 63)) as u64,
        (0, 6) => left | right,
        (0, 7) => left & right,
        (0x20, 4) => !(left ^ right),
        (0x20, 6) => left | !right,
        (0x20, 7) => left & !right,
        (0x05, 4) => (left as i64).min(right as i64) as u64,
        (0x05, 5) => left.min(right),
        (0x05, 6) => (left as i64).max(right as i64) as u64,
        (0x05, 7) => left.max(right),
        (0x10, 2 | 4 | 6) => (left << (funct / 2)).wrapping_add(right),
        (0x14, 1) => left | (1 << (right & 63)),
        (0x24, 1) => left & !(1 << (right & 63)),
        (0x24, 5) => (left >> (right & 63)) & 1,
        (0x30, 1) => left.rotate_left(right as u32),
        (0x30, 5) => left.rotate_right(right as u32),
        (0x34, 1) => left ^ (1 << (right & 63)),
        (1, 0) => left.wrapping_mul(right),
        (1, 1) => ((i128::from(left as i64) * i128::from(right as i64)) >> 64) as u64,
        (1, 2) => ((i128::from(left as i64) * i128::from(right)) >> 64) as u64,
        (1, 3) => ((u128::from(left) * u128::from(right)) >> 64) as u64,
        (1, 4 | 5) if right == 0 => u64::MAX,
        (1, 6 | 7) if right == 0 => left,
        (1, 4) => (left as i64).wrapping_div(right as i64) as u64,
        (1, 5) => left / right,
        (1, 6) => (left as i64).wrapping_rem(right as i64) as u64,
        (1, 7) => left % right,
        _ => return None,
    };
    Some(value)
}

fn word_alu(funct: u32, high: u32, left: u32, right: u32) -> Option<u64> {
    let value = match (high, funct) {
        (0, 0) => left.wrapping_add(right),
        (0x20, 0) => left.wrapping_sub(right),
        (0, 1) => left << (right & 31),
        (0, 5) => left >> (right & 31),
        (0x20, 5) => ((left as i32) >> (right & 31)) as u32,
        (0x30, 1) => left.rotate_left(right),
        (0x30, 5) => left.rotate_right(right),
        (1, 0) => left.wrapping_mul(right),
        (1, 4 | 5) if right == 0 => u32::MAX,
        (1, 6 | 7) if right == 0 => left,
        (1, 4) => (left as i32).wrapping_div(right as i32) as u32,
        (1, 5) => left / right,
        (1, 6) => (left as i32).wrapping_rem(right as i32) as u32,
        (1, 7) => left % right,
        _ => return None,
    };
    Some(signed(u64::from(value), 32))
}
