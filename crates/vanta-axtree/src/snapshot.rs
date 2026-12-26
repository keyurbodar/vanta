use crate::arena::{AxArena, AxBounds, AxNode, AxNodeId, RefTable, is_structural_role};
use crate::selectors::Locator;
use bytes::{BufMut, BytesMut};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use vanta_proto::{ErrorCode, VantaError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotOptions {
    pub interactive_only: bool,

    pub compact: bool,

    pub max_depth: Option<usize>,

    pub selector: Option<String>,

    pub include_refs: bool,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self {
            interactive_only: false,
            compact: false,
            max_depth: None,
            selector: None,
            include_refs: true,
        }
    }
}

pub fn format_snapshot_into(
    arena: &AxArena,
    opts: &SnapshotOptions,
    out: &mut BytesMut,
) -> Result<(), VantaError> {
    let scoped_root = resolve_scoped_root(arena, opts)?;
    let single_root: [AxNodeId; 1];
    let start_roots: &[AxNodeId] = match scoped_root {
        Some(id) => {
            single_root = [id];
            &single_root
        }
        None => arena.roots(),
    };

    let use_arena_refs = !arena.refs().is_empty();
    let mut fallback_counter: u32 = 0;
    let max_visits = arena.len();
    let mut visits = 0usize;

    for &root in start_roots {
        format_subtree_into(
            arena,
            root,
            0,
            opts,
            use_arena_refs,
            &mut fallback_counter,
            &mut visits,
            max_visits,
            out,
        );
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn format_subtree_into(
    arena: &AxArena,
    id: AxNodeId,
    depth: usize,
    opts: &SnapshotOptions,
    use_arena_refs: bool,
    fallback_counter: &mut u32,
    visits: &mut usize,
    max_visits: usize,
    out: &mut BytesMut,
) {
    const MAX_RECURSION_DEPTH: usize = 256;
    if *visits >= max_visits || depth > MAX_RECURSION_DEPTH {
        return;
    }
    *visits += 1;

    let Some(node) = arena.get(id) else {
        return;
    };
    if node.ignored {
        return;
    }

    let emit = should_emit(node, opts);
    let child_depth = if emit { depth + 1 } else { depth };

    if emit && opts.max_depth.is_none_or(|max_d| depth <= max_d) {
        let ref_idx = if opts.include_refs {
            if use_arena_refs {
                arena.refs().ref_index_for_node(id)
            } else if node.is_ref_eligible(opts.interactive_only) {
                *fallback_counter += 1;
                Some(*fallback_counter)
            } else {
                None
            }
        } else {
            None
        };
        write_node_line(node, depth, ref_idx, out);
    }

    if opts.max_depth.is_none_or(|max_d| child_depth <= max_d) {
        for &child in &node.children {
            format_subtree_into(
                arena,
                child,
                child_depth,
                opts,
                use_arena_refs,
                fallback_counter,
                visits,
                max_visits,
                out,
            );
        }
    }
}

pub fn format_snapshot_and_build_refs(
    arena: &AxArena,
    opts: &SnapshotOptions,
    out: &mut BytesMut,
) -> Result<RefTable, VantaError> {
    let scoped_root = resolve_scoped_root(arena, opts)?;
    let single_root: [AxNodeId; 1];
    let start_roots: &[AxNodeId] = match scoped_root {
        Some(id) => {
            single_root = [id];
            &single_root
        }
        None => arena.roots(),
    };

    let mut refs = RefTable::new();
    let max_visits = arena.len();
    let mut visits = 0usize;

    for &root in start_roots {
        format_subtree_and_build_refs(
            arena,
            root,
            0,
            opts,
            &mut refs,
            &mut visits,
            max_visits,
            out,
        );
    }

    Ok(refs)
}

#[allow(clippy::too_many_arguments)]
fn format_subtree_and_build_refs(
    arena: &AxArena,
    id: AxNodeId,
    depth: usize,
    opts: &SnapshotOptions,
    refs: &mut RefTable,
    visits: &mut usize,
    max_visits: usize,
    out: &mut BytesMut,
) {
    const MAX_RECURSION_DEPTH: usize = 256;
    if *visits >= max_visits || depth > MAX_RECURSION_DEPTH {
        return;
    }
    *visits += 1;

    let Some(node) = arena.get(id) else {
        return;
    };
    if node.ignored {
        return;
    }

    let emit = should_emit(node, opts);
    let child_depth = if emit { depth + 1 } else { depth };

    if emit && opts.max_depth.is_none_or(|max_d| depth <= max_d) {
        let ref_idx = if opts.include_refs && node.is_ref_eligible(opts.interactive_only) {
            Some(refs.assign(id, node))
        } else {
            None
        };
        write_node_line(node, depth, ref_idx, out);
    }

    if opts.max_depth.is_none_or(|max_d| child_depth <= max_d) {
        for &child in &node.children {
            format_subtree_and_build_refs(
                arena,
                child,
                child_depth,
                opts,
                refs,
                visits,
                max_visits,
                out,
            );
        }
    }
}

pub fn format_snapshot_into_string(
    arena: &AxArena,
    opts: &SnapshotOptions,
    out: &mut String,
) -> Result<(), VantaError> {
    let mut buf = BytesMut::with_capacity(arena.len().saturating_mul(48));
    format_snapshot_into(arena, opts, &mut buf)?;
    if let Ok(s) = std::str::from_utf8(&buf) {
        out.push_str(s);
    }
    Ok(())
}

pub fn format_snapshot(arena: &AxArena, opts: &SnapshotOptions) -> Result<String, VantaError> {
    let mut buf = BytesMut::with_capacity(arena.len().saturating_mul(48));
    format_snapshot_into(arena, opts, &mut buf)?;
    String::from_utf8(buf.to_vec())
        .map_err(|e| VantaError::new(ErrorCode::Internal, format!("invalid utf-8 snapshot: {e}")))
}

fn resolve_scoped_root(
    arena: &AxArena,
    opts: &SnapshotOptions,
) -> Result<Option<AxNodeId>, VantaError> {
    let Some(selector) = opts.selector.as_deref() else {
        return Ok(None);
    };
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    if let Ok(locator) = Locator::parse(trimmed) {
        let id = locator.resolve(arena)?;
        return Ok(Some(id));
    }

    for (id, _) in arena.preorder() {
        if let Some(node) = arena.get(id)
            && !node.ignored
            && (node.cdp_node_id == trimmed
                || node.testid.as_deref() == Some(trimmed)
                || node.role.eq_ignore_ascii_case(trimmed))
        {
            return Ok(Some(id));
        }
    }

    Err(VantaError::new(
        ErrorCode::NotFound,
        format!("selector '{trimmed}' did not match any node"),
    ))
}

fn should_emit(node: &AxNode, opts: &SnapshotOptions) -> bool {
    if opts.interactive_only {
        return node.is_interactive();
    }
    if opts.compact && is_structural_role(&node.role) {
        return !node.name.is_empty() || node.value.as_deref().is_some_and(|v| !v.is_empty());
    }
    true
}

fn write_node_line(node: &AxNode, depth: usize, ref_idx: Option<u32>, out: &mut BytesMut) {
    for _ in 0..depth {
        out.put_slice(b"  ");
    }
    out.put_slice(b"- ");
    if node.role.is_empty() {
        out.put_slice(b"unknown");
    } else {
        out.put_slice(node.role.as_bytes());
    }

    if !node.name.is_empty() {
        out.put_slice(b" \"");
        write_escaped(node.name.as_bytes(), out);
        out.put_u8(b'"');
    }

    if let Some(idx) = ref_idx {
        out.put_slice(b" [ref=@e");
        write_u32(idx, out);
        out.put_u8(b']');
    }

    if let Some(level) = node.level {
        out.put_slice(b" [level=");
        write_u32(level, out);
        out.put_u8(b']');
    }

    if let Some(val) = node.value.as_deref()
        && !val.is_empty()
    {
        out.put_slice(b" [value=\"");
        write_escaped(val.as_bytes(), out);
        out.put_slice(b"\"]");
    }

    if let Some(ph) = node.placeholder.as_deref()
        && !ph.is_empty()
    {
        out.put_slice(b" [placeholder=\"");
        write_escaped(ph.as_bytes(), out);
        out.put_slice(b"\"]");
    }

    if node.checked == Some(true) {
        out.put_slice(b" [checked]");
    }
    if node.selected == Some(true) {
        out.put_slice(b" [selected]");
    }
    if node.expanded == Some(true) {
        out.put_slice(b" [expanded]");
    }
    if node.focused {
        out.put_slice(b" [focused]");
    }
    if node.disabled {
        out.put_slice(b" [disabled]");
    }
    if node.required {
        out.put_slice(b" [required]");
    }
    if node.readonly {
        out.put_slice(b" [readonly]");
    }

    out.put_u8(b'\n');
}

fn write_escaped(bytes: &[u8], out: &mut BytesMut) {
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let replacement: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            _ => None,
        };
        if let Some(rep) = replacement {
            if i > start {
                out.put_slice(&bytes[start..i]);
            }
            out.put_slice(rep);
            start = i + 1;
        }
    }
    if start < bytes.len() {
        out.put_slice(&bytes[start..]);
    }
}

