//! A new workflow run must not settle checks still reported by its predecessor.

#![cfg(test)]

use mergepatrol_github::{CheckListing, ListedCheckRun, ListedWorkflowRun};

#[test]
fn a_new_suite_with_one_completed_check_still_has_to_replace_the_other_check() {
    let check = |id, name: &str, suite, at: &str| ListedCheckRun {
        id,
        name: name.into(),
        status: "completed".into(),
        conclusion: Some("success".into()),
        suite: Some(suite),
        completed_at: Some(at.into()),
    };
    let run = |id, suite, status: &str, began: &str| ListedWorkflowRun {
        id,
        workflow_id: 7,
        event: "pull_request".into(),
        status: status.into(),
        suite: Some(suite),
        run_started_at: Some(began.into()),
        ..Default::default()
    };
    let listing = CheckListing {
        check_runs: vec![
            check(100, "lint", 10, "2026-12-03T09:01:00Z"),
            check(101, "test", 10, "2026-12-03T09:02:00Z"),
            check(200, "lint", 20, "2026-12-03T10:01:00Z"),
            ListedCheckRun {
                id: 201,
                name: "build".into(),
                status: "in_progress".into(),
                suite: Some(20),
                ..Default::default()
            },
        ],
        workflow_runs: vec![
            run(1, 10, "completed", "2026-12-03T09:00:00Z"),
            run(2, 20, "in_progress", "2026-12-03T10:00:00Z"),
        ],
    };
    // Run 2's test job depends on build and has not created its check run yet.
    assert!(!listing.rerunning(&["lint".into()]));
    assert!(listing.rerunning(&["test".into()]));
    assert!(
        listing.rerunning(&["lint".into(), "test".into()]),
        "run 2 has only finished lint; run 1's test result cannot settle run 2"
    );
}
