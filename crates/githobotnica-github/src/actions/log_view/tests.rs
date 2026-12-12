use super::rows::{hsla, line_highlights, slice_highlights};
use super::search::{PAGE_ROWS, wrap_line_slices};
use super::*;
use crate::actions::logs::{AnsiColor, AnsiStyle};
use gitcomet_ui_kit::ScrollbarMarkerKind;
use gitcomet_ui_kit::gpui::{Keystroke, Modifiers, TestAppContext, VisualTestContext, size};
use gitcomet_ui_kit::test_support::refresh_and_draw;
use gitcomet_ui_kit::theme::WCAG_AA_TEXT;

fn step(number: u64, conclusion: Option<&str>, times: Option<(&str, &str)>) -> WorkflowStep {
    WorkflowStep {
        name: format!("Step {number}"),
        status: "completed".into(),
        conclusion: conclusion.map(str::to_owned),
        number,
        started_at: times.map(|(start, _)| start.to_owned()),
        completed_at: times.map(|(_, end)| end.to_owned()),
    }
}

#[test]
fn steps_convert_to_parser_windows_and_place_lines() {
    let steps = [
        step(
            1,
            Some("success"),
            Some(("1970-01-01T00:00:01Z", "1970-01-01T00:00:02Z")),
        ),
        WorkflowStep {
            status: "in_progress".into(),
            completed_at: None,
            ..step(2, None, Some(("1970-01-01T00:00:03Z", "")))
        },
        step(3, Some("skipped"), None),
    ];
    let windows = step_windows(&steps);
    assert_eq!(
        windows,
        vec![
            StepWindow {
                number: 1,
                name: "Step 1".into(),
                started_at: Some("1970-01-01T00:00:01Z".into()),
                completed_at: Some("1970-01-01T00:00:02Z".into()),
            },
            StepWindow {
                number: 2,
                name: "Step 2".into(),
                started_at: Some("1970-01-01T00:00:03Z".into()),
                completed_at: None,
            },
            StepWindow {
                number: 3,
                name: "Step 3".into(),
                started_at: None,
                completed_at: None,
            },
        ]
    );
    let log = ParsedJobLog::parse(
        "1970-01-01T00:00:01Z one\n1970-01-01T00:00:02Z two\n1970-01-01T00:00:03Z three",
        &windows,
    );
    assert_eq!(log.line_range_for_step(1), Some(0..2));
    assert_eq!(log.line_range_for_step(2), Some(2..3));
    assert_eq!(log.line_range_for_step(3), None);
}

#[test]
fn search_navigation_wraps_both_ways() {
    assert_eq!(step_match(None, 0, true), None);
    assert_eq!(step_match(Some(2), 0, false), None);
    assert_eq!(step_match(None, 3, true), Some(0));
    assert_eq!(step_match(None, 3, false), Some(2));
    assert_eq!(step_match(Some(0), 3, true), Some(1));
    assert_eq!(step_match(Some(2), 3, true), Some(0));
    assert_eq!(step_match(Some(0), 3, false), Some(2));
    assert_eq!(step_match(Some(1), 3, false), Some(0));
    assert_eq!(step_match(Some(0), 1, true), Some(0));
    assert_eq!(step_match(Some(0), 1, false), Some(0));
    assert_eq!(step_match(Some(7), 3, false), Some(0));

    let matches = [4, 9, 15];
    assert_eq!(first_match_from(&[], 0), None);
    assert_eq!(first_match_from(&matches, 0), Some(0));
    assert_eq!(first_match_from(&matches, 9), Some(1));
    assert_eq!(first_match_from(&matches, 10), Some(2));
    assert_eq!(first_match_from(&matches, 16), Some(0));
}

fn match_ranges(haystack: &str, query: &str) -> Vec<Range<usize>> {
    Matcher::new(query).map_or_else(Vec::new, |matcher| matcher.ranges(haystack))
}

fn contains(haystack: &str, query: &str) -> bool {
    Matcher::new(query).is_some_and(|matcher| matcher.is_match(haystack, &mut String::new()))
}

#[test]
fn matches_ignore_case_without_overlapping() {
    assert_eq!(match_ranges("aAa", "aa"), vec![0..2]);
    assert_eq!(
        match_ranges("Build build BUILD", "build"),
        vec![0..5, 6..11, 12..17]
    );
    assert_eq!(match_ranges("Échec ÉCHEC", "ÉCHEC"), vec![0..6, 7..13]);
    assert!(match_ranges("short", "").is_empty());
    assert!(match_ranges("ab", "abc").is_empty());
    assert!(contains("error: E0425", "e0425"));
    assert!(!contains("warning", "error"));
    assert!(!contains("short", ""));
}

#[test]
fn unicode_queries_fold_case_and_highlight_every_hit() {
    let line = "Échec: build ÉCHEC échec";
    let hits: Vec<_> = match_ranges(line, "échec")
        .into_iter()
        .map(|range| &line[range])
        .collect();
    assert_eq!(hits, ["Échec", "ÉCHEC", "échec"]);
    assert_eq!(match_ranges("échec", "ÉCHEC"), vec![0..6]);
    assert!(contains("Erreur : Échec du test", "échec"));
    assert!(contains("ΚΑΛΩΣ ΗΡΘΑΤΕ", "καλως"));
    assert!(contains("καλως ηρθατε", "ΚΑΛΩΣ"));
    assert!(!contains("plain ascii log", "é"));
    assert!(match_ranges("plain ascii log", "é").is_empty());
    assert_eq!(match_ranges("xİy", "İy"), vec![1..4]);
    assert_eq!(match_ranges("İİ", "i\u{307}"), vec![0..2, 2..4]);
    let line = "run: Fehler in Schritt «Größe»";
    let ranges = match_ranges(line, "GRÖSSE");
    assert!(ranges.is_empty(), "ß is not folded to ss");
    let ranges = match_ranges(line, "GRÖßE");
    assert_eq!(&line[ranges[0].clone()], "Größe");

    let mut ink = LogInk::new(AppTheme::gitcomet_dark());
    let line = &ParsedJobLog::parse("\x1b[31mÉchec\x1b[0m: échec", &[]).lines[0];
    let ranges = match_ranges(&line.plain, "ÉCHEC");
    assert_eq!(ranges, vec![0..6, 8..14]);
    let base = ink.text;
    let style = ink.match_style(false);
    let highlights = line_highlights(
        &line.spans,
        line.plain.len(),
        &ranges,
        |ansi| ink.highlight(ansi, base),
        style,
    );
    let matched: Vec<_> = highlights
        .iter()
        .filter(|(_, highlight)| highlight.background_color == style.background_color)
        .map(|(range, _)| &line.plain[range.clone()])
        .collect();
    assert_eq!(matched, ["Échec", "échec"]);
}