fn write_u32(mut n: u32, out: &mut BytesMut) {
    let mut buf = [0u8; 10];
    let mut pos = buf.len();
    if n == 0 {
        out.put_u8(b'0');
        return;
    }
    while n > 0 {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out.put_slice(&buf[pos..]);
}

pub fn parse_cdp_axtree(json: &str) -> Result<AxArena, VantaError> {
    let value: Value = sonic_rs::from_str(json).map_err(|e| {
        VantaError::new(
            ErrorCode::InvalidArgument,
            format!("invalid CDP AXTree JSON: {e}"),
        )
    })?;
    parse_cdp_axtree_value(&value)
}

pub fn parse_cdp_axtree_value(value: &Value) -> Result<AxArena, VantaError> {
    let raw_nodes = extract_nodes_array(value).ok_or_else(|| {
        VantaError::new(
            ErrorCode::InvalidArgument,
            "CDP AXTree JSON missing 'nodes' array",
        )
    })?;

    let mut arena = AxArena::with_capacity(raw_nodes.len());
    let mut cdp_to_arena: HashMap<String, AxNodeId> = HashMap::with_capacity(raw_nodes.len());
    let mut child_links: Vec<(AxNodeId, Vec<String>)> = Vec::with_capacity(raw_nodes.len());
    let mut parent_links: Vec<(AxNodeId, String)> = Vec::new();
    let mut ordered_ids: Vec<AxNodeId> = Vec::with_capacity(raw_nodes.len());

    for raw in raw_nodes {
        let Some(obj) = raw.as_object() else {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "CDP AXNode entry must be a JSON object",
            ));
        };

        let cdp_id = extract_id_string(obj.get("nodeId")).ok_or_else(|| {
            VantaError::new(ErrorCode::InvalidArgument, "CDP AXNode missing 'nodeId'")
        })?;

        let mut node = AxNode {
            cdp_node_id: cdp_id.clone(),
            backend_dom_node_id: obj.get("backendDOMNodeId").and_then(Value::as_i64),
            role: extract_ax_string(obj.get("role")).unwrap_or_default(),
            name: extract_ax_string(obj.get("name")).unwrap_or_default(),
            value: extract_ax_string(obj.get("value")),
            description: extract_ax_string(obj.get("description")),
            ignored: obj.get("ignored").and_then(Value::as_bool).unwrap_or(false),
            ..AxNode::default()
        };

        if let Some(bounds_val) = obj.get("bounds") {
            node.bounds = parse_bounds(bounds_val);
        }

        if let Some(props) = obj.get("properties").and_then(Value::as_array) {
            apply_cdp_properties(props, &mut node);
        }

        let arena_id = arena.insert(node);
        cdp_to_arena.insert(cdp_id, arena_id);
        ordered_ids.push(arena_id);

        if let Some(children) = obj.get("childIds").and_then(Value::as_array) {
            let ids: Vec<String> = children
                .iter()
                .filter_map(|v| extract_id_string(Some(v)))
                .collect();
            if !ids.is_empty() {
                child_links.push((arena_id, ids));
            }
        }
        if let Some(parent_cdp_id) = extract_id_string(obj.get("parentId")) {
            parent_links.push((arena_id, parent_cdp_id));
        }
    }

    let mut has_parent: HashSet<AxNodeId> = HashSet::with_capacity(ordered_ids.len());

    for (parent_id, child_cdp_ids) in child_links {
        for child_cdp_id in child_cdp_ids {
            if let Some(&child_id) = cdp_to_arena.get(&child_cdp_id)
                && arena.attach_child(parent_id, child_id)
            {
                has_parent.insert(child_id);
            }
        }
    }

    for (child_id, parent_cdp_id) in parent_links {
        if !has_parent.contains(&child_id)
            && let Some(&parent_id) = cdp_to_arena.get(&parent_cdp_id)
            && arena.attach_child(parent_id, child_id)
        {
            has_parent.insert(child_id);
        }
    }

    for id in ordered_ids {
        if !has_parent.contains(&id) {
            arena.add_root(id);
        }
    }

    arena.rebuild_refs(false);
    Ok(arena)
}

