//! Minimal helpers around the GitHub CLI (`gh`).
//!
//! This module provides low-level access to the GitHub CLI for operations
//! the REST client does not cover well.

use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    io::Write,
    path::Path,
    process::Command,
};

use chrono::{DateTime, Utc};
use db::models::merge::MergeStatus;
use serde::Deserialize;
use tempfile::NamedTempFile;
use thiserror::Error;
use url::Url;
use utils::{command_ext::NoWindowExt, shell::resolve_executable_path_blocking};

use crate::types::{
    CiStatus, CreatePrRequest, PrComment, PrCommentAuthor, PrReviewComment, PullRequestDetail,
    ReviewCommentUser,
};

#[derive(Debug, Clone)]
pub struct GitHubRepoInfo {
    pub owner: String,
    pub repo_name: String,
    /// GitHub hostname (e.g., "github.com" or enterprise hostname)
    pub hostname: Option<String>,
}

impl GitHubRepoInfo {
    pub fn repo_spec(&self) -> String {
        match &self.hostname {
            Some(host) => format!("{}/{}/{}", host, self.owner, self.repo_name),
            None => format!("{}/{}", self.owner, self.repo_name),
        }
    }
}

#[derive(Deserialize)]
struct GhRepoViewResponse {
    owner: GhRepoOwner,
    name: String,
    url: String,
}

#[derive(Deserialize)]
struct GhRepoOwner {
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhCommentResponse {
    id: String,
    author: Option<GhUserLogin>,
    #[serde(default)]
    author_association: String,
    #[serde(default)]
    body: String,
    created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    url: String,
}

#[derive(Deserialize)]
struct GhCommentsWrapper {
    comments: Vec<GhCommentResponse>,
}

#[derive(Deserialize)]
struct GhUserLogin {
    login: Option<String>,
}

#[derive(Deserialize)]
struct GhReviewCommentResponse {
    id: i64,
    user: Option<GhUserLogin>,
    #[serde(default)]
    body: String,
    created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    path: String,
    line: Option<i64>,
    side: Option<String>,
    #[serde(default)]
    diff_hunk: String,
    #[serde(default)]
    author_association: String,
}

#[derive(Deserialize)]
struct GhMergeCommit {
    oid: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPrResponse {
    number: i64,
    url: String,
    #[serde(default)]
    state: String,
    merged_at: Option<DateTime<Utc>>,
    merge_commit: Option<GhMergeCommit>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    base_ref_name: Option<String>,
    #[serde(default)]
    head_ref_name: Option<String>,
    #[serde(default)]
    updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    status_check_rollup: Vec<GhCheck>,
    /// `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED`, or empty when the
    /// base branch doesn't require reviews.
    #[serde(default)]
    review_decision: Option<String>,
    /// `None` when the request didn't ask for reviews (e.g. the list calls),
    /// so unfetched review state isn't mistaken for "not approved".
    #[serde(default)]
    reviews: Option<Vec<GhReview>>,
}

/// One entry of `reviews`, oldest first.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhReview {
    #[serde(default)]
    author: Option<GhReviewAuthor>,
    #[serde(default)]
    author_association: Option<String>,
    #[serde(default)]
    state: String,
}

#[derive(Deserialize)]
struct GhReviewAuthor {
    #[serde(default)]
    login: String,
}

impl GhReview {
    /// Automated reviewers (e.g. CodeRabbit) are not people whose verdict
    /// should mark a PR as reviewed.
    fn is_bot(&self) -> bool {
        self.author_association.as_deref() == Some("NONE")
            || self
                .author
                .as_ref()
                .is_some_and(|a| a.login.ends_with("[bot]"))
    }
}

/// One entry of `statusCheckRollup`: a CheckRun (`status`/`conclusion`) or a
/// commit StatusContext (`state`).
#[derive(Deserialize)]
struct GhCheck {
    status: Option<String>,
    conclusion: Option<String>,
    state: Option<String>,
}

fn ci_status_from_rollup(checks: &[GhCheck]) -> Option<CiStatus> {
    if checks.is_empty() {
        return None;
    }
    let mut pending = false;
    for c in checks {
        let result = c
            .conclusion
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(c.state.as_deref())
            .unwrap_or("")
            .to_ascii_uppercase();
        let running = c.status.as_deref().is_some_and(|s| s != "COMPLETED");
        match result.as_str() {
            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "STARTUP_FAILURE"
            | "ACTION_REQUIRED" => return Some(CiStatus::Failing),
            "SUCCESS" | "NEUTRAL" | "SKIPPED" if !running => {}
            _ => pending = true,
        }
    }
    Some(if pending {
        CiStatus::Pending
    } else {
        CiStatus::Passing
    })
}

#[derive(Debug, Error)]
pub enum GhCliError {
    #[error("GitHub CLI (`gh`) executable not found or not runnable")]
    NotAvailable,
    #[error("GitHub CLI command failed: {0}")]
    CommandFailed(String),
    #[error("GitHub CLI authentication failed: {0}")]
    AuthFailed(String),
    #[error("GitHub CLI returned unexpected output: {0}")]
    UnexpectedOutput(String),
}

#[derive(Debug, Clone, Default)]
pub struct GhCli;

impl GhCli {
    pub fn new() -> Self {
        Self {}
    }

