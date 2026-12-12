use super::*;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener};

#[test]
fn state_directory_overrides_follow_explicit_precedence() {
    let root = std::env::temp_dir();
    let home = root.join("example");
    let home = home.as_path();
    let lookup = |key: &str| match key {
        "HOBOTNICA_STATE_DIR" => Some(root.join("explicit").into_os_string()),
        "HOBOTNICA_HOME" => Some(root.join("hobotnica").into_os_string()),
        "XDG_DATA_HOME" => Some(root.join("xdg").into_os_string()),
        _ => None,
    };
    assert_eq!(
        state_dir(None, lookup, Some(home)).unwrap(),
        root.join("explicit")
    );
    assert_eq!(
        state_dir(
            None,
            |key| (key != "HOBOTNICA_STATE_DIR")
                .then(|| lookup(key))
                .flatten(),
            Some(home)
        )
        .unwrap(),
        root.join("hobotnica/userdata")
    );
    assert_eq!(
        state_dir(
            None,
            |key| (key == "XDG_DATA_HOME").then(|| lookup(key)).flatten(),
            Some(home)
        )
        .unwrap(),
        root.join("xdg/hobotnica/userdata")
    );
    assert_eq!(
        state_dir(None, |_| None, Some(home)).unwrap(),
        home.join(".local/share/hobotnica/userdata")
    );
    assert!(state_dir(None, |_| Some(OsString::new()), Some(home)).is_err());
}

#[cfg(unix)]
#[test]
fn rejects_stock_state_and_credentials_with_links_or_wrong_permissions() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let home = tempfile::tempdir().unwrap();
    let stock = home.path().join(".t3");
    fs::create_dir(&stock).unwrap();
    let alias = home.path().join("alias");
    symlink(&stock, &alias).unwrap();
    for state in [stock, alias] {
        let mut draft = draft(DraftKind::Commit {
            commit_sha: "abcdef".into(),
        });
        draft.hobotnica_state_dir = Some(state.into_os_string().into_string().unwrap());
        let result = send_with_env(
            draft,
            |_| panic!("a rejected binding must not fall back to primary discovery"),
            Some(home.path()),
        );
        assert!(result.unwrap_err().contains(".t3 directory"));
    }

    let token = home.path().join("githobotnica-bridge-token");
    write_token(&token);
    assert_eq!(read_token(&token).unwrap(), "test-token");
    for mode in [0o644, 0o640, 0o400] {
        fs::set_permissions(&token, fs::Permissions::from_mode(mode)).unwrap();
        assert!(read_token(&token).unwrap_err().contains("mode 0600"));
    }
    let alias = home.path().join("token-alias");
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&token, &alias).unwrap();
    assert!(read_token(&alias).unwrap_err().contains("without symlinks"));
}

