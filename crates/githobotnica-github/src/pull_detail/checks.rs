use super::{PullDetailView, Tab};
use crate::api::{CheckContext, CheckOutcome, PullDetail, PullPage};
use crate::ui;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Button, ButtonStyle, InteractiveRowExt, InteractiveRowState, InteractiveRowStyle, Scrollbar,
    ScrollbarAxis, Segment, SegmentedControl,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{AnyElement, Context, SharedString, div, uniform_list};
use gitcomet_ui_kit::icons::svg_spinner;
use gitcomet_ui_kit::restrict_scroll_to_vertical_axis;
use gitcomet_ui_kit::smooth_scroll::{SmoothScrollAxis, SmoothScrollElement};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use std::ops::Range;

const CHECKS_MAX_WIDTH: f32 = 960.0;
const CHECK_ROW_HEIGHT: f32 = 36.0;

/// Which checks the Checks tab lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CheckFilter {
    #[default]
    All,
    Failed,
    Running,
}

const CHECK_FILTERS: [CheckFilter; 3] =
    [CheckFilter::All, CheckFilter::Failed, CheckFilter::Running];

impl CheckFilter {
    pub(super) fn admits(self, outcome: CheckOutcome) -> bool {
        match self {
            Self::All => true,
            Self::Failed => outcome == CheckOutcome::Failed,
            Self::Running => outcome == CheckOutcome::Pending,
        }
    }
}

/// A check as the Checks tab lists it, worked out once per load.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CheckRow {
    pub(super) name: SharedString,
    pub(super) outcome: CheckOutcome,
    pub(super) detail: SharedString,
    pub(super) url: Option<String>,
    pub(super) run_id: Option<u64>,
    pub(super) rerunnable: bool,
}

/// Failed first, then running, passed and skipped; by name within each.
fn check_tier(outcome: CheckOutcome) -> u8 {
    match outcome {
        CheckOutcome::Failed => 0,
        CheckOutcome::Pending => 1,
        CheckOutcome::Passed => 2,
        CheckOutcome::Skipped => 3,
    }
}

