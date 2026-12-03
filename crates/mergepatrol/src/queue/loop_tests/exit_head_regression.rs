//! An ejection after restarting a rebase judges the author's new head.

use super::*;

struct FailingRebase<'a> {
    scripted: &'a Scripted,
    after_publish: bool,
}

#[async_trait]
impl Sandbox for FailingRebase<'_> {
    async fn rebase(&self, at: LaneRead<'_>, unit: &Unit, conflicts: Conflicts) -> Result<Event> {
        if self.after_publish {
            self.scripted.rebase(at, unit, conflicts).await?;
            tokio::time::sleep(JOB_ERRORS_FOR).await;
            bail!("GitHub read failed after the rebase published");
        }
        if unit.top().head_ref_oid == "author-push" {
            return Ok(Event::RebaseFailed(
                "conflict on the author's new head".into(),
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
async fn a_rebase_failure_after_an_author_push_records_the_new_head() {
    let run = Run::on_the_lane(Fake::new(|s| s.add_pr(1)));
    run.gh.then(|s| {
        s.checks_on
            .insert(s.head(1), [("ci".into(), CheckState::Pending)].into());
        s.push(1, "author-push");
    });
    let rebase = FailingRebase {
        scripted: &run.rebase,
        after_publish: false,
    };
    tick(&run.ctx, &*run.gh, &rebase, &repo()).await.unwrap();
    assert!(run.kinds(1).contains(&"head-moved".to_owned()));
    assert_eq!(run.kinds(1).last().unwrap(), "ejected");
    assert_eq!(run.labels(1), [FAILED]);
    assert_eq!(
        *run.store.exit_heads.lock().unwrap(),
        [(1, Some("author-push".into()))],
        "next_need must not discard this failure as an ejection of an older head"
    );
}

#[tokio::test(start_paused = true)]
async fn a_job_error_after_publishing_records_the_published_head() {
    let run = Run::on_the_lane(Fake::new(|s| s.add_pr(1)));
    let rebase = FailingRebase {
        scripted: &run.rebase,
        after_publish: true,
    };
    // The first error keeps its place; another after the error budget expires ejects it.
    assert!(tick(&run.ctx, &*run.gh, &rebase, &repo()).await.is_err());
    tick(&run.ctx, &*run.gh, &rebase, &repo()).await.unwrap();
    assert_eq!(run.kinds(1).last().unwrap(), "ejected");
    let current = run.gh.with(|s| s.head(1));
    assert_eq!(current, "pr-1-r2");
    assert_eq!(
        *run.store.exit_heads.lock().unwrap(),
        [(1, Some(current))],
        "the tick's original Unit is older than the head the job published"
    );
}
