//! A failed restack can follow a fix already published to a lower stack layer.

use super::*;

struct FailedRestack<'a> {
    scripted: &'a Scripted,
    recheck: bool,
}

impl FailedRestack<'_> {
    /// The queue publishes the fix below, then the restack fetches the layers and fails.
    fn publish_then_fail(&self, unit: &Unit, layer: usize, head: &str) -> Event {
        assert_eq!(layer, 0);
        self.scripted.gh.with_mut(|s| {
            s.push(unit.layers[layer].number, &format!("{head}-fixed"));
        });
        Event::RestackFailed(
            "restacking after it: upper layer conflicts".into(),
            self.scripted.gh.fetched(unit),
        )
    }
}

#[async_trait]
impl Sandbox for FailedRestack<'_> {
    async fn rebase(&self, at: LaneRead<'_>, unit: &Unit, conflicts: Conflicts) -> Result<Event> {
        self.scripted.rebase(at, unit, conflicts).await
    }

    async fn fix(
        &self,
        _: LaneRead<'_>,
        unit: &Unit,
        layer: usize,
        head: &str,
        _: &str,
        _: &[CheckFailure],
    ) -> Result<Event> {
        if self.recheck {
            return Ok(Event::FixGaveUp("nothing to fix".into()));
        }
        Ok(self.publish_then_fail(unit, layer, head))
    }

    async fn recheck(
        &self,
        _: LaneRead<'_>,
        unit: &Unit,
        layer: usize,
        head: &str,
    ) -> Result<Event> {
        assert!(self.recheck);
        Ok(self.publish_then_fail(unit, layer, head))
    }
}

#[tokio::test(start_paused = true)]
async fn failed_restack_exit_head_records_the_fix_already_published_below() {
    check_exit_head(false).await;
}

#[tokio::test(start_paused = true)]
async fn failed_restack_exit_head_records_the_recheck_already_published_below() {
    check_exit_head(true).await;
}

async fn check_exit_head(recheck: bool) {
    let run = Run::on_the_lane(Fake::new(|s| {
        s.add_stack(10, &[1, 2], &[1, 2]);
        s.checks = [("ci".into(), CheckState::Failed)].into();
    }));
    let sandbox = FailedRestack {
        scripted: &run.rebase,
        recheck,
    };
    tick(&run.ctx, &*run.gh, &sandbox, &repo()).await.unwrap();
    assert_eq!(run.kinds(1).last().unwrap(), "ejected");
    let current = run.gh.with(|s| s.head(1));
    assert!(current.ends_with("-fixed"));
    let exits = run.store.exit_heads.lock().unwrap();
    let judged = exits.iter().find(|(pr, _)| *pr == 1).unwrap();
    assert_eq!(
        judged.1.as_deref(),
        Some(current.as_str()),
        "the queue's own published fix must not make next_need discard the restack failure"
    );
}
