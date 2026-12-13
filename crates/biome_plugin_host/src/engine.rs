//! The WebAssembly runtime: compiles plugin modules, keeps a pool of
//! instances per plugin, and implements the host side of dprint's protocol
//! and of the lint extension.
//!
//! dprint instances are long-lived and stateful: a configuration is
//! registered once per instance and reused across files. The pool keeps that
//! model and drops an instance after any fault, after a fixed number of calls,
//! or when its memory grows past half the limit (or past what the module
//! needs to start, if that is more), so state left by one call cannot leak
//! into many later ones.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread;
use std::time::Duration;

use biome_plugin_types::{ConfigIssue, LintInfo, LintInfoRequest};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasmtime::{
    AsContextMut, Caller, Config, Engine, Extern, Instance, Linker, Memory, Module,
    ResourceLimiter, Store, Trap, TypedFunc, WasmParams, WasmResults,
};

use crate::{
    CallError, ConfigDiagnostic, FileMatching, LoadError, ModuleShape, PluginConfig, PluginInfo,
    RuntimeLimits,
};

/// How often the epoch advances. Deadlines are counted in these ticks.
const TICK: Duration = Duration::from_millis(10);

/// Native stack added to the WebAssembly stack limit for host frames.
const HOST_STACK_MARGIN: usize = 3 * 1024 * 1024;

/// Compiles and runs plugin modules under one set of limits.
///
/// A runtime owns a `wasmtime` engine and a ticker thread that advances the
/// engine's epoch, which is how call deadlines are enforced.
#[derive(Clone)]
pub struct LanguageRuntime {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    engine: Engine,
    limits: RuntimeLimits,
    linker: Linker<HostState>,
}

impl std::fmt::Debug for LanguageRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LanguageRuntime")
            .field("limits", &self.inner.limits)
            .finish_non_exhaustive()
    }
}

impl LanguageRuntime {
    /// Creates a runtime with the given limits.
    pub fn new(limits: RuntimeLimits) -> Result<Self, LoadError> {
        let mut config = Config::new();
        config.epoch_interruption(true);
        config.max_wasm_stack(limits.wasm_stack);
        // Calls are synchronous, but the engine checks the WebAssembly stack
        // limit against this setting even without async support.
        config.async_stack_size(limits.wasm_stack + HOST_STACK_MARGIN);
        config.wasm_multi_memory(false);
        let engine = Engine::new(&config).map_err(instantiate_error)?;
        start_ticker(&engine)?;
        let linker = host_linker(&engine).map_err(instantiate_error)?;
        Ok(Self {
            inner: Arc::new(RuntimeInner {
                engine,
                limits,
                linker,
            }),
        })
    }

    /// Returns the runtime shared by the whole process, created with default
    /// limits on first use.
    pub fn shared() -> Result<Self, LoadError> {
        static SHARED: OnceLock<Result<LanguageRuntime, LoadError>> = OnceLock::new();
        SHARED
            .get_or_init(|| Self::new(RuntimeLimits::default()))
            .clone()
    }

    /// Checks, compiles and instantiates a module, and reads its plugin
    /// information, licence and lint information.
    pub fn load(&self, bytes: &[u8]) -> Result<LoadedPlugin, LoadError> {
        let shape = ModuleShape::inspect(bytes, self.inner.limits.max_module_bytes)?;
        let max_memory = self.inner.limits.memory_max as u64;
        if shape.min_memory_bytes > max_memory {
            return Err(LoadError::Instantiate(format!(
                "the module needs {} bytes of memory to start, more than the limit of {max_memory} bytes",
                shape.min_memory_bytes
            )));
        }
        let module = Module::from_binary(&self.inner.engine, bytes).map_err(instantiate_error)?;
        let plugin = Arc::new(PluginInner {
            runtime: self.clone(),
            module,
            shape,
            info: OnceLock::new(),
            license: OnceLock::new(),
            lint_info: OnceLock::new(),
            pool: Mutex::new(Vec::new()),
            next_config_id: AtomicU32::new(1),
            released: Arc::default(),
        });

        let deadline = self.inner.limits.load_deadline;
        let (info, license, lint_info) = plugin
            .run(None, 0, deadline, |instance| {
                let info: PluginInfo = instance.call_getter_json("get_plugin_info", ())?;
                let license =
                    String::from_utf8_lossy(&instance.call_getter("get_license_text", ())?)
                        .into_owned();
                let lint_info = match plugin.shape.lint_version {
                    Some(version) if plugin.shape.capabilities.lint => {
                        instance.write_shared(
                            &serde_json::to_vec(&LintInfoRequest::new(version)).unwrap_or_default(),
                        )?;
                        Some(instance.call_getter_json::<LintInfo, ()>("get_lint_info", ())?)
                    }
                    _ => None,
                };
                Ok((info, license, lint_info))
            })
            .map_err(|error| LoadError::Info(error.to_string()))?;

        let _ = plugin.info.set(info);
        let _ = plugin.license.set(license);
        let _ = plugin.lint_info.set(lint_info);
        Ok(LoadedPlugin { inner: plugin })
    }
}

