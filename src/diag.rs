//! Cached diagnostics switches.
//!
//! These are read through `OnceLock` so hot guest paths (ecalls, MMIO, faults)
//! do not pay for an environment lookup on every access. They stay opt-in and
//! off by default.

use std::sync::OnceLock;

pub(crate) fn smp_trace() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| std::env::var_os("MOERAIN_SMP_TRACE").is_some())
}

pub(crate) fn ipi_trace() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| std::env::var_os("MOERAIN_IPI_TRACE").is_some())
}
