//! GitHub Actions job log parser (timestamps, ANSI SGR, groups, annotations, search).

use crate::util::parse_timestamp;
use std::{collections::HashSet, ops::Range};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepWindow {
    pub number: u64,
    pub name: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AnsiColor {
    #[default]
    Default,
    Named(u8),
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct AnsiStyle {
    pub fg: AnsiColor,
    pub bg: AnsiColor,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledSpan {
    pub text: String,
    pub style: AnsiStyle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogAnnotationKind {
    Error,
    Warning,
    Notice,
    Debug,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogGroup {
    pub id: usize,
    pub parent: Option<usize>,
    pub title: String,
    pub header_line: usize,
    pub start_line: usize,
    /// Exclusive end of the group's body.
    pub end_line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedLogLine {
    pub index: usize,
    pub timestamp: Option<String>,
    pub timestamp_ms: Option<i64>,
    pub plain: String,
    pub spans: Vec<StyledSpan>,
    pub group_depth: usize,
    pub group_header_id: Option<usize>,
    pub parent_group: Option<usize>,
    pub annotation: Option<LogAnnotationKind>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepLogRange {
    pub step_number: u64,
    pub line_range: Range<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct ParsedJobLog {
    pub lines: Vec<ParsedLogLine>,
    pub groups: Vec<LogGroup>,
    pub step_ranges: Vec<StepLogRange>,
    pub error_lines: Vec<usize>,
    pub warning_lines: Vec<usize>,
}

impl ParsedJobLog {
    pub fn parse(raw: &str, steps: &[StepWindow]) -> Self {
        let mut log = Self::default();
        let mut open_groups: Vec<usize> = Vec::new();
        for raw_line in raw.strip_prefix('\u{feff}').unwrap_or(raw).lines() {
            let (timestamp, timestamp_ms, body) = split_timestamp(raw_line);
            let body = body
                .rsplit('\r')
                .find(|segment| !segment.is_empty())
                .unwrap_or("");
            let (mut plain, mut spans) = parse_ansi(body);
            let index = log.lines.len();
            let mut annotation = None;
            let mut group_header_id = None;
            if let Some((command, message)) = workflow_command(&plain) {
                match command {
                    "endgroup" => {
                        if let Some(id) = open_groups.pop() {
                            log.groups[id].end_line = index;
                        }
                        continue;
                    }
                    "group" => {
                        let id = log.groups.len();
                        log.groups.push(LogGroup {
                            id,
                            parent: open_groups.last().copied(),
                            title: message.to_owned(),
                            header_line: index,
                            start_line: index + 1,
                            end_line: index + 1,
                        });
                        group_header_id = Some(id);
                    }
                    "error" => {
                        log.error_lines.push(index);
                        annotation = Some(LogAnnotationKind::Error);
                    }
                    "warning" => {
                        log.warning_lines.push(index);
                        annotation = Some(LogAnnotationKind::Warning);
                    }
                    "notice" => annotation = Some(LogAnnotationKind::Notice),
                    "debug" => annotation = Some(LogAnnotationKind::Debug),
                    _ => {}
                }
                if group_header_id.is_some() || annotation.is_some() {
                    let mut prefix = plain.len() - message.len();
                    plain.drain(..prefix);
                    spans.retain_mut(|span| {
                        if span.text.len() <= prefix {
                            prefix -= span.text.len();
                            false
                        } else {
                            span.text.drain(..std::mem::take(&mut prefix));
                            true
                        }
                    });
                }
            }
            log.lines.push(ParsedLogLine {
                index,
                timestamp,
                timestamp_ms,
                plain,
                spans,
                group_depth: open_groups.len(),
                parent_group: open_groups.last().copied(),
                group_header_id,
                annotation,
            });
            if let Some(id) = group_header_id {
                open_groups.push(id);
            }
        }
        for id in open_groups {
            log.groups[id].end_line = log.lines.len();
        }
        log.step_ranges = map_steps(&log.lines, steps);
        log
    }

    pub fn line_range_for_step(&self, step_number: u64) -> Option<Range<usize>> {
        self.step_ranges
            .iter()
            .find(|step| step.step_number == step_number)
            .map(|step| step.line_range.clone())
    }

    pub fn enclosing_groups(&self, line_index: usize) -> Vec<usize> {
        let mut groups = Vec::new();
        let mut parent = self
            .lines
            .get(line_index)
            .and_then(|line| line.parent_group);
        while let Some(id) = parent {
            groups.push(id);
            parent = self.groups[id].parent;
        }
        groups.reverse();
        groups
    }

    pub fn visible_lines(
        &self,
        collapsed_groups: &HashSet<usize>,
        step_number: Option<u64>,
        only_errors_warnings: bool,
    ) -> Vec<usize> {
        let range = match step_number {
            Some(number) => self.line_range_for_step(number).unwrap_or_default(),
            None => 0..self.lines.len(),
        };
        let lines = &self.lines[range];
        if only_errors_warnings {
            return lines
                .iter()
                .filter(|line| {
                    matches!(
                        line.annotation,
                        Some(LogAnnotationKind::Error | LogAnnotationKind::Warning)
                    )
                })
                .map(|line| line.index)
                .collect();
        }

        let mut group_hidden = Vec::with_capacity(self.groups.len());
        for group in &self.groups {
            group_hidden.push(
                collapsed_groups.contains(&group.id)
                    || group.parent.is_some_and(|parent| group_hidden[parent]),
            );
        }
        lines
            .iter()
            .filter(|line| !line.parent_group.is_some_and(|group| group_hidden[group]))
            .map(|line| line.index)
            .collect()
    }

    pub fn search(&self, query: &str) -> Vec<usize> {
        if query.is_empty() {
            return Vec::new();
        }
        let lowercase = (!query.is_ascii()).then(|| query.to_lowercase());
        self.lines
            .iter()
            .filter(|line| {
                if let Some(query) = &lowercase {
                    line.plain.to_lowercase().contains(query)
                } else {
                    line.plain
                        .as_bytes()
                        .windows(query.len())
                        .any(|window| window.eq_ignore_ascii_case(query.as_bytes()))
                }
            })
            .map(|line| line.index)
            .collect()
    }

    pub fn plain_text(&self, include_timestamps: bool, range: Option<Range<usize>>) -> String {
        let range = range.unwrap_or(0..self.lines.len());
        let mut output = String::new();
        let lines = self
            .lines
            .get(range.start..range.end.min(self.lines.len()))
            .unwrap_or_default();
        for (index, line) in lines.iter().enumerate() {
            if index != 0 {
                output.push('\n');
            }
            if include_timestamps && let Some(timestamp) = &line.timestamp {
                output.push_str(timestamp);
                output.push(' ');
            }
            output.push_str(&line.plain);
        }
        output
    }
}

fn workflow_command(line: &str) -> Option<(&str, &str)> {
    if let Some(command) = line.strip_prefix("##[") {
        return command.split_once(']');
    }
    let (command, message) = line.strip_prefix("::")?.split_once("::")?;
    let name = command.split_once(' ').map_or(command, |(name, _)| name);
    Some((name, message))
}

fn split_timestamp(line: &str) -> (Option<String>, Option<i64>, &str) {
    if let Some((prefix, body)) = line.split_once(' ')
        && let Some(parts) = timestamp_parts(prefix)
    {
        let clock = &prefix[11..19];
        let display = parts
            .fraction_ms
            .map_or_else(|| clock.to_owned(), |millis| format!("{clock}.{millis:03}"));
        return (Some(display), Some(parts.utc_ms), body);
    }
    (None, None, line)
}

struct TimestampParts {
    utc_ms: i64,
    fraction_ms: Option<u16>,
    whole_second: bool,
}

pub(super) fn timestamp_millis(timestamp: &str) -> Option<i64> {
    Some(timestamp_parts(timestamp)?.utc_ms)
}

fn timestamp_parts(timestamp: &str) -> Option<TimestampParts> {
    let (clock, tail) = timestamp.split_at_checked(19)?;
    if !clock.bytes().enumerate().all(|(index, byte)| match index {
        4 | 7 => byte == b'-',
        10 => byte == b'T',
        13 | 16 => byte == b':',
        _ => byte.is_ascii_digit(),
    }) {
        return None;
    }
    let year = clock[..4].parse::<u16>().ok()?;
    let days_in_month = match &clock[5..7] {
        "01" | "03" | "05" | "07" | "08" | "10" | "12" => "31",
        "04" | "06" | "09" | "11" => "30",
        "02" if year.is_multiple_of(4)
            && (!year.is_multiple_of(100) || year.is_multiple_of(400)) =>
        {
            "29"
        }
        "02" => "28",
        _ => return None,
    };
    if !("01"..=days_in_month).contains(&&clock[8..10])
        || &clock[11..13] > "23"
        || &clock[14..16] > "59"
        || &clock[17..19] > "60"
    {
        return None;
    }
    let (fraction, offset_secs) = if let Some(fraction) = tail.strip_suffix(['Z', 'z']) {
        (fraction, 0)
    } else {
        let (fraction, offset) = tail.split_at_checked(tail.len().checked_sub(6)?)?;
        let [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] = *offset.as_bytes() else {
            return None;
        };
        if ![h1, h2, m1, m2].iter().all(u8::is_ascii_digit) {
            return None;
        }
        let digits = |first, second| i64::from(first - b'0') * 10 + i64::from(second - b'0');
        let (hours, minutes) = (digits(h1, h2), digits(m1, m2));
        if hours > 23 || minutes > 59 {
            return None;
        }
        let seconds = hours * 3_600 + minutes * 60;
        (fraction, if sign == b'-' { -seconds } else { seconds })
    };
    let mut whole_second = true;
    let fraction_ms = if fraction.is_empty() {
        None
    } else {
        let fraction = fraction.strip_prefix('.')?;
        if !(1..=9).contains(&fraction.len()) || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        whole_second = fraction.bytes().all(|byte| byte == b'0');
        let mut millis = 0;
        for digit in fraction.bytes().chain([b'0'; 3]).take(3) {
            millis = millis * 10 + u16::from(digit - b'0');
        }
        Some(millis)
    };
    Some(TimestampParts {
        utc_ms: (parse_timestamp(clock)? - offset_secs) * 1_000
            + i64::from(fraction_ms.unwrap_or(0)),
        fraction_ms,
        whole_second,
    })
}

fn parse_ansi(mut text: &str) -> (String, Vec<StyledSpan>) {
    let mut plain = String::new();
    let mut spans: Vec<StyledSpan> = Vec::new();
    let mut style = AnsiStyle::default();
    loop {
        let (chunk, escape) = text
            .split_once('\x1b')
            .map_or((text, None), |(chunk, rest)| (chunk, Some(rest)));
        if !chunk.is_empty() {
            plain.push_str(chunk);
            if let Some(span) = spans.last_mut().filter(|span| span.style == style) {
                span.text.push_str(chunk);
            } else {
                spans.push(StyledSpan {
                    text: chunk.to_owned(),
                    style,
                });
            }
        }
        let Some(escape) = escape else { break };
        text = if let Some(csi) = escape.strip_prefix('[') {
            let parameter_len = csi
                .bytes()
                .take_while(|byte| (0x20..=0x3f).contains(byte))
                .count();
            let (parameters, tail) = csi.split_at(parameter_len);
            if let Some(final_byte @ 0x40..=0x7e) = tail.as_bytes().first().copied() {
                if final_byte == b'm' {
                    apply_sgr(parameters, &mut style);
                }
                &tail[1..]
            } else {
                tail
            }
        } else if let Some(osc) = escape.strip_prefix(']') {
            osc.match_indices(['\x07', '\x1b'])
                .find_map(|(index, control)| {
                    let tail = &osc[index + 1..];
                    if control == "\x07" {
                        Some(tail)
                    } else {
                        tail.strip_prefix('\\')
                    }
                })
                .unwrap_or("")
        } else {
            escape
        };
    }
    (plain, spans)
}

fn apply_sgr(parameters: &str, style: &mut AnsiStyle) {
    if !parameters
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b';' | b':'))
    {
        return;
    }
    let mut parameters = parameters.split(';');
    while let Some(parameter) = parameters.next() {
        if let Some((code, subparameters)) = parameter.split_once(':') {
            apply_colon_color(code, subparameters, style);
            continue;
        }
        let code = if parameter.is_empty() {
            Ok(0)
        } else {
            parameter.parse::<u8>()
        };
        match code {
            Ok(0) => *style = AnsiStyle::default(),
            Ok(1) => style.bold = true,
            Ok(2) => style.dim = true,
            Ok(3) => style.italic = true,
            Ok(4) => style.underline = true,
            Ok(22) => {
                style.bold = false;
                style.dim = false;
            }
            Ok(23) => style.italic = false,
            Ok(24) => style.underline = false,
            Ok(code @ 30..=37) => style.fg = AnsiColor::Named(code - 30),
            Ok(39) => style.fg = AnsiColor::Default,
            Ok(code @ 40..=47) => style.bg = AnsiColor::Named(code - 40),
            Ok(49) => style.bg = AnsiColor::Default,
            Ok(code @ 90..=97) => style.fg = AnsiColor::Named(code - 90 + 8),
            Ok(code @ 100..=107) => style.bg = AnsiColor::Named(code - 100 + 8),
            Ok(code @ (38 | 48)) => {
                if let Some(color) = parameters
                    .next()
                    .and_then(|mode| extended_color(mode, &mut parameters))
                {
                    if code == 38 {
                        style.fg = color;
                    } else {
                        style.bg = color;
                    }
                }
            }
            _ => {}
        }
    }
}

fn apply_colon_color(code: &str, subparameters: &str, style: &mut AnsiStyle) {
    let target = match code {
        "38" => &mut style.fg,
        "48" => &mut style.bg,
        _ => return,
    };
    let mut channels = subparameters.split(':');
    if let Some(mode) = channels.next() {
        if mode == "2" && channels.clone().take(5).count() == 4 {
            channels.next(); // Optional color space ID.
        }
        if let Some(color) = extended_color(mode, &mut channels)
            && channels.next().is_none()
        {
            *target = color;
        }
    }
}

fn extended_color<'a>(
    mode: &str,
    parameters: &mut impl Iterator<Item = &'a str>,
) -> Option<AnsiColor> {
    match mode.parse::<u8>().ok()? {
        5 => {
            let index = parameters.next()?.parse::<u8>().ok()?;
            Some(if index < 16 {
                AnsiColor::Named(index)
            } else {
                AnsiColor::Indexed(index)
            })
        }
        2 => {
            let channels = [parameters.next(), parameters.next(), parameters.next()];
            let [red, green, blue] = channels.map(|channel| channel?.parse::<u8>().ok());
            Some(AnsiColor::Rgb(red?, green?, blue?))
        }
        _ => None,
    }
}

fn map_steps(lines: &[ParsedLogLine], steps: &[StepWindow]) -> Vec<StepLogRange> {
    let mut windows = steps
        .iter()
        .filter_map(|step| {
            let started = step.started_at.as_deref().and_then(timestamp_millis);
            let completed = step
                .completed_at
                .as_deref()
                .and_then(timestamp_parts)
                .map(|parts| parts.utc_ms + if parts.whole_second { 999 } else { 0 });
            (started.is_some() || completed.is_some()).then_some((step.number, started, completed))
        })
        .peekable();
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while let Some((step_number, started, completed)) = windows.next() {
        let next_start = windows.peek().and_then(|&(_, started, _)| started);
        if let Some(started) = started {
            while let Some(line) = lines.get(cursor) {
                if line.timestamp_ms.is_some_and(|time| {
                    time >= started || next_start.is_some_and(|next| time >= next)
                }) {
                    break;
                }
                cursor += 1;
            }
        }
        let start = cursor;
        // The next start is exclusive, even when it cuts short a whole-second extension.
        while let Some(line) = lines.get(cursor) {
            if line.timestamp_ms.is_some_and(|time| {
                completed.is_some_and(|end| time > end)
                    || next_start.is_some_and(|next| time >= next)
            }) {
                break;
            }
            cursor += 1;
        }
        ranges.push(StepLogRange {
            step_number,
            line_range: start..cursor,
        });
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_bom_and_keeps_the_last_nonempty_progress_update() {
        let log = ParsedJobLog::parse(
            "\u{feff}first\r\n1970-01-01T00:00:00.2Z 0%\r50%\r\r100%\r\r\n\r\nlast\n",
            &[],
        );
        assert_eq!(log.plain_text(false, None), "first\n100%\n\nlast");
        assert_eq!(log.lines[1].timestamp_ms, Some(200));
        assert!(log.lines[2].spans.is_empty());
    }

    #[test]
    fn extracts_utc_timestamps_at_millisecond_precision() {
        for (prefix, display, millis) in [
            ("1970-01-01T00:00:00Z", "00:00:00", 0),
            ("1970-01-01T00:00:00.1Z", "00:00:00.100", 100),
            ("1970-01-01T00:00:00.01Z", "00:00:00.010", 10),
            ("1970-01-01T00:01:02.003456789Z", "00:01:02.003", 62_003),
            ("1969-12-31T23:59:59.9999999Z", "23:59:59.999", -1),
            ("2026-11-28T22:11:27Z", "22:11:27", 1_795_903_887_000),
            ("1970-01-01T00:00:00z", "00:00:00", 0),
            ("1970-01-01T00:30:00+00:30", "00:30:00", 0),
            ("1970-01-01T00:30:00.123+01:15", "00:30:00.123", -2_699_877),
            (
                "2020-01-20T09:42:40.000-08:00",
                "09:42:40.000",
                1_579_542_160_000,
            ),
        ] {
            let log = ParsedJobLog::parse(&format!("{prefix} message"), &[]);
            let line = &log.lines[0];
            assert_eq!(line.timestamp.as_deref(), Some(display));
            assert_eq!(line.timestamp_ms, Some(millis));
            assert_eq!(line.plain, "message");
        }
        for prefix in [
            "1970/01/01T00:00:00Z",
            "1970-01-01T00:00:00.Z",
            "1970-01-01T00:00:00.1234567890Z",
            "1970-02-29T00:00:00Z",
            "1970-01-01T00:00:00",
            "1970-01-01T00:00:00+0100",
            "1970-01-01T00:00:00+é:00",
            "1970-01-01T00:00:00+24:00",
            "1970-01-01T00:00:00-00:60",
        ] {
            let raw = format!("{prefix} message");
            let log = ParsedJobLog::parse(&raw, &[]);
            assert_eq!(log.lines[0].timestamp_ms, None);
            assert_eq!(log.lines[0].plain, raw);
        }
    }

    #[test]
    fn applies_sgr_colors_and_attributes_and_coalesces_spans() {
        let log = ParsedJobLog::parse(
            "a\x1b[1;2;3;4;31;104mb\x1b[31mc\x1b[22;23;24;39;49md\x1b[96;42me\x1b[38;5;196;48;5;15mf\x1b[38;2;12;34;56;48;2;255;0;128mg\x1b[0mh\x1b[1mi\nnext",
            &[],
        );
        let line = &log.lines[0];
        assert_eq!(line.plain, "abcdefghi");
        let styles = [
            ("a", AnsiStyle::default()),
            (
                "bc",
                AnsiStyle {
                    fg: AnsiColor::Named(1),
                    bg: AnsiColor::Named(12),
                    bold: true,
                    dim: true,
                    italic: true,
                    underline: true,
                },
            ),
            ("d", AnsiStyle::default()),
            (
                "e",
                AnsiStyle {
                    fg: AnsiColor::Named(14),
                    bg: AnsiColor::Named(2),
                    ..AnsiStyle::default()
                },
            ),
            (
                "f",
                AnsiStyle {
                    fg: AnsiColor::Indexed(196),
                    bg: AnsiColor::Named(15),
                    ..AnsiStyle::default()
                },
            ),
            (
                "g",
                AnsiStyle {
                    fg: AnsiColor::Rgb(12, 34, 56),
                    bg: AnsiColor::Rgb(255, 0, 128),
                    ..AnsiStyle::default()
                },
            ),
            ("h", AnsiStyle::default()),
            (
                "i",
                AnsiStyle {
                    bold: true,
                    ..AnsiStyle::default()
                },
            ),
        ];
        assert_eq!(line.spans.len(), styles.len());
        for (span, (text, style)) in line.spans.iter().zip(styles) {
            assert_eq!(span.text, text);
            assert_eq!(span.style, style);
        }
        assert_eq!(log.lines[1].spans[0].style, AnsiStyle::default());
    }

    #[test]
    fn strips_csi_osc_and_truncated_escape_sequences() {
        let log = ParsedJobLog::parse(
            "a\x1b[2Kb\x1b]0;label\x07c\x1b]8;;https://example.com\x1b\\d\x1b]8;;\x1b\\e\x1b[32;\nf\x1b]truncated\ng\x1b\nh\x1b[12é\x1b[38;2;999;1;2m!",
            &[],
        );
        assert_eq!(log.plain_text(false, None), "abcde\nf\ng\nhé!");
        for line in log.lines {
            assert_eq!(line.spans.len(), 1);
            assert_eq!(line.spans[0].style, AnsiStyle::default());
        }
    }

    #[test]
    fn applies_colon_sgr_colors_alongside_other_parameters() {
        let log = ParsedJobLog::parse(
            "\x1b[1;38:2::12:34:56;48:5:196;4ma\x1b[22;38:5:15;48:2:0:4:5:6mb\x1b[38:2:7:8:9;48:2:999:8:9;24mc\x1b[38:5:0:1;49;3md",
            &[],
        );
        let line = &log.lines[0];
        assert_eq!(line.plain, "abcd");
        let styles = [
            AnsiStyle {
                fg: AnsiColor::Rgb(12, 34, 56),
                bg: AnsiColor::Indexed(196),
                bold: true,
                underline: true,
                ..AnsiStyle::default()
            },
            AnsiStyle {
                fg: AnsiColor::Named(15),
                bg: AnsiColor::Rgb(4, 5, 6),
                underline: true,
                ..AnsiStyle::default()
            },
            AnsiStyle {
                fg: AnsiColor::Rgb(7, 8, 9),
                bg: AnsiColor::Rgb(4, 5, 6),
                ..AnsiStyle::default()
            },
            AnsiStyle {
                fg: AnsiColor::Rgb(7, 8, 9),
                italic: true,
                ..AnsiStyle::default()
            },
        ];
        assert_eq!(
            line.spans.iter().map(|span| span.style).collect::<Vec<_>>(),
            styles
        );
    }

    #[test]
    fn folds_nested_groups_and_closes_open_groups_at_eof() {
        let log = ParsedJobLog::parse(
            "outside\n::group::Outer\n##[group]Inner\nbody\n##[endgroup]\ninside outer\n::endgroup::\n::endgroup::\n::group::Unclosed\ntail",
            &[],
        );
        assert_eq!(
            log.plain_text(false, None),
            "outside\nOuter\nInner\nbody\ninside outer\nUnclosed\ntail"
        );
        assert_eq!(
            log.groups[0],
            LogGroup {
                id: 0,
                parent: None,
                title: "Outer".to_owned(),
                header_line: 1,
                start_line: 2,
                end_line: 5,
            }
        );
        assert_eq!(log.groups[1].parent, Some(0));
        assert_eq!(log.groups[1].start_line..log.groups[1].end_line, 3..4);
        assert_eq!(log.groups[2].end_line, log.lines.len());
        assert_eq!(log.lines[2].group_header_id, Some(1));
        assert_eq!(log.lines[1].parent_group, None);
        assert_eq!(log.lines[2].parent_group, Some(0));
        assert_eq!(log.lines[3].parent_group, Some(1));
        assert!(log.enclosing_groups(1).is_empty());
        assert_eq!(log.enclosing_groups(2), [0]);
        assert_eq!(log.enclosing_groups(3), [0, 1]);
        assert_eq!(log.enclosing_groups(4), [0]);
        assert!(log.enclosing_groups(usize::MAX).is_empty());
        assert_eq!(log.lines[3].group_depth, 2);
        assert_eq!(
            log.visible_lines(&HashSet::from([0]), None, false),
            vec![0, 1, 5, 6]
        );
        assert_eq!(
            log.visible_lines(&HashSet::from([1]), None, false),
            vec![0, 1, 2, 4, 5, 6]
        );
        assert_eq!(
            log.visible_lines(&HashSet::from([0, 1, 2]), None, false),
            vec![0, 1, 5]
        );
    }

    #[test]
    fn indexes_annotations_and_preserves_styles_in_clean_messages() {
        let log = ParsedJobLog::parse(
            "::error::Failure\n::warning file=main.rs,line=1::Warning\n\x1b[31m##[error]\x1b[1mÉchec\x1b[0m\n::notice title=Note::Note\n##[debug]Trace\n::debug::More trace\n::unknown::keep this",
            &[],
        );
        assert_eq!(log.error_lines, vec![0, 2]);
        assert_eq!(log.warning_lines, vec![1]);
        assert_eq!(log.lines[0].annotation, Some(LogAnnotationKind::Error));
        assert_eq!(log.lines[1].annotation, Some(LogAnnotationKind::Warning));
        assert_eq!(
            log.lines[2].spans,
            vec![StyledSpan {
                text: "Échec".to_owned(),
                style: AnsiStyle {
                    fg: AnsiColor::Named(1),
                    bold: true,
                    ..AnsiStyle::default()
                },
            }]
        );
        assert_eq!(log.lines[3].annotation, Some(LogAnnotationKind::Notice));
        assert_eq!(log.lines[4].annotation, Some(LogAnnotationKind::Debug));
        assert_eq!(log.lines[5].annotation, Some(LogAnnotationKind::Debug));
        assert_eq!(log.lines[6].plain, "::unknown::keep this");
        assert_eq!(
            log.visible_lines(&HashSet::new(), None, true),
            vec![0, 1, 2]
        );
        assert_eq!(
            log.plain_text(false, Some(0..6)),
            "Failure\nWarning\nÉchec\nNote\nTrace\nMore trace"
        );
    }

    #[test]
    fn includes_problems_inside_collapsed_ancestors() {
        let log = ParsedJobLog::parse(
            "::group::Outer\n::group::Middle\n::group::Inner\n::error::Failure\n::notice::Info\n::endgroup::\n::warning::Warning\n::endgroup::\n::endgroup::\nend",
            &[],
        );
        let collapsed = HashSet::from([0]);
        assert_eq!(log.visible_lines(&collapsed, None, false), [0, 6]);
        assert_eq!(log.visible_lines(&collapsed, None, true), [3, 5]);
        assert_eq!(log.enclosing_groups(3), [0, 1, 2]);
    }

    fn step(number: u64, started_at: Option<&str>, completed_at: Option<&str>) -> StepWindow {
        StepWindow {
            number,
            name: format!("Step {number}"),
            started_at: started_at.map(str::to_owned),
            completed_at: completed_at.map(str::to_owned),
        }
    }

    #[test]
    fn maps_non_overlapping_step_ranges_and_filters_by_step() {
        let steps = [
            step(
                1,
                Some("1970-01-01T00:00:00.100Z"),
                Some("1970-01-01T00:00:00.300Z"),
            ),
            step(
                2,
                Some("1970-01-01T00:00:00.500Z"),
                Some("1970-01-01T00:00:01Z"),
            ),
            step(3, None, None),
            step(4, Some("1970-01-01T00:00:01Z"), None),
            step(5, Some("1970-01-01T00:00:02Z"), None),
            step(6, Some("1970-01-01T00:00:05Z"), None),
        ];
        let log = ParsedJobLog::parse(
            "1970-01-01T00:00:00.099Z prelude\n1970-01-01T00:00:00.100009Z ::group::Step one\n1970-01-01T00:00:00.200Z ::warning::Step one warning\n1970-01-01T00:00:00.300Z done\ncontinuation\n1970-01-01T00:00:00.301Z ::endgroup::\n1970-01-01T00:00:00.400Z gap\n1970-01-01T00:00:00.500Z Step two\n1970-01-01T00:00:00.600Z ::error::Step two error\n1970-01-01T00:00:01Z Step four\n1970-01-01T00:00:02Z Step five",
            &steps,
        );
        assert_eq!(log.line_range_for_step(1), Some(1..5));
        assert_eq!(log.line_range_for_step(2), Some(6..8));
        assert_eq!(log.line_range_for_step(3), None);
        assert_eq!(log.line_range_for_step(4), Some(8..9));
        assert_eq!(log.line_range_for_step(5), Some(9..10));
        assert_eq!(log.line_range_for_step(6), Some(10..10));
        assert_eq!(log.visible_lines(&HashSet::new(), Some(2), true), vec![7]);
        assert_eq!(log.visible_lines(&HashSet::from([0]), Some(1), true), [2]);
        assert!(
            log.visible_lines(&HashSet::new(), Some(3), false)
                .is_empty()
        );
    }

    #[test]
    fn extends_whole_second_step_ends_without_overlapping_the_next_start() {
        let steps = [
            step(
                1,
                Some("1970-01-01T01:00:19+01:00"),
                Some("1970-01-01T01:00:20.000+01:00"),
            ),
            step(
                2,
                Some("1970-01-01T00:00:20.500Z"),
                Some("1970-01-01T00:00:21z"),
            ),
            step(
                3,
                Some("1970-01-01T00:00:23Z"),
                Some("1970-01-01T00:00:24.000123Z"),
            ),
        ];
        let log = ParsedJobLog::parse(
            "1970-01-01T00:00:19Z ##[group]Step one\n\
             1970-01-01T00:00:20.456Z final line\n\
             1970-01-01T00:00:20.457Z ##[endgroup]\n\
             1970-01-01T00:00:20.500Z step two\n\
             1970-01-01T00:00:21.999Z final line\n\
             1970-01-01T00:00:22Z gap\n\
             1970-01-01T00:00:23Z step three\n\
             1970-01-01T00:00:24.001Z after precise end",
            &steps,
        );
        assert_eq!(log.line_range_for_step(1), Some(0..2));
        assert_eq!(log.groups[0].end_line, 2);
        assert_eq!(log.line_range_for_step(2), Some(2..4));
        assert_eq!(log.line_range_for_step(3), Some(5..6));
    }

    #[test]
    fn searches_and_exports_plain_log_text() {
        let log = ParsedJobLog::parse(
            "1970-01-01T10:00:00Z ::group::BuilD\n1970-01-01T10:00:00.5Z Re\x1b[1mBUilD\x1b[m\n::endgroup::\n::warning::Échec",
            &[],
        );
        assert_eq!(log.search("build"), vec![0, 1]);
        assert_eq!(log.search("ÉCHEC"), vec![2]);
        assert_eq!(log.search("échec"), vec![2]);
        assert_eq!(log.search("ChEc"), vec![2]);
        assert!(log.search("").is_empty());
        assert!(log.search("group").is_empty());
        assert_eq!(log.plain_text(false, None), "BuilD\nReBUilD\nÉchec");
        assert_eq!(
            log.plain_text(true, Some(1..100)),
            "10:00:00.500 ReBUilD\nÉchec"
        );
        assert_eq!(log.plain_text(false, Some(4..8)), "");
    }
}
