//! Ejection heads must come from the judged branch even when the PR API lags.

use super::*;

struct FailingWithLag<'a> {
    scripted: &'a Scripted,
    after_publish: bool,
}

#[async_trait]
impl Sandbox for FailingWithLag<'_> {
    async fn rebase(&self, at: LaneRead<'_>, unit: &Unit, conflicts: Conflicts) -> Result<Event> {
        if self.after_publish {
            self.scripted.rebase(at, unit, conflicts).await?;
            bail!("GitHub read failed after publishing");
        }
        // The real sandbox fetches branch refs, which already show the author's push.
        if self.scripted.gh.with(|s| s.head(1)) == "author-push" {
            return Ok(Event::RebaseFailed(
                "conflict on author-push".into(),
                self.scripted.gh.fetched(unit),
            ));
        }
        self.scripted.rebase(at, unit, conflicts).await
    }

    async fn fix(
        &self,
        _: LaneRead<'_>,
        _: &Unit,
        _: usize,
        _: &str,
        _: &str,
        _: &[CheckFailure],
    ) -> Result<Event> {
        unreachable!("this test does not fix CI")
    }

    async fn recheck(&self, _: LaneRead<'_>, _: &Unit, _: usize, _: &str) -> Result<Event> {
        unreachable!("this test does not recheck CI")
    }
}

#[tokio::test(start_paused = true)]
async fn an_error_after_publishing_records_the_branch_despite_a_lagging_pr() {
    let run = Run::on_the_lane(Fake::new(|s| {
        s.add_pr(1);
        s.lag_reads = 5;
    }));
    let sandbox = FailingWithLag {
        scripted: &run.rebase,
        after_publish: true,
    };
    assert!(tick(&run.ctx, &*run.gh, &sandbox, &repo()).await.is_err());
    tokio::time::sleep(JOB_ERRORS_FOR).await;
    tick(&run.ctx, &*run.gh, &sandbox, &repo()).await.unwrap();
    assert_eq!(run.kinds(1).last().unwrap(), "ejected");
    let current = run.gh.with(|s| s.head(1));
    assert_eq!(current, "pr-1-r2");
    assert_eq!(
        *run.store.exit_heads.lock().unwrap(),
        [(1, Some(current))],
        "the ejection must judge the published branch, not the lagging PR API"
    );
}

#[tokio::test(start_paused = true)]
async fn a_rebase_failure_after_a_push_records_the_branch_despite_a_lagging_pr() {
    let run = Run::on_the_lane(Fake::new(|s| s.add_pr(1)));
    run.gh.then(|s| {
        s.checks_on
            .insert(s.head(1), [("ci".into(), CheckState::Pending)].into());
        s.lag_reads = 5;
        s.push(1, "author-push");
    });
    let sandbox = FailingWithLag {
        scripted: &run.rebase,
        after_publish: false,
    };
    tick(&run.ctx, &*run.gh, &sandbox, &repo()).await.unwrap();
    assert!(run.kinds(1).contains(&"head-moved".to_owned()));
    assert_eq!(run.kinds(1).last().unwrap(), "ejected");
    assert_eq!(
        *run.store.exit_heads.lock().unwrap(),
        [(1, Some("author-push".into()))],
        "clearing the previous publish must not fall back to a stale PR head"
    );
}
