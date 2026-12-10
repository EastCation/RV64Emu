use std::cell::UnsafeCell;
use std::collections::TryReserveError;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub(crate) const RAM_BASE: u64 = 0x8000_0000;
pub(crate) const PAGE_SHIFT: u32 = 12;
pub(crate) const PAGE_SIZE: usize = 1 << PAGE_SHIFT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Width {
    Byte,
    Half,
    Word,
    Double,
}

impl Width {
    pub(crate) fn bytes(self) -> usize {
        match self {
            Self::Byte => 1,
            Self::Half => 2,
            Self::Word => 4,
            Self::Double => 8,
        }
    }

    pub(crate) fn aligned(self, address: u64) -> bool {
        address & (self.bytes() as u64 - 1) == 0
    }
}

/// Guest RAM shared by all hardware threads.
///
/// The backing allocation never changes size after `new`, so a stable raw
/// pointer remains valid for the lifetime of the machine. Harts run on separate
/// host threads (real SMP), therefore the byte array uses interior mutability
/// and page generations are atomics. As in any SMP emulator, concurrent guest
/// accesses are the guest's responsibility; the host just provides coherent
/// storage.
pub(crate) struct Ram {
    bytes: UnsafeCell<Vec<u8>>,
    /// Bumped whenever a 4 KiB page is written. The JIT compares these numbers
    /// with the ones recorded at translation time to detect self-modifying code.
    generations: Vec<AtomicU32>,
}

// SAFETY: `bytes` has a fixed address and length for the lifetime of the
// machine. Concurrent reads and writes are performed through raw pointers; this
// mirrors the shared memory bus of a real SMP machine.
unsafe impl Send for Ram {}
unsafe impl Sync for Ram {}

impl Ram {
    pub(crate) fn new(size: usize) -> Result<Self, TryReserveError> {
        let mut memory = Vec::new();
        memory.try_reserve_exact(size)?;
        memory.resize(size, 0);
        let mut generations = Vec::new();
        let pages = size.div_ceil(PAGE_SIZE);
        generations.try_reserve_exact(pages)?;
        generations.resize_with(pages, || AtomicU32::new(0));
        Ok(Self {
            bytes: UnsafeCell::new(memory),
            generations,
        })
    }

    fn offset(address: u64) -> Option<usize> {
        usize::try_from(address.checked_sub(RAM_BASE)?).ok()
    }

    #[inline]
    fn raw(&self) -> (&[u8], *mut u8) {
        // SAFETY: the vector is allocated once and never reallocated. We only
        // hand out raw pointers / shared slices; callers never resize it.
        let bytes = unsafe { &*self.bytes.get() };
        (bytes, bytes.as_ptr().cast_mut())
    }

    pub(crate) fn len(&self) -> usize {
        unsafe { (&*self.bytes.get()).len() }
    }

    /// Raw byte slice for readers that only need an immutable view. Callers must
    /// not mutate RAM through another hart while holding this slice; the JIT
    /// copies pages before decoding so decoding never races with stores.
    pub(crate) fn slice(&self, address: u64, len: usize) -> Option<&[u8]> {
        let offset = Self::offset(address)?;
        let (bytes, _) = self.raw();
        let end = offset.checked_add(len)?;
        if end > bytes.len() {
            return None;
        }
        // SAFETY: bounds checked above and the allocation is stable.
        Some(unsafe { std::slice::from_raw_parts(bytes.as_ptr().add(offset), len) })
    }

    pub(crate) fn slice_mut(&self, address: u64, len: usize) -> Option<&mut [u8]> {
        let offset = Self::offset(address)?;
        let (bytes, pointer) = self.raw();
        let end = offset.checked_add(len)?;
        if end > bytes.len() {
            return None;
        }
        self.touch(offset, len);
        // SAFETY: bounds checked above and the allocation is stable.
        Some(unsafe { std::slice::from_raw_parts_mut(pointer.add(offset), len) })
    }

