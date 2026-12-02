//! Off-thread log search, keyboard navigation, visual line-wrap mapping, and
//! scrollbar diagnostic marker generation for [`super::JobLogView`].

use super::MAX_DRAWN_BYTES;
use crate::actions::logs::ParsedJobLog;
use crate::search_list::Step;
use gitcomet_ui_kit::gpui::{Keystroke, Pixels, px};
use gitcomet_ui_kit::{ScrollbarMarker, ScrollbarMarkerKind};
use std::ops::Range;

/// Rows Page Up/Down move before the log has been laid out once.
pub(super) const PAGE_ROWS: isize = 20;

/// Minimum and maximum column buckets for off-thread line wrapping.
const MIN_WRAP_COLS: u16 = 24;
const MAX_WRAP_COLS: u16 = 512;
const WRAP_BUCKET_STEP: u16 = 8;

/// Maximum scrollbar markers emitted per category to bound paint cost.
const MAX_MARKERS_PER_KIND: usize = 256;

/// A case-insensitive search query. An ASCII query compares bytes, ignoring
/// ASCII case; any other folds both sides to Unicode lowercase a character
/// at a time, so "échec" finds "Échec" and the spans drawn are exactly the
/// hits counted.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Matcher {
    /// The query, folded unless `ascii`.
    needle: String,
    ascii: bool,
}

impl Matcher {
    pub(super) fn new(query: &str) -> Option<Self> {
        if query.is_empty() {
            return None;
        }
        let ascii = query.is_ascii();
        let needle = if ascii {
            query.to_owned()
        } else {
            fold_case(query)
        };
        Some(Self { needle, ascii })
    }

    /// The lines of `scope` holding a match, ascending.
    pub(super) fn find(&self, log: &ParsedJobLog, scope: &[usize]) -> Vec<usize> {
        let mut folded = String::new();
        scope
            .iter()
            .copied()
            .filter(|&index| {
                log.lines
                    .get(index)
                    .is_some_and(|line| self.is_match(&line.plain, &mut folded))
            })
            .collect()
    }

    /// Whether `haystack` holds a match; `scratch` is reused across lines.
    pub(super) fn is_match(&self, haystack: &str, scratch: &mut String) -> bool {
        if self.ascii {
            return find_ascii(haystack.as_bytes(), self.needle.as_bytes(), 0).is_some();
        }
        // ASCII folds to ASCII, which never holds a non-ASCII needle.
        if haystack.is_ascii() && !self.needle.is_ascii() {
            return false;
        }
        scratch.clear();
        scratch.extend(haystack.chars().flat_map(fold_char));
        scratch.contains(self.needle.as_str())
    }

    /// Byte ranges of `haystack` that match, left to right and disjoint, on
    /// character boundaries of `haystack` itself.
    pub(super) fn ranges(&self, haystack: &str) -> Vec<Range<usize>> {
        if self.ascii {
            let (bytes, needle) = (haystack.as_bytes(), self.needle.as_bytes());
            let mut ranges = Vec::new();
            let mut from = 0;
            while let Some(start) = find_ascii(bytes, needle, from) {
                ranges.push(start..start + needle.len());
                from = start + needle.len();
            }
            return ranges;
        }
        if haystack.is_ascii() && !self.needle.is_ascii() {
            return Vec::new();
        }
        // Where each character's fold starts in `folded`, with the bytes it
        // came from: a match maps back to the characters it touches.
        let mut folded = String::with_capacity(haystack.len());
        let mut marks: Vec<(usize, Range<usize>)> = Vec::with_capacity(haystack.len());
        for (start, ch) in haystack.char_indices() {
            marks.push((folded.len(), start..start + ch.len_utf8()));
            folded.extend(fold_char(ch));
        }
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for (at, found) in folded.match_indices(self.needle.as_str()) {
            let first = marks.partition_point(|(mark, _)| *mark <= at) - 1;
            let last = marks.partition_point(|(mark, _)| *mark < at + found.len()) - 1;
            let range = marks[first].1.start..marks[last].1.end;
            // Two matches inside one character's longer fold share it.
            match ranges.last_mut() {
                Some(previous) if range.start < previous.end => {
                    previous.end = previous.end.max(range.end);
                }
                _ => ranges.push(range),
            }
        }
        ranges
    }
}

