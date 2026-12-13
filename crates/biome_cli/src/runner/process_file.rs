use crate::CliDiagnostic;
use crate::cli_options::CliOptions;
use crate::runner::crawler::CrawlerContext;
use crate::runner::diagnostics::{ResultExt, ResultIoExt, UnhandledDiagnostic};
use crate::runner::execution::Execution;
use biome_console::{Console, ConsoleExt};
use biome_diagnostics::{
    Diagnostic, DiagnosticExt, DiagnosticTags, Error, LineIndexBuf, PrintDiagnostic, Severity,
    SourceCode, category,
};
use biome_fs::{BiomePath, File, FileSystem, OpenOptions, resolve_symbolic_link_target};
use biome_languages::DocumentFileSource;
use biome_service::diagnostics::FileTooLarge;
use biome_service::projects::ProjectKey;
use biome_service::workspace::FileGuard;
use biome_service::workspace::{
    FeaturesSupported, FileContent, FileExistsParams, FileFeaturesResult, IgnoreKind,
    OpenFileParams, ProcessFileResult, SupportKind, SupportsFeatureParams,
};
use biome_service::{Workspace, WorkspaceError};
use std::sync::Arc;

pub(crate) type SharedSource = Arc<SourceCode<String, LineIndexBuf>>;

pub(crate) fn shared_source(text: String) -> SharedSource {
    Arc::new(SourceCode {
        text,
        line_starts: None,
    })
}

#[derive(Debug)]
pub(crate) struct ChangedFile {
    pub(crate) path: BiomePath,
    pub(crate) content: SharedSource,
    pub(crate) version: i32,
}

#[derive(Debug)]
pub(crate) enum FileStatus {
    /// File changed and it was a success
    Changed(Option<ChangedFile>),
    /// File unchanged, and it was a success
    Unchanged,
    /// While handling the file, something happened
    Message(Message),
    /// A match was found while searching a file
    SearchResult(usize, Message),
    /// File ignored, it should not be count as "handled"
    Ignored,
    /// Files that belong to other tools and shouldn't be touched
    Protected(String),
}

#[derive(Debug)]
pub(crate) enum MessageStat {
    Changed,
    Unchanged,
    Matches(usize),
    Skipped,
}

/// Wrapper type for messages that can be printed during the traversal process
#[derive(Debug)]
pub(crate) enum Message {
    Stats(MessageStat),
    SkippedFixes {
        /// Suggested fixes skipped during the lint traversal
        skipped_suggested_fixes: u32,
    },
    Failure,
    Error {
        diagnostic: Error,
        is_traversal_error: bool,
    },
    Diagnostics {
        file_path: String,
        content: Option<SharedSource>,
        diagnostics: Vec<Error>,
        skipped_diagnostics: u32,
        /// Total number of errors returned by the workspace (may exceed diagnostics.len()
        /// when max_diagnostics caps the serialized output).
        errors: usize,
        /// Total number of warnings returned by the workspace.
        warnings: usize,
        /// Total number of infos returned by the workspace.
        infos: usize,
    },
    Diff {
        file_name: String,
        old: SharedSource,
        new: String,
        diff_kind: DiffKind,
    },
}

#[derive(Debug)]
pub(crate) enum DiffKind {
    Format,
}

impl<D> From<D> for Message
where
    Error: From<D>,
    D: std::fmt::Debug,
{
    fn from(err: D) -> Self {
        Self::Error {
            diagnostic: Error::from(err),
            is_traversal_error: false,
        }
    }
}

/// The return type for [crate::execute::process_file::process_file], with the following semantics:
/// - `Ok(Success)` means the operation was successful (the file is added to
///   the `processed` counter)
/// - `Ok(Message(_))` means the operation was successful but a message still
///   needs to be printed (eg. the diff when not in CI or write mode)
/// - `Ok(Ignored)` means the file was ignored (the file is not added to the
///   `processed` or `skipped` counters)
/// - `Err(_)` means the operation failed and the file should be added to the
///   `skipped` counter
pub(crate) type FileResult = Result<FileStatus, Message>;