/// A compiled plugin module and its pool of instances.
#[derive(Clone)]
pub struct LoadedPlugin {
    inner: Arc<PluginInner>,
}

impl std::fmt::Debug for LoadedPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedPlugin")
            .field("info", &self.info())
            .field("shape", &self.inner.shape)
            .finish_non_exhaustive()
    }
}

struct PluginInner {
    runtime: LanguageRuntime,
    module: Module,
    shape: ModuleShape,
    info: OnceLock<PluginInfo>,
    license: OnceLock<String>,
    lint_info: OnceLock<Option<LintInfo>>,
    pool: Mutex<Vec<PluginInstance>>,
    next_config_id: AtomicU32,
    /// The ids of configurations whose [`ConfiguredPlugin`] handles were all
    /// dropped. Each instance releases them before its next call. Ids are
    /// never reused, so an id stays here after every instance released it.
    released: Arc<Mutex<HashSet<u32>>>,
}

impl LoadedPlugin {
    /// Returns the plugin information from `get_plugin_info`.
    pub fn info(&self) -> &PluginInfo {
        self.inner.info.get().expect("set by LanguageRuntime::load")
    }

    /// Returns the licence text from `get_license_text`.
    pub fn license_text(&self) -> &str {
        self.inner.license.get().map_or("", String::as_str)
    }

    /// Returns the lint information, for a plugin with the lint extension.
    pub fn lint_info(&self) -> Option<&LintInfo> {
        self.inner.lint_info.get().and_then(Option::as_ref)
    }

    /// Returns what the module exports and imports.
    pub fn shape(&self) -> &ModuleShape {
        &self.inner.shape
    }

    /// Returns how many handles to this plugin exist, counting this one and
    /// every [`ConfiguredPlugin`] made from it.
    pub fn handle_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    /// Returns whether the plugin formats a byte range of a file.
    pub fn supports_range_formatting(&self) -> bool {
        self.inner.shape.capabilities.format_range
            && self.info().supports_range_formatting == Some(true)
    }

    /// Registers a configuration and reads back its diagnostics and the files
    /// it matches.
    pub fn configure(&self, config: PluginConfig) -> Result<ConfiguredPlugin, CallError> {
        let config_id = self.inner.next_config_id.fetch_add(1, Ordering::Relaxed);
        let registration = Arc::new(Registration {
            id: config_id,
            json: to_json(&config)?,
            released: Arc::downgrade(&self.inner.released),
        });
        let deadline = self.inner.limits().load_deadline;
        let capabilities = self.inner.shape.capabilities;
        let (diagnostics, file_matching, issues) =
            self.inner
                .run(Some(&*registration), 0, deadline, |instance| {
                    let diagnostics: Vec<ConfigDiagnostic> =
                        instance.call_getter_json("get_config_diagnostics", (config_id as i32,))?;
                    let file_matching: FileMatching = instance
                        .call_getter_json("get_config_file_matching", (config_id as i32,))?;
                    let issues = if capabilities.config_issues {
                        let bytes =
                            instance.call_getter("get_config_issues", (config_id as i32,))?;
                        if bytes.is_empty() {
                            Vec::new()
                        } else {
                            parse_json::<Vec<ConfigIssue>>(&bytes)?
                        }
                    } else {
                        Vec::new()
                    };
                    Ok((diagnostics, file_matching, issues))
                })?;
        Ok(ConfiguredPlugin {
            plugin: self.clone(),
            registration,
            diagnostics,
            issues,
            file_matching,
        })
    }
}

