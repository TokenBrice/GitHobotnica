//! GitHub's GraphQL and REST APIs over a blocking client. Every call blocks,
//! so views run them on dedicated I/O workers.

use crate::auth::SecretToken;
use lru::LruCache;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ureq::Body;
use ureq::http::Response;

pub const MAX_PAGES: usize = 20;
const DETAIL_TTL: Duration = Duration::from_secs(30);
const DOWNLOAD_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_BODY_TIMEOUT: Duration = Duration::from_secs(300);

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes)
        .map_err(|error| fail(format!("Unexpected answer from GitHub: {error}")))
}

fn backoff(attempt: u32) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let jitter = u64::from(nanos % 80);
    std::thread::sleep(Duration::from_millis(100 * (1 << attempt) + jitter));
}

/// A GitHub repository and its host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoRef {
    pub host: String,
    pub owner: String,
    pub name: String,
}

impl RepoRef {
    pub fn new(owner: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            host: "github.com".into(),
            owner: owner.into(),
            name: name.into(),
        }
    }

    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    pub fn web_root(&self) -> String {
        format!("https://{}", self.host)
    }

    pub fn api_root(&self) -> String {
        if self.is_cloud() {
            format!("https://api.{}", self.host)
        } else {
            format!("{}/api/v3", self.web_root())
        }
    }

    fn graphql_url(&self) -> String {
        if self.is_cloud() {
            format!("{}/graphql", self.api_root())
        } else {
            format!("{}/api/graphql", self.web_root())
        }
    }

    pub fn web_url(&self) -> String {
        format!("{}/{}", self.web_root(), self.slug())
    }

    pub(crate) fn is_cloud(&self) -> bool {
        self.host == "github.com" || self.host.ends_with(".ghe.com")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError(pub String);

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ApiError {}

pub type Result<T> = std::result::Result<T, ApiError>;

fn fail(message: impl Into<String>) -> ApiError {
    ApiError(message.into())
}

/// An authenticated client. Cloning shares the connection pool.
#[derive(Clone)]
pub struct Client {
    agent: ureq::Agent,
    download_agent: ureq::Agent,
    token: Arc<SecretToken>,
    session: u64,
    host: Arc<str>,
    cancel: Option<Arc<AtomicBool>>,
    rate_limit: Arc<Mutex<RateLimitSnapshot>>,
    details: Arc<Mutex<DetailCache>>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print the token.
        f.write_str("Client")
    }
}

