use super::{PullDetailView, Tab, checks::CheckCounts};
use crate::api::{Actor, Label, PullDetail, login};
use crate::ui;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::MonoChip;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{AnyElement, Context, FontWeight, Rgba, div};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::ui_scale::UiScale;
use std::collections::HashMap;

/// Each reviewer once, with their latest decisive review, then everyone
/// still asked for one.
pub(super) fn reviewer_states(pull: &PullDetail) -> Vec<(String, &'static str)> {
    let mut states: Vec<(String, &'static str)> = Vec::new();
    for review in pull.reviews.iter() {
        let state = match review.state.as_str() {
            "APPROVED" => "APPROVED",
            "CHANGES_REQUESTED" => "CHANGES_REQUESTED",
            "DISMISSED" => "DISMISSED",
            "COMMENTED" => "COMMENTED",
            _ => continue,
        };
        let who = login(&review.author).to_string();
        match states.iter_mut().find(|(name, _)| *name == who) {
            // A later comment does not undo an approval or a change request.
            Some((_, existing))
                if state != "COMMENTED"
                    || !matches!(*existing, "APPROVED" | "CHANGES_REQUESTED") =>
            {
                *existing = state
            }
            Some(_) => {}
            None => states.push((who, state)),
        }
    }
    for requested in pull.requested_reviewers() {
        match states.iter_mut().find(|(name, _)| *name == requested) {
            Some((_, state)) => *state = "REQUESTED",
            None => states.push((requested, "REQUESTED")),
        }
    }
    states
}

/// Summary status `(title, detail, color)` for both the rail and the
/// persistent Mergeability & Checks strip.
pub(super) fn mergeability_summary(
    pull: &PullDetail,
    counts: CheckCounts,
    theme: AppTheme,
) -> (&'static str, String, Rgba) {
    let secondary = theme.colors.foreground.secondary;
    let status = theme.colors.status;
    if pull.merged {
        (
            "Merged",
            format!("Into {}", pull.base_ref_name),
            ui::merged_color_for(theme),
        )
    } else if !pull.is_open() {
        ("Closed", "Closed without merging".to_string(), secondary)
    } else if pull.is_draft {
        (
            "Draft",
            "Mark it ready for review to merge".to_string(),
            secondary,
        )
    } else if pull.mergeable == "CONFLICTING" {
        (
            "Merge conflicts",
            format!("Resolve conflicts with {} first", pull.base_ref_name),
            status.danger.foreground,
        )
    } else if pull.review_decision.as_deref() == Some("CHANGES_REQUESTED") {
        (
            "Changes requested",
            "A reviewer asked for changes".to_string(),
            status.danger.foreground,
        )
    } else if counts.failed > 0 {
        ("Checks failing", counts.summary(), status.danger.foreground)
    } else if pull.review_decision.as_deref() == Some("REVIEW_REQUIRED") {
        (
            "Review required",
            "Waiting on an approving review".to_string(),
            status.warning.foreground,
        )
    } else if counts.pending > 0 {
        (
            "Checks running",
            counts.summary(),
            status.warning.foreground,
        )
    } else if pull.mergeable == "MERGEABLE" {
        (
            "Ready to merge",
            "No conflicts with the base branch".to_string(),
            status.success.foreground,
        )
    } else {
        (
            "Checking mergeability…",
            "GitHub is still comparing the branches".to_string(),
            secondary,
        )
    }
}

fn reviewer_avatars(pull: &PullDetail) -> HashMap<&str, &str> {
    let mut map = HashMap::new();
    for review in pull.reviews.iter() {
        if let Some(actor) = &review.author
            && let Some(url) = actor.avatar_url.as_deref()
        {
            map.insert(actor.login.as_str(), url);
        }
    }
    map
}

impl PullDetailView {
    /// The metadata beside the conversation: reviewers, assignees, labels,
    /// refs, mergeability and checks.
    pub(super) fn meta_sections(
        &self,
        pull: &PullDetail,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let secondary = theme.colors.foreground.secondary;
        let status = theme.colors.status;
        let avatars = reviewer_avatars(pull);
        let section = |title: &'static str| {
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .min_w(scale.px(160.0))
                .child(
                    div()
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(secondary)
                        .child(title),
                )
        };
        let person = |name: &str, avatar_url: Option<&str>, state: Option<(&'static str, Rgba)>| {
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .text_size(theme.ui_text(TypeScale::BODY_SM))
                .child(ui::avatar_for_login(
                    &self.context.window,
                    theme,
                    scale.px(18.0),
                    name,
                    avatar_url,
                    cx,
                ))
                .child(div().flex_1().min_w_0().truncate().child(name.to_string()))
                .children(state.map(|(label, color)| {
                    div()
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .text_color(color)
                        .child(label)
                }))
        };
        let mut sections = Vec::new();
        let reviewers = reviewer_states(pull);
        sections.push(
            section("Reviewers")
                .when(reviewers.is_empty(), |section| {
                    section.child(ui::muted(theme, "No reviews yet"))
                })
                .children(reviewers.iter().map(|(name, state)| {
                    let look = match *state {
                        "APPROVED" => ("Approved", status.success.foreground),
                        "CHANGES_REQUESTED" => ("Changes requested", status.danger.foreground),
                        "REQUESTED" => ("Requested", status.warning.foreground),
                        "DISMISSED" => ("Dismissed", secondary),
                        _ => ("Commented", secondary),
                    };
                    person(name, avatars.get(name.as_str()).copied(), Some(look))
                }))
                .into_any_element(),
        );
        if let Some(meta) = &self.meta {
            let assignees: Vec<&Actor> = meta.assignees.iter().collect();
            sections.push(
                section("Assignees")
                    .when(assignees.is_empty(), |section| {
                        section.child(ui::muted(theme, "No one assigned"))
                    })
                    .children(
                        assignees
                            .iter()
                            .map(|actor| person(&actor.login, actor.avatar_url.as_deref(), None)),
                    )
                    .into_any_element(),
            );
            let labels: Vec<&Label> = meta.labels.iter().collect();
            sections.push(
                section("Labels")
                    .when(labels.is_empty(), |section| {
                        section.child(ui::muted(theme, "None yet"))
                    })
                    .child(
                        div().flex().flex_wrap().gap_1().children(
                            labels.iter().map(|label| {
                                ui::label_pill(theme, scale, &label.name, &label.color)
                            }),
                        ),
                    )
                    .into_any_element(),
            );
        }
        let head = match (&pull.head_repository_owner, pull.is_cross_repository) {
            (Some(owner), true) => format!("{}:{}", owner.login, pull.head_ref_name),
            _ => pull.head_ref_name.clone(),
        };
        sections.push(
            section("Branches")
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .text_color(secondary)
                        .child(MonoChip::new(head).render(theme, scale))
                        .child("→")
                        .child(MonoChip::new(pull.base_ref_name.clone()).render(theme, scale)),
                )
                .into_any_element(),
        );
        let counts = self.check_counts;
        let (title, detail, color) = mergeability_summary(pull, counts, theme);
        sections.push(
            section("Merge")
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .pl_2()
                        .border_l_2()
                        .border_color(color)
                        .child(
                            div()
                                .text_size(theme.ui_text(TypeScale::BODY_SM))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(title),
                        )
                        .child(ui::muted(theme, detail)),
                )
                .into_any_element(),
        );
        if let Some(outcome) = counts.outcome() {
            let (_, color, _) = ui::check_look(theme, outcome);
            sections.push(
                section("Checks")
                    .child(
                        ui::tabular_div()
                            .id("gh-pull-rail-checks")
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .cursor_pointer()
                            .text_size(theme.ui_text(TypeScale::BODY_SM))
                            .text_color(color)
                            .child(ui::checks_icon(theme, outcome, scale.scale_f32(13.0)))
                            .child(counts.summary())
                            .on_click(cx.listener(|this, _, _, cx| this.show_tab(Tab::Checks, cx))),
                    )
                    .into_any_element(),
            );
        }
        sections
    }
}
