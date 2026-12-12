use dim_agent_runtime::{StartupProgress, opening_advanced, wait_active};
use rutis::host::CtxHost;
use rutis::{Ctx, Plugin};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

struct Progressing {
    steps: usize,
    gap: Duration,
    reports: bool,
}
impl Plugin for Progressing {
    type Deps = ();
    fn name(&self) -> &str {
        "opening.progressing"
    }
    async fn apply(&self, ctx: &Ctx, (): Self::Deps) -> rutis::Result {
        for _ in 0..self.steps {
            tokio::time::sleep(self.gap).await;
            if self.reports {
                opening_advanced(ctx);
            }
        }
        Ok(())
    }
}

async fn opened(reports: bool) -> dim_agent_runtime::Result<()> {
    let root = Ctx::root().unwrap();
    let view = root.plugin(Progressing {
        steps: 6,
        gap: Duration::from_millis(60),
        reports,
    });
    if !reports {
        root.plugin(Progressing {
            steps: 6,
            gap: Duration::from_millis(60),
            reports: true,
        });
    }
    let result = wait_active(
        &root,
        std::slice::from_ref(&view),
        Duration::from_millis(300),
        &CancellationToken::new(),
    )
    .await;
    root.shutdown().await.unwrap();
    result
}

#[tokio::test]
async fn an_opening_that_reports_progress_outlives_its_interval() {
    opened(true)
        .await
        .expect("reported progress renews the interval");
}

#[tokio::test]
async fn progress_in_a_sibling_does_not_renew_an_opening() {
    let error = opened(false)
        .await
        .expect_err("an inactive opening must time out");
    assert!(error.to_string().contains("timed out"), "{error}");
}

#[tokio::test]
async fn an_external_progress_report_renews_the_interval() {
    let root = Ctx::root().unwrap();
    let mut progress = StartupProgress::new(&root, Duration::from_millis(300)).unwrap();
    let external = progress.external();
    let reports = tokio::spawn(async move {
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            external.report();
        }
    });
    let done = progress
        .wait(async move { reports.await.unwrap() }, Vec::new)
        .await;
    assert!(
        done.is_some(),
        "reported external progress must renew the deadline"
    );
    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_opening_without_external_progress_still_times_out() {
    let root = Ctx::root().unwrap();
    let mut progress = StartupProgress::new(&root, Duration::from_millis(300)).unwrap();
    let slow = tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(600)).await;
    });
    let done = progress
        .wait(async move { slow.await.unwrap() }, Vec::new)
        .await;
    assert!(done.is_none(), "no external progress must still time out");
    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn reports_around_the_deadline_renew_without_a_race() {
    let root = Ctx::root().unwrap();
    let timeout = Duration::from_millis(200);
    let mut progress = StartupProgress::new(&root, timeout).unwrap();
    let external = progress.external();
    let reported_at_deadline = std::sync::atomic::AtomicBool::new(false);
    let work = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let done = progress
        .wait(work, || {
            if !reported_at_deadline.swap(true, std::sync::atomic::Ordering::SeqCst) {
                external.report();
            }
            Vec::new()
        })
        .await;
    assert!(
        reported_at_deadline.load(std::sync::atomic::Ordering::SeqCst),
        "the watchdog must reach the first deadline wake"
    );
    assert!(
        done.is_some(),
        "a report arriving at the deadline wake must renew the interval without a race"
    );
    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_startup_budget_starts_when_the_wait_begins() {
    let root = Ctx::root().unwrap();
    let mut progress = StartupProgress::new(&root, Duration::from_millis(500)).unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let done = progress
        .wait(
            async {
                tokio::time::sleep(Duration::from_millis(300)).await;
            },
            Vec::new,
        )
        .await;
    assert!(
        done.is_some(),
        "time spent before the wait begins must not consume the startup budget"
    );
    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_armed_lease_outlives_the_interval_without_reports() {
    let root = Ctx::root().unwrap();
    let mut progress = StartupProgress::new(&root, Duration::from_millis(300)).unwrap();
    let external = progress.external();
    external.lease(Duration::from_millis(900));
    let slow = tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(700)).await;
    });
    let done = progress
        .wait(async move { slow.await.unwrap() }, Vec::new)
        .await;
    assert!(
        done.is_some(),
        "an armed lease must keep the watchdog alive without any report"
    );
    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_expired_lease_still_times_out_without_reports() {
    let root = Ctx::root().unwrap();
    let mut progress = StartupProgress::new(&root, Duration::from_millis(300)).unwrap();
    let external = progress.external();
    external.lease(Duration::from_millis(200));
    let started = tokio::time::Instant::now();
    let slow = tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
    });
    let done = progress
        .wait(async move { slow.await.unwrap() }, Vec::new)
        .await;
    assert!(
        done.is_none(),
        "an expired lease must not keep the watchdog alive past the progress timeout"
    );
    assert!(
        started.elapsed() < Duration::from_millis(900),
        "the watchdog must fire near the progress timeout once the lease expires: {:?}",
        started.elapsed()
    );
    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_released_lease_reports_so_the_next_stage_gets_a_full_budget() {
    let root = Ctx::root().unwrap();
    let progress = StartupProgress::new(&root, Duration::from_millis(300)).unwrap();
    let external = progress.external();
    assert_eq!(
        external.last(),
        None,
        "arming a lease must not look like finished work"
    );
    external.lease(Duration::from_secs(30));
    assert_eq!(
        external.last(),
        None,
        "an armed lease must not renew the watchdog by itself"
    );
    external.release();
    let reported = external
        .last()
        .expect("releasing the lease must report so the next stage is measured from the release");
    assert!(
        reported.elapsed() < Duration::from_millis(100),
        "the release report must be fresh: {:?}",
        reported.elapsed()
    );
    drop(progress);
    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_released_lease_lets_the_watchdog_measure_from_the_release() {
    let root = Ctx::root().unwrap();
    let mut progress = StartupProgress::new(&root, Duration::from_millis(300)).unwrap();
    let external = progress.external();
    external.lease(Duration::from_secs(30));
    let work = async move {
        tokio::time::sleep(Duration::from_millis(450)).await;
        external.release();
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let done = progress.wait(work, Vec::new).await;
    assert!(
        done.is_some(),
        "with the lease released into a report, work completing within one budget of the release must survive"
    );
    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_stalled_stage_after_a_released_lease_times_out_within_one_budget() {
    let root = Ctx::root().unwrap();
    let mut progress = StartupProgress::new(&root, Duration::from_millis(300)).unwrap();
    let external = progress.external();
    external.lease(Duration::from_secs(30));
    let started = tokio::time::Instant::now();
    let stalled = async move {
        tokio::time::sleep(Duration::from_millis(450)).await;
        external.release();
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    let done = progress.wait(stalled, Vec::new).await;
    assert!(
        done.is_none(),
        "stalling after a released lease must time out instead of inheriting the old lease"
    );
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "sliced waiting must notice the released lease near one progress timeout: {:?}",
        started.elapsed()
    );
    root.shutdown().await.unwrap();
}
