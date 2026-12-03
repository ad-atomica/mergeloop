//! A rerun can be in progress before it replaces the previous attempt's check runs.

#![cfg(test)]
#![cfg(feature = "testing")]

use mergepatrol_core::RepoName;
use mergepatrol_github::fake;

#[tokio::test]
async fn an_in_progress_rerun_does_not_judge_the_previous_attempts_success() {
    let (gh, _) = fake::serve(vec![
        (
            200,
            "",
            r#"{"check_runs":[{
                "id":100,"name":"ci","status":"completed","conclusion":"success",
                "check_suite":{"id":10},
                "started_at":"2026-12-03T09:00:00Z",
                "completed_at":"2026-12-03T09:01:00Z"
            }]}"#,
        ),
        (
            200,
            "",
            r#"{"workflow_runs":[{
                "id":1,"workflow_id":7,"event":"pull_request",
                "status":"in_progress","conclusion":null,"check_suite_id":10,
                "run_attempt":2,"created_at":"2026-12-03T09:00:00Z",
                "run_started_at":"2026-12-03T10:00:00Z"
            }]}"#,
        ),
    ])
    .await;
    let listing = gh
        .check_listing(&RepoName::parse("o/r").unwrap(), "head")
        .await
        .unwrap();
    assert!(
        listing.rerunning(&["ci".into()]),
        "ci finished before attempt 2 began; it is not a completed sibling of that attempt"
    );
}
