//! The run detail's reference sections beside its summary and jobs: usage
//! timing, the workflow file at the run's commit, and the run's artifacts
//! with their downloads.

use super::{
    ICON_ARTIFACTS, ICON_COMMIT, ICON_COPY, ICON_DOWNLOAD, ICON_FILE, RunDetailView, Section, body,
    heading, job_duration_secs, job_state, loading, mono, mono_chip, now_secs, plural,
    raised_surface, short_sha, total_duration_secs,
};
use crate::actions::api::{WorkflowArtifact, WorkflowJob, WorkflowRun, WorkflowRunTiming};
use crate::actions::style::{ActionState, FlowPalette, format_bytes, format_duration_secs};
use crate::github::spawn_work;
use crate::ui::{self, Load};
use crate::util::{ago, parse_timestamp};
use gitcomet_core::fs_utils::ensure_private_dir;
use gitcomet_extension_api::{HostedAction, NotificationKind, WindowHost};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::clipboard::{self, CopySource};
use gitcomet_ui_kit::components::{
    Button, InteractiveRowExt, InteractiveRowState, InteractiveRowStyle,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, Context, Div, FontWeight, HighlightStyle, ListHorizontalSizingBehavior, Rgba,
    SharedString, StyledText, Window, div, px, relative, uniform_list,
};
use gitcomet_ui_kit::theme::{AppTheme, SyntaxColors, with_alpha};
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::{Scrollbar, ScrollbarAxis};
use std::hash::{BuildHasher as _, RandomState};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

/// The reading measure of the usage and artifacts sections.
const CONTENT_MAX_WIDTH: f32 = 1040.0;
/// Bytes of a workflow file line that are drawn and highlighted.
const YAML_MAX_DRAWN_BYTES: usize = 2_000;
/// A monospace glyph's advance as a fraction of the font size.
const MONO_ADVANCE: f32 = 0.62;
/// The longest artifact file name kept, in characters, before `.zip`.
const MAX_FILE_STEM_CHARS: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum YamlSource {
    Local,
    GitHub,
}

/// The workflow file at the run's commit; `text` is `None` when the commit
/// has no such file.
pub(super) struct WorkflowFile {
    pub(super) sha: String,
    pub(super) path: String,
    pub(super) text: Option<String>,
    source: YamlSource,
    lines: Vec<SharedString>,
    /// The characters drawn of the longest line, which size horizontal
    /// scrolling without laying that line out.
    widest_chars: usize,
}

impl WorkflowFile {
    pub(super) fn new(sha: String, path: String, text: Option<String>, source: YamlSource) -> Self {
        let lines: Vec<SharedString> = text
            .as_deref()
            .map(|text| text.lines().map(|line| line.to_owned().into()).collect())
            .unwrap_or_default();
        let widest_chars = lines
            .iter()
            .map(|line| drawn(line).chars().count())
            .max()
            .unwrap_or(0);
        Self {
            sha,
            path,
            text,
            source,
            lines,
            widest_chars,
        }
    }
}

/// The part of a workflow file line that is drawn and highlighted.
fn drawn(line: &str) -> &str {
    &line[..line.floor_char_boundary(YAML_MAX_DRAWN_BYTES)]
}

/// One line's syntax highlights: byte ranges and their styles.
type LineHighlights = Vec<(Range<usize>, HighlightStyle)>;

/// Syntax highlights of the workflow file's lines, computed as they scroll
/// into view and kept for the theme they were made in.
#[derive(Default)]
pub(super) struct HighlightCache {
    theme: Option<(bool, SyntaxColors)>,
    lines: Vec<Option<LineHighlights>>,
}

// Usage.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct JobCounts {
    passed: usize,
    failed: usize,
    cancelled: usize,
    skipped: usize,
    active: usize,
}

fn job_counts(jobs: &[WorkflowJob]) -> JobCounts {
    let mut counts = JobCounts::default();
    for job in jobs {
        match job_state(job) {
            ActionState::Success => counts.passed += 1,
            ActionState::Cancelled => counts.cancelled += 1,
            ActionState::Skipped | ActionState::Neutral => counts.skipped += 1,
            state if state.is_active() => counts.active += 1,
            _ => counts.failed += 1,
        }
    }
    counts
}

/// `UBUNTU` as `Ubuntu`, `MACOS` as `macOS`, `UBUNTU_16_CORE` as
/// `Ubuntu 16 core`.
fn runner_label(os: &str) -> String {
    let mut words = os.split('_').filter(|word| !word.is_empty());
    let first = words.next().unwrap_or("Other");
    let base = match first.to_ascii_uppercase().as_str() {
        "UBUNTU" => "Ubuntu".to_owned(),
        "MACOS" => "macOS".to_owned(),
        "WINDOWS" => "Windows".to_owned(),
        other => {
            let lower = other.to_ascii_lowercase();
            let mut chars = lower.chars();
            chars.next().map_or_else(String::new, |head| {
                head.to_uppercase().chain(chars).collect()
            })
        }
    };
    words.fold(base, |label, word| {
        format!("{label} {}", word.to_ascii_lowercase())
    })
}

