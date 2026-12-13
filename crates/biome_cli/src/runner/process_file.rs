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
    use super::{FileStatus, Message, ProcessFile, SharedSource, WorkspaceFile};
    use crate::commands::check::test_execution;
    use crate::runner::crawler::{CrawlerContext, CrawlerOptions};
    use crate::runner::execution::Execution;
    use biome_diagnostics::Severity;
    use biome_fs::{BiomePath, MemoryFileSystem, PathInterner};
    use biome_service::Workspace;
    use biome_service::projects::ProjectKey;
    use biome_service::workspace::{
        FeaturesSupported, FileContent, GetFileContentParams, OpenFileParams, OpenProjectParams,
        server,
    };
    use crossbeam::channel::{Receiver, never, unbounded};
    use std::sync::Arc;
    use std::time::Duration;

    const SOURCE: &str = "const value = 1;";
    const UPDATED: &str = "const value = 2;";

    struct Project {
        workspace: Box<dyn Workspace>,
        project_key: ProjectKey,
        path: BiomePath,
    }

    impl Project {
        fn new() -> Self {
            let fs = Arc::new(MemoryFileSystem::default());
            let path = BiomePath::new("/project/file.js");
            fs.insert(path.as_path().to_owned(), SOURCE);
            let workspace = server(fs, None);
            let project_key = workspace
                .open_project(OpenProjectParams {
                    path: BiomePath::new("/project"),
                    open_uninitialized: true,
                })
                .unwrap()
                .project_key;
            Self {
                workspace,
                project_key,
                path,
            }
        }

        fn open_file(&self) {
            self.workspace
                .open_file(OpenFileParams {
                    project_key: self.project_key,
                    path: self.path.clone(),
                    content: FileContent::from_client(SOURCE),
                    document_file_source: None,
                    persist_node_cache: false,
                    inline_config: None,
                    editor_features: None,
                })
                .unwrap();
        }

        fn context<'a>(
            &'a self,
            execution: &'a dyn Execution,
            sync: bool,
        ) -> (CrawlerOptions<'a, 'a, (), ()>, Receiver<Message>) {
            let (sender, receiver) = unbounded();
            let ctx = CrawlerOptions::new(
                self.workspace.fs(),
                self.workspace.as_ref(),
                self.project_key,
                sync,
                PathInterner::new().0,
                sender,
                execution,
                u32::MAX,
                Severity::Hint,
            );
            (ctx, receiver)
        }
    }

    fn diagnostic_source(messages: &Receiver<Message>) -> SharedSource {
        let Message::Diagnostics {
            content: Some(source),
            ..
        } = messages.try_recv().unwrap()
        else {
            panic!("expected diagnostics with source code")
        };
        source
    }

    #[test]
    fn workspace_file_borrows_existing_document() {
        let project = Project::new();
        project.open_file();
        let execution = test_execution(false);
        let (ctx, _) = project.context(&execution, false);
        drop(WorkspaceFile::new(&ctx, project.path.clone()).unwrap());
        let content = project
            .workspace
            .get_file_content(GetFileContentParams {
                project_key: project.project_key,
                path: project.path.clone(),
            })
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
    fn dry_run_shares_input_with_the_diff() {
        let project = Project::new();
        let execution = test_execution(false);
        let (ctx, messages) = project.context(&execution, false);
        let mut file = WorkspaceFile::new(&ctx, project.path.clone()).unwrap();
        let status = file
            .finish_processing(&ctx, result_with_diagnostic(UPDATED.into()))
            .unwrap();
        let FileStatus::Message(Message::Diff { old, new, .. }) = status else {
            panic!()
        };
        assert_eq!(old.text, SOURCE);
        assert_eq!(new, UPDATED);
        assert!(Arc::ptr_eq(&old, &diagnostic_source(&messages)));

        drop(file);
        let params = super::FileExistsParams {
            file_path: project.path.clone(),
        };
        assert!(!ctx.workspace().file_exists(params).unwrap());
    }

    #[test]
    fn temporary_documents_are_not_synchronized() {
        let project = Project::new();
        let execution = test_execution(true);
        let (ctx, messages) = project.context(&execution, true);
        let mut file = WorkspaceFile::new(&ctx, project.path.clone()).unwrap();
        let status = file
            .finish_processing(&ctx, result_with_diagnostic(UPDATED.into()))
            .unwrap();
        assert!(matches!(status, FileStatus::Changed(None)));
        assert_eq!(diagnostic_source(&messages).text, UPDATED);
    }

    #[test]
    fn workspace_file_writes_without_updating_document() {
        let project = Project::new();
        project.open_file();
        let execution = test_execution(true);
        for sync in [false, true] {
            let (ctx, messages) = project.context(&execution, sync);
            let mut workspace_file = WorkspaceFile::new(&ctx, project.path.clone()).unwrap();
            assert_eq!(workspace_file.input().unwrap(), SOURCE);
            let output = UPDATED.to_string();
            let ptr = output.as_ptr();
            let status = workspace_file
                .finish_processing(&ctx, result_with_diagnostic(output))
                .unwrap();
            let content = diagnostic_source(&messages);
            assert_eq!(content.text.as_str(), UPDATED);
            assert_eq!(content.text.as_ptr(), ptr);
            if sync {
                let FileStatus::Changed(Some(changed)) = status else {
                    panic!()
                };
                assert_eq!(changed.path, project.path);
                assert!(Arc::ptr_eq(&changed.content, &content));
                assert_eq!(changed.version, 1);
            } else {
                assert!(matches!(status, FileStatus::Changed(None)));
            }
            assert_eq!(workspace_file.input().unwrap(), SOURCE);
        }

        let disk_content = project
            .workspace
            .fs()
            .read_file_from_path(project.path.as_path())
            .unwrap();
        assert_eq!(disk_content, UPDATED);
    }

    #[test]
    fn failed_write_reports_the_attempted_output() {
        let project = Project::new();
        project.open_file();
        let execution = test_execution(true);
        let (ctx, messages) = project.context(&execution, true);
        let read_only = test_execution(false);
        let (reader, _) = project.context(&read_only, true);
        let mut file = WorkspaceFile::new(&reader, project.path.clone()).unwrap();
        let result = file.finish_processing(&ctx, result_with_diagnostic(UPDATED.into()));
        assert!(matches!(result, Err(Message::Error { .. })));
        assert_eq!(diagnostic_source(&messages).text, UPDATED);
        let mut disk_content = String::new();
        file.file.read_to_string(&mut disk_content).unwrap();
        assert_eq!(disk_content, SOURCE);
    }

    #[test]
    fn collected_diagnostics_share_the_source_buffer() {
        use crate::runner::collector::Collector;
        use crate::runner::impls::collectors::default::DefaultCollector;

        let project = Project::new();
        let execution = test_execution(true);
        let (ctx, messages) = project.context(&execution, false);
        let output = UPDATED.to_owned();
        let ptr = output.as_ptr();
        let mut result = result_with_diagnostic(output);
        result
            .diagnostics
            .push(biome_diagnostics::serde::Diagnostic::new(
                super::UnhandledDiagnostic,
            ));
        result.errors = 2;
        WorkspaceFile::new(&ctx, project.path.clone())
            .unwrap()
            .finish_processing(&ctx, result)
            .unwrap();
        drop(ctx);

        let collector = DefaultCollector::new(None).with_verbose(true);
        collector.run(messages, never(), &execution);
        let diagnostics = collector.result(Duration::ZERO).diagnostics;
        assert_eq!(diagnostics.len(), 2);
        for diagnostic in diagnostics {
            assert_eq!(
                diagnostic.location().source_code.unwrap().text.as_ptr(),
                ptr
            );
        }
    }

    #[test]
    fn process_file_uses_cached_file_features() {
        let project = Project::new();
        let execution = test_execution(false);
        let (ctx, _) = project.context(&execution, false);
        let path = BiomePath::new("/project/missing.js");
        let mut file_features = FeaturesSupported::default();
        file_features.set_ignored_for_all_features();
        ctx.insert_file_features(path.clone(), file_features);

        let result = <() as ProcessFile>::execute(&ctx, &path, u32::MAX, Severity::Hint).unwrap();

        assert!(matches!(result, FileStatus::Ignored));
    }
}