#[test]
fn wrap_mapping_preserves_utf8_boundaries_ansi_and_search_highlights() {
    let mut ink = LogInk::new(AppTheme::gitcomet_dark());
    let raw = "\x1b[31merror: very long diagnostic message with\x1b[0m needle inside wrapped output\nshort";
    let log = ParsedJobLog::parse(raw, &[]);
    let wrapped = build_wrap_rows(&log, &[0, 1], 32);
    assert!(
        wrapped.rows.len() > 2,
        "long line must split into multiple visual rows"
    );

    // Rejoining all slices of logical line 0 reproduces its exact plain text.
    let mut rebuilt = String::new();
    for (i, row) in wrapped.rows.iter().filter(|r| r.line == 0).enumerate() {
        assert_eq!(row.continuation, i > 0);
        rebuilt.push_str(&log.lines[0].plain[row.byte_range()]);
    }
    assert_eq!(rebuilt, log.lines[0].plain);

    // O(log N) lookup maps logical lines back to their first visual row.
    assert_eq!(
        visual_row_for_line(0, &[0, 1], Some(&wrapped.rows)),
        Some(0)
    );
    let line1_first = wrapped.rows.iter().position(|r| r.line == 1).unwrap();
    assert_eq!(
        visual_row_for_line(1, &[0, 1], Some(&wrapped.rows)),
        Some(line1_first)
    );

    // ANSI + search highlights slice and rebase cleanly across every wrapped visual row.
    let base = ink.text;
    let match_style = ink.match_style(true);
    let ranges = match_ranges(&log.lines[0].plain, "needle");
    let full = line_highlights(
        &log.lines[0].spans,
        log.lines[0].plain.len(),
        &ranges,
        |s| ink.highlight(s, base),
        match_style,
    );
    let mut saw_match_highlight = false;
    for row in wrapped.rows.iter().filter(|r| r.line == 0) {
        let sliced = slice_highlights(&full, row.byte_range());
        let slice_len = row.byte_range().len();
        for (r, style) in &sliced {
            assert!(r.start < r.end && r.end <= slice_len);
            if style.background_color == match_style.background_color {
                saw_match_highlight = true;
            }
        }
    }
    assert!(
        saw_match_highlight,
        "search highlight must survive line wrap slicing"
    );

    // Unbroken multi-byte UTF-8 runs split on valid char boundaries.
    let unicode_text = "ビルド失敗".repeat(8);
    let unicode_slices = wrap_line_slices(&unicode_text, 12);
    assert!(unicode_slices.len() > 2);
    let joined: String = unicode_slices
        .iter()
        .map(|r| &unicode_text[r.clone()])
        .collect();
    assert_eq!(joined, unicode_text);
}

#[test]
fn scrollbar_markers_map_errors_warnings_and_matches_in_wrapped_and_unwrapped_modes() {
    let text = format!(
        "ok\n::warning::warn one\n{}\n::error::boom\nmatch_me",
        "x".repeat(90)
    );
    let log = ParsedJobLog::parse(&text, &[]);
    let visible = vec![0, 1, 2, 3, 4];
    let unwrapped_markers = build_scrollbar_markers(
        visible.len(),
        &visible,
        None,
        &log.error_lines,
        &log.warning_lines,
        &[4],
    );
    assert!(
        unwrapped_markers
            .iter()
            .any(|m| m.kind == ScrollbarMarkerKind::Remove)
    );
    assert!(
        unwrapped_markers
            .iter()
            .any(|m| m.kind == ScrollbarMarkerKind::Modify)
    );
    assert!(
        unwrapped_markers
            .iter()
            .any(|m| m.kind == ScrollbarMarkerKind::Add)
    );

    let wrapped = build_wrap_rows(&log, &visible, 32);
    let wrapped_markers = build_scrollbar_markers(
        wrapped.rows.len(),
        &visible,
        Some(&wrapped.rows),
        &log.error_lines,
        &log.warning_lines,
        &[4],
    );
    let err_marker = wrapped_markers
        .iter()
        .find(|m| m.kind == ScrollbarMarkerKind::Remove)
        .expect("error marker in wrapped mode");
    let err_row = visual_row_for_line(3, &visible, Some(&wrapped.rows)).unwrap();
    let expected_start = err_row as f32 / wrapped.rows.len() as f32;
    assert!((err_marker.start - expected_start).abs() < 0.01);
}

#[test]
fn scope_search_finds_lines_off_any_fold() {
    let log = ParsedJobLog::parse(
        "one\n::group::G\nÉCHEC inside\n::endgroup::\nlast échec",
        &[],
    );
    let scope = log.visible_lines(&HashSet::new(), None, false);
    let matcher = Matcher::new("échec").unwrap();
    assert_eq!(matcher.find(&log, &scope), vec![2, 3]);
    assert_eq!(matcher.find(&log, &[0, 3]), vec![3]);
    assert_eq!(Matcher::new("ONE").unwrap().find(&log, &scope), vec![0]);
    assert!(Matcher::new("").is_none());
}

