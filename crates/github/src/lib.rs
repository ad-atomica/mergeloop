//! GitHub, as a GitHub App: auth, the queue snapshot, the Git Data API, checks, and merges.

mod app;
mod checks;
mod codeowners;
mod files;
mod issues;
mod repo;
pub mod setup;

#[cfg(any(test, feature = "testing"))]
pub use app::fake;
pub use app::{
    App, AsUser, GitHub, HookDelivery, Installation, InstallationInfo, RateLimited, RepoInfo,
    ScopedToken, revoke_token,
};
pub use checks::{
    BranchRules, CheckListing, CheckState, Checks, FailedJob, JobFailure, ListedCheckRun,
    ListedWorkflowRun, RerunRefused,
};
pub use codeowners::CodeOwners;
pub use files::{BranchFile, ConfigFile, GitObject, ObjectsAt, Proposal, PullRef, SYMLINK_MODE};
pub use issues::{Issue, LanePull, Listed};
pub use repo::{
    BranchMerge, BranchMove, DeleteRefused, HeadRepository, MergeOutcome, PrDetails, PullRequest,
    RepoOwner, RepoSnapshot, ReviewThread, SnapshotParts, StackRef, ThreadComment, TreeEntry,
    queued,
};
pub use setup::{AppCredentials, GithubUser};

/// The ref `name`, as `heads/x` or a branch's `team/x`, for a URL's path or a query value: each
/// of its segments percent-encoded, its slashes kept. Raw, what follows a `#` or `?` never reaches
/// GitHub, and a call is for another branch.
pub(crate) fn ref_path(name: &str) -> String {
    name.split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/")
}

/// `s` as one part of a URL: a path segment or a query value.
pub fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