/// A configuration registered with the plugin. Dropping the last handle
/// marks it as released, so the instances that registered it free it.
struct Registration {
    id: u32,
    json: Vec<u8>,
    released: Weak<Mutex<HashSet<u32>>>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(released) = self.released.upgrade() {
            released.lock().insert(self.id);
        }
    }
}

/// A plugin with one registered configuration: the handle every file
/// operation goes through.
#[derive(Clone)]
pub struct ConfiguredPlugin {
    plugin: LoadedPlugin,
    registration: Arc<Registration>,
    diagnostics: Vec<ConfigDiagnostic>,
    issues: Vec<ConfigIssue>,
    file_matching: FileMatching,
}

impl std::fmt::Debug for ConfiguredPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfiguredPlugin")
            .field("plugin", &self.plugin.info().name)
            .field("config_id", &self.registration.id)
            .finish_non_exhaustive()
    }
}

impl ConfiguredPlugin {
    /// Returns the loaded plugin.
    pub fn plugin(&self) -> &LoadedPlugin {
        &self.plugin
    }

    /// Returns the configuration diagnostics from `get_config_diagnostics`.
    pub fn config_diagnostics(&self) -> &[ConfigDiagnostic] {
        &self.diagnostics
    }

    /// Returns the structured configuration issues from `get_config_issues`,
    /// for a plugin that exports it.
    pub fn config_issues(&self) -> &[ConfigIssue] {
        &self.issues
    }

    /// Returns the files this configuration formats.
    pub fn file_matching(&self) -> &FileMatching {
        &self.file_matching
    }
}

impl PluginInner {
    /// Runs `job` on an instance from the pool, on a thread with a stack large
    /// enough for the WebAssembly stack limit. A trap on an instance that had
    /// served earlier calls is retried once on a fresh instance, because the
    /// fault may come from state left by an earlier call.
    fn run<R: Send>(
        &self,
        registration: Option<&Registration>,
        memory: usize,
        deadline: Duration,
        job: impl Fn(&mut PluginInstance) -> Result<R, CallError> + Sync,
    ) -> Result<R, CallError> {
        let limits = self.limits();
        let memory = if memory == 0 {
            self.memory_floor()
        } else {
            memory
        };
        let ticks = ticks(deadline);
        // An instance that grew past half the cap is dropped rather than
        // pooled, unless the module needs that much to start.
        let pool_ceiling = self.memory_floor().max(limits.memory_max / 2);

        let attempt =
            |instance: Option<PluginInstance>| -> (Result<R, CallError>, Option<PluginInstance>) {
                let mut instance = match instance {
                    Some(instance) => instance,
                    None => match self.instantiate() {
                        Ok(instance) => instance,
                        Err(error) => return (Err(error), None),
                    },
                };
                instance.prepare(memory, ticks);
                instance.release_stale(&self.released);
                let result = registration
                    .map_or(Ok(()), |registration| {
                        instance.ensure_registered(registration)
                    })
                    .and_then(|()| job(&mut instance));
                let result = result.map_err(|error| instance.classify(error));
                instance.calls += 1;
                let keep = match &result {
                    Ok(_) => true,
                    Err(error) => !error.poisons_instance(),
                } && instance.calls < limits.calls_per_instance
                    && instance.memory_size() <= pool_ceiling;
                (result, keep.then_some(instance))
            };

        let pooled = self.pool.lock().pop();
        let had_history = pooled.as_ref().is_some_and(|instance| instance.calls > 0);
        let stack_size = limits.wasm_stack + HOST_STACK_MARGIN;

        thread::scope(|scope| {
            let handle = thread::Builder::new()
                .name("biome-plugin".to_string())
                .stack_size(stack_size)
                .spawn_scoped(scope, || {
                    let (mut result, mut kept) = attempt(pooled);
                    if had_history
                        && matches!(result, Err(CallError::Trap(_) | CallError::StackOverflow))
                    {
                        (result, kept) = attempt(None);
                    }
                    if let Some(instance) = kept {
                        self.pool.lock().push(instance);
                    }
                    result
                });
            match handle {
                Ok(handle) => handle.join().unwrap_or_else(|_| {
                    Err(CallError::Trap("the host thread panicked".to_string()))
                }),
                Err(error) => Err(CallError::Trap(format!(
                    "could not start a plugin thread: {error}"
                ))),
            }
        })
    }