    #[inline]
    fn touch(&self, offset: usize, len: usize) {
        if len == 0 {
            return;
        }
        let first = offset >> PAGE_SHIFT;
        let last = (offset + len - 1) >> PAGE_SHIFT;
        for page in first..=last {
            if let Some(generation) = self.generations.get(page) {
                generation.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Generation of a page counted from the start of RAM.
    #[inline]
    pub(crate) fn page_generation(&self, page: usize) -> Option<u32> {
        self.generations
            .get(page)
            .map(|generation| generation.load(Ordering::Relaxed))
    }

    /// RAM-relative page index that contains `address`, if it is in RAM.
    pub(crate) fn page_of(&self, address: u64) -> Option<usize> {
        let offset = Self::offset(address)?;
        (offset < self.len()).then_some(offset >> PAGE_SHIFT)
    }

    #[inline]
    pub(crate) fn read(&self, address: u64, width: Width) -> Option<u64> {
        let offset = Self::offset(address)?;
        let (bytes, _) = self.raw();
        let end = offset.checked_add(width.bytes())?;
        if end > bytes.len() {
            return None;
        }
        // SAFETY: bounds checked above. Unaligned reads are supported.
        let pointer = unsafe { bytes.as_ptr().add(offset) };
        Some(unsafe {
            match width {
                Width::Byte => u64::from(*pointer),
                Width::Half => u64::from(ptr::read_unaligned(pointer.cast::<u16>())),
                Width::Word => u64::from(ptr::read_unaligned(pointer.cast::<u32>())),
                Width::Double => ptr::read_unaligned(pointer.cast::<u64>()),
            }
        })
    }

    #[inline]
    pub(crate) fn write(&self, address: u64, width: Width, value: u64) -> Option<()> {
        let offset = Self::offset(address)?;
        let (bytes, pointer) = self.raw();
        let end = offset.checked_add(width.bytes())?;
        if end > bytes.len() {
            return None;
        }
        self.touch(offset, width.bytes());
        // SAFETY: bounds checked above. Unaligned writes are supported.
        let pointer = unsafe { pointer.add(offset) };
        unsafe {
            match width {
                Width::Byte => *pointer = value as u8,
                Width::Half => ptr::write_unaligned(pointer.cast::<u16>(), value as u16),
                Width::Word => ptr::write_unaligned(pointer.cast::<u32>(), value as u32),
                Width::Double => ptr::write_unaligned(pointer.cast::<u64>(), value),
            }
        }
        Some(())
    }

    #[inline]
    fn atomic_pointer(&self, address: u64, width: Width) -> Option<*mut u8> {
        let offset = Self::offset(address)?;
        let (bytes, pointer) = self.raw();
        let end = offset.checked_add(width.bytes())?;
        if end > bytes.len() || !width.aligned(address) {
            return None;
        }
        self.touch(offset, width.bytes());
        // SAFETY: bounds and alignment checked above; allocation is stable.
        Some(unsafe { pointer.add(offset) })
    }

    /// Host-atomic load used by LR so it cannot tear against an AMO.
    pub(crate) fn atomic_load(&self, address: u64, width: Width) -> Option<u64> {
        use Ordering::SeqCst;
        let pointer = self.atomic_pointer(address, width)?;
        unsafe {
            match width {
                Width::Word => Some(u64::from((&*pointer.cast::<AtomicU32>()).load(SeqCst))),
                Width::Double => Some((&*pointer.cast::<AtomicU64>()).load(SeqCst)),
                _ => None,
            }
        }
    }

    /// Host-atomic read-modify-write for the AMO instructions. A plain store
    /// from another hart can never interleave inside this operation, which is
    /// what guest spinlocks rely on.
    pub(crate) fn atomic_rmw(
        &self,
        address: u64,
        width: Width,
        operation: u32,
        operand: u64,
    ) -> Option<u64> {
        let pointer = self.atomic_pointer(address, width)?;
        let result = unsafe {
            match width {
                Width::Word => {
                    let cell = &*pointer.cast::<AtomicU32>();
                    Some(u64::from(rmw_u32(cell, operation, operand as u32)))
                }
                Width::Double => Some(rmw_u64(
                    &*pointer.cast::<AtomicU64>(),
                    operation,
                    operand,
                )),
                _ => None,
            }
        };
        result
    }

    /// Store-if-reservation-valid for SC. Uses a host compare-exchange against
    /// the value observed by LR, so a concurrent store or AMO is never lost.
    pub(crate) fn atomic_sc(
        &self,
        address: u64,
        width: Width,
        expected: u64,
        value: u64,
    ) -> Option<(u64, bool)> {
        use Ordering::SeqCst;
        let pointer = self.atomic_pointer(address, width)?;
        unsafe {
            match width {
                Width::Word => {
                    let cell = &*pointer.cast::<AtomicU32>();
                    let previous = cell.compare_exchange(
                        expected as u32,
                        value as u32,
                        SeqCst,
                        SeqCst,
                    );
                    Some(match previous {
                        Ok(old) => (u64::from(old), true),
                        Err(old) => (u64::from(old), false),
                    })
                }
                Width::Double => {
                    let cell = &*pointer.cast::<AtomicU64>();
                    let previous = cell.compare_exchange(expected, value, SeqCst, SeqCst);
                    Some(match previous {
                        Ok(old) => (old, true),
                        Err(old) => (old, false),
                    })
                }
                _ => None,
            }
        }
    }
}

fn rmw_u32(cell: &AtomicU32, operation: u32, operand: u32) -> u32 {
    use Ordering::SeqCst;
    match operation {
        0 => cell.fetch_add(operand, SeqCst),
        1 => cell.swap(operand, SeqCst),
        4 => cell.fetch_xor(operand, SeqCst),
        8 => cell.fetch_or(operand, SeqCst),
        12 => cell.fetch_and(operand, SeqCst),
        16 => compare_update_u32(cell, |old| (old as i32).min(operand as i32) as u32),
        20 => compare_update_u32(cell, |old| (old as i32).max(operand as i32) as u32),
        24 => compare_update_u32(cell, |old| old.min(operand)),
        28 => compare_update_u32(cell, |old| old.max(operand)),
        _ => unreachable!("validated atomic operation"),
    }
}

fn rmw_u64(cell: &AtomicU64, operation: u32, operand: u64) -> u64 {
    use Ordering::SeqCst;
    match operation {
        0 => cell.fetch_add(operand, SeqCst),
        1 => cell.swap(operand, SeqCst),
        4 => cell.fetch_xor(operand, SeqCst),
        8 => cell.fetch_or(operand, SeqCst),
        12 => cell.fetch_and(operand, SeqCst),
        16 => compare_update_u64(cell, |old| (old as i64).min(operand as i64) as u64),
        20 => compare_update_u64(cell, |old| (old as i64).max(operand as i64) as u64),
        24 => compare_update_u64(cell, |old| old.min(operand)),
        28 => compare_update_u64(cell, |old| old.max(operand)),
        _ => unreachable!("validated atomic operation"),
    }
}

fn compare_update_u32(cell: &AtomicU32, update: impl Fn(u32) -> u32) -> u32 {
    use Ordering::SeqCst;
    let mut old = cell.load(SeqCst);
    loop {
        let new = update(old);
        match cell.compare_exchange_weak(old, new, SeqCst, SeqCst) {
            Ok(_) => return old,
            Err(current) => old = current,
        }
    }
}

fn compare_update_u64(cell: &AtomicU64, update: impl Fn(u64) -> u64) -> u64 {
    use Ordering::SeqCst;
    let mut old = cell.load(SeqCst);
    loop {
        let new = update(old);
        match cell.compare_exchange_weak(old, new, SeqCst, SeqCst) {
            Ok(_) => return old,
            Err(current) => old = current,
        }
    }
}
