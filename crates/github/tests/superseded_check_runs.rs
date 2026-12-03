//! Superseded workflow runs must not hold the verdict of their replacement.

#![cfg(test)]

use mergepatrol_github::{CheckListing, ListedCheckRun, ListedWorkflowRun};

fn workflow(id: u64, status: &str) -> ListedWorkflowRun {
    ListedWorkflowRun {
        id,
        workflow_id: 7,
        event: "pull_request".into(),
        status: status.into(),
        conclusion: (status == "completed").then(|| "success".into()),
        created_at: format!("2026-12-03T10:00:0{id}Z"),
        suite: Some(id * 10),
        ..Default::default()
    }
}

fn check(id: u64, status: &str) -> ListedCheckRun {
    ListedCheckRun {
        id,
        name: "ci".into(),
        status: status.into(),
        conclusion: (status == "completed").then(|| "success".into()),
        suite: Some(id * 10),
        ..Default::default()
    }
}

#[test]
fn an_older_queued_workflow_cannot_replace_the_newer_success() {
    let listing = CheckListing {
        check_runs: vec![check(2, "completed")],
        workflow_runs: vec![workflow(2, "completed"), workflow(1, "queued")],
    };
    assert!(
        !listing.rerunning(&["ci".into()]),
        "run 1 is superseded by successful run 2, not a restart of it"
    );
}

#[test]
fn an_older_running_check_cannot_replace_the_newer_success() {
    let listing = CheckListing {
        check_runs: vec![check(2, "completed"), check(1, "in_progress")],
        workflow_runs: vec![workflow(2, "completed"), workflow(1, "in_progress")],
    };
    assert!(
        !listing.rerunning(&["ci".into()]),
        "check runs from superseded suites must be ignored as in Installation::checks"
    );
}

#[test]
fn a_newer_queued_workflow_can_replace_the_previous_success() {
    let listing = CheckListing {
        check_runs: vec![check(1, "completed")],
        workflow_runs: vec![workflow(2, "queued"), workflow(1, "completed")],
    };
    assert!(listing.rerunning(&["ci".into()]));
}