fn extract_nodes_array(value: &Value) -> Option<&Vec<Value>> {
    if let Some(arr) = value.as_array() {
        return Some(arr);
    }
    if let Some(arr) = value.get("nodes").and_then(Value::as_array) {
        return Some(arr);
    }
    value
        .get("result")
        .and_then(|r| r.get("nodes"))
        .and_then(Value::as_array)
}

fn extract_id_string(value: Option<&Value>) -> Option<String> {
    let v = value?;
    if let Some(s) = v.as_str() {
        Some(s.to_string())
    } else if let Some(n) = v.as_i64() {
        Some(n.to_string())
    } else {
        v.as_u64().map(|n| n.to_string())
    }
}

fn extract_ax_string(value: Option<&Value>) -> Option<String> {
    let v = value?;
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    let inner = v.get("value")?;
    if let Some(s) = inner.as_str() {
        Some(s.to_string())
    } else if inner.is_null() {
        None
    } else {
        Some(inner.to_string())
    }
}

fn extract_ax_bool(value: Option<&Value>) -> Option<bool> {
    let v = value?;
    let inner = v.get("value").unwrap_or(v);
    if let Some(b) = inner.as_bool() {
        Some(b)
    } else if let Some(s) = inner.as_str() {
        match s.to_ascii_lowercase().as_str() {
            "true" | "mixed" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    } else {
        None
    }
}

fn extract_ax_u32(value: Option<&Value>) -> Option<u32> {
    let v = value?;
    let inner = v.get("value").unwrap_or(v);
    inner
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| inner.as_str().and_then(|s| s.parse().ok()))
}