pub(crate) struct ProcessStdinFilePayload<'a> {
    pub(crate) biome_path: &'a BiomePath,
    pub(crate) content: &'a str,
    pub(crate) project_key: ProjectKey,
    pub(crate) workspace: &'a dyn Workspace,
    pub(crate) console: &'a mut dyn Console,
    pub(crate) cli_options: &'a CliOptions,
    pub(crate) execution: &'a dyn Execution,
    pub(crate) skip_ignore_check: bool,
}

pub(crate) fn document_file_source(
    fs: &dyn FileSystem,
    biome_path: &BiomePath,
) -> DocumentFileSource {
    let source = DocumentFileSource::from_path(biome_path.as_path(), false);
    if source != DocumentFileSource::Unknown {
        return source;
    }

    resolve_symbolic_link_target(fs, biome_path.as_path())
        .ok()
        .flatten()
        .map_or(source, |target| {
            DocumentFileSource::from_path(&target, false)
        })
}

pub(crate) fn print_stdin_diagnostics(
    console: &mut dyn Console,
    cli_options: &CliOptions,
    biome_path: &BiomePath,
    source: &str,
    diagnostics: Vec<biome_diagnostics::serde::Diagnostic>,
) {
    for diagnostic in diagnostics {
        let diagnostic = Error::from(diagnostic)
            .with_file_path(biome_path.to_string())
            .with_file_source_code(source);
        if diagnostic.tags().is_verbose() {
            if cli_options.verbose {
                console.error(biome_console::markup! {{PrintDiagnostic::verbose(&diagnostic)}});
            }
        } else {
            console.error(biome_console::markup! {{PrintDiagnostic::simple(&diagnostic)}});
        }
    }
}

pub(crate) trait ProcessFile: Send + Sync + std::panic::RefUnwindSafe {
    fn process_file<Ctx>(
        ctx: &Ctx,
        workspace_file: &mut WorkspaceFile,
        features_supported: &FeaturesSupported,
        max_diagnostics: u32,
        diagnostic_level: Severity,
    ) -> Result<FileStatus, Message>
    where
        Ctx: CrawlerContext;

    fn process_std_in(payload: ProcessStdinFilePayload) -> Result<(), CliDiagnostic>;

    fn execute<Ctx>(
        ctx: &Ctx,
        biome_path: &BiomePath,
        max_diagnostics: u32,
        diagnostic_level: Severity,
    ) -> FileResult
    where
        Ctx: CrawlerContext,
    {
        let file_features = if let Some(file_features) = ctx.get_file_features(biome_path) {
            file_features
        } else {
            let FileFeaturesResult {
                features_supported: file_features,
            } = ctx
                .workspace()
                .file_features(SupportsFeatureParams {
                    project_key: ctx.project_key(),
                    path: biome_path.clone(),
                    features: ctx.execution().wanted_features(),
                    inline_config: None,
                    skip_ignore_check: false,
                    not_requested_features: ctx.execution().not_requested_features(),
                    ignore_kind: IgnoreKind::Ancestors,
                })
                .with_file_path_and_code_and_tags(
                    biome_path.to_string(),
                    category!("fs/missingHandler"),
                    DiagnosticTags::VERBOSE,
                )?;

            file_features
        };

        // first we stop if there are some files that don't have ALL features enabled, e.g. images, fonts, etc.
        if file_features.is_ignored() || file_features.is_not_enabled() {
            return Ok(FileStatus::Ignored);
        } else if file_features.is_not_supported()
            || !document_file_source(ctx.fs(), biome_path).is_readable()
        {
            return Err(Message::from(
                UnhandledDiagnostic.with_file_path(biome_path.to_string()),
            ));
        }

        // then we pick the specific features for this file
        let unsupported_reason = ctx.execution().supports_kind(&file_features);

        if let Some(reason) = unsupported_reason {
            match reason {
                SupportKind::FileNotSupported => {
                    return Err(Message::from(
                        UnhandledDiagnostic.with_file_path(biome_path.to_string()),
                    ));
                }
                SupportKind::FeatureNotEnabled
                | SupportKind::Ignored
                | SupportKind::NotRequested => {
                    return Ok(FileStatus::Ignored);
                }
                SupportKind::Protected => {
                    return Ok(FileStatus::Protected(biome_path.to_string()));
                }
                SupportKind::Supported => {}
            };
        }

        let mut workspace_file = WorkspaceFile::new(ctx, biome_path.clone())?;
        let result = workspace_file.guard().check_file_size()?;
        if result.is_too_large() {
            ctx.push_diagnostic(
                FileTooLarge::from(result)
                    .with_file_path(workspace_file.path.to_string())
                    .with_category(ctx.execution().as_diagnostic_category()),
            );
            return Ok(FileStatus::Ignored);
        }

        Self::process_file(
            ctx,
            &mut workspace_file,
            &file_features,
            max_diagnostics,
            diagnostic_level,
        )
    }

