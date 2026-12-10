use crate::memory::{Ram, Width};

use super::Cpu;
use super::control::{
    ENVCFG_ADUE, MENVCFG, MSTATUS, Privilege, SATP, STATUS_MPP, STATUS_MPRV, STATUS_MXR,
    STATUS_SUM, Trap,
};
use super::encoding::signed;

pub(super) const SV39: u64 = 8;
const PPN_MASK: u64 = (1 << 44) - 1;
const PAGE_SHIFT: u32 = 12;
pub(super) const PAGE_MASK: u64 = (1 << PAGE_SHIFT) - 1;
const TLB_ENTRIES: usize = 1024;

const VALID: u64 = 1 << 0;
const READ: u64 = 1 << 1;
const WRITE: u64 = 1 << 2;
const EXECUTE: u64 = 1 << 3;
const USER: u64 = 1 << 4;
const ACCESSED: u64 = 1 << 6;
const DIRTY: u64 = 1 << 7;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(super) enum Access {
    Fetch,
    Load,
    Store,
}

impl Access {
    pub(super) fn access_fault(self, address: u64) -> Trap {
        let cause = match self {
            Self::Fetch => 1,
            Self::Load => 5,
            Self::Store => 7,
        };
        Trap::new(cause, address)
    }

    fn page_fault(self, address: u64) -> Trap {
        let cause = match self {
            Self::Fetch => 12,
            Self::Load => 13,
            Self::Store => 15,
        };
        Trap::new(cause, address)
    }

    fn required_bits(self) -> u64 {
        ACCESSED | if self == Self::Store { DIRTY } else { 0 }
    }
}

#[derive(Clone, Copy)]
struct TlbEntry {
    tag: u64,
    physical_page: u64,
}

pub(super) struct Tlb([[TlbEntry; TLB_ENTRIES]; 3]);

impl Default for Tlb {
    fn default() -> Self {
        let invalid = TlbEntry {
            tag: u64::MAX,
            physical_page: 0,
        };
        Self([[invalid; TLB_ENTRIES]; 3])
    }
}

impl Cpu {
    #[inline]
    pub(super) fn translate(
        &mut self,
        ram: &Ram,
        address: u64,
        access: Access,
    ) -> Result<u64, Trap> {
        let satp = self.csrs[SATP];
        if satp >> 60 != SV39 {
            return Ok(address);
        }
        let status = self.csrs[MSTATUS];
        let mut privilege = self.privilege;
        if privilege == Privilege::Machine && access != Access::Fetch && status & STATUS_MPRV != 0 {
            privilege = Privilege::saved((status & STATUS_MPP) >> 11);
        }
        if privilege == Privilege::Machine {
            return Ok(address);
        }

        let page = address & !PAGE_MASK;
        // Each bank caches translations already checked for its access kind and
        // effective privilege. The page offset has room for the permission bits.
        let permissions = privilege as u64 | ((status & (STATUS_SUM | STATUS_MXR)) >> 16);
        let tag = page | permissions;
        let bank = access as usize;
        let index = ((address >> PAGE_SHIFT) as usize) & (TLB_ENTRIES - 1);
        let entry = self.tlb.0[bank][index];
        if entry.tag == tag {
            return Ok(entry.physical_page | (address & PAGE_MASK));
        }

        let physical = self.walk_sv39(ram, address, access, privilege)?;
        self.stat_tlb_miss += 1;
        self.tlb.0[bank][index] = TlbEntry {
            tag,
            physical_page: physical & !PAGE_MASK,
        };
        Ok(physical)
    }