fn write_token(path: &Path) {
    fs::write(path, "test-token\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn draft(kind: DraftKind) -> Draft {
    Draft {
        worktree_path: std::env::temp_dir().join("fixture-worktree"),
        thread_id: Some("thread-7".into()),
        hobotnica_state_dir: None,
        kind,
        title: "Summary".into(),
        content: "Selected text".into(),
        branch: Some("feature/next".into()),
        untrusted_external: false,
    }
}

#[gpui::test]
fn draft_uses_the_origin_bound_to_its_own_repository_tab(cx: &mut gpui::TestAppContext) {
    use gitcomet_extension_api::{ShellEvent, WindowExtension, fake_host::FakeWindowHost};

    let fake = FakeWindowHost::new(WindowId::from(7));
    let origin = std::env::temp_dir().join("dev-hobotnica/userdata");
    let repository = fake.open_repository(std::env::temp_dir().join("bound-worktree"));
    let other = fake.open_repository(std::env::temp_dir().join("other-worktree"));
    let window = fake.host();
    cx.update(|app| {
        crate::GitHubWindow.on_event(
            &ShellEvent::RepositoryHandoff(
                repository.clone(),
                RepositoryHandoff {
                    thread_id: Some("thread-7".into()),
                    hobotnica_state_dir: Some(origin.to_str().unwrap().into()),
                    ..Default::default()
                },
            ),
            &window,
            app,
        );
        let draft_for = |repository| {
            Draft::new(
                &RepositoryViewContext {
                    window: window.clone(),
                    repository,
                },
                "Summary".into(),
                "Selected text".into(),
                DraftKind::Commit {
                    commit_sha: "abcdef".into(),
                },
                app,
            )
        };
        let bound = draft_for(repository);
        assert_eq!(bound.hobotnica_state_dir.as_deref(), origin.to_str());
        assert_eq!(bound.thread_id.as_deref(), Some("thread-7"));
        assert!(draft_for(other).hobotnica_state_dir.is_none());
    });
}

#[test]
fn caps_encoded_body_with_valid_utf8_and_preserves_metadata() {
    let mut draft = draft(DraftKind::Commit {
        commit_sha: "abcdef".into(),
    });
    draft.content = "🚀\u{0}\n\"\\text".repeat(MAX_BODY);
    let encoded = draft.body().unwrap();
    let json: Value = serde_json::from_slice(&encoded).unwrap();
    assert!(encoded.len() <= MAX_BODY && encoded.len() > MAX_BODY - 8);
    assert_eq!(json["commitSha"], "abcdef");
    assert_eq!(json["threadId"], "thread-7");
    assert_eq!(json["kind"], "commit");
    assert_eq!(json["untrustedExternal"], false);
    assert!(json["content"].as_str().unwrap().starts_with("🚀\u{0}\n"));
    assert!(json.get("prNumber").is_none());
}

#[test]
fn extracts_inclusive_hunk_ranges_and_uses_old_lines_for_deletions() {
    assert_eq!(hunk_range("@@ -3,3 +8,3 @@"), Some("8-10".into()));
    assert_eq!(hunk_range("@@ -3,2 +8,0 @@"), Some("3-4".into()));
    assert_eq!(hunk_range("@@ -3 +8 @@"), Some("8".into()));
}

fn fixture(port: u16) -> tempfile::TempDir {
    let state = tempfile::tempdir().unwrap();
    fs::write(
        state.path().join("server-runtime.json"),
        json!({
            "version": 1,
            "port": port,
            "origin": "http://192.0.2.1:4242",
            "hostname": "192.0.2.1"
        })
        .to_string(),
    )
    .unwrap();
    let secrets = state.path().join("secrets");
    fs::create_dir(&secrets).unwrap();
    write_token(&secrets.join("githobotnica-bridge-token"));
    state
}

fn exchange(
    listener: TcpListener,
    status: &str,
    headers: &str,
    reply: &str,
    mut draft: Draft,
) -> (Result<Delivery, String>, Value) {
    let port = listener.local_addr().unwrap().port();
    let state = fixture(port);
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{reply}",
        reply.len()
    );
    let worker = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut request = BufReader::new(&mut stream);
        let mut line = String::new();
        request.read_line(&mut line).unwrap();
        assert_eq!(line, format!("POST {ENDPOINT} HTTP/1.1\r\n"));
        let mut headers = HashMap::new();
        loop {
            line.clear();
            request.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            let (key, value) = line.trim_end().split_once(':').unwrap();
            headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
        }
        assert_eq!(headers["host"], format!("127.0.0.1:{port}"));
        assert_eq!(headers["authorization"], "Bearer test-token");
        assert_eq!(headers["content-type"], "application/json");
        let mut body = vec![0; headers["content-length"].parse().unwrap()];
        request.read_exact(&mut body).unwrap();
        stream.write_all(response.as_bytes()).unwrap();
        serde_json::from_slice(&body).unwrap()
    });
    draft.hobotnica_state_dir = Some(state.path().to_str().unwrap().into());
    let result = send_with_env(
        draft,
        |key| (key == "HOBOTNICA_STATE_DIR").then(|| state.path().join("primary").into_os_string()),
        None,
    );
    assert!(
        result.is_ok()
            || result
                .as_ref()
                .is_err_and(|error| error.starts_with("Hobotnica"))
    );
    (result, worker.join().unwrap())
}

fn loopback() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
}

#[test]
fn sends_diff_hunk_to_bound_origin_over_primary_env() {
    let draft = draft(DraftKind::DiffHunk {
        file_path: "src/main.rs".into(),
        line_range: "8-10".into(),
    });
    let worktree_path = draft.worktree_path.clone();
    let (result, body) = exchange(
        loopback(),
        "200 OK",
        "",
        r#"{"ok":true,"status":"delivered","extra":1}"#,
        draft,
    );
    assert_eq!(result, Ok(Delivery::Delivered));
    assert_eq!(
        body,
        json!({
            "worktreePath": worktree_path, "threadId": "thread-7", "title": "Summary",
            "kind": "diff_hunk", "content": "Selected text", "filePath": "src/main.rs",
            "lineRange": "8-10", "branch": "feature/next", "untrustedExternal": false,
        })
    );
}

#[test]
fn posts_exact_pr_comment_fields_and_handles_ambiguous() {
    let mut draft = draft(DraftKind::PrComment {
        pr_number: 42,
        author: "reviewer".into(),
        file_path: None,
        line_range: None,
    });
    draft.thread_id = None;
    draft.untrusted_external = true;
    let worktree_path = draft.worktree_path.clone();
    let (result, body) = exchange(
        loopback(),
        "200 OK",
        "",
        r#"{"ok":true,"status":"ambiguous"}"#,
        draft,
    );
    assert_eq!(result, Ok(Delivery::Ambiguous));
    assert_eq!(
        body,
        json!({
            "worktreePath": worktree_path, "title": "Summary", "content": "Selected text",
            "kind": "pr_comment", "prNumber": 42, "author": "reviewer",
            "branch": "feature/next", "untrustedExternal": true,
        })
    );
}