#[derive(Clone, Copy)]
enum Method {
    Get,
    GetDownload,
    GetRaw,
    GetCommit,
    GraphQlRead,
    Post,
    Put,
    Patch,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RateLimitSnapshot {
    pub resources: HashMap<String, RateLimit>,
    /// Unix timestamp in seconds.
    pub cooldown_until: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RateLimit {
    pub remaining: u64,
    pub limit: u64,
    /// Unix timestamp in seconds.
    pub reset_at: u64,
}

impl RateLimitSnapshot {
    fn paused_until(&self, now: u64, background: bool) -> Option<u64> {
        self.cooldown_until
            .into_iter()
            .chain(self.resources.iter().filter_map(|(resource, limit)| {
                (background
                    && matches!(resource.as_str(), "core" | "graphql")
                    && limit.remaining.saturating_mul(10) < limit.limit)
                    .then_some(limit.reset_at)
            }))
            .filter(|&until| until > now)
            .max()
    }

    fn observe(&mut self, status: u16, headers: &ureq::http::HeaderMap, now: u64) {
        let number = |key| headers.get(key)?.to_str().ok()?.parse::<u64>().ok();
        let remaining = number("x-ratelimit-remaining");
        let max_reset = now.saturating_add(3_600);
        let reset = number("x-ratelimit-reset").map(|reset| reset.min(max_reset));
        let resource = headers
            .get("x-ratelimit-resource")
            .and_then(|header| header.to_str().ok());
        if let (Some(resource), Some(remaining), Some(reset_at)) = (resource, remaining, reset) {
            let limit = number("x-ratelimit-limit")
                .or_else(|| self.resources.get(resource).map(|rate| rate.limit))
                .unwrap_or(5_000);
            self.resources.insert(
                resource.to_string(),
                RateLimit {
                    remaining,
                    limit,
                    reset_at,
                },
            );
        }
        let retry = number("retry-after").map(|seconds| now.saturating_add(seconds).min(max_reset));
        if status == 429 || (status == 403 && (retry.is_some() || remaining == Some(0))) {
            let until = retry
                .or_else(|| reset.filter(|&reset| reset > now && remaining == Some(0)))
                .unwrap_or(now.saturating_add(60));
            self.cooldown_until = self.cooldown_until.max(Some(until));
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn rate_limit_error(until: u64) -> ApiError {
    fail(format!(
        "GitHub rate limit reached. Requests resume at Unix time {until} (UTC)."
    ))
}

#[derive(Deserialize)]
pub struct GraphQlResponse<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GraphQlError>,
}

#[derive(Deserialize)]
struct GraphQlError {
    message: String,
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl<T> GraphQlResponse<T> {
    pub fn into_data(self, allow_partial: bool) -> Result<T> {
        self.data
            .filter(|_| allow_partial || self.errors.is_empty())
            .ok_or_else(|| {
                let messages: Vec<_> = self.errors.into_iter().map(|error| error.message).collect();
                if messages.is_empty() {
                    fail("GitHub did not return data")
                } else {
                    fail(format!("GitHub: {}", messages.join("; ")))
                }
            })
    }
}

type DetailKey = (RepoRef, u64);
type CachedPull = Cached<PullPage>;
type CachedIssue = Cached<IssueDetail>;

struct Cached<T> {
    value: T,
    updated_at: Instant,
}

struct DetailCache {
    pulls: LruCache<DetailKey, CachedPull>,
    issues: LruCache<DetailKey, CachedIssue>,
    generation: u64,
}

impl Default for DetailCache {
    fn default() -> Self {
        let capacity = NonZeroUsize::new(64).unwrap();
        Self {
            pulls: LruCache::new(capacity),
            issues: LruCache::new(capacity),
            generation: 0,
        }
    }
}

impl Client {
    pub fn new(token: SecretToken) -> Self {
        Self::for_host(token, "github.com".into())
    }

    pub(crate) fn for_host(token: SecretToken, host: String) -> Self {
        static SESSION: AtomicU64 = AtomicU64::new(0);
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .timeout_connect(Some(Duration::from_secs(10)))
            .https_only(true)
            .redirect_auth_headers(ureq::config::RedirectAuthHeaders::Never)
            .max_redirects(0)
            .max_idle_age(Duration::from_secs(120))
            .max_idle_connections_per_host(6)
            .http_status_as_error(false)
            .build()
            .into();
        let download_agent = ureq::Agent::config_builder()
            .tls_config(agent.config().tls_config().clone())
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(DOWNLOAD_HEADER_TIMEOUT))
            .timeout_recv_body(Some(DOWNLOAD_BODY_TIMEOUT))
            .https_only(true)
            .max_redirects(0)
            .redirect_auth_headers(ureq::config::RedirectAuthHeaders::Never)
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            agent,
            download_agent,
            token: Arc::new(token),
            host: Arc::from(host),
            session: SESSION.fetch_add(1, Ordering::Relaxed),
            cancel: None,
            rate_limit: Arc::default(),
            details: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_agent(mut self, agent: ureq::Agent) -> Self {
        self.download_agent = agent.clone();
        self.agent = agent;
        self
    }

    pub fn token(&self) -> &str {
        self.token.expose()
    }

    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    pub fn session(&self) -> u64 {
        self.session
    }

    pub fn with_cancel(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel = Some(flag);
        self
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    pub fn rate_limit_snapshot(&self) -> RateLimitSnapshot {
        self.rate_limit.lock().unwrap().clone()
    }

    pub fn background_paused(&self) -> bool {
        self.rate_limit
            .lock()
            .unwrap()
            .paused_until(unix_now(), true)
            .is_some()
    }

    pub(crate) fn supports(&self, repo: &RepoRef) -> bool {
        repo.host == *self.host
    }

    fn decorate<B>(
        &self,
        request: ureq::RequestBuilder<B>,
        method: Method,
    ) -> ureq::RequestBuilder<B> {
        request
            .header("Authorization", format!("Bearer {}", self.token()))
            .header(
                "Accept",
                if matches!(method, Method::GetRaw) {
                    "application/vnd.github.raw+json"
                } else {
                    "application/vnd.github+json"
                },
            )
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", user_agent())
    }

    fn send(
        &self,
        repo: &RepoRef,
        method: Method,
        path: &str,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<(Vec<u8>, Option<String>, u16)> {
        self.send_with(repo, method, path, body, etag, |mut response| {
            if response.status().as_u16() == 304 {
                Ok(Vec::new())
            } else {
                response.body_mut().read_to_vec()
            }
        })
    }

    fn send_with<T>(
        &self,
        repo: &RepoRef,
        method: Method,
        path: &str,
        body: Option<&Value>,
        etag: Option<&str>,
        read_response: impl Fn(Response<Body>) -> std::result::Result<T, ureq::Error>,
    ) -> Result<(T, Option<String>, u16)> {
        if !self.supports(repo) {
            return Err(fail(format!(
                "Sign in to {} to access {}",
                repo.host,
                repo.slug()
            )));
        }
        let url = if path == "/graphql" {
            repo.graphql_url()
        } else {
            format!("{}{path}", repo.api_root())
        };
        let payload = body.map(Value::to_string).unwrap_or_default();
        let read = matches!(
            method,
            Method::Get
                | Method::GetDownload
                | Method::GetRaw
                | Method::GetCommit
                | Method::GraphQlRead
        );
        for attempt in 0..=2 {
            if self.cancelled() {
                return Err(fail("GitHub request cancelled"));
            }
            let now = unix_now();
            let resource = if path == "/graphql" {
                "graphql"
            } else {
                "core"
            };
            let until = {
                let rate = self.rate_limit.lock().unwrap();
                rate.paused_until(now, false).or_else(|| {
                    rate.resources
                        .get(resource)
                        .filter(|rate| rate.remaining == 0 && rate.reset_at > now)
                        .map(|rate| rate.reset_at)
                })
            };
            if let Some(until) = until {
                return Err(rate_limit_error(until));
            }
            let response = match method {
                Method::Get | Method::GetDownload | Method::GetRaw | Method::GetCommit => {
                    let mut request = self.decorate(self.agent.get(&url), method);
                    if matches!(method, Method::GetDownload) {
                        request = request
                            .config()
                            .timeout_global(None)
                            .timeout_recv_response(Some(DOWNLOAD_HEADER_TIMEOUT))
                            .timeout_recv_body(Some(DOWNLOAD_BODY_TIMEOUT))
                            .build();
                    }
                    if let Some(etag) = etag {
                        request = request.header("If-None-Match", etag);
                    }
                    request.call()
                }
                Method::Post | Method::GraphQlRead => self
                    .decorate(self.agent.post(&url), method)
                    .header("Content-Type", "application/json")
                    .send(payload.as_bytes()),
                Method::Put => self
                    .decorate(self.agent.put(&url), method)
                    .header("Content-Type", "application/json")
                    .send(payload.as_bytes()),
                Method::Patch => self
                    .decorate(self.agent.patch(&url), method)
                    .header("Content-Type", "application/json")
                    .send(payload.as_bytes()),
            };
            let retry = read && attempt < 2;
            let mut response = match response {
                Ok(response) => response,
                Err(ureq::Error::Io(error))
                    if retry && error.kind() == std::io::ErrorKind::ConnectionReset =>
                {
                    backoff(attempt);
                    continue;
                }
                Err(error) => return Err(fail(format!("Could not reach GitHub: {error}"))),
            };
            let status = response.status().as_u16();
            self.rate_limit
                .lock()
                .unwrap()
                .observe(status, response.headers(), unix_now());
            let response_etag = response
                .headers()
                .get("etag")
                .and_then(|etag| etag.to_str().ok())
                .map(str::to_owned);
            if retry && matches!(status, 502..=504) {
                backoff(attempt);
                continue;
            }
            let accepted = response.status().is_success()
                || (status == 304 && etag.is_some() && matches!(method, Method::Get))
                || (matches!(method, Method::GetDownload)
                    && matches!(status, 301 | 302 | 303 | 307 | 308 | 404 | 410))
                || (matches!(method, Method::GetCommit) && matches!(status, 404 | 422));
            let result = if accepted {
                read_response(response)
            } else {
                match response.body_mut().read_to_vec() {
                    Ok(bytes) => return Err(self.response_error(status, &bytes)),
                    Err(error) => Err(error),
                }
            };
            match result {
                Ok(value) => return Ok((value, response_etag, status)),
                Err(ureq::Error::Io(error))
                    if retry && error.kind() == std::io::ErrorKind::ConnectionReset =>
                {
                    backoff(attempt);
                }
                Err(error) => return Err(fail(format!("Could not read GitHub's answer: {error}"))),
            }
        }
        unreachable!("the last request attempt returns a result")
    }

    fn response_error(&self, status: u16, bytes: &[u8]) -> ApiError {
        let value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
        if matches!(status, 403 | 429) {
            let mut rate = self.rate_limit.lock().unwrap();
            let now = unix_now();
            if rate.paused_until(now, false).is_none()
                && value["message"]
                    .as_str()
                    .is_some_and(|text| text.to_ascii_lowercase().contains("rate limit"))
            {
                rate.cooldown_until = Some(now + 60);
            }
            if let Some(until) = rate.paused_until(now, false) {
                return rate_limit_error(until);
            }
        }
        fail(describe_failure(status, &value))
    }

    pub(crate) fn rest_get<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path: &str,
    ) -> Result<(T, bool)> {
        let ((bytes, has_more), _, _) =
            self.send_with(repo, Method::Get, path, None, None, |mut response| {
                let has_more = response.headers().get_all("link").iter().any(|header| {
                    header.to_str().is_ok_and(|links| {
                        links
                            .split(',')
                            .any(|link| link.trim_end().ends_with("; rel=\"next\""))
                    })
                });
                Ok((response.body_mut().read_to_vec()?, has_more))
            })?;
        Ok((decode(&bytes)?, has_more))
    }

    pub(crate) fn rest_download(&self, repo: &RepoRef, path: &str) -> Result<Response<Body>> {
        self.send_with(repo, Method::GetDownload, path, None, None, Ok)
            .map(|(response, _, _)| response)
    }

    pub(crate) fn download_agent(&self) -> ureq::Agent {
        self.download_agent.clone()
    }

    pub(crate) fn rest_raw(&self, repo: &RepoRef, path: &str) -> Result<Body> {
        let (response, _, status) = self.send_with(repo, Method::GetRaw, path, None, None, Ok)?;
        if status != 200 {
            return Err(fail(format!(
                "Unexpected GitHub content response ({status})"
            )));
        }
        Ok(response.into_body())
    }

    pub(crate) fn rest_commit<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path: &str,
    ) -> Result<Option<T>> {
        let (bytes, _, status) =
            self.send_with(repo, Method::GetCommit, path, None, None, |mut response| {
                if response.status().as_u16() == 200 {
                    response.body_mut().read_to_vec()
                } else {
                    Ok(Vec::new())
                }
            })?;
        match status {
            200 => decode(&bytes).map(Some),
            404 | 422 => Ok(None),
            _ => Err(fail(format!(
                "Unexpected GitHub commit response ({status})"
            ))),
        }
    }

    fn mutate(&self, repo: &RepoRef, method: Method, path: &str, body: Value) -> Result<Vec<u8>> {
        self.send(repo, method, path, Some(&body), None)
            .map(|(bytes, _, _)| bytes)
    }

    fn graphql<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        query: &str,
        variables: Value,
    ) -> Result<T> {
        let body = json!({ "query": query, "variables": variables });
        let method = if query.trim_start().starts_with("query") {
            Method::GraphQlRead
        } else {
            Method::Post
        };
        let (bytes, _, _) = self.send(repo, method, "/graphql", Some(&body), None)?;
        let response = decode::<GraphQlResponse<T>>(&bytes)?;
        if response
            .errors
            .iter()
            .any(|error| error.kind.as_deref() == Some("RATE_LIMITED"))
        {
            let now = unix_now();
            let mut rate = self.rate_limit.lock().unwrap();
            let reset = rate
                .resources
                .get("graphql")
                .filter(|rate| rate.remaining == 0 && rate.reset_at > now)
                .map(|rate| rate.reset_at);
            let until = reset
                .or_else(|| rate.paused_until(now, false))
                .unwrap_or_else(|| {
                    let until = now.saturating_add(60);
                    rate.cooldown_until = Some(until);
                    until
                });
            if response.data.is_none() {
                return Err(rate_limit_error(until));
            }
        }
        response.into_data(matches!(method, Method::GraphQlRead))
    }

    /// Runs a GraphQL document and deserializes its `data`.
    pub fn query<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        document: &str,
        variables: Value,
    ) -> Result<T> {
        self.graphql(repo, document, variables)
    }

    /// The signed-in user (login and optional avatar URL).
    pub fn viewer_actor(&self) -> Result<Actor> {
        if let Some(error) = self.token.discovery_error() {
            return Err(fail(error));
        }
        #[derive(Deserialize)]
        struct Data {
            viewer: Actor,
        }
        let repo = RepoRef {
            host: self.host.to_string(),
            ..RepoRef::new("", "")
        };
        let data: Data = self.graphql(&repo, "query { viewer { login avatarUrl } }", json!({}))?;
        Ok(data.viewer)
    }

    /// The signed-in user's login.
    #[allow(dead_code)]
    pub fn viewer(&self) -> Result<String> {
        self.viewer_actor().map(|viewer| viewer.login)
    }

    pub fn list_pulls(
        &self,
        repo: &RepoRef,
        filter: PullFilter,
        query: Option<&str>,
        after: Option<&str>,
    ) -> Result<Page<PullSummary>> {
        let query = query.map(str::trim).filter(|query| !query.is_empty());
        let states = match filter {
            PullFilter::Open => Some("OPEN"),
            PullFilter::Closed => Some("CLOSED"),
            PullFilter::Merged => Some("MERGED"),
            PullFilter::Mine | PullFilter::ReviewRequested => None,
        };
        if let (Some(states), None) = (states, query) {
            return self.repository_list(repo, "pullRequests", states, PULL_SUMMARY, after);
        }
        self.search(
            repo,
            "pr",
            filter.qualifiers(),
            query,
            &PULL_SEARCH.replace("SUMMARY", PULL_SUMMARY),
            after,
        )
    }

    pub fn list_issues(
        &self,
        repo: &RepoRef,
        filter: IssueFilter,
        query: Option<&str>,
        after: Option<&str>,
    ) -> Result<Page<IssueSummary>> {
        let query = query.map(str::trim).filter(|query| !query.is_empty());
        let states = match filter {
            IssueFilter::Open => Some("OPEN"),
            IssueFilter::Closed => Some("CLOSED"),
            IssueFilter::Assigned | IssueFilter::Mine => None,
        };
        if let (Some(states), None) = (states, query) {
            return self.repository_list(repo, "issues", states, ISSUE_SUMMARY, after);
        }
        self.search(
            repo,
            "issue",
            filter.qualifiers(),
            query,
            &ISSUE_SEARCH.replace("SUMMARY", ISSUE_SUMMARY),
            after,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn search<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        kind: &str,
        qualifiers: &str,
        query: Option<&str>,
        document: &str,
        after: Option<&str>,
    ) -> Result<Page<T>> {
        #[derive(Deserialize)]
        struct Data<T> {
            search: Counted<T>,
        }
        let query = format!(
            "repo:{} is:{kind} {qualifiers} {} sort:updated-desc",
            repo.slug(),
            query.unwrap_or_default()
        );
        let data: Data<T> = self.graphql(repo, document, json!({ "q": query, "after": after }))?;
        Ok(data.search.into_page(after))
    }

    fn repository_list<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        field: &str,
        states: &str,
        summary: &str,
        after: Option<&str>,
    ) -> Result<Page<T>> {
        #[derive(Deserialize)]
        struct Repository<T> {
            page: Counted<T>,
        }
        let query = format!(
            "query($owner: String!, $name: String!, $after: String) {{              repository(owner: $owner, name: $name) {{              page: {field}(first: 100, after: $after, states: [{states}],              orderBy: {{field: UPDATED_AT, direction: DESC}}) {{ totalCount              {PAGE_INFO} nodes {{ {summary} }} }} }} }}"
        );
        let data: RepositoryData<Repository<T>> = self.graphql(
            repo,
            &query,
            json!({ "owner": repo.owner, "name": repo.name, "after": after }),
        )?;
        Ok(data.visible(repo)?.page.into_page(after))
    }

    /// Keeps the initial page and any successful follow-up pages if a connection fails.
    fn more<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        id: &str,
        typename: &str,
        field: &str,
        selection: &str,
        connection: &mut Nodes<T>,
    ) {
        #[derive(Deserialize)]
        struct Data<T> {
            node: Option<ConnectionPage<T>>,
        }
        let size = if field == "reviewThreads" { 50 } else { 100 };
        let query = format!(
            "query($id: ID!, $after: String) {{ node(id: $id) {{ ... on {typename} {{              page: {field}(first: {size}, after: $after) {{ {PAGE_INFO} nodes {{ {selection} }} }} }} }} }}"
        );
        for _ in 1..MAX_PAGES {
            let Some(cursor) = connection.next().filter(|_| !self.cancelled()) else {
                break;
            };
            let data: Result<Data<T>> =
                self.graphql(repo, &query, json!({ "id": id, "after": cursor }));
            let Some(page) = data.ok().and_then(|data| data.node?.page) else {
                break;
            };
            if !connection.append(page, &cursor) {
                break;
            }
        }
    }

    fn more_thread_comments(&self, repo: &RepoRef, threads: &mut Nodes<ReviewThread>) {
        const ALIAS_BATCH: usize = 20;
        let mut pending: Vec<_> = threads
            .nodes
            .iter_mut()
            .flatten()
            .filter(|thread| thread.comments.next().is_some())
            .collect();
        for _ in 1..MAX_PAGES {
            if pending.is_empty() || self.cancelled() {
                break;
            }
            let mut next = Vec::new();
            while !pending.is_empty() && !self.cancelled() {
                let batch = pending.split_off(pending.len().saturating_sub(ALIAS_BATCH));
                let mut definitions = Vec::new();
                let mut fields = String::new();
                let mut variables = serde_json::Map::new();
                let mut cursors = Vec::new();
                for (index, thread) in batch.iter().enumerate() {
                    use std::fmt::Write as _;
                    let cursor = thread.comments.next().expect("pending thread has a cursor");
                    definitions.push(format!("$id{index}: ID!, $after{index}: String!"));
                    write!(fields,
                        "t{index}: node(id: $id{index}) {{ ... on PullRequestReviewThread {{                          page: comments(first: 100, after: $after{index}) {{                          {PAGE_INFO} nodes {{ {THREAD_COMMENT_FIELDS} }} }} }} }} "
                    ).unwrap();
                    variables.insert(format!("id{index}"), json!(thread.id));
                    variables.insert(format!("after{index}"), json!(cursor));
                    cursors.push(cursor);
                }
                let query = format!("query({}) {{ {fields} }}", definitions.join(", "));
                let data: Result<HashMap<String, Option<ConnectionPage<ThreadComment>>>> =
                    self.graphql(repo, &query, Value::Object(variables));
                let Ok(mut data) = data else { continue };
                for (index, (thread, cursor)) in batch.into_iter().zip(cursors).enumerate() {
                    let Some(page) = data
                        .remove(&format!("t{index}"))
                        .flatten()
                        .and_then(|node| node.page)
                    else {
                        continue;
                    };
                    if thread.comments.append(page, &cursor) && thread.comments.next().is_some() {
                        next.push(thread);
                    }
                }
            }
            pending = next;
        }
    }

    /// Uses the conditional REST endpoint to discover an open PR for the head.
    pub fn pulls_for_branch(
        &self,
        repo: &RepoRef,
        head_owner: &str,
        branch: &str,
        etag: Option<&str>,
    ) -> Result<BranchPulls> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("head", &format!("{head_owner}:{branch}"))
            .append_pair("state", "open")
            .append_pair("sort", "updated")
            .append_pair("direction", "desc")
            .append_pair("per_page", "1")
            .finish();
        let (bytes, etag, status) = self.send(
            repo,
            Method::Get,
            &format!("/repos/{}/pulls?{query}", repo.slug()),
            None,
            etag,
        )?;
        if status == 304 {
            return Ok(BranchPulls::Unchanged);
        }
        let pulls: Vec<BranchPull> = decode(&bytes)?;
        Ok(BranchPulls::Updated {
            pull: pulls.into_iter().next(),
            etag,
        })
    }

    pub fn pull_check_rollup(
        &self,
        repo: &RepoRef,
        number: u64,
        oid: &str,
    ) -> Result<Option<RollupState>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Pull {
            head_ref_oid: String,
            commits: Nodes<CommitNode<RollupCommit>>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repository {
            pull_request: Option<Pull>,
        }
        let data: RepositoryData<Repository> = self.graphql(
            repo,
            "query($owner: String!, $name: String!, $number: Int!) { \
             repository(owner: $owner, name: $name) { pullRequest(number: $number) { \
             headRefOid commits(last: 1) { nodes { commit { statusCheckRollup { state } } } } } } }",
            json!({ "owner": repo.owner, "name": repo.name, "number": number }),
        )?;
        let pull = data
            .visible(repo)?
            .pull_request
            .filter(|pull| pull.head_ref_oid == oid)
            .ok_or_else(|| fail("The pull request head changed while reading checks"))?;
        Ok(pull
            .commits
            .nodes
            .into_iter()
            .flatten()
            .next()
            .and_then(|node| node.commit.status_check_rollup))
    }

    pub fn commit_associations(
        &self,
        repo: &RepoRef,
        oid: &str,
    ) -> Result<Option<CommitAssociations>> {
        #[derive(Deserialize)]
        struct Repository {
            object: Option<CommitAssociations>,
        }
        let data: RepositoryData<Repository> = self.graphql(
            repo,
            "query($owner: String!, $name: String!, $oid: GitObjectID!) {              repository(owner: $owner, name: $name) { object(oid: $oid) { ... on Commit {              associatedPullRequests(first: 10) { nodes { number title url state isDraft } }              statusCheckRollup { state } } } } }",
            json!({ "owner": repo.owner, "name": repo.name, "oid": oid }),
        )?;
        Ok(data.visible(repo)?.object)
    }

    pub fn cached_pull(&self, repo: &RepoRef, number: u64) -> Option<PullPage> {
        self.details
            .lock()
            .unwrap()
            .pulls
            .get(&(repo.clone(), number))
            .map(|entry| entry.value.clone())
    }

    pub fn cached_issue(&self, repo: &RepoRef, number: u64) -> Option<IssueDetail> {
        self.details
            .lock()
            .unwrap()
            .issues
            .get(&(repo.clone(), number))
            .map(|entry| entry.value.clone())
    }

    pub fn invalidate_pull(&self, repo: &RepoRef, number: u64) {
        let mut cache = self.details.lock().unwrap();
        cache.pulls.pop(&(repo.clone(), number));
        cache.generation = cache.generation.wrapping_add(1);
    }

    pub fn invalidate_issue(&self, repo: &RepoRef, number: u64) {
        let mut cache = self.details.lock().unwrap();
        cache.issues.pop(&(repo.clone(), number));
        cache.generation = cache.generation.wrapping_add(1);
    }

    /// Returns a recent cached pull, or revalidates it and loads up to MAX_PAGES per connection.
    pub fn pull(&self, repo: &RepoRef, number: u64) -> Result<PullPage> {
        let key = (repo.clone(), number);
        let generation = {
            let mut cache = self.details.lock().unwrap();
            if let Some(entry) = cache.pulls.get(&key)
                && entry.updated_at.elapsed() < DETAIL_TTL
            {
                return Ok(entry.value.clone());
            }
            cache.generation
        };
        let result = self.fetch_pull(repo, number);
        let mut cache = self.details.lock().unwrap();
        if let Ok(page) = &result
            && page.pull_request.is_some()
            && cache.generation == generation
            && !self.cancelled()
        {
            cache.pulls.put(
                key,
                Cached {
                    value: page.clone(),
                    updated_at: Instant::now(),
                },
            );
        }
        result
    }

    pub(crate) fn pull_revision(
        &self,
        repo: &RepoRef,
        number: u64,
    ) -> Result<crate::git::PullRevision> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Pull {
            pull_request: Option<crate::git::PullRevision>,
        }
        let data: RepositoryData<Pull> = self.graphql(
            repo,
            "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { baseBranch: baseRefName baseOid: baseRefOid headOid: headRefOid } } }",
            json!({ "owner": repo.owner, "name": repo.name, "number": number }),
        )?;
        data.visible(repo)?
            .pull_request
            .ok_or_else(|| fail(format!("Pull request #{number} was not found")))
    }