    fn limits(&self) -> &RuntimeLimits {
        &self.runtime.inner.limits
    }

    fn memory_floor(&self) -> usize {
        self.limits().memory_floor(self.shape.min_memory_bytes)
    }

    fn instantiate(&self) -> Result<PluginInstance, CallError> {
        let runtime = &self.runtime.inner;
        let mut store = Store::new(
            &runtime.engine,
            HostState::new(&runtime.limits, self.memory_floor()),
        );
        store.limiter(|state| &mut state.limiter);
        store.set_epoch_deadline(ticks(runtime.limits.load_deadline));
        store.epoch_deadline_trap();
        let instance = runtime
            .linker
            .instantiate(&mut store, &self.module)
            .map_err(|error| CallError::Trap(error.to_string()))?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or(CallError::Unsupported("memory"))?;
        let mut instance = PluginInstance {
            store,
            instance,
            memory,
            registered: HashSet::new(),
            calls: 0,
        };
        if self.shape.has_initialize {
            instance.call::<(), ()>("_initialize", ())?;
        }
        Ok(instance)
    }
}

/// One instance of a plugin module with its own memory and registered
/// configurations.
struct PluginInstance {
    store: Store<HostState>,
    instance: Instance,
    memory: Memory,
    registered: HashSet<u32>,
    calls: u32,
}

impl PluginInstance {
    fn prepare(&mut self, memory: usize, ticks: u64) {
        let state = self.store.data_mut();
        state.limiter.max_memory = memory;
        state.limiter.denied = false;
        state.stderr.clear();
        self.store.set_epoch_deadline(ticks);
    }

    fn memory_size(&self) -> usize {
        self.memory.data_size(&self.store)
    }

    /// Frees the configurations in `released` that this instance registered.
    /// A plugin without `release_config` keeps them until the instance is
    /// dropped.
    fn release_stale(&mut self, released: &Mutex<HashSet<u32>>) {
        let stale: Vec<u32> = {
            let released = released.lock();
            self.registered
                .iter()
                .filter(|id| released.contains(id))
                .copied()
                .collect()
        };
        for id in stale {
            self.registered.remove(&id);
            // A failure here surfaces in the call that follows.
            let _ = self.call::<(i32,), ()>("release_config", (id as i32,));
        }
    }

    fn ensure_registered(&mut self, registration: &Registration) -> Result<(), CallError> {
        if self.registered.contains(&registration.id) {
            return Ok(());
        }
        self.write_shared(&registration.json)?;
        self.call::<(i32,), ()>("register_config", (registration.id as i32,))?;
        self.registered.insert(registration.id);
        Ok(())
    }

    fn func<P: WasmParams, R: WasmResults>(
        &mut self,
        name: &'static str,
    ) -> Result<TypedFunc<P, R>, CallError> {
        self.instance
            .get_typed_func::<P, R>(&mut self.store, name)
            .map_err(
                |error| match self.instance.get_export(&mut self.store, name) {
                    Some(Extern::Func(_)) => CallError::InvalidOutput(format!(
                        "`{name}` has the wrong signature: {error}"
                    )),
                    _ => CallError::Unsupported(name),
                },
            )
    }

    fn call<P: WasmParams, R: WasmResults>(
        &mut self,
        name: &'static str,
        params: P,
    ) -> Result<R, CallError> {
        let func = self.func::<P, R>(name)?;
        func.call(&mut self.store, params).map_err(trap_error)
    }

    /// Calls a getter that leaves its result in the shared buffer and returns
    /// the result's length.
    fn call_getter<P: WasmParams>(
        &mut self,
        name: &'static str,
        params: P,
    ) -> Result<Vec<u8>, CallError> {
        let len = self.call::<P, i32>(name, params)?;
        self.read_shared(len)
    }

    fn call_getter_json<T: DeserializeOwned, P: WasmParams>(
        &mut self,
        name: &'static str,
        params: P,
    ) -> Result<T, CallError> {
        let bytes = self.call_getter(name, params)?;
        parse_json(&bytes)
    }

