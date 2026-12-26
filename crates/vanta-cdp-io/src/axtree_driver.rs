use crate::client::CdpTransport;
use bytes::BytesMut;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use vanta_axtree::{
    ActionabilityReport, AxArena, AxBounds, AxNodeId, Locator, SnapshotDiff, SnapshotOptions,
    check_actionability, diff_snapshots, format_snapshot_and_build_refs, parse_cdp_axtree,
    require_actionable,
};
use vanta_proto::{ErrorCode, VantaError};

pub const DEFAULT_DRIVER_TIMEOUT_MS: u64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotResult {
    pub text: String,

    pub diff: Option<SnapshotDiff>,

    pub ref_count: usize,

    pub node_count: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTarget {
    pub node_id: AxNodeId,
    pub backend_dom_node_id: Option<i64>,
    pub role: String,
    pub name: String,
    pub bounds: Option<AxBounds>,
    pub actionability: ActionabilityReport,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClickResult {
    pub x: f64,
    pub y: f64,
    pub target: ResolvedTarget,
}

struct SessionSnapshotState {
    arena: AxArena,
    last_snapshot: String,
}

pub struct AxTreeDriver<T: CdpTransport> {
    transport: T,
    timeout_ms: u64,
    sessions: Mutex<HashMap<String, SessionSnapshotState>>,
}

impl<T: CdpTransport> AxTreeDriver<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            timeout_ms: DEFAULT_DRIVER_TIMEOUT_MS,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub async fn snapshot(
        &self,
        session_id: Option<&str>,
        opts: &SnapshotOptions,
    ) -> Result<SnapshotResult, VantaError> {
        let raw_json = self
            .transport
            .call(
                "Accessibility.getFullAXTree",
                None,
                session_id,
                self.timeout_ms,
            )
            .await?;

        let mut arena = parse_cdp_axtree(&raw_json)?;
        let mut buf = BytesMut::with_capacity(arena.len().saturating_mul(48));
        let refs = format_snapshot_and_build_refs(&arena, opts, &mut buf)?;
        let ref_count = refs.len();
        *arena.refs_mut() = refs;
        let node_count = arena.len();

        let text = String::from_utf8(buf.to_vec()).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "formatted AXTree snapshot was not valid UTF-8",
                err.to_string(),
            )
        })?;

        let key = session_key(session_id);
        let diff = {
            let mut sessions = self.sessions.lock();
            let diff = sessions
                .get(&key)
                .map(|prev| diff_snapshots(&prev.last_snapshot, &text));
            sessions.insert(
                key,
                SessionSnapshotState {
                    arena,
                    last_snapshot: text.clone(),
                },
            );
            diff
        };

        Ok(SnapshotResult {
            text,
            diff,
            ref_count,
            node_count,
        })
    }

    pub fn resolve(
        &self,
        session_id: Option<&str>,
        locator: &Locator,
    ) -> Result<ResolvedTarget, VantaError> {
        let key = session_key(session_id);
        let sessions = self.sessions.lock();
        let state = sessions.get(&key).ok_or_else(|| {
            VantaError::new(
                ErrorCode::NotReady,
                "no AXTree snapshot cached for session; call snapshot() first",
            )
        })?;
        let node_id = locator.resolve(&state.arena)?;
        let node = state.arena.get(node_id).ok_or_else(|| {
            VantaError::new(ErrorCode::NotFound, "resolved node missing from arena")
        })?;
        Ok(ResolvedTarget {
            node_id,
            backend_dom_node_id: node.backend_dom_node_id,
            role: node.role.clone(),
            name: node.name.clone(),
            bounds: node.bounds,
            actionability: check_actionability(node),
        })
    }

    pub async fn resolve_actionable(
        &self,
        session_id: Option<&str>,
        locator: &Locator,
    ) -> Result<ResolvedTarget, VantaError> {
        let key = session_key(session_id);
        let (node_id, mut node) = {
            let sessions = self.sessions.lock();
            let state = sessions.get(&key).ok_or_else(|| {
                VantaError::new(
                    ErrorCode::NotReady,
                    "no AXTree snapshot cached for session; call snapshot() first",
                )
            })?;
            let node_id = locator.resolve(&state.arena)?;
            let node = state
                .arena
                .get(node_id)
                .ok_or_else(|| {
                    VantaError::new(ErrorCode::NotFound, "resolved node missing from arena")
                })?
                .clone();
            (node_id, node)
        };

        if node.bounds.is_none()
            && let Some(backend_id) = node.backend_dom_node_id
            && let Some(bounds) = self.fetch_box_model_bounds(session_id, backend_id).await
        {
            node.bounds = Some(bounds);
            let mut sessions = self.sessions.lock();
            if let Some(state) = sessions.get_mut(&key)
                && let Some(stored) = state.arena.get_mut(node_id)
            {
                stored.bounds = Some(bounds);
            }
        }

        require_actionable(&node)?;
        let actionability = check_actionability(&node);

        Ok(ResolvedTarget {
            node_id,
            backend_dom_node_id: node.backend_dom_node_id,
            role: node.role,
            name: node.name,
            bounds: node.bounds,
            actionability,
        })
    }

    pub async fn focus(
        &self,
        session_id: Option<&str>,
        locator: &Locator,
    ) -> Result<ResolvedTarget, VantaError> {
        let target = self.resolve_actionable(session_id, locator).await?;
        let backend_id = target.backend_dom_node_id.ok_or_else(|| {
            VantaError::new(
                ErrorCode::NotReady,
                format!(
                    "element '{}' ({}) has no backendDOMNodeId for DOM.focus",
                    target.name, target.role
                ),
            )
        })?;
        self.call_dom_focus(session_id, backend_id).await?;
        Ok(target)
    }

    pub async fn click(
        &self,
        session_id: Option<&str>,
        locator: &Locator,
    ) -> Result<ClickResult, VantaError> {
        let target = self.resolve_actionable(session_id, locator).await?;
        let bounds = target.bounds.ok_or_else(|| {
            VantaError::with_detail(
                ErrorCode::NotReady,
                format!(
                    "element '{}' ({}) has zero or missing bounds",
                    target.name, target.role
                ),
                "zero_bounds",
            )
        })?;
        let (x, y) = bounds.center();

        self.dispatch_mouse_event(session_id, "mouseMoved", x, y, None, 0, 0.0, 0.0, 0)
            .await?;
        self.dispatch_mouse_event(
            session_id,
            "mousePressed",
            x,
            y,
            Some("left"),
            1,
            0.0,
            0.0,
            0,
        )
        .await?;
        self.dispatch_mouse_event(
            session_id,
            "mouseReleased",
            x,
            y,
            Some("left"),
            1,
            0.0,
            0.0,
            0,
        )
        .await?;

        Ok(ClickResult { x, y, target })
    }

    pub async fn fill(
        &self,
        session_id: Option<&str>,
        locator: &Locator,
        text: &str,
    ) -> Result<ResolvedTarget, VantaError> {
        let target = self.resolve_actionable(session_id, locator).await?;
        if let Some(backend_id) = target.backend_dom_node_id {
            self.call_dom_focus(session_id, backend_id).await?;
        } else if let Some(bounds) = target.bounds {
            let (x, y) = bounds.center();
            self.dispatch_mouse_event(
                session_id,
                "mousePressed",
                x,
                y,
                Some("left"),
                1,
                0.0,
                0.0,
                0,
            )
            .await?;
            self.dispatch_mouse_event(
                session_id,
                "mouseReleased",
                x,
                y,
                Some("left"),
                1,
                0.0,
                0.0,
                0,
            )
            .await?;
        }

        let mut char_buf = [0u8; 4];
        for ch in text.chars() {
            let s = ch.encode_utf8(&mut char_buf);
            self.dispatch_key_event(session_id, "keyDown", s, None, Some(s), 0)
                .await?;
            self.dispatch_key_event(session_id, "keyUp", s, None, None, 0)
                .await?;
        }

        Ok(target)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_mouse_event(
        &self,
        session_id: Option<&str>,
        event_type: &str,
        x: f64,
        y: f64,
        button: Option<&str>,
        click_count: u32,
        delta_x: f64,
        delta_y: f64,
        modifiers: u32,
    ) -> Result<(), VantaError> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct MouseParams<'a> {
            #[serde(rename = "type")]
            event_type: &'a str,
            x: f64,
            y: f64,
            #[serde(skip_serializing_if = "Option::is_none")]
            button: Option<&'a str>,
            #[serde(skip_serializing_if = "is_zero_u32")]
            click_count: u32,
            #[serde(skip_serializing_if = "is_zero_f64")]
            delta_x: f64,
            #[serde(skip_serializing_if = "is_zero_f64")]
            delta_y: f64,
            #[serde(skip_serializing_if = "is_zero_u32")]
            modifiers: u32,
        }

        let params = serde_json::to_string(&MouseParams {
            event_type,
            x,
            y,
            button,
            click_count,
            delta_x,
            delta_y,
            modifiers,
        })
        .map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "failed to serialize Input.dispatchMouseEvent params",
                err.to_string(),
            )
        })?;

        self.transport
            .call(
                "Input.dispatchMouseEvent",
                Some(&params),
                session_id,
                self.timeout_ms,
            )
            .await?;
        Ok(())
    }

    pub async fn dispatch_key_event(
        &self,
        session_id: Option<&str>,
        event_type: &str,
        key: &str,
        code: Option<&str>,
        text: Option<&str>,
        modifiers: u32,
    ) -> Result<(), VantaError> {
        #[derive(Serialize)]
        struct KeyParams<'a> {
            #[serde(rename = "type")]
            event_type: &'a str,
            key: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            code: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            text: Option<&'a str>,
            #[serde(skip_serializing_if = "is_zero_u32")]
            modifiers: u32,
        }

        let params = serde_json::to_string(&KeyParams {
            event_type,
            key,
            code,
            text,
            modifiers,
        })
        .map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "failed to serialize Input.dispatchKeyEvent params",
                err.to_string(),
            )
        })?;

        self.transport
            .call(
                "Input.dispatchKeyEvent",
                Some(&params),
                session_id,
                self.timeout_ms,
            )
            .await?;
        Ok(())
    }

    pub fn last_snapshot(&self, session_id: Option<&str>) -> Option<String> {
        let key = session_key(session_id);
        self.sessions
            .lock()
            .get(&key)
            .map(|s| s.last_snapshot.clone())
    }

    pub fn clear_session(&self, session_id: Option<&str>) {
        let key = session_key(session_id);
        self.sessions.lock().remove(&key);
    }

    async fn call_dom_focus(
        &self,
        session_id: Option<&str>,
        backend_node_id: i64,
    ) -> Result<(), VantaError> {
        let params = json!({ "backendNodeId": backend_node_id }).to_string();
        self.transport
            .call("DOM.focus", Some(&params), session_id, self.timeout_ms)
            .await?;
        Ok(())
    }

    async fn fetch_box_model_bounds(
        &self,
        session_id: Option<&str>,
        backend_node_id: i64,
    ) -> Option<AxBounds> {
        let params = json!({ "backendNodeId": backend_node_id }).to_string();
        let raw = self
            .transport
            .call(
                "DOM.getBoxModel",
                Some(&params),
                session_id,
                self.timeout_ms,
            )
            .await
            .ok()?;
        let val: Value = serde_json::from_str(&raw).ok()?;
        let model = val.get("model")?;
        let quad = model
            .get("border")
            .or_else(|| model.get("content"))
            .and_then(Value::as_array)?;
        quad_to_bounds(quad)
    }
}

fn session_key(session_id: Option<&str>) -> String {
    session_id.unwrap_or_default().to_owned()
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

fn quad_to_bounds(quad: &[Value]) -> Option<AxBounds> {
    if quad.len() < 8 {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    for pair in quad.as_chunks::<2>().0.iter().take(4) {
        let x = pair[0].as_f64()?;
        let y = pair[1].as_f64()?;
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }

    Some(AxBounds::new(min_x, min_y, max_x - min_x, max_y - min_y))
}