    /// Ensure the GitHub CLI binary is discoverable.
    fn ensure_available(&self) -> Result<(), GhCliError> {
        resolve_executable_path_blocking("gh").ok_or(GhCliError::NotAvailable)?;
        Ok(())
    }

    fn run<I, S>(&self, args: I, dir: Option<&Path>) -> Result<String, GhCliError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.ensure_available()?;
        let gh = resolve_executable_path_blocking("gh").ok_or(GhCliError::NotAvailable)?;
        let mut cmd = Command::new(&gh);
        if let Some(d) = dir {
            cmd.current_dir(d);
        }
        for arg in args {
            cmd.arg(arg);
        }
        let output = cmd
            .no_window()
            .output()
            .map_err(|err| GhCliError::CommandFailed(err.to_string()))?;

        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).to_string());
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

        // Check exit code first - gh CLI uses exit code 4 for auth failures
        if output.status.code() == Some(4) {
            return Err(GhCliError::AuthFailed(stderr));
        }

        // Fall back to string matching for older gh versions or other auth scenarios
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("authentication failed")
            || lower.contains("must authenticate")
            || lower.contains("bad credentials")
            || lower.contains("unauthorized")
            || lower.contains("gh auth login")
        {
            return Err(GhCliError::AuthFailed(stderr));
        }

        Err(GhCliError::CommandFailed(stderr))
    }

    pub fn get_repo_info(
        &self,
        remote_url: &str,
        repo_path: &Path,
    ) -> Result<GitHubRepoInfo, GhCliError> {
        let raw = self.run(
            ["repo", "view", remote_url, "--json", "owner,name,url"],
            Some(repo_path),
        )?;
        Self::parse_repo_info_response(&raw)
    }

    fn parse_repo_info_response(raw: &str) -> Result<GitHubRepoInfo, GhCliError> {
        let resp: GhRepoViewResponse = serde_json::from_str(raw).map_err(|e| {
            GhCliError::UnexpectedOutput(format!("Failed to parse gh repo view response: {e}"))
        })?;

        let hostname = Url::parse(&resp.url)
            .ok()
            .and_then(|u| u.host_str().map(String::from));

        Ok(GitHubRepoInfo {
            owner: resp.owner.login,
            repo_name: resp.name,
            hostname,
        })
    }

    /// Run `gh pr create` and parse the response.
    ///
    /// The `repo_path` parameter specifies the working directory for the command.
    /// This is required for compatibility with older `gh` CLI versions (e.g., v2.4.0)
    /// that require running from within a git repository.
    pub fn create_pr(
        &self,
        request: &CreatePrRequest,
        repo_info: &GitHubRepoInfo,
        repo_path: &Path,
    ) -> Result<PullRequestDetail, GhCliError> {
        // Write body to temp file to avoid shell escaping and length issues
        let body = request.body.as_deref().unwrap_or("");
        let mut body_file = NamedTempFile::new()
            .map_err(|e| GhCliError::CommandFailed(format!("Failed to create temp file: {e}")))?;
        body_file
            .write_all(body.as_bytes())
            .map_err(|e| GhCliError::CommandFailed(format!("Failed to write body: {e}")))?;

        let repo_spec = repo_info.repo_spec();

        let mut args: Vec<OsString> = Vec::with_capacity(14);
        args.push(OsString::from("pr"));
        args.push(OsString::from("create"));
        args.push(OsString::from("--repo"));
        args.push(OsString::from(&repo_spec));
        args.push(OsString::from("--head"));
        args.push(OsString::from(&request.head_branch));
        args.push(OsString::from("--base"));
        args.push(OsString::from(&request.base_branch));
        args.push(OsString::from("--title"));
        args.push(OsString::from(&request.title));
        args.push(OsString::from("--body-file"));
        args.push(body_file.path().as_os_str().to_os_string());

        if request.draft.unwrap_or(false) {
            args.push(OsString::from("--draft"));
        }

        let raw = self.run(args, Some(repo_path))?;
        Self::parse_pr_create_text(&raw, request)
    }

    /// Retrieve details for a pull request by URL.
    pub fn view_pr(&self, pr_url: &str) -> Result<PullRequestDetail, GhCliError> {
        let raw = self.run(
            [
                "pr",
                "view",
                pr_url,
                "--json",
                "number,url,state,mergedAt,mergeCommit,title,baseRefName,headRefName,isDraft,statusCheckRollup,reviewDecision,reviews",
            ],
            None,
        )?;
        Self::parse_pr_view(&raw)
    }

    /// List pull requests for a branch (includes closed/merged).
    pub fn list_prs_for_branch(
        &self,
        repo_info: &GitHubRepoInfo,
        branch: &str,
    ) -> Result<Vec<PullRequestDetail>, GhCliError> {
        let repo_spec = repo_info.repo_spec();
        let raw = self.run(
            [
                "pr",
                "list",
                "--repo",
                &repo_spec,
                "--state",
                "all",
                "--head",
                branch,
                "--json",
                "number,url,title,headRefName,baseRefName,state,mergedAt,mergeCommit",
            ],
            None,
        )?;
        Self::parse_pr_list(&raw)
    }

    pub fn list_prs(&self, owner: &str, repo: &str) -> Result<Vec<PullRequestDetail>, GhCliError> {
        let repo_spec = format!("{owner}/{repo}");
        let json_fields =
            "number,url,title,headRefName,baseRefName,state,mergedAt,mergeCommit,updatedAt";

        let open_raw = self.run(
            [
                "pr",
                "list",
                "--repo",
                &repo_spec,
                "--state",
                "open",
                "--json",
                json_fields,
            ],
            None,
        )?;

        let closed_raw = self.run(
            [
                "pr",
                "list",
                "--repo",
                &repo_spec,
                "--state",
                "closed",
                "--limit",
                "20",
                "--json",
                json_fields,
            ],
            None,
        )?;

        let mut open_prs: Vec<GhPrResponse> =
            serde_json::from_str(open_raw.trim()).map_err(|err| {
                GhCliError::UnexpectedOutput(format!(
                    "Failed to parse gh pr list (open) response: {err}; raw: {open_raw}"
                ))
            })?;
        let closed_prs: Vec<GhPrResponse> =
            serde_json::from_str(closed_raw.trim()).map_err(|err| {
                GhCliError::UnexpectedOutput(format!(
                    "Failed to parse gh pr list (closed) response: {err}; raw: {closed_raw}"
                ))
            })?;

        open_prs.extend(closed_prs);
        open_prs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));

        Ok(open_prs
            .into_iter()
            .map(Self::pr_response_to_detail)
            .collect())
    }

    /// Fetch comments for a pull request.
    pub fn get_pr_comments(
        &self,
        repo_info: &GitHubRepoInfo,
        pr_number: i64,
    ) -> Result<Vec<PrComment>, GhCliError> {
        let repo_spec = repo_info.repo_spec();
        let raw = self.run(
            [
                "pr",
                "view",
                &pr_number.to_string(),
                "--repo",
                &repo_spec,
                "--json",
                "comments",
            ],
            None,
        )?;
        Self::parse_pr_comments(&raw)
    }

    /// Fetch inline review comments for a pull request via API.
    pub fn get_pr_review_comments(
        &self,
        repo_info: &GitHubRepoInfo,
        pr_number: i64,
    ) -> Result<Vec<PrReviewComment>, GhCliError> {
        let mut args = vec![
            "api".to_string(),
            format!(
                "repos/{}/{}/pulls/{}/comments",
                repo_info.owner, repo_info.repo_name, pr_number
            ),
        ];
        if let Some(ref host) = repo_info.hostname {
            args.push("--hostname".to_string());
            args.push(host.clone());
        }
        let raw = self.run(args, None)?;
        Self::parse_pr_review_comments(&raw)
    }

    pub fn pr_checkout(
        &self,
        repo_path: &Path,
        owner: &str,
        repo: &str,
        pr_number: i64,
    ) -> Result<(), GhCliError> {
        self.run(
            [
                "pr",
                "checkout",
                &pr_number.to_string(),
                "--repo",
                &format!("{owner}/{repo}"),
                "--force",
            ],
            Some(repo_path),
        )?;
        Ok(())
    }
}