    fn fetch_pull(&self, repo: &RepoRef, number: u64) -> Result<PullPage> {
        let data: RepositoryData<PullPage> = self.graphql(
            repo,
            &pull_detail_query(),
            json!({ "owner": repo.owner, "name": repo.name, "number": number }),
        )?;
        let mut page = data.visible(repo)?;
        if let Some(pull) = page.pull_request.as_mut() {
            let id = &pull.id;
            self.more(
                repo,
                id,
                "PullRequest",
                "comments",
                COMMENT_FIELDS,
                &mut pull.comments,
            );
            self.more(
                repo,
                id,
                "PullRequest",
                "reviews",
                REVIEW_FIELDS,
                &mut pull.reviews,
            );
            self.more(
                repo,
                id,
                "PullRequest",
                "reviewRequests",
                REVIEW_REQUEST_FIELDS,
                &mut pull.review_requests,
            );
            self.more(
                repo,
                id,
                "PullRequest",
                "reviewThreads",
                &thread_fields(),
                &mut pull.review_threads,
            );
            self.more_thread_comments(repo, &mut pull.review_threads);
            if let Some(files) = pull.files.as_mut() {
                self.more(repo, id, "PullRequest", "files", FILE_FIELDS, files);
            }
            let rollup = pull
                .last_commit
                .nodes
                .iter_mut()
                .flatten()
                .next()
                .and_then(|node| node.commit.status_check_rollup.as_mut());
            if let Some(rollup) = rollup {
                self.more(
                    repo,
                    &rollup.id,
                    "StatusCheckRollup",
                    "contexts",
                    CHECK_FIELDS,
                    &mut rollup.contexts,
                );
            }
        }
        Ok(page)
    }