/// `text` folded for search, a character at a time, the same on both sides
/// (`str::to_lowercase` would fold a word-final capital sigma apart).
fn fold_case(text: &str) -> String {
    text.chars().flat_map(fold_char).collect()
}

/// A character in Unicode lowercase, with final sigma as plain sigma, as
/// Unicode case folding has it.
fn fold_char(ch: char) -> impl Iterator<Item = char> {
    ch.to_lowercase()
        .map(|ch| if ch == '\u{3c2}' { '\u{3c3}' } else { ch })
}

/// Byte offset of the first match of ASCII `needle` at or after `from`,
/// ignoring ASCII case.
fn find_ascii(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (from..=haystack.len() - needle.len())
        .find(|&start| haystack[start..start + needle.len()].eq_ignore_ascii_case(needle))
}

/// What a search shows once its matches arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reveal {
    /// Leave the view where it is.
    Nothing,
    /// Scroll to the current match.
    Match,
    /// Scroll to the current match, or with none to the failure.
    MatchOrFailure,
}

/// What a key pressed on the log (not in a field) asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LogKey {
    Scroll(Step),
    Search,
    PrevError,
    NextError,
}

/// The log's keys: Up/k, Down/j, Page Up/Down, Home/g, End/G, `/`, and
/// `Alt+Up`/`Alt+Down` for previous/next error navigation.
pub(super) fn log_key(keystroke: &Keystroke) -> Option<LogKey> {
    let modifiers = keystroke.modifiers;
    if modifiers.control || modifiers.platform || modifiers.function {
        return None;
    }
    if modifiers.alt {
        if modifiers.shift {
            return None;
        }
        return match keystroke.key.as_str() {
            "up" => Some(LogKey::PrevError),
            "down" => Some(LogKey::NextError),
            _ => None,
        };
    }
    let typed = keystroke.key_char.as_deref();
    // Some layouts type `/` with Shift.
    if keystroke.key == "/" || typed == Some("/") {
        return Some(LogKey::Search);
    }
    if typed == Some("G") || (modifiers.shift && keystroke.key == "g") {
        return Some(LogKey::Scroll(Step::Last));
    }
    if modifiers.shift {
        return None;
    }
    Some(LogKey::Scroll(match keystroke.key.as_str() {
        "up" | "k" => Step::By(-1),
        "down" | "j" => Step::By(1),
        "pageup" => Step::Page(-1),
        "pagedown" => Step::Page(1),
        "home" | "g" => Step::First,
        "end" => Step::Last,
        _ => return None,
    }))
}

/// Rows a page moves: a screenful less one kept for context.
pub(super) fn page_rows(viewport: Pixels, row: Pixels) -> isize {
    if viewport <= px(0.0) || row <= px(0.0) {
        return PAGE_ROWS;
    }
    ((viewport / row).floor() as isize - 1).max(1)
}

/// The vertical scroll offset `by` further down from `offset`, within the
/// `max` a list scrolls (offsets run negative as a list scrolls down).
pub(super) fn scrolled(offset: Pixels, by: Pixels, max: Pixels) -> Pixels {
    (offset - by).clamp(-max.max(px(0.0)), px(0.0))
}

/// The match after (`forward`) or before the current one, wrapping round
/// either end; from no match, the first or the last.
pub(super) fn step_match(active: Option<usize>, count: usize, forward: bool) -> Option<usize> {
    if count == 0 {
        return None;
    }
    Some(match (active, forward) {
        (None, true) => 0,
        (None, false) => count - 1,
        (Some(index), true) => (index + 1) % count,
        (Some(index), false) => (index % count + count - 1) % count,
    })
}