impl GhCli {
    fn parse_pr_create_text(
        raw: &str,
        request: &CreatePrRequest,
    ) -> Result<PullRequestDetail, GhCliError> {
        let pr_url = raw
            .lines()
            .rev()
            .flat_map(|line| line.split_whitespace())
            .map(|token| token.trim_matches(|c: char| c == '<' || c == '>'))
            .find(|token| token.starts_with("http") && token.contains("/pull/"))
            .ok_or_else(|| {
                GhCliError::UnexpectedOutput(format!(
                    "gh pr create did not return a pull request URL; raw output: {raw}"
                ))
            })?
            .trim_end_matches(['.', ',', ';'])
            .to_string();

        let number = pr_url
            .rsplit('/')
            .next()
            .ok_or_else(|| {
                GhCliError::UnexpectedOutput(format!(
                    "Failed to extract PR number from URL '{pr_url}'"
                ))
            })?
            .trim_end_matches(|c: char| !c.is_ascii_digit())
            .parse::<i64>()
            .map_err(|err| {
                GhCliError::UnexpectedOutput(format!(
                    "Failed to parse PR number from URL '{pr_url}': {err}"
                ))
            })?;

        Ok(PullRequestDetail {
            number,
            url: pr_url,
            status: MergeStatus::Open,
            merged_at: None,
            merge_commit_sha: None,
            title: request.title.clone(),
            base_branch: request.base_branch.clone(),
            head_branch: request.head_branch.clone(),
            is_draft: false,
            ci_status: None,
            reviews_ok: None,
        })
    }