    pub fn issue(&self, repo: &RepoRef, number: u64) -> Result<IssueDetail> {
        let key = (repo.clone(), number);
        let generation = {
            let mut cache = self.details.lock().unwrap();
            if let Some(entry) = cache.issues.get(&key)
                && entry.updated_at.elapsed() < DETAIL_TTL
            {
                return Ok(entry.value.clone());
            }
            cache.generation
        };
        let result = self.fetch_issue(repo, number);
        let mut cache = self.details.lock().unwrap();
        if let Ok(issue) = &result
            && cache.generation == generation
            && !self.cancelled()
        {
            cache.issues.put(
                key,
                Cached {
                    value: issue.clone(),
                    updated_at: Instant::now(),
                },
            );
        }
        result
    }

    fn fetch_issue(&self, repo: &RepoRef, number: u64) -> Result<IssueDetail> {
        #[derive(Deserialize)]
        struct Repository {
            issue: Option<IssueDetail>,
        }
        let data: RepositoryData<Repository> = self.graphql(
            repo,
            &issue_detail_query(),
            json!({ "owner": repo.owner, "name": repo.name, "number": number }),
        )?;
        let mut issue = data
            .visible(repo)?
            .issue
            .ok_or_else(|| fail(format!("Issue #{number} was not found")))?;
        let id = &issue.id;
        self.more(
            repo,
            id,
            "Issue",
            "comments",
            COMMENT_FIELDS,
            &mut issue.comments,
        );
        self.more(repo, id, "Issue", "labels", "name color", &mut issue.labels);
        self.more(
            repo,
            id,
            "Issue",
            "assignees",
            "login avatarUrl",
            &mut issue.assignees,
        );
        Ok(issue)
    }

    /// Comments on an issue or a pull request's conversation.
    pub fn comment(&self, repo: &RepoRef, number: u64, body: &str) -> Result<Comment> {
        let bytes = self.mutate(
            repo,
            Method::Post,
            &format!("/repos/{}/issues/{number}/comments", repo.slug()),
            json!({ "body": body }),
        )?;
        self.invalidate_pull(repo, number);
        self.invalidate_issue(repo, number);
        Ok(decode::<RestComment>(&bytes)?.into())
    }

    pub fn create_pull(&self, repo: &RepoRef, pull: &NewPull) -> Result<Created> {
        decode(&self.mutate(
            repo,
            Method::Post,
            &format!("/repos/{}/pulls", repo.slug()),
            json!({
                "title": pull.title,
                "body": pull.body,
                "head": pull.head,
                "base": pull.base,
                "draft": pull.draft,
            }),
        )?)
    }

    pub fn create_issue(&self, repo: &RepoRef, title: &str, body: &str) -> Result<Created> {
        decode(&self.mutate(
            repo,
            Method::Post,
            &format!("/repos/{}/issues", repo.slug()),
            json!({ "title": title, "body": body }),
        )?)
    }

    pub fn set_issue_open(&self, repo: &RepoRef, number: u64, open: bool) -> Result<IssueState> {
        let bytes = self.mutate(
            repo,
            Method::Patch,
            &format!("/repos/{}/issues/{number}", repo.slug()),
            json!({ "state": if open { "open" } else { "closed" } }),
        )?;
        self.invalidate_issue(repo, number);
        let mut issue: IssueState = decode(&bytes)?;
        issue.state.make_ascii_uppercase();
        Ok(issue)
    }

    pub fn merge_pull(&self, repo: &RepoRef, number: u64, merge: &Merge) -> Result<()> {
        let mut body = json!({ "merge_method": merge.method.api_name(), "sha": merge.head_sha });
        // Empty text leaves GitHub's own default; a rebase takes none.
        if merge.method != MergeMethod::Rebase {
            if !merge.title.is_empty() {
                body["commit_title"] = json!(merge.title);
            }
            if !merge.message.is_empty() {
                body["commit_message"] = json!(merge.message);
            }
        }
        self.mutate(
            repo,
            Method::Put,
            &format!("/repos/{}/pulls/{number}/merge", repo.slug()),
            body,
        )?;
        self.invalidate_pull(repo, number);
        Ok(())
    }

    /// Submits a review with `comments` on `commit_id`.
    pub fn submit_review(
        &self,
        repo: &RepoRef,
        number: u64,
        commit_id: &str,
        event: ReviewEvent,
        body: &str,
        comments: &[DraftComment],
    ) -> Result<()> {
        let comments: Vec<Value> = comments.iter().map(DraftComment::to_json).collect();
        self.mutate(
            repo,
            Method::Post,
            &format!("/repos/{}/pulls/{number}/reviews", repo.slug()),
            json!({
                "commit_id": commit_id,
                "event": event.api_name(),
                "body": body,
                "comments": comments,
            }),
        )?;
        self.invalidate_pull(repo, number);
        Ok(())
    }

    /// A single review comment, outside any review.
    pub fn add_review_comment(
        &self,
        repo: &RepoRef,
        number: u64,
        commit_id: &str,
        comment: &DraftComment,
    ) -> Result<()> {
        let mut body = comment.to_json();
        body["commit_id"] = json!(commit_id);
        self.mutate(
            repo,
            Method::Post,
            &format!("/repos/{}/pulls/{number}/comments", repo.slug()),
            body,
        )?;
        self.invalidate_pull(repo, number);
        Ok(())
    }

    /// Replies in the thread that `comment_id` (a database id) starts.
    pub fn reply(
        &self,
        repo: &RepoRef,
        number: u64,
        comment_id: u64,
        body: &str,
    ) -> Result<ThreadComment> {
        let bytes = self.mutate(
            repo,
            Method::Post,
            &format!(
                "/repos/{}/pulls/{number}/comments/{comment_id}/replies",
                repo.slug()
            ),
            json!({ "body": body }),
        )?;
        self.invalidate_pull(repo, number);
        let comment: RestComment = decode(&bytes)?;
        Ok(ThreadComment {
            id: comment.node_id,
            database_id: Some(comment.id),
            author: comment.user,
            body: comment.body,
            created_at: comment.created_at,
            diff_hunk: comment.diff_hunk,
        })
    }

