use std::io::Write;

use crate::board::Bus;

use super::encoding::bits;
use super::fp::{FCSR, FFLAGS, FFLAGS_MASK, FRM};
use super::mmu::SV39;
use super::{Cpu, UnhandledTrap};

const SSTATUS: usize = 0x100;
const SIE: usize = 0x104;
const STVEC: usize = 0x105;
const SCOUNTEREN: usize = 0x106;
const SSCRATCH: usize = 0x140;
const SEPC: usize = 0x141;
const SCAUSE: usize = 0x142;
const STVAL: usize = 0x143;
const SIP: usize = 0x144;
pub(super) const SATP: usize = 0x180;
pub(super) const MSTATUS: usize = 0x300;
const MISA: usize = 0x301;
const MEDELEG: usize = 0x302;
const MIDELEG: usize = 0x303;
pub(super) const MIE: usize = 0x304;
const MTVEC: usize = 0x305;
const MCOUNTEREN: usize = 0x306;
pub(super) const MENVCFG: usize = 0x30a;
pub(super) const ENVCFG_ADUE: u64 = 1 << 61;
const MCOUNTINHIBIT: usize = 0x320;
const MSCRATCH: usize = 0x340;
const MEPC: usize = 0x341;
const MCAUSE: usize = 0x342;
const MTVAL: usize = 0x343;
const MIP: usize = 0x344;
const MCYCLE: usize = 0xb00;
const MINSTRET: usize = 0xb02;

const STATUS_SIE: u64 = 1 << 1;
const STATUS_MIE: u64 = 1 << 3;
const STATUS_SPIE: u64 = 1 << 5;
const STATUS_MPIE: u64 = 1 << 7;
const STATUS_SPP: u64 = 1 << 8;
pub(super) const STATUS_MPP: u64 = 3 << 11;
pub(super) const STATUS_FS: u64 = 3 << 13;
pub(super) const STATUS_MPRV: u64 = 1 << 17;
pub(super) const STATUS_SUM: u64 = 1 << 18;
pub(super) const STATUS_MXR: u64 = 1 << 19;
const STATUS_TVM: u64 = 1 << 20;
const STATUS_TW: u64 = 1 << 21;
const STATUS_TSR: u64 = 1 << 22;
const SSTATUS_MASK: u64 =
    STATUS_SIE | STATUS_SPIE | STATUS_SPP | STATUS_FS | STATUS_SUM | STATUS_MXR;
const MSTATUS_MASK: u64 = SSTATUS_MASK
    | STATUS_MIE
    | STATUS_MPIE
    | STATUS_MPP
    | STATUS_MPRV
    | STATUS_TVM
    | STATUS_TW
    | STATUS_TSR;
const STATUS_UXL_64: u64 = 2 << 32;
const STATUS_SXL_64: u64 = 2 << 34;
const STATUS_SD: u64 = 1 << 63;

const SUPERVISOR_IRQS: u64 = (1 << 1) | (1 << 5) | (1 << 9);
const MACHINE_IRQS: u64 = (1 << 3) | (1 << 7) | (1 << 11);
const INTERRUPT: u64 = 1 << 63;
const IMPLEMENTED_ISA: u64 = (2 << 62)
    | 1
    | (1 << 1)
    | (1 << 2)
    | (1 << 3)
    | (1 << 5)
    | (1 << 8)
    | (1 << 12)
    | (1 << 18)
    | (1 << 20);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(super) enum Privilege {
    User = 0,
    Supervisor = 1,
    Machine = 3,
}

