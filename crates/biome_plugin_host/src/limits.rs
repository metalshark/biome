use std::time::Duration;

const MIB: usize = 1024 * 1024;

/// Resource limits applied to every plugin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeLimits {
    pub(crate) max_input_bytes: usize,
    pub(crate) call_deadline: Duration,
    pub(crate) load_deadline: Duration,
    pub(crate) memory_base: usize,
    pub(crate) memory_per_input_byte: usize,
    pub(crate) memory_max: usize,
    pub(crate) wasm_stack: usize,
    pub(crate) max_diagnostics: usize,
    pub(crate) max_stderr_bytes: usize,
    pub(crate) calls_per_instance: u32,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 16 * MIB,
            call_deadline: Duration::from_secs(20),
            load_deadline: Duration::from_secs(5),
            memory_base: 64 * MIB,
            memory_per_input_byte: 64,
            memory_max: 256 * MIB,
            wasm_stack: 8 * MIB,
            max_diagnostics: 1_000,
            max_stderr_bytes: 8 * 1024,
            calls_per_instance: 10_000,
        }
    }
}

impl RuntimeLimits {
    /// Managed WASI runtimes can reserve a large heap before seeing any
    /// input. The initial linear memory is declared in Wasm pages and does
    /// not include the heap the runtime allocates during initialization.
    #[cfg(feature = "engine")]
    pub(crate) fn for_module(&self, shape: &crate::ModuleShape) -> Self {
        let mut limits = self.clone();
        if shape.uses_wasi && shape.min_memory_bytes >= 128 * MIB as u64 {
            limits.memory_max = 1536 * MIB;
            limits.memory_base = limits.memory_max;
        }
        limits
    }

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

    /// Returns the memory limit for an input of `input_bytes` on top of
    /// `floor`, using the plugin's own estimate per input byte when it gives
    /// one.
    #[cfg(feature = "engine")]
    pub(crate) fn memory_for_input(
        &self,
        floor: usize,
        input_bytes: usize,
        per_byte: Option<u32>,
    ) -> usize {
        let per_byte = per_byte.map_or(self.memory_per_input_byte, |value| value as usize);
        floor
            .saturating_add(input_bytes.saturating_mul(per_byte))
            .min(self.memory_max)
    }
}