#[test]
fn groups_fold_unfold_and_open_around_a_search_match() {
    let log = ParsedJobLog::parse(
        "top\n::group::Outer\n##[group]Inner\nneedle\n##[endgroup]\nouter body\n::endgroup::\nafter",
        &[],
    );
    let mut collapsed: HashSet<usize> = log.groups.iter().map(|group| group.id).collect();
    assert_eq!(log.visible_lines(&collapsed, None, false), vec![0, 1, 5]);

    assert!(!toggle_group(&mut collapsed, 0));
    assert_eq!(
        log.visible_lines(&collapsed, None, false),
        vec![0, 1, 2, 4, 5]
    );
    assert!(!toggle_group(&mut collapsed, 1));
    assert_eq!(
        log.visible_lines(&collapsed, None, false),
        vec![0, 1, 2, 3, 4, 5]
    );
    assert!(toggle_group(&mut collapsed, 0));
    assert_eq!(log.visible_lines(&collapsed, None, false), vec![0, 1, 5]);
    assert!(!collapsed.contains(&1));

    let mut collapsed = HashSet::from([0, 1]);
    assert!(reveal_line(&mut collapsed, &log, 3));
    assert!(collapsed.is_empty());
    assert!(!reveal_line(&mut collapsed, &log, 3));
    let mut collapsed = HashSet::from([1]);
    assert!(!reveal_line(&mut collapsed, &log, 2));
    assert_eq!(collapsed, HashSet::from([1]));
}

#[test]
fn highlights_split_ansi_runs_at_search_matches() {
    let theme = AppTheme::gitcomet_dark();
    let mut ink = LogInk::new(theme);
    let red = AnsiStyle {
        fg: AnsiColor::Named(1),
        bold: true,
        ..AnsiStyle::default()
    };
    let line = &ParsedJobLog::parse("\x1b[1;31merror\x1b[0m: cannot find value", &[]).lines[0];
    assert_eq!(line.plain, "error: cannot find value");
    let base = ink.text;
    let match_style = ink.match_style(true);
    let ranges = match_ranges(&line.plain, "or: c");
    assert_eq!(ranges, vec![3..8]);
    let highlights = line_highlights(
        &line.spans,
        line.plain.len(),
        &ranges,
        |style| ink.highlight(style, base),
        match_style,
    );
    let spans: Vec<_> = highlights.iter().map(|(range, _)| range.clone()).collect();
    assert_eq!(spans, vec![0..3, 3..5, 5..8]);
    let red_ink = style::ansi_named_color(theme, 1);
    assert_eq!(highlights[0].1.color, Some(hsla(red_ink)));
    assert_eq!(highlights[0].1.font_weight, Some(FontWeight::BOLD));
    assert_eq!(highlights[0].1.background_color, None);
    for (_, style) in &highlights[1..] {
        assert_eq!(style.color, match_style.color);
        assert_eq!(
            style.background_color,
            Some(hsla(ink.palette.log_active_match_bg))
        );
    }
    assert_eq!(highlights[1].1.font_weight, Some(FontWeight::BOLD));
    assert_eq!(highlights[2].1.font_weight, None);
    assert!(
        highlights[1..]
            .iter()
            .all(|(_, style)| style.fade_out.is_none())
    );
    assert_ne!(ink.highlight(&red, base), None);
    assert_eq!(ink.highlight(&AnsiStyle::default(), base), None);

    let plain = &ParsedJobLog::parse("plain text here", &[]).lines[0];
    let matches = match_ranges(&plain.plain, "text");
    let passive = ink.match_style(false);
    let highlights = line_highlights(
        &plain.spans,
        plain.plain.len(),
        &matches,
        |style| ink.highlight(style, base),
        passive,
    );
    assert_eq!(highlights.len(), 1);
    assert_eq!(highlights[0].0, 6..10);
    assert_eq!(
        highlights[0].1.background_color,
        Some(hsla(ink.palette.log_match_bg))
    );

    let highlights = line_highlights(
        &line.spans,
        4,
        &ranges,
        |style| ink.highlight(style, base),
        match_style,
    );
    let spans: Vec<_> = highlights.iter().map(|(range, _)| range.clone()).collect();
    assert_eq!(spans, vec![0..3, 3..4]);
}

#[test]
fn rgb_converts_to_hsl_in_degrees() {
    use gitcomet_ui_kit::gpui::rgb;
    for (hex, (hue, saturation, lightness)) in [
        (0xff0000, (0.0, 1.0, 0.5)),
        (0x00ff00, (120.0, 1.0, 0.5)),
        (0x0000ff, (240.0, 1.0, 0.5)),
        (0xff00ff, (300.0, 1.0, 0.5)),
        (0x808080, (0.0, 0.0, 128.0 / 255.0)),
        (0xffffff, (0.0, 0.0, 1.0)),
    ] {
        let color = hsla(rgb(hex));
        let close = |a: f32, b: f32| (a - b).abs() < 1e-3;
        assert!(
            close(color.hue.into_degrees().rem_euclid(360.0), hue)
                && close(color.saturation, saturation)
                && close(color.lightness, lightness)
                && close(color.alpha, 1.0),
            "#{hex:06x} -> {color:?}"
        );
    }
    assert_eq!(hsla(with_alpha(rgb(0xff0000), 0.25)).alpha, 0.25);
}

#[test]
fn match_ink_reads_at_aa_on_both_themes() {
    use gitcomet_ui_kit::theme::contrast_ratio;
    for theme in [AppTheme::gitcomet_dark(), AppTheme::gitcomet_light()] {
        let ink = LogInk::new(theme);
        for (text, fill) in [
            (ink.match_text, ink.palette.log_match_bg),
            (ink.active_match_text, ink.palette.log_active_match_bg),
            (ink.text, ink.palette.log_bg),
            (ink.text, ink.palette.log_error_bg),
        ] {
            let ratio = contrast_ratio(text, fill);
            assert!(
                ratio >= WCAG_AA_TEXT - 0.01,
                "dark={} {ratio}",
                theme.is_dark
            );
        }
    }
}