pub(super) fn check_rows(pull: &PullDetail) -> Vec<CheckRow> {
    let Some(checks) = pull.checks() else {
        return Vec::new();
    };
    let mut rows: Vec<CheckRow> = checks
        .contexts
        .iter()
        .map(|check| CheckRow {
            name: check.name().to_string().into(),
            outcome: check.outcome(),
            detail: sentence_case(&check.detail()).into(),
            url: check.url().map(str::to_string),
            run_id: check.workflow_run_id(),
            rerunnable: matches!(
                check,
                CheckContext::CheckRun { status, conclusion, .. }
                    if status == "COMPLETED"
                        && matches!(conclusion.as_deref(), Some("FAILURE" | "TIMED_OUT" | "STARTUP_FAILURE"))
            ),
        })
        .collect();
    rows.sort_by(|a, b| {
        check_tier(a.outcome)
            .cmp(&check_tier(b.outcome))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    rows
}

/// "timed out" → "Timed out".
pub(super) fn sentence_case(text: &str) -> String {
    let mut chars = text.trim().chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CheckCounts {
    pub(super) failed: usize,
    pub(super) pending: usize,
    pub(super) passed: usize,
    pub(super) skipped: usize,
}

impl CheckCounts {
    pub(super) fn of(rows: &[CheckRow]) -> Self {
        let mut counts = Self::default();
        for row in rows {
            match row.outcome {
                CheckOutcome::Failed => counts.failed += 1,
                CheckOutcome::Pending => counts.pending += 1,
                CheckOutcome::Passed => counts.passed += 1,
                CheckOutcome::Skipped => counts.skipped += 1,
            }
        }
        counts
    }

    pub(super) fn total(self) -> usize {
        self.failed + self.pending + self.passed + self.skipped
    }

    /// "2 failing · 1 running · 21 passed".
    pub(super) fn summary(self) -> String {
        let parts: Vec<String> = [
            (self.failed, "failing"),
            (self.pending, "running"),
            (self.passed, "passed"),
            (self.skipped, "skipped"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect();
        if parts.is_empty() {
            "No checks".to_string()
        } else {
            parts.join(" · ")
        }
    }

    pub(super) fn outcome(self) -> Option<CheckOutcome> {
        if self.failed > 0 {
            Some(CheckOutcome::Failed)
        } else if self.pending > 0 {
            Some(CheckOutcome::Pending)
        } else if self.passed > 0 {
            Some(CheckOutcome::Passed)
        } else if self.skipped > 0 {
            Some(CheckOutcome::Skipped)
        } else {
            None
        }
    }
}

pub(super) fn extract_job_id_from_url(
    url: &str,
    expected_host: &str,
    expected_run_id: u64,
) -> Option<u64> {
    let url = url::Url::parse(url).ok()?;
    if url.scheme() != "https" || !url.host_str()?.eq_ignore_ascii_case(expected_host) {
        return None;
    }
    let parse_id = |id: &str| {
        if !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        id.parse::<u64>().ok().filter(|id| *id > 0)
    };
    let segments: Vec<_> = url.path_segments()?.collect();
    let id = match segments.as_slice() {
        [_, _, "actions", "runs", run, "job", job, ..]
        | ["actions", "runs", run, "job", job, ..]
        | [_, _, "runs", run, "jobs", job, ..]
        | ["runs", run, "jobs", job, ..] => {
            if parse_id(run)? != expected_run_id {
                return None;
            }
            *job
        }
        // With a workflowRun, the bare /runs/<id> is the check-run/job database ID.
        [_, _, "runs", job, rest @ ..] | ["runs", job, rest @ ..]
            if rest.first() != Some(&"jobs") =>
        {
            *job
        }
        _ => return None,
    };
    parse_id(id)
}

impl PullDetailView {
    pub(super) fn filter_checks(&mut self) {
        let filter = self.check_filter;
        self.check_visible = self
            .checks
            .iter()
            .enumerate()
            .filter(|(_, row)| filter.admits(row.outcome))
            .map(|(index, _)| index)
            .collect();
    }

    fn check_row_elements(
        &mut self,
        range: Range<usize>,
        theme: AppTheme,
        scale: UiScale,
        can_write: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::with_capacity(range.len());
        for position in range {
            let Some(row) = self
                .check_visible
                .get(position)
                .and_then(|index| self.checks.get(*index))
            else {
                continue;
            };
            let (_, color, _) = ui::check_look(theme, row.outcome);
            let icon_size = scale.px(14.0);
            let icon = if row.outcome == CheckOutcome::Pending {
                svg_spinner(
                    SharedString::from(format!("gh-check-spinner-{position}")),
                    color,
                    icon_size,
                )
                .into_any_element()
            } else {
                ui::checks_icon(theme, row.outcome, scale.scale_f32(14.0)).into_any_element()
            };
            let failed = row.outcome == CheckOutcome::Failed;
            let detail_color = if failed {
                theme.colors.status.danger.foreground
            } else {
                theme.colors.foreground.secondary
            };
            let url = row.url.clone();
            let browser_url = url.clone();
            let run_id = row.run_id;
            let job_id = run_id.and_then(|run_id| {
                extract_job_id_from_url(url.as_deref()?, &self.remote.repo.host, run_id)
            });
            let failed_run = run_id.filter(|_| row.rerunnable);
            let rerunning = failed_run.is_some_and(|run| self.rerunning.contains(&run));
            let line = div()
                .id(SharedString::from(format!("gh-check-{position}")))
                .h(scale.px(CHECK_ROW_HEIGHT))
                .w_full()
                .max_w(scale.px(CHECKS_MAX_WIDTH))
                .mx_auto()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .border_b_1()
                .border_color(theme.colors.stroke.hairline)
                .when(run_id.is_some() || url.is_some(), |line| {
                    line.cursor_pointer()
                })
                .interactive_row(
                    InteractiveRowStyle::new(theme, theme.colors.surface.canvas).flat(),
                    InteractiveRowState::default(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(run_id) = run_id {
                        this.open_action_run(run_id, job_id, cx);
                    } else if let Some(url) = &url {
                        crate::util::open_https_url(&this.context.window, url, cx);
                    }
                }))
                .child(icon)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(theme.ui_text(TypeScale::BODY_SM))
                        .child(row.name.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .text_color(detail_color)
                        .child(row.detail.clone()),
                )
                .children(failed_run.map(|run_id| {
                    Button::new(
                        SharedString::from(format!("gh-check-log-{position}")),
                        "Open failed log",
                    )
                    .style(ButtonStyle::Subtle)
                    .start_slot(ui::icon(
                        "icons/terminal.svg",
                        theme.colors.foreground.secondary,
                        scale.scale_f32(13.0),
                    ))
                    .on_click(theme, cx, move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_action_run(run_id, job_id, cx);
                    })
                }))
                .children(failed_run.filter(|_| can_write).map(|run_id| {
                    Button::new(
                        SharedString::from(format!("gh-check-rerun-{position}")),
                        "Re-run failed",
                    )
                    .style(ButtonStyle::Subtle)
                    .disabled(rerunning)
                    .busy(rerunning)
                    .on_click(theme, cx, move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.rerun_failed(run_id, cx);
                    })
                }))
                .children(browser_url.map(|url| {
                    Button::new(format!("gh-check-web-{position}"), "")
                        .start_slot(ui::icon(
                            "icons/link.svg",
                            theme.colors.foreground.secondary,
                            scale.scale_f32(13.0),
                        ))
                        .on_click(theme, cx, move |this, _, _, cx| {
                            cx.stop_propagation();
                            crate::util::open_https_url(&this.context.window, &url, cx);
                        })
                        .gitcomet_tooltip(theme, "Open on GitHub".into())
                }));
            rows.push(line.into_any_element());
        }
        rows
    }

    pub(super) fn checks_pane(
        &self,
        page: &PullPage,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.checks.is_empty() {
            return ui::empty(theme, "No checks ran on the latest commit.").into_any_element();
        }
        let counts = self.check_counts;
        let filter = self.check_filter;
        let label = |filter: CheckFilter| match filter {
            CheckFilter::All => format!("All ({})", counts.total()),
            CheckFilter::Failed => format!("Failed ({})", counts.failed),
            CheckFilter::Running => format!("Running ({})", counts.pending),
        };
        let mut pills = SegmentedControl::new("gh-checks-filter");
        for (index, option) in CHECK_FILTERS.into_iter().enumerate() {
            pills = pills.segment(
                Segment::new(
                    SharedString::from(format!("gh-checks-filter-{index}")),
                    label(option),
                )
                .selected(option == filter),
            );
        }
        let pills = pills.render(theme, scale, cx, |this, index, _, cx| {
            this.check_filter = CHECK_FILTERS[index];
            this.filter_checks();
            cx.notify();
        });
        let summary_color = counts
            .outcome()
            .map_or(theme.colors.foreground.secondary, |outcome| {
                ui::check_look(theme, outcome).1
            });
        let bar = div()
            .w_full()
            .max_w(scale.px(CHECKS_MAX_WIDTH))
            .mx_auto()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                ui::tabular_div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(theme.ui_text(TypeScale::BODY_SM))
                    .text_color(summary_color)
                    .children(
                        counts
                            .outcome()
                            .map(|outcome| ui::checks_icon(theme, outcome, scale.scale_f32(14.0))),
                    )
                    .child(counts.summary()),
            )
            .child(pills);
        let can_write = page.can_write();
        let body = if self.check_visible.is_empty() {
            ui::empty(theme, "No checks match this filter.").into_any_element()
        } else {
            let list = SmoothScrollElement::wrap_uniform_list(
                "gh-pull-checks-smooth",
                SmoothScrollAxis::Vertical,
                &self.checks_scroll,
                restrict_scroll_to_vertical_axis(
                    uniform_list(
                        "gh-pull-checks",
                        self.check_visible.len(),
                        cx.processor(move |this, range: Range<usize>, _, cx| {
                            this.check_row_elements(range, theme, scale, can_write, cx)
                        }),
                    )
                    .size_full()
                    .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
                    .track_scroll(&self.checks_scroll),
                ),
            );
            div()
                .relative()
                .size_full()
                .child(list)
                .child(
                    Scrollbar::new("gh-pull-checks-scrollbar", self.checks_scroll.clone())
                        .auto_hide()
                        .render(theme),
                )
                .into_any_element()
        };
        let _ = Tab::Checks;
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .border_b_1()
                    .border_color(theme.colors.stroke.hairline)
                    .child(bar),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}