    #[inline(never)]
    fn walk_sv39(
        &self,
        ram: &Ram,
        address: u64,
        access: Access,
        privilege: Privilege,
    ) -> Result<u64, Trap> {
        let page_fault = access.page_fault(address);
        if signed(address, 39) != address {
            return Err(page_fault);
        }

        let mut table = (self.csrs[SATP] & PPN_MASK) << PAGE_SHIFT;
        for level in (0..3).rev() {
            let shift = PAGE_SHIFT + 9 * level;
            let index = (address >> shift) & 0x1ff;
            let pte_address = table + index * 8;
            let pte = ram
                .read(pte_address, Width::Double)
                .ok_or_else(|| access.access_fault(address))?;
            if pte & VALID == 0 || pte & (READ | WRITE) == WRITE || pte >> 54 != 0 {
                return Err(page_fault);
            }
            let physical = ((pte >> 10) & PPN_MASK) << PAGE_SHIFT;
            if pte & (READ | EXECUTE) == 0 {
                if pte & (USER | ACCESSED | DIRTY) != 0 {
                    return Err(page_fault);
                }
                table = physical;
                continue;
            }

            let mask = (1 << shift) - 1;
            if physical & mask != 0 || !permits(pte, privilege, self.csrs[MSTATUS], access) {
                return Err(page_fault);
            }
            let required = access.required_bits();
            if pte & required != required {
                if self.csrs[MENVCFG] & ENVCFG_ADUE == 0 {
                    return Err(page_fault);
                }
                // The single hart and synchronous devices cannot change the PTE during a walk.
                ram.write(pte_address, Width::Double, pte | required)
                    .ok_or_else(|| access.access_fault(address))?;
            }
            return Ok(physical | (address & mask));
        }
        Err(page_fault)
    }

    pub(super) fn flush_tlb(&mut self) {
        // The cache is shared by all address spaces, so fencing always invalidates it in full.
        self.tlb = Tlb::default();
    }
}

fn permits(pte: u64, privilege: Privilege, status: u64, access: Access) -> bool {
    let user_page = pte & USER != 0;
    if privilege == Privilege::User && !user_page {
        return false;
    }
    if privilege == Privilege::Supervisor
        && user_page
        && (access == Access::Fetch || status & STATUS_SUM == 0)
    {
        return false;
    }
    match access {
        Access::Fetch => pte & EXECUTE != 0,
        Access::Load => pte & READ != 0 || (status & STATUS_MXR != 0 && pte & EXECUTE != 0),
        Access::Store => pte & WRITE != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::RAM_BASE;

    #[test]
    fn cached_translations_respect_access_permissions_and_ad_bits() {
        let mut ram = Ram::new(4096).unwrap();
        let mut cpu = Cpu::new(0);
        cpu.csrs[SATP] = (SV39 << 60) | (RAM_BASE >> PAGE_SHIFT);
        cpu.csrs[MENVCFG] = ENVCFG_ADUE;
        cpu.privilege = Privilege::User;

        let address = 0x1000;
        let physical = RAM_BASE + address;
        let mapping = ((RAM_BASE >> PAGE_SHIFT) << 10) | VALID | USER;
        ram.write(RAM_BASE, Width::Double, mapping | EXECUTE)
            .unwrap();
        assert_eq!(
            cpu.translate(&ram, address, Access::Fetch).ok(),
            Some(physical)
        );
        assert!(cpu.translate(&ram, address, Access::Load).is_err());
        cpu.csrs[MSTATUS] |= STATUS_MXR;
        assert_eq!(
            cpu.translate(&ram, address, Access::Load).ok(),
            Some(physical)
        );
        assert!(cpu.translate(&ram, address, Access::Store).is_err());

        cpu.privilege = Privilege::Supervisor;
        assert!(cpu.translate(&ram, address, Access::Load).is_err());
        cpu.csrs[MSTATUS] |= STATUS_SUM;
        assert_eq!(
            cpu.translate(&ram, address, Access::Load).ok(),
            Some(physical)
        );
        assert!(cpu.translate(&ram, address, Access::Fetch).is_err());
        cpu.csrs[MSTATUS] &= !STATUS_MXR;
        assert!(cpu.translate(&ram, address, Access::Load).is_err());

        ram.write(RAM_BASE, Width::Double, mapping | READ | WRITE)
            .unwrap();
        cpu.flush_tlb();
        assert!(cpu.translate(&ram, address, Access::Load).is_ok());
        assert_eq!(
            ram.read(RAM_BASE, Width::Double),
            Some(mapping | READ | WRITE | ACCESSED)
        );
        assert!(cpu.translate(&ram, address, Access::Store).is_ok());
        assert_eq!(
            ram.read(RAM_BASE, Width::Double),
            Some(mapping | READ | WRITE | ACCESSED | DIRTY)
        );
    }
}