#[test]
fn failure_lands_on_the_failed_steps_first_error() {
    let steps = [
        step(
            1,
            Some("success"),
            Some(("1970-01-01T00:00:01Z", "1970-01-01T00:00:02Z")),
        ),
        step(
            2,
            Some("failure"),
            Some(("1970-01-01T00:00:03Z", "1970-01-01T00:00:05Z")),
        ),
    ];
    let windows = step_windows(&steps);
    let with_error = ParsedJobLog::parse(
        "1970-01-01T00:00:01Z ::error::early\n1970-01-01T00:00:03Z build\n1970-01-01T00:00:04Z ::error::broke\n1970-01-01T00:00:05Z exit 1",
        &windows,
    );
    assert_eq!(failure_line(&with_error, &steps, true), Some(2));
    let without_error = ParsedJobLog::parse(
        "1970-01-01T00:00:01Z ok\n1970-01-01T00:00:03Z build\n1970-01-01T00:00:05Z exit 1",
        &windows,
    );
    assert_eq!(failure_line(&without_error, &steps, true), Some(2));
    let passing = [steps[0].clone()];
    assert_eq!(failure_line(&with_error, &passing, true), Some(0));
    assert_eq!(failure_line(&with_error, &passing, false), None);
}

#[test]
fn copied_text_and_widest_row_follow_the_shown_lines() {
    let log = ParsedLog::new(
        "1970-01-01T00:00:01Z a\n1970-01-01T00:00:02Z ::error::much longer\nmid",
        &[],
    );
    assert_eq!(lines_text(&log.log, &[0, 2], false), "a\nmid");
    assert_eq!(lines_text(&log.log, &[1], true), "00:00:02 much longer");
    assert_eq!(log.widths, [3, 2 + 7 + 11, 5]);
    assert_eq!(widest_cells(&[0, 1, 2], &log.widths), 20);
    assert_eq!(widest_cells(&[0, 2], &log.widths), 5);
    assert_eq!(widest_cells(&[], &log.widths), 0);
    assert_eq!(widest_cells(&[9], &log.widths), 0);
}

#[test]
fn row_width_comes_from_cells_not_layout() {
    assert_eq!(cells("plain ascii"), 11);
    assert_eq!(cells("Échec"), 5);
    assert_eq!(cells("\tx"), 5);
    assert_eq!(cells("ビルド失敗 ✅"), 13);
    let log = ParsedLog::new(&format!("{}\nshort", "x".repeat(MAX_DRAWN_BYTES + 10)), &[]);
    assert_eq!(usize::from(log.widths[0]), MAX_DRAWN_BYTES + 24 + 2);

    let scale = UiScale::from_percent(100);
    let metrics = RowMetrics::new(scale, 100_000, true);
    let gutters = metrics.row_width(0);
    assert_eq!(
        gutters,
        metrics.accent + metrics.line_numbers + metrics.timestamp + metrics.indent * 1.5
    );
    let wide = metrics.row_width(log.widths[0]);
    let advance = f32::from(metrics.font) * MONO_ADVANCE;
    assert!(wide - gutters >= px(advance * f32::from(log.widths[0])));
    assert!(wide - gutters < px(advance * f32::from(log.widths[0]) + 1.0));
    assert!(RowMetrics::new(scale, 10, false).row_width(5) < metrics.row_width(5));
}

#[test]
fn ansi_ink_reads_at_aa_over_its_own_background_wash() {
    use gitcomet_ui_kit::theme::contrast_ratio;
    for theme in [AppTheme::gitcomet_dark(), AppTheme::gitcomet_light()] {
        let mut ink = LogInk::new(theme);
        let base = ink.text;
        let colors = (0..16)
            .map(AnsiColor::Named)
            .chain([AnsiColor::Indexed(196), AnsiColor::Rgb(250, 250, 40)])
            .chain([AnsiColor::Default]);
        for fg in colors.clone() {
            for bg in colors.clone().filter(|bg| *bg != AnsiColor::Default) {
                let style = AnsiStyle {
                    fg,
                    bg,
                    ..AnsiStyle::default()
                };
                let (Some(text), Some(wash)) = ink.ansi_ink(&style, base) else {
                    panic!("{fg:?} on {bg:?} has ink and a wash");
                };
                let ratio = contrast_ratio(text, wash);
                assert!(
                    ratio >= WCAG_AA_TEXT - 0.01,
                    "dark={} {fg:?} on {bg:?}: {ratio}",
                    theme.is_dark
                );
            }
        }
        let red = AnsiStyle {
            fg: AnsiColor::Named(1),
            ..AnsiStyle::default()
        };
        assert_eq!(
            ink.ansi_ink(&red, base),
            (Some(style::ansi_named_color(theme, 1)), None)
        );
    }
}

#[test]
fn log_keys_scroll_search_and_step_errors() {
    let key = |key: &str, key_char: Option<&str>, modifiers: Modifiers| {
        log_key(&Keystroke {
            modifiers,
            key: key.into(),
            key_char: key_char.map(str::to_owned),
        })
    };
    let none = Modifiers::default();
    let shift = Modifiers::shift();
    let alt = Modifiers::alt();
    let scroll = |step| Some(LogKey::Scroll(step));
    assert_eq!(key("up", None, none), scroll(Step::By(-1)));
    assert_eq!(key("k", Some("k"), none), scroll(Step::By(-1)));
    assert_eq!(key("down", None, none), scroll(Step::By(1)));
    assert_eq!(key("j", Some("j"), none), scroll(Step::By(1)));
    assert_eq!(key("pageup", None, none), scroll(Step::Page(-1)));
    assert_eq!(key("pagedown", None, none), scroll(Step::Page(1)));
    assert_eq!(key("home", None, none), scroll(Step::First));
    assert_eq!(key("g", Some("g"), none), scroll(Step::First));
    assert_eq!(key("end", None, none), scroll(Step::Last));
    assert_eq!(key("g", Some("G"), shift), scroll(Step::Last));
    assert_eq!(key("g", Some("G"), none), scroll(Step::Last));
    assert_eq!(key("/", Some("/"), none), Some(LogKey::Search));
    assert_eq!(key("7", Some("/"), shift), Some(LogKey::Search));
    assert_eq!(key("up", None, alt), Some(LogKey::PrevError));
    assert_eq!(key("down", None, alt), Some(LogKey::NextError));
    assert_eq!(key("j", None, Modifiers::control()), None);
    assert_eq!(key("down", None, shift), None);
    assert_eq!(key("x", Some("x"), none), None);

    let row = px(20.0);
    assert_eq!(page_rows(px(0.0), row), PAGE_ROWS);
    assert_eq!(page_rows(px(410.0), row), 19);
    assert_eq!(page_rows(px(25.0), row), 1);
    assert_eq!(scrolled(px(0.0), px(20.0), px(100.0)), px(-20.0));
    assert_eq!(scrolled(px(-90.0), px(20.0), px(100.0)), px(-100.0));
    assert_eq!(scrolled(px(-10.0), px(-20.0), px(100.0)), px(0.0));
    assert_eq!(scrolled(px(0.0), px(20.0), px(-5.0)), px(0.0));
}

