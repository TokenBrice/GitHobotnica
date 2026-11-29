//! GitHub's GraphQL and REST APIs over a blocking client. Every call blocks,
//! so views run them on the background executor.

use crate::auth::SecretToken;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const API_ROOT: &str = "https://api.github.com";

/// A repository on github.com.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoRef {
    pub owner: String,
    pub name: String,
}

impl RepoRef {
    pub fn new(owner: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            owner: owner.into(),
            name: name.into(),
        }
    }

    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    pub fn web_url(&self) -> String {
        format!("https://github.com/{}/{}", self.owner, self.name)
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
    token: Arc<SecretToken>,
    session: u64,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print the token.
        f.write_str("Client")
    }
}

#[derive(Clone, Copy)]
enum Method {
    Post,
    Put,
    Patch,
}

impl Client {
    pub fn new(token: SecretToken) -> Self {
        static SESSION: AtomicU64 = AtomicU64::new(0);
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            agent,
            token: Arc::new(token),
            session: SESSION.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub fn token(&self) -> &str {
        self.token.expose()
    }

    pub fn session(&self) -> u64 {
        self.session
    }

    fn decorate<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        request
            .header("Authorization", format!("Bearer {}", self.token()))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", user_agent())
    }

    fn send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let url = format!("{API_ROOT}{path}");
        let payload = body.map(Value::to_string).unwrap_or_default();
        let response = match method {
            Method::Post => self
                .decorate(self.agent.post(&url))
                .header("Content-Type", "application/json")
                .send(payload.as_bytes()),
            Method::Put => self
                .decorate(self.agent.put(&url))
                .header("Content-Type", "application/json")
                .send(payload.as_bytes()),
            Method::Patch => self
                .decorate(self.agent.patch(&url))
                .header("Content-Type", "application/json")
                .send(payload.as_bytes()),
        };
        let mut response =
            response.map_err(|error| fail(format!("Could not reach GitHub: {error}")))?;
        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .read_to_string()
            .map_err(|error| fail(format!("Could not read GitHub's answer: {error}")))?;
        let value = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).map_err(|error| {
                fail(format!(
                    "GitHub sent an unreadable answer ({status}): {error}"
                ))
            })?
        };
        if !(200..300).contains(&status) {
            return Err(fail(describe_failure(status, &value)));
        }
        Ok(value)
    }

    fn graphql<T: DeserializeOwned>(&self, query: &str, variables: Value) -> Result<T> {
        let body = json!({ "query": query, "variables": variables });
        let value = self.send(Method::Post, "/graphql", Some(&body))?;
        if let Some(errors) = value.get("errors").and_then(Value::as_array)
            && !errors.is_empty()
        {
            let messages: Vec<&str> = errors
                .iter()
                .filter_map(|error| error.get("message").and_then(Value::as_str))
                .collect();
            return Err(fail(format!("GitHub: {}", messages.join("; "))));
        }
        let data = value.get("data").cloned().unwrap_or(Value::Null);
        serde_json::from_value(data)
            .map_err(|error| fail(format!("Unexpected answer from GitHub: {error}")))
    }

    /// Runs a GraphQL document and hands back its `data` as JSON.
    pub fn query(&self, document: &str, variables: Value) -> Result<Value> {
        self.graphql(document, variables)
    }

    /// The signed-in user.
    pub fn viewer(&self) -> Result<String> {
        if let Some(error) = self.token.discovery_error() {
            return Err(fail(error));
        }
        #[derive(Deserialize)]
        struct Data {
            viewer: Actor,
        }
        let data: Data = self.graphql("query { viewer { login } }", json!({}))?;
        Ok(data.viewer.login)
    }

    pub fn search_pulls(
        &self,
        repo: &RepoRef,
        filter: PullFilter,
        after: Option<&str>,
    ) -> Result<Page<PullSummary>> {
        let query = format!(
            "repo:{} is:pr {} sort:updated-desc",
            repo.slug(),
            filter.qualifiers()
        );
        self.search(&query, &PULL_SEARCH.replace("SUMMARY", PULL_SUMMARY), after)
    }

    pub fn search_issues(
        &self,
        repo: &RepoRef,
        filter: IssueFilter,
        after: Option<&str>,
    ) -> Result<Page<IssueSummary>> {
        let query = format!(
            "repo:{} is:issue {} sort:updated-desc",
            repo.slug(),
            filter.qualifiers()
        );
        self.search(
            &query,
            &ISSUE_SEARCH.replace("SUMMARY", ISSUE_SUMMARY),
            after,
        )
    }

    fn search<T: DeserializeOwned>(
        &self,
        query: &str,
        document: &str,
        after: Option<&str>,
    ) -> Result<Page<T>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Search<T> {
            issue_count: u64,
            #[serde(flatten)]
            nodes: Nodes<T>,
        }
        #[derive(Deserialize)]
        struct Data<T> {
            search: Search<T>,
        }
        let data: Data<T> = self.graphql(document, json!({ "q": query, "after": after }))?;
        let next = data.search.nodes.next();
        Ok(Page {
            items: data.search.nodes.nodes.into_iter().flatten().collect(),
            total: data.search.issue_count,
            next,
        })
    }

    /// Fetches the pages of connection `field` of node `id` (a `typename`)
    /// after the one in `connection`, appending them to it.
    fn rest<T: DeserializeOwned>(
        &self,
        id: &str,
        typename: &str,
        field: &str,
        selection: &str,
        connection: &mut Nodes<T>,
    ) -> Result<()> {
        let mut after = connection.next();
        while let Some(cursor) = after {
            let query = format!(
                "query($id: ID!, $after: String) {{ node(id: $id) {{ ... on {typename} {{ \
                 {field}(first: 100, after: $after) {{ {PAGE_INFO} nodes {{ {selection} }} }} }} }} }}"
            );
            let data: Value = self.graphql(&query, json!({ "id": id, "after": cursor }))?;
            let page: Nodes<T> = serde_json::from_value(data["node"][field].clone())
                .map_err(|error| fail(format!("Unexpected answer from GitHub: {error}")))?;
            after = page.next();
            connection.nodes.extend(page.nodes);
        }
        connection.page_info = None;
        Ok(())
    }

    /// The open pull requests whose head is `branch`, newest first.
    pub fn pulls_for_branch(&self, repo: &RepoRef, branch: &str) -> Result<Vec<PullSummary>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repository {
            pull_requests: Nodes<PullSummary>,
        }
        let data: RepositoryData<Repository> = self.graphql(
            &BRANCH_PULLS.replace("SUMMARY", PULL_SUMMARY),
            json!({ "owner": repo.owner, "name": repo.name, "head": branch }),
        )?;
        let repository = data
            .repository
            .ok_or_else(|| fail(format!("{} is not visible to this account", repo.slug())))?;
        Ok(repository
            .pull_requests
            .nodes
            .into_iter()
            .flatten()
            .collect())
    }

    /// A pull request with all of its comments, reviews, threads and checks,
    /// however many pages they take.
    pub fn pull(&self, repo: &RepoRef, number: u64) -> Result<PullPage> {
        let data: RepositoryData<PullPage> = self.graphql(
            &pull_detail_query(),
            json!({ "owner": repo.owner, "name": repo.name, "number": number }),
        )?;
        let mut page = data
            .repository
            .ok_or_else(|| fail(format!("{} is not visible to this account", repo.slug())))?;
        if let Some(pull) = page.pull_request.as_mut() {
            let id = pull.id.clone();
            self.rest(
                &id,
                "PullRequest",
                "comments",
                COMMENT_FIELDS,
                &mut pull.comments,
            )?;
            self.rest(
                &id,
                "PullRequest",
                "reviews",
                REVIEW_FIELDS,
                &mut pull.reviews,
            )?;
            self.rest(
                &id,
                "PullRequest",
                "reviewRequests",
                REVIEW_REQUEST_FIELDS,
                &mut pull.review_requests,
            )?;
            self.rest(
                &id,
                "PullRequest",
                "reviewThreads",
                &thread_fields(),
                &mut pull.review_threads,
            )?;
            for thread in pull.review_threads.nodes.iter_mut().flatten() {
                let id = thread.id.clone();
                self.rest(
                    &id,
                    "PullRequestReviewThread",
                    "comments",
                    THREAD_COMMENT_FIELDS,
                    &mut thread.comments,
                )?;
            }
            let rollup = pull
                .last_commit
                .nodes
                .iter_mut()
                .flatten()
                .next()
                .and_then(|node| node.commit.status_check_rollup.as_mut());
            if let Some(rollup) = rollup {
                let id = rollup.id.clone();
                self.rest(
                    &id,
                    "StatusCheckRollup",
                    "contexts",
                    CHECK_FIELDS,
                    &mut rollup.contexts,
                )?;
            }
        }
        Ok(page)
    }

    pub fn issue(&self, repo: &RepoRef, number: u64) -> Result<IssueDetail> {
        #[derive(Deserialize)]
        struct Repository {
            issue: Option<IssueDetail>,
        }
        let data: RepositoryData<Repository> = self.graphql(
            &issue_detail_query(),
            json!({ "owner": repo.owner, "name": repo.name, "number": number }),
        )?;
        let mut issue = data
            .repository
            .and_then(|repository| repository.issue)
            .ok_or_else(|| fail(format!("Issue #{number} was not found")))?;
        let id = issue.id.clone();
        self.rest(
            &id,
            "Issue",
            "comments",
            COMMENT_FIELDS,
            &mut issue.comments,
        )?;
        self.rest(&id, "Issue", "labels", "name color", &mut issue.labels)?;
        self.rest(&id, "Issue", "assignees", "login", &mut issue.assignees)?;
        Ok(issue)
    }

    /// Comments on an issue or a pull request's conversation.
    pub fn comment(&self, repo: &RepoRef, number: u64, body: &str) -> Result<()> {
        self.send(
            Method::Post,
            &format!("/repos/{}/issues/{number}/comments", repo.slug()),
            Some(&json!({ "body": body })),
        )
        .map(drop)
    }

    pub fn create_pull(&self, repo: &RepoRef, pull: &NewPull) -> Result<Created> {
        let value = self.send(
            Method::Post,
            &format!("/repos/{}/pulls", repo.slug()),
            Some(&json!({
                "title": pull.title,
                "body": pull.body,
                "head": pull.head,
                "base": pull.base,
                "draft": pull.draft,
            })),
        )?;
        created(value)
    }

    pub fn create_issue(&self, repo: &RepoRef, title: &str, body: &str) -> Result<Created> {
        let value = self.send(
            Method::Post,
            &format!("/repos/{}/issues", repo.slug()),
            Some(&json!({ "title": title, "body": body })),
        )?;
        created(value)
    }

    pub fn set_issue_open(&self, repo: &RepoRef, number: u64, open: bool) -> Result<()> {
        self.send(
            Method::Patch,
            &format!("/repos/{}/issues/{number}", repo.slug()),
            Some(&json!({ "state": if open { "open" } else { "closed" } })),
        )
        .map(drop)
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
        self.send(
            Method::Put,
            &format!("/repos/{}/pulls/{number}/merge", repo.slug()),
            Some(&body),
        )
        .map(drop)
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
        self.send(
            Method::Post,
            &format!("/repos/{}/pulls/{number}/reviews", repo.slug()),
            Some(&json!({
                "commit_id": commit_id,
                "event": event.api_name(),
                "body": body,
                "comments": comments,
            })),
        )
        .map(drop)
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
        self.send(
            Method::Post,
            &format!("/repos/{}/pulls/{number}/comments", repo.slug()),
            Some(&body),
        )
        .map(drop)
    }

    /// Replies in the thread that `comment_id` (a database id) starts.
    pub fn reply(&self, repo: &RepoRef, number: u64, comment_id: u64, body: &str) -> Result<()> {
        self.send(
            Method::Post,
            &format!(
                "/repos/{}/pulls/{number}/comments/{comment_id}/replies",
                repo.slug()
            ),
            Some(&json!({ "body": body })),
        )
        .map(drop)
    }

    pub fn set_thread_resolved(&self, thread_id: &str, resolved: bool) -> Result<()> {
        let mutation = if resolved {
            "mutation($id: ID!) { resolveReviewThread(input: {threadId: $id}) { thread { id } } }"
        } else {
            "mutation($id: ID!) { unresolveReviewThread(input: {threadId: $id}) { thread { id } } }"
        };
        self.graphql::<Value>(mutation, json!({ "id": thread_id }))
            .map(drop)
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

fn created(value: Value) -> Result<Created> {
    serde_json::from_value(value)
        .map_err(|error| fail(format!("Unexpected answer from GitHub: {error}")))
}

#[derive(Deserialize)]
struct RepositoryData<T> {
    repository: Option<T>,
}

/// A GraphQL connection's nodes; GitHub sends `null` for deleted ones.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Nodes<T> {
    #[serde(default = "Vec::new")]
    pub nodes: Vec<Option<T>>,
    /// Present when the query asked for it; `None` once every page is in.
    #[serde(default)]
    pub page_info: Option<PageInfo>,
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

    /// The cursor of the next page, if there is one.
    fn next(&self) -> Option<String> {
        self.page_info
            .as_ref()
            .filter(|page| page.has_next_page)
            .and_then(|page| page.end_cursor.clone())
    }
}

