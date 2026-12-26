use crate::egress::EgressGate;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{broadcast, watch};
use vanta_cdp_io::{CdpEventFrame, CdpTransport};
use vanta_proto::{ErrorCode, VantaError};

const MAX_MESSAGES: usize = 500;
const MAX_REQUESTS: usize = 1_000;
const MAX_BLOCKED: usize = 100;
const EVENT_CALL_TIMEOUT_MS: u64 = 10_000;

#[derive(Debug, Clone)]
pub(super) struct Dialog {
    pub opened: Instant,
    pub cdp_session: Option<String>,
    pub kind: String,
    pub message: String,
    pub default_prompt: String,
}

impl Dialog {
    pub(super) fn to_json(&self) -> Value {
        json!({
            "type": self.kind,
            "message": self.message,
            "default_prompt": self.default_prompt,
        })
    }
}

#[derive(Debug, Clone)]
pub(super) struct Route {
    pub pattern: String,

    pub fulfill: Option<Fulfillment>,
}

#[derive(Debug, Clone)]
pub(super) struct Fulfillment {
    pub status: u16,
    pub content_type: String,
    pub body_base64: String,
}

#[derive(Debug, Clone, Default)]
pub(super) struct RequestRecord {
    pub id: String,
    pub url: String,
    pub method: String,
    pub resource_type: String,
    pub request_headers: Value,
    pub wall_time: f64,
    pub started: f64,
    pub ended: Option<f64>,
    pub status: Option<u64>,
    pub status_text: String,
    pub mime_type: String,
    pub response_headers: Value,
    pub encoded_bytes: Option<f64>,
    pub error: Option<String>,
}

#[derive(Default)]
struct Requests {
    log: VecDeque<RequestRecord>,

    in_flight: HashMap<String, (Option<String>, String)>,
    idle_since: Option<Instant>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct BandwidthPolicy {
    pub block_ads: bool,
    pub block_images: bool,
    pub block_media: bool,
    pub block_stylesheets: bool,
}

#[derive(Debug, Clone, Default)]
pub(super) struct DownloadRecord {
    pub guid: String,
    pub url: String,
    pub suggested_filename: String,
    pub state: String,
    pub total_bytes: f64,
    pub received_bytes: f64,
}

pub(super) struct Observed {
    pub console: Mutex<VecDeque<Value>>,
    pub errors: Mutex<VecDeque<Value>>,
    pub routes: Mutex<Vec<Route>>,
    pub bandwidth: Mutex<BandwidthPolicy>,
    pub downloads: Mutex<Vec<DownloadRecord>>,
    pub dialog: watch::Sender<Option<Dialog>>,
    requests: Mutex<Requests>,

    contexts: Mutex<HashMap<(Option<String>, String), i64>>,
    blocked: Mutex<VecDeque<(Instant, VantaError)>>,

    detached: Mutex<HashSet<String>>,
}

impl Observed {
    pub(super) fn new() -> Self {
        Self {
            console: Mutex::default(),
            errors: Mutex::default(),
            routes: Mutex::default(),
            bandwidth: Mutex::default(),
            downloads: Mutex::default(),
            dialog: watch::channel(None).0,
            requests: Mutex::default(),
            contexts: Mutex::default(),
            blocked: Mutex::default(),
            detached: Mutex::default(),
        }
    }

    pub(super) fn requests(&self) -> Vec<RequestRecord> {
        self.requests.lock().log.iter().cloned().collect()
    }

    pub(super) fn clear_requests(&self) {
        self.requests.lock().log.clear();
    }

    pub(super) fn network_idle_for(&self, tab: Option<&str>) -> Option<std::time::Duration> {
        let requests = self.requests.lock();
        let mut in_flight = requests.in_flight.values();
        (!in_flight.any(|(session, _)| session.as_deref() == tab)).then(|| {
            requests
                .idle_since
                .map_or(std::time::Duration::MAX, |at| at.elapsed())
        })
    }

    pub(super) fn context_of(&self, cdp_session: Option<&str>, frame_id: &str) -> Option<i64> {
        self.contexts
            .lock()
            .get(&(cdp_session.map(str::to_owned), frame_id.to_owned()))
            .copied()
    }

