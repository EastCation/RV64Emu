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

/// Seconds of silent console after which a guest that looks stuck is
/// described on stderr. Set `MOERAIN_STALL_DUMP=<seconds>` to enable.
pub(crate) fn stall_seconds() -> Option<u64> {
    static VALUE: OnceLock<Option<u64>> = OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("MOERAIN_STALL_DUMP")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| *seconds != 0)
    })
}

/// File that receives the stall report as well as stderr, set with
/// `MOERAIN_STALL_LOG=<path>`. The GUI detaches from any console it owns, so a
/// redirected stderr is not always available to the harness.
pub(crate) fn stall_log() -> Option<std::path::PathBuf> {
    static VALUE: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    VALUE
        .get_or_init(|| std::env::var_os("MOERAIN_STALL_LOG").map(std::path::PathBuf::from))
        .clone()
}
