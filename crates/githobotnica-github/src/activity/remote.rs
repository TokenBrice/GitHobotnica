//! Read watched branch tips and their checks in one request per repository.

use std::collections::HashMap;
use std::fmt::Write;

use gitcomet_core::branch_name::is_valid_branch_name;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{
    ApiError, CheckOutcome, Client, HeadRepository, Nodes, RepoRef, Result, RollupState,
};

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Snapshot {
    pub(super) oid: String,
    pub(super) subject: String,
    pub(super) committed_at: String,
    pub(super) author: String,
    pub(super) checks: Option<CheckOutcome>,
    pub(super) pull: Option<Pull>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Pull {
    pub(super) number: u64,
    pub(super) state: String,
    pub(super) title: String,
    pub(super) repo: RepoRef,
    pub(super) url: String,
}

pub(super) fn fetch(
    client: &Client,
    repo: &RepoRef,
    branches: &[String],
) -> Result<HashMap<String, Snapshot>> {
    if branches.is_empty() {
        return Ok(HashMap::new());
    }
    let (document, variables) = request(repo, branches)?;
    let data: Data = client.query(repo, &document, variables)?;
    data.snapshots(repo, branches)
}

const FIELDS: &str = r#"
fragment Branch on Ref {
  target {
    ... on Commit {
      oid messageHeadline committedDate author { name }
      statusCheckRollup { state }
    }
  }
  associatedPullRequests(first: 10, orderBy: {field: UPDATED_AT, direction: DESC}) {
    nodes {
      number state title url headRefName headRefOid
      headRepository { nameWithOwner }
      repository { nameWithOwner }
    }
  }
}"#;

fn request(repo: &RepoRef, branches: &[String]) -> Result<(String, Value)> {
    if branches.len() > 20 || branches.iter().any(|name| !is_valid_branch_name(name)) {
        return Err(ApiError("Expected at most 20 valid branch names".into()));
    }
    if repo.host.is_empty()
        || [&repo.owner, &repo.name].iter().any(|part| {
            matches!(part.as_str(), "" | "." | "..")
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
    {
        return Err(ApiError("Invalid GitHub repository".into()));
    }

    let mut document = String::from("query Activity($owner: String!, $name: String!");
    let mut fields = String::new();
    let mut variables = json!({"owner": repo.owner, "name": repo.name});
    for (i, branch) in branches.iter().enumerate() {
        write!(document, ", $ref{i}: String!").unwrap();
        write!(fields, " b{i}: ref(qualifiedName: $ref{i}) {{ ...Branch }}").unwrap();
        variables[format!("ref{i}")] = json!(format!("refs/heads/{branch}"));
    }
    write!(
        document,
        ") {{ repository(owner: $owner, name: $name) {{ {fields} }} }}{FIELDS}"
    )
    .unwrap();
    Ok((document, variables))
}

#[derive(Deserialize)]
struct Data {
    repository: Option<HashMap<String, Option<Branch>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Branch {
    target: Option<Commit>,
    associated_pull_requests: Nodes<Candidate>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    oid: String,
    message_headline: String,
    committed_date: String,
    author: Option<Author>,
    status_check_rollup: Option<RollupState>,
}

#[derive(Deserialize)]
struct Author {
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    number: u64,
    state: String,
    title: String,
    url: String,
    head_ref_name: String,
    head_ref_oid: String,
    head_repository: Option<HeadRepository>,
    repository: HeadRepository,
}

impl Data {
    fn snapshots(self, repo: &RepoRef, branches: &[String]) -> Result<HashMap<String, Snapshot>> {
        let source = repo.slug();
        let mut refs = self
            .repository
            .ok_or_else(|| ApiError(format!("{source} is not visible to this account")))?;
        let mut snapshots = HashMap::new();
        for (i, name) in branches.iter().enumerate() {
            let entry = refs
                .remove(&format!("b{i}"))
                .ok_or_else(|| ApiError("Incomplete branch response".into()))?;
            let Some(Branch {
                target: Some(commit),
                associated_pull_requests,
            }) = entry
            else {
                continue;
            };
            let pull = associated_pull_requests
                .nodes
                .into_iter()
                .flatten()
                .filter(|pr| {
                    pr.head_ref_name == *name
                        && pr.head_ref_oid == commit.oid
                        && pr
                            .head_repository
                            .as_ref()
                            .is_some_and(|head| head.name_with_owner.eq_ignore_ascii_case(&source))
                })
                .min_by_key(|pr| match pr.state.as_str() {
                    "OPEN" => 0,
                    "MERGED" => 1,
                    _ => 2,
                })
                .and_then(|pr| {
                    // A PR from a fork belongs to its destination repository.
                    let (owner, name) = pr.repository.name_with_owner.split_once('/')?;
                    Some(Pull {
                        number: pr.number,
                        state: pr.state,
                        title: pr.title,
                        repo: RepoRef {
                            host: repo.host.clone(),
                            owner: owner.into(),
                            name: name.into(),
                        },
                        url: pr.url,
                    })
                });
            snapshots.insert(
                name.clone(),
                Snapshot {
                    oid: commit.oid,
                    subject: commit.message_headline,
                    committed_at: commit.committed_date,
                    author: commit
                        .author
                        .and_then(|author| author.name)
                        .unwrap_or_default(),
                    checks: commit
                        .status_check_rollup
                        .map(|rollup| CheckOutcome::of_rollup(&rollup.state)),
                    pull,
                },
            );
        }
        Ok(snapshots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_refs_are_variables_and_batches_are_bounded() {
        let repo = RepoRef::new("me", "fork");
        let (doc, vars) = request(&repo, &["topic/$one".into(), "main".into()]).unwrap();
        assert!(!doc.contains("topic"));
        assert!(doc.contains("b1: ref(qualifiedName: $ref1)"));
        assert_eq!(vars["ref0"], "refs/heads/topic/$one");
        assert_eq!(vars["ref1"], "refs/heads/main");
        assert!(request(&repo, &["a..b".into()]).is_err());
        let names: Vec<_> = (0..21).map(|n| format!("topic-{n}")).collect();
        assert!(request(&repo, &names[..20]).is_ok());
        assert!(request(&repo, &names).is_err());
    }

    fn candidate(number: u64, state: &str) -> Value {
        json!({
            "number": number, "state": state, "title": "Change",
            "url": format!("https://github.com/team/project/pull/{number}"),
            "headRefName": "topic", "headRefOid": "abc",
            "headRepository": {"nameWithOwner": "Me/Fork"},
            "repository": {"nameWithOwner": "team/project"}
        })
    }

    fn snapshots(nodes: Vec<Value>) -> HashMap<String, Snapshot> {
        let data: Data = serde_json::from_value(json!({"repository": {
            "b0": null,
            "b1": {
                "target": {"oid": "abc", "messageHeadline": "Change",
                    "committedDate": "2026-05-01T12:00:00Z", "author": null,
                    "statusCheckRollup": {"state": "FAILURE"}},
                "associatedPullRequests": {"nodes": nodes}
            }
        }}))
        .unwrap();
        data.snapshots(
            &RepoRef::new("me", "fork"),
            &["gone".into(), "topic".into()],
        )
        .unwrap()
    }

    #[test]
    fn exact_fork_head_prefers_open_then_merged_and_preserves_destination() {
        let mut pulls = vec![candidate(1, "CLOSED"), candidate(2, "MERGED")];
        assert_eq!(
            snapshots(pulls.clone())["topic"]
                .pull
                .as_ref()
                .unwrap()
                .number,
            2
        );
        pulls.push(candidate(3, "OPEN"));
        let result = snapshots(pulls);
        let pull = result["topic"].pull.as_ref().unwrap();
        assert_eq!(pull.number, 3);
        assert_eq!(pull.repo, RepoRef::new("team", "project"));
    }

    #[test]
    fn unrelated_pulls_do_not_hide_checks_or_create_missing_branches() {
        let mut stale = candidate(1, "OPEN");
        stale["headRefOid"] = json!("def");
        let mut other = candidate(2, "OPEN");
        other["headRepository"]["nameWithOwner"] = json!("someone/fork");
        let mut renamed = candidate(3, "OPEN");
        renamed["headRefName"] = json!("Topic");
        let result = snapshots(vec![stale, other, renamed, Value::Null]);
        assert!(!result.contains_key("gone"));
        assert!(result["topic"].pull.is_none());
        assert_eq!(result["topic"].checks, Some(CheckOutcome::Failed));
    }

    #[test]
    fn unavailable_repo_is_an_error() {
        let data = Data { repository: None };
        assert!(
            data.snapshots(&RepoRef::new("me", "fork"), &["main".into()])
                .is_err()
        );
    }
}
