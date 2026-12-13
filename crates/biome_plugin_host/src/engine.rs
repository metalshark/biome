//! The WebAssembly runtime: compiles plugin modules, keeps a pool of
//! instances per plugin, and implements the host side of dprint's protocol
//! and of the lint extension.
//!
//! dprint instances are long-lived and stateful: a configuration is
//! reused across files until a different one is requested. The pool keeps that
//! model and drops an instance after any fault, after a fixed number of calls,
//! or when its memory grows past half the limit (or past what the module
//! needs to start, if that is more), so state left by one call cannot leak
//! into many later ones.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use biome_plugin_types::{
    Analysis, AnalysisCategory, ConfigIssue, LintInfo, LintInfoRequest, LintRequest,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use wasmtime::{
    AsContextMut, Caller, Config, Engine, Extern, Instance, Linker, Memory, Module,
    ResourceLimiter, Store, Trap, TypedFunc, WasmParams, WasmResults,
};

use crate::abi::WASI;
use crate::validate::{validate_analysis, validate_text_output};
use crate::{
    CallError, Capabilities, ConfigDiagnostic, FileMatching, LoadError, ModuleShape, PluginConfig,
    PluginInfo, RuntimeLimits,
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
        let shape = ModuleShape::inspect(bytes)?;
        let limits = self.inner.limits.for_module(&shape);
        let max_memory = limits.memory_max as u64;
        if shape.min_memory_bytes > max_memory {
            return Err(LoadError::Instantiate(format!(
                "the module needs {} bytes of memory to start, more than the limit of {max_memory} bytes",
                shape.min_memory_bytes
            )));
        }
        let module = Module::from_binary(&self.inner.engine, bytes).map_err(instantiate_error)?;
        let plugin = Arc::new(PluginInner {
            runtime: self.clone(),
            limits,
            module,
            shape,
            info: OnceLock::new(),
            license: OnceLock::new(),
            lint_info: OnceLock::new(),
            pool: Mutex::new(Vec::new()),
            next_config_id: AtomicU32::new(1),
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
    limits: RuntimeLimits,
    module: Module,
    shape: ModuleShape,
    info: OnceLock<PluginInfo>,
    license: OnceLock<String>,
    lint_info: OnceLock<Option<LintInfo>>,
    pool: Mutex<Vec<PluginInstance>>,
    next_config_id: AtomicU32,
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
            json: if self.inner.shape.legacy {
                to_json(&config.plugin)?
            } else {
                to_json(&config)?
            },
            global: self
                .inner
                .shape
                .legacy
                .then(|| to_json(&config.global))
                .transpose()?,
        });
        let deadline = self.inner.limits().load_deadline;
        let capabilities = self.inner.shape.capabilities;
        let (diagnostics, file_matching, issues) =
            self.inner
                .run(Some(&*registration), 0, deadline, |instance| {
                    if instance.legacy_buffer.is_some() {
                        return Ok((
                            instance.call_getter_json("get_config_diagnostics", ())?,
                            instance.call_getter_json("get_plugin_info", ())?,
                            Vec::new(),
                        ));
                    }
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

struct Registration {
    id: u32,
    json: Vec<u8>,
    global: Option<Vec<u8>>,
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

/// The result of formatting a file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FormatOutcome {
    /// The text is already formatted.
    Unchanged,
    /// The formatted text.
    Changed(String),
}

/// The result of linting a file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LintOutcome {
    /// The diagnostics the host kept.
    pub analysis: Analysis,
    /// The number of diagnostics past the host limit, which the host dropped.
    pub dropped: usize,
}

/// The result of applying fixes to a file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FixAllOutcome {
    /// The fixed text, or `None` when nothing changed.
    pub text: Option<String>,
    /// The diagnostics that remain after the fixes.
    pub analysis: Analysis,
}

/// The debug output a plugin can produce.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DebugKind {
    /// The plugin's syntax tree.
    Tree,
    /// The plugin's formatter intermediate representation.
    FormatterIr,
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

    /// Formats a whole file. `path` is relative to the workspace, with `/`
    /// separators.
    pub fn format(&self, path: &str, text: &str) -> Result<FormatOutcome, CallError> {
        self.format_with_overrides(path, text, None, &Map::new())
    }

    /// Formats the part of a file inside `start..end` (byte offsets) and
    /// returns the whole formatted text.
    pub fn format_range(
        &self,
        path: &str,
        text: &str,
        start: u32,
        end: u32,
    ) -> Result<FormatOutcome, CallError> {
        self.format_with_overrides(path, text, Some((start, end)), &Map::new())
    }

    /// Formats a file, or the part of it inside `range`, with `overrides`
    /// taking the place of the plugin options of the same keys for this call
    /// only, as dprint's per-file override configuration does.
    pub fn format_with_overrides(
        &self,
        path: &str,
        text: &str,
        range: Option<(u32, u32)>,
        overrides: &Map<String, Value>,
    ) -> Result<FormatOutcome, CallError> {
        if range.is_some() && !self.plugin.supports_range_formatting() {
            return Err(CallError::Unsupported("format_range"));
        }
        if let Some((start, end)) = range
            && text.get(start as usize..end as usize).is_none()
        {
            return Err(CallError::InvalidRange { start, end });
        }
        let overrides = if overrides.is_empty() {
            None
        } else {
            Some(to_json(overrides)?)
        };
        let id = self.registration.id as i32;
        self.run(Work::Format, text, |instance| {
            if let Some(overrides) = &overrides {
                instance.write_shared(overrides)?;
                instance.call::<(), ()>("set_override_config", ())?;
            }
            instance.write_input(path, None, text)?;
            let code = match range {
                Some((start, end)) => instance
                    .call::<(i32, i32, i32), i32>("format_range", (id, start as i32, end as i32))?,
                None => instance.format(id)?,
            };
            match code {
                0 => Ok(FormatOutcome::Unchanged),
                1 => {
                    let bytes = instance.call_getter("get_formatted_text", ())?;
                    Ok(FormatOutcome::Changed(validate_text_output(
                        bytes,
                        text.len(),
                    )?))
                }
                2 => Err(instance.error_text()),
                code => Err(invalid_code("format", code)),
            }
        })
    }

    /// Returns the syntax errors of a file as structured diagnostics.
    ///
    /// Uses `lint` with the `syntax` category when the plugin has the lint
    /// extension, and `get_syntax_diagnostics` after `format` otherwise. A
    /// plain dprint plugin reports a parse error as a failed format, which
    /// this returns as [`CallError::Failure`].
    pub fn syntax_diagnostics(&self, path: &str, text: &str) -> Result<Analysis, CallError> {
        self.syntax_diagnostics_with_counts(path, text, false)
            .map(|outcome| outcome.analysis)
    }

    /// Includes diagnostics omitted by the host limit in the skipped count.
    pub fn syntax_diagnostics_with_counts(
        &self,
        path: &str,
        text: &str,
        actions: bool,
    ) -> Result<LintOutcome, CallError> {
        let capabilities = self.capabilities();
        if capabilities.lint {
            let request = LintRequest::default()
                .with_categories(vec![AnalysisCategory::Syntax])
                .with_actions(actions);
            // Rule diagnostics in the answer to a syntax request are dropped,
            // so they can't block formatting as syntax errors.
            let mut outcome = self.lint(path, text, &request)?;
            outcome.analysis.diagnostics.retain(|diagnostic| {
                diagnostic
                    .category
                    .as_deref()
                    .is_none_or(|category| category == "parse")
            });
            return Ok(outcome);
        }
        let id = self.registration.id as i32;
        let max = self.plugin.inner.limits().max_diagnostics;
        self.run(Work::Format, text, |instance| {
            instance.write_input(path, None, text)?;
            let code = instance.format(id)?;
            match code {
                0 | 1 => {
                    if code == 1 {
                        instance.call_getter("get_formatted_text", ())?;
                    }
                    if capabilities.syntax_diagnostics {
                        instance.analysis_getter("get_syntax_diagnostics", text, max)
                    } else {
                        Ok(LintOutcome::default())
                    }
                }
                2 => {
                    let error = instance.error_text();
                    if capabilities.syntax_diagnostics {
                        let outcome =
                            instance.analysis_getter("get_syntax_diagnostics", text, max)?;
                        if !outcome.analysis.diagnostics.is_empty() {
                            return Ok(outcome);
                        }
                    }
                    Err(error)
                }
                code => Err(invalid_code("format", code)),
            }
        })
    }

    /// Runs the plugin's lint rules and assist actions on a file.
    ///
    /// The host sets the `version` of the request it sends, and lowers its
    /// `maxDiagnostics` to the host limit.
    pub fn lint(
        &self,
        path: &str,
        text: &str,
        request: &LintRequest,
    ) -> Result<LintOutcome, CallError> {
        if !self.capabilities().lint {
            return Err(CallError::Unsupported("lint"));
        }
        let id = self.registration.id as i32;
        let (request, max) = self.request_json(request, text)?;
        self.run(Work::Analysis, text, |instance| {
            instance.write_input(path, Some(&request), text)?;
            match instance.call::<(i32,), i32>("lint", (id,))? {
                0 => Ok(LintOutcome::default()),
                1 => instance.analysis_getter("get_lint_diagnostics", text, max),
                2 => Err(instance.error_text()),
                code => Err(invalid_code("lint", code)),
            }
        })
    }

    /// Applies the fixes selected by the request's `fixMode` to a file. The
    /// request is sent as in [`Self::lint`].
    pub fn fix_all(
        &self,
        path: &str,
        text: &str,
        request: &LintRequest,
    ) -> Result<FixAllOutcome, CallError> {
        if !self.capabilities().fix_all {
            return Err(CallError::Unsupported("fix_all"));
        }
        let id = self.registration.id as i32;
        let (request, max) = self.request_json(request, text)?;
        self.run(Work::Analysis, text, |instance| {
            instance.write_input(path, Some(&request), text)?;
            match instance.call::<(i32,), i32>("fix_all", (id,))? {
                0 => {
                    let analysis = instance
                        .analysis_getter("get_lint_diagnostics", text, max)?
                        .analysis;
                    Ok(FixAllOutcome {
                        text: None,
                        analysis,
                    })
                }
                1 => {
                    let bytes = instance.call_getter("get_fixed_text", ())?;
                    let fixed = validate_text_output(bytes, text.len())?;
                    let analysis = instance
                        .analysis_getter("get_lint_diagnostics", &fixed, max)?
                        .analysis;
                    Ok(FixAllOutcome {
                        text: Some(fixed),
                        analysis,
                    })
                }
                2 => Err(instance.error_text()),
                code => Err(invalid_code("fix_all", code)),
            }
        })
    }

    /// Returns debug output for a file.
    pub fn debug(&self, kind: DebugKind, path: &str, text: &str) -> Result<String, CallError> {
        let capabilities = self.capabilities();
        let (export, work, supported) = match kind {
            DebugKind::Tree => ("debug_tree", Work::Analysis, capabilities.debug_tree),
            DebugKind::FormatterIr => (
                "debug_formatter_ir",
                Work::Format,
                capabilities.debug_formatter_ir,
            ),
        };
        if !supported {
            return Err(CallError::Unsupported(export));
        }
        let id = self.registration.id as i32;
        let (request, _) = self.request_json(&LintRequest::default(), text)?;
        self.run(work, text, |instance| {
            instance.write_input(path, Some(&request), text)?;
            match instance.call::<(i32,), i32>(export, (id,))? {
                1 => {
                    let bytes = instance.call_getter("get_debug_text", ())?;
                    Ok(String::from_utf8_lossy(&bytes).into_owned())
                }
                2 => Err(instance.error_text()),
                code => Err(invalid_code(export, code)),
            }
        })
    }

    fn capabilities(&self) -> Capabilities {
        self.plugin.inner.shape.capabilities
    }

    fn request_json(
        &self,
        request: &LintRequest,
        text: &str,
    ) -> Result<(Vec<u8>, usize), CallError> {
        for range in &request.ranges {
            let (start, end) = (range.start(), range.end());
            if text.get(start as usize..end as usize).is_none() {
                return Err(CallError::InvalidRange { start, end });
            }
        }
        // The host always states the version it speaks, and the limit past
        // which it drops diagnostics, so the guest can stop there.
        let limit = u32::try_from(self.plugin.inner.limits().max_diagnostics).unwrap_or(u32::MAX);
        let mut request = request.clone();
        request.version = Some(self.plugin.inner.shape.lint_version.unwrap_or(1));
        let max = request.max_diagnostics.map_or(limit, |own| own.min(limit));
        request.max_diagnostics = Some(max);
        Ok((to_json(&request)?, max as usize))
    }

    /// The memory limit of a call of kind `work` on `input_bytes` of input.
    fn memory_for(&self, work: Work, input_bytes: usize) -> usize {
        let per_byte = self.plugin.lint_info().map(|info| match work {
            Work::Format => info.resolved_format_memory_per_input_byte(),
            Work::Analysis => info.memory_per_input_byte,
        });
        self.plugin.inner.limits().memory_for_input(
            self.plugin.inner.memory_floor(),
            input_bytes,
            per_byte,
        )
    }

    fn run<R>(
        &self,
        work: Work,
        text: &str,
        job: impl Fn(&mut PluginInstance) -> Result<R, CallError> + Sync,
    ) -> Result<R, CallError>
    where
        R: Send,
    {
        let limits = self.plugin.inner.limits();
        if text.len() > limits.max_input_bytes {
            return Err(CallError::InputTooLarge {
                size: text.len(),
                max: limits.max_input_bytes,
            });
        }
        let memory = self.memory_for(work, text.len());
        self.plugin
            .inner
            .run(Some(&*self.registration), memory, limits.call_deadline, job)
    }
}