    fn should_skip_ignore_check(biome_path: &BiomePath, workspace: &dyn Workspace) -> bool {
        !workspace.fs().path_exists(biome_path.as_path())
    }
}

impl ProcessFile for () {
    fn process_file<Ctx>(
        _: &Ctx,
        _: &mut WorkspaceFile,
        _: &FeaturesSupported,
        _: u32,
        _: Severity,
    ) -> Result<FileStatus, Message>
    where
        Ctx: CrawlerContext,
    {
        Ok(FileStatus::Unchanged)
    }

    fn process_std_in(_payload: ProcessStdinFilePayload) -> Result<(), CliDiagnostic> {
        Ok(())
    }
}

/// Holds the scanned workspace document and the filesystem handle for a processed file.
pub(crate) struct WorkspaceFile<'ctx, 'app> {
    guard: FileGuard<'app, dyn Workspace + 'ctx>,
    file: Box<dyn File>,
    synchronize_workspace: bool,
    pub(crate) path: BiomePath,
}

impl<'ctx, 'app> WorkspaceFile<'ctx, 'app> {
    /// Opens the filesystem file and borrows the document created by the scan.
    pub(crate) fn new<Ctx>(ctx: &'ctx Ctx, path: BiomePath) -> Result<Self, Error>
    where
        Ctx: CrawlerContext,
    {
        let open_options = OpenOptions::default()
            .read(true)
            .write(ctx.execution().requires_write_access());

        let mut file = ctx
            .fs()
            .open_with_options(path.as_path(), open_options)
            .with_file_path(path.to_string())?;

        if ctx.workspace().file_exists(FileExistsParams {
            file_path: path.clone(),
        })? {
            let guard = FileGuard::borrowed(ctx.workspace(), ctx.project_key(), path.clone())
                .with_file_path_and_code(path.to_string(), category!("internalError/fs"))?;
            Ok(Self {
                guard,
                path,
                file,
                synchronize_workspace: ctx.synchronize_workspace(),
            })
        } else {
            let guard = FileGuard::new(ctx.workspace(), ctx.project_key(), path.clone())
                .with_file_path_and_code(path.to_string(), category!("internalError/fs"))?;
            let mut input = String::new();
            file.read_to_string(&mut input)
                .with_file_path(path.to_string())?;
            ctx.workspace().open_file(OpenFileParams {
                project_key: ctx.project_key(),
                document_file_source: None,
                path: path.clone(),
                content: FileContent::from_client(input),
                persist_node_cache: false,
                inline_config: None,
                editor_features: None,
            })?;
            // The guard closes this document before the crawler synchronizes writes.
            Ok(Self {
                guard,
                path,
                file,
                synchronize_workspace: false,
            })
        }
    }

    pub(crate) fn guard(&self) -> &FileGuard<'app, dyn Workspace + 'ctx> {
        &self.guard
    }

    pub(crate) fn input(&self) -> Result<String, WorkspaceError> {
        self.guard().get_file_content()
    }

    pub(crate) fn finish_processing(
        &mut self,
        ctx: &impl CrawlerContext,
        result: ProcessFileResult,
    ) -> FileResult {
        let format = ctx.execution().is_format();
        let diagnostics: Vec<_> = result
            .diagnostics
            .into_iter()
            .filter(|diagnostic| !format || diagnostic.severity() >= Severity::Error)
            .map(Error::from)
            .collect();
        let has_diagnostics = !diagnostics.is_empty();
        let report = |content| {
            if format || has_diagnostics || result.skipped_diagnostics > 0 {
                ctx.push_message(Message::Diagnostics {
                    file_path: self.path.to_string(),
                    content,
                    diagnostics,
                    skipped_diagnostics: result.skipped_diagnostics as u32,
                    errors: result.errors,
                    warnings: result.warnings,
                    infos: result.infos,
                });
            }
            if result.format_with_errors_disabled && !format {
                ctx.push_message(Message::from(
                    WorkspaceError::format_with_errors_disabled()
                        .with_file_path(self.path.to_string()),
                ));
            }
        };

        let blocked = format && result.format_with_errors_disabled;
        let status = if !blocked
            && ctx.execution().requires_write_access()
            && let Some(output) = result.output
        {
            let written = self
                .file
                .set_content(output.as_bytes())
                .with_file_path(self.path.to_string());
            let sync = written.is_ok()
                && !result.format_with_errors_disabled
                && self.synchronize_workspace;
            // Diagnostics still refer to the transformed text if the write fails.
            let changed = if sync {
                let content = shared_source(output);
                report(has_diagnostics.then(|| Arc::clone(&content)));
                Some(ChangedFile {
                    path: self.path.clone(),
                    content,
                    version: self.file.file_version(),
                })
            } else {
                report(has_diagnostics.then(|| shared_source(output)));
                None
            };
            written?;
            FileStatus::Changed(changed)
        } else {
            let input = if has_diagnostics {
                Some(shared_source(self.input()?))
            } else {
                None
            };
            report(input.clone());
            if blocked {
                return Err(Message::from(
                    WorkspaceError::format_with_errors_disabled()
                        .with_file_path(self.path.to_string()),
                ));
            }
            if let Some(output) = result.output {
                FileStatus::Message(Message::Diff {
                    file_name: self.path.to_string(),
                    old: match input {
                        Some(input) => input,
                        None => shared_source(self.input()?),
                    },
                    new: output,
                    diff_kind: DiffKind::Format,
                })
            } else {
                FileStatus::Unchanged
            }
        };

        if result.format_with_errors_disabled {
            if let FileStatus::Message(diff) = status {
                ctx.push_message(diff);
            }
            return Ok(FileStatus::Message(Message::Failure));
        }
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::{ChangedFile, FileStatus, ProcessFile, WorkspaceFile};
    use crate::runner::crawler::CrawlerContext;
    use crate::runner::execution::{AnalyzerSelectors, Execution};
    use crate::runner::process_file::Message;
    use biome_console::MarkupBuf;
    use biome_diagnostics::{Category, Error, Severity, category};
    use biome_fs::{
        BiomePath, FileSystem, FileSystemExt, MemoryFileSystem, PathInterner, PathKind,
        TraversalContext,
    };
    use biome_service::Workspace;
    use biome_service::projects::ProjectKey;
    use biome_service::workspace::{
        FeatureName, FeaturesBuilder, FeaturesSupported, FileContent, GetFileContentParams,
        OpenFileParams, OpenProjectParams, OpenProjectResult, SupportKind, server,
    };
    use camino::Utf8PathBuf;
    use papaya::{HashMap, HashSet, HashSetRef, LocalGuard};
    use std::hash::RandomState;
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Debug)]
    struct TestExecution {
        write: bool,
    }