fn parse_bounds(value: &Value) -> Option<AxBounds> {
    let obj = value.as_object()?;
    Some(AxBounds::new(
        obj.get("x")?.as_f64()?,
        obj.get("y")?.as_f64()?,
        obj.get("width")?.as_f64()?,
        obj.get("height")?.as_f64()?,
    ))
}

fn apply_cdp_properties(props: &[Value], node: &mut AxNode) {
    for prop in props {
        let Some(name) = prop.get("name").and_then(Value::as_str) else {
            continue;
        };
        let val = prop.get("value");
        match name {
            "disabled" => {
                if let Some(b) = extract_ax_bool(val) {
                    node.disabled = b;
                }
            }
            "focused" => {
                if let Some(b) = extract_ax_bool(val) {
                    node.focused = b;
                }
            }
            "checked" => {
                node.checked = extract_ax_bool(val);
            }
            "selected" => {
                node.selected = extract_ax_bool(val);
            }
            "expanded" => {
                node.expanded = extract_ax_bool(val);
            }
            "required" => {
                if let Some(b) = extract_ax_bool(val) {
                    node.required = b;
                }
            }
            "readonly" => {
                if let Some(b) = extract_ax_bool(val) {
                    node.readonly = b;
                }
            }
            "hidden" | "hiddenRoot" => {
                if extract_ax_bool(val) == Some(true) {
                    node.visible = false;
                }
            }
            "level" => {
                node.level = extract_ax_u32(val);
            }
            "placeholder" => {
                node.placeholder = extract_ax_string(val);
            }
            "testid" | "data-testid" => {
                node.testid = extract_ax_string(val);
            }
            "label" => {
                node.label = extract_ax_string(val);
            }
            _ => {}
        }
    }
}