    fn parse_pr_view(raw: &str) -> Result<PullRequestDetail, GhCliError> {
        let pr: GhPrResponse = serde_json::from_str(raw.trim()).map_err(|err| {
            GhCliError::UnexpectedOutput(format!(
                "Failed to parse gh pr view response: {err}; raw: {raw}"
            ))
        })?;
        Ok(Self::pr_response_to_detail(pr))
    }

    fn parse_pr_list(raw: &str) -> Result<Vec<PullRequestDetail>, GhCliError> {
        let prs: Vec<GhPrResponse> = serde_json::from_str(raw.trim()).map_err(|err| {
            GhCliError::UnexpectedOutput(format!(
                "Failed to parse gh pr list response: {err}; raw: {raw}"
            ))
        })?;
        Ok(prs.into_iter().map(Self::pr_response_to_detail).collect())
    }

    fn pr_response_to_detail(pr: GhPrResponse) -> PullRequestDetail {
        let state = if pr.state.is_empty() {
            "OPEN"
        } else {
            &pr.state
        };
        PullRequestDetail {
            number: pr.number,
            url: pr.url,
            status: match state.to_ascii_uppercase().as_str() {
                "OPEN" => MergeStatus::Open,
                "MERGED" => MergeStatus::Merged,
                "CLOSED" => MergeStatus::Closed,
                _ => MergeStatus::Unknown,
            },
            merged_at: pr.merged_at,
            merge_commit_sha: pr.merge_commit.and_then(|c| c.oid),
            title: pr.title.unwrap_or_default(),
            base_branch: pr.base_ref_name.unwrap_or_default(),
            head_branch: pr.head_ref_name.unwrap_or_default(),
            is_draft: pr.is_draft,
            ci_status: ci_status_from_rollup(&pr.status_check_rollup),
            reviews_ok: pr.reviews.as_deref().and_then(|reviews| {
                reviews_ok_from_reviews(pr.review_decision.as_deref(), reviews)
            }),
        }
    }