/// The first match at or below line `from`, else the first of all.
pub(super) fn first_match_from(matches: &[usize], from: usize) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let at = matches.partition_point(|&line| line < from);
    Some(if at == matches.len() { 0 } else { at })
}

/// One virtual visual row produced by off-thread line wrapping, mapping in
/// O(1) back to its logical line index and UTF-8 byte slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VisualRow {
    /// Logical index into `ParsedJobLog::lines`.
    pub(super) line: usize,
    /// Byte slice start within `line.plain[..drawn]`.
    pub(super) byte_start: u16,
    /// Byte slice end within `line.plain[..drawn]`.
    pub(super) byte_end: u16,
    /// True for continuation rows after the first visual row of a wrapped line.
    pub(super) continuation: bool,
    /// True for the last visual row of a logical line (carries elision suffix if any).
    pub(super) is_last: bool,
}

impl VisualRow {
    pub(super) fn byte_range(&self) -> Range<usize> {
        usize::from(self.byte_start)..usize::from(self.byte_end)
    }
}

/// Pre-wrapped visual rows built off the main thread for one width bucket.
#[derive(Clone, Debug)]
pub(super) struct WrappedRows {
    pub(super) cols: u16,
    pub(super) rows: Vec<VisualRow>,
}

/// Quantizes an available pixel width into a stable column bucket (multiples of 8)
/// so minor window resizes do not thrash off-thread wrap rebuilds.
pub(super) fn wrap_bucket_cols(available_px: f32, cell_px: f32) -> u16 {
    if !available_px.is_finite() || !cell_px.is_finite() || cell_px <= 0.0 {
        return 80;
    }
    let raw = (available_px / cell_px)
        .floor()
        .max(f32::from(MIN_WRAP_COLS));
    let clamped = raw.min(f32::from(MAX_WRAP_COLS)) as u16;
    let bucket = (clamped / WRAP_BUCKET_STEP) * WRAP_BUCKET_STEP;
    bucket.max(MIN_WRAP_COLS)
}

