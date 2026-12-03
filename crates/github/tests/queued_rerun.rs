//! Re-running an existing Actions run keeps its check suite.

#![cfg(test)]

use mergepatrol_github::{CheckListing, ListedCheckRun, ListedWorkflowRun};

#[test]
fn a_queued_rerun_with_its_previous_success_is_still_running() {
    let listing = CheckListing {
        // GitHub still lists the successful check from the previous attempt until the
        // queued rerun starts the job. A rerun retains its run ID and check suite ID.
        check_runs: vec![ListedCheckRun {
            id: 100,
            name: "ci".into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
            suite: Some(10),
            ..Default::default()
        }],
        workflow_runs: vec![ListedWorkflowRun {
            id: 1,
            workflow_id: 7,
            event: "pull_request".into(),
            status: "queued".into(),
            conclusion: None,
            created_at: "2026-12-03T10:00:00Z".into(),
            suite: Some(10),
            ..Default::default()
        }],
    };
    assert!(
        listing.rerunning(&["ci".into()]),
        "a queued rerun can replace the previous attempt's successful ci check"
    );
}