#[test]
fn spans_run_to_now_only_while_live() {
    let start = Some("1970-01-01T00:01:00Z");
    assert_eq!(
        span_secs(start, Some("1970-01-01T00:02:05Z"), false, 0),
        Some(65)
    );
    assert_eq!(span_secs(start, None, true, 90), Some(30));
    assert_eq!(span_secs(start, None, true, 10), Some(0));
    assert_eq!(span_secs(start, None, false, 90), None);
    assert_eq!(span_secs(None, None, true, 90), None);
}

#[test]
fn annotations_sort_worst_first() {
    let annotation = |level: &str| JobAnnotation {
        path: "src/lib.rs".into(),
        start_line: 1,
        end_line: 1,
        annotation_level: level.into(),
        message: String::new(),
        title: None,
        raw_details: None,
    };
    let mut annotations = [
        annotation("notice"),
        annotation("warning"),
        annotation("FAILURE"),
        annotation(""),
    ];
    annotations.sort_by_key(Level::of);
    let levels: Vec<_> = annotations.iter().map(Level::of).collect();
    assert_eq!(
        levels,
        [Level::Failure, Level::Warning, Level::Notice, Level::Notice]
    );
}

fn job(status: &str, conclusion: Option<&str>, steps: Vec<WorkflowStep>) -> WorkflowJob {
    WorkflowJob {
        id: 7,
        run_id: 1,
        run_attempt: Some(1),
        name: "test".into(),
        status: status.into(),
        conclusion: conclusion.map(str::to_owned),
        created_at: None,
        started_at: Some("1970-01-01T00:00:00Z".into()),
        completed_at: (status == "completed").then(|| "1970-01-01T00:01:00Z".into()),
        html_url: "https://github.com/octo/repo/actions/runs/1/job/7".into(),
        runner_name: None,
        runner_group_name: None,
        labels: Vec::new(),
        steps,
    }
}

fn log_result(text: &str) -> Load<JobLogResult> {
    Load::Ready(JobLogResult::Available {
        text: text.into(),
        truncated: false,
    })
}

fn open_log<'a>(
    cx: &'a mut TestAppContext,
    text: &str,
) -> (Entity<JobLogView>, &'a mut VisualTestContext) {
    let (view, cx) = cx.add_window_view(JobLogView::new);
    view.update_in(cx, |view, _, cx| {
        view.set_job(job("completed", Some("success"), Vec::new()), false, cx);
        view.set_logs(log_result(text), cx);
    });
    cx.run_until_parked();
    (view, cx)
}

#[gpui::test]
fn suspension_releases_log_data_and_restores_navigation(cx: &mut TestAppContext) {
    let raw: Arc<str> = "start\n::group::Tests\ninside\n::endgroup::\nlast".into();
    let (view, cx) = open_log(cx, &raw);
    let parsed = view.update_in(cx, |view, _, cx| {
        let LogState::Ready { log, .. } = &view.logs else {
            panic!("expected a parsed log");
        };
        let parsed = Arc::downgrade(log);
        view.set_logs(
            Load::Ready(JobLogResult::Available {
                text: raw.clone(),
                truncated: true,
            }),
            cx,
        );
        let (text, truncated) = view.logs.text().unwrap();
        assert!(Arc::ptr_eq(&text, &raw) && truncated);
        view.toggle_group(0, cx);
        view.selected_line = Some(2);
        view.toggle_wrap(cx);
        view.query = "inside".into();
        view.refresh_matches(0, Reveal::Match, cx);
        view.set_suspended(true, cx);
        parsed
    });
    cx.run_until_parked();
    assert!(parsed.upgrade().is_none());
    view.update_in(cx, |view, _, cx| {
        assert!(matches!(view.logs, LogState::Idle));
        assert!(view._wrap.is_none() && view._search.is_none() && view._parse.is_none());
        assert!(view.wrapped.is_none() && view.rows.is_empty() && view.scope.is_empty());
        assert_eq!((view.visible.capacity(), view.matches.capacity()), (0, 0));
        view.set_suspended(false, cx);
        view.set_logs(log_result(&raw), cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert!(view.collapsed.is_empty());
        assert_eq!(view.selected_line, Some(2));
        assert_eq!(view.matches, [2]);
        assert!(view.wrapped.is_some());
    });
}

#[gpui::test]
fn only_clicking_a_failed_jobs_action_requests_a_draft(cx: &mut TestAppContext) {
    let (view, cx) = open_log(cx, "context\n::error::broken\nexit 1");
    let requests = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    cx.update({
        let requests = requests.clone();
        |_, app| {
            app.subscribe(&view, move |_, event: &JobLogEvent, _| {
                if let JobLogEvent::SendFailure { job_id, excerpt } = event {
                    requests.borrow_mut().push((*job_id, excerpt.clone()));
                }
            })
            .detach();
        }
    });
    refresh_and_draw(cx);
    assert!(cx.debug_bounds("gh-job-log-send-failure").is_none());
    view.update_in(cx, |view, _, cx| {
        view.set_job(job("completed", Some("failure"), Vec::new()), false, cx);
        view.toggle_problems(cx);
        view.send_failure(99, cx);
    });
    refresh_and_draw(cx);
    assert!(requests.borrow().is_empty());
    let button = cx.debug_bounds("gh-job-log-send-failure").unwrap();
    cx.simulate_click(button.center(), Modifiers::default());
    let requests = requests.borrow();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, 7);
    assert!(requests[0].1.contains("L1 context\nL2 broken\nL3 exit 1"));
}

