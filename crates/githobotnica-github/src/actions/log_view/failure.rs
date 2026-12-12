//! A bounded excerpt of the parsed job, independent of filters and folded groups.

use super::{ParsedJobLog, WorkflowStep, failed_step, failure_line};
use std::fmt::Write as _;

const BEFORE: usize = 12;
const AFTER: usize = 4;
const CONTEXT_BYTES: usize = 320;
const FOCUS_BYTES: usize = 1536;

pub(super) fn excerpt(
    log: &ParsedJobLog,
    steps: &[WorkflowStep],
    truncated: bool,
) -> Option<String> {
    let total = log.lines.len();
    let focus = failure_line(log, steps, true).or_else(|| total.checked_sub(1))?;
    let start = focus.saturating_sub(BEFORE);
    let end = (focus + AFTER + 1).min(total);
    let mut text = String::new();
    if let Some(step) = failed_step(steps) {
        text.push_str("Failed step: ");
        push_line(&mut text, &step.name, CONTEXT_BYTES);
    }
    if truncated {
        text.push_str("[Downloaded log truncated. The failure may be missing.]\n");
    }
    let selection = if log.error_lines.binary_search(&focus).is_ok() {
        "error"
    } else {
        "last available output"
    };
    let _ = writeln!(
        text,
        "Job log lines {}–{end} of {total} ({selection} at L{})",
        start + 1,
        focus + 1
    );
    if start > 0 {
        text.push_str("[Earlier lines omitted]\n");
    }
    // Give the focus its own budget so a very long preceding line cannot
    // crowd the error out of the bridge's encoded body.
    for line in &log.lines[start..end] {
        let limit = if line.index == focus {
            FOCUS_BYTES
        } else {
            CONTEXT_BYTES
        };
        let _ = write!(text, "L{} ", line.index + 1);
        push_line(&mut text, &line.plain, limit);
    }
    if end < total {
        text.push_str("[Later lines omitted]\n");
    }
    Some(text)
}

fn push_line(text: &mut String, line: &str, limit: usize) {
    let end = line.floor_char_boundary(limit);
    text.push_str(&line[..end]);
    if end < line.len() {
        text.push_str("… [line truncated]");
    }
    text.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::log_view::step_windows;

    #[test]
    fn selects_the_failed_steps_error_with_plain_context() {
        let steps = [WorkflowStep {
            number: 2,
            name: "Compile".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            started_at: Some("1970-01-01T00:00:03Z".into()),
            completed_at: Some("1970-01-01T00:00:06Z".into()),
        }];
        let log = ParsedJobLog::parse(
            "1970-01-01T00:00:01Z ::error::earlier\n\
             1970-01-01T00:00:03Z checking\n\
             1970-01-01T00:00:04Z ##[error]\x1b[31mbroken\x1b[0m\n\
             1970-01-01T00:00:05Z exit 1",
            &step_windows(&steps),
        );
        let text = excerpt(&log, &steps, false).unwrap();
        assert!(text.contains("Failed step: Compile"));
        assert!(text.contains("error at L3"));
        assert!(text.contains("L2 checking\nL3 broken\nL4 exit 1"));
        assert!(!text.contains("truncated"));
    }

    #[test]
    fn long_unicode_context_cannot_displace_the_error() {
        let long = format!("a{}", "界".repeat(1_000));
        let raw = format!(
            "{}::error::important {long}\n{}",
            format!("{long}\n").repeat(50),
            "after\n".repeat(50)
        );
        let log = ParsedJobLog::parse(&raw, &[]);
        let text = excerpt(&log, &[], true).unwrap();
        assert!(text.len() < 8 * 1024);
        assert!(text.contains("Downloaded log truncated"));
        assert!(text.contains("lines 39–55 of 101"));
        assert!(text.contains("[Earlier lines omitted]"));
        assert!(text.contains("L51 important"));
        assert!(text.contains("[line truncated]\nL52 after"));
        assert!(text.contains("[Later lines omitted]"));
    }

    #[test]
    fn unmarked_failures_use_the_tail_and_empty_logs_have_no_excerpt() {
        let log = ParsedJobLog::parse(&format!("{}exit 1", "line\n".repeat(20)), &[]);
        let text = excerpt(&log, &[], false).unwrap();
        assert!(text.contains("last available output at L21"));
        assert!(text.ends_with("L21 exit 1\n"));
        assert!(excerpt(&ParsedJobLog::default(), &[], false).is_none());
    }
}
