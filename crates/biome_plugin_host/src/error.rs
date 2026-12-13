use std::fmt;

/// Why a plugin module could not be loaded.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum LoadError {
    /// The module is larger than the host accepts.
    TooLarge { size: usize, max: usize },
    /// The bytes are not a valid WebAssembly module.
    Malformed(String),
    /// The module exports no `dprint_plugin_version_<N>` function.
    NoSchemaMarker,
    /// The module speaks a dprint plugin schema that the host does not support.
    UnsupportedSchema { version: u32 },
    /// An export starts like a version marker but does not end in a number.
    InvalidMarker { name: String },
    /// A function or memory that the protocol requires is not exported.
    MissingExport { name: &'static str },
    /// The module imports something that the host does not provide.
    UnsupportedImport { module: String, name: String },
    /// The module is a command (it exports `_start` without `_initialize`).
    CommandModule,
    /// The module has a start function, which would run code during loading.
    StartSection,
    /// The module declares more than one memory.
    MultipleMemories,
    /// An action is exported without the getter that returns its result.
    CapabilityClash {
        action: &'static str,
        missing: &'static str,
    },
    /// The runtime could not compile or instantiate the module.
    Instantiate(String),
    /// A call made while loading failed or returned invalid data.
    Info(String),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { size, max } => write!(
                f,
                "the plugin module is {size} bytes, which is more than the limit of {max} bytes"
            ),
            Self::Malformed(reason) => write!(f, "the plugin is not a valid WebAssembly module: {reason}"),
            Self::NoSchemaMarker => f.write_str(
                "the plugin is not a dprint plugin: it exports no `dprint_plugin_version_<N>` function",
            ),
            Self::UnsupportedSchema { version } if *version < 4 => write!(
                f,
                "the plugin uses dprint plugin schema {version}, which is too old; update the plugin"
            ),
            Self::UnsupportedSchema { version } => write!(
                f,
                "the plugin uses dprint plugin schema {version}, which is newer than this version of Biome supports"
            ),
            Self::InvalidMarker { name } => write!(f, "the plugin exports `{name}`, which is not a valid version marker"),
            Self::MissingExport { name } => write!(f, "the plugin does not export `{name}`"),
            Self::UnsupportedImport { module, name } => {
                write!(f, "the plugin imports `{module}.{name}`, which Biome does not provide")
            }
            Self::CommandModule => f.write_str(
                "the plugin is a command module: it exports `_start` without `_initialize`",
            ),
            Self::StartSection => f.write_str("the plugin has a start function, which is not allowed"),
            Self::MultipleMemories => f.write_str("the plugin declares more than one memory"),
            Self::CapabilityClash { action, missing } => {
                write!(f, "the plugin exports `{action}` without `{missing}`")
            }
            Self::Instantiate(reason) => write!(f, "the plugin could not be instantiated: {reason}"),
            Self::Info(reason) => write!(f, "the plugin returned invalid information: {reason}"),
        }
    }
}

impl std::error::Error for LoadError {}

/// Why a call into a plugin failed.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CallError {
    /// The plugin reported an error, such as a file that does not parse. This
    /// is an ordinary outcome, not a fault of the plugin.
    Failure(String),
    /// The requested byte range is not a valid UTF-8 slice of the input.
    InvalidRange { start: u32, end: u32 },
    /// The input is larger than the host sends to a plugin.
    InputTooLarge { size: usize, max: usize },
    /// The plugin did not finish within the time limit.
    Deadline,
    /// The plugin needed more memory than the limit allows.
    MemoryLimit,
    /// The plugin overflowed its stack.
    StackOverflow,
    /// The plugin trapped (crashed).
    Trap(String),
    /// The plugin returned data that breaks the protocol.
    InvalidOutput(String),
    /// The plugin does not export a function the call needs.
    Unsupported(&'static str),
}

impl CallError {
    /// Returns whether the instance that produced the error must be dropped
    /// instead of serving the next call.
    pub const fn poisons_instance(&self) -> bool {
        !matches!(
            self,
            Self::Failure(_)
                | Self::InvalidRange { .. }
                | Self::InputTooLarge { .. }
                | Self::Unsupported(_)
        )
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failure(message) => f.write_str(message),
            Self::InvalidRange { start, end } => write!(
                f,
                "the byte range {start}..{end} is not a valid UTF-8 slice of the file"
            ),
            Self::InputTooLarge { size, max } => write!(
                f,
                "the file is {size} bytes, which is more than the plugin limit of {max} bytes"
            ),
            Self::Deadline => f.write_str("the plugin did not finish within the time limit"),
            Self::MemoryLimit => f.write_str("the plugin needed more memory than the limit allows"),
            Self::StackOverflow => f.write_str("the plugin overflowed its stack"),
            Self::Trap(reason) => write!(f, "the plugin crashed: {reason}"),
            Self::InvalidOutput(reason) => {
                write!(f, "the plugin returned invalid output: {reason}")
            }
            Self::Unsupported(export) => write!(f, "the plugin does not support `{export}`"),
        }
    }
}

impl std::error::Error for CallError {}