    pub fn set_thread_resolved(
        &self,
        repo: &RepoRef,
        number: u64,
        thread_id: &str,
        resolved: bool,
    ) -> Result<ThreadResolution> {
        #[derive(Deserialize)]
        struct Payload {
            thread: Option<ThreadResolution>,
        }
        #[derive(Deserialize)]
        struct Data {
            result: Option<Payload>,
        }
        let operation = if resolved {
            "resolveReviewThread"
        } else {
            "unresolveReviewThread"
        };
        let query = format!(
            "mutation($id: ID!) {{ result: {operation}(input: {{threadId: $id}}) {{ thread {{ id isResolved }} }} }}"
        );
        let data: Data = self.graphql(repo, &query, json!({ "id": thread_id }))?;
        self.invalidate_pull(repo, number);
        data.result
            .and_then(|payload| payload.thread)
            .ok_or_else(|| fail("GitHub did not return the updated thread"))
    }

    pub fn mark_file_as_viewed(
        &self,
        repo: &RepoRef,
        number: u64,
        pull_id: &str,
        path: &str,
    ) -> Result<()> {
        self.set_file_viewed(repo, number, pull_id, path, true)
    }

    pub fn unmark_file_as_viewed(
        &self,
        repo: &RepoRef,
        number: u64,
        pull_id: &str,
        path: &str,
    ) -> Result<()> {
        self.set_file_viewed(repo, number, pull_id, path, false)
    }

    fn set_file_viewed(
        &self,
        repo: &RepoRef,
        number: u64,
        pull_id: &str,
        path: &str,
        viewed: bool,
    ) -> Result<()> {
        #[derive(Deserialize)]
        struct Data {
            result: Option<serde::de::IgnoredAny>,
        }
        let operation = if viewed {
            "markFileAsViewed"
        } else {
            "unmarkFileAsViewed"
        };
        let query = format!(
            "mutation($id: ID!, $path: String!) {{ result: {operation}(input: {{pullRequestId: $id, path: $path}}) {{ clientMutationId }} }}"
        );
        let data: Data = self.graphql(repo, &query, json!({ "id": pull_id, "path": path }))?;
        if data.result.is_none() {
            return Err(fail("GitHub did not update the file's viewed state"));
        }
        self.invalidate_pull(repo, number);
        Ok(())
    }

    pub fn rerun_failed_jobs(&self, repo: &RepoRef, run_id: u64) -> Result<()> {
        self.post_actions_mutation(
            repo,
            &format!(
                "/repos/{}/actions/runs/{run_id}/rerun-failed-jobs",
                repo.slug()
            ),
            json!({}),
        )
    }

    pub(crate) fn post_actions_mutation(
        &self,
        repo: &RepoRef,
        path: &str,
        body: Value,
    ) -> Result<()> {
        self.post_actions_response(repo, path, body).map(|_| ())
    }

    pub(crate) fn post_actions_response(
        &self,
        repo: &RepoRef,
        path: &str,
        body: Value,
    ) -> Result<(Vec<u8>, u16)> {
        let (bytes, _, status) = self.send(repo, Method::Post, path, Some(&body), None)?;
        // A workflow run can provide checks for multiple cached pull requests.
        let mut cache = self.details.lock().unwrap();
        cache.pulls.clear();
        cache.generation = cache.generation.wrapping_add(1);
        Ok((bytes, status))
    }

    /// Creates a pending review with its first thread, or adds a thread to an existing review.
    /// Returns the review ID for subsequent additions and submission.
    pub fn start_or_add_pending_review(
        &self,
        repo: &RepoRef,
        number: u64,
        pull_id: &str,
        review_id: Option<&str>,
        comment: &DraftComment,
    ) -> Result<String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Payload {
            pull_request_review: Option<Review>,
        }
        #[derive(Deserialize)]
        struct Data {
            result: Option<Payload>,
        }
        let side = if comment.left { "LEFT" } else { "RIGHT" };
        let mut thread = json!({ "path": comment.path, "body": comment.body, "line": comment.line, "side": side });
        if let Some(start) = comment.start_line.filter(|start| *start < comment.line) {
            thread["startLine"] = json!(start);
            thread["startSide"] = json!(side);
        }
        let id = if let Some(id) = review_id {
            #[derive(Deserialize)]
            struct ThreadData {
                result: Option<ThreadPayload>,
            }
            #[derive(Deserialize)]
            struct ThreadPayload {
                thread: Option<serde::de::IgnoredAny>,
            }
            thread["pullRequestReviewId"] = json!(id);
            let data: ThreadData = self.graphql(
                repo,
                "mutation($input: AddPullRequestReviewThreadInput!) { result: addPullRequestReviewThread(input: $input) { thread { id } } }",
                json!({ "input": thread }),
            )?;
            data.result
                .and_then(|payload| payload.thread)
                .ok_or_else(|| fail("GitHub did not add the draft thread"))?;
            id.to_owned()
        } else {
            let query = format!(
                "mutation($input: AddPullRequestReviewInput!) {{ result: addPullRequestReview(input: $input) {{ pullRequestReview {{ {REVIEW_FIELDS} }} }} }}"
            );
            let data: Data = self.graphql(
                repo,
                &query,
                json!({ "input": { "pullRequestId": pull_id, "threads": [thread] } }),
            )?;
            data.result
                .and_then(|payload| payload.pull_request_review)
                .ok_or_else(|| fail("GitHub did not create the pending review"))?
                .id
        };
        self.invalidate_pull(repo, number);
        Ok(id)
    }

    pub fn submit_pending_review(
        &self,
        repo: &RepoRef,
        number: u64,
        review_id: &str,
        event: ReviewEvent,
        body: &str,
    ) -> Result<Review> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Payload {
            pull_request_review: Option<Review>,
        }
        #[derive(Deserialize)]
        struct Data {
            result: Option<Payload>,
        }
        let query = format!(
            "mutation($input: SubmitPullRequestReviewInput!) {{ result: submitPullRequestReview(input: $input) {{ pullRequestReview {{ {REVIEW_FIELDS} }} }} }}"
        );
        let data: Data = self.graphql(
            repo,
            &query,
            json!({ "input": {
            "pullRequestReviewId": review_id, "event": event.api_name(), "body": body,
        } }),
        )?;
        self.invalidate_pull(repo, number);
        data.result
            .and_then(|payload| payload.pull_request_review)
            .ok_or_else(|| fail("GitHub did not return the submitted review"))
    }
}

fn user_agent() -> String {
    let identity = gitcomet_core::identity::current();
    // The executable name: the display name need not be ASCII.
    format!(
        "{}/{} ({})",
        identity.executable_name(),
        identity.version(),
        std::env::consts::OS
    )
}

fn describe_failure(status: u16, value: &Value) -> String {
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("request failed");
    let details: Vec<String> = value
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter_map(|error| {
                    error
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| error.as_str().map(str::to_string))
                })
                .collect()
        })
        .unwrap_or_default();
    let hint = match status {
        401 => " Sign in again with `gh auth login`.",
        _ => "",
    };
    if details.is_empty() {
        format!("GitHub: {message} ({status}).{hint}")
    } else {
        format!(
            "GitHub: {message}: {} ({status}).{hint}",
            details.join("; ")
        )
    }
}

#[derive(Deserialize)]
struct RepositoryData<T> {
    repository: Option<T>,
}

impl<T> RepositoryData<T> {
    fn visible(self, repo: &RepoRef) -> Result<T> {
        self.repository
            .ok_or_else(|| fail(format!("{} is not visible to this account", repo.slug())))
    }
}

#[derive(Deserialize)]
struct ConnectionPage<T> {
    page: Option<Nodes<T>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Counted<T> {
    #[serde(alias = "issueCount")]
    total_count: u64,
    #[serde(flatten)]
    connection: Nodes<T>,
}

impl<T> Counted<T> {
    fn into_page(self, after: Option<&str>) -> Page<T> {
        let next = self.connection.next();
        let repeated = next.as_deref().is_some_and(|cursor| Some(cursor) == after);
        Page {
            items: if repeated {
                Vec::new()
            } else {
                self.connection.nodes.into_iter().flatten().collect()
            },
            total: self.total_count,
            next: next.filter(|_| !repeated),
            pages: 1,
        }
    }
}

/// A GraphQL connection's nodes; GitHub sends `null` for deleted ones.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Nodes<T> {
    #[serde(bound(deserialize = "T: Deserialize<'de>"))]
    #[serde(default = "Vec::new", deserialize_with = "deserialize_nodes")]
    pub nodes: Vec<Option<T>>,
    /// The last successful page’s metadata, if requested.
    #[serde(default)]
    pub page_info: Option<PageInfo>,
}

fn deserialize_nodes<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<Option<T>>, D::Error> {
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PageInfo {
    pub has_next_page: bool,
    pub end_cursor: Option<String>,
}

impl<T> Nodes<T> {
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.nodes.iter().flatten()
    }

    fn append(&mut self, page: Self, cursor: &str) -> bool {
        if page.next().as_deref() == Some(cursor) {
            return false;
        }
        self.nodes.extend(page.nodes);
        self.page_info = page.page_info;
        true
    }

    /// The cursor of the next page, if there is one.
    fn next(&self) -> Option<String> {
        self.page_info
            .as_ref()
            .filter(|page| page.has_next_page)
            .and_then(|page| page.end_cursor.clone())
    }
}

