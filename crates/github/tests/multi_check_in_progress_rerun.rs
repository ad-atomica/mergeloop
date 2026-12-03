//! Completing one job in a rerun must not settle other required jobs from the old attempt.

#![cfg(test)]

use mergepatrol_github::{CheckListing, ListedCheckRun, ListedWorkflowRun};

#[test]
fn a_completed_rerun_job_does_not_hide_another_required_checks_old_result() {
    let completed = |id, name: &str, at: &str| ListedCheckRun {
        id,
        name: name.into(),
        status: "completed".into(),
        conclusion: Some("success".into()),
        suite: Some(10),
        completed_at: Some(at.into()),
    };
    let listing = CheckListing {
        check_runs: vec![
            completed(100, "lint", "2026-12-03T09:01:00Z"),
            completed(101, "test", "2026-12-03T09:02:00Z"),
            completed(102, "lint", "2026-12-03T10:01:00Z"),
            ListedCheckRun {
                id: 103,
                name: "build".into(),
                status: "in_progress".into(),
                suite: Some(10),
                ..Default::default()
            },
        ],
        workflow_runs: vec![ListedWorkflowRun {
            id: 1,
            workflow_id: 7,
            event: "pull_request".into(),
            status: "in_progress".into(),
            conclusion: None,
            created_at: "2026-12-03T09:00:00Z".into(),
            suite: Some(10),
            run_started_at: Some("2026-12-03T10:00:00Z".into()),
        }],
    };

    // Attempt 2 has finished lint; test depends on the still-running build, so GitHub still
    // lists test from attempt 1 until its replacement starts.
    assert!(!listing.rerunning(&["lint".into()]));
    assert!(listing.rerunning(&["test".into()]));
    assert!(
        listing.rerunning(&["lint".into(), "test".into()]),
        "test still has only attempt 1's result, even though lint finished in attempt 2"
    );
}