/// Billable time per runner OS, most first.
fn billable_rows(timing: &WorkflowRunTiming) -> Vec<(String, u64, Option<u64>)> {
    let mut rows: Vec<_> = timing
        .billable
        .iter()
        .filter(|(_, runner)| runner.total_ms > 0)
        .map(|(os, runner)| (runner_label(os), runner.total_ms, runner.jobs))
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows
}

/// The jobs by how long they ran, longest first; jobs that never ran last.
fn jobs_by_duration(jobs: &[WorkflowJob], now: i64) -> Vec<(usize, Option<i64>)> {
    let mut rows: Vec<_> = jobs
        .iter()
        .enumerate()
        .map(|(index, job)| (index, job_duration_secs(job, now)))
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows
}

fn secs_label(ms: u64) -> String {
    format_duration_secs(i64::try_from(ms / 1_000).unwrap_or(i64::MAX))
}

const NO_TIMING: &str = "GitHub did not report billable time for this run; the job durations \
                         below come from the jobs themselves.";
const NO_BILLABLE_TIME: &str = "GitHub reported no billable time for this run.";
const ALL_ATTEMPTS: &str = "GitHub reports billable time for the whole run, across all of \
                            its attempts, not for the attempt shown.";

/// A proportional bar on a quiet track.
fn meter(theme: AppTheme, scale: UiScale, fraction: f32, color: Rgba) -> Div {
    let track = with_alpha(
        theme.colors.foreground.secondary,
        if theme.is_dark { 0.16 } else { 0.12 },
    );
    let fill = div()
        .h_full()
        .rounded(scale.px(3.0))
        .w(relative(fraction.clamp(0.0, 1.0)))
        .when(fraction > 0.0, |fill| fill.min_w(scale.px(3.0)))
        .bg(color);
    div()
        .flex_1()
        .min_w(scale.px(32.0))
        .h(scale.px(6.0))
        .rounded(scale.px(3.0))
        .bg(track)
        .child(fill)
}

/// One bar of a usage chart: what, its share of the largest, its figure. In
/// a narrow pane the name gives way first, so the bar and figure stay.
fn bar_row(
    theme: AppTheme,
    scale: UiScale,
    name: Div,
    bar: (f32, Rgba),
    value: String,
    extra: Option<String>,
) -> Div {
    let primary = theme.colors.foreground.primary;
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_3()
        .child(
            name.w(scale.px(220.0))
                .min_w(scale.px(72.0))
                .flex_shrink_1()
                .truncate(),
        )
        .child(meter(theme, scale, bar.0, bar.1))
        .child(
            mono(theme, TypeScale::CAPTION, primary, value)
                .w(scale.px(88.0))
                .flex_none()
                .flex()
                .justify_end(),
        )
        .children(extra.map(|extra| ui::muted(theme, extra).w(scale.px(64.0)).flex_none()))
}

/// A big figure under a caption, in a card of its own.
fn figure_card(theme: AppTheme, scale: UiScale, caption: &'static str, value: String) -> Div {
    ui::card(theme)
        .flex_1()
        .min_w(scale.px(200.0))
        .gap(scale.px(6.0))
        .child(ui::muted(theme, caption))
        .child(heading(theme, TypeScale::DISPLAY, value).font_family(UI_MONOSPACE_FONT_FAMILY))
}

/// A section's page: its title over its content, at a reading measure.
fn section_page(theme: AppTheme, scale: UiScale, title: &'static str, detail: String) -> Div {
    div()
        .w_full()
        .max_w(scale.px(CONTENT_MAX_WIDTH))
        .mx_auto()
        .flex()
        .flex_col()
        .gap(scale.px(12.0))
        .p(scale.px(16.0))
        .child(
            div()
                .flex()
                .items_baseline()
                .gap_2()
                .child(heading(theme, TypeScale::TITLE, title))
                .child(ui::muted(theme, detail)),
        )
}

// Artifacts.

/// When an artifact goes: `Expires in 3 days`, `Expires in 5 hours`.
fn expiry_label(expires_at: Option<&str>, now: i64) -> Option<String> {
    let left = parse_timestamp(expires_at?)? - now;
    if left <= 0 {
        return None;
    }
    let (count, unit) = match left {
        0..3_600 => (left / 60, "minute"),
        3_600..86_400 => (left / 3_600, "hour"),
        _ => (left / 86_400, "day"),
    };
    let count = count.max(1);
    let plural = if count == 1 { "" } else { "s" };
    Some(format!("Expires in {count} {unit}{plural}"))
}

