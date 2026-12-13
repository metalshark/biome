use biome_plugin_types::{
    ActionCategory, Applicability, DiffAdvice, FrameAdvice, GroupAdvice, Severity, Span,
};

use super::*;

fn range(start: u32, end: u32) -> ByteRange {
    ByteRange::new(start, end).unwrap()
}

fn diagnostic() -> Diagnostic {
    Diagnostic::new(Severity::Error, vec![Span::plain("message")])
}

fn check(diagnostic: Diagnostic, text: &str) -> Result<(Analysis, usize), CallError> {
    validate_analysis(Analysis::new().with_diagnostics(vec![diagnostic]), text, 10)
}

fn action(kind: &str, edits: Vec<TextEdit>) -> Action {
    Action::new(
        ActionCategory::new(kind),
        Applicability::Always,
        vec![Span::plain("fix")],
        edits,
    )
}

#[test]
fn text_output_must_be_utf8() {
    assert_eq!(validate_text_output(b"ok".to_vec(), 2).unwrap(), "ok");
    assert!(matches!(
        validate_text_output(vec![0xff, 0xfe], 2),
        Err(CallError::InvalidOutput(_))
    ));
}

#[test]
fn text_output_has_a_size_bound() {
    // Twice the input plus 1 MiB.
    assert!(validate_text_output(vec![b'a'; 1024 * 1024 + 6], 3).is_ok());
    assert!(matches!(
        validate_text_output(vec![b'a'; 1024 * 1024 + 7], 3),
        Err(CallError::InvalidOutput(_))
    ));
}

#[test]
fn accepts_valid_categories() {
    for category in [
        "parse",
        "lint/style/noThing",
        "assist/source/sortKeys",
        "suppressions/unused",
        "suppressions/incorrect",
    ] {
        assert!(
            check(diagnostic().with_category(category), "").is_ok(),
            "{category}"
        );
    }
}

#[test]
fn rejects_invalid_categories() {
    for category in [
        "lint",
        "lint/style",
        "lint/style/no-thing",
        "lint/style/noThing/extra",
        "other/style/noThing",
        "lint//noThing",
        "lint/1style/noThing",
        "suppressions/other",
        "suppressions",
    ] {
        assert!(
            matches!(
                check(diagnostic().with_category(category), ""),
                Err(CallError::InvalidOutput(_))
            ),
            "{category}"
        );
    }
}

#[test]
fn ranges_must_be_inside_the_text_and_on_char_boundaries() {
    assert!(check(diagnostic().with_range(range(0, 3)), "abc").is_ok());
    assert!(check(diagnostic().with_range(range(0, 4)), "abc").is_err());
    // `é` is two bytes, so offset 1 splits it.
    assert!(check(diagnostic().with_range(range(1, 2)), "é").is_err());
    assert!(check(diagnostic().with_range(range(0, 2)), "é").is_ok());
}

#[test]
fn advice_ranges_are_checked_inside_groups() {
    let group = Advice::Group(GroupAdvice::new(
        vec![Span::plain("title")],
        vec![LeafAdvice::Frame(FrameAdvice::new(range(0, 9)))],
    ));
    assert!(check(diagnostic().with_advices(vec![group]), "abc").is_err());
    let frame = Advice::Frame(FrameAdvice::new(range(0, 9)));
    assert!(check(diagnostic().with_advices(vec![frame]), "abc").is_err());
}

#[test]
fn edits_must_be_sorted_and_not_overlap() {
    let sorted = vec![
        TextEdit::new(range(0, 1), "x"),
        TextEdit::new(range(1, 2), "y"),
    ];
    let overlapping = vec![
        TextEdit::new(range(0, 2), "x"),
        TextEdit::new(range(1, 3), "y"),
    ];
    let unsorted = vec![
        TextEdit::new(range(2, 3), "x"),
        TextEdit::new(range(0, 1), "y"),
    ];
    for (name, edits, valid) in [
        ("sorted", sorted.clone(), true),
        ("overlapping", overlapping, false),
        ("unsorted", unsorted, false),
    ] {
        let result = check(
            diagnostic().with_actions(vec![action("quickFix", edits)]),
            "abc",
        );
        assert_eq!(result.is_ok(), valid, "{name}");
    }
    let diff = Advice::Diff(DiffAdvice::new(sorted));
    assert!(check(diagnostic().with_advices(vec![diff]), "abc").is_ok());
}

#[test]
fn action_kinds_must_be_known() {
    for kind in [
        "quickFix",
        "quickFix.suppressRule",
        "source.fixAll",
        "source.organizeImports",
        "refactor.extract",
        "other",
    ] {
        assert!(
            check(diagnostic().with_actions(vec![action(kind, vec![])]), "").is_ok(),
            "{kind}"
        );
    }
    for kind in ["quickFixer", "fix", ""] {
        assert!(
            check(diagnostic().with_actions(vec![action(kind, vec![])]), "").is_err(),
            "{kind}"
        );
    }
}

#[test]
fn diagnostics_past_the_limit_are_dropped_and_counted() {
    let analysis = Analysis::new()
        .with_diagnostics(vec![diagnostic(); 5])
        .with_has_errors(true);
    let (analysis, dropped) = validate_analysis(analysis, "", 3).unwrap();
    assert_eq!(analysis.diagnostics.len(), 3);
    assert_eq!(dropped, 2);
    assert!(analysis.has_errors);
}