#[gpui::test]
fn suspending_stops_the_live_ticker_until_shown_again(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(JobLogView::new);
    let ticking = |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.ticker.is_some());
    let running = job("in_progress", None, Vec::new());
    view.update_in(cx, |view, _, cx| view.set_job(running.clone(), false, cx));
    assert!(ticking(cx));
    view.update_in(cx, |view, _, cx| view.set_suspended(true, cx));
    assert!(!ticking(cx));
    view.update_in(cx, |view, _, cx| view.set_job(running.clone(), false, cx));
    assert!(!ticking(cx));
    view.update_in(cx, |view, _, cx| view.set_suspended(false, cx));
    assert!(ticking(cx));
    view.update_in(cx, |view, _, cx| {
        view.set_job(job("completed", Some("success"), Vec::new()), false, cx);
        view.set_suspended(true, cx);
        view.set_suspended(false, cx);
    });
    assert!(!ticking(cx));
}

#[gpui::test]
fn search_runs_off_thread_and_folds_unicode_case(cx: &mut TestAppContext) {
    let (view, cx) = open_log(
        cx,
        "start\n::group::Tests\nÉchec: test_a\nok\n::endgroup::\nfinal échec",
    );
    view.update_in(cx, |view, _, cx| {
        assert_eq!(view.visible, [0, 1, 4]);
        assert_eq!(*view.scope, [0, 1, 2, 3, 4]);
        view.query = "ÉCHEC".into();
        view.refresh_matches(0, Reveal::Match, cx);
        assert!(view.matches.is_empty() && view.matcher.is_none());
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.matches, [2, 4]);
        assert_eq!(view.active_match, Some(0));
        assert_eq!(view.visible, [0, 1, 2, 3, 4]);
        let LogState::Ready { log, .. } = &view.logs else {
            panic!("the log is shown");
        };
        let matcher = view
            .matcher
            .as_deref()
            .expect("matches came with their matcher");
        assert_eq!(matcher.ranges(&log.log.lines[2].plain), vec![0..6]);
        assert_eq!(matcher.ranges(&log.log.lines[4].plain), vec![6..12]);
    });
    refresh_and_draw(cx);
    view.update_in(cx, |view, _, cx| {
        assert!(view.rows.peek(&2).is_some_and(|row| row.active));
        assert!(view.rows.peek(&4).is_some_and(|row| !row.active));
        view.go_to_match(true, cx);
    });
    refresh_and_draw(cx);
    view.read_with(cx, |view, _| {
        assert!(view.rows.peek(&2).is_some_and(|row| !row.active));
        assert!(view.rows.peek(&4).is_some_and(|row| row.active));
    });
    view.update_in(cx, |view, _, cx| {
        view.query = "ok".into();
        view.refresh_matches(0, Reveal::Nothing, cx);
        view.query = "start".into();
        view.refresh_matches(0, Reveal::Nothing, cx);
    });
    cx.run_until_parked();
    view.update_in(cx, |view, _, cx| {
        assert_eq!(view.matches, [0]);
        view.clear_search(cx);
        assert!(view.matches.is_empty() && view.matcher.is_none());
    });
}

#[gpui::test]
fn problems_filter_shows_problems_inside_folded_groups(cx: &mut TestAppContext) {
    let (view, cx) = open_log(
        cx,
        "::group::Lint\n::warning::unused import\nchecking\n::group::Inner\n::error::broken\n::endgroup::\n::endgroup::\ndone",
    );
    view.update_in(cx, |view, _, cx| {
        assert_eq!(view.visible, [0, 5]);
        view.toggle_problems(cx);
        assert_eq!(view.visible, [1, 4]);
        assert_eq!(*view.scope, [1, 4]);
        assert_eq!(view.collapsed, HashSet::from([0, 1]));
    });
    refresh_and_draw(cx);
    view.update_in(cx, |view, _, cx| {
        view.toggle_problems(cx);
        assert_eq!(view.visible, [0, 5]);
        assert_eq!(*view.scope, [0, 1, 2, 3, 4, 5]);
    });
}

#[gpui::test]
fn annotations_auto_collapse_without_failures_and_steps_collapse_to_sticky_breadcrumb(
    cx: &mut TestAppContext,
) {
    let (view, cx) = cx.add_window_view(JobLogView::new);
    let steps = vec![
        step(
            1,
            Some("success"),
            Some(("1970-01-01T00:00:01Z", "1970-01-01T00:00:02Z")),
        ),
        step(
            2,
            Some("failure"),
            Some(("1970-01-01T00:00:03Z", "1970-01-01T00:00:04Z")),
        ),
    ];
    view.update_in(cx, |view, _, cx| {
        view.set_job(job("completed", Some("failure"), steps), false, cx);
        view.set_annotations(
            vec![JobAnnotation {
                path: "src/lib.rs".into(),
                start_line: 1,
                end_line: 1,
                annotation_level: "warning".into(),
                message: "warn only".into(),
                title: None,
                raw_details: None,
            }],
            cx,
        );
        assert!(
            !view.annotations_open,
            "warning-only annotations should start collapsed"
        );
        view.set_logs(
            log_result("1970-01-01T00:00:01Z ::error::first\n1970-01-01T00:00:03Z ::error::second"),
            cx,
        );
    });
    cx.run_until_parked();

    // Collapse steps -> sticky breadcrumb bar renders inside the log pane.
    view.update_in(cx, |view, _, cx| {
        view.steps_open = false;
        cx.notify();
    });
    refresh_and_draw(cx);
    assert!(cx.debug_bounds("gh-job-step-breadcrumb").is_some());

    // Prev / Next error navigation steps through errors and selects the line.
    view.update_in(cx, |view, _, cx| {
        view.go_to_error(true, cx);
        assert_eq!(view.selected_line, Some(0));
        view.go_to_error(true, cx);
        assert_eq!(view.selected_line, Some(1));
        view.go_to_error(false, cx);
        assert_eq!(view.selected_line, Some(0));
    });

    // Toggle wrap runs off-thread and renders wrapped rows cleanly.
    view.update_in(cx, |view, _, cx| view.toggle_wrap(cx));
    cx.run_until_parked();
    refresh_and_draw(cx);
    view.read_with(cx, |view, _| {
        assert!(view.wrap);
        assert!(view.wrapped.is_some());
    });
}