/// An artifact name made safe as a file name: no separators, control or
/// reserved characters, no leading or trailing dots, never a device name,
/// bounded in length, and never empty.
fn sanitize_file_stem(name: &str) -> String {
    let name = name.trim();
    let name = match name.len().checked_sub(4) {
        Some(cut) if name.is_char_boundary(cut) && name[cut..].eq_ignore_ascii_case(".zip") => {
            &name[..cut]
        }
        _ => name,
    };
    let replaced: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .take(MAX_FILE_STEM_CHARS)
        .collect();
    let trimmed = replaced.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        return "artifact".into();
    }
    let device = trimmed
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (device.len() == 4
            && (device.starts_with("COM") || device.starts_with("LPT"))
            && device.as_bytes()[3].is_ascii_digit());
    if reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

/// The user's download folders, best first; they may not exist.
fn user_download_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join("Downloads"));
    let xdg = std::env::var_os("XDG_DOWNLOAD_DIR").map(PathBuf::from);
    xdg.into_iter()
        .chain(home)
        .filter(|dir| dir.is_absolute())
        .collect()
}

/// Where a download goes: the first user download folder that exists (one
/// is never created); else `downloads` in the extension's storage, created
/// private when missing; else `temp`, a private folder of this process.
fn artifact_download_dir(
    user: Vec<PathBuf>,
    storage: Option<PathBuf>,
    temp: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    user.into_iter()
        .find(|dir| dir.is_dir())
        .or_else(|| {
            storage
                .map(|dir| dir.join("downloads"))
                .filter(|dir| ensure_private_dir(dir).is_ok())
        })
        .or_else(temp)
}

/// This process's own download folder in the temporary directory, made on
/// first use under a name nobody can take first.
fn private_temp_dir() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    let dir = DIR
        .get_or_init(|| unique_private_dir(&std::env::temp_dir()))
        .clone()?;
    // A cleaner may empty the temporary directory; a folder of that name
    // made by anyone else since is never written to.
    (is_private_dir(&dir) || create_private_dir(&dir).is_ok()).then_some(dir)
}

/// A new folder in `parent` that only this user may open; a folder already
/// at the name it picks is never reused.
fn unique_private_dir(parent: &Path) -> Option<PathBuf> {
    let random = RandomState::new();
    (0..16_u32).find_map(|attempt| {
        let nonce = random.hash_one((std::process::id(), attempt, SystemTime::now()));
        let dir = parent.join(format!("githobotnica-artifacts-{nonce:016x}"));
        create_private_dir(&dir).ok().map(|()| dir)
    })
}

/// Creates `dir`, which must not exist yet, open to this user alone.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// A real folder, not a link, that no other user may open.
fn is_private_dir(dir: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_dir()
    }
}

/// A toast action that opens `path` with its default application.
fn open_action(window: &WindowHost, label: &'static str, path: PathBuf) -> HostedAction {
    let window = window.clone();
    HostedAction::new(label, move |cx| {
        let _ = window.open_path(&path, cx);
    })
}

impl RunDetailView {
    pub(super) fn copy_workflow_file(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self
            .workflow_file
            .ready()
            .and_then(|file| file.text.clone())
        else {
            return;
        };
        clipboard::write_text(cx, text, CopySource::Extension);
        let _ = self.context.window.toast(
            NotificationKind::Success,
            "Copied the workflow file",
            Vec::new(),
            cx,
        );
    }

    /// Saves an artifact's ZIP beside any file of the same name, never over
    /// one, streaming it to disk.
    pub(super) fn download_artifact(&mut self, artifact: WorkflowArtifact, cx: &mut Context<Self>) {
        if artifact.expired || self.downloading.contains(&artifact.id) {
            return;
        }
        let Some(client) = self.client(cx) else {
            return;
        };
        self.downloading.insert(artifact.id);
        cx.notify();
        let repo = self.remote.repo.clone();
        let storage = self.context.window.storage_dir(&crate::extension_id());
        let (id, stem) = (artifact.id, sanitize_file_stem(&artifact.name));
        spawn_work(
            cx,
            move || {
                let dir = artifact_download_dir(user_download_dirs(), storage, private_temp_dir)
                    .ok_or_else(|| "there is no folder to save it in".to_owned())?;
                client
                    .download_artifact_zip_in_dir(&repo, id, &dir, &stem)
                    .map_err(|error| error.to_string())
            },
            move |this, result, cx| {
                this.downloading.remove(&id);
                cx.notify();
                let window = this.context.window.clone();
                match result {
                    Ok((path, bytes)) => {
                        let file = path.file_name().unwrap_or_default().to_string_lossy();
                        let message = format!("Saved {file} ({})", format_bytes(bytes));
                        let folder = path.parent().map(Path::to_path_buf);
                        let mut actions = vec![open_action(&window, "Open", path.clone())];
                        actions.extend(folder.map(|dir| open_action(&window, "Reveal", dir)));
                        let _ = window.toast(NotificationKind::Success, message, actions, cx);
                    }
                    Err(error) => {
                        let _ = window.report_error(
                            format!("Could not download {}: {error}", artifact.name),
                            Vec::new(),
                            cx,
                        );
                    }
                }
            },
        );
    }