    pub(super) fn blocked_since(&self, since: Instant) -> Option<VantaError> {
        let blocked = self.blocked.lock();
        blocked
            .back()
            .filter(|(at, _)| *at >= since)
            .map(|(_, error)| error.clone())
    }

    pub(super) fn is_detached(&self, cdp_session: &str) -> bool {
        self.detached.lock().contains(cdp_session)
    }

    fn route_for(&self, url: &str) -> Option<Route> {
        let routes = self.routes.lock();
        routes
            .iter()
            .rev()
            .find(|route| glob_match(&route.pattern, url))
            .cloned()
    }

    fn record(&self, event: &CdpEventFrame, params: &Value) {
        let session = || event.session_id.clone();
        match event.method.as_str() {
            "Runtime.consoleAPICalled" => {
                let args = params["args"].as_array().cloned().unwrap_or_default();
                let text: Vec<String> = args.iter().map(remote_object_text).collect();
                push_bounded(
                    &mut self.console.lock(),
                    json!({
                        "type": params["type"],
                        "text": text.join(" "),
                        "timestamp": params["timestamp"],
                    }),
                    MAX_MESSAGES,
                );
            }
            "Log.entryAdded" => {
                let entry = &params["entry"];
                push_bounded(
                    &mut self.console.lock(),
                    json!({
                        "type": entry["level"],
                        "text": entry["text"],
                        "url": entry["url"],
                        "timestamp": entry["timestamp"],
                    }),
                    MAX_MESSAGES,
                );
            }
            "Runtime.exceptionThrown" => {
                let details = &params["exceptionDetails"];
                let text = details["exception"]["description"]
                    .as_str()
                    .or(details["text"].as_str())
                    .unwrap_or("uncaught exception");
                push_bounded(
                    &mut self.errors.lock(),
                    json!({
                        "text": text,
                        "url": details["url"],
                        "line": details["lineNumber"],
                        "column": details["columnNumber"],
                        "timestamp": params["timestamp"],
                    }),
                    MAX_MESSAGES,
                );
            }
            "Runtime.executionContextCreated" => {
                let context = &params["context"];
                if context["auxData"]["isDefault"] == true
                    && let Some(frame) = context["auxData"]["frameId"].as_str()
                    && let Some(id) = context["id"].as_i64()
                {
                    self.contexts
                        .lock()
                        .insert((session(), frame.to_owned()), id);
                }
            }
            "Runtime.executionContextDestroyed" => {
                let id = params["executionContextId"].as_i64();
                self.contexts
                    .lock()
                    .retain(|(sid, _), ctx| *sid != event.session_id || Some(*ctx) != id);
            }
            "Runtime.executionContextsCleared" => {
                self.contexts
                    .lock()
                    .retain(|(sid, _), _| *sid != event.session_id);
            }
            "Target.detachedFromTarget" => {
                let gone = params["sessionId"].as_str();
                self.detached.lock().extend(gone.map(str::to_owned));
                self.contexts
                    .lock()
                    .retain(|(sid, _), _| sid.as_deref() != gone);
                self.dialog.send_if_modified(|open| {
                    let stale = open
                        .as_ref()
                        .is_some_and(|d| d.cdp_session.as_deref() == gone);
                    if stale {
                        *open = None;
                    }
                    stale
                });
            }
            "Page.javascriptDialogOpening" => {
                self.dialog.send_replace(Some(Dialog {
                    opened: Instant::now(),
                    cdp_session: session(),
                    kind: text_of(&params["type"]),
                    message: text_of(&params["message"]),
                    default_prompt: text_of(&params["defaultPrompt"]),
                }));
            }
            "Page.javascriptDialogClosed" => {
                self.dialog.send_replace(None);
            }
            "Network.requestWillBeSent" => self.requests.lock().begin(session(), params),
            "Network.responseReceived" => {
                let mut requests = self.requests.lock();
                requests.update(params, |record| {
                    let response = &params["response"];
                    record.status = response["status"].as_u64();
                    record.status_text = text_of(&response["statusText"]);
                    record.mime_type = text_of(&response["mimeType"]);
                    record.response_headers = response["headers"].clone();
                });

                if params["type"] == "Document" {
                    requests.end(params);
                }
            }
            "Page.frameNavigated" if params["frame"].get("parentId").is_none() => {
                let document = params["frame"]["loaderId"].as_str().unwrap_or_default();
                let mut requests = self.requests.lock();
                requests
                    .in_flight
                    .retain(|_, (sid, of)| *sid != event.session_id || of == document);
            }
            "Network.loadingFinished" => {
                let mut requests = self.requests.lock();
                requests.update(params, |record| {
                    record.ended = params["timestamp"].as_f64();
                    record.encoded_bytes = params["encodedDataLength"].as_f64();
                });
                requests.end(params);
            }
            "Network.loadingFailed" => {
                let mut requests = self.requests.lock();
                requests.update(params, |record| {
                    record.ended = params["timestamp"].as_f64();
                    record.error = Some(text_of(&params["errorText"]));
                });
                requests.end(params);
            }
            "Browser.downloadWillBegin" => {
                let mut dl = self.downloads.lock();
                if dl.len() >= 200 {
                    dl.remove(0);
                }
                dl.push(DownloadRecord {
                    guid: text_of(&params["guid"]),
                    url: text_of(&params["url"]),
                    suggested_filename: text_of(&params["suggestedFilename"]),
                    state: "inProgress".to_owned(),
                    total_bytes: 0.0,
                    received_bytes: 0.0,
                });
            }
            "Browser.downloadProgress" => {
                let guid = text_of(&params["guid"]);
                let mut dl = self.downloads.lock();
                if let Some(rec) = dl.iter_mut().find(|d| d.guid == guid) {
                    rec.state = text_of(&params["state"]);
                    rec.total_bytes = params["totalBytes"].as_f64().unwrap_or(rec.total_bytes);
                    rec.received_bytes = params["receivedBytes"]
                        .as_f64()
                        .unwrap_or(rec.received_bytes);
                }
            }
            _ => {}
        }
    }
}

impl Requests {
    fn begin(&mut self, cdp_session: Option<String>, params: &Value) {
        let id = text_of(&params["requestId"]);

        if let Some(redirect) = params.get("redirectResponse") {
            self.update(params, |record| {
                record.status = redirect["status"].as_u64();
                record.response_headers = redirect["headers"].clone();
                record.ended = params["timestamp"].as_f64();
            });
        }
        let request = &params["request"];
        push_bounded(
            &mut self.log,
            RequestRecord {
                id: id.clone(),
                url: text_of(&request["url"]),
                method: text_of(&request["method"]),
                resource_type: text_of(&params["type"]),
                request_headers: request["headers"].clone(),
                wall_time: params["wallTime"].as_f64().unwrap_or_default(),
                started: params["timestamp"].as_f64().unwrap_or_default(),
                ..RequestRecord::default()
            },
            MAX_REQUESTS,
        );
        let document = text_of(&params["loaderId"]);
        self.in_flight.insert(id, (cdp_session, document));
    }