/// The kind of call, which decides the memory the guest gets per input byte.
#[derive(Clone, Copy)]
enum Work {
    Format,
    Analysis,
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
                    && instance.store.data().limiter.allocated <= pool_ceiling;
                (result, keep.then_some(instance))
            };

        let pooled = {
            let mut pool = self.pool.lock();
            let id = registration.map(|config| config.id);
            match pool
                .iter()
                .rposition(|instance| instance.active_config == id)
            {
                Some(index) => Some(pool.swap_remove(index)),
                None => pool.pop(),
            }
        };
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
        &self.limits
    }

    fn memory_floor(&self) -> usize {
        self.limits().memory_floor(self.shape.min_memory_bytes)
    }

    fn instantiate(&self) -> Result<PluginInstance, CallError> {
        let runtime = &self.runtime.inner;
        let mut store = Store::new(
            &runtime.engine,
            HostState::new(self.limits(), self.memory_floor()),
        );
        store.limiter(|state| &mut state.limiter);
        store.set_epoch_deadline(ticks(self.limits().load_deadline));
        store.epoch_deadline_trap();
        let instance = runtime
            .linker
            .instantiate(&mut store, &self.module)
            .map_err(trap_error)?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or(CallError::Unsupported("memory"))?;
        let mut instance = PluginInstance {
            store,
            instance,
            memory,
            legacy_buffer: None,
            active_config: None,
            calls: 0,
        };
        if self.shape.has_initialize {
            instance.call::<(), ()>("_initialize", ())?;
        }
        if self.shape.legacy {
            let version = instance.call::<(), u32>("get_plugin_schema_version", ())?;
            if version != 3 {
                return Err(CallError::InvalidOutput(format!(
                    "expected dprint schema 3, got {version}"
                )));
            }
            let size = instance.call::<(), u32>("get_wasm_memory_buffer_size", ())?;
            instance.legacy_buffer = Some(NonZeroUsize::new(size as usize).ok_or_else(|| {
                CallError::InvalidOutput("empty schema 3 transfer buffer".into())
            })?);
        }
        Ok(instance)
    }
}