#[gpui::test]
fn keys_scroll_the_focused_log_and_slash_searches(cx: &mut TestAppContext) {
    let text = (0..500)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (view, cx) = open_log(cx, &text);
    refresh_and_draw(cx);
    let offset = |cx: &mut VisualTestContext| {
        view.read_with(cx, |view, _| {
            f32::from(view.scroll.0.borrow().base_handle.offset().y)
        })
    };
    let (row, viewport) = view.update_in(cx, |view, window, cx| {
        window.focus(&view.focus, cx);
        let row = RowMetrics::new(UiScale::current(cx), 0, false).height;
        (row, view.viewport_height())
    });
    assert!(viewport > px(0.0));
    let row_px = f32::from(row);
    cx.simulate_keystrokes("j j down");
    assert_eq!(offset(cx), -3.0 * row_px);
    cx.simulate_keystrokes("k up");
    assert_eq!(offset(cx), -row_px);
    cx.simulate_keystrokes("pagedown");
    let page = page_rows(viewport, row) as f32;
    assert_eq!(offset(cx), -(1.0 + page) * row_px);
    cx.simulate_keystrokes("pageup");
    assert_eq!(offset(cx), -row_px);
    cx.simulate_keystrokes("shift-g");
    refresh_and_draw(cx);
    let bottom = 500.0 * row_px - f32::from(viewport);
    assert!(
        (offset(cx) + bottom).abs() < 1.0,
        "{} vs {bottom}",
        offset(cx)
    );
    cx.simulate_keystrokes("g");
    refresh_and_draw(cx);
    assert_eq!(offset(cx), 0.0);
    cx.simulate_keystrokes("end");
    refresh_and_draw(cx);
    assert!((offset(cx) + bottom).abs() < 1.0);
    cx.simulate_keystrokes("home");
    refresh_and_draw(cx);
    assert_eq!(offset(cx), 0.0);

    cx.simulate_keystrokes("/");
    let searching = view.update_in(cx, |view, window, cx| {
        view.search.read(cx).focus_handle().is_focused(window)
    });
    assert!(searching, "/ focuses the search field");
    cx.simulate_keystrokes("j");
    assert_eq!(offset(cx), 0.0);
}

#[gpui::test]
fn panels_give_way_so_the_log_stays_usable_on_short_windows(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(JobLogView::new);
    let height = px(560.0);
    cx.simulate_resize(size(px(1280.0), height));
    let steps = (1..=30).map(|n| step(n, Some("success"), None)).collect();
    let annotations = (0..100)
        .map(|n| JobAnnotation {
            path: "src/lib.rs".into(),
            start_line: n,
            end_line: n,
            annotation_level: "warning".into(),
            message: format!("lint {n}"),
            title: None,
            raw_details: None,
        })
        .collect();
    view.update_in(cx, |view, _, cx| {
        view.set_job(job("completed", Some("success"), steps), false, cx);
        view.set_annotations(annotations, cx);
        view.set_logs(log_result("one\ntwo\nthree"), cx);
    });
    cx.run_until_parked();
    refresh_and_draw(cx);
    let pane = cx
        .debug_bounds("gh-job-log-pane")
        .expect("the log pane is drawn");
    let least = view.update_in(cx, |_, _, cx| UiScale::current(cx).px(LOG_MIN_HEIGHT));
    assert!(pane.size.height >= least - px(0.5), "{pane:?}");
    assert!(pane.bottom() <= height + px(0.5), "{pane:?}");
    cx.simulate_resize(size(px(1280.0), px(1400.0)));
    refresh_and_draw(cx);
    let tall = cx
        .debug_bounds("gh-job-log-pane")
        .expect("the log pane is drawn");
    assert!(tall.size.height > pane.size.height + px(500.0), "{tall:?}");
}

#[gpui::test]
fn deferred_scroll_lands_after_async_wrap_on_reveal_and_toggle(cx: &mut TestAppContext) {
    let mut lines = Vec::new();
    for i in 0..120 {
        lines.push(format!("prefix {i} {}", "a".repeat(160)));
    }
    lines.push("##[group]Hidden failures".to_string());
    for i in 0..10 {
        lines.push(format!("inside group {i} {}", "b".repeat(160)));
    }
    lines.push("::error::hidden boom inside folded group".to_string());
    lines.push("##[endgroup]".to_string());
    let error_line = 120 + 1 + 10;
    let text = lines.join("\n");

    let (view, cx) = open_log(cx, &text);
    cx.simulate_resize(size(px(560.0), px(400.0)));
    refresh_and_draw(cx);

    // 1. Scroll down in unwrapped mode, then toggle Wrap ON -> deferred anchor lands after async wrap.
    view.update_in(cx, |view, _, cx| {
        view.scroll.scroll_to_item(40, ScrollStrategy::Top);
        view.toggle_wrap(cx);
        assert!(view.wrap);
        assert!(
            view.pending_scroll.is_some(),
            "toggle_wrap(ON) must defer scroll target while async wrap is in flight"
        );
    });
    cx.run_until_parked();
    refresh_and_draw(cx);
    view.read_with(cx, |view, _| {
        assert!(view.wrapped.is_some());
        assert!(view.pending_scroll.is_none());
        assert_eq!(view.top_line(), 40);
    });

    // 2. While wrap == true, reveal() a line inside a folded group:
    //    recompute_visible clears stale `wrapped`, records pending_scroll, and lands on the
    //    wrapped visual row once async wrap completes.
    view.update_in(cx, |view, _, cx| {
        view.reveal(error_line, ScrollStrategy::Center, cx);
        assert!(
            view.wrapped.is_none(),
            "recompute_visible must clear stale wrapped rows immediately"
        );
        assert_eq!(
            view.pending_scroll,
            Some((error_line, ScrollStrategy::Center))
        );
    });
    cx.run_until_parked();
    refresh_and_draw(cx);
    let expected_row = view.read_with(cx, |view, _| {
        assert!(view.pending_scroll.is_none());
        let wrapped = view.active_wrapped_rows().expect("wrapped rows built");
        let row = visual_row_for_line(error_line, &view.visible, Some(wrapped))
            .expect("revealed line present in wrapped rows");
        let top = view.top_line();
        assert!(
            top > 40 && top <= error_line,
            "expected viewport to scroll near revealed error_line {error_line}, got top_line {top}"
        );
        row
    });
    assert!(
        expected_row > error_line,
        "wrapped lines expand visual row index"
    );
}

