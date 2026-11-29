use githobotnica_github::api::{CheckContext, CheckOutcome, FileViewedState, PullPage};

#[test]
fn pull_detail_decodes_outdated_threads_checks_and_viewer_state() {
    let response: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/pull_detail.json")).unwrap();
    assert_eq!(response["errors"].as_array().unwrap().len(), 1);
    let page: PullPage = serde_json::from_value(response["data"]["repository"].clone()).unwrap();
    assert!(page.can_write());
    let pull = page.pull_request.unwrap();
    assert_eq!(pull.number, 123);

    let [thread] = pull.review_threads.iter().collect::<Vec<_>>()[..] else {
        panic!("only the visible thread should be returned");
    };
    assert!(thread.is_outdated);
    assert_eq!(thread.line, None);
    assert_eq!(thread.original_line, Some(17));
    assert_eq!(thread.first_comment_id(), Some(3_000_000_033));
    assert_eq!(
        thread.diff_hunk(),
        Some("@@ -12,2 +16,2 @@\n+let range = visible_range();")
    );
    let threads_page = pull.review_threads.page_info.as_ref().unwrap();
    assert!(threads_page.has_next_page);
    assert_eq!(threads_page.end_cursor.as_deref(), Some("threads-2"));
    let comments_page = thread.comments.page_info.as_ref().unwrap();
    assert!(comments_page.has_next_page);
    assert_eq!(comments_page.end_cursor.as_deref(), Some("comments-2"));

    let checks = pull.checks().unwrap();
    let [actions, coverage] = checks.contexts.iter().collect::<Vec<_>>()[..] else {
        panic!("expected one Actions check and one legacy status");
    };
    let CheckContext::CheckRun {
        check_suite: Some(suite),
        ..
    } = actions
    else {
        panic!("expected a CheckRun with a workflow");
    };
    let run = suite.workflow_run.as_ref().unwrap();
    assert_eq!(run.database_id, Some(5_000_000_042));
    assert_eq!(actions.outcome(), CheckOutcome::Passed);
    assert!(
        matches!(coverage, CheckContext::StatusContext { context, .. } if context == "coverage")
    );
    assert_eq!(coverage.outcome(), CheckOutcome::Failed);
    let checks_page = checks.contexts.page_info.as_ref().unwrap();
    assert!(checks_page.has_next_page);
    assert_eq!(checks_page.end_cursor.as_deref(), Some("checks-2"));

    let files = pull.files.unwrap();
    assert_eq!(
        files
            .iter()
            .map(|file| file.viewer_viewed_state)
            .collect::<Vec<_>>(),
        [
            FileViewedState::Viewed,
            FileViewedState::Unviewed,
            FileViewedState::Dismissed
        ]
    );
    let files_page = files.page_info.unwrap();
    assert!(!files_page.has_next_page);
    assert_eq!(files_page.end_cursor.as_deref(), Some("files-end"));
}