    /// Copies `bytes` into the guest's shared buffer.
    fn write_shared(&mut self, bytes: &[u8]) -> Result<(), CallError> {
        let len = i32::try_from(bytes.len()).map_err(|_| CallError::InputTooLarge {
            size: bytes.len(),
            max: i32::MAX as usize,
        })?;
        let ptr = self.call::<(i32,), i32>("clear_shared_bytes", (len,))?;
        self.memory
            .write(&mut self.store, ptr as u32 as usize, bytes)
            .map_err(|_| shared_buffer_outside_memory())
    }

    /// Copies `len` bytes out of the guest's shared buffer.
    fn read_shared(&mut self, len: i32) -> Result<Vec<u8>, CallError> {
        let len = u32::try_from(len)
            .map_err(|_| CallError::InvalidOutput(format!("negative length {len}")))?
            as usize;
        if len == 0 {
            return Ok(Vec::new());
        }
        let ptr = self.call::<(), i32>("get_shared_bytes_ptr", ())? as u32 as usize;
        // Checked before allocating, so a bogus length can't make the host
        // allocate more than the guest's memory.
        self.memory
            .data(&self.store)
            .get(ptr..ptr.saturating_add(len))
            .map(<[u8]>::to_vec)
            .ok_or_else(shared_buffer_outside_memory)
    }

    /// Replaces a generic trap with the limit that caused it, when the host
    /// knows it.
    fn classify(&self, error: CallError) -> CallError {
        let state = self.store.data();
        match error {
            CallError::Trap(_) if state.limiter.denied => CallError::MemoryLimit,
            // A Rust plugin writes its panic message to stderr before it traps.
            CallError::Trap(message) if !state.stderr.is_empty() => CallError::Trap(format!(
                "{message}; the plugin wrote: {}",
                String::from_utf8_lossy(&state.stderr).trim()
            )),
            error => error,
        }
    }
}

fn parse_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, CallError> {
    serde_json::from_slice(bytes).map_err(|error| CallError::InvalidOutput(error.to_string()))
}

fn to_json<T: Serialize>(value: &T) -> Result<Vec<u8>, CallError> {
    serde_json::to_vec(value).map_err(|error| CallError::InvalidOutput(error.to_string()))
}

fn shared_buffer_outside_memory() -> CallError {
    CallError::InvalidOutput("the shared buffer is outside memory".to_string())
}

fn instantiate_error(error: wasmtime::Error) -> LoadError {
    LoadError::Instantiate(error.to_string())
}

/// Converts a deadline to epoch ticks, at least one.
fn ticks(deadline: Duration) -> u64 {
    (deadline.as_millis() / TICK.as_millis()).max(1) as u64
}

fn trap_error(error: wasmtime::Error) -> CallError {
    match error.downcast_ref::<Trap>() {
        Some(Trap::Interrupt) => CallError::Deadline,
        Some(Trap::StackOverflow) => CallError::StackOverflow,
        Some(trap) => CallError::Trap(trap.to_string()),
        None => CallError::Trap(error.to_string()),
    }
}

/// Host-side state of one instance.
struct HostState {
    limiter: Limiter,
    stderr: Vec<u8>,
    max_stderr: usize,
    /// The buffer `host_write_buffer` copies into guest memory.
    host_buffer: Vec<u8>,
}

impl HostState {
    fn new(limits: &RuntimeLimits, max_memory: usize) -> Self {
        Self {
            limiter: Limiter {
                max_memory,
                denied: false,
            },
            stderr: Vec::new(),
            max_stderr: limits.max_stderr_bytes,
            host_buffer: Vec::new(),
        }
    }
}

/// Caps linear memory and records a denied growth, so an out-of-memory abort
/// is reported as [`CallError::MemoryLimit`] instead of a crash.
struct Limiter {
    max_memory: usize,
    denied: bool,
}

impl ResourceLimiter for Limiter {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let allowed = desired <= self.max_memory;
        if !allowed {
            self.denied = true;
        }
        Ok(allowed)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= 100_000)
    }
}

fn guest_memory(caller: &mut Caller<'_, HostState>) -> wasmtime::Result<Memory> {
    match caller.get_export("memory") {
        Some(Extern::Memory(memory)) => Ok(memory),
        _ => Err(wasmtime::Error::msg("no memory export")),
    }
}