    fn update(&mut self, params: &Value, change: impl FnOnce(&mut RequestRecord)) {
        let id = params["requestId"].as_str().unwrap_or_default();
        if let Some(record) = self.log.iter_mut().rev().find(|record| record.id == id) {
            change(record);
        }
    }

    fn end(&mut self, params: &Value) {
        self.in_flight
            .remove(params["requestId"].as_str().unwrap_or_default());
        self.idle_since = Some(Instant::now());
    }
}

pub(super) async fn listen(
    transport: Arc<dyn CdpTransport>,
    mut events: broadcast::Receiver<CdpEventFrame>,
    observed: Arc<Observed>,
    gate: Arc<EgressGate>,
) {
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(missed, "browser event listener fell behind");
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        let params: Value = event
            .params
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(Value::Null);
        match event.method.as_str() {
            "Fetch.requestPaused" => {
                let (transport, observed, gate) = (
                    Arc::clone(&transport),
                    Arc::clone(&observed),
                    Arc::clone(&gate),
                );
                tokio::spawn(async move {
                    answer_paused(
                        &*transport,
                        event.session_id.as_deref(),
                        &params,
                        &observed,
                        &gate,
                    )
                    .await;
                });
            }

            "Page.javascriptDialogOpening" if params["type"] == "beforeunload" => {
                let transport = Arc::clone(&transport);
                tokio::spawn(async move {
                    let _ = transport
                        .call(
                            "Page.handleJavaScriptDialog",
                            Some(r#"{"accept":true}"#),
                            event.session_id.as_deref(),
                            EVENT_CALL_TIMEOUT_MS,
                        )
                        .await;
                });
            }
            _ => observed.record(&event, &params),
        }
    }
}

async fn answer_paused(
    transport: &dyn CdpTransport,
    cdp_session: Option<&str>,
    params: &Value,
    observed: &Observed,
    gate: &EgressGate,
) {
    let url = params["request"]["url"].as_str().unwrap_or_default();
    let resource_type = params["resourceType"].as_str().unwrap_or_default();
    let id = &params["requestId"];
    let bw = *observed.bandwidth.lock();
    let blocked_by_bw = (bw.block_ads && super::stealth::is_ad_url(url))
        || (bw.block_images && resource_type.eq_ignore_ascii_case("Image"))
        || (bw.block_media && resource_type.eq_ignore_ascii_case("Media"))
        || (bw.block_stylesheets && resource_type.eq_ignore_ascii_case("Stylesheet"));
    if blocked_by_bw {
        let reply = json!({ "requestId": id, "errorReason": "BlockedByClient" }).to_string();
        let _ = transport
            .call(
                "Fetch.failRequest",
                Some(&reply),
                cdp_session,
                EVENT_CALL_TIMEOUT_MS,
            )
            .await;
        return;
    }
    let verdict = if is_local_url(url) {
        Ok(())
    } else {
        gate.check_destination(url).await
    };
    let (method, reply) = match verdict {
        Err(error) => {
            tracing::warn!(code = ?error.code, reason = %error.message, "browser request blocked");
            let reason = match error.code {
                ErrorCode::NotFound | ErrorCode::Timeout => "NameNotResolved",
                _ => "AccessDenied",
            };
            push_bounded(
                &mut observed.blocked.lock(),
                (Instant::now(), error),
                MAX_BLOCKED,
            );
            (
                "Fetch.failRequest",
                json!({ "requestId": id, "errorReason": reason }),
            )
        }
        Ok(()) => match observed.route_for(url) {
            None => ("Fetch.continueRequest", json!({ "requestId": id })),
            Some(Route { fulfill: None, .. }) => (
                "Fetch.failRequest",
                json!({ "requestId": id, "errorReason": "BlockedByClient" }),
            ),
            Some(Route {
                fulfill: Some(answer),
                ..
            }) => (
                "Fetch.fulfillRequest",
                json!({
                    "requestId": id,
                    "responseCode": answer.status,
                    "responseHeaders": [
                        { "name": "Content-Type", "value": answer.content_type },
                        { "name": "Access-Control-Allow-Origin", "value": "*" },
                    ],
                    "body": answer.body_base64,
                }),
            ),
        },
    };
    let sent = transport
        .call(
            method,
            Some(&reply.to_string()),
            cdp_session,
            EVENT_CALL_TIMEOUT_MS,
        )
        .await;
    if let Err(error) = sent {
        tracing::debug!(%error, method, "paused request already gone");
    }
}

fn is_local_url(url: &str) -> bool {
    let scheme = url.split(':').next().unwrap_or_default();
    ["about", "blob", "data"]
        .iter()
        .any(|local| scheme.eq_ignore_ascii_case(local))
}

pub(super) fn glob_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return text.contains(pattern);
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

fn remote_object_text(object: &Value) -> String {
    match &object["value"] {
        Value::Null => object["description"]
            .as_str()
            .or(object["unserializableValue"].as_str())
            .or(object["subtype"].as_str())
            .or(object["type"].as_str())
            .unwrap_or_default()
            .to_owned(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn push_bounded<T>(queue: &mut VecDeque<T>, item: T, limit: usize) {
    if queue.len() >= limit {
        queue.pop_front();
    }
    queue.push_back(item);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_match_whole_urls_and_plain_text_matches_anywhere() {
        assert!(glob_match("*/api/*", "https://a.test/api/users"));
        assert!(glob_match("https://*.test/*.js", "https://cdn.test/x.js"));
        assert!(!glob_match("*.js", "https://a.test/x.css"));
        assert!(glob_match("/api/", "https://a.test/api/users"));
        assert!(!glob_match("ab*ba", "aba"));
    }

    #[test]
    fn only_schemes_without_a_network_are_local() {
        assert!(is_local_url("data:text/html,hi") && is_local_url("about:srcdoc"));
        assert!(!is_local_url("file:///etc/passwd") && !is_local_url("http://data/"));
    }
}