    fn parse_pr_comments(raw: &str) -> Result<Vec<PrComment>, GhCliError> {
        let wrapper: GhCommentsWrapper = serde_json::from_str(raw.trim()).map_err(|err| {
            GhCliError::UnexpectedOutput(format!(
                "Failed to parse gh pr view --json comments response: {err}; raw: {raw}"
            ))
        })?;

        Ok(wrapper
            .comments
            .into_iter()
            .map(|c| PrComment {
                id: c.id,
                author: PrCommentAuthor {
                    login: c
                        .author
                        .and_then(|a| a.login)
                        .unwrap_or_else(|| "unknown".to_string()),
                },
                author_association: c.author_association,
                body: c.body,
                created_at: c.created_at.unwrap_or_else(Utc::now),
                url: c.url,
            })
            .collect())
    }

    fn parse_pr_review_comments(raw: &str) -> Result<Vec<PrReviewComment>, GhCliError> {
        let items: Vec<GhReviewCommentResponse> =
            serde_json::from_str(raw.trim()).map_err(|err| {
                GhCliError::UnexpectedOutput(format!(
                    "Failed to parse review comments API response: {err}; raw: {raw}"
                ))
            })?;

        Ok(items
            .into_iter()
            .map(|c| PrReviewComment {
                id: c.id,
                user: ReviewCommentUser {
                    login: c
                        .user
                        .and_then(|u| u.login)
                        .unwrap_or_else(|| "unknown".to_string()),
                },
                body: c.body,
                created_at: c.created_at.unwrap_or_else(Utc::now),
                html_url: c.html_url,
                path: c.path,
                line: c.line,
                side: c.side,
                diff_hunk: c.diff_hunk,
                author_association: c.author_association,
            })
            .collect())
    }
}