/// One instance of a plugin module with its own memory and active configuration.
struct PluginInstance {
    store: Store<HostState>,
    instance: Instance,
    memory: Memory,
    legacy_buffer: Option<NonZeroUsize>,
    active_config: Option<u32>,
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

    // Some schema 4 plugins accept configuration IDs but keep only one
    // configuration. Release the old one before registering its replacement.
    fn ensure_registered(&mut self, registration: &Registration) -> Result<(), CallError> {
        if self.active_config == Some(registration.id) {
            return Ok(());
        }
        let previous = self.active_config.take();
        if let Some(global) = &registration.global {
            self.write_shared(global)?;
            self.call::<(), ()>("set_global_config", ())?;
            self.write_shared(&registration.json)?;
            self.call::<(), ()>("set_plugin_config", ())?;
        } else {
            if let Some(id) = previous
                && let Err(error) = self.call::<_, ()>("release_config", (id,))
                && !matches!(error, CallError::Unsupported(_))
            {
                return Err(error);
            }
            self.write_shared(&registration.json)?;
            self.call::<(i32,), ()>("register_config", (registration.id as i32,))?;
        }
        self.active_config = Some(registration.id);
        Ok(())
    }

    fn format(&mut self, id: i32) -> Result<i32, CallError> {
        if self.legacy_buffer.is_some() {
            self.call("format", ())
        } else {
            self.call("format", (id,))
        }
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

    fn analysis_getter(
        &mut self,
        name: &'static str,
        text: &str,
        max: usize,
    ) -> Result<LintOutcome, CallError> {
        let bytes = self.call_getter(name, ())?;
        if bytes.is_empty() {
            return Ok(LintOutcome::default());
        }
        let analysis = parse_json(&bytes)?;

        let (analysis, dropped) = validate_analysis(analysis, text, max)?;
        Ok(LintOutcome { analysis, dropped })
    }

    fn error_text(&mut self) -> CallError {
        match self.call_getter("get_error_text", ()) {
            Ok(bytes) => CallError::Failure(String::from_utf8_lossy(&bytes).into_owned()),
            Err(error) => error,
        }
    }

    /// Sends the input of a file operation: the path, then the lint request
    /// when given, then the text.
    fn write_input(
        &mut self,
        path: &str,
        request: Option<&[u8]>,
        text: &str,
    ) -> Result<(), CallError> {
        self.write_shared(path.as_bytes())?;
        self.call::<(), ()>("set_file_path", ())?;
        if let Some(request) = request {
            self.write_shared(request)?;
            self.call::<(), ()>("set_lint_request", ())?;
        }
        self.write_shared(text.as_bytes())
    }

    /// Copies `bytes` into the guest's shared buffer.
    fn write_shared(&mut self, bytes: &[u8]) -> Result<(), CallError> {
        let len = i32::try_from(bytes.len()).map_err(|_| CallError::InputTooLarge {
            size: bytes.len(),
            max: i32::MAX as usize,
        })?;
        if let Some(size) = self.legacy_buffer {
            self.call::<_, ()>("clear_shared_bytes", (len,))?;
            for chunk in bytes.chunks(size.get()) {
                let ptr = self.call::<(), u32>("get_wasm_memory_buffer", ())?;
                self.memory
                    .write(&mut self.store, ptr as usize, chunk)
                    .map_err(|_| shared_buffer_outside_memory())?;
                self.call::<_, ()>("add_to_shared_bytes_from_buffer", (chunk.len() as u32,))?;
            }
            return Ok(());
        }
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
        if let Some(size) = self.legacy_buffer {
            if len > self.memory_size() {
                return Err(shared_buffer_outside_memory());
            }
            let mut bytes = vec![0; len];
            for (index, chunk) in bytes.chunks_mut(size.get()).enumerate() {
                self.call::<_, ()>(
                    "set_buffer_with_shared_bytes",
                    ((index * size.get()) as u32, chunk.len() as u32),
                )?;
                let ptr = self.call::<(), u32>("get_wasm_memory_buffer", ())?;
                self.memory
                    .read(&self.store, ptr as usize, chunk)
                    .map_err(|_| shared_buffer_outside_memory())?;
            }
            return Ok(bytes);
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
    LoadError::Instantiate(format!("{error:#}"))
}

/// Converts a deadline to epoch ticks, at least one.
fn ticks(deadline: Duration) -> u64 {
    (deadline.as_millis() / TICK.as_millis()).max(1) as u64
}

fn invalid_code(export: &str, code: i32) -> CallError {
    CallError::InvalidOutput(format!("`{export}` returned the unknown code {code}"))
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
}

impl HostState {
    fn new(limits: &RuntimeLimits, max_memory: usize) -> Self {
        Self {
            limiter: Limiter {
                max_memory,
                allocated: 0,
                before_growth: 0,
                denied: false,
            },
            stderr: Vec::new(),
            max_stderr: limits.max_stderr_bytes,
        }
    }
}

/// Shares one budget across linear memory and the Wasm GC heap. A denied growth
/// is recorded so an out-of-memory abort is reported as [`CallError::MemoryLimit`].
struct Limiter {
    max_memory: usize,
    allocated: usize,
    before_growth: usize,
    denied: bool,
}

impl ResourceLimiter for Limiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let growth = desired.saturating_sub(current);
        if growth > self.max_memory.saturating_sub(self.allocated) {
            self.denied = true;
            return Ok(false);
        }
        self.before_growth = self.allocated;
        self.allocated += growth;
        Ok(true)
    }

    fn memory_grow_failed(&mut self, _error: wasmtime::Error) -> wasmtime::Result<()> {
        self.allocated = self.before_growth;
        Ok(())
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

mod wasi;
fn host_linker(engine: &Engine) -> wasmtime::Result<Linker<HostState>> {
    let mut linker = Linker::new(engine);

    // Cancellation is enforced by the epoch deadline; the cooperative signal
    // never fires.
    linker.func_wrap("dprint", "host_has_cancelled", || -> i32 { 0 })?;

    // With no embedded formatter, dprint expects "unchanged" (0). Returning
    // an error here can abort formatting of the enclosing document.
    linker.func_wrap(
        "dprint",
        "host_format",
        |_: i32, _: i32, _: i32, _: i32, _: i32, _: i32, _: i32, _: i32| -> i32 { 0 },
    )?;
    linker.func_wrap("dprint", "host_get_formatted_text", || -> i32 { 0 })?;
    linker.func_wrap("dprint", "host_get_error_text", || -> i32 { 0 })?;
    linker.func_wrap("dprint", "host_write_buffer", |_: i32| {})?;

    wasi::link(&mut linker)?;
    for namespace in ["env", WASI] {
        linker.func_wrap(
            namespace,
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
    }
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
