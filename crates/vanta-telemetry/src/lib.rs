#![forbid(unsafe_code)]

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::{self, Write as _};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use vanta_proto::{ControlMode, ErrorCode, SessionState, VantaError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Cdp,
    Navigation,
    Console,
    Network,
    Process,
    System,
    Audit,
    Lifecycle,
    #[serde(rename = "webrtc")]
    WebRtc,
}

impl Category {
    pub const ALL: [Self; 9] = [
        Self::Cdp,
        Self::Navigation,
        Self::Console,
        Self::Network,
        Self::Process,
        Self::System,
        Self::Audit,
        Self::Lifecycle,
        Self::WebRtc,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cdp => "cdp",
            Self::Navigation => "navigation",
            Self::Console => "console",
            Self::Network => "network",
            Self::Process => "process",
            Self::System => "system",
            Self::Audit => "audit",
            Self::Lifecycle => "lifecycle",
            Self::WebRtc => "webrtc",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "cdp" => Some(Self::Cdp),
            "navigation" => Some(Self::Navigation),
            "console" => Some(Self::Console),
            "network" => Some(Self::Network),
            "process" => Some(Self::Process),
            "system" => Some(Self::System),
            "audit" => Some(Self::Audit),
            "lifecycle" => Some(Self::Lifecycle),
            "webrtc" | "web-rtc" | "web_rtc" => Some(Self::WebRtc),
            _ => None,
        }
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub category: Category,
    pub name: String,
    pub session_id: Option<String>,
    pub payload: Value,
}

impl Event {
    pub fn new(category: Category, name: impl Into<String>, payload: Value) -> Self {
        Self {
            category,
            name: name.into(),
            session_id: None,
            payload,
        }
    }