/// GitHub only computes `reviewDecision` when the base branch has a review
/// rule. Without one (e.g. a PR stacked on a feature branch) the decision is
/// empty, so fall back to the human reviewers' verdicts: approved only if a
/// person approved and nobody requested changes.
///
/// Each reviewer's verdict is the last approval, change request or dismissal
/// in their history; later plain comments don't override it.
fn reviews_ok_from_reviews(decision: Option<&str>, reviews: &[GhReview]) -> Option<bool> {
    match decision {
        Some("APPROVED") => return Some(true),
        Some("REVIEW_REQUIRED" | "CHANGES_REQUESTED") => return Some(false),
        _ => {}
    }
    let mut verdicts: HashMap<&str, Option<bool>> = HashMap::new();
    for review in reviews.iter().filter(|r| !r.is_bot()) {
        let login = review.author.as_ref().map_or("", |a| a.login.as_str());
        match review.state.as_str() {
            "APPROVED" => verdicts.insert(login, Some(true)),
            "CHANGES_REQUESTED" => verdicts.insert(login, Some(false)),
            "DISMISSED" => verdicts.insert(login, None),
            _ => continue,
        };
    }
    let changes_requested = verdicts.values().any(|v| *v == Some(false));
    let approved = verdicts.values().any(|v| *v == Some(true));
    Some(approved && !changes_requested)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reviews_ok(extra: &str) -> Option<bool> {
        let raw = format!(r#"{{"number":1,"url":"u","state":"OPEN"{extra}}}"#);
        GhCli::parse_pr_view(&raw).unwrap().reviews_ok
    }

    fn review(login: &str, assoc: &str, state: &str) -> String {
        format!(
            r#"{{"author":{{"login":"{login}"}},"authorAssociation":"{assoc}","state":"{state}"}}"#
        )
    }

    fn with_reviews(reviews: &[String]) -> Option<bool> {
        reviews_ok(&format!(r#","reviews":[{}]"#, reviews.join(",")))
    }

    #[test]
    fn reviews_ok_maps_review_decision() {
        assert_eq!(
            reviews_ok(r#","reviewDecision":"APPROVED","reviews":[]"#),
            Some(true)
        );
        assert_eq!(
            reviews_ok(r#","reviewDecision":"REVIEW_REQUIRED","reviews":[]"#),
            Some(false)
        );
        assert_eq!(
            reviews_ok(r#","reviewDecision":"CHANGES_REQUESTED","reviews":[]"#),
            Some(false)
        );
    }

    #[test]
    fn decision_wins_over_reviews() {
        let raw = format!(
            r#","reviewDecision":"REVIEW_REQUIRED","reviews":[{}]"#,
            review("a", "MEMBER", "APPROVED")
        );
        assert_eq!(reviews_ok(&raw), Some(false));
    }

    #[test]
    fn no_decision_and_no_reviews_is_not_ok() {
        assert_eq!(
            reviews_ok(r#","reviewDecision":"","reviews":[]"#),
            Some(false)
        );
        assert_eq!(
            reviews_ok(r#","reviewDecision":null,"reviews":[]"#),
            Some(false)
        );
        assert_eq!(with_reviews(&[]), Some(false));
    }

    #[test]
    fn unfetched_reviews_are_unknown() {
        assert_eq!(reviews_ok(""), None);
        assert_eq!(reviews_ok(r#","reviewDecision":"APPROVED""#), None);
    }

    #[test]
    fn no_decision_falls_back_to_human_reviews() {
        let approve = review("a", "MEMBER", "APPROVED");
        let changes = review("b", "MEMBER", "CHANGES_REQUESTED");
        let comment = review("c", "MEMBER", "COMMENTED");
        assert_eq!(with_reviews(std::slice::from_ref(&approve)), Some(true));
        assert_eq!(
            with_reviews(&[approve.clone(), comment.clone()]),
            Some(true)
        );
        assert_eq!(with_reviews(&[approve, changes.clone()]), Some(false));
        assert_eq!(with_reviews(&[changes]), Some(false));
        assert_eq!(with_reviews(&[comment]), Some(false));
    }

    #[test]
    fn later_comment_does_not_erase_approval() {
        assert_eq!(
            with_reviews(&[
                review("a", "MEMBER", "APPROVED"),
                review("a", "MEMBER", "COMMENTED"),
            ]),
            Some(true)
        );
    }

    #[test]
    fn same_reviewer_latest_verdict_wins() {
        assert_eq!(
            with_reviews(&[
                review("a", "MEMBER", "CHANGES_REQUESTED"),
                review("a", "MEMBER", "APPROVED"),
            ]),
            Some(true)
        );
        assert_eq!(
            with_reviews(&[
                review("a", "MEMBER", "APPROVED"),
                review("a", "MEMBER", "CHANGES_REQUESTED"),
            ]),
            Some(false)
        );
    }

    #[test]
    fn dismissed_review_clears_verdict() {
        assert_eq!(
            with_reviews(&[
                review("a", "MEMBER", "APPROVED"),
                review("a", "MEMBER", "DISMISSED"),
            ]),
            Some(false)
        );
    }

    #[test]
    fn bot_reviews_are_ignored() {
        assert_eq!(
            with_reviews(&[review("coderabbitai", "NONE", "APPROVED")]),
            Some(false)
        );
        assert_eq!(
            with_reviews(&[review("some-app[bot]", "MEMBER", "APPROVED")]),
            Some(false)
        );
    }
}
