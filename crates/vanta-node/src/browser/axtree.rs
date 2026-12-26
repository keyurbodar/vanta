use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::broadcast;
use vanta_cdp_io::{CdpEventFrame, CdpTransport};
use vanta_proto::VantaError;

#[derive(Clone)]
pub(super) struct AxTransport {
    inner: Arc<dyn CdpTransport>,
    frame_id: Arc<Mutex<Option<String>>>,
}

impl AxTransport {
    pub(super) fn new(inner: Arc<dyn CdpTransport>) -> Self {
        Self {
            inner,
            frame_id: Arc::default(),
        }
    }

    pub(super) fn set_frame(&self, frame_id: Option<String>) {
        *self.frame_id.lock() = frame_id;
    }
}

impl CdpTransport for AxTransport {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params_json: Option<&'a str>,
        session_id: Option<&'a str>,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<String, VantaError>> + Send + 'a>> {
        Box::pin(async move {
            if method != "Accessibility.getFullAXTree" {
                return self
                    .inner
                    .call(method, params_json, session_id, timeout_ms)
                    .await;
            }
            let frame = self.frame_id.lock().clone();
            let scoped = frame.clone().map(|id| json!({ "frameId": id }).to_string());
            let raw = self
                .inner
                .call(
                    method,
                    scoped.as_deref().or(params_json),
                    session_id,
                    timeout_ms,
                )
                .await?;

            let stitched = if frame.is_none() {
                stitch_child_frames(&*self.inner, session_id, timeout_ms, &raw).await
            } else {
                raw
            };
            Ok(normalize_chrome_axtree(&stitched))
        })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<CdpEventFrame> {
        self.inner.subscribe_events()
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<(), VantaError>> + Send + 'a>> {
        self.inner.close()
    }
}

fn normalize_chrome_axtree(raw_json: &str) -> String {
    let Ok(mut root) = serde_json::from_str::<Value>(raw_json) else {
        return raw_json.to_owned();
    };
    let Some(nodes) = root.get_mut("nodes").and_then(Value::as_array_mut) else {
        return raw_json.to_owned();
    };

    let mut info: HashMap<String, (bool, Vec<String>)> = HashMap::with_capacity(nodes.len());
    for node in nodes.iter() {
        let Some(id) = node.get("nodeId").and_then(Value::as_str) else {
            continue;
        };
        let ignored = node
            .get("ignored")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let child_ids = node
            .get("childIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        info.insert(id.to_owned(), (ignored, child_ids));
    }

    fn collect_live_children(
        children: &[String],
        info: &HashMap<String, (bool, Vec<String>)>,
        visited: &mut std::collections::HashSet<String>,
        out: &mut Vec<String>,
    ) {
        for cid in children {
            if !visited.insert(cid.clone()) {
                continue;
            }
            if let Some((ignored, grand_children)) = info.get(cid) {
                if *ignored {
                    collect_live_children(grand_children, info, visited, out);
                } else {
                    out.push(cid.clone());
                }
            }
        }
    }

    let mut new_parents: HashMap<String, String> = HashMap::new();
    for node in nodes.iter_mut() {
        let ignored = node
            .get("ignored")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if ignored {
            continue;
        }
        let Some(id) = node
            .get("nodeId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        if let Some((_, raw_children)) = info.get(&id) {
            let mut visited = std::collections::HashSet::new();
            visited.insert(id.clone());
            let mut live_children = Vec::new();
            collect_live_children(raw_children, &info, &mut visited, &mut live_children);
            for cid in &live_children {
                new_parents.insert(cid.clone(), id.clone());
            }
            if let Some(obj) = node.as_object_mut() {
                obj.insert("childIds".to_owned(), json!(live_children));
            }
        }
    }

    for node in nodes.iter_mut() {
        let Some(id) = node
            .get("nodeId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        if let Some(parent_id) = new_parents.get(&id)
            && let Some(obj) = node.as_object_mut()
        {
            obj.insert("parentId".to_owned(), json!(parent_id));
        }
    }

    serde_json::to_string(&root).unwrap_or_else(|_| raw_json.to_owned())
}

async fn stitch_child_frames(
    transport: &dyn CdpTransport,
    session_id: Option<&str>,
    timeout_ms: u64,
    main_raw: &str,
) -> String {
    let Ok(ft_raw) = transport
        .call(
            "Page.getFrameTree",
            Some("{}"),
            session_id,
            timeout_ms.min(2_000),
        )
        .await
    else {
        return main_raw.to_owned();
    };
    let Ok(ft_val) = serde_json::from_str::<Value>(&ft_raw) else {
        return main_raw.to_owned();
    };
    let mut child_ids = Vec::new();
    collect_child_frame_ids(&ft_val["frameTree"], true, &mut child_ids);
    if child_ids.is_empty() {
        return main_raw.to_owned();
    }
    let Ok(mut root_doc) = serde_json::from_str::<Value>(main_raw) else {
        return main_raw.to_owned();
    };
    let Some(root_nodes) = root_doc.get_mut("nodes").and_then(Value::as_array_mut) else {
        return main_raw.to_owned();
    };
    if root_nodes.is_empty() {
        return main_raw.to_owned();
    }

    let mut attached_roots = Vec::new();
    for (idx, fid) in child_ids.into_iter().take(16).enumerate() {
        let params = json!({ "frameId": fid }).to_string();
        let Ok(sub_raw) = transport
            .call(
                "Accessibility.getFullAXTree",
                Some(&params),
                session_id,
                timeout_ms.min(2_000),
            )
            .await
        else {
            continue;
        };
        let Ok(mut sub_doc) = serde_json::from_str::<Value>(&sub_raw) else {
            continue;
        };
        let Some(sub_nodes) = sub_doc.get_mut("nodes").and_then(Value::as_array_mut) else {
            continue;
        };
        if sub_nodes.is_empty() {
            continue;
        }
        let prefix = format!("f{idx}:");
        for node in sub_nodes.iter_mut() {
            if let Some(id) = node.get("nodeId").and_then(Value::as_str) {
                node["nodeId"] = Value::String(format!("{prefix}{id}"));
            }
            if let Some(pid) = node.get("parentId").and_then(Value::as_str) {
                node["parentId"] = Value::String(format!("{prefix}{pid}"));
            }
            if let Some(cids) = node.get_mut("childIds").and_then(Value::as_array_mut) {
                for c in cids.iter_mut() {
                    if let Some(s) = c.as_str() {
                        *c = Value::String(format!("{prefix}{s}"));
                    }
                }
            }
        }
        if let Some(sub_root_id) = sub_nodes[0].get("nodeId").and_then(Value::as_str) {
            attached_roots.push(Value::String(sub_root_id.to_owned()));
        }
        root_nodes.append(sub_nodes);
    }

    if !attached_roots.is_empty() {
        if let Some(root_children) = root_nodes[0]
            .get_mut("childIds")
            .and_then(Value::as_array_mut)
        {
            root_children.extend(attached_roots);
        } else {
            root_nodes[0]["childIds"] = Value::Array(attached_roots);
        }
    }
    serde_json::to_string(&root_doc).unwrap_or_else(|_| main_raw.to_owned())
}

fn collect_child_frame_ids(tree: &Value, is_root: bool, out: &mut Vec<String>) {
    if !is_root
        && let Some(id) = tree["frame"]["id"].as_str()
        && !id.is_empty()
    {
        out.push(id.to_owned());
    }
    if let Some(children) = tree["childFrames"].as_array() {
        for child in children {
            collect_child_frame_ids(child, false, out);
        }
    }
}
