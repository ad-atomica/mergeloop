//! A rebase can judge a branch newer than the PR API before its first publish.

use super::*;

struct InitialRebaseFailure<'a>(&'a Fake);

#[async_trait]
impl Sandbox for InitialRebaseFailure<'_> {
    async fn rebase(&self, _: LaneRead<'_>, unit: &Unit, _: Conflicts) -> Result<Event> {
        // The production sandbox fetches the branch before attempting the rebase.
        assert_eq!(self.0.with(|s| s.head(1)), "author-push");
        Ok(Event::RebaseFailed(
            "conflict on author-push".into(),
            self.0.fetched(unit),
        ))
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
        unreachable!()
    }

    async fn recheck(&self, _: LaneRead<'_>, _: &Unit, _: usize, _: &str) -> Result<Event> {
        unreachable!()
    }
}

#[tokio::test(start_paused = true)]
async fn initial_rebase_exit_head_regression() {
    let run = Run::on_the_lane(Fake::new(|s| {
        s.add_pr(1);
        s.lag_reads = 20;
        s.push(1, "author-push");
    }));
    let sandbox = InitialRebaseFailure(&run.gh);
    tick(&run.ctx, &*run.gh, &sandbox, &repo()).await.unwrap();
    assert_eq!(run.kinds(1).last().unwrap(), "ejected");
    assert_eq!(
        *run.store.exit_heads.lock().unwrap(),
        [(1, Some("author-push".into()))],
        "a first rebase failure must record the fetched branch, not the stale PR API head"
    );
}