#[gpui::test]
fn step_breadcrumb_navigation_skips_empty_skipped_and_out_of_scope_steps(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(JobLogView::new);
    let s1 = WorkflowStep {
        name: "Setup".into(),
        status: "completed".into(),
        conclusion: Some("success".into()),
        number: 1,
        started_at: Some("1970-01-01T00:00:00Z".into()),
        completed_at: Some("1970-01-01T00:00:02Z".into()),
    };
    let s2_skipped = WorkflowStep {
        name: "Skipped".into(),
        status: "completed".into(),
        conclusion: Some("skipped".into()),
        number: 2,
        started_at: None,
        completed_at: None,
    };
    let s3_info_only = WorkflowStep {
        name: "Build".into(),
        status: "completed".into(),
        conclusion: Some("success".into()),
        number: 3,
        started_at: Some("1970-01-01T00:00:03Z".into()),
        completed_at: Some("1970-01-01T00:00:05Z".into()),
    };
    let s4_failed = WorkflowStep {
        name: "Test".into(),
        status: "completed".into(),
        conclusion: Some("failure".into()),
        number: 4,
        started_at: Some("1970-01-01T00:00:06Z".into()),
        completed_at: Some("1970-01-01T00:00:08Z".into()),
    };
    let text = "\
1970-01-01T00:00:01Z ::warning::setup warn
1970-01-01T00:00:04Z compiling cleanly
1970-01-01T00:00:07Z ::error::test failed";

    view.update_in(cx, |view, _, cx| {
        view.set_job(
            job(
                "completed",
                Some("failure"),
                vec![s1, s2_skipped, s3_info_only, s4_failed],
            ),
            false,
            cx,
        );
        view.set_logs(log_result(text), cx);
    });
    cx.run_until_parked();
    refresh_and_draw(cx);

    // Start at step 1; Next skips empty/skipped step 2 and lands on step 3.
    view.update_in(cx, |view, _, cx| {
        view.scroll.scroll_to_item(0, ScrollStrategy::Top);
        assert_eq!(view.active_step().map(|s| s.number), Some(1));
        view.step_breadcrumb_navigate(1, cx);
        assert_eq!(view.active_step().map(|s| s.number), Some(3));
        // Prev skips step 2 again and returns to step 1.
        view.step_breadcrumb_navigate(-1, cx);
        assert_eq!(view.active_step().map(|s| s.number), Some(1));
    });

    // Under problems_only, step 3 has no errors/warnings -> Next skips BOTH step 2 and step 3 to land on step 4!
    view.update_in(cx, |view, _, cx| {
        view.toggle_problems(cx);
        assert_eq!(view.active_step().map(|s| s.number), Some(1));
        view.step_breadcrumb_navigate(1, cx);
        assert_eq!(view.active_step().map(|s| s.number), Some(4));
        view.step_breadcrumb_navigate(-1, cx);
        assert_eq!(view.active_step().map(|s| s.number), Some(1));
    });
}

#[test]
fn quick_copy_right_inset_stays_pinned_to_visible_viewport_in_unwrapped_mode() {
    let margin = px(6.0);
    // Wrapped mode uses margin directly.
    assert_eq!(
        quick_copy_right_inset(None, px(800.0), px(0.0), margin),
        margin
    );
    // Unwrapped row wider than viewport: button right edge = 4000 - inset = 794 (inside 800px viewport).
    let inset_at_zero = quick_copy_right_inset(Some(px(4000.0)), px(800.0), px(0.0), margin);
    assert_eq!(px(4000.0) - inset_at_zero, px(794.0));
    // Scrolled right by 500px: button right edge in row coords = 1294 -> screen x = 794.
    let inset_scrolled = quick_copy_right_inset(Some(px(4000.0)), px(800.0), px(-500.0), margin);
    assert_eq!(px(4000.0) - inset_scrolled - px(500.0), px(794.0));
    // Narrow unwrapped row fits in viewport: stays at margin.
    assert_eq!(
        quick_copy_right_inset(Some(px(400.0)), px(800.0), px(0.0), margin),
        margin
    );
}

#[test]
fn scrollbar_markers_filter_visible_before_subsampling_large_error_sets() {
    // 1,200 total errors across the full log (>= 512), but only 1 error is inside
    // the filtered `visible` slice (at odd index 1001 which `step_by(2)` over the full
    // error_lines list would skip).
    let visible = vec![1000, 1001, 1002];
    // Make only line 1001 an error in visible:
    let filtered_errors: Vec<usize> = (0..1200).filter(|&i| i != 1000 && i != 1002).collect();
    let markers =
        build_scrollbar_markers(visible.len(), &visible, None, &filtered_errors, &[], &[]);
    assert_eq!(
        markers.len(),
        1,
        "filtered step error marker must not be dropped by full-log subsampling"
    );
    assert_eq!(
        markers[0].kind,
        gitcomet_ui_kit::ScrollbarMarkerKind::Remove
    );
}
