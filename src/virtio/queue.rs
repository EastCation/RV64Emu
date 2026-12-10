use crate::memory::{Ram, Width};

pub(super) const MAX_SIZE: u16 = 128;

const NEXT: u16 = 1;
const WRITE: u16 = 2;

pub(super) struct Queue {
    pub(super) size: u16,
    pub(super) enabled: bool,
    pub(super) descriptors: u64,
    pub(super) available: u64,
    pub(super) used: u64,
    last_available: u16,
    next_used: u16,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            size: MAX_SIZE,
            enabled: false,
            descriptors: 0,
            available: 0,
            used: 0,
            last_available: 0,
            next_used: 0,
        }
    }
}

impl Queue {
    pub(super) fn enable(&mut self, ram: &Ram) {
        let size = usize::from(self.size);
        self.enabled = self.size.is_power_of_two()
            && self.size <= MAX_SIZE
            && self.descriptors & 15 == 0
            && self.available & 1 == 0
            && self.used & 3 == 0
            && ram.slice(self.descriptors, size * 16).is_some()
            && ram.slice(self.available, 4 + size * 2).is_some()
            && ram.slice(self.used, 4 + size * 8).is_some();
    }

    pub(super) fn pending(&self, ram: &Ram) -> Option<u16> {
        let index = ram.read(self.available + 2, Width::Half)? as u16;
        let pending = index.wrapping_sub(self.last_available);
        (pending <= self.size).then_some(pending)
    }

    pub(super) fn pop(&mut self, ram: &Ram) -> (u16, Option<Chain>) {
        let slot = u64::from(self.last_available & (self.size - 1));
        let head = ram
            .read(self.available + 4 + 2 * slot, Width::Half)
            .unwrap() as u16;
        self.last_available = self.last_available.wrapping_add(1);
        (head, self.chain(ram, head))
    }

    pub(super) fn complete(&mut self, ram: &Ram, head: u16, bytes: u32) -> bool {
        let slot = u64::from(self.next_used & (self.size - 1));
        let entry = self.used + 4 + 8 * slot;
        ram.write(entry, Width::Word, u64::from(head)).unwrap();
        ram.write(entry + 4, Width::Word, u64::from(bytes)).unwrap();
        self.next_used = self.next_used.wrapping_add(1);
        ram.write(self.used + 2, Width::Half, u64::from(self.next_used))
            .unwrap();
        ram.read(self.available, Width::Half).unwrap() & 1 == 0
    }

    fn chain(&self, ram: &Ram, mut index: u16) -> Option<Chain> {
        let mut spans = Vec::new();
        let mut lengths = [0usize; 2];
        let mut first_write = None;
        for _ in 0..self.size {
            if index >= self.size {
                return None;
            }
            let entry = self.descriptors + u64::from(index) * 16;
            let address = ram.read(entry, Width::Double)?;
            let length = ram.read(entry + 8, Width::Word)? as usize;
            let flags = ram.read(entry + 12, Width::Half)? as u16;
            let writable = flags & WRITE != 0;
            if flags & !(NEXT | WRITE) != 0 || (!writable && first_write.is_some()) {
                return None;
            }
            if length != 0 {
                ram.slice(address, length)?;
            }
            if writable && first_write.is_none() {
                first_write = Some(spans.len());
            }
            let total = &mut lengths[usize::from(writable)];
            *total = total.checked_add(length)?;
            spans.push((address, length));
            if flags & NEXT == 0 {
                return Some(Chain {
                    first_write: first_write.unwrap_or(spans.len()),
                    spans,
                    lengths,
                });
            }
            index = ram.read(entry + 14, Width::Half)? as u16;
        }
        None
    }
}

pub(super) struct Chain {
    spans: Vec<(u64, usize)>,
    first_write: usize,
    lengths: [usize; 2],
}

impl Chain {
    pub(super) fn readable(&self) -> usize {
        self.lengths[0]
    }

    pub(super) fn writable(&self) -> usize {
        self.lengths[1]
    }

    pub(super) fn read(&self, ram: &Ram, offset: usize, output: &mut [u8]) -> Option<()> {
        let mut copied = 0;
        self.read_with(ram, offset, output.len(), |bytes| {
            output[copied..copied + bytes.len()].copy_from_slice(bytes);
            copied += bytes.len();
            Some(())
        })
    }

    pub(super) fn write(&self, ram: &Ram, offset: usize, mut input: &[u8]) -> Option<()> {
        self.write_with(ram, offset, input.len(), |bytes| {
            let (source, tail) = input.split_at(bytes.len());
            bytes.copy_from_slice(source);
            input = tail;
            Some(())
        })
    }

    pub(super) fn read_with(
        &self,
        ram: &Ram,
        offset: usize,
        len: usize,
        mut copy: impl FnMut(&[u8]) -> Option<()>,
    ) -> Option<()> {
        self.visit(false, offset, len, |addr, len| copy(ram.slice(addr, len)?))
    }

    pub(super) fn write_with(
        &self,
        ram: &Ram,
        offset: usize,
        len: usize,
        mut copy: impl FnMut(&mut [u8]) -> Option<()>,
    ) -> Option<()> {
        self.visit(true, offset, len, |addr, len| {
            copy(ram.slice_mut(addr, len)?)
        })
    }

    fn visit(
        &self,
        writable: bool,
        mut offset: usize,
        mut len: usize,
        mut copy: impl FnMut(u64, usize) -> Option<()>,
    ) -> Option<()> {
        if offset.checked_add(len)? > self.lengths[usize::from(writable)] {
            return None;
        }
        let (read, write) = self.spans.split_at(self.first_write);
        for &(address, size) in if writable { write } else { read } {
            if len == 0 {
                break;
            }
            if offset >= size {
                offset -= size;
                continue;
            }
            let count = (size - offset).min(len);
            copy(address + offset as u64, count)?;
            len -= count;
            offset = 0;
        }
        Some(())
    }
}
