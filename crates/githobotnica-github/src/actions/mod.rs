//! GitHub Actions workflows, runs, DAG flow layout, jobs, and logs.

pub mod api;
pub mod dispatch;
pub mod flow_canvas;
pub mod log_view;
pub mod logs;
pub mod run_detail;
pub mod style;
pub mod view;
pub mod workflow_graph;

/// A deep-link target inside the Actions view: either a specific workflow run
/// (optionally jumping directly to a job), or workflow runs for a commit SHA.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenActions {
    Run {
        remote: Option<String>,
        run_id: u64,
        job_id: Option<u64>,
    },
    Commit {
        remote: Option<String>,
        head_sha: String,
    },
}
