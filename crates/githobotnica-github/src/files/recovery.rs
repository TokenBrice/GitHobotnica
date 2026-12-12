//! In-memory copies only. A changed comparison cannot inherit line anchors.
use super::*;

#[derive(Default)]
pub(super) struct EditorRecovery {
    entries: Vec<String>,
    copied: usize,
}

impl EditorRecovery {
    fn keep(&mut self, revision: &PullRevision, location: String, body: &str) {
        if !body.trim().is_empty() {
            self.entries.push(format!(
                "{location}\nBase {} · Head {}\n{body}",
                revision.base_oid, revision.head_oid
            ));
        }
    }

    pub(super) fn uncopied(&self) -> usize {
        self.entries.len() - self.copied
    }

    fn copy(&mut self) -> String {
        self.copied = self.entries.len();
        self.entries.join("\n\n")
    }
}

impl FilesView {
    pub(super) fn recover_editors(&mut self, cx: &App) {
        for (_, anchor, draft) in &self.drafts {
            self.editors.keep(
                &self.revision,
                format!("{} · {}", anchor.path, anchor.describe()),
                draft.read(cx).draft_text(cx),
            );
        }
        for (_, comment, pending) in &self.pending {
            if let Some(text) = pending.read(cx).unsaved_edit(cx) {
                let anchor = Anchor {
                    path: comment.path.clone(),
                    left: comment.left,
                    start: comment.start_line,
                    line: comment.line,
                };
                self.editors.keep(
                    &self.revision,
                    format!("Pending edit · {} · {}", anchor.path, anchor.describe()),
                    text,
                );
            }
        }
        for thread in &self.threads {
            if let Some(view) = self.thread_views.get(&thread.id) {
                let body = view.read(cx).reply.read(cx).text();
                if !body.trim().is_empty() {
                    self.editors
                        .keep(&self.revision, reply_location(thread), body);
                    self.thread_views.remove(&thread.id);
                }
            }
        }
    }

    pub(super) fn recovery_bar(&self, theme: AppTheme, cx: &mut Context<Self>) -> Option<Div> {
        if self.editors.entries.is_empty() {
            return None;
        }
        Some(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .child(if self.editors.uncopied() == 0 {
                    "Text copied. Reapply it manually."
                } else {
                    "Review changed. Reapply unsent text manually."
                })
                .child(
                    Button::new("gh-copy-unsent", "Copy text with original locations").on_click(
                        theme,
                        cx,
                        |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(this.editors.copy()));
                            cx.notify();
                        },
                    ),
                ),
        )
    }
}

fn reply_location(thread: &ReviewThread) -> String {
    let side = if thread.is_left() { "old" } else { "new" };
    let line = match (thread.start_line, thread.line.or(thread.original_line)) {
        (Some(start), Some(end)) if start < end => format!("{start}–{end}"),
        (_, Some(end)) => end.to_string(),
        _ => "outdated".to_string(),
    };
    format!("Reply {} · {}:{line} ({side})", thread.id, thread.path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outdated_reply_keeps_the_original_line_and_thread_id() {
        let thread: ReviewThread = serde_json::from_value(serde_json::json!({
            "id": "thread-7", "isResolved": false, "isOutdated": true,
            "path": "src/lib.rs", "originalLine": 37, "diffSide": "LEFT",
            "comments": {"nodes": []}
        }))
        .unwrap();
        assert_eq!(
            reply_location(&thread),
            "Reply thread-7 · src/lib.rs:37 (old)"
        );
    }

    #[test]
    fn manual_recovery_keeps_revisions_ranges_and_verbatim_text_across_refreshes() {
        let mut recovery = EditorRecovery::default();
        let mut revision = PullRevision {
            base_branch: "main".into(),
            base_oid: "base1".into(),
            head_oid: "head1".into(),
        };
        let anchor = Anchor {
            path: "src/lib.rs".into(),
            left: true,
            line: 9,
            start: Some(4),
        };
        let location = format!("{} · {}", anchor.path, anchor.describe());
        recovery.keep(&revision, location.clone(), "  \n");
        recovery.keep(&revision, location.clone(), "    indented\n");
        assert_eq!(recovery.uncopied(), 1);
        let first = recovery.copy();
        assert!(first.contains("src/lib.rs · Lines 4–9 (old)"));
        assert!(first.ends_with("Base base1 · Head head1\n    indented\n"));
        assert_eq!(recovery.uncopied(), 0);
        revision.head_oid = "head2".into();
        recovery.keep(&revision, location, "second");
        assert_eq!(recovery.uncopied(), 1);
        let all = recovery.copy();
        assert!(all.starts_with(&first));
        assert!(all.ends_with("Head head2\nsecond"));
    }
}
