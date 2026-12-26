use serde::{Deserialize, Serialize};
use slotmap::{SlotMap, new_key_type};
use std::collections::HashMap;

new_key_type! {

    pub struct AxNodeId;
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AxBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl AxBounds {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn has_non_zero_area(&self) -> bool {
        self.width.is_finite() && self.height.is_finite() && self.width > 0.0 && self.height > 0.0
    }

    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    pub fn contains_point(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

const INTERACTIVE_ROLES: &[&str] = &[
    "button",
    "link",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "option",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "slider",
    "spinbutton",
    "switch",
    "tab",
    "treeitem",
    "gridcell",
    "select",
];

const STRUCTURAL_ROLES: &[&str] = &[
    "",
    "none",
    "presentation",
    "generic",
    "genericcontainer",
    "rootwebarea",
    "webarea",
    "inlinetextbox",
    "ignored",
    "layouttable",
    "layouttablerow",
    "layouttablecell",
];

pub fn is_interactive_role(role: &str) -> bool {
    INTERACTIVE_ROLES
        .iter()
        .any(|r| role.eq_ignore_ascii_case(r))
}

pub(crate) fn is_structural_role(role: &str) -> bool {
    STRUCTURAL_ROLES
        .iter()
        .any(|r| role.eq_ignore_ascii_case(r))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxNode {
    pub cdp_node_id: String,
    pub backend_dom_node_id: Option<i64>,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub description: Option<String>,
    pub placeholder: Option<String>,
    pub testid: Option<String>,
    pub label: Option<String>,
    pub level: Option<u32>,
    pub ignored: bool,
    pub visible: bool,
    pub disabled: bool,
    pub focused: bool,
    pub checked: Option<bool>,
    pub selected: Option<bool>,
    pub expanded: Option<bool>,
    pub required: bool,
    pub readonly: bool,
    pub occluded: bool,
    pub bounds: Option<AxBounds>,
    #[serde(skip)]
    pub parent: Option<AxNodeId>,
    #[serde(skip)]
    pub children: Vec<AxNodeId>,
}

impl Default for AxNode {
    fn default() -> Self {
        Self {
            cdp_node_id: String::new(),
            backend_dom_node_id: None,
            role: String::new(),
            name: String::new(),
            value: None,
            description: None,
            placeholder: None,
            testid: None,
            label: None,
            level: None,
            ignored: false,
            visible: true,
            disabled: false,
            focused: false,
            checked: None,
            selected: None,
            expanded: None,
            required: false,
            readonly: false,
            occluded: false,
            bounds: None,
            parent: None,
            children: Vec::new(),
        }
    }
}

impl AxNode {
    pub fn new(role: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            name: name.into(),
            ..Self::default()
        }
    }

    pub fn is_interactive(&self) -> bool {
        !self.ignored && is_interactive_role(&self.role)
    }

    pub fn is_ref_eligible(&self, interactive_only: bool) -> bool {
        if self.ignored {
            return false;
        }
        if is_interactive_role(&self.role) {
            return true;
        }
        if interactive_only {
            return false;
        }
        !is_structural_role(&self.role)
            && (!self.name.is_empty()
                || self.value.as_deref().is_some_and(|v| !v.is_empty())
                || self.testid.is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefEntry {
    pub index: u32,
    pub ref_id: String,
    #[serde(skip)]
    pub node_id: AxNodeId,
    pub backend_dom_node_id: Option<i64>,
    pub role: String,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
pub struct RefTable {
    entries: Vec<RefEntry>,
    node_to_index: HashMap<AxNodeId, u32>,
}

impl RefTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            entries: Vec::with_capacity(cap),
            node_to_index: HashMap::with_capacity(cap),
        }
    }

    pub fn format_ref(index: u32) -> String {
        format!("@e{index}")
    }

    pub fn parse_ref_index(input: &str) -> Option<u32> {
        let trimmed = input.trim();
        let digits = trimmed
            .strip_prefix("@e")
            .or_else(|| trimmed.strip_prefix('e'))?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let idx: u32 = digits.parse().ok()?;
        (idx >= 1).then_some(idx)
    }

    pub fn assign(&mut self, node_id: AxNodeId, node: &AxNode) -> u32 {
        if let Some(&existing) = self.node_to_index.get(&node_id) {
            return existing;
        }
        let index = u32::try_from(self.entries.len() + 1).unwrap_or(u32::MAX);
        let entry = RefEntry {
            index,
            ref_id: Self::format_ref(index),
            node_id,
            backend_dom_node_id: node.backend_dom_node_id,
            role: node.role.clone(),
            name: node.name.clone(),
        };
        self.entries.push(entry);
        self.node_to_index.insert(node_id, index);
        index
    }

    pub fn resolve(&self, ref_str: &str) -> Option<&RefEntry> {
        let idx = Self::parse_ref_index(ref_str)?;
        self.entries.get(usize::try_from(idx - 1).ok()?)
    }

    pub fn resolve_node_id(&self, ref_str: &str) -> Option<AxNodeId> {
        self.resolve(ref_str).map(|e| e.node_id)
    }

    pub fn resolve_backend_dom_node_id(&self, ref_str: &str) -> Option<i64> {
        self.resolve(ref_str).and_then(|e| e.backend_dom_node_id)
    }

    pub fn ref_index_for_node(&self, node_id: AxNodeId) -> Option<u32> {
        self.node_to_index.get(&node_id).copied()
    }

    pub fn ref_for_node(&self, node_id: AxNodeId) -> Option<&str> {
        let idx = self.ref_index_for_node(node_id)?;
        self.entries
            .get(usize::try_from(idx - 1).ok()?)
            .map(|e| e.ref_id.as_str())
    }

    pub fn entries(&self) -> &[RefEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.node_to_index.clear();
    }
}

#[derive(Debug, Clone, Default)]
pub struct AxArena {
    nodes: SlotMap<AxNodeId, AxNode>,
    roots: Vec<AxNodeId>,
    refs: RefTable,
}

impl AxArena {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            nodes: SlotMap::with_capacity_and_key(cap),
            roots: Vec::new(),
            refs: RefTable::with_capacity(cap / 2),
        }
    }

    pub fn insert(&mut self, node: AxNode) -> AxNodeId {
        self.nodes.insert(node)
    }

    pub fn insert_root(&mut self, node: AxNode) -> AxNodeId {
        let id = self.nodes.insert(node);
        self.roots.push(id);
        id
    }

    pub fn insert_child(&mut self, parent: AxNodeId, mut node: AxNode) -> Option<AxNodeId> {
        if !self.nodes.contains_key(parent) {
            return None;
        }
        node.parent = Some(parent);
        let child_id = self.nodes.insert(node);
        if let Some(parent_node) = self.nodes.get_mut(parent) {
            parent_node.children.push(child_id);
        }
        Some(child_id)
    }

    pub fn attach_child(&mut self, parent: AxNodeId, child: AxNodeId) -> bool {
        if parent == child || !self.nodes.contains_key(parent) || !self.nodes.contains_key(child) {
            return false;
        }
        if let Some(child_node) = self.nodes.get_mut(child) {
            child_node.parent = Some(parent);
        }
        if let Some(parent_node) = self.nodes.get_mut(parent)
            && !parent_node.children.contains(&child)
        {
            parent_node.children.push(child);
        }
        true
    }

    pub fn add_root(&mut self, root: AxNodeId) {
        if self.nodes.contains_key(root) && !self.roots.contains(&root) {
            self.roots.push(root);
        }
    }

    pub fn get(&self, id: AxNodeId) -> Option<&AxNode> {
        self.nodes.get(id)
    }

    pub fn get_mut(&mut self, id: AxNodeId) -> Option<&mut AxNode> {
        self.nodes.get_mut(id)
    }

    pub fn roots(&self) -> &[AxNodeId] {
        &self.roots
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (AxNodeId, &AxNode)> {
        self.nodes.iter()
    }

    pub fn refs(&self) -> &RefTable {
        &self.refs
    }

    pub fn refs_mut(&mut self) -> &mut RefTable {
        &mut self.refs
    }

    pub fn preorder(&self) -> Vec<(AxNodeId, usize)> {
        let mut out = Vec::with_capacity(self.nodes.len());
        let mut stack: Vec<(AxNodeId, usize)> = Vec::with_capacity(32);
        for &root in self.roots.iter().rev() {
            stack.push((root, 0));
        }
        self.walk_stack(&mut stack, &mut out);
        out
    }

    pub fn preorder_from(&self, start: AxNodeId) -> Vec<(AxNodeId, usize)> {
        let mut out = Vec::new();
        if !self.nodes.contains_key(start) {
            return out;
        }
        let mut stack = vec![(start, 0)];
        self.walk_stack(&mut stack, &mut out);
        out
    }

    fn walk_stack(&self, stack: &mut Vec<(AxNodeId, usize)>, out: &mut Vec<(AxNodeId, usize)>) {
        let max_visits = self.nodes.len();
        while let Some((id, depth)) = stack.pop() {
            if out.len() >= max_visits {
                break;
            }
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            out.push((id, depth));
            for &child in node.children.iter().rev() {
                stack.push((child, depth + 1));
            }
        }
    }

    pub fn rebuild_refs(&mut self, interactive_only: bool) {
        let order = self.preorder();
        self.refs.clear();
        for (id, _) in order {
            if let Some(node) = self.nodes.get(id)
                && node.is_ref_eligible(interactive_only)
            {
                self.refs.assign(id, node);
            }
        }
    }
}
