use parking_lot::Mutex;
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use tokio::sync::broadcast;
use vanta_cdp_io::{CdpEventFrame, CdpTransport};
use vanta_proto::VantaError;

struct MockPageState {
    url: String,
    title: String,
    history: Vec<String>,
    history_index: usize,
}

impl Default for MockPageState {
    fn default() -> Self {
        Self {
            url: "about:blank".to_owned(),
            title: "Vanta".to_owned(),
            history: vec!["about:blank".to_owned()],
            history_index: 0,
        }
    }
}

pub(super) struct MockCdpTransport {
    state: Mutex<MockPageState>,
    events_tx: broadcast::Sender<CdpEventFrame>,
}

impl MockCdpTransport {
    pub(super) fn new() -> Self {
        let (events_tx, _) = broadcast::channel(16);
        Self {
            state: Mutex::new(MockPageState::default()),
            events_tx,
        }
    }
}

impl CdpTransport for MockCdpTransport {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params_json: Option<&'a str>,
        _session_id: Option<&'a str>,
        _timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<String, VantaError>> + Send + 'a>> {
        Box::pin(async move {
            let params: Value = params_json
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            match method {
                "Page.enable"
                | "DOM.enable"
                | "Accessibility.enable"
                | "Runtime.enable"
                | "DOM.focus"
                | "Input.dispatchMouseEvent"
                | "Input.dispatchKeyEvent"
                | "Input.insertText"
                | "Page.reload" => Ok("{}".to_owned()),
                "Page.navigate" => {
                    let url = params
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("about:blank")
                        .to_owned();
                    let mut st = self.state.lock();
                    st.url = url.clone();
                    let next_len = st.history_index + 1;
                    st.history.truncate(next_len);
                    st.history.push(url);
                    st.history_index = st.history.len() - 1;
                    Ok(json!({ "frameId": "mock-frame-1" }).to_string())
                }
                "Page.getNavigationHistory" => {
                    let st = self.state.lock();
                    let entries: Vec<Value> = st
                        .history
                        .iter()
                        .enumerate()
                        .map(|(idx, u)| json!({ "id": idx as i64, "url": u, "title": st.title }))
                        .collect();
                    Ok(json!({
                        "currentIndex": st.history_index,
                        "entries": entries,
                    })
                    .to_string())
                }
                "Page.navigateToHistoryEntry" => {
                    let entry_id =
                        params.get("entryId").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let mut st = self.state.lock();
                    if let Some(u) = st.history.get(entry_id).cloned() {
                        st.history_index = entry_id;
                        st.url = u;
                    }
                    Ok("{}".to_owned())
                }
                "Accessibility.getFullAXTree" => {
                    let st = self.state.lock();
                    Ok(json!({
                        "nodes": [{
                            "nodeId": "1",
                            "ignored": false,
                            "role": { "type": "role", "value": "RootWebArea" },
                            "name": { "type": "computedString", "value": st.title },
                            "childIds": []
                        }]
                    })
                    .to_string())
                }
                "Runtime.evaluate" => {
                    let expr = params
                        .get("expression")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let st = self.state.lock();
                    let value = if expr.contains("readyState") {
                        json!({
                            "readyState": "complete",
                            "href": st.url,
                            "title": st.title,
                        })
                    } else if expr == "window.location.href" {
                        json!(st.url)
                    } else if expr == "document.title" {
                        json!(st.title)
                    } else if expr.contains("innerText") {
                        json!("")
                    } else if expr.contains("outerHTML") {
                        json!("<html><body></body></html>")
                    } else {
                        json!(true)
                    };
                    Ok(json!({ "result": { "type": "object", "value": value } }).to_string())
                }
                "Target.getTargets" => {
                    let st = self.state.lock();
                    Ok(json!({ "targetInfos": [{
                        "targetId": "mock-target-1",
                        "type": "page",
                        "url": st.url,
                        "title": st.title,
                    }] })
                    .to_string())
                }
                "Target.attachToTarget" => Ok(json!({ "sessionId": "mock-session-1" }).to_string()),
                "Page.captureScreenshot" => Ok(json!({ "data": "iVBORw0KGgo=" }).to_string()),
                _ => Ok("{}".to_owned()),
            }
        })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<CdpEventFrame> {
        self.events_tx.subscribe()
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<(), VantaError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}
