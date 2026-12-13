use std::time::Duration;

const MIB: usize = 1024 * 1024;

/// Resource limits applied to every plugin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeLimits {
    pub(crate) max_module_bytes: usize,
    pub(crate) load_deadline: Duration,
    pub(crate) memory_base: usize,
    pub(crate) memory_max: usize,
    pub(crate) wasm_stack: usize,
    pub(crate) max_stderr_bytes: usize,
    pub(crate) calls_per_instance: u32,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_module_bytes: 16 * MIB,
            load_deadline: Duration::from_secs(5),
            memory_base: 64 * MIB,
            memory_max: 256 * MIB,
            wasm_stack: 8 * MIB,
            max_stderr_bytes: 8 * 1024,
            calls_per_instance: 10_000,
        }
    }
}

impl RuntimeLimits {
    /// Returns the memory a module may use before any input: what it needs
    /// to start, such as a large stack, plus the base allowance, capped at
    /// the maximum.
    #[cfg(feature = "engine")]
    pub(crate) fn memory_floor(&self, module_minimum: u64) -> usize {
        usize::try_from(module_minimum)
            .unwrap_or(usize::MAX)
            .saturating_add(self.memory_base)
            .min(self.memory_max)
    }
}