impl Privilege {
    pub(super) fn saved(bits: u64) -> Self {
        match bits {
            1 => Self::Supervisor,
            3 => Self::Machine,
            _ => Self::User,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Trap {
    cause: u64,
    value: u64,
}

impl Trap {
    pub(super) fn new(cause: u64, value: u64) -> Self {
        Self { cause, value }
    }

    pub(super) fn illegal(instruction: u32) -> Self {
        Self::new(2, u64::from(instruction))
    }

    pub(super) fn cause(&self) -> u64 {
        self.cause
    }
}

impl Cpu {
    pub(super) fn advance_cycle(&mut self) {
        if self.csrs[MCOUNTINHIBIT] & 1 == 0 {
            self.csrs[MCYCLE] = self.csrs[MCYCLE].wrapping_add(1);
        }
    }

    pub(super) fn retire(&mut self, instruction: u32) {
        let funct = bits(instruction, 12, 3);
        let wrote_minstret = instruction & 0x7f == 0x73
            && instruction >> 20 == MINSTRET as u32
            && (matches!(funct, 1 | 5) || bits(instruction, 15, 5) != 0);
        if self.csrs[MCOUNTINHIBIT] & 4 == 0 && !wrote_minstret {
            self.csrs[MINSTRET] = self.csrs[MINSTRET].wrapping_add(1);
        }
    }

    /// Account for a translated block. Fast blocks cannot contain CSR writes,
    /// so both counters can be updated in one step.
    pub(super) fn retire_many(&mut self, count: u64) {
        if self.csrs[MCOUNTINHIBIT] & 1 == 0 {
            self.csrs[MCYCLE] = self.csrs[MCYCLE].wrapping_add(count);
        }
        if self.csrs[MCOUNTINHIBIT] & 4 == 0 {
            self.csrs[MINSTRET] = self.csrs[MINSTRET].wrapping_add(count);
        }
    }

    pub(super) fn pending_interrupt(&self, bus_irq: u64) -> Option<Trap> {
        let active = (self.csrs[MIP] | bus_irq) & self.csrs[MIE];
        if active == 0 {
            return None;
        }
        for cause in [11, 3, 7, 9, 1, 5] {
            let bit = 1 << cause;
            if active & bit == 0 {
                continue;
            }
            let delegated = self.csrs[MIDELEG] & bit != 0;
            let (target, status) = if delegated {
                (Privilege::Supervisor, STATUS_SIE)
            } else {
                (Privilege::Machine, STATUS_MIE)
            };
            if self.privilege < target
                || (self.privilege == target && self.csrs[MSTATUS] & status != 0)
            {
                return Some(Trap::new(INTERRUPT | cause, 0));
            }
        }
        None
    }

    pub(super) fn take_trap(&mut self, trap: Trap) -> Result<(), UnhandledTrap> {
        self.irq_dirty = true;
        let cause = trap.cause & !INTERRUPT;
        let is_interrupt = trap.cause & INTERRUPT != 0;
        if !is_interrupt
            && crate::diag::ipi_trace()
            && matches!(cause, 8 | 9 | 11)
            && (self.registers[17] == 0x48_53_4d || self.registers[17] == 0)
        {
            eprintln!(
                "[ecall] h{} cause={} a7={:#x} a6={:#x} a0={:#x} pc={:#x}",
                self.hart, cause, self.registers[17], self.registers[16],
                self.registers[10], self.pc
            );
        }
        let delegation = if is_interrupt { MIDELEG } else { MEDELEG };
        let delegated =
            self.privilege != Privilege::Machine && self.csrs[delegation] & (1 << cause) != 0;
        let (epc, cause_csr, tval, vector, target) = if delegated {
            let enabled = self.csrs[MSTATUS] & STATUS_SIE != 0;
            self.csrs[MSTATUS] &= !(STATUS_SPP | STATUS_SPIE | STATUS_SIE);
            self.csrs[MSTATUS] |= u64::from(self.privilege == Privilege::Supervisor) << 8;
            self.csrs[MSTATUS] |= u64::from(enabled) << 5;
            (SEPC, SCAUSE, STVAL, STVEC, Privilege::Supervisor)
        } else {
            let enabled = self.csrs[MSTATUS] & STATUS_MIE != 0;
            self.csrs[MSTATUS] &= !(STATUS_MPP | STATUS_MPIE | STATUS_MIE);
            self.csrs[MSTATUS] |= (self.privilege as u64) << 11;
            self.csrs[MSTATUS] |= u64::from(enabled) << 7;
            (MEPC, MCAUSE, MTVAL, MTVEC, Privilege::Machine)
        };

        self.csrs[epc] = self.pc & !1;
        self.csrs[cause_csr] = trap.cause;
        self.csrs[tval] = trap.value;
        self.privilege = target;
        self.reservation = None;

        let base = self.csrs[vector] & !3;
        if base == 0 {
            return Err(UnhandledTrap {
                pc: self.pc,
                cause: trap.cause,
                value: trap.value,
            });
        }
        self.pc = if is_interrupt && self.csrs[vector] & 1 != 0 {
            base.wrapping_add(cause * 4)
        } else {
            base
        };
        Ok(())
    }

    pub(super) fn system(
        &mut self,
        bus: &Bus<impl Write + Send>,
        instruction: u32,
        next_pc: &mut u64,
    ) -> Result<Option<u64>, Trap> {
        let funct = bits(instruction, 12, 3);
        let illegal = Trap::illegal(instruction);
        if funct != 0 {
            let csr = (instruction >> 20) as usize;
            let rs = bits(instruction, 15, 5) as usize;
            let value = if funct >= 5 {
                rs as u64
            } else {
                self.registers[rs]
            };
            let replace = matches!(funct, 1 | 5);
            let write = replace || rs != 0;
            if !matches!(funct, 1..=3 | 5..=7)
                || ((csr >> 8) & 3) > self.privilege as usize
                || (write && csr >> 10 == 3)
                || (csr == SATP && self.supervisor_restricted(STATUS_TVM))
            {
                return Err(illegal);
            }

            let value_before = if !replace || bits(instruction, 7, 5) != 0 {
                self.read_csr(bus, csr).ok_or(illegal)?
            } else {
                0
            };
            if write {
                // A CSR set/clear operation on mip only changes its software bits.
                let before = if csr == MIP {
                    self.csrs[MIP]
                } else {
                    value_before
                };
                let updated = match funct {
                    1 | 5 => value,
                    2 | 6 => before | value,
                    _ => before & !value,
                };
                self.write_csr(csr, updated).ok_or(illegal)?;
            }
            return Ok(Some(value_before));
        }

        match instruction {
            0x0000_0073 => {
                if std::env::var_os("MOERAIN_IPI_TRACE").is_some()
                    && self.registers[17] == 0x48_53_4d
                {
                    eprintln!(
                        "[ecall] h{} HSM fn={:#x} a0={:#x} a1={:#x} pc={:#x} t={:.3}s",
                        self.hart,
                        self.registers[16],
                        self.registers[10],
                        self.registers[11],
                        self.pc,
                        bus.guest_seconds()
                    );
                }
                return Err(Trap::new(8 + self.privilege as u64, 0));
            }
            0x0010_0073 => return Err(Trap::new(3, self.pc)),
            0x3020_0073 if self.privilege == Privilege::Machine => {
                self.privilege = Privilege::saved((self.csrs[MSTATUS] & STATUS_MPP) >> 11);
                let was_enabled = self.csrs[MSTATUS] & STATUS_MPIE != 0;
                self.csrs[MSTATUS] &= !(STATUS_MPP | STATUS_MIE);
                self.csrs[MSTATUS] |= STATUS_MPIE | (u64::from(was_enabled) << 3);
                if self.privilege != Privilege::Machine {
                    self.csrs[MSTATUS] &= !STATUS_MPRV;
                }
                *next_pc = self.csrs[MEPC];
            }
            0x1020_0073
                if self.privilege >= Privilege::Supervisor
                    && !self.supervisor_restricted(STATUS_TSR) =>
            {
                self.privilege = Privilege::saved((self.csrs[MSTATUS] & STATUS_SPP) >> 8);
                let was_enabled = self.csrs[MSTATUS] & STATUS_SPIE != 0;
                self.csrs[MSTATUS] &= !(STATUS_SPP | STATUS_SIE | STATUS_MPRV);
                self.csrs[MSTATUS] |= STATUS_SPIE | (u64::from(was_enabled) << 1);
                *next_pc = self.csrs[SEPC];
            }
            // Park the hart until an interrupt line becomes pending. The board
            // skips parked harts, so a waiting core is not busy-spun.
            0x1050_0073
                if self.privilege >= Privilege::Supervisor
                    && !self.supervisor_restricted(STATUS_TW) =>
            {
                self.idle = true
            }
            _ if instruction & 0xfe00_7fff == 0x1200_0073
                && self.privilege >= Privilege::Supervisor
                && !self.supervisor_restricted(STATUS_TVM) =>
            {
                self.flush_tlb()
            }
            _ => return Err(illegal),
        }
        Ok(None)
    }

    fn supervisor_restricted(&self, bit: u64) -> bool {
        self.privilege == Privilege::Supervisor && self.csrs[MSTATUS] & bit != 0
    }

    fn read_csr(&self, bus: &Bus<impl Write + Send>, csr: usize) -> Option<u64> {
        let value = match csr {
            MSTATUS => self.status() | STATUS_UXL_64 | STATUS_SXL_64,
            SSTATUS => (self.status() & (SSTATUS_MASK | STATUS_SD)) | STATUS_UXL_64,
            FFLAGS | FRM | FCSR if self.csrs[MSTATUS] & STATUS_FS != 0 => {
                let fcsr = self.csrs[FCSR];
                match csr {
                    FFLAGS => fcsr & FFLAGS_MASK,
                    FRM => fcsr >> 5,
                    _ => fcsr,
                }
            }
            MISA => IMPLEMENTED_ISA,
            MIP => self.csrs[MIP] | bus.interrupts(self.hart),
            SIP => (self.csrs[MIP] | bus.interrupts(self.hart)) & self.csrs[MIDELEG],
            SIE => self.csrs[MIE] & self.csrs[MIDELEG],
            0xc00..=0xc02 => {
                let bit = 1 << (csr - 0xc00);
                if (self.privilege < Privilege::Machine && self.csrs[MCOUNTEREN] & bit == 0)
                    || (self.privilege == Privilege::User && self.csrs[SCOUNTEREN] & bit == 0)
                {
                    return None;
                }
                match csr {
                    0xc00 => self.csrs[MCYCLE],
                    0xc01 => bus.time(),
                    _ => self.csrs[MINSTRET],
                }
            }
            // MHARTID must identify the hardware thread; OpenSBI and Linux use
            // it to index per-hart state.
            0xf14 => self.hart as u64,
            0x10a | 0xf11..=0xf13 | 0xf15 => 0,
            STVEC | SCOUNTEREN | SSCRATCH | SEPC | SCAUSE | STVAL | SATP | MEDELEG | MIDELEG
            | MIE | MTVEC | MCOUNTEREN | MENVCFG | MCOUNTINHIBIT | MSCRATCH | MEPC | MCAUSE
            | MTVAL | MCYCLE | MINSTRET => self.csrs[csr],
            _ => return None,
        };
        Some(value)
    }

    fn status(&self) -> u64 {
        let status = self.csrs[MSTATUS];
        status
            | if status & STATUS_FS == STATUS_FS {
                STATUS_SD
            } else {
                0
            }
    }

    fn write_csr(&mut self, csr: usize, value: u64) -> Option<()> {
        self.irq_dirty = true;
        match csr {
            MSTATUS => {
                let status = value & MSTATUS_MASK;
                let mode = Privilege::saved((status & STATUS_MPP) >> 11) as u64;
                self.csrs[MSTATUS] = (status & !STATUS_MPP) | (mode << 11);
            }
            SSTATUS => {
                self.csrs[MSTATUS] = (self.csrs[MSTATUS] & !SSTATUS_MASK) | (value & SSTATUS_MASK)
            }
            FFLAGS | FRM | FCSR if self.csrs[MSTATUS] & STATUS_FS != 0 => {
                let fcsr = self.csrs[FCSR];
                self.csrs[FCSR] = match csr {
                    FFLAGS => (fcsr & !FFLAGS_MASK) | (value & FFLAGS_MASK),
                    FRM => (fcsr & FFLAGS_MASK) | ((value & 7) << 5),
                    _ => value & 0xff,
                };
                self.csrs[MSTATUS] |= STATUS_FS;
            }
            MISA | 0x10a => {}
            SATP => {
                let updated = match value >> 60 {
                    0 => 0,
                    SV39 => value,
                    _ => self.csrs[SATP],
                };
                if self.csrs[SATP] != updated {
                    self.csrs[SATP] = updated;
                    self.flush_tlb();
                }
            }
            MENVCFG => {
                let updated = value & ENVCFG_ADUE;
                if self.csrs[MENVCFG] != updated {
                    self.csrs[MENVCFG] = updated;
                    self.flush_tlb();
                }
            }
            SIE => {
                let mask = self.csrs[MIDELEG];
                self.csrs[MIE] = (self.csrs[MIE] & !mask) | (value & mask);
            }
            SIP => {
                let mask = self.csrs[MIDELEG] & (1 << 1);
                self.csrs[MIP] = (self.csrs[MIP] & !mask) | (value & mask);
            }
            MIP => self.csrs[MIP] = value & SUPERVISOR_IRQS,
            MIE => self.csrs[MIE] = value & (SUPERVISOR_IRQS | MACHINE_IRQS),
            MIDELEG => self.csrs[MIDELEG] = value & SUPERVISOR_IRQS,
            MEDELEG => self.csrs[MEDELEG] = value & 0xb3ff,
            STVEC | MTVEC => self.csrs[csr] = (value & !3) | (value & 3).min(1),
            SEPC | MEPC => self.csrs[csr] = value & !1,
            SCOUNTEREN | MCOUNTEREN => self.csrs[csr] = value & 7,
            MCOUNTINHIBIT => self.csrs[csr] = value & 5,
            SSCRATCH | SCAUSE | STVAL | MSCRATCH | MCAUSE | MTVAL | MCYCLE | MINSTRET => {
                self.csrs[csr] = value;
            }
            _ => return None,
        }
        Some(())
    }
}