#[test]
fn surfaces_http_errors_without_following_redirects() {
    let draft = draft(DraftKind::Commit {
        commit_sha: "abcdef".into(),
    });
    let other = loopback();
    let headers = format!(
        "Location: http://{}/elsewhere\r\n",
        other.local_addr().unwrap()
    );
    let (result, _) = exchange(
        loopback(),
        "307 Temporary Redirect",
        &headers,
        "",
        draft.clone(),
    );
    assert_eq!(result, Err("Hobotnica returned HTTP 307.".into()));
    other.set_nonblocking(true).unwrap();
    assert_eq!(
        other.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );

    let (result, _) = exchange(loopback(), "403 Forbidden", "", "forbidden", draft.clone());
    assert_eq!(result, Err("Hobotnica returned HTTP 403.".into()));
    let (result, _) = exchange(
        loopback(),
        "200 OK",
        "",
        r#"{"ok":false,"status":"delivered"}"#,
        draft,
    );
    assert_eq!(result, Err("Hobotnica rejected the draft.".into()));
}

#[gpui::test]
fn log_snippet_draft_marks_untrusted_external_and_keeps_branch_fallback(
    cx: &mut gpui::TestAppContext,
) {
    use gitcomet_extension_api::{ShellEvent, WindowExtension, fake_host::FakeWindowHost};

    let fake = FakeWindowHost::new(WindowId::from(9));
    let repository = fake.open_repository(std::env::temp_dir().join("log-snippet-worktree"));
    let window = fake.host();
    cx.update(|app| {
        crate::GitHubWindow.on_event(
            &ShellEvent::RepositoryHandoff(
                repository.clone(),
                RepositoryHandoff {
                    branch: Some("main".into()),
                    thread_id: Some("main-thread".into()),
                    ..Default::default()
                },
            ),
            &window,
            app,
        );
        let context = RepositoryViewContext {
            window: window.clone(),
            repository,
        };
        let fallback = build_log_snippet_draft(
            &context,
            "CI log".into(),
            "error: boom".into(),
            None,
            "deadbeef",
            app,
        );
        assert!(fallback.untrusted_external);
        assert_eq!(fallback.branch.as_deref(), Some("main"));

        let explicit = build_log_snippet_draft(
            &context,
            "CI log".into(),
            "error: boom".into(),
            Some("feature/ci"),
            "deadbeef",
            app,
        );
        assert!(explicit.untrusted_external);
        assert_eq!(explicit.branch.as_deref(), Some("feature/ci"));
        assert!(explicit.thread_id.is_none());
    });
}

#[gpui::test]
fn job_failure_draft_uses_run_metadata_and_only_a_matching_thread(cx: &mut gpui::TestAppContext) {
    use gitcomet_extension_api::fake_host::FakeWindowHost;

    let fake = FakeWindowHost::new(WindowId::from(10));
    let context = RepositoryViewContext {
        repository: fake.open_repository(std::env::temp_dir().join("failed-job-worktree")),
        window: fake.host(),
    };
    let repo = RepoRef::new("octo", "repo");
    let job: WorkflowJob = serde_json::from_value(json!({
        "id": 7, "run_id": 42, "name": "Linux", "status": "completed",
        "conclusion": "failure", "html_url": "https://other.example/job"
    }))
    .unwrap();
    let mut run: WorkflowRun = serde_json::from_value(json!({
        "id": 42, "name": "CI", "run_number": 8, "display_title": "Check changes",
        "event": "push", "workflow_id": 5, "path": ".github/workflows/ci.yml",
        "head_branch": "other", "head_sha": "deadbeef", "html_url": "",
        "created_at": "", "updated_at": ""
    }))
    .unwrap();
    cx.update(|app| {
        app.default_global::<Handoffs>().0.insert(
            context.repository.clone(),
            RepositoryHandoff {
                branch: Some("main".into()),
                thread_id: Some("main-thread".into()),
                hobotnica_state_dir: Some("/origin".into()),
                ..Default::default()
            },
        );
        let build = |run: &WorkflowRun| {
            JobFailure {
                repo: &repo,
                run,
                job: &job,
                attempt: 2,
                excerpt: "L2 broken",
            }
            .draft(&context, app)
        };
        let draft = build(&run);
        assert_eq!(draft.hobotnica_state_dir.as_deref(), Some("/origin"));
        let body: Value = serde_json::from_slice(&draft.body().unwrap()).unwrap();
        assert_eq!(body["kind"], "commit");
        assert_eq!(body["commitSha"], "deadbeef");
        assert_eq!(body["branch"], "other");
        assert_eq!(body["untrustedExternal"], true);
        assert!(body.get("threadId").is_none());
        assert_eq!(
            body["content"],
            "Repository: octo/repo\nWorkflow: CI #8 (attempt 2)\nJob: Linux\n\
             https://github.com/octo/repo/actions/runs/42/job/7\nBranch: other\nCommit: deadbeef\n\nL2 broken"
        );

        run.head_branch = Some("main".into());
        assert_eq!(build(&run).thread_id.as_deref(), Some("main-thread"));
        run.head_branch = None;
        let unknown = build(&run);
        assert!(unknown.thread_id.is_none() && unknown.branch.is_none());
    });
}