/// Defines the imports a plugin may use: dprint's five host functions and
/// `env.fd_write`.
fn host_linker(engine: &Engine) -> wasmtime::Result<Linker<HostState>> {
    let mut linker = Linker::new(engine);

    // Cancellation is enforced by the epoch deadline; the cooperative signal
    // never fires.
    linker.func_wrap("dprint", "host_has_cancelled", || -> i32 { 0 })?;

    linker.func_wrap(
        "dprint",
        "host_write_buffer",
        |mut caller: Caller<'_, HostState>, pointer: i32| -> wasmtime::Result<()> {
            let buffer = std::mem::take(&mut caller.data_mut().host_buffer);
            let memory = guest_memory(&mut caller)?;
            memory.write(caller.as_context_mut(), pointer as u32 as usize, &buffer)?;
            Ok(())
        },
    )?;

    // Formatting embedded code through other plugins is not provided; the
    // guest receives an ordinary error and leaves the code as written.
    linker.func_wrap(
        "dprint",
        "host_format",
        |mut caller: Caller<'_, HostState>,
         _path_ptr: i32,
         _path_len: i32,
         _start: i32,
         _end: i32,
         _config_ptr: i32,
         _config_len: i32,
         _text_ptr: i32,
         _text_len: i32|
         -> i32 {
            caller.data_mut().host_buffer =
                b"Biome does not format embedded code through plugins".to_vec();
            2
        },
    )?;
    linker.func_wrap("dprint", "host_get_formatted_text", || -> i32 { 0 })?;
    linker.func_wrap(
        "dprint",
        "host_get_error_text",
        |caller: Caller<'_, HostState>| -> i32 { caller.data().host_buffer.len() as i32 },
    )?;

    linker.func_wrap(
        "env",
        "fd_write",
        |mut caller: Caller<'_, HostState>,
         _fd: i32,
         iovs: i32,
         iovs_len: i32,
         nwritten: i32|
         -> wasmtime::Result<i32> {
            // Host functions run outside the epoch deadline, so the work done
            // here is bounded by the number of iovecs, and bytes are copied
            // only while the stderr buffer has room.
            const MAX_IOVECS: u32 = 1024;
            let memory = guest_memory(&mut caller)?;
            let iovs_len = u32::try_from(iovs_len).unwrap_or(0);
            if iovs_len > MAX_IOVECS {
                return Err(wasmtime::Error::msg("fd_write: too many iovecs"));
            }
            let mut written: u32 = 0;
            for index in 0..iovs_len {
                let (data, state) = memory.data_and_store_mut(&mut caller);
                let offset = (iovs as u32 as usize).saturating_add(index as usize * 8);
                let iovec = data
                    .get(offset..offset.saturating_add(8))
                    .ok_or_else(|| wasmtime::Error::msg("fd_write: iovec outside memory"))?;
                let ptr = u32::from_le_bytes([iovec[0], iovec[1], iovec[2], iovec[3]]) as usize;
                let len = u32::from_le_bytes([iovec[4], iovec[5], iovec[6], iovec[7]]);
                let chunk = data
                    .get(ptr..ptr.saturating_add(len as usize))
                    .ok_or_else(|| wasmtime::Error::msg("fd_write: buffer outside memory"))?;
                let room = state.max_stderr.saturating_sub(state.stderr.len());
                state.stderr.extend(&chunk[..chunk.len().min(room)]);
                written = written.saturating_add(len);
            }
            memory.write(
                caller.as_context_mut(),
                nwritten as u32 as usize,
                &written.to_le_bytes(),
            )?;
            Ok(0)
        },
    )?;

    Ok(linker)
}

/// Advances the engine's epoch every [`TICK`] until the engine is dropped.
fn start_ticker(engine: &Engine) -> Result<(), LoadError> {
    let weak = engine.weak();
    thread::Builder::new()
        .name("biome-plugin-ticker".to_string())
        .spawn(move || {
            loop {
                thread::sleep(TICK);
                match weak.upgrade() {
                    Some(engine) => engine.increment_epoch(),
                    None => break,
                }
            }
        })
        .map(drop)
        .map_err(|error| {
            LoadError::Instantiate(format!("cannot start the deadline ticker: {error}"))
        })
}

#[cfg(test)]
#[path = "engine.tests.rs"]
mod tests;