    impl Execution for TestExecution {
        fn wanted_features(&self) -> FeatureName {
            FeaturesBuilder::new().with_all().build()
        }

        fn not_requested_features(&self) -> FeatureName {
            FeaturesBuilder::new().build()
        }

        fn can_handle(&self, _features: FeaturesSupported) -> bool {
            true
        }

        fn is_vcs_targeted(&self) -> bool {
            false
        }

        fn supports_kind(&self, _file_features: &FeaturesSupported) -> Option<SupportKind> {
            None
        }

        fn get_stdin_file_path(&self) -> Option<&str> {
            None
        }

        fn as_diagnostic_category(&self) -> &'static Category {
            category!("check")
        }

        fn requires_write_access(&self) -> bool {
            self.write
        }

        fn analyzer_selectors(&self) -> AnalyzerSelectors {
            AnalyzerSelectors::default()
        }

        fn summary_phrase(&self, _files: usize, _duration: &Duration) -> MarkupBuf {
            MarkupBuf::default()
        }
    }

    struct TestContext<'a> {
        fs: Arc<MemoryFileSystem>,
        workspace: &'a dyn Workspace,
        project_key: ProjectKey,
        execution: TestExecution,
        sync: bool,
        messages: std::sync::Mutex<Vec<Message>>,
        interner: PathInterner,
        evaluated_paths: HashSet<BiomePath>,
        file_features: HashMap<BiomePath, FeaturesSupported>,
    }

    impl CrawlerContext for TestContext<'_> {
        fn synchronize_workspace(&self) -> bool {
            self.sync
        }

        fn increment_changed(&self, _path: &BiomePath, _changed_file: Option<ChangedFile>) {}

        fn increment_unchanged(&self) {}

        fn increment_matches(&self, _num_matches: usize) {}

        fn increment_skipped(&self) {}

        fn push_message(&self, msg: Message) {
            self.messages.lock().unwrap().push(msg);
        }

        fn fs(&self) -> &dyn FileSystem {
            self.fs.as_ref()
        }

        fn workspace(&self) -> &dyn Workspace {
            self.workspace
        }

        fn project_key(&self) -> ProjectKey {
            self.project_key
        }

        fn execution(&self) -> &dyn Execution {
            &self.execution
        }

        fn insert_file_features(&self, path: BiomePath, features: FeaturesSupported) {
            self.file_features.pin().insert(path, features);
        }

        fn get_file_features(&self, path: &BiomePath) -> Option<FeaturesSupported> {
            self.file_features.pin().get(path).cloned()
        }
    }

    impl TraversalContext for TestContext<'_> {
        fn interner(&self) -> &PathInterner {
            &self.interner
        }

        fn push_diagnostic(&self, _error: Error) {}

        fn can_handle_with_kind(
            &self,
            _path: &BiomePath,
            _path_kind: PathKind,
            _ancestors_checked: bool,
        ) -> bool {
            true
        }

        fn handle_path(&self, _path: BiomePath) {}

        fn store_path(&self, path: BiomePath) {
            self.evaluated_paths.pin().insert(path);
        }

        fn evaluated_paths(&self) -> HashSetRef<'_, BiomePath, RandomState, LocalGuard<'_>> {
            self.evaluated_paths.pin()
        }
    }

    #[test]
    fn workspace_file_borrows_existing_document() {
        const SOURCE: &str = "const value = 1;";

        let file_path = Utf8PathBuf::from("/project/file.js");
        let fs = Arc::new(MemoryFileSystem::default());
        fs.insert(file_path.clone(), SOURCE);

        let workspace = server(fs.clone(), None);
        let OpenProjectResult { project_key } = workspace
            .open_project(OpenProjectParams {
                path: BiomePath::new("/project"),
                open_uninitialized: true,
            })
            .unwrap();
        let path = BiomePath::new(&file_path);
        workspace
            .open_file(OpenFileParams {
                project_key,
                path: path.clone(),
                content: FileContent::from_client(SOURCE),
                document_file_source: None,
                persist_node_cache: false,
                inline_config: None,
                editor_features: None,
            })
            .unwrap();

        let (interner, _path_receiver) = PathInterner::new();
        let ctx = TestContext {
            fs,
            workspace: workspace.as_ref(),
            project_key,
            execution: TestExecution { write: false },
            sync: false,
            messages: Default::default(),
            interner,
            evaluated_paths: HashSet::default(),
            file_features: HashMap::default(),
        };

        {
            let _workspace_file = WorkspaceFile::new(&ctx, path.clone()).unwrap();
        }

        let content = workspace
            .get_file_content(GetFileContentParams { project_key, path })
            .unwrap();

        assert_eq!(content, SOURCE);
    }

    fn result_with_diagnostic(output: String) -> super::ProcessFileResult {
        super::ProcessFileResult {
            output: Some(output),
            diagnostics: vec![biome_diagnostics::serde::Diagnostic::new(
                super::UnhandledDiagnostic,
            )],
            format_with_errors_disabled: false,
            applied_fixes: 1,
            errors: 1,
            warnings: 0,
            infos: 0,
            parse_errors: 0,
            skipped_diagnostics: 0,
            skipped_suggested_fixes: 0,
        }
    }

    #[test]
    fn workspace_file_writes_without_updating_document() {
        const SOURCE: &str = "const value = 1;";
        const UPDATED: &str = "const value = 2;";

        let file_path = Utf8PathBuf::from("/project/file.js");
        let fs = Arc::new(MemoryFileSystem::default());
        fs.insert(file_path.clone(), SOURCE);

        let workspace = server(fs.clone(), None);
        let OpenProjectResult { project_key } = workspace
            .open_project(OpenProjectParams {
                path: BiomePath::new("/project"),
                open_uninitialized: true,
            })
            .unwrap();
        let path = BiomePath::new(&file_path);

        let (interner, _path_receiver) = PathInterner::new();
        let mut ctx = TestContext {
            fs: fs.clone(),
            workspace: workspace.as_ref(),
            project_key,
            execution: TestExecution { write: true },
            sync: false,
            messages: Default::default(),
            interner,
            evaluated_paths: HashSet::default(),
            file_features: HashMap::default(),
        };

        ctx.execution.write = false;
        {
            let mut file = WorkspaceFile::new(&ctx, path.clone()).unwrap();
            let status = file
                .finish_processing(&ctx, result_with_diagnostic(UPDATED.into()))
                .unwrap();
            let FileStatus::Message(Message::Diff { old, new, .. }) = status else {
                panic!()
            };
            let Message::Diagnostics {
                content: Some(source),
                ..
            } = ctx.messages.lock().unwrap().pop().unwrap()
            else {
                panic!()
            };
            assert_eq!(old.text, SOURCE);
            assert_eq!(new, UPDATED);
            assert!(Arc::ptr_eq(&old, &source));
        }
        ctx.execution.write = true;
        ctx.sync = true;
        {
            let mut temporary = WorkspaceFile::new(&ctx, path.clone()).unwrap();
            let status = temporary
                .finish_processing(&ctx, result_with_diagnostic(UPDATED.into()))
                .unwrap();
            assert!(matches!(status, FileStatus::Changed(None)));
            ctx.messages.lock().unwrap().clear();
        }

        workspace
            .open_file(OpenFileParams {
                project_key,
                path: path.clone(),
                content: FileContent::from_client(SOURCE),
                document_file_source: None,
                persist_node_cache: false,
                inline_config: None,
                editor_features: None,
            })
            .unwrap();

        for sync in [false, true] {
            ctx.sync = sync;
            let mut workspace_file = WorkspaceFile::new(&ctx, path.clone()).unwrap();
            assert_eq!(workspace_file.input().unwrap(), SOURCE);

            let output = UPDATED.to_string();
            let ptr = output.as_ptr();
            let status = workspace_file
                .finish_processing(&ctx, result_with_diagnostic(output))
                .unwrap();
            let Message::Diagnostics { content, .. } = ctx.messages.lock().unwrap().pop().unwrap()
            else {
                panic!()
            };
            let content = content.unwrap();
            assert_eq!(content.text.as_str(), UPDATED);
            assert_eq!(content.text.as_ptr(), ptr);
            if sync {
                let FileStatus::Changed(Some(changed)) = status else {
                    panic!()
                };
                assert_eq!(changed.path, path);
                assert!(Arc::ptr_eq(&changed.content, &content));
                assert_eq!(changed.version, 1);
            } else {
                assert!(matches!(status, FileStatus::Changed(None)));
            }
            assert_eq!(workspace_file.input().unwrap(), SOURCE);
        }

        let mut workspace_file = WorkspaceFile {
            guard: super::FileGuard::borrowed(ctx.workspace(), project_key, path.clone()).unwrap(),
            file: fs.open(&file_path).unwrap(),
            synchronize_workspace: true,
            path,
        };
        let attempted = "const value = 3;";
        let result =
            workspace_file.finish_processing(&ctx, result_with_diagnostic(attempted.into()));
        assert!(matches!(result, Err(Message::Error { .. })));
        let Message::Diagnostics { content, .. } = ctx.messages.lock().unwrap().pop().unwrap()
        else {
            panic!()
        };
        assert_eq!(content.unwrap().text.as_str(), attempted);
        drop(workspace_file);

        let mut disk_content = String::new();
        fs.open(&file_path)
            .unwrap()
            .read_to_string(&mut disk_content)
            .unwrap();
        assert_eq!(disk_content, UPDATED);
    }

    #[test]
    fn collected_diagnostics_share_the_source_buffer() {
        use crate::runner::collector::Collector;
        use crate::runner::impls::collectors::default::DefaultCollector;
        use crossbeam::channel::{never, unbounded};

        let content = super::shared_source(String::from("debugger; debugger;"));
        let (sender, receiver) = unbounded();
        sender
            .send(Message::Diagnostics {
                file_path: "file.js".into(),
                content: Some(Arc::clone(&content)),
                diagnostics: vec![
                    Error::from(super::UnhandledDiagnostic),
                    Error::from(super::UnhandledDiagnostic),
                ],
                errors: 2,
                warnings: 0,
                infos: 0,
                skipped_diagnostics: 0,
            })
            .unwrap();
        drop(sender);

        let collector = DefaultCollector::new(None).with_verbose(true);
        collector.run(receiver, never(), &TestExecution { write: true });
        let diagnostics = collector.result(Duration::ZERO).diagnostics;
        assert_eq!(diagnostics.len(), 2);
        for diagnostic in diagnostics {
            assert_eq!(
                diagnostic.location().source_code.unwrap().text.as_ptr(),
                content.text.as_ptr()
            );
        }
    }

    #[test]
    fn process_file_uses_cached_file_features() {
        let file_path = Utf8PathBuf::from("/project/missing.js");
        let fs = Arc::new(MemoryFileSystem::default());
        let workspace = server(fs.clone(), None);
        let OpenProjectResult { project_key } = workspace
            .open_project(OpenProjectParams {
                path: BiomePath::new("/project"),
                open_uninitialized: true,
            })
            .unwrap();
        let path = BiomePath::new(&file_path);
        let (interner, _path_receiver) = PathInterner::new();
        let ctx = TestContext {
            fs,
            workspace: workspace.as_ref(),
            project_key,
            execution: TestExecution { write: false },
            sync: false,
            messages: Default::default(),
            interner,
            evaluated_paths: HashSet::default(),
            file_features: HashMap::default(),
        };
        let mut file_features = FeaturesSupported::default();
        file_features.set_ignored_for_all_features();
        ctx.insert_file_features(path.clone(), file_features);

        let result = <() as ProcessFile>::execute(&ctx, &path, u32::MAX, Severity::Hint).unwrap();

        assert!(matches!(result, FileStatus::Ignored));
    }
}
