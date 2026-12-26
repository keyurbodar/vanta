#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vanta_engines::{
    ControlProtocol, EngineEndpoint, EngineLauncher, EngineProcess, LaunchPlan, LaunchedEngine,
};
use vanta_proto::{ErrorCode, VantaError};

#[derive(Debug, Default)]
pub struct MockLauncher {
    pub launches: AtomicU32,

    pub failing: Mutex<Vec<u32>>,
    pub boot_time: Duration,
    pub shutdowns: Arc<AtomicUsize>,

    pub running: Arc<AtomicUsize>,
    pub alive: Mutex<Vec<Arc<AtomicBool>>>,
}

impl MockLauncher {
    pub fn launches(&self) -> u32 {
        self.launches.load(Ordering::SeqCst)
    }

    pub fn running(&self) -> usize {
        self.running.load(Ordering::SeqCst)
    }

    pub fn shutdowns(&self) -> usize {
        self.shutdowns.load(Ordering::SeqCst)
    }

    pub fn crash(&self, pid: u32) {
        self.alive.lock().unwrap()[pid as usize - 1].store(false, Ordering::SeqCst);
    }
}

#[derive(Debug)]
pub struct MockProcess {
    pid: u32,
    alive: Arc<AtomicBool>,
    shutdowns: Arc<AtomicUsize>,
    running: Arc<AtomicUsize>,
}

impl EngineProcess for MockProcess {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn is_alive(&mut self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    async fn shutdown(self) -> Result<(), VantaError> {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl Drop for MockProcess {
    fn drop(&mut self) {
        self.running.fetch_sub(1, Ordering::SeqCst);
    }
}

impl EngineLauncher for MockLauncher {
    type Process = MockProcess;

    async fn launch(&self, _plan: &LaunchPlan) -> Result<LaunchedEngine<MockProcess>, VantaError> {
        let pid = self.launches.fetch_add(1, Ordering::SeqCst) + 1;
        let alive = Arc::new(AtomicBool::new(true));
        self.alive.lock().unwrap().push(Arc::clone(&alive));
        if !self.boot_time.is_zero() {
            tokio::time::sleep(self.boot_time).await;
        }
        if self.failing.lock().unwrap().contains(&pid) {
            return Err(VantaError::new(ErrorCode::TargetCrashed, "mock crash"));
        }
        self.running.fetch_add(1, Ordering::SeqCst);
        let port = 9000 + pid as u16;
        Ok(LaunchedEngine {
            endpoint: EngineEndpoint {
                protocol: ControlProtocol::Cdp,
                port,
                ws_url: format!("ws://127.0.0.1:{port}/devtools/browser/{pid}"),
                browser_version: Some("Mock/1".into()),
                user_agent: None,
            },
            process: MockProcess {
                pid,
                alive,
                shutdowns: Arc::clone(&self.shutdowns),
                running: Arc::clone(&self.running),
            },
        })
    }
}
