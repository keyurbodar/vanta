mod common;

use common::MockLauncher;
use std::sync::Arc;
use std::time::Duration;
use vanta_engines::{
    Acquisition, EngineProcess, LaunchOptions, ReleaseOutcome, SlotUse, WarmPool, WarmPoolConfig,
    WarmPoolManager,
};
use vanta_proto::{EngineKind, ErrorCode, RenderMode};

fn config(min_warm: usize, max_warm: usize) -> WarmPoolConfig {
    WarmPoolConfig::new(LaunchOptions::default(), min_warm, max_warm)
}

fn pool(min_warm: usize, max_warm: usize) -> (Arc<MockLauncher>, WarmPool<MockLauncher>) {
    let launcher = Arc::new(MockLauncher::default());
    let pool = WarmPool::new(Arc::clone(&launcher), config(min_warm, max_warm)).unwrap();
    (launcher, pool)
}

fn warm<P: EngineProcess>(acquisition: Acquisition<P>) -> vanta_engines::WarmSlot<P> {
    match acquisition {
        Acquisition::Warm(slot) => slot,
        Acquisition::Cold(_) => panic!("expected a warm slot"),
    }
}

#[tokio::test]
async fn acquires_warm_then_falls_back_to_a_cold_plan() {
    let (launcher, pool) = pool(2, 3);
    assert_eq!(pool.fill().await, Ok(2));
    assert_eq!(pool.fill().await, Ok(0), "already full");

    let started = std::time::Instant::now();
    let first = warm(pool.acquire().unwrap());
    assert!(started.elapsed() < Duration::from_millis(5));
    let second = warm(pool.acquire().unwrap());
    assert_ne!(first.id(), second.id());
    assert_ne!(first.endpoint.port, second.endpoint.port);
    assert_eq!(first.engine(), EngineKind::Chrome);

    let cold = pool.acquire().unwrap();
    assert!(!cold.is_warm());
    let Acquisition::Cold(plan) = &cold else {
        unreachable!()
    };
    assert_eq!(plan.options(), &LaunchOptions::default());
    let slot = cold.into_slot(&*launcher).await.unwrap();
    assert_eq!(slot.process.pid(), Some(3));

    let stats = pool.stats();
    assert_eq!((stats.warm_hits, stats.cold_misses), (2, 1));
    assert_eq!((stats.booted, stats.idle, stats.booting), (2, 0, 0));
}

#[tokio::test]
async fn used_slots_are_replaced_and_never_reused() {
    let (launcher, pool) = pool(1, 2);
    pool.fill().await.unwrap();
    let slot = warm(pool.acquire().unwrap());
    let id = slot.id();
    assert_eq!(
        pool.release_or_recycle(slot, SlotUse::Used).await,
        Ok(ReleaseOutcome::Recycled)
    );
    assert_eq!(launcher.shutdowns(), 1);
    assert_ne!(warm(pool.acquire().unwrap()).id(), id);
    assert_eq!(pool.stats().recycled, 1);
}

#[tokio::test]
async fn pristine_slots_return_while_there_is_room() {
    let (launcher, pool) = pool(1, 1);
    pool.fill().await.unwrap();
    let slot = warm(pool.acquire().unwrap());
    let id = slot.id();
    assert_eq!(
        pool.release_or_recycle(slot, SlotUse::Pristine).await,
        Ok(ReleaseOutcome::Returned)
    );
    let slot = warm(pool.acquire().unwrap());
    assert_eq!(slot.id(), id);

    pool.fill().await.unwrap();
    assert_eq!(
        pool.release_or_recycle(slot, SlotUse::Pristine).await,
        Ok(ReleaseOutcome::Discarded),
        "the pool is full"
    );
    assert_eq!(launcher.running(), 1);
    assert_eq!(pool.stats().returned, 1);
}

#[tokio::test(start_paused = true)]
async fn expired_slots_are_never_handed_out_and_get_evicted() {
    let launcher = Arc::new(MockLauncher::default());
    let pool = WarmPool::new(
        Arc::clone(&launcher),
        WarmPoolConfig {
            max_idle: Duration::from_secs(60),
            ..config(1, 3)
        },
    )
    .unwrap();
    pool.fill().await.unwrap();
    tokio::time::advance(Duration::from_secs(40)).await;
    pool.prewarm(2).await.unwrap();
    assert_eq!(pool.evict_expired().await, Ok(0));

    tokio::time::advance(Duration::from_secs(30)).await;
    assert_eq!(pool.evict_expired().await, Ok(1));
    assert_eq!(launcher.shutdowns(), 1);

    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(!pool.acquire().unwrap().is_warm());
    assert_eq!(
        launcher.shutdowns(),
        1,
        "acquire does not wait for shutdown"
    );
    pool.maintain().await.unwrap();
    assert_eq!(launcher.shutdowns(), 2);
    let stats = pool.stats();
    assert_eq!((stats.evicted, stats.idle), (2, 1));
    assert_eq!(launcher.running(), 1);
}

#[tokio::test]
async fn crashed_slots_are_skipped() {
    let (launcher, pool) = pool(2, 2);
    pool.fill().await.unwrap();
    launcher.crash(1);
    assert_eq!(warm(pool.acquire().unwrap()).process.pid(), Some(2));
    pool.maintain().await.unwrap();
    assert_eq!(pool.stats().evicted, 1);
    assert_eq!(pool.stats().idle, 2);
}