/// One page of search results.
#[derive(Clone, Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// How many results the search has in all (GitHub serves the first 1000).
    pub total: u64,
    /// The cursor of the next page, if there is one.
    pub next: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Actor {
    pub login: String,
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
}

impl PullFilter {
    pub const ALL: [Self; 4] = [Self::Open, Self::Mine, Self::ReviewRequested, Self::Closed];

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Mine => "Mine",
            Self::ReviewRequested => "To review",
            Self::Closed => "Closed",
        }
    }

    fn qualifiers(self) -> &'static str {
        match self {
            Self::Open => "is:open",
            Self::Mine => "is:open author:@me",
            Self::ReviewRequested => "is:open review-requested:@me",
            Self::Closed => "is:closed",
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

const PULL_SUMMARY: &str = "number title url state isDraft updatedAt headRefName baseRefName     reviewDecision author { login } headRepositoryOwner { login } comments { totalCount }     commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }";

const PULL_SEARCH: &str = "query($q: String!, $after: String) { \
    search(query: $q, type: ISSUE, first: 50, after: $after) { issueCount \
    pageInfo { hasNextPage endCursor } nodes { ... on PullRequest { SUMMARY } } } }";

const BRANCH_PULLS: &str = "query($owner: String!, $name: String!, $head: String!) {     repository(owner: $owner, name: $name) { pullRequests(headRefName: $head, states: [OPEN],     first: 5, orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { SUMMARY } } } }";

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
    pub head_repository_owner: Option<Actor>,
    pub comments: TotalCount,
    pub commits: Nodes<CommitNode<RollupCommit>>,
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
const COMMENT_FIELDS: &str = "id author { login } body createdAt";
const REVIEW_FIELDS: &str = "id author { login } body state submittedAt";
const REVIEW_REQUEST_FIELDS: &str =
    "requestedReviewer { ... on User { login } ... on Team { name } }";
const THREAD_COMMENT_FIELDS: &str = "id databaseId author { login } body createdAt";
const CHECK_FIELDS: &str = "__typename \
    ... on CheckRun { name status conclusion detailsUrl } \
    ... on StatusContext { context state targetUrl description }";

fn thread_fields() -> String {
    format!(
        "id isResolved isOutdated path line startLine diffSide \
         comments(first: 100) {{ {PAGE_INFO} nodes {{ {THREAD_COMMENT_FIELDS} }} }}"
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
         isCrossRepository author {{ login }} headRepositoryOwner {{ login }} \
         commitCount: commits {{ totalCount }} \
         reviewRequests(first: 100) {{ {PAGE_INFO} nodes {{ {REVIEW_REQUEST_FIELDS} }} }} \
         comments(first: 100) {{ {PAGE_INFO} nodes {{ {COMMENT_FIELDS} }} }} \
         reviews(first: 100) {{ {PAGE_INFO} nodes {{ {REVIEW_FIELDS} }} }} \
         reviewThreads(first: 100) {{ {PAGE_INFO} nodes {{ {threads} }} }} \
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
    pub start_line: Option<u32>,
    /// LEFT (the base) or RIGHT (the head).
    pub diff_side: String,
    pub comments: Nodes<ThreadComment>,
}

impl ReviewThread {
    pub fn is_left(&self) -> bool {
        self.diff_side == "LEFT"
    }

    /// The database id of the comment that started the thread, which replies name.
    pub fn first_comment_id(&self) -> Option<u64> {
        self.comments
            .iter()
            .next()
            .map(|comment| comment.database_id)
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
    pub database_id: u64,
    pub author: Option<Actor>,
    pub body: String,
    pub created_at: String,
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
    },
    StatusContext {
        context: String,
        /// SUCCESS, FAILURE, ERROR, PENDING or EXPECTED.
        state: String,
        target_url: Option<String>,
        description: Option<String>,
    },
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

const ISSUE_SUMMARY: &str = "number title url state updatedAt author { login }     comments { totalCount } labels(first: 10) { nodes { name color } }";

const ISSUE_SEARCH: &str = "query($q: String!, $after: String) { \
    search(query: $q, type: ISSUE, first: 50, after: $after) { issueCount \
    pageInfo { hasNextPage endCursor } nodes { ... on Issue { SUMMARY } } } }";

fn issue_detail_query() -> String {
    format!(
        "query($owner: String!, $name: String!, $number: Int!) {{ \
         repository(owner: $owner, name: $name) {{ issue(number: $number) {{ \
         id number title body url state createdAt viewerCanUpdate author {{ login }} \
         labels(first: 100) {{ {PAGE_INFO} nodes {{ name color }} }} \
         assignees(first: 100) {{ {PAGE_INFO} nodes {{ login }} }} \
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
#[derive(Clone, Debug, PartialEq, Eq)]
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
    fn check_contexts_of_both_kinds_deserialize() {
        let nodes: Nodes<CheckContext> = serde_json::from_value(json!({ "nodes": [
            { "__typename": "CheckRun", "name": "build", "status": "COMPLETED",
              "conclusion": "FAILURE", "detailsUrl": "https://example.com/run" },
            { "__typename": "StatusContext", "context": "ci/legacy", "state": "PENDING",
              "targetUrl": null, "description": "Waiting" },
            null
        ]}))
        .unwrap();
        let contexts: Vec<&CheckContext> = nodes.iter().collect();
        assert_eq!(contexts.len(), 2);
        assert_eq!(contexts[0].outcome(), CheckOutcome::Failed);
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