    pub(super) fn usage(
        &self,
        run: &WorkflowRun,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let secondary = theme.colors.foreground.secondary;
        let now = now_secs();
        let jobs = self.jobs.ready().map_or(&[][..], Vec::as_slice);
        let timing = self.timing.ready();
        let older_attempt = self.attempt.is_some();
        let total = total_duration_secs(run, timing, jobs, !older_attempt, now)
            .map_or_else(|| "—".to_owned(), format_duration_secs);
        let billable = timing.map(billable_rows).unwrap_or_default();
        let billable_ms: u64 = billable.iter().map(|(_, ms, _)| ms).sum();
        let billable_total = match &self.timing {
            _ if billable_ms > 0 => secs_label(billable_ms),
            Load::Idle | Load::Loading => "…".to_owned(),
            Load::Ready(_) | Load::Failed(_) => "—".to_owned(),
        };
        let counts = job_counts(jobs);
        let status = theme.colors.status;
        let tally = [
            (counts.passed, "passed", status.success.foreground),
            (counts.failed, "failed", status.danger.foreground),
            (counts.cancelled, "cancelled", secondary),
            (counts.skipped, "skipped", secondary),
            (counts.active, "running", status.warning.foreground),
        ]
        .into_iter()
        .filter(|(count, _, _)| *count > 0)
        .map(|(count, word, color)| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(div().size(scale.px(7.0)).rounded_full().bg(color))
                .child(ui::muted(theme, format!("{count} {word}")))
        });
        let billable_note = if older_attempt {
            "Every attempt, rounded up per job"
        } else {
            "Rounded up per job by GitHub"
        };
        let figures = div()
            .flex()
            .flex_wrap()
            .gap(scale.px(12.0))
            .child(
                figure_card(theme, scale, "Run time", total)
                    .child(ui::muted(theme, "Start to finish")),
            )
            .child(
                figure_card(theme, scale, "Billable time", billable_total)
                    .child(ui::muted(theme, billable_note)),
            )
            .child(
                figure_card(theme, scale, "Jobs", jobs.len().to_string())
                    .child(div().flex().flex_wrap().gap_x_3().children(tally)),
            );

        let accent = theme.colors.accent.foreground;
        let max = billable.first().map_or(1, |(_, ms, _)| (*ms).max(1));
        let runners = ui::card(theme)
            .gap(scale.px(10.0))
            .child(heading(theme, TypeScale::BODY, "Billable time by runner"))
            .when(older_attempt, |card| {
                card.child(ui::muted(theme, ALL_ATTEMPTS))
            })
            .when(billable.is_empty(), |card| {
                let note = match &self.timing {
                    Load::Idle | Load::Loading => "Reading billable time…",
                    Load::Failed(_) => NO_TIMING,
                    Load::Ready(_) => NO_BILLABLE_TIME,
                };
                card.child(ui::muted(theme, note))
            })
            .children(billable.into_iter().map(|(label, ms, count)| {
                let jobs = count.map(|count| plural(count as usize, "job"));
                let bar = (ms as f32 / max as f32, accent);
                bar_row(theme, scale, body(theme, label), bar, secs_label(ms), jobs)
            }));

