//! GitHub Actions REST and GraphQL endpoints.

use crate::api::{ApiError, CheckSuite, Client, Nodes, RepoRef, Result};
use crate::git::{MAX_COMMIT_FILE_BYTES, validate_commit_file};
use gitcomet_core::fs_utils::ensure_private_dir;
use gitcomet_core::url_encoding::{encode_component, encode_path};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use ureq::Body;
use ureq::http::Response;
use url::{Host, Url, form_urlencoded};

pub use crate::git::file_at_commit;

const MAX_LOG_BYTES: u64 = 20 * 1024 * 1024;
const MAX_ARTIFACT_BYTES: u64 = 100 * 1024 * 1024;
const MAX_DOWNLOAD_REDIRECTS: usize = 3;
const ANNOTATIONS_PER_PAGE: usize = 50;
const MAX_ANNOTATION_PAGES: u32 = 5;
const MAX_ANNOTATION_TEXT_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Workflow {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub state: String,
    pub html_url: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WorkflowRunFilter {
    pub workflow_id: Option<u64>,
    pub branch: Option<String>,
    pub status: Option<String>,
    pub event: Option<String>,
    pub actor: Option<String>,
    pub head_sha: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct WorkflowRun {
    pub id: u64,
    #[serde(default)]
    pub name: Option<String>,
    pub display_title: String,
    pub run_number: u64,
    #[serde(default = "first_run_attempt")]
    pub run_attempt: u32,
    pub event: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub conclusion: Option<String>,
    pub workflow_id: u64,
    pub path: String,
    #[serde(default)]
    pub head_branch: Option<String>,
    pub head_sha: String,
    pub html_url: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub run_started_at: Option<String>,
    #[serde(default)]
    pub actor: Option<RunActor>,
    #[serde(default)]
    pub triggering_actor: Option<RunActor>,
    #[serde(default)]
    pub head_commit: Option<RunHeadCommit>,
    #[serde(default, deserialize_with = "null_or_default")]
    pub pull_requests: Vec<RunPullRef>,
}

fn first_run_attempt() -> u32 {
    1
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct RunActor {
    pub login: String,
    pub avatar_url: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct RunHeadCommit {
    pub id: String,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct RunPullRef {
    pub number: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct WorkflowRunsPage {
    pub total_count: u64,
    pub runs: Vec<WorkflowRun>,
    pub has_more: bool,
    pub next_page: u32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct WorkflowJob {
    pub id: u64,
    pub run_id: u64,
    #[serde(default)]
    pub run_attempt: Option<u32>,
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
    #[serde(default, deserialize_with = "null_or_default")]
    pub html_url: String,
    #[serde(default)]
    pub runner_name: Option<String>,
    #[serde(default)]
    pub runner_group_name: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub steps: Vec<WorkflowStep>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct WorkflowStep {
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    pub number: u64,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct WorkflowRunTiming {
    #[serde(default)]
    pub billable: BTreeMap<String, RunnerTiming>,
    #[serde(default)]
    pub run_duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct RunnerTiming {
    pub total_ms: u64,
    #[serde(default)]
    pub jobs: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct WorkflowArtifact {
    pub id: u64,
    pub name: String,
    pub size_in_bytes: u64,
    pub expired: bool,
    #[serde(default, deserialize_with = "null_or_default")]
    pub created_at: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    pub archive_download_url: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct JobAnnotation {
    pub path: String,
    pub start_line: u64,
    pub end_line: u64,
    #[serde(default, deserialize_with = "null_or_default")]
    pub annotation_level: String,
    #[serde(default, deserialize_with = "null_or_default")]
    pub message: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub raw_details: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobLogResult {
    /// The run cache, viewer and parser share one allocation.
    Available {
        text: Arc<str>,
        truncated: bool,
    },
    UnavailableWhileRunning,
    Expired,
}

fn null_or_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<T, D::Error> {
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

fn actions_path(repo: &RepoRef, suffix: &str) -> String {
    format!("/repos/{}/actions/{suffix}", repo.slug())
}

fn workflow_runs_path(repo: &RepoRef, filter: &WorkflowRunFilter, page: u32) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query
        .append_pair("per_page", "30")
        .append_pair("page", &page.to_string());
    for (key, value) in [
        ("branch", &filter.branch),
        ("status", &filter.status),
        ("event", &filter.event),
        ("actor", &filter.actor),
        ("head_sha", &filter.head_sha),
    ] {
        if let Some(value) = value {
            query.append_pair(key, value);
        }
    }
    let endpoint = match filter.workflow_id {
        Some(id) => format!("workflows/{id}/runs"),
        None => "runs".into(),
    };
    actions_path(repo, &format!("{endpoint}?{}", query.finish()))
}

fn redirect_url(repo: &RepoRef, location: Option<&str>) -> Result<Url> {
    location
        .filter(|location| {
            !location.contains('\\')
                && !location.chars().any(char::is_control)
                && location.split_once("://").is_some_and(|(scheme, rest)| {
                    scheme.eq_ignore_ascii_case("https")
                        && !rest.is_empty()
                        && !rest.starts_with(['/', '?', '#'])
                })
        })
        .and_then(|location| Url::parse(location).ok())
        .filter(|url| {
            url.scheme() == "https"
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && (!repo.is_cloud() || !url.host().is_some_and(is_local_download_host))
        })
        .ok_or_else(|| ApiError("GitHub returned an invalid download URL".into()))
}

fn is_local_download_host(host: Host<&str>) -> bool {
    fn local_v4(ip: Ipv4Addr) -> bool {
        ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
    }

    match host {
        Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            name == "localhost" || name.ends_with(".localhost")
        }
        Host::Ipv4(ip) => local_v4(ip),
        Host::Ipv6(ip) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_unspecified()
                || ip.to_ipv4_mapped().is_some_and(local_v4)
        }
    }
}

fn read_download(
    reader: impl Read,
    limit: u64,
    cancelled: impl Fn() -> bool,
) -> Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    let (_, truncated) = copy_download(reader, &mut bytes, limit, cancelled)?;
    Ok((bytes, truncated))
}

fn copy_download(
    reader: impl Read,
    mut writer: impl Write,
    limit: u64,
    cancelled: impl Fn() -> bool,
) -> Result<(u64, bool)> {
    // Probe one byte past the limit to distinguish an exact fit from truncation.
    let mut reader = reader.take(limit + 1);
    let mut buffer = [0; 16 * 1024];
    loop {
        if cancelled() {
            return Err(ApiError("GitHub request cancelled".into()));
        }
        let count = reader
            .read(&mut buffer)
            .map_err(|_| ApiError("Could not read the GitHub download".into()))?;
        if count == 0 {
            return Ok((limit + 1 - reader.limit(), false));
        }
        let truncated = reader.limit() == 0;
        writer
            .write_all(&buffer[..count - usize::from(truncated)])
            .map_err(artifact_save_error)?;
        if truncated {
            return Ok((limit, true));
        }
    }
}

fn artifact_save_error(error: io::Error) -> ApiError {
    ApiError(format!("Could not save the GitHub artifact: {error}"))
}

fn open_private_new(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

struct TempArtifact(PathBuf);

impl TempArtifact {
    fn create(dir: &Path) -> io::Result<(Self, File)> {
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

        ensure_private_dir(&Path::new(".").join(dir))?;
        loop {
            let counter = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".tmp-{}-{counter}", std::process::id()));
            match open_private_new(&path) {
                Ok(file) => return Ok((Self(path), file)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn persist(&self, dest: &Path) -> io::Result<()> {
        match fs::hard_link(&self.0, dest) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Err(error),
            // Filesystems without hard links report different errors across platforms.
            Err(_) => self.copy_new(dest),
        }
    }

    fn copy_new(&self, dest: &Path) -> io::Result<()> {
        // shortcut: the new ZIP is visible during the copy, use an atomic no-replace rename where available.
        let mut source = File::open(&self.0)?;
        let mut file = open_private_new(dest)?;
        let result = io::copy(&mut source, &mut file).and_then(|_| file.sync_all());
        drop(file);
        if result.is_err() {
            let _ = fs::remove_file(dest);
        }
        result
    }

    fn persist_in_dir(&self, dir: &Path, stem: &str) -> io::Result<PathBuf> {
        let mut number = 1_u64;
        loop {
            let path = dir.join(if number == 1 {
                format!("{stem}.zip")
            } else {
                format!("{stem} ({number}).zip")
            });
            match self.persist(&path) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => number += 1,
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for TempArtifact {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowBlob {
    text: Option<String>,
    is_binary: Option<bool>,
    is_truncated: Option<bool>,
    byte_size: Option<u64>,
}

impl WorkflowBlob {
    fn is_small_text(&self) -> bool {
        self.is_binary != Some(true)
            && self
                .byte_size
                .is_some_and(|bytes| bytes <= MAX_COMMIT_FILE_BYTES)
    }
}

impl Client {
    fn list_actions_pages<T, P: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path: &str,
        max_pages: u32,
        items: impl Fn(P) -> Vec<T>,
    ) -> Result<Vec<T>> {
        let mut all = Vec::new();
        for page in 1..=max_pages {
            let (response, has_more) =
                self.rest_get(repo, &format!("{path}?per_page=100&page={page}"))?;
            all.extend(items(response));
            if !has_more {
                break;
            }
        }
        Ok(all)
    }

    pub fn list_workflows(&self, repo: &RepoRef) -> Result<Vec<Workflow>> {
        #[derive(Deserialize)]
        struct Page {
            workflows: Vec<Workflow>,
        }

        self.list_actions_pages(repo, &actions_path(repo, "workflows"), 5, |page: Page| {
            page.workflows
        })
    }

    pub fn list_workflow_runs(
        &self,
        repo: &RepoRef,
        filter: &WorkflowRunFilter,
        page: u32,
    ) -> Result<WorkflowRunsPage> {
        #[derive(Deserialize)]
        struct Page {
            total_count: u64,
            workflow_runs: Vec<WorkflowRun>,
        }

        let page = page.max(1);
        let (result, has_more): (Page, _) =
            self.rest_get(repo, &workflow_runs_path(repo, filter, page))?;
        Ok(WorkflowRunsPage {
            total_count: result.total_count,
            runs: result.workflow_runs,
            has_more,
            next_page: page.saturating_add(1),
        })
    }

    pub fn workflow_run(&self, repo: &RepoRef, run_id: u64) -> Result<WorkflowRun> {
        self.rest_get(repo, &actions_path(repo, &format!("runs/{run_id}")))
            .map(|(run, _)| run)
    }

    pub fn workflow_run_jobs(
        &self,
        repo: &RepoRef,
        run_id: u64,
        attempt: Option<u32>,
    ) -> Result<Vec<WorkflowJob>> {
        #[derive(Deserialize)]
        struct Page {
            jobs: Vec<WorkflowJob>,
        }

        let suffix = match attempt {
            Some(attempt) => format!("runs/{run_id}/attempts/{attempt}/jobs"),
            None => format!("runs/{run_id}/jobs"),
        };
        self.list_actions_pages(repo, &actions_path(repo, &suffix), 10, |page: Page| {
            page.jobs
        })
    }

    /// Uses GitHub's legacy workflow run usage endpoint.
    pub fn workflow_run_timing(&self, repo: &RepoRef, run_id: u64) -> Result<WorkflowRunTiming> {
        self.rest_get(repo, &actions_path(repo, &format!("runs/{run_id}/timing")))
            .map(|(timing, _)| timing)
    }

    pub fn workflow_run_artifacts(
        &self,
        repo: &RepoRef,
        run_id: u64,
    ) -> Result<Vec<WorkflowArtifact>> {
        #[derive(Deserialize)]
        struct Page {
            artifacts: Vec<WorkflowArtifact>,
        }

        self.list_actions_pages(
            repo,
            &actions_path(repo, &format!("runs/{run_id}/artifacts")),
            u32::MAX,
            |page: Page| page.artifacts,
        )
    }

    pub fn job_annotations(&self, repo: &RepoRef, job_id: u64) -> Result<Vec<JobAnnotation>> {
        let path = format!("/repos/{}/check-runs/{job_id}/annotations", repo.slug());
        let mut annotations = Vec::new();
        let mut remaining = MAX_ANNOTATION_TEXT_BYTES;
        for page in 1..=MAX_ANNOTATION_PAGES {
            let (items, has_more): (Vec<JobAnnotation>, _) = self.rest_get(
                repo,
                &format!("{path}?per_page={ANNOTATIONS_PER_PAGE}&page={page}"),
            )?;
            for item in items.into_iter().take(ANNOTATIONS_PER_PAGE) {
                let len = item.path.len()
                    + item.message.len()
                    + item.title.as_ref().map_or(0, String::len)
                    + item.raw_details.as_ref().map_or(0, String::len);
                let Some(bytes) = remaining.checked_sub(len) else {
                    return Ok(annotations);
                };
                remaining = bytes;
                annotations.push(item);
            }
            if !has_more || remaining == 0 {
                break;
            }
        }
        Ok(annotations)
    }

    fn follow_download_redirects(
        &self,
        repo: &RepoRef,
        mut response: Response<Body>,
    ) -> Result<Response<Body>> {
        let agent = self.download_agent();
        let mut hops = 0;
        while matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hops == MAX_DOWNLOAD_REDIRECTS {
                return Err(ApiError(
                    "GitHub download exceeded the redirect limit".into(),
                ));
            }
            let url = redirect_url(
                repo,
                response
                    .headers()
                    .get("location")
                    .and_then(|header| header.to_str().ok()),
            )?;
            if self.cancelled() {
                return Err(ApiError("GitHub request cancelled".into()));
            }
            // Never send GitHub credentials to a signed URL or include it in an error.
            response = agent
                .get(url.as_str())
                .call()
                .map_err(|_| ApiError("Could not reach the GitHub download".into()))?;
            hops += 1;
        }
        Ok(response)
    }

    pub fn job_logs(&self, repo: &RepoRef, job_id: u64) -> Result<JobLogResult> {
        let response =
            self.rest_download(repo, &actions_path(repo, &format!("jobs/{job_id}/logs")))?;
        match response.status().as_u16() {
            404 => return Ok(JobLogResult::UnavailableWhileRunning),
            410 => return Ok(JobLogResult::Expired),
            _ => {}
        }
        let response = self.follow_download_redirects(repo, response)?;
        let body = match response.status().as_u16() {
            200 => response.into_body(),
            404 | 410 => return Ok(JobLogResult::Expired),
            status => return Err(ApiError(format!("GitHub download failed ({status})"))),
        };
        let (bytes, truncated) =
            read_download(body.into_reader(), MAX_LOG_BYTES, || self.cancelled())?;
        let text = String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
        Ok(JobLogResult::Available {
            text: text.into(),
            truncated,
        })
    }

    pub fn download_artifact_zip(
        &self,
        repo: &RepoRef,
        artifact_id: u64,
        dest_path: &Path,
    ) -> Result<u64> {
        let dest_path = Path::new(".").join(dest_path);
        let dir = dest_path
            .parent()
            .ok_or_else(|| ApiError("Invalid artifact destination".into()))?;
        let (temp, bytes) = self.stream_artifact(repo, artifact_id, dir)?;
        temp.persist(&dest_path).map_err(artifact_save_error)?;
        Ok(bytes)
    }

    pub fn download_artifact_zip_in_dir(
        &self,
        repo: &RepoRef,
        artifact_id: u64,
        dir: &Path,
        stem: &str,
    ) -> Result<(PathBuf, u64)> {
        if matches!(stem, "" | "." | "..")
            || stem.contains(['/', '\\', ':'])
            || stem.chars().any(char::is_control)
        {
            return Err(ApiError("Invalid artifact filename".into()));
        }
        let (temp, bytes) = self.stream_artifact(repo, artifact_id, dir)?;
        let path = temp
            .persist_in_dir(dir, stem)
            .map_err(artifact_save_error)?;
        Ok((path, bytes))
    }

    fn stream_artifact(
        &self,
        repo: &RepoRef,
        artifact_id: u64,
        dir: &Path,
    ) -> Result<(TempArtifact, u64)> {
        let response = self.rest_download(
            repo,
            &actions_path(repo, &format!("artifacts/{artifact_id}/zip")),
        )?;
        let response = self.follow_download_redirects(repo, response)?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(ApiError(format!("GitHub download failed ({status})")));
        }
        let (temp, mut file) = TempArtifact::create(dir).map_err(artifact_save_error)?;
        let (bytes, truncated) = copy_download(
            response.into_body().into_reader(),
            &mut file,
            MAX_ARTIFACT_BYTES,
            || self.cancelled(),
        )?;
        if truncated {
            return Err(ApiError(
                "GitHub artifact exceeds the 100 MiB download limit".into(),
            ));
        }
        file.sync_all().map_err(artifact_save_error)?;
        drop(file);
        Ok((temp, bytes))
    }

    pub fn workflow_file_at_sha(
        &self,
        repo: &RepoRef,
        path: &str,
        sha: &str,
    ) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Repository {
            object: Option<WorkflowBlob>,
        }

        #[derive(Deserialize)]
        struct Data {
            repository: Option<Repository>,
        }

        validate_commit_file(sha, path).map_err(ApiError)?;
        let result: Data = self.query(
            repo,
            "query($owner: String!, $name: String!, $expr: String!) {
                repository(owner: $owner, name: $name) {
                    object(expression: $expr) { ... on Blob { text isBinary byteSize isTruncated } }
                }
            }",
            json!({ "owner": repo.owner, "name": repo.name, "expr": format!("{sha}:{path}") }),
        )?;
        let Some(blob) = result
            .repository
            .and_then(|repo| repo.object)
            .filter(WorkflowBlob::is_small_text)
        else {
            return Ok(None);
        };
        if blob.is_truncated == Some(true) {
            let endpoint = format!(
                "/repos/{}/contents/{}?ref={}",
                repo.slug(),
                encode_path(path.as_bytes()),
                encode_component(sha)
            );
            let body = self.rest_raw(repo, &endpoint)?;
            let (bytes, truncated) =
                read_download(body.into_reader(), MAX_COMMIT_FILE_BYTES, || {
                    self.cancelled()
                })?;
            return Ok(if truncated {
                None
            } else {
                String::from_utf8(bytes).ok()
            });
        }
        Ok(blob
            .text
            .filter(|text| text.len() as u64 <= MAX_COMMIT_FILE_BYTES))
    }

    pub fn commit_workflow_run_ids(&self, repo: &RepoRef, oid: &str) -> Result<Vec<u64>> {
        #[derive(Deserialize)]
        struct Commit {
            #[serde(rename = "checkSuites")]
            check_suites: Option<Nodes<CheckSuite>>,
        }

        #[derive(Deserialize)]
        struct Repository {
            object: Option<Commit>,
        }

        #[derive(Deserialize)]
        struct Data {
            repository: Option<Repository>,
        }

        let result: Data = self.query(
            repo,
            "query($owner: String!, $name: String!, $oid: GitObjectID!) {
                repository(owner: $owner, name: $name) {
                    object(oid: $oid) { ... on Commit {
                        checkSuites(first: 30) { nodes { workflowRun { databaseId resourcePath } } }
                    } }
                }
            }",
            json!({ "owner": repo.owner, "name": repo.name, "oid": oid }),
        )?;
        let Some(suites) = result
            .repository
            .and_then(|repo| repo.object)
            .and_then(|commit| commit.check_suites)
        else {
            return Ok(Vec::new());
        };
        let mut seen = HashSet::new();
        Ok(suites
            .nodes
            .iter()
            .flatten()
            .filter_map(CheckSuite::workflow_run_id)
            .filter(|id| seen.insert(*id))
            .collect())
    }

    pub fn resolve_commit_sha(&self, repo: &RepoRef, git_ref: &str) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
        }

        if matches!(git_ref, "" | "." | "..") {
            return Ok(None);
        }
        let path = format!(
            "/repos/{}/commits/{}",
            repo.slug(),
            encode_component(git_ref)
        );
        self.rest_commit(repo, &path)
            .map(|commit: Option<Commit>| commit.map(|commit| commit.sha))
    }

    pub fn rerun_workflow(&self, repo: &RepoRef, run_id: u64) -> Result<()> {
        self.post_actions_mutation(
            repo,
            &actions_path(repo, &format!("runs/{run_id}/rerun")),
            json!({}),
        )
    }

    pub fn rerun_job(&self, repo: &RepoRef, job_id: u64) -> Result<()> {
        self.post_actions_mutation(
            repo,
            &actions_path(repo, &format!("jobs/{job_id}/rerun")),
            json!({}),
        )
    }

    pub fn cancel_workflow_run(&self, repo: &RepoRef, run_id: u64) -> Result<()> {
        self.post_actions_mutation(
            repo,
            &actions_path(repo, &format!("runs/{run_id}/cancel")),
            json!({}),
        )
    }

    pub fn approve_workflow_run(&self, repo: &RepoRef, run_id: u64) -> Result<()> {
        self.post_actions_mutation(
            repo,
            &actions_path(repo, &format!("runs/{run_id}/approve")),
            json!({}),
        )
    }

    pub fn dispatch_workflow(
        &self,
        repo: &RepoRef,
        workflow_id: &str,
        git_ref: &str,
        inputs: &Map<String, Value>,
    ) -> Result<()> {
        self.dispatch_workflow_with_details(repo, workflow_id, git_ref, inputs)
            .map(|_| ())
    }

    pub fn dispatch_workflow_with_details(
        &self,
        repo: &RepoRef,
        workflow_id: &str,
        git_ref: &str,
        inputs: &Map<String, Value>,
    ) -> Result<Option<u64>> {
        #[derive(Deserialize)]
        struct RunDetails {
            workflow_run_id: u64,
        }

        if matches!(workflow_id, "" | "." | "..") {
            return Err(ApiError("Invalid GitHub workflow ID".into()));
        }
        let path = actions_path(
            repo,
            &format!("workflows/{}/dispatches", encode_component(workflow_id)),
        );
        let mut body = json!({ "ref": git_ref, "return_run_details": true });
        if !inputs.is_empty() {
            body["inputs"] = json!(inputs);
        }
        let (bytes, status) = self.post_actions_response(repo, &path, body)?;
        if status == 204 || bytes.is_empty() {
            return Ok(None);
        }
        if status != 200 {
            return Err(ApiError(format!(
                "Unexpected GitHub dispatch response ({status})"
            )));
        }
        let details: RunDetails = serde_json::from_slice(&bytes)
            .map_err(|error| ApiError(format!("Unexpected GitHub dispatch response: {error}")))?;
        Ok(Some(details.workflow_run_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::SecretToken;
    use std::time::Duration;
    use ureq::SendBody;
    use ureq::http::Request;
    use ureq::middleware::MiddlewareNext;

    fn mock_client(
        respond: impl Fn(Request<SendBody<'_>>) -> Response<Body> + Send + Sync + 'static,
    ) -> Client {
        let agent = ureq::Agent::config_builder()
            .middleware(
                move |request: Request<SendBody<'_>>, _: MiddlewareNext<'_>| Ok(respond(request)),
            )
            .build()
            .into();
        Client::new(SecretToken::new("test-token".into())).with_test_agent(agent)
    }

    fn response(status: u16, bytes: impl Into<Vec<u8>>) -> Response<Body> {
        Response::builder()
            .status(status)
            .body(Body::builder().data(bytes))
            .unwrap()
    }

    fn redirect(location: &str) -> Response<Body> {
        Response::builder()
            .status(302)
            .header("location", location)
            .body(Body::builder().data(""))
            .unwrap()
    }

    #[test]
    fn signed_download_agent_uses_phase_timeouts_and_no_automatic_redirects() {
        let client = Client::new(SecretToken::new("test-token".into()));
        let agent = client.download_agent();
        let config = agent.config();
        assert!(config.https_only());
        assert_eq!(config.max_redirects(), 0);
        let timeouts = config.timeouts();
        assert_eq!(timeouts.global, None);
        assert_eq!(timeouts.connect, Some(Duration::from_secs(10)));
        assert_eq!(timeouts.recv_response, Some(Duration::from_secs(30)));
        assert_eq!(timeouts.recv_body, Some(Duration::from_secs(300)));
    }

    #[test]
    fn decodes_workflow_and_populated_run() {
        let workflow: Workflow = serde_json::from_value(json!({
            "id": 7, "name": "CI", "path": ".github/workflows/ci.yml",
            "state": "active", "html_url": "https://github.com/octo/repo/actions/workflows/ci.yml"
        }))
        .unwrap();
        let run: WorkflowRun = serde_json::from_value(json!({
            "id": 42, "name": "CI", "display_title": "Fix tests", "run_number": 12,
            "run_attempt": 2, "event": "pull_request", "status": "completed",
            "conclusion": "success", "workflow_id": 7, "path": workflow.path,
            "head_branch": "feature/topic", "head_sha": "abc123",
            "html_url": "https://github.com/octo/repo/actions/runs/42",
            "created_at": "2026-11-28T09:00:00Z", "updated_at": "2026-11-28T09:02:00Z",
            "run_started_at": "2026-11-28T09:01:00Z",
            "actor": { "login": "octocat", "avatar_url": "https://avatars.githubusercontent.com/u/1" },
            "triggering_actor": { "login": "hubot", "avatar_url": "https://avatars.githubusercontent.com/u/2" },
            "head_commit": { "id": "abc123", "message": "Fix tests" },
            "pull_requests": [{ "number": 19, "id": 81 }]
        })).unwrap();
        assert_eq!(workflow.id, run.workflow_id);
        assert_eq!(workflow.path, run.path);
        assert_eq!(run.display_title, "Fix tests");
        assert_eq!(run.run_attempt, 2);
        assert_eq!(run.conclusion.as_deref(), Some("success"));
        assert_eq!(run.actor.unwrap().login, "octocat");
        assert_eq!(run.triggering_actor.unwrap().login, "hubot");
        assert_eq!(run.head_commit.unwrap().message, "Fix tests");
        assert_eq!(run.pull_requests, [RunPullRef { number: 19 }]);
    }

    #[test]
    fn decodes_run_with_missing_and_null_fields() {
        let run: WorkflowRun = serde_json::from_value(json!({
            "id": 42, "display_title": "CI", "run_number": 12, "event": "schedule",
            "workflow_id": 7, "path": ".github/workflows/ci.yml", "head_sha": "abc123",
            "html_url": "https://github.com/octo/repo/actions/runs/42",
            "created_at": "2026-11-28T09:00:00Z", "updated_at": "2026-11-28T09:00:00Z",
            "name": null, "head_branch": null, "head_commit": null, "pull_requests": null
        }))
        .unwrap();
        assert_eq!(run.run_attempt, 1);
        assert_eq!(run.name, None);
        assert_eq!(run.status, None);
        assert_eq!(run.head_branch, None);
        assert_eq!(run.head_commit, None);
        assert_eq!(run.actor, None);
        assert!(run.pull_requests.is_empty());
    }

    #[test]
    fn decodes_jobs_and_steps_at_different_statuses() {
        let jobs: Vec<WorkflowJob> = serde_json::from_value(json!([{
            "id": 113, "run_id": 42, "run_attempt": 2, "name": "Test (Linux)",
            "status": "in_progress", "conclusion": null, "created_at": "2026-11-28T09:00:00Z",
            "started_at": "2026-11-28T09:00:00Z", "completed_at": null,
            "html_url": "https://github.com/octo/repo/actions/runs/42/job/113",
            "runner_name": "runner-01", "runner_group_name": "Default",
            "labels": ["self-hosted", "linux"],
            "steps": [
                { "name": "Checkout", "number": 1, "status": "completed", "conclusion": "success",
                  "started_at": "2026-11-28T09:00:00Z", "completed_at": "2026-11-28T09:00:05Z" },
                { "name": "Test", "number": 2, "status": "in_progress", "conclusion": null },
                { "name": "Clean up", "number": 9, "status": "queued" }
            ]
        }, {
            "id": 114, "run_id": 42, "name": "Lint", "status": "queued", "html_url": null,
            "runner_name": null, "runner_group_name": null
        }]))
        .unwrap();
        assert_eq!(jobs[0].run_attempt, Some(2));
        assert_eq!(jobs[0].runner_group_name.as_deref(), Some("Default"));
        assert_eq!(jobs[0].labels, ["self-hosted", "linux"]);
        assert_eq!(jobs[0].steps[0].conclusion.as_deref(), Some("success"));
        assert!(jobs[0].steps[0].completed_at.is_some());
        assert_eq!(jobs[0].steps[1].conclusion, None);
        assert_eq!(jobs[0].steps[2].number, 9);
        assert_eq!(jobs[0].completed_at, None);
        assert_eq!(jobs[1].run_attempt, None);
        assert_eq!(jobs[1].runner_name, None);
        assert!(jobs[1].html_url.is_empty());
        assert!(jobs[1].steps.is_empty());
    }

    #[test]
    fn decodes_timing_by_runner() {
        let timing: WorkflowRunTiming = serde_json::from_value(json!({
            "billable": {
                "UBUNTU": { "total_ms": 180000, "jobs": 1,
                            "job_runs": [{ "job_id": 113, "duration_ms": 180000 }] },
                "MACOS": { "total_ms": 240000 }
            },
            "run_duration_ms": 220000
        }))
        .unwrap();
        assert_eq!(timing.run_duration_ms, Some(220000));
        assert_eq!(
            timing.billable["UBUNTU"],
            RunnerTiming {
                total_ms: 180000,
                jobs: Some(1)
            }
        );
        assert_eq!(timing.billable["MACOS"].jobs, None);
        let empty: WorkflowRunTiming = serde_json::from_value(json!({})).unwrap();
        assert_eq!(empty.run_duration_ms, None);
        assert!(empty.billable.is_empty());
    }

    #[test]
    fn decodes_artifact_and_annotation_with_nullable_fields() {
        let artifact: WorkflowArtifact = serde_json::from_value(json!({
            "id": 9, "name": "build.zip", "size_in_bytes": 1024, "expired": true,
            "created_at": null, "expires_at": null,
            "archive_download_url": "https://api.github.com/repos/octo/repo/actions/artifacts/9/zip"
        }))
        .unwrap();
        assert_eq!(artifact.size_in_bytes, 1024);
        assert!(artifact.expired);
        assert!(artifact.created_at.is_empty());
        assert_eq!(artifact.expires_at, None);

        let annotations: Vec<JobAnnotation> = serde_json::from_value(json!([{
            "path": "src/main.rs", "start_line": 3, "end_line": 5,
            "annotation_level": "warning", "message": "Unused import", "title": null,
            "raw_details": "unused_imports"
        }, {
            "path": "src/lib.rs", "start_line": 8, "end_line": 8,
            "annotation_level": null, "message": null
        }]))
        .unwrap();
        assert_eq!((annotations[0].start_line, annotations[0].end_line), (3, 5));
        assert_eq!(annotations[0].annotation_level, "warning");
        assert_eq!(annotations[0].title, None);
        assert_eq!(
            annotations[0].raw_details.as_deref(),
            Some("unused_imports")
        );
        assert!(annotations[1].annotation_level.is_empty());
        assert!(annotations[1].message.is_empty());
    }

    #[test]
    fn encodes_workflow_run_query_filters() {
        let repo = RepoRef::new("octo", "repo");
        let filter = WorkflowRunFilter {
            workflow_id: Some(7),
            branch: Some("feature/build + test".into()),
            status: Some("in_progress".into()),
            event: Some("pull_request".into()),
            actor: Some("bot&ops=é".into()),
            head_sha: Some("abc123".into()),
        };
        assert_eq!(
            workflow_runs_path(&repo, &filter, 3),
            "/repos/octo/repo/actions/workflows/7/runs?per_page=30&page=3&branch=feature%2Fbuild+%2B+test&status=in_progress&event=pull_request&actor=bot%26ops%3D%C3%A9&head_sha=abc123"
        );
        assert_eq!(
            workflow_runs_path(&repo, &WorkflowRunFilter::default(), 1),
            "/repos/octo/repo/actions/runs?per_page=30&page=1"
        );
    }

    #[test]
    fn only_accepts_absolute_https_redirects_with_a_host() {
        let repo = RepoRef::new("octo", "repo");
        let valid = "https://pipelines.actions.githubusercontent.com/file?signature=a%2Bb%2F%3D";
        assert_eq!(redirect_url(&repo, Some(valid)).unwrap().as_str(), valid);
        for invalid in [
            "http://logs.example.com/file",
            "https://",
            "https:///file",
            "https://?foo",
            "https:example.com",
            "https://\\example.com",
            "https://a\tb.example.com",
            "//logs.example.com/file",
            "/file",
            "https://user:password@example.com/file",
        ] {
            assert!(redirect_url(&repo, Some(invalid)).is_err(), "{invalid:?}");
        }
        assert!(redirect_url(&repo, None).is_err());
    }

    #[test]
    fn cloud_redirects_refuse_local_destinations() {
        let repo = RepoRef::new("octo", "repo");
        let enterprise_cloud = RepoRef {
            host: "tenant.ghe.com".into(),
            ..repo.clone()
        };
        let enterprise_server = RepoRef {
            host: "git.example.com".into(),
            ..repo.clone()
        };
        for host in [
            "localhost",
            "cache.LocalHost.",
            "127.0.0.1",
            "127.8.3.5",
            "127.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "[::]",
            "[::1]",
            "[fc00::1]",
            "[fe80::1]",
            "[::ffff:127.0.0.1]",
            "[::ffff:192.168.0.1]",
        ] {
            let url = format!("https://{host}/file");
            assert!(redirect_url(&repo, Some(&url)).is_err(), "{url}");
            assert!(
                redirect_url(&enterprise_cloud, Some(&url)).is_err(),
                "{url}"
            );
            assert!(
                redirect_url(&enterprise_server, Some(&url)).is_ok(),
                "{url}"
            );
        }
        assert!(redirect_url(&enterprise_server, Some("http://10.0.0.1/file")).is_err());
    }

    #[test]
    fn job_logs_validate_each_redirect_and_interpret_signed_blob_expiration() {
        let repo = RepoRef::new("octo", "repo");
        for status in [404, 410] {
            let client = mock_client(move |request| match request.uri().path() {
                "/repos/octo/repo/actions/jobs/4/logs" => {
                    assert!(request.headers().contains_key("authorization"));
                    redirect("https://pipelines.actions.githubusercontent.com/step-1")
                }
                "/step-1" => {
                    assert!(!request.headers().contains_key("authorization"));
                    redirect("https://storage.example.com/step-2")
                }
                "/step-2" => {
                    assert!(!request.headers().contains_key("authorization"));
                    redirect("https://storage.example.com/step-3")
                }
                "/step-3" => {
                    assert!(!request.headers().contains_key("authorization"));
                    response(status, "")
                }
                path => panic!("unexpected request to {path}"),
            });
            assert_eq!(client.job_logs(&repo, 4).unwrap(), JobLogResult::Expired);
        }
        let client = mock_client(|_| response(404, ""));
        assert_eq!(
            client.job_logs(&repo, 4).unwrap(),
            JobLogResult::UnavailableWhileRunning
        );
        let client = mock_client(|request| match request.uri().path() {
            "/repos/octo/repo/actions/jobs/4/logs" => redirect("https://storage.example.com/first"),
            "/first" => redirect("https://127.0.0.1/file?signature=secret"),
            path => panic!("unexpected request to {path}"),
        });
        assert_eq!(
            client.job_logs(&repo, 4).unwrap_err().0,
            "GitHub returned an invalid download URL"
        );

        let client = mock_client(|request| match request.uri().path() {
            "/repos/octo/repo/actions/jobs/4/logs" => redirect("https://storage.example.com/first"),
            "/first" => redirect("https://storage.example.com/second"),
            "/second" => redirect("https://storage.example.com/third"),
            "/third" => redirect("https://storage.example.com/fourth"),
            path => panic!("unexpected request to {path}"),
        });
        assert_eq!(
            client.job_logs(&repo, 4).unwrap_err().0,
            "GitHub download exceeded the redirect limit"
        );
    }

    #[test]
    fn download_reads_only_one_probe_byte_beyond_limit_and_observes_cancellation() {
        let mut source = &b"abcdef"[..];
        assert_eq!(
            read_download(&mut source, 3, || false).unwrap(),
            (b"abc".to_vec(), true)
        );
        assert_eq!(source, b"ef");
        assert_eq!(
            read_download(&b"abc"[..], 3, || false).unwrap(),
            (b"abc".to_vec(), false)
        );
        assert!(read_download(&mut source, 3, || true).is_err());
        assert_eq!(source, b"ef");
    }

    #[test]
    fn graphql_blob_returns_only_text_within_the_size_limit() {
        let blob = |value| {
            let client = mock_client(move |request| {
                assert_eq!(request.uri().path(), "/graphql");
                response(
                    200,
                    json!({"data": {"repository": {"object": value}}}).to_string(),
                )
            });
            client
                .workflow_file_at_sha(
                    &RepoRef::new("octo", "repo"),
                    ".github/workflows/ci..nightly.yml",
                    &"1".repeat(40),
                )
                .unwrap()
        };
        assert_eq!(
            blob(json!({ "text": "name: CI", "isBinary": false, "byteSize": 8 })).as_deref(),
            Some("name: CI")
        );
        assert_eq!(blob(json!({})), None);
        assert_eq!(
            blob(json!({ "text": null, "isBinary": false, "byteSize": 1 })),
            None
        );
        assert_eq!(
            blob(json!({ "text": "x", "isBinary": true, "byteSize": 1 })),
            None
        );
        assert_eq!(
            blob(
                json!({ "text": "x", "isBinary": false, "byteSize": MAX_COMMIT_FILE_BYTES + 1, "isTruncated": true })
            ),
            None
        );
    }

    #[test]
    fn truncated_workflow_blob_uses_bounded_raw_contents_at_the_same_commit() {
        let repo = RepoRef::new("octo", "repo");
        let sha = "1".repeat(40);
        let path = ".github/workflows/CI #1..nightly.yml";
        let full = b"name: CI\n";
        for (raw, expected) in [
            (full.to_vec(), Some("name: CI\n")),
            (vec![0xff], None),
            (vec![b'x'; MAX_COMMIT_FILE_BYTES as usize + 1], None),
        ] {
            let endpoint = format!(
                "/repos/octo/repo/contents/.github/workflows/CI%20%231..nightly.yml?ref={sha}"
            );
            let client = mock_client(move |request| {
                if request.uri().path() == "/graphql" {
                    return response(
                        200,
                        r#"{"data":{"repository":{"object":{"text":"name:","isBinary":false,"byteSize":9,"isTruncated":true}}}}"#,
                    );
                }
                assert_eq!(request.uri().path_and_query().unwrap().as_str(), endpoint);
                assert_eq!(request.headers().get_all("accept").iter().count(), 1);
                assert_eq!(
                    request.headers()["accept"],
                    "application/vnd.github.raw+json"
                );
                response(200, raw.clone())
            });
            assert_eq!(
                client
                    .workflow_file_at_sha(&repo, path, &sha)
                    .unwrap()
                    .as_deref(),
                expected
            );
        }
    }

    #[test]
    fn workflow_file_at_sha_rejects_invalid_tree_expressions_before_the_request() {
        let repo = RepoRef::new("octo", "repo");
        let client = mock_client(|_| panic!("invalid path or SHA reached the API"));
        let sha = "bd1152a1227de51436f3c34463e032ab2474bc9d";
        for path in [
            "",
            "../secret",
            "dir/../ci.yml",
            "/abs",
            "dir/./ci.yml",
            "dir\\ci.yml",
            "ci\n.yml",
            "ci\0.yml",
            "a\u{0085}b",
        ] {
            assert_eq!(
                client.workflow_file_at_sha(&repo, path, sha).unwrap_err().0,
                format!("Invalid Git file path: {path:?}")
            );
        }
        for invalid in [
            "HEAD",
            "--help",
            "abc",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            assert_eq!(
                client
                    .workflow_file_at_sha(&repo, ".github/workflows/ci.yml", invalid)
                    .unwrap_err()
                    .0,
                "Invalid Git commit ID"
            );
        }
    }

    #[test]
    fn artifact_download_reserves_names_without_clobbering_existing_files() {
        let repo = RepoRef::new("octo", "repo");
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("artifact.zip");
        fs::write(&original, b"keep me").unwrap();
        let client = mock_client(|request| {
            assert_eq!(
                request.uri().path(),
                "/repos/octo/repo/actions/artifacts/1/zip"
            );
            response(200, "zip bytes")
        });
        for suffix in ["artifact (2).zip", "artifact (3).zip"] {
            let (path, bytes) = client
                .download_artifact_zip_in_dir(&repo, 1, dir.path(), "artifact")
                .unwrap();
            assert_eq!(path, dir.path().join(suffix));
            assert_eq!(bytes, 9);
            assert_eq!(fs::read(&path).unwrap(), b"zip bytes");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
            }
        }
        assert!(client.download_artifact_zip(&repo, 1, &original).is_err());
        assert_eq!(fs::read(&original).unwrap(), b"keep me");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn artifact_copy_fallback_also_reserves_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let (temp, mut file) = TempArtifact::create(dir.path()).unwrap();
        file.write_all(b"zip bytes").unwrap();
        drop(file);
        let dest = dir.path().join("artifact.zip");
        fs::write(&dest, b"keep me").unwrap();
        assert_eq!(
            temp.copy_new(&dest).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&dest).unwrap(), b"keep me");
        fs::remove_file(&dest).unwrap();
        temp.copy_new(&dest).unwrap();
        drop(temp);
        assert_eq!(fs::read(&dest).unwrap(), b"zip bytes");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn oversized_artifact_removes_the_temporary_file() {
        let repo = RepoRef::new("octo", "repo");
        let dir = tempfile::tempdir().unwrap();
        let client = mock_client(|_| {
            Response::new(Body::builder().reader(io::repeat(0).take(MAX_ARTIFACT_BYTES + 1)))
        });
        assert_eq!(
            client
                .download_artifact_zip_in_dir(&repo, 1, dir.path(), "artifact")
                .unwrap_err()
                .0,
            "GitHub artifact exceeds the 100 MiB download limit"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn job_annotations_stop_after_five_pages_of_fifty() {
        let repo = RepoRef::new("octo", "repo");
        let calls = AtomicU64::new(0);
        let client = mock_client(move |request| {
            let page = calls.fetch_add(1, Ordering::Relaxed) + 1;
            assert!(page <= 5);
            assert_eq!(
                request.uri().path(),
                "/repos/octo/repo/check-runs/4/annotations"
            );
            assert_eq!(
                request.uri().query().unwrap(),
                format!("per_page=50&page={page}")
            );
            let row = json!({"path":"a.rs", "start_line":1, "end_line":1});
            Response::builder()
                .header("link", "<https://api.github.com/next>; rel=\"next\"")
                .body(Body::builder().data(json!(vec![row; 51]).to_string()))
                .unwrap()
        });
        assert_eq!(client.job_annotations(&repo, 4).unwrap().len(), 250);
    }

    #[test]
    fn job_annotations_stop_before_exceeding_the_text_budget() {
        let repo = RepoRef::new("octo", "repo");
        let client = mock_client(|request| {
            assert_eq!(request.uri().query(), Some("per_page=50&page=1"));
            let row = json!({"path":"a", "start_line":1, "end_line":1, "title":"b", "message":"c", "raw_details":"x".repeat(512 * 1024 - 4)});
            response(200, json!([row.clone(), row]).to_string())
        });
        assert_eq!(client.job_annotations(&repo, 4).unwrap().len(), 1);
    }

    #[test]
    fn workflow_dispatch_reads_optional_run_details() {
        let repo = RepoRef::new("octo", "repo");
        for (status, bytes, expected) in [
            (200, r#"{"workflow_run_id":42}"#, Some(42)),
            (204, "", None),
            (200, "", None),
        ] {
            let client = mock_client(move |request| {
                assert_eq!(request.method(), "POST");
                assert_eq!(
                    request.uri().path(),
                    "/repos/octo/repo/actions/workflows/CI%201.yml/dispatches"
                );
                response(status, bytes)
            });
            assert_eq!(
                client
                    .dispatch_workflow_with_details(&repo, "CI 1.yml", "main", &Map::new())
                    .unwrap(),
                expected
            );
            client
                .dispatch_workflow(&repo, "CI 1.yml", "main", &Map::new())
                .unwrap();
        }
    }

    #[test]
    fn commit_workflow_runs_deduplicate_ids_in_order_and_use_resource_paths() {
        let repo = RepoRef::new("octo", "repo");
        let client = mock_client(|request| {
            assert_eq!(request.uri().path(), "/graphql");
            response(
                200,
                r#"{"data":{"repository":{"object":{"checkSuites":{"nodes":[
                {"workflowRun":{"databaseId":42}}, null, {"workflowRun":null},
                {"workflowRun":{"databaseId":null,"resourcePath":"/octo/repo/actions/runs/9876543210/attempts/2"}},
                {"workflowRun":{"databaseId":42}},
                {"workflowRun":{"databaseId":9876543210}},
                {"workflowRun":{"resourcePath":"/octo/repo/actions/runs/invalid"}},
                {"workflowRun":{"databaseId":7}}
            ]}}}}}"#,
            )
        });
        assert_eq!(
            client
                .commit_workflow_run_ids(&repo, &"1".repeat(40))
                .unwrap(),
            [42, 9_876_543_210, 7]
        );
    }

    #[test]
    fn resolves_commit_refs_and_treats_missing_or_invalid_refs_as_absent() {
        let repo = RepoRef::new("octo", "repo");
        for (status, expected) in [(200, Some("abc123")), (404, None), (422, None)] {
            let client = mock_client(move |request| {
                assert_eq!(request.method(), "GET");
                assert_eq!(
                    request.uri().path(),
                    "/repos/octo/repo/commits/feature%2Fbuild"
                );
                response(status, r#"{"sha":"abc123"}"#)
            });
            assert_eq!(
                client
                    .resolve_commit_sha(&repo, "feature/build")
                    .unwrap()
                    .as_deref(),
                expected
            );
        }
    }

    #[test]
    fn workflow_approval_posts_to_the_run() {
        let repo = RepoRef::new("octo", "repo");
        let client = mock_client(|request| {
            assert_eq!(request.method(), "POST");
            assert_eq!(
                request.uri().path(),
                "/repos/octo/repo/actions/runs/4/approve"
            );
            response(201, "")
        });
        client.approve_workflow_run(&repo, 4).unwrap();
    }
}