#[tokio::test]
async fn failed_boots_are_reported_and_leave_no_claim() {
    let (launcher, pool) = pool(3, 3);
    launcher.failing.lock().unwrap().push(2);
    let error = pool.fill().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::TargetCrashed);
    let stats = pool.stats();
    assert_eq!((stats.idle, stats.booting, stats.boot_failures), (2, 0, 1));
    assert_eq!(pool.fill().await, Ok(1), "the next fill makes up for it");
}

#[tokio::test(start_paused = true)]
async fn concurrent_and_cancelled_fills_keep_count() {
    let launcher = Arc::new(MockLauncher {
        boot_time: Duration::from_secs(1),
        ..MockLauncher::default()
    });
    let pool = WarmPool::new(Arc::clone(&launcher), config(2, 4)).unwrap();
    let cancelled = tokio::time::timeout(Duration::from_millis(500), pool.fill()).await;
    assert!(cancelled.is_err());
    tokio::task::yield_now().await;
    assert_eq!(pool.stats().booting, 0, "cancelled boots give up claims");

    let (a, b) = tokio::join!(pool.fill(), pool.fill());
    assert_eq!(a.unwrap() + b.unwrap(), 2, "no overshoot");
    assert_eq!(pool.stats().idle, 2);
    assert_eq!(pool.prewarm(100).await, Ok(2), "capped at max_warm");
}

#[tokio::test(start_paused = true)]
async fn closing_leaves_nothing_running() {
    let launcher = Arc::new(MockLauncher {
        boot_time: Duration::from_secs(1),
        ..MockLauncher::default()
    });
    let pool = WarmPool::new(Arc::clone(&launcher), config(1, 2)).unwrap();
    pool.fill().await.unwrap();
    let slot = warm(pool.acquire().unwrap());
    pool.fill().await.unwrap();
    let late = tokio::spawn({
        let pool = pool.clone();
        async move { pool.prewarm(2).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    pool.close().await.unwrap();
    assert_eq!(late.await.unwrap().unwrap_err().code, ErrorCode::NotReady);
    assert_eq!(pool.acquire().unwrap_err().code, ErrorCode::NotReady);
    assert_eq!(
        pool.release_or_recycle(slot, SlotUse::Pristine).await,
        Ok(ReleaseOutcome::Discarded)
    );
    assert_eq!(launcher.running(), 0);
}

#[test]
fn configs_that_would_break_isolation_are_rejected() {
    let template = LaunchOptions::default;
    let bad = [
        config(2, 1),
        config(0, 0),
        WarmPoolConfig::new(
            LaunchOptions {
                debug_port: 9222,
                ..template()
            },
            1,
            1,
        ),
        WarmPoolConfig::new(
            LaunchOptions {
                user_data_dir: Some("/p".into()),
                ..template()
            },
            1,
            1,
        ),
        WarmPoolConfig::new(
            LaunchOptions {
                render_mode: RenderMode::Headful,
                ..template()
            },
            1,
            2,
        ),
    ];
    for config in bad {
        let error = WarmPool::new(Arc::new(MockLauncher::default()), config).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
    }
    let unsupported = LaunchOptions {
        stealth: true,
        ..LaunchOptions::for_engine(EngineKind::Lightpanda)
    };
    let error = WarmPool::new(
        Arc::new(MockLauncher::default()),
        WarmPoolConfig::new(unsupported, 0, 1),
    )
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::UnsupportedByEngine);
}

#[tokio::test]
async fn manager_only_serves_exact_matches() {
    let launcher = Arc::new(MockLauncher::default());
    let headful = LaunchOptions {
        render_mode: RenderMode::Headful,
        display: Some(":99".into()),
        ..LaunchOptions::default()
    };
    let blood = LaunchOptions::for_engine(EngineKind::BloodBrowser);
    let manager = WarmPoolManager::new(
        Arc::clone(&launcher),
        vec![
            config(1, 2),
            WarmPoolConfig::new(headful.clone(), 1, 1),
            WarmPoolConfig::new(blood.clone(), 1, 2),
        ],
    )
    .unwrap();
    manager.maintain().await.unwrap();

    let slot = warm(manager.acquire(&headful).unwrap());
    assert_eq!(slot.render_mode(), RenderMode::Headful);
    let slot = warm(manager.acquire(&blood).unwrap());
    assert_eq!(slot.engine(), EngineKind::BloodBrowser);
    assert_eq!(
        manager.release_or_recycle(slot, SlotUse::Used).await,
        Ok(ReleaseOutcome::Recycled)
    );

    let proxied = LaunchOptions {
        proxy_url: Some("http://proxy:3128".into()),
        ..LaunchOptions::default()
    };
    let cold = manager.acquire(&proxied).unwrap();
    let Acquisition::Cold(plan) = &cold else {
        panic!("a warm slot has no proxy")
    };
    assert_eq!(plan.options(), &proxied);
    let slot = cold.into_slot(manager.launcher()).await.unwrap();
    assert_eq!(
        manager.release_or_recycle(slot, SlotUse::Pristine).await,
        Ok(ReleaseOutcome::Discarded)
    );

    assert_eq!(manager.stats().len(), 3);
    manager.close().await.unwrap();
    let error = WarmPoolManager::new(launcher, vec![config(0, 1), config(0, 2)]).unwrap_err();
    assert_eq!(error.code, ErrorCode::AlreadyExists);
}