/// Monospace cell width of a single Unicode scalar value.
pub(super) fn char_cells(c: char) -> usize {
    match c as u32 {
        0x09 => 4,
        0x1100..=0x115F
        | 0x2600..=0x27BF
        | 0x2E80..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1FAFF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

/// Splits a single log line (`plain[..drawn]`) into visual byte slices fitting
/// within `max_cols` monospace cells, preferring whitespace breaks near the
/// right margin when present.
pub(super) fn wrap_line_slices(text: &str, max_cols: u16) -> Vec<Range<usize>> {
    let max_cols = usize::from(max_cols.max(8));
    if text.is_empty() {
        return std::iter::once(0..0).collect();
    }
    let mut slices = Vec::new();
    let mut chunk_start = 0usize;
    let mut col = 0usize;
    let mut last_break: Option<(usize, usize)> = None; // (byte_after_space, col_at_space)

    for (byte_idx, ch) in text.char_indices() {
        let w = char_cells(ch);
        if col + w > max_cols && byte_idx > chunk_start {
            // Prefer breaking after whitespace if it is in the final 30% of the row.
            let min_break_col = max_cols.saturating_mul(7) / 10;
            if let Some((break_byte, break_col)) = last_break
                && break_col >= min_break_col
                && break_byte > chunk_start
                && break_byte <= byte_idx
            {
                slices.push(chunk_start..break_byte);
                chunk_start = break_byte;
                // Recompute col for the characters already scanned after break_byte.
                col = text[chunk_start..byte_idx].chars().map(char_cells).sum();
                last_break = None;
                if col + w > max_cols && byte_idx > chunk_start {
                    slices.push(chunk_start..byte_idx);
                    chunk_start = byte_idx;
                    col = 0;
                }
            } else {
                slices.push(chunk_start..byte_idx);
                chunk_start = byte_idx;
                col = 0;
                last_break = None;
            }
        }
        col += w;
        if ch.is_ascii_whitespace() {
            last_break = Some((byte_idx + ch.len_utf8(), col));
        }
    }

    if chunk_start < text.len() || slices.is_empty() {
        slices.push(chunk_start..text.len());
    }
    slices
}

/// Pre-wraps all `visible` lines into visual rows off the main thread,
/// preserving `MAX_DRAWN_BYTES` shaping caps.
pub(super) fn build_wrap_rows(log: &ParsedJobLog, visible: &[usize], cols: u16) -> WrappedRows {
    let mut rows = Vec::with_capacity(visible.len());
    for &line_idx in visible {
        let Some(line) = log.lines.get(line_idx) else {
            continue;
        };
        let drawn = line.plain.floor_char_boundary(MAX_DRAWN_BYTES);
        let text = &line.plain[..drawn];
        // Account for nested group indentation so wrapped lines never overflow.
        let indent_cols = ((line.group_depth + 1) * 2).min(16) as u16;
        let effective_cols = cols.saturating_sub(indent_cols).max(16);
        let slices = wrap_line_slices(text, effective_cols);
        let count = slices.len();
        for (i, range) in slices.into_iter().enumerate() {
            rows.push(VisualRow {
                line: line_idx,
                byte_start: range.start as u16,
                byte_end: range.end as u16,
                continuation: i > 0,
                is_last: i + 1 == count,
            });
        }
    }
    WrappedRows { cols, rows }
}

/// Finds the first visual row index for logical `line`, using O(log N) binary
/// search over the sorted `visible` or `wrapped` list.
pub(super) fn visual_row_for_line(
    line: usize,
    visible: &[usize],
    wrapped: Option<&[VisualRow]>,
) -> Option<usize> {
    match wrapped {
        Some(rows) => {
            let idx = rows.partition_point(|row| row.line < line);
            rows.get(idx).filter(|row| row.line == line).map(|_| idx)
        }
        None => visible.binary_search(&line).ok(),
    }
}

/// Builds bounded [`ScrollbarMarker`] ticks for errors, warnings, and active
/// search matches mapped accurately onto the active (wrapped or unwrapped) row space.
pub(super) fn build_scrollbar_markers(
    total_rows: usize,
    visible: &[usize],
    wrapped: Option<&[VisualRow]>,
    error_lines: &[usize],
    warning_lines: &[usize],
    matches: &[usize],
) -> Vec<ScrollbarMarker> {
    if total_rows == 0 {
        return Vec::new();
    }
    let denom = total_rows as f32;
    let min_span = (1.0 / denom).max(0.0025);
    let mut markers: Vec<ScrollbarMarker> = Vec::new();

    let mut emit = |lines: &[usize], kind: ScrollbarMarkerKind| {
        if lines.is_empty() {
            return;
        }
        // Filter against `visible` before subsampling so filtered steps/scopes
        // keep their markers even when the full log exceeds MAX_MARKERS_PER_KIND.
        let visible_count = lines
            .iter()
            .filter(|line| visible.binary_search(line).is_ok())
            .count();
        if visible_count == 0 {
            return;
        }
        let step = (visible_count / MAX_MARKERS_PER_KIND).max(1);
        for &line in lines
            .iter()
            .filter(|line| visible.binary_search(line).is_ok())
            .step_by(step)
        {
            let Some(row_idx) = visual_row_for_line(line, visible, wrapped) else {
                continue;
            };
            let start = (row_idx as f32 / denom).clamp(0.0, 1.0);
            let end = (start + min_span).min(1.0);
            if let Some(last) = markers.last_mut()
                && last.kind == kind
                && start <= last.end + 0.001
            {
                last.end = last.end.max(end);
            } else {
                markers.push(ScrollbarMarker { start, end, kind });
            }
        }
    };

    // Paint warnings first, then search matches, then errors on top so
    // errors are always unmistakably scannable.
    emit(warning_lines, ScrollbarMarkerKind::Modify);
    emit(matches, ScrollbarMarkerKind::Add);
    emit(error_lines, ScrollbarMarkerKind::Remove);
    markers
}
