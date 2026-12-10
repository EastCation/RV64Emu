pub(crate) const BASE: u64 = 0x0c00_0000;
pub(crate) const SIZE: u64 = 0x21_0000;
pub(crate) const SOURCES: u32 = 95;

const PRIORITY_MASK: u32 = 7;
const SOURCE_MASK: u128 = (1 << (SOURCES + 1)) - 2;
/// Each hardware thread exposes two interrupt contexts to the guest: one for
/// machine mode (used by OpenSBI) and one for supervisor mode (used by Linux).
pub(crate) const CONTEXTS_PER_HART: usize = 2;
const CONTEXT_BASE: u64 = 0x20_0000;
const CONTEXT_STRIDE: u64 = 0x1000;

#[derive(Default, Clone)]
struct Context {
    enabled: u128,
    threshold: u8,
}

pub(crate) struct Plic {
    priority: [u8; SOURCES as usize + 1],
    contexts: Vec<Context>,
    levels: u128,
    pending: u128,
    claimed: u128,
}

impl Plic {
    pub(crate) fn new(harts: usize) -> Self {
        Self {
            priority: [0; SOURCES as usize + 1],
            contexts: vec![Context::default(); harts.max(1) * CONTEXTS_PER_HART],
            levels: 0,
            pending: 0,
            claimed: 0,
        }
    }

    pub(crate) fn set_level(&mut self, source: u32, asserted: bool) {
        let line = 1 << source;
        if asserted {
            self.levels |= line;
            if (self.pending | self.claimed) & line == 0 {
                self.pending |= line;
            }
        } else {
            // The gateway has already delivered any pending request to the PLIC.
            self.levels &= !line;
        }
    }

    /// External interrupt lines for one hart: machine (11) and supervisor (9).
    pub(crate) fn interrupts(&self, hart: usize) -> u64 {
        let base = hart * CONTEXTS_PER_HART;
        let machine = self.context_interrupts(base);
        let supervisor = self.context_interrupts(base + 1);
        (u64::from(machine) << 11) | (u64::from(supervisor) << 9)
    }

    fn context_interrupts(&self, context: usize) -> bool {
        let Some(state) = self.contexts.get(context) else {
            return false;
        };
        self.best_source(context, state.threshold) != 0
    }

    pub(crate) fn read(&mut self, offset: u64) -> u32 {
        if offset >= CONTEXT_BASE {
            let context = ((offset - CONTEXT_BASE) / CONTEXT_STRIDE) as usize;
            let register = (offset - CONTEXT_BASE) % CONTEXT_STRIDE;
            if self.contexts.get(context).is_none() {
                return 0;
            }
            return match register {
                0 => u32::from(self.contexts[context].threshold),
                4 => self.claim(context),
                _ => 0,
            };
        }
        match offset {
            0x0000..=0x017c => u32::from(self.priority[(offset / 4) as usize]),
            0x1000..=0x1008 => (self.pending >> ((offset - 0x1000) * 8)) as u32,
            0x2000..=0x1f_ffff => {
                let (context, shift) = enable_register(offset);
                self.contexts
                    .get(context)
                    .map_or(0, |state| (state.enabled >> shift) as u32)
            }
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u64, value: u32) {
        if offset >= CONTEXT_BASE {
            let context = ((offset - CONTEXT_BASE) / CONTEXT_STRIDE) as usize;
            let register = (offset - CONTEXT_BASE) % CONTEXT_STRIDE;
            if self.contexts.get(context).is_none() {
                return;
            }
            match register {
                0 => self.contexts[context].threshold = (value & PRIORITY_MASK) as u8,
                4 => self.complete(context, value),
                _ => {}
            }
            return;
        }
        match offset {
            0x0004..=0x017c => {
                self.priority[(offset / 4) as usize] = (value & PRIORITY_MASK) as u8;
            }
            0x2000..=0x1f_ffff => {
                let (context, shift) = enable_register(offset);
                let word_mask = u128::from(u32::MAX) << shift;
                if let Some(state) = self.contexts.get_mut(context) {
                    state.enabled = ((state.enabled & !word_mask) | (u128::from(value) << shift))
                        & SOURCE_MASK;
                }
            }
            _ => {}
        }
    }

    fn claim(&mut self, context: usize) -> u32 {
        // Threshold controls notification, not polling through the claim register.
        let source = self.best_source(context, 0);
        if source != 0 {
            let line = 1 << source;
            self.pending &= !line;
            self.claimed |= line;
        }
        source
    }

    fn complete(&mut self, context: usize, source: u32) {
        if !(1..=SOURCES).contains(&source) {
            return;
        }
        let line = 1 << source;
        let enabled = self.contexts.get(context).map_or(0, |state| state.enabled);
        if self.claimed & enabled & line != 0 {
            self.claimed &= !line;
            self.pending |= self.levels & line;
        }
    }

    fn best_source(&self, context: usize, threshold: u8) -> u32 {
        let Some(state) = self.contexts.get(context) else {
            return 0;
        };
        let mut candidates = self.pending & state.enabled;
        let mut best = 0;
        let mut priority = threshold;
        while candidates != 0 {
            let source = candidates.trailing_zeros();
            let candidate = self.priority[source as usize];
            if candidate > priority {
                best = source;
                priority = candidate;
            }
            candidates &= candidates - 1;
        }
        best
    }
}

fn enable_register(offset: u64) -> (usize, u64) {
    let offset = offset - 0x2000;
    ((offset / 0x80) as usize, (offset % 0x80) * 8)
}