/// Incrementally loaded results from a repository or search connection.
#[derive(Clone, Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// Number of matching results on GitHub.
    pub total: u64,
    /// The cursor of the next page, if there is one.
    pub next: Option<String>,
    pages: usize,
}

impl<T> Page<T> {
    #[cfg(test)]
    pub(crate) fn for_test(items: Vec<T>, total: u64, next: Option<String>) -> Self {
        Self {
            items,
            total,
            next,
            pages: 1,
        }
    }

    pub fn append(&mut self, more: Self) {
        self.items.extend(more.items);
        self.pages += 1;
        self.next = more.next.filter(|_| self.pages < MAX_PAGES);
        self.total = more.total;
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Actor {
    pub login: String,
    #[serde(alias = "avatar_url")]
    pub avatar_url: Option<String>,
}

/// The login behind `actor`; GitHub shows deleted accounts as "ghost".
pub fn login(actor: &Option<Actor>) -> &str {
    actor.as_ref().map_or("ghost", |actor| actor.login.as_str())
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TotalCount {
    pub total_count: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CommitNode<C> {
    pub commit: C,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RollupState {
    pub state: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RollupCommit {
    pub status_check_rollup: Option<RollupState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullFilter {
    Open,
    Mine,
    ReviewRequested,
    Closed,
    Merged,
}

impl PullFilter {
    pub const ALL: [Self; 5] = [
        Self::Open,
        Self::Mine,
        Self::ReviewRequested,
        Self::Closed,
        Self::Merged,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Mine => "Mine",
            Self::ReviewRequested => "To review",
            Self::Closed => "Closed",
            Self::Merged => "Merged",
        }
    }

    fn qualifiers(self) -> &'static str {
        match self {
            Self::Open => "is:open",
            Self::Mine => "is:open author:@me",
            Self::ReviewRequested => "is:open review-requested:@me",
            Self::Closed => "is:closed is:unmerged",
            Self::Merged => "is:merged",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueFilter {
    Open,
    Assigned,
    Mine,
    Closed,
}

impl IssueFilter {
    pub const ALL: [Self; 4] = [Self::Open, Self::Assigned, Self::Mine, Self::Closed];

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Assigned => "Assigned to me",
            Self::Mine => "Mine",
            Self::Closed => "Closed",
        }
    }

    fn qualifiers(self) -> &'static str {
        match self {
            Self::Open => "is:open",
            Self::Assigned => "is:open assignee:@me",
            Self::Mine => "is:open author:@me",
            Self::Closed => "is:closed",
        }
    }
}

const PULL_SUMMARY: &str = "number title url state isDraft updatedAt headRefName baseRefName     reviewDecision author { login avatarUrl } headRepositoryOwner { login } headRepository { nameWithOwner } comments { totalCount }     commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }";

const PULL_SEARCH: &str = "query($q: String!, $after: String) { \
    search(query: $q, type: ISSUE, first: 50, after: $after) { issueCount \
    pageInfo { hasNextPage endCursor } nodes { ... on PullRequest { SUMMARY } } } }";

pub enum BranchPulls {
    Unchanged,
    Updated {
        pull: Option<BranchPull>,
        etag: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct BranchPull {
    pub number: u64,
    pub title: String,
    pub draft: bool,
    head: BranchHead,
}

impl BranchPull {
    pub fn head_sha(&self) -> &str {
        &self.head.sha
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct BranchHead {
    sha: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitAssociations {
    pub associated_pull_requests: Nodes<AssociatedPull>,
    pub status_check_rollup: Option<RollupState>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssociatedPull {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub is_draft: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullSummary {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// OPEN, CLOSED or MERGED.
    pub state: String,
    pub is_draft: bool,
    pub updated_at: String,
    pub head_ref_name: String,
    pub base_ref_name: String,
    /// APPROVED, CHANGES_REQUESTED or REVIEW_REQUIRED.
    pub review_decision: Option<String>,
    pub author: Option<Actor>,
    pub head_repository: Option<HeadRepository>,
    pub head_repository_owner: Option<Actor>,
    pub comments: TotalCount,
    pub commits: Nodes<CommitNode<RollupCommit>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadRepository {
    pub name_with_owner: String,
}

impl PullSummary {
    /// The head commit's combined check state, if it has checks.
    pub fn checks(&self) -> Option<&str> {
        let commit = &self.commits.iter().next()?.commit;
        commit
            .status_check_rollup
            .as_ref()
            .map(|rollup| rollup.state.as_str())
    }
}

const PAGE_INFO: &str = "pageInfo { hasNextPage endCursor }";
const COMMENT_FIELDS: &str = "id author { login avatarUrl } body createdAt";
const REVIEW_FIELDS: &str = "id author { login avatarUrl } body state submittedAt";
const REVIEW_REQUEST_FIELDS: &str =
    "requestedReviewer { ... on User { login } ... on Team { name } }";
const THREAD_COMMENT_FIELDS: &str =
    "id fullDatabaseId author { login avatarUrl } body createdAt diffHunk";
const FILE_FIELDS: &str = "path viewerViewedState";
const CHECK_FIELDS: &str = "__typename \
    ... on CheckRun { name status conclusion detailsUrl checkSuite { workflowRun { databaseId resourcePath } } } \
    ... on StatusContext { context state targetUrl description }";

fn thread_fields() -> String {
    format!(
        "id isResolved isOutdated path line originalLine startLine diffSide \
         comments(first: 20) {{ {PAGE_INFO} nodes {{ {THREAD_COMMENT_FIELDS} }} }}"
    )
}

/// The first page of everything a pull request shows; [`Client::pull`]
/// fetches the rest.
fn pull_detail_query() -> String {
    let threads = thread_fields();
    format!(
        "query($owner: String!, $name: String!, $number: Int!) {{ \
         repository(owner: $owner, name: $name) {{ \
         mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed viewerPermission \
         pullRequest(number: $number) {{ \
         id number title body url state isDraft merged mergeable reviewDecision createdAt \
         additions deletions changedFiles baseRefName baseRefOid headRefName headRefOid \
         isCrossRepository author {{ login avatarUrl }} headRepositoryOwner {{ login }} \
         commitCount: commits {{ totalCount }} \
         reviewRequests(first: 100) {{ {PAGE_INFO} nodes {{ {REVIEW_REQUEST_FIELDS} }} }} \
         comments(first: 100) {{ {PAGE_INFO} nodes {{ {COMMENT_FIELDS} }} }} \
         reviews(first: 100) {{ {PAGE_INFO} nodes {{ {REVIEW_FIELDS} }} }} \
         reviewThreads(first: 50) {{ {PAGE_INFO} nodes {{ {threads} }} }} \
         files(first: 100) {{ {PAGE_INFO} nodes {{ {FILE_FIELDS} }} }} \
         lastCommit: commits(last: 1) {{ nodes {{ commit {{ statusCheckRollup {{ id state \
         contexts(first: 100) {{ {PAGE_INFO} nodes {{ {CHECK_FIELDS} }} }} }} }} }} }} \
         }} }} }}"
    )
}

/// A pull request with what its repository allows.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullPage {
    pub merge_commit_allowed: bool,
    pub squash_merge_allowed: bool,
    pub rebase_merge_allowed: bool,
    /// ADMIN, MAINTAIN, WRITE, TRIAGE or READ.
    pub viewer_permission: Option<String>,
    pub pull_request: Option<PullDetail>,
}

impl PullPage {
    pub fn can_write(&self) -> bool {
        matches!(
            self.viewer_permission.as_deref(),
            Some("ADMIN" | "MAINTAIN" | "WRITE")
        )
    }

    pub fn merge_methods(&self) -> Vec<MergeMethod> {
        [
            (self.merge_commit_allowed, MergeMethod::Merge),
            (self.squash_merge_allowed, MergeMethod::Squash),
            (self.rebase_merge_allowed, MergeMethod::Rebase),
        ]
        .into_iter()
        .filter_map(|(allowed, method)| allowed.then_some(method))
        .collect()
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullDetail {
    pub id: String,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub url: String,
    pub state: String,
    pub is_draft: bool,
    pub merged: bool,
    /// MERGEABLE, CONFLICTING or UNKNOWN.
    pub mergeable: String,
    pub review_decision: Option<String>,
    pub created_at: String,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    pub base_ref_name: String,
    /// The base branch's tip, or where it was when the pull request closed.
    pub base_ref_oid: String,
    pub head_ref_name: String,
    pub head_ref_oid: String,
    pub is_cross_repository: bool,
    pub author: Option<Actor>,
    pub head_repository_owner: Option<Actor>,
    pub commit_count: TotalCount,
    pub review_requests: Nodes<ReviewRequest>,
    pub comments: Nodes<Comment>,
    pub reviews: Nodes<Review>,
    pub review_threads: Nodes<ReviewThread>,
    pub files: Option<Nodes<ChangedFile>>,
    pub last_commit: Nodes<CommitNode<ChecksCommit>>,
}

impl PullDetail {
    pub fn checks(&self) -> Option<&ChecksRollup> {
        self.last_commit
            .iter()
            .next()?
            .commit
            .status_check_rollup
            .as_ref()
    }

    pub fn is_open(&self) -> bool {
        self.state == "OPEN"
    }

    /// Who was asked for a review and has not given one yet.
    pub fn requested_reviewers(&self) -> Vec<String> {
        self.review_requests
            .iter()
            .filter_map(|request| {
                let reviewer = request.requested_reviewer.as_ref()?;
                reviewer.login.clone().or_else(|| reviewer.name.clone())
            })
            .collect()
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewRequest {
    pub requested_reviewer: Option<Reviewer>,
}

/// A user (login) or a team (name).
#[derive(Clone, Debug, Deserialize)]
pub struct Reviewer {
    pub login: Option<String>,
    pub name: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub id: String,
    #[serde(default)]
    pub database_id: Option<u64>,
    pub author: Option<Actor>,
    pub body: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    pub id: String,
    pub author: Option<Actor>,
    pub body: String,
    /// PENDING, COMMENTED, APPROVED, CHANGES_REQUESTED or DISMISSED.
    pub state: String,
    pub submitted_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReviewThread {
    pub id: String,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub path: String,
    /// The thread's last line in the current diff; `None` once outdated.
    pub line: Option<u32>,
    pub original_line: Option<u32>,
    pub start_line: Option<u32>,
    /// LEFT (the base) or RIGHT (the head).
    pub diff_side: String,
    pub comments: Nodes<ThreadComment>,
}

impl ReviewThread {
    pub fn diff_hunk(&self) -> Option<&str> {
        self.comments.iter().next()?.diff_hunk.as_deref()
    }

    pub fn is_left(&self) -> bool {
        self.diff_side == "LEFT"
    }

    /// The database id of the comment that started the thread, which replies name.
    pub fn first_comment_id(&self) -> Option<u64> {
        self.comments
            .iter()
            .next()
            .and_then(|comment| comment.database_id)
    }

    /// The people in the thread, first commenter first, each once.
    pub fn people(&self) -> Vec<String> {
        let mut people: Vec<String> = Vec::new();
        for comment in self.comments.iter() {
            let who = login(&comment.author).to_string();
            if !people.contains(&who) {
                people.push(who);
            }
        }
        people
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ThreadComment {
    pub id: String,
    #[serde(
        rename = "fullDatabaseId",
        default,
        deserialize_with = "deserialize_big_id"
    )]
    pub database_id: Option<u64>,
    pub author: Option<Actor>,
    pub body: String,
    pub created_at: String,
    pub diff_hunk: Option<String>,
}

fn deserialize_big_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.and_then(|id| id.parse().ok()))
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadResolution {
    pub id: String,
    pub is_resolved: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFile {
    pub path: String,
    pub viewer_viewed_state: FileViewedState,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FileViewedState {
    Viewed,
    Unviewed,
    Dismissed,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChecksCommit {
    pub status_check_rollup: Option<ChecksRollup>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChecksRollup {
    pub id: String,
    /// SUCCESS, FAILURE, ERROR, PENDING or EXPECTED.
    pub state: String,
    pub contexts: Nodes<CheckContext>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "__typename", rename_all_fields = "camelCase")]
pub enum CheckContext {
    CheckRun {
        name: String,
        /// QUEUED, IN_PROGRESS, COMPLETED, …
        status: String,
        /// SUCCESS, FAILURE, NEUTRAL, CANCELLED, SKIPPED, TIMED_OUT, ACTION_REQUIRED, …
        conclusion: Option<String>,
        details_url: Option<String>,
        check_suite: Option<CheckSuite>,
    },
    StatusContext {
        context: String,
        /// SUCCESS, FAILURE, ERROR, PENDING or EXPECTED.
        state: String,
        target_url: Option<String>,
        description: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckSuite {
    pub workflow_run: Option<WorkflowRun>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRun {
    pub database_id: Option<u64>,
    pub resource_path: Option<String>,
}

impl CheckSuite {
    pub(crate) fn workflow_run_id(&self) -> Option<u64> {
        let run = self.workflow_run.as_ref()?;
        // GitHub's Int field can overflow for newer run IDs.
        run.database_id.or_else(|| {
            let (_, path) = run.resource_path.as_deref()?.split_once("/actions/runs/")?;
            path.split('/').next()?.parse().ok()
        })
    }
}

/// How a check looks, whatever kind it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    Passed,
    Failed,
    Pending,
    Skipped,
}

impl CheckOutcome {
    /// The outcome of a combined rollup state.
    pub fn of_rollup(state: &str) -> Self {
        match state {
            "SUCCESS" => Self::Passed,
            "FAILURE" | "ERROR" => Self::Failed,
            _ => Self::Pending,
        }
    }
}

impl CheckContext {
    pub fn workflow_run_id(&self) -> Option<u64> {
        let Self::CheckRun { check_suite, .. } = self else {
            return None;
        };
        check_suite.as_ref()?.workflow_run_id()
    }

    pub fn name(&self) -> &str {
        match self {
            Self::CheckRun { name, .. } => name,
            Self::StatusContext { context, .. } => context,
        }
    }

    pub fn url(&self) -> Option<&str> {
        match self {
            Self::CheckRun { details_url, .. } => details_url.as_deref(),
            Self::StatusContext { target_url, .. } => target_url.as_deref(),
        }
    }

    pub fn outcome(&self) -> CheckOutcome {
        match self {
            Self::CheckRun {
                status, conclusion, ..
            } => match (status.as_str(), conclusion.as_deref()) {
                ("COMPLETED", Some("SUCCESS")) => CheckOutcome::Passed,
                ("COMPLETED", Some("NEUTRAL" | "SKIPPED" | "STALE")) => CheckOutcome::Skipped,
                ("COMPLETED", _) => CheckOutcome::Failed,
                _ => CheckOutcome::Pending,
            },
            Self::StatusContext { state, .. } => CheckOutcome::of_rollup(state),
        }
    }

    /// What the check says about itself, beyond its outcome.
    pub fn detail(&self) -> String {
        match self {
            Self::CheckRun {
                status, conclusion, ..
            } => conclusion
                .as_deref()
                .unwrap_or(status)
                .replace('_', " ")
                .to_lowercase(),
            Self::StatusContext {
                description, state, ..
            } => description.clone().unwrap_or_else(|| state.to_lowercase()),
        }
    }
}

const ISSUE_SUMMARY: &str = "number title url state updatedAt author { login avatarUrl }     comments { totalCount } labels(first: 10) { nodes { name color } }";

const ISSUE_SEARCH: &str = "query($q: String!, $after: String) { \
    search(query: $q, type: ISSUE, first: 50, after: $after) { issueCount \
    pageInfo { hasNextPage endCursor } nodes { ... on Issue { SUMMARY } } } }";

fn issue_detail_query() -> String {
    format!(
        "query($owner: String!, $name: String!, $number: Int!) {{ \
         repository(owner: $owner, name: $name) {{ issue(number: $number) {{ \
         id number title body url state createdAt viewerCanUpdate author {{ login avatarUrl }} \
         labels(first: 100) {{ {PAGE_INFO} nodes {{ name color }} }} \
         assignees(first: 100) {{ {PAGE_INFO} nodes {{ login avatarUrl }} }} \
         comments(first: 100) {{ {PAGE_INFO} nodes {{ {COMMENT_FIELDS} }} }} }} }} }}"
    )
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueSummary {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// OPEN or CLOSED.
    pub state: String,
    pub updated_at: String,
    pub author: Option<Actor>,
    pub comments: TotalCount,
    pub labels: Nodes<Label>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Label {
    pub name: String,
    /// Hex, without '#'.
    pub color: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueDetail {
    pub id: String,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub url: String,
    pub state: String,
    pub created_at: String,
    pub viewer_can_update: bool,
    pub author: Option<Actor>,
    pub labels: Nodes<Label>,
    pub assignees: Nodes<Actor>,
    pub comments: Nodes<Comment>,
}

#[derive(Deserialize)]
struct RestComment {
    id: u64,
    node_id: String,
    user: Option<Actor>,
    body: String,
    created_at: String,
    diff_hunk: Option<String>,
}

impl From<RestComment> for Comment {
    fn from(comment: RestComment) -> Self {
        Self {
            id: comment.node_id,
            database_id: Some(comment.id),
            author: comment.user,
            body: comment.body,
            created_at: comment.created_at,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct IssueState {
    pub number: u64,
    pub state: String,
    pub updated_at: String,
}

/// What `create_pull` and `create_issue` made.
#[derive(Clone, Debug, Deserialize)]
pub struct Created {
    pub number: u64,
    pub html_url: String,
}

#[derive(Clone, Debug)]
pub struct NewPull {
    pub title: String,
    pub body: String,
    /// `branch`, or `owner:branch` for a branch in a fork.
    pub head: String,
    pub base: String,
    pub draft: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    fn api_name(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "Create a merge commit",
            Self::Squash => "Squash and merge",
            Self::Rebase => "Rebase and merge",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Merge {
    pub method: MergeMethod,
    pub title: String,
    pub message: String,
    /// Refuses the merge if the head moved since it was shown.
    pub head_sha: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewEvent {
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewEvent {
    fn api_name(self) -> &'static str {
        match self {
            Self::Comment => "COMMENT",
            Self::Approve => "APPROVE",
            Self::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

/// A review comment not yet sent: on `line`, or `start_line..=line`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct DraftComment {
    pub path: String,
    pub left: bool,
    pub line: u32,
    pub start_line: Option<u32>,
    pub body: String,
}

impl DraftComment {
    fn to_json(&self) -> Value {
        let side = if self.left { "LEFT" } else { "RIGHT" };
        let mut value = json!({
            "path": self.path,
            "line": self.line,
            "side": side,
            "body": self.body,
        });
        if let Some(start) = self.start_line.filter(|start| *start < self.line) {
            value["start_line"] = json!(start);
            value["start_side"] = json!(side);
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_graphql_results_keep_successful_thread_aliases() {
        let response = br#"{
            "data": {
                "t0": { "page": { "nodes": [
                    { "id": "c0", "fullDatabaseId": "3000000033", "author": null,
                      "body": "note", "createdAt": "today", "diffHunk": "@@ -1 +1 @@" }
                ] } },
                "t1": null,
                "t2": { "page": { "nodes": null } }
            },
            "errors": [{ "message": "Thread no longer exists" }]
        }"#;
        let data =
            decode::<GraphQlResponse<HashMap<String, Option<ConnectionPage<ThreadComment>>>>>(
                response,
            )
            .unwrap()
            .into_data(true)
            .unwrap();
        let thread = data["t0"].as_ref().unwrap().page.as_ref().unwrap();
        assert_eq!(
            thread.iter().next().unwrap().diff_hunk.as_deref(),
            Some("@@ -1 +1 @@")
        );
        assert_eq!(
            thread.iter().next().unwrap().database_id,
            Some(3_000_000_033)
        );
        assert!(data["t1"].is_none());
        assert!(
            data["t2"]
                .as_ref()
                .unwrap()
                .page
                .as_ref()
                .unwrap()
                .nodes
                .is_empty()
        );

        let failure = br#"{"data":null,"errors":[{"message":"Access denied"}]}"#;
        assert_eq!(
            decode::<GraphQlResponse<String>>(failure)
                .unwrap()
                .into_data(true)
                .unwrap_err()
                .0,
            "GitHub: Access denied"
        );
    }

    #[test]
    fn detail_keeps_fetched_pages_when_a_cursor_repeats() {
        let page = |node, cursor: &str| Nodes {
            nodes: vec![Some(node)],
            page_info: Some(PageInfo {
                has_next_page: true,
                end_cursor: Some(cursor.to_string()),
            }),
        };
        let mut nodes = page(1, "first");
        assert!(nodes.append(page(2, "second"), "first"));
        assert!(!nodes.append(page(2, "second"), "second"));
        assert_eq!(nodes.iter().copied().collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn list_discards_duplicate_cursor_and_caps_incremental_pages() {
        let connection = |index: usize| Counted {
            total_count: 5_000,
            connection: Nodes {
                nodes: vec![Some(index)],
                page_info: Some(PageInfo {
                    has_next_page: true,
                    end_cursor: Some(index.to_string()),
                }),
            },
        };
        let mut list = connection(0).into_page(None);
        assert!(connection(0).into_page(Some("0")).items.is_empty());
        for index in 1..MAX_PAGES {
            assert!(list.next.is_some());
            list.append(connection(index).into_page(Some(&(index - 1).to_string())));
        }
        assert!(list.next.is_none());
        assert_eq!(list.items.len(), MAX_PAGES);
        assert_eq!(list.total, 5_000);
    }

    #[test]
    fn initial_pull_query_caps_threads_and_requests_review_metadata() {
        let query = pull_detail_query();
        assert!(query.contains("reviewThreads(first: 50)"));
        assert!(query.contains("comments(first: 20)"));
        assert!(query.contains("originalLine"));
        assert!(query.contains("diffHunk"));
        assert!(query.contains("viewerViewedState"));
        assert!(query.contains("workflowRun { databaseId resourcePath }"));
    }

    #[test]
    fn rate_limits_track_reset_and_secondary_cooldown() {
        let mut rate = RateLimitSnapshot::default();
        let mut headers = ureq::http::HeaderMap::new();
        headers.insert("x-ratelimit-remaining", "9".parse().unwrap());
        headers.insert("x-ratelimit-limit", "100".parse().unwrap());
        headers.insert("x-ratelimit-reset", "200".parse().unwrap());
        headers.insert("x-ratelimit-resource", "graphql".parse().unwrap());
        rate.observe(200, &headers, 110);
        assert_eq!(rate.resources["graphql"].remaining, 9);
        assert_eq!(rate.paused_until(115, true), Some(200));
        assert_eq!(rate.paused_until(115, false), None);

        headers.clear();
        headers.insert("retry-after", "100".parse().unwrap());
        rate.observe(403, &headers, 120);
        assert_eq!(rate.paused_until(199, false), Some(220));
        assert_eq!(rate.paused_until(220, true), None);
        assert!(rate_limit_error(220).0.contains("220"));

        headers.insert("retry-after", u64::MAX.to_string().parse().unwrap());
        headers.insert("x-ratelimit-reset", u64::MAX.to_string().parse().unwrap());
        headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
        headers.insert("x-ratelimit-resource", "graphql".parse().unwrap());
        rate.observe(429, &headers, 220);
        assert_eq!(rate.resources["graphql"].reset_at, 3_820);
        assert_eq!(rate.paused_until(220, false), Some(3_820));
        assert_eq!(rate.paused_until(3_820, false), None);
    }

    #[test]
    fn cancelled_and_cross_host_clients_reject_requests_before_io() {
        let client = Client::new(SecretToken::new("test".into()));
        let mut repo = RepoRef::new("owner", "repo");
        repo.host = "tenant.ghe.com".into();
        assert!(
            client
                .pull(&repo, 1)
                .unwrap_err()
                .0
                .contains("Sign in to tenant.ghe.com")
        );
        let client = client.with_cancel(Arc::new(AtomicBool::new(true)));
        repo.host = "github.com".into();
        assert_eq!(
            client.pull(&repo, 1).unwrap_err().0,
            "GitHub request cancelled"
        );
    }

    #[test]
    fn comment_payload_supplies_ids_and_author_avatar() {
        let response = br#"{
            "id": 42, "node_id": "node42", "body": "hello", "created_at": "today",
            "user": { "login": "octo", "avatar_url": "https://example.test/avatar" }
        }"#;
        let comment: Comment = decode::<RestComment>(response).unwrap().into();
        assert_eq!(comment.id, "node42");
        assert_eq!(comment.database_id, Some(42));
        assert_eq!(
            comment.author.unwrap().avatar_url.as_deref(),
            Some("https://example.test/avatar")
        );
    }

    #[test]
    fn detail_caches_are_bounded_and_invalidate_a_single_entry() {
        let client = Client::new(SecretToken::new("test".into()));
        let repo = RepoRef::new("owner", "repo");
        let page = PullPage {
            merge_commit_allowed: false,
            squash_merge_allowed: false,
            rebase_merge_allowed: true,
            viewer_permission: None,
            pull_request: None,
        };
        for number in 0..65 {
            client.details.lock().unwrap().pulls.put(
                (repo.clone(), number),
                Cached {
                    value: page.clone(),
                    updated_at: Instant::now(),
                },
            );
        }
        assert!(client.cached_pull(&repo, 0).is_none());
        assert!(client.clone().cached_pull(&repo, 1).is_some());
        client.invalidate_pull(&repo, 1);
        assert!(client.cached_pull(&repo, 1).is_none());
        assert!(client.cached_pull(&repo, 2).is_some());
    }

    #[test]
    fn check_contexts_of_both_kinds_deserialize() {
        let nodes: Nodes<CheckContext> = serde_json::from_value(json!({ "nodes": [
            { "__typename": "CheckRun", "name": "build", "status": "COMPLETED",
              "conclusion": "FAILURE", "detailsUrl": "https://example.com/run",
              "checkSuite": { "workflowRun": { "databaseId": null,
                  "resourcePath": "/octo/repo/actions/runs/12345678901" } } },
            { "__typename": "StatusContext", "context": "ci/legacy", "state": "PENDING",
              "targetUrl": null, "description": "Waiting" },
            null
        ]}))
        .unwrap();
        let contexts: Vec<&CheckContext> = nodes.iter().collect();
        assert_eq!(contexts.len(), 2);
        assert_eq!(contexts[0].outcome(), CheckOutcome::Failed);
        assert_eq!(contexts[0].workflow_run_id(), Some(12_345_678_901));
        assert_eq!(contexts[0].url(), Some("https://example.com/run"));
        assert_eq!(contexts[1].name(), "ci/legacy");
        assert_eq!(contexts[1].outcome(), CheckOutcome::Pending);
        assert_eq!(contexts[1].detail(), "Waiting");
    }

    #[test]
    fn a_range_comment_names_its_start_on_the_same_side() {
        let draft = DraftComment {
            path: "src/lib.rs".into(),
            left: false,
            line: 12,
            start_line: Some(10),
            body: "Why?".into(),
        };
        let value = draft.to_json();
        assert_eq!(value["side"], "RIGHT");
        assert_eq!(value["start_line"], 10);
        assert_eq!(value["start_side"], "RIGHT");
        let single = DraftComment {
            start_line: Some(12),
            ..draft
        };
        assert!(single.to_json().get("start_line").is_none());
    }

    #[test]
    fn failures_carry_github_s_message_and_details() {
        let value = json!({ "message": "Validation Failed",
            "errors": [{ "message": "A pull request already exists" }] });
        assert_eq!(
            describe_failure(422, &value),
            "GitHub: Validation Failed: A pull request already exists (422)."
        );
    }
}