        let ranked = jobs_by_duration(jobs, now);
        let longest = ranked
            .first()
            .and_then(|(_, secs)| *secs)
            .unwrap_or(0)
            .max(1);
        let raised = raised_surface(theme);
        let empty = match &self.jobs {
            Load::Ready(_) => "No jobs ran.",
            Load::Failed(_) => "The jobs could not be read.",
            Load::Idle | Load::Loading => "Loading jobs…",
        };
        let durations = ui::card(theme)
            .gap(scale.px(2.0))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .pb(scale.px(6.0))
                    .child(heading(theme, TypeScale::BODY, "Job durations"))
                    .child(ui::muted(theme, "Longest first")),
            )
            .when(jobs.is_empty(), |card| card.child(ui::muted(theme, empty)))
            .children(ranked.into_iter().filter_map(|(index, secs)| {
                let job = jobs.get(index)?;
                let state = job_state(job);
                let job_id = job.id;
                let name = body(theme, job.name.clone());
                let share = secs.map_or(0.0, |secs| secs as f32 / longest as f32);
                let value = secs.map_or_else(|| "—".to_owned(), format_duration_secs);
                let row = div()
                    .id(("gh-run-usage-job", job.id))
                    .h(scale.px(32.0))
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_2()
                    .cursor_pointer()
                    .interactive_row(
                        InteractiveRowStyle::new(theme, raised),
                        InteractiveRowState::default(),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_section(Section::Job(job_id), cx)
                    }))
                    .child(state.indicator(
                        ("gh-run-usage-state", job.id),
                        theme,
                        scale.scale_f32(14.0),
                    ))
                    .child(
                        bar_row(
                            theme,
                            scale,
                            name,
                            (share, state.look(theme).1),
                            value,
                            None,
                        )
                        .flex_1(),
                    );
                Some(row)
            }));

        let attempt = self.attempt.unwrap_or(run.run_attempt);
        let detail = format!("Run #{} · attempt #{attempt}", run.run_number);
        let content = section_page(theme, scale, "Usage", detail)
            .child(figures)
            .child(runners)
            .child(durations);
        ui::scrollable("gh-run-usage", &self.usage_scroll, theme, content).into_any_element()
    }

    pub(super) fn workflow_pane(
        &self,
        run: &WorkflowRun,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let secondary = theme.colors.foreground.secondary;
        let file = self
            .workflow_file
            .ready()
            .filter(|file| file.text.is_some())
            .cloned();
        let source = file.as_ref().map(|file| match file.source {
            YamlSource::Local => (
                "Local git",
                theme.colors.status.success.foreground,
                "Read from this repository, with no API call",
            ),
            YamlSource::GitHub => (
                "GitHub",
                theme.colors.status.info.foreground,
                "Read from GitHub: this repository lacks the commit",
            ),
        });
        let path: SharedString = run.path.clone().into();
        let bar = div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px(scale.px(16.0))
            .py(scale.px(8.0))
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .child(ui::icon(ICON_FILE, secondary, scale.scale_f32(14.0)))
            .child(
                mono(
                    theme,
                    TypeScale::BODY_SM,
                    theme.colors.foreground.primary,
                    path.clone(),
                )
                .id("gh-run-workflow-path")
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .gitcomet_tooltip(theme, path),
            )
            .child(mono_chip(
                theme,
                scale,
                ICON_COMMIT,
                short_sha(&run.head_sha).to_owned(),
            ))
            .children(source.map(|(label, color, tip)| {
                div()
                    .id("gh-run-workflow-source")
                    .child(ui::pill(theme, scale, label, color))
                    .gitcomet_tooltip(theme, tip.into())
            }))
            .children(
                file.as_ref()
                    .map(|file| ui::muted(theme, plural(file.lines.len(), "line"))),
            )
            .child(div().flex_1())
            .child(
                Button::new("gh-run-workflow-copy", "Copy YAML")
                    .disabled(file.is_none())
                    .start_slot(ui::icon(ICON_COPY, secondary, scale.scale_f32(13.0)))
                    .on_click(theme, cx, |this, _, _, cx| this.copy_workflow_file(cx)),
            );
        let body = match (&self.workflow_file, file) {
            (_, Some(file)) => self.yaml_list(&file, theme, scale, cx),
            (Load::Ready(_), None) => {
                let missing = format!(
                    "{} is not in commit {}.",
                    run.path,
                    short_sha(&run.head_sha)
                );
                ui::empty(theme, missing).into_any_element()
            }
            (Load::Failed(error), None) => {
                let error = format!("Could not read the workflow file: {error}");
                self.retry(theme, scale, error.into(), cx)
            }
            (Load::Idle | Load::Loading, None) => loading(
                theme,
                scale,
                "gh-run-workflow-loading",
                "Reading the workflow file…",
            )
            .into_any_element(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_w_0()
            .child(bar)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn yaml_list(
        &self,
        file: &WorkflowFile,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Every row is as wide as the widest line, so the list measures its
        // first row rather than laying the widest one out.
        let list = uniform_list(
            "gh-run-workflow-lines",
            file.lines.len(),
            cx.processor(Self::yaml_rows),
        )
        .size_full()
        .py(scale.px(6.0))
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.yaml_scroll);
        let vertical = Scrollbar::gutter(ScrollbarAxis::Vertical);
        let horizontal = Scrollbar::gutter(ScrollbarAxis::Horizontal);
        let hscroll = Scrollbar::horizontal("gh-run-workflow-hscrollbar", self.yaml_scroll.clone());
        div()
            .relative()
            .size_full()
            .bg(FlowPalette::for_theme(theme).log_bg)
            .font_family(UI_MONOSPACE_FONT_FAMILY)
            .text_size(scale.ui_text(TypeScale::BODY_SM))
            .child(div().size_full().pr(vertical).pb(horizontal).child(list))
            .child(
                Scrollbar::new("gh-run-workflow-scrollbar", self.yaml_scroll.clone()).render(theme),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right(vertical)
                    .bottom_0()
                    .h(horizontal)
                    .child(hscroll.render(theme)),
            )
            .into_any_element()
    }

    fn yaml_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = self.context.window.theme(cx);
        let scale = UiScale::current(cx);
        let Some(file) = self.workflow_file.ready().cloned() else {
            return Vec::new();
        };
        let gutter_text = FlowPalette::for_theme(theme).log_gutter_text;
        let font = f32::from(scale.ui_text(TypeScale::BODY_SM));
        let height = px((font * 1.6).round());
        let digits = (file.lines.len().max(1).ilog10() as usize + 1).max(3);
        let gutter = px((font * MONO_ADVANCE * digits as f32).ceil()) + scale.px(24.0);
        let code_pad = scale.px(24.0);
        let width = gutter + px((font * MONO_ADVANCE * file.widest_chars as f32).ceil()) + code_pad;
        let key = (theme.is_dark, theme.syntax);
        if self.highlights.theme != Some(key) || self.highlights.lines.len() != file.lines.len() {
            self.highlights = HighlightCache {
                theme: Some(key),
                lines: vec![None; file.lines.len()],
            };
        }
        let path = Path::new(&file.path);
        let (window, cache) = (&self.context.window, &mut self.highlights.lines);
        let mut rows = Vec::with_capacity(range.len());
        for index in range.filter(|index| *index < file.lines.len()) {
            let drawn = drawn(&file.lines[index]);
            let highlights: Vec<_> = cache[index]
                .get_or_insert_with(|| window.highlight_line(path, drawn, cx))
                .iter()
                .filter(|(range, _)| range.start < range.end && range.end <= drawn.len())
                .cloned()
                .collect();
            let number = SharedString::from((index + 1).to_string());
            let code =
                StyledText::new(SharedString::from(drawn.to_owned())).with_highlights(highlights);
            rows.push(
                div()
                    .h(height)
                    .min_w(width)
                    .flex()
                    .flex_none()
                    .items_center()
                    .child(
                        div()
                            .w(gutter)
                            .flex_none()
                            .flex()
                            .justify_end()
                            .pr(scale.px(14.0))
                            .text_color(gutter_text)
                            .child(number),
                    )
                    .child(
                        div()
                            .flex_none()
                            .pr(code_pad)
                            .whitespace_nowrap()
                            .child(code),
                    )
                    .into_any_element(),
            );
        }
        rows
    }

    pub(super) fn artifacts_pane(
        &self,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let secondary = theme.colors.foreground.secondary;
        let artifacts = match &self.artifacts {
            Load::Ready(artifacts) => artifacts,
            Load::Failed(error) => {
                let error = format!("Could not read the artifacts: {error}");
                return self.retry(theme, scale, error.into(), cx);
            }
            Load::Idle | Load::Loading => {
                return loading(
                    theme,
                    scale,
                    "gh-run-artifacts-loading",
                    "Loading artifacts…",
                )
                .into_any_element();
            }
        };
        let now = now_secs();
        let raised = raised_surface(theme);
        let rows = artifacts.iter().enumerate().map(|(index, artifact)| {
            let downloading = self.downloading.contains(&artifact.id);
            let created = (!artifact.created_at.is_empty())
                .then(|| format!("Uploaded {}", ago(&artifact.created_at)));
            let expiry =
                expiry_label(artifact.expires_at.as_deref(), now).filter(|_| !artifact.expired);
            let detail = [Some(format_bytes(artifact.size_in_bytes)), created, expiry]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            let target = artifact.clone();
            let id = SharedString::from(format!("gh-run-artifact-download-{}", artifact.id));
            let download = Button::new(id, "Download .zip")
                .busy(downloading)
                .disabled(artifact.expired || downloading)
                .start_slot(ui::icon(ICON_DOWNLOAD, secondary, scale.scale_f32(13.0)))
                .on_click(theme, cx, move |this, _, _, cx| {
                    this.download_artifact(target.clone(), cx)
                })
                .when(artifact.expired, |button| {
                    button.gitcomet_tooltip(theme, "GitHub no longer keeps this artifact".into())
                });
            let name = heading(theme, TypeScale::BODY_SM, artifact.name.clone())
                .min_w_0()
                .truncate();
            div()
                .id(("gh-artifact-row", index))
                .flex()
                .items_center()
                .gap_3()
                .px(scale.px(14.0))
                .py(scale.px(10.0))
                .bg(raised)
                .when(index > 0, |row| {
                    row.border_t_1().border_color(theme.colors.stroke.subtle)
                })
                .child(ui::icon(ICON_ARTIFACTS, secondary, scale.scale_f32(16.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(scale.px(2.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(name)
                                .when(artifact.expired, |row| {
                                    row.child(ui::pill(theme, scale, "Expired", secondary))
                                }),
                        )
                        .child(ui::muted(theme, detail)),
                )
                .child(download)
        });
        let none = artifacts.is_empty().then(|| {
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .p(scale.px(24.0))
                .child(ui::icon(ICON_ARTIFACTS, secondary, scale.scale_f32(20.0)))
                .child(ui::muted(theme, "This run produced no artifacts."))
        });
        let total: u64 = artifacts
            .iter()
            .map(|artifact| artifact.size_in_bytes)
            .sum();
        let detail = format!(
            "{} · {}",
            plural(artifacts.len(), "artifact"),
            format_bytes(total)
        );
        let list = ui::card(theme)
            .p_0()
            .gap_0()
            .overflow_hidden()
            .children(none)
            .children(rows);
        let content = section_page(theme, scale, "Artifacts", detail).child(list);
        ui::scrollable("gh-run-artifacts", &self.artifacts_scroll, theme, content)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{CANCELLED, FAILED, OK, RUNNING, SKIPPED, at, job};
    use super::*;
    use serde_json::json;

    #[test]
    fn artifact_names_become_safe_file_names() {
        for (name, expected) in [
            ("build", "build"),
            ("build.zip", "build"),
            ("Build.ZIP", "Build"),
            ("coverage report", "coverage report"),
            ("../../etc/passwd", "_.._etc_passwd"),
            ("..", "artifact"),
            ("", "artifact"),
            ("   ", "artifact"),
            (".hidden", "hidden"),
            ("dist/linux-x64", "dist_linux-x64"),
            ("win\\path:name*?", "win_path_name__"),
            ("tab\there\nnew", "tab_here_new"),
            ("a\u{0}b", "a_b"),
            ("trailing. ", "trailing"),
            ("CON", "_CON"),
            ("nul.txt", "_nul.txt"),
            ("com1", "_com1"),
            ("computer", "computer"),
            ("console", "console"),
            ("日本語", "日本語"),
        ] {
            assert_eq!(sanitize_file_stem(name), expected, "{name:?}");
        }
        let long = sanitize_file_stem(&"x".repeat(500));
        assert_eq!(long.chars().count(), MAX_FILE_STEM_CHARS);
        for name in ["../a", "a/../../b", "/abs", "C:\\x", "..\\..\\y"] {
            let stem = sanitize_file_stem(name);
            assert!(!stem.contains(['/', '\\', ':']), "{name:?} -> {stem:?}");
            assert!(!stem.starts_with('.'), "{name:?} -> {stem:?}");
            assert_eq!(Path::new(&stem).components().count(), 1, "{stem:?}");
        }
    }

    #[test]
    fn downloads_go_to_a_user_folder_then_private_storage_then_a_private_temp() {
        let root = tempfile::tempdir().unwrap();
        let (missing, downloads) = (root.path().join("missing"), root.path().join("Downloads"));
        let storage = root.path().join("storage");
        let temp_dir = root.path().join("temp");
        let temp = || Some(temp_dir.clone());
        std::fs::create_dir(&downloads).unwrap();
        let user = vec![missing.clone(), downloads.clone()];
        let chosen = artifact_download_dir(user, Some(storage.clone()), temp);
        assert_eq!(chosen, Some(downloads));
        assert!(
            !storage.exists(),
            "storage is not touched while a user folder exists"
        );

        // No user folder: the storage's `downloads`, made private.
        let fallback = artifact_download_dir(vec![missing.clone()], Some(storage.clone()), temp);
        assert_eq!(fallback, Some(storage.join("downloads")));
        assert!(is_private_dir(&storage.join("downloads")));
        // It is found again as it is.
        let again = artifact_download_dir(Vec::new(), Some(storage.clone()), || None);
        assert_eq!(again, Some(storage.join("downloads")));

        // Storage that cannot hold a folder, or none: the private temp.
        let file = root.path().join("file");
        std::fs::write(&file, b"not a folder").unwrap();
        assert_eq!(
            artifact_download_dir(vec![missing.clone()], Some(file), temp),
            Some(temp_dir.clone())
        );
        assert_eq!(
            artifact_download_dir(Vec::new(), None, temp),
            Some(temp_dir)
        );
        assert_eq!(artifact_download_dir(Vec::new(), None, || None), None);
        assert!(!missing.exists(), "a user folder is never created");
        assert!(user_download_dirs().iter().all(|dir| dir.is_absolute()));
    }

    #[test]
    fn the_temporary_download_folder_is_new_private_and_never_shared() {
        let root = tempfile::tempdir().unwrap();
        let first = unique_private_dir(root.path()).unwrap();
        let second = unique_private_dir(root.path()).unwrap();
        assert_ne!(first, second, "every folder is new");
        assert_eq!(first.parent(), Some(root.path()));
        assert!(is_private_dir(&first) && is_private_dir(&second));
        assert!(
            create_private_dir(&first).is_err(),
            "a folder already there is never adopted"
        );
        assert!(!is_private_dir(&root.path().join("missing")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&first).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
            // The old shared folder, open to everyone, is refused.
            let shared = root.path().join("githobotnica-artifacts");
            std::fs::create_dir(&shared).unwrap();
            std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(!is_private_dir(&shared));
            // So is a link, even to a private folder.
            let link = root.path().join("link");
            std::os::unix::fs::symlink(&first, &link).unwrap();
            assert!(!is_private_dir(&link));
        }
    }

    #[test]
    fn the_widest_workflow_line_sizes_scrolling_by_its_characters() {
        let text = "name: CI\njobs:\n  build: { runs-on: ubuntu-latest }\n  é: ü\n";
        let file = WorkflowFile::new(
            "sha".into(),
            "ci.yml".into(),
            Some(text.into()),
            YamlSource::Local,
        );
        assert_eq!(file.lines.len(), 4);
        assert_eq!(
            file.widest_chars,
            "  build: { runs-on: ubuntu-latest }".len()
        );
        let long = format!("key: {}", "é".repeat(YAML_MAX_DRAWN_BYTES));
        let file = WorkflowFile::new(
            "sha".into(),
            "ci.yml".into(),
            Some(long),
            YamlSource::GitHub,
        );
        assert_eq!(file.widest_chars, drawn(&file.lines[0]).chars().count());
        assert!(drawn(&file.lines[0]).len() <= YAML_MAX_DRAWN_BYTES);
        let missing = WorkflowFile::new("sha".into(), "ci.yml".into(), None, YamlSource::GitHub);
        assert_eq!((missing.lines.len(), missing.widest_chars), (0, 0));
    }

    #[test]
    fn usage_counts_ranks_and_labels() {
        let jobs = [
            job(1, "short", OK, "09:00:00", "09:00:30"),
            job(2, "skipped", SKIPPED, "", ""),
            job(3, "long", FAILED, "09:00:00", "09:05:00"),
            job(4, "live", RUNNING, "09:08:00", ""),
            job(5, "stopped", CANCELLED, "", ""),
        ];
        let counts = JobCounts {
            passed: 1,
            failed: 1,
            cancelled: 1,
            skipped: 1,
            active: 1,
        };
        assert_eq!(job_counts(&jobs), counts);
        let ranked = jobs_by_duration(&jobs, at("09:10:00"));
        let order: Vec<_> = ranked.into_iter().map(|(index, _)| index).collect();
        assert_eq!(order, [2, 3, 0, 1, 4]);

        let timing: WorkflowRunTiming = serde_json::from_value(json!({
            "billable": {
                "UBUNTU": { "total_ms": 180000, "jobs": 2 },
                "MACOS": { "total_ms": 600000, "jobs": 1 },
                "WINDOWS": { "total_ms": 0 },
                "UBUNTU_16_CORE": { "total_ms": 60000 }
            }
        }))
        .unwrap();
        let rows = [
            ("macOS".to_owned(), 600_000, Some(1)),
            ("Ubuntu".to_owned(), 180_000, Some(2)),
            ("Ubuntu 16 core".to_owned(), 60_000, None),
        ];
        assert_eq!(billable_rows(&timing), rows);
        assert_eq!(runner_label("self_hosted"), "Self hosted");
        assert_eq!(runner_label(""), "Other");
        assert!(!NO_BILLABLE_TIME.contains("free"), "no guess at why");
    }

    #[test]
    fn artifacts_expire_in_natural_words() {
        let now = at("09:00:00");
        let expiry = |time: &str| expiry_label(Some(time), now);
        assert_eq!(
            expiry("2026-12-01T09:00:00Z").as_deref(),
            Some("Expires in 3 days")
        );
        assert_eq!(
            expiry("2026-11-28T10:00:00Z").as_deref(),
            Some("Expires in 1 hour")
        );
        assert_eq!(
            expiry("2026-11-28T09:00:30Z").as_deref(),
            Some("Expires in 1 minute")
        );
        assert_eq!(expiry("2026-11-27T09:00:00Z"), None);
        assert_eq!(expiry_label(None, now), None);
    }
}
