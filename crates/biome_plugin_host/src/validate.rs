//! Checks of the data a plugin returns, run once where it enters the host.

use biome_plugin_types::{Action, Advice, Analysis, ByteRange, Diagnostic, LeafAdvice, TextEdit};

use crate::CallError;

/// Checks the text a plugin returns from `format` or `fix_all` against the
/// input it was given.
pub(crate) fn validate_text_output(output: Vec<u8>, input_len: usize) -> Result<String, CallError> {
    let max = input_len.saturating_mul(2).saturating_add(1024 * 1024);
    if output.len() > max {
        return Err(CallError::InvalidOutput(format!(
            "the result is {} bytes for an input of {input_len} bytes",
            output.len()
        )));
    }
    String::from_utf8(output)
        .map_err(|_| CallError::InvalidOutput("the result is not valid UTF-8".to_string()))
}

/// Checks the diagnostics a plugin returns for a text of `text_len` bytes.
///
/// A structural problem, such as a range outside the text, rejects the whole
/// analysis. Diagnostics past `max_diagnostics` are dropped and reported in
/// the returned count.
pub(crate) fn validate_analysis(
    mut analysis: Analysis,
    text: &str,
    max_diagnostics: usize,
) -> Result<(Analysis, usize), CallError> {
    for diagnostic in &analysis.diagnostics {
        validate_diagnostic(diagnostic, text)?;
    }
    let dropped = analysis.diagnostics.len().saturating_sub(max_diagnostics);
    analysis.diagnostics.truncate(max_diagnostics);
    Ok((analysis, dropped))
}

fn validate_diagnostic(diagnostic: &Diagnostic, text: &str) -> Result<(), CallError> {
    if let Some(category) = &diagnostic.category {
        validate_category(category)?;
    }
    if let Some(range) = diagnostic.range {
        validate_range(range, text)?;
    }
    for advice in &diagnostic.advices {
        match advice {
            Advice::Group(group) => {
                for leaf in &group.advices {
                    validate_leaf(leaf, text)?;
                }
            }
            Advice::Frame(frame) => validate_range(frame.range, text)?,
            Advice::Diff(diff) => validate_edits(&diff.edits, text)?,
            Advice::Log(_) | Advice::List(_) | Advice::Command(_) => {}
        }
    }
    for action in &diagnostic.actions {
        validate_action(action, text)?;
    }
    Ok(())
}

fn validate_leaf(advice: &LeafAdvice, text: &str) -> Result<(), CallError> {
    match advice {
        LeafAdvice::Frame(frame) => validate_range(frame.range, text),
        LeafAdvice::Diff(diff) => validate_edits(&diff.edits, text),
        LeafAdvice::Log(_) | LeafAdvice::List(_) | LeafAdvice::Command(_) => Ok(()),
    }
}

fn validate_action(action: &Action, text: &str) -> Result<(), CallError> {
    let kind = action.category.kind.as_str();
    let allowed = ["quickFix", "source.fixAll", "source", "refactor", "other"];
    if !allowed
        .iter()
        .any(|prefix| kind == *prefix || kind.starts_with(&format!("{prefix}.")))
    {
        return Err(CallError::InvalidOutput(format!(
            "the action kind `{kind}` is not supported"
        )));
    }
    validate_edits(&action.edits, text)
}

/// The categories of the suppression diagnostics that Biome reports for its
/// own languages, which plugins report as well.
const SUPPRESSION_CATEGORIES: [&str; 6] = [
    "suppressions/parse",
    "suppressions/unknownGroup",
    "suppressions/unknownRule",
    "suppressions/unknownAction",
    "suppressions/unused",
    "suppressions/incorrect",
];

/// Accepts `parse`, `lint/<group>/<rule>`, `assist/<group>/<action>` and the
/// suppression categories.
fn validate_category(category: &str) -> Result<(), CallError> {
    if category == "parse" || SUPPRESSION_CATEGORIES.contains(&category) {
        return Ok(());
    }
    let mut parts = category.split('/');
    let valid = matches!(parts.next(), Some("lint" | "assist"))
        && parts.next().is_some_and(is_rule_segment)
        && parts.next().is_some_and(is_rule_segment)
        && parts.next().is_none();
    if valid {
        Ok(())
    } else {
        Err(CallError::InvalidOutput(format!(
            "the diagnostic category `{category}` is not `parse`, `lint/<group>/<rule>`, `assist/<group>/<action>` or a `suppressions/` category"
        )))
    }
}

fn is_rule_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|char| char.is_ascii_alphanumeric())
}

fn validate_range(range: ByteRange, text: &str) -> Result<(), CallError> {
    let end = range.end() as usize;
    let start = range.start() as usize;
    if end > text.len() || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return Err(CallError::InvalidOutput(format!(
            "the range {start}..{end} is outside the text or splits a character"
        )));
    }
    Ok(())
}

fn validate_edits(edits: &[TextEdit], text: &str) -> Result<(), CallError> {
    let mut previous_end = 0;
    for edit in edits {
        validate_range(edit.range, text)?;
        if edit.range.start() < previous_end {
            return Err(CallError::InvalidOutput(
                "the edits are not sorted or overlap".to_string(),
            ));
        }
        previous_end = edit.range.end();
    }
    Ok(())
}

#[cfg(test)]
#[path = "validate.tests.rs"]
mod tests;
