use crate::CliDiagnostic;
use crate::diagnostics::StdinDiagnostic;
use crate::runner::crawler::CrawlerContext;
use crate::runner::diagnostics::{ResultExt, SkippedDiagnostic};
use crate::runner::execution::{AnalyzerSelectors, Execution};
use crate::runner::process_file::{
    FileStatus, Message, ProcessFile, ProcessStdinFilePayload, WorkspaceFile,
};
use biome_analyze::RuleCategoriesBuilder;
use biome_console::{ConsoleExt, markup};
use biome_diagnostics::{Diagnostic, DiagnosticExt, PrintDiagnostic, Severity};
use biome_fs::BiomePath;
use biome_service::WorkspaceError;
use biome_service::projects::ProjectKey;
use biome_service::workspace::{
    FeaturesSupported, FileContent, FileFeaturesResult, IgnoreKind, ProcessFileParams,
    SupportsFeatureParams,
};
use tracing::info;

pub struct LintAssistProcessFile;

impl ProcessFile for LintAssistProcessFile {
    fn process_file<Ctx>(
        ctx: &Ctx,
        workspace_file: &mut WorkspaceFile,
        features_supported: &FeaturesSupported,
        max_diagnostics: u32,
        diagnostic_level: Severity,
    ) -> Result<FileStatus, Message>
    where
        Ctx: CrawlerContext,
    {
        let execution = ctx.execution();
        let params = process_file_params(
            execution,
            ctx.project_key(),
            &workspace_file.path,
            FileContent::FromServer,
            features_supported,
            max_diagnostics,
            diagnostic_level,
        );
        let fixing = params.fix_file_mode.is_some();
        let result = ctx
            .workspace()
            .process_file(params)
            .with_file_path_and_code(
                workspace_file.path.to_string(),
                execution.as_diagnostic_category(),
            )?;

        info!(
            "Process file summary result. Errors {}, skipped fixes {}, applied fixes {}",
            result.errors, result.skipped_suggested_fixes, result.applied_fixes
        );

        if fixing {
            ctx.push_message(Message::SkippedFixes {
                skipped_suggested_fixes: result.skipped_suggested_fixes,
            });
        }

        if result.parse_errors > 0 && execution.should_skip_parse_errors() {
            ctx.push_message(Message::from(
                SkippedDiagnostic.with_file_path(workspace_file.path.to_string()),
            ));
            return Ok(if execution.is_lint() {
                FileStatus::Ignored
            } else {
                FileStatus::Unchanged
            });
        }

        workspace_file.finish_processing(ctx, result)
    }

    fn process_std_in(payload: ProcessStdinFilePayload) -> Result<(), CliDiagnostic> {
        let ProcessStdinFilePayload {
            workspace,
            content,
            project_key,
            biome_path,
            console,
            cli_options,
            execution,
            skip_ignore_check,
        } = payload;

        let FileFeaturesResult {
            features_supported: file_features,
        } = workspace.file_features(SupportsFeatureParams {
            project_key,
            path: biome_path.clone(),
            features: execution.wanted_features(),
            inline_config: None,
            skip_ignore_check,
            not_requested_features: execution.not_requested_features(),
            ignore_kind: IgnoreKind::Ancestors,
        })?;

        if file_features.is_ignored() {
            console.append_raw(content);
            // Write error last because files may generally be long
            console.error(markup! {
                <Warn>"The content was not fixed because the path `"{biome_path.as_str()}"` is ignored."</Warn>
            });
            return Ok(());
        }

        if file_features.is_protected() {
            let protected_diagnostic = WorkspaceError::protected_file(biome_path.to_string());
            if protected_diagnostic.tags().is_verbose() {
                if cli_options.verbose {
                    console.error(markup! {{PrintDiagnostic::verbose(&protected_diagnostic)}})
                }
            } else {
                console.error(markup! {{PrintDiagnostic::simple(&protected_diagnostic)}})
            }
            console.append_raw(content);

            return Ok(());
        };

        let result = workspace.process_file(process_file_params(
            execution,
            project_key,
            biome_path,
            FileContent::from_client(content),
            &file_features,
            execution.get_max_diagnostics(cli_options),
            cli_options.diagnostic_level,
        ))?;
        let source = result.output.as_deref().unwrap_or(content);
        console.append_raw(source);

        if result.output.is_none() && !execution.requires_write_access() {
            Err(StdinDiagnostic::new_not_formatted().into())
        } else {
            Ok(())
        }
    }
}

fn process_file_params(
    execution: &dyn Execution,
    project_key: ProjectKey,
    path: &BiomePath,
    content: FileContent,
    features: &FeaturesSupported,
    max_diagnostics: u32,
    diagnostic_level: Severity,
) -> ProcessFileParams {
    let check = execution.is_check() || execution.is_ci();
    let mut categories = RuleCategoriesBuilder::default().with_syntax();
    if features.supports_lint() {
        categories = categories.with_lint();
    }
    if check && features.supports_assist() {
        categories = categories.with_assist();
    }
    let AnalyzerSelectors { only, skip } = execution.analyzer_selectors();
    let write = execution.requires_write_access();
    let from_server = matches!(content, FileContent::FromServer);
    let fix_file_mode = execution.as_fix_file_mode();
    let suppression_reason = execution.suppress().then(|| {
        execution
            .suppression_reason()
            .unwrap_or("ignored using `--suppress`")
            .to_owned()
    });
    ProcessFileParams {
        project_key,
        path: path.clone(),
        content,
        categories: categories.build(),
        only,
        skip,
        enabled_rules: vec![],
        fix_file_mode,
        suppression_reason,
        format: check && features.supports_format() && (from_server || write),
        write,
        include_code_fix: true,
        max_diagnostics: Some(max_diagnostics),
        diagnostic_level,
        enforce_assist: execution.should_enforce_assist(),
        skip_parse_errors: execution.should_skip_parse_errors(),
    }
}
