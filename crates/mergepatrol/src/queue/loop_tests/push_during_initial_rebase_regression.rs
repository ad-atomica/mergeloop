//! An author's push between the sandbox's fetch and its failure is not what the rebase judged.

use super::*;

struct PushDuringRebase<'a>(&'a Fake);

#[async_trait]
impl Sandbox for PushDuringRebase<'_> {
    async fn rebase(&self, _: LaneRead<'_>, unit: &Unit, _: Conflicts) -> Result<Event> {
        let fetched = self.0.fetched(unit);
        assert_eq!(fetched, ["conflicting-head"]);
        // The author's fix lands after the fetch, before the failure is reported.
        self.0.with_mut(|s| s.push(1, "fixed-head"));
        Ok(Event::RebaseFailed(
            "conflict on conflicting-head".into(),
            fetched,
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
async fn push_during_initial_rebase_does_not_blame_the_unjudged_fix() {
    let run = Run::on_the_lane(Fake::new(|s| {
        s.add_pr(1);
        s.push(1, "conflicting-head");
    }));
    let sandbox = PushDuringRebase(&run.gh);
    tick(&run.ctx, &*run.gh, &sandbox, &repo()).await.unwrap();
    assert_eq!(run.kinds(1).last().unwrap(), "ejected");
    assert_eq!(run.gh.with(|s| s.head(1)), "fixed-head");
    assert_eq!(
        *run.store.exit_heads.lock().unwrap(),
        [(1, Some("conflicting-head".into()))]
    );
}