    pub fn with_session(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn lifecycle_transition(
        session_id: impl Into<String>,
        from: SessionState,
        to: SessionState,
    ) -> Self {
        Self::new(
            Category::Lifecycle,
            "session.state_transition",
            json!({ "from": from, "to": to }),
        )
        .with_session(session_id)
    }

    pub fn control_mode_changed(session_id: impl Into<String>, mode: ControlMode) -> Self {
        Self::new(
            Category::Audit,
            "session.control_mode_changed",
            json!({ "control_mode": mode }),
        )
        .with_session(session_id)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub event: Event,
}

pub trait Clock: Send + Sync {
    fn now_unix_ms(&self) -> u64;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> u64 {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        u64::try_from(millis).unwrap_or(u64::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryConfig {
    pub enabled: bool,
    pub enabled_categories: BTreeSet<Category>,
    pub max_buffer_len: usize,
    pub session_id: Option<String>,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            enabled_categories: Category::ALL.into_iter().collect(),
            max_buffer_len: 4096,
            session_id: None,
        }
    }
}

impl TelemetryConfig {
    pub fn with_categories(categories: impl IntoIterator<Item = Category>) -> Self {
        Self {
            enabled: true,
            enabled_categories: categories.into_iter().collect(),
            ..Self::default()
        }
    }

    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    pub fn with_max_buffer_len(mut self, max_buffer_len: usize) -> Self {
        self.max_buffer_len = max_buffer_len;
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn is_category_enabled(&self, category: Category) -> bool {
        self.enabled && self.enabled_categories.contains(&category)
    }

    pub fn validate(&self) -> Result<(), VantaError> {
        if self.enabled && self.max_buffer_len == 0 {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "max_buffer_len must be > 0 when telemetry is enabled",
            ));
        }
        Ok(())
    }
}

struct TelemetryState {
    config: TelemetryConfig,
    buffer: VecDeque<Envelope>,
    next_seq: u64,
    dropped_count: u64,
    last_event_timestamp_ms: u64,
    published_by_category: BTreeMap<Category, u64>,
    filtered_by_category: BTreeMap<Category, u64>,
}

impl TelemetryState {
    fn new(config: TelemetryConfig) -> Self {
        let capacity = config.max_buffer_len.min(4096);
        Self {
            config,
            buffer: VecDeque::with_capacity(capacity),
            next_seq: 1,
            dropped_count: 0,
            last_event_timestamp_ms: 0,
            published_by_category: BTreeMap::new(),
            filtered_by_category: BTreeMap::new(),
        }
    }

    fn trim_to_capacity(&mut self) {
        while self.buffer.len() > self.config.max_buffer_len {
            if self.buffer.pop_front().is_some() {
                self.dropped_count += 1;
            }
        }
    }
}

pub struct TelemetrySession {
    inner: Mutex<TelemetryState>,
    clock: Arc<dyn Clock>,
}

impl TelemetrySession {
    pub fn new(config: TelemetryConfig) -> Self {
        Self::with_clock(config, Arc::new(SystemClock))
    }

    pub fn with_clock(config: TelemetryConfig, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Mutex::new(TelemetryState::new(config)),
            clock,
        }
    }

    pub fn publish(&self, mut event: Event) -> Option<Envelope> {
        let mut state = self.inner.lock();
        if !state.config.is_category_enabled(event.category) {
            *state
                .filtered_by_category
                .entry(event.category)
                .or_insert(0) += 1;
            return None;
        }

        if event.session_id.is_none() {
            event.session_id = state.config.session_id.clone();
        }

        let seq = state.next_seq;
        state.next_seq += 1;
        let timestamp_ms = self.clock.now_unix_ms();
        state.last_event_timestamp_ms = timestamp_ms;
        *state
            .published_by_category
            .entry(event.category)
            .or_insert(0) += 1;

        let envelope = Envelope {
            seq,
            timestamp_ms,
            event,
        };

        if state.config.max_buffer_len == 0 {
            state.dropped_count += 1;
        } else {
            while state.buffer.len() >= state.config.max_buffer_len {
                if state.buffer.pop_front().is_some() {
                    state.dropped_count += 1;
                }
            }
            state.buffer.push_back(envelope.clone());
        }

        Some(envelope)
    }

    pub fn drain(&self) -> Vec<Envelope> {
        let mut state = self.inner.lock();
        state.buffer.drain(..).collect()
    }

    pub fn snapshot(&self) -> Vec<Envelope> {
        let state = self.inner.lock();
        state.buffer.iter().cloned().collect()
    }

    pub fn buffered_len(&self) -> usize {
        self.inner.lock().buffer.len()
    }

    pub fn dropped_count(&self) -> u64 {
        self.inner.lock().dropped_count
    }

    pub fn published_count(&self) -> u64 {
        self.inner.lock().published_by_category.values().sum()
    }

    pub fn filtered_count(&self) -> u64 {
        self.inner.lock().filtered_by_category.values().sum()
    }

    pub fn config(&self) -> TelemetryConfig {
        self.inner.lock().config.clone()
    }

    pub fn update_config(&self, config: TelemetryConfig) {
        let mut state = self.inner.lock();
        state.config = config;
        state.trim_to_capacity();
    }

    pub fn snapshot_prometheus_text(&self) -> String {
        let state = self.inner.lock();
        let mut out = String::with_capacity(1024);

        let _ = writeln!(
            out,
            "# HELP vanta_telemetry_events_published_total Total telemetry events accepted by the gate."
        );
        let _ = writeln!(out, "# TYPE vanta_telemetry_events_published_total counter");
        for cat in Category::ALL {
            let count = state.published_by_category.get(&cat).copied().unwrap_or(0);
            let _ = writeln!(
                out,
                "vanta_telemetry_events_published_total{{category=\"{}\"}} {}",
                cat.as_str(),
                count
            );
        }

        let _ = writeln!(
            out,
            "# HELP vanta_telemetry_events_filtered_total Total telemetry events rejected by gating."
        );
        let _ = writeln!(out, "# TYPE vanta_telemetry_events_filtered_total counter");
        for cat in Category::ALL {
            let count = state.filtered_by_category.get(&cat).copied().unwrap_or(0);
            let _ = writeln!(
                out,
                "vanta_telemetry_events_filtered_total{{category=\"{}\"}} {}",
                cat.as_str(),
                count
            );
        }

        let _ = writeln!(
            out,
            "# HELP vanta_telemetry_events_dropped_total Total telemetry events evicted from the bounded ring buffer."
        );
        let _ = writeln!(out, "# TYPE vanta_telemetry_events_dropped_total counter");
        let _ = writeln!(
            out,
            "vanta_telemetry_events_dropped_total {}",
            state.dropped_count
        );

        let _ = writeln!(
            out,
            "# HELP vanta_telemetry_buffer_len Current number of buffered telemetry envelopes."
        );
        let _ = writeln!(out, "# TYPE vanta_telemetry_buffer_len gauge");
        let _ = writeln!(out, "vanta_telemetry_buffer_len {}", state.buffer.len());

        let _ = writeln!(
            out,
            "# HELP vanta_telemetry_buffer_capacity Configured ring buffer capacity."
        );
        let _ = writeln!(out, "# TYPE vanta_telemetry_buffer_capacity gauge");
        let _ = writeln!(
            out,
            "vanta_telemetry_buffer_capacity {}",
            state.config.max_buffer_len
        );

        let _ = writeln!(
            out,
            "# HELP vanta_telemetry_enabled Whether telemetry collection is enabled (1) or disabled (0)."
        );
        let _ = writeln!(out, "# TYPE vanta_telemetry_enabled gauge");
        let _ = writeln!(
            out,
            "vanta_telemetry_enabled {}",
            u8::from(state.config.enabled)
        );

        let _ = writeln!(
            out,
            "# HELP vanta_telemetry_last_event_timestamp_ms Wall-clock Unix epoch milliseconds of the last published event."
        );
        let _ = writeln!(out, "# TYPE vanta_telemetry_last_event_timestamp_ms gauge");
        let _ = writeln!(
            out,
            "vanta_telemetry_last_event_timestamp_ms {}",
            state.last_event_timestamp_ms
        );

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    struct FakeClock {
        now_ms: AtomicU64,
    }

    impl FakeClock {
        fn new(initial_ms: u64) -> Self {
            Self {
                now_ms: AtomicU64::new(initial_ms),
            }
        }

        fn advance(&self, delta_ms: u64) {
            self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }
    }

    impl Clock for FakeClock {
        fn now_unix_ms(&self) -> u64 {
            self.now_ms.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn category_gating_accepts_enabled_and_filters_disabled() {
        let clock = Arc::new(FakeClock::new(1_700_000_000_000));
        let cfg = TelemetryConfig::with_categories([Category::Navigation, Category::Audit])
            .with_session_id("sess-1");
        let session = TelemetrySession::with_clock(cfg, clock);

        let accepted = session.publish(Event::new(
            Category::Navigation,
            "page.goto",
            json!({ "url": "https://example.com" }),
        ));
        assert!(accepted.is_some());
        let env = accepted.expect("navigation should pass gate");
        assert_eq!(env.seq, 1);
        assert_eq!(env.event.session_id.as_deref(), Some("sess-1"));

        let filtered_cdp = session.publish(Event::new(Category::Cdp, "cdp.recv", json!({})));
        assert!(filtered_cdp.is_none());

        let filtered_webrtc =
            session.publish(Event::new(Category::WebRtc, "webrtc.ice", json!({})));
        assert!(filtered_webrtc.is_none());

        let audit = session.publish(Event::control_mode_changed(
            "sess-1",
            ControlMode::ReadOnlyLocked,
        ));
        assert!(audit.is_some());
        assert_eq!(audit.expect("audit should pass").seq, 2);

        assert_eq!(session.published_count(), 2);
        assert_eq!(session.filtered_count(), 2);
        assert_eq!(session.buffered_len(), 2);

        session.update_config(TelemetryConfig::disabled());
        assert!(
            session
                .publish(Event::new(Category::Navigation, "page.reload", json!({})))
                .is_none()
        );
        assert_eq!(session.filtered_count(), 3);
    }

    #[test]
    fn wall_clock_stamping_uses_injected_and_system_unix_epoch_ms() {
        let clock = Arc::new(FakeClock::new(1_765_000_000_123));
        let session = TelemetrySession::with_clock(TelemetryConfig::default(), clock.clone());

        let e1 = session
            .publish(Event::new(Category::System, "boot", json!({})))
            .expect("published");
        assert_eq!(e1.timestamp_ms, 1_765_000_000_123);

        clock.advance(2_500);
        let e2 = session
            .publish(Event::lifecycle_transition(
                "s-42",
                SessionState::WarmIdle,
                SessionState::Ready,
            ))
            .expect("published");
        assert_eq!(e2.timestamp_ms, 1_765_000_002_623);

        let prod_session = TelemetrySession::new(TelemetryConfig::default());
        let prod_env = prod_session
            .publish(Event::new(Category::Process, "spawn", json!({ "pid": 42 })))
            .expect("published");
        assert!(
            prod_env.timestamp_ms >= 1_577_836_800_000,
            "expected Unix epoch ms, got {}",
            prod_env.timestamp_ms
        );
    }

    #[test]
    fn bounded_ring_evicts_oldest_and_tracks_dropped_count() {
        let clock = Arc::new(FakeClock::new(1_700_000_000_000));
        let cfg = TelemetryConfig::default().with_max_buffer_len(3);
        let session = TelemetrySession::with_clock(cfg, clock);

        for i in 1..=5 {
            session.publish(Event::new(Category::Console, format!("log-{i}"), json!(i)));
        }

        assert_eq!(session.published_count(), 5);
        assert_eq!(session.buffered_len(), 3);
        assert_eq!(session.dropped_count(), 2);

        let drained = session.drain();
        assert_eq!(drained.len(), 3);
        let names: Vec<&str> = drained.iter().map(|e| e.event.name.as_str()).collect();
        assert_eq!(names, vec!["log-3", "log-4", "log-5"]);
        let seqs: Vec<u64> = drained.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![3, 4, 5]);

        assert_eq!(session.buffered_len(), 0);
        assert_eq!(session.dropped_count(), 2);
        assert!(session.drain().is_empty());
    }

    #[test]
    fn shrinking_config_capacity_evicts_and_counts_drops() {
        let clock = Arc::new(FakeClock::new(1_700_000_000_000));
        let session =
            TelemetrySession::with_clock(TelemetryConfig::default().with_max_buffer_len(5), clock);

        for i in 1..=4 {
            session.publish(Event::new(Category::Network, format!("req-{i}"), json!(i)));
        }
        assert_eq!(session.dropped_count(), 0);

        session.update_config(TelemetryConfig::default().with_max_buffer_len(2));
        assert_eq!(session.buffered_len(), 2);
        assert_eq!(session.dropped_count(), 2);

        let remaining: Vec<String> = session.drain().into_iter().map(|e| e.event.name).collect();
        assert_eq!(remaining, vec!["req-3", "req-4"]);
    }

    #[test]
    fn prometheus_text_renders_all_metrics_and_categories() {
        let clock = Arc::new(FakeClock::new(1_765_432_100_000));
        let cfg = TelemetryConfig::with_categories([Category::Cdp, Category::WebRtc])
            .with_max_buffer_len(2);
        let session = TelemetrySession::with_clock(cfg, clock);

        session.publish(Event::new(Category::Cdp, "cdp.1", json!({})));
        session.publish(Event::new(Category::Cdp, "cdp.2", json!({})));
        session.publish(Event::new(Category::WebRtc, "webrtc.1", json!({})));
        session.publish(Event::new(Category::Network, "net.filtered", json!({})));

        let metrics = session.snapshot_prometheus_text();

        assert!(metrics.contains("# TYPE vanta_telemetry_events_published_total counter\n"));
        assert!(metrics.contains("vanta_telemetry_events_published_total{category=\"cdp\"} 2\n"));
        assert!(
            metrics.contains("vanta_telemetry_events_published_total{category=\"webrtc\"} 1\n")
        );
        assert!(
            metrics.contains("vanta_telemetry_events_published_total{category=\"network\"} 0\n")
        );

        assert!(metrics.contains("# TYPE vanta_telemetry_events_filtered_total counter\n"));
        assert!(
            metrics.contains("vanta_telemetry_events_filtered_total{category=\"network\"} 1\n")
        );
        assert!(metrics.contains("vanta_telemetry_events_filtered_total{category=\"cdp\"} 0\n"));

        assert!(metrics.contains("# TYPE vanta_telemetry_events_dropped_total counter\n"));
        assert!(metrics.contains("vanta_telemetry_events_dropped_total 1\n"));

        assert!(metrics.contains("# TYPE vanta_telemetry_buffer_len gauge\n"));
        assert!(metrics.contains("vanta_telemetry_buffer_len 2\n"));

        assert!(metrics.contains("# TYPE vanta_telemetry_buffer_capacity gauge\n"));
        assert!(metrics.contains("vanta_telemetry_buffer_capacity 2\n"));

        assert!(metrics.contains("# TYPE vanta_telemetry_enabled gauge\n"));
        assert!(metrics.contains("vanta_telemetry_enabled 1\n"));

        assert!(metrics.contains("# TYPE vanta_telemetry_last_event_timestamp_ms gauge\n"));
        assert!(metrics.contains("vanta_telemetry_last_event_timestamp_ms 1765432100000\n"));
    }

    #[test]
    fn concurrent_publish_is_thread_safe_and_preserves_accounting() {
        let clock = Arc::new(FakeClock::new(1_700_000_000_000));
        let session = Arc::new(TelemetrySession::with_clock(
            TelemetryConfig::default().with_max_buffer_len(50),
            clock,
        ));

        let mut handles = Vec::new();
        for t in 0..4 {
            let s = Arc::clone(&session);
            handles.push(thread::spawn(move || {
                for i in 0..25 {
                    s.publish(Event::new(
                        Category::System,
                        format!("t{t}-{i}"),
                        json!({ "thread": t, "i": i }),
                    ));
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread panicked");
        }

        assert_eq!(session.published_count(), 100);
        assert_eq!(session.buffered_len(), 50);
        assert_eq!(session.dropped_count(), 50);
        assert_eq!(session.drain().len(), 50);
    }

    #[test]
    fn category_round_trips_and_config_validation() {
        for cat in Category::ALL {
            assert_eq!(Category::parse(cat.as_str()), Some(cat));
            let serialized = serde_json::to_string(&cat).expect("serialize");
            let deserialized: Category = serde_json::from_str(&serialized).expect("deserialize");
            assert_eq!(deserialized, cat);
        }
        assert_eq!(Category::parse("unknown"), None);

        let bad_cfg = TelemetryConfig::default().with_max_buffer_len(0);
        let err = bad_cfg.validate().expect_err("zero buffer should fail");
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert!(
            TelemetryConfig::disabled()
                .with_max_buffer_len(0)
                .validate()
                .is_ok()
        );
    }
}
