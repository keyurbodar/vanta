use crate::arena::{AxArena, AxNode, AxNodeId};
use serde::{Deserialize, Serialize};
use vanta_proto::{ErrorCode, VantaError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Locator {
    Ref(String),

    Role {
        role: String,
        name: Option<String>,
        exact: bool,
    },

    Text {
        text: String,
        exact: bool,
    },

    Label {
        label: String,
        exact: bool,
    },

    Placeholder {
        placeholder: String,
        exact: bool,
    },

    TestId(String),

    Nth {
        inner: Box<Locator>,
        index: usize,
    },
}

impl Locator {
    pub fn ref_id(id: impl Into<String>) -> Self {
        Self::Ref(id.into())
    }

    pub fn role(role: impl Into<String>, name: Option<impl Into<String>>, exact: bool) -> Self {
        Self::Role {
            role: role.into(),
            name: name.map(Into::into),
            exact,
        }
    }

    pub fn text(text: impl Into<String>, exact: bool) -> Self {
        Self::Text {
            text: text.into(),
            exact,
        }
    }

    pub fn label(label: impl Into<String>, exact: bool) -> Self {
        Self::Label {
            label: label.into(),
            exact,
        }
    }

    pub fn placeholder(placeholder: impl Into<String>, exact: bool) -> Self {
        Self::Placeholder {
            placeholder: placeholder.into(),
            exact,
        }
    }

    pub fn testid(id: impl Into<String>) -> Self {
        Self::TestId(id.into())
    }

    pub fn nth(self, index: usize) -> Self {
        Self::Nth {
            inner: Box::new(self),
            index,
        }
    }

    pub fn parse(input: &str) -> Result<Self, VantaError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "locator cannot be empty",
            ));
        }

        if let Some((head, tail)) = trimmed.rsplit_once(">>") {
            let tail = tail.trim();
            if let Some(nth_str) = tail.strip_prefix("nth=") {
                let index: usize = nth_str.trim().parse().map_err(|_| {
                    VantaError::new(
                        ErrorCode::InvalidArgument,
                        format!("invalid nth index in locator: '{trimmed}'"),
                    )
                })?;
                let inner = Self::parse(head)?;
                return Ok(inner.nth(index));
            }
        }

        if trimmed.starts_with("@e") {
            return Ok(Self::Ref(trimmed.to_string()));
        }

        if let Some(rest) = trimmed.strip_prefix("role=") {
            return parse_role_locator(rest);
        }
        if let Some(rest) = trimmed.strip_prefix("text=") {
            let (text, exact) = unquote(rest);
            return Ok(Self::Text { text, exact });
        }
        if let Some(rest) = trimmed.strip_prefix("label=") {
            let (label, exact) = unquote(rest);
            return Ok(Self::Label { label, exact });
        }
        if let Some(rest) = trimmed.strip_prefix("placeholder=") {
            let (placeholder, exact) = unquote(rest);
            return Ok(Self::Placeholder { placeholder, exact });
        }
        if let Some(rest) = trimmed.strip_prefix("testid=") {
            let (id, _) = unquote(rest);
            return Ok(Self::TestId(id));
        }

        Err(VantaError::new(
            ErrorCode::InvalidArgument,
            format!("unrecognized locator syntax: '{trimmed}'"),
        ))
    }

    pub fn find_all(&self, arena: &AxArena) -> Vec<AxNodeId> {
        match self {
            Self::Ref(ref_str) => arena.refs().resolve_node_id(ref_str).into_iter().collect(),
            Self::Nth { inner, index } => inner
                .find_all(arena)
                .into_iter()
                .nth(*index)
                .into_iter()
                .collect(),
            _ => {
                let mut matches = Vec::new();
                for (id, _) in arena.preorder() {
                    if let Some(node) = arena.get(id)
                        && !node.ignored
                        && self.matches_node(node)
                    {
                        matches.push(id);
                    }
                }
                matches
            }
        }
    }

    pub fn resolve(&self, arena: &AxArena) -> Result<AxNodeId, VantaError> {
        self.find_all(arena).into_iter().next().ok_or_else(|| {
            VantaError::new(
                ErrorCode::NotFound,
                format!("no node matched locator: {self:?}"),
            )
        })
    }

    fn matches_node(&self, node: &AxNode) -> bool {
        match self {
            Self::Role { role, name, exact } => {
                if !node.role.eq_ignore_ascii_case(role) {
                    return false;
                }
                match name {
                    Some(expected) => match_text(&node.name, expected, *exact),
                    None => true,
                }
            }
            Self::Text { text, exact } => {
                match_text(&node.name, text, *exact)
                    || node
                        .value
                        .as_deref()
                        .is_some_and(|v| match_text(v, text, *exact))
            }
            Self::Label { label, exact } => {
                node.label
                    .as_deref()
                    .is_some_and(|l| match_text(l, label, *exact))
                    || match_text(&node.name, label, *exact)
            }
            Self::Placeholder { placeholder, exact } => node
                .placeholder
                .as_deref()
                .is_some_and(|p| match_text(p, placeholder, *exact)),
            Self::TestId(id) => node.testid.as_deref() == Some(id.as_str()),
            Self::Ref(_) | Self::Nth { .. } => false,
        }
    }
}

fn parse_role_locator(rest: &str) -> Result<Locator, VantaError> {
    let rest = rest.trim();
    if let Some((role_part, attr_part)) = rest.split_once('[') {
        let role = role_part.trim();
        let attr = attr_part.strip_suffix(']').ok_or_else(|| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                format!("unclosed '[' in role locator: 'role={rest}'"),
            )
        })?;
        let name_val = attr.trim().strip_prefix("name=").ok_or_else(|| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                format!("expected name=... in role locator: 'role={rest}'"),
            )
        })?;
        let (name, exact) = unquote(name_val);
        Ok(Locator::Role {
            role: role.to_string(),
            name: Some(name),
            exact,
        })
    } else if !rest.is_empty() {
        Ok(Locator::Role {
            role: rest.to_string(),
            name: None,
            exact: false,
        })
    } else {
        Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "role locator requires a role name",
        ))
    }
}

fn unquote(s: &str) -> (String, bool) {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        (trimmed[1..trimmed.len() - 1].to_string(), true)
    } else {
        (trimmed.to_string(), false)
    }
}

fn match_text(haystack: &str, needle: &str, exact: bool) -> bool {
    if exact {
        haystack == needle
    } else {
        haystack
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase())
    }
}

pub fn is_visible(node: &AxNode) -> bool {
    !node.ignored && node.visible
}

pub fn is_enabled(node: &AxNode) -> bool {
    !node.disabled
}

pub fn has_non_zero_bounds(node: &AxNode) -> bool {
    node.bounds.is_some_and(|b| b.has_non_zero_area())
}

pub fn is_not_occluded(node: &AxNode) -> bool {
    !node.occluded
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionabilityReport {
    pub visible: bool,
    pub enabled: bool,
    pub non_zero_bounds: bool,
    pub not_occluded: bool,
}

impl ActionabilityReport {
    pub const fn is_actionable(&self) -> bool {
        self.visible && self.enabled && self.non_zero_bounds && self.not_occluded
    }
}

pub fn check_actionability(node: &AxNode) -> ActionabilityReport {
    ActionabilityReport {
        visible: is_visible(node),
        enabled: is_enabled(node),
        non_zero_bounds: has_non_zero_bounds(node),
        not_occluded: is_not_occluded(node),
    }
}

pub fn require_actionable(node: &AxNode) -> Result<(), VantaError> {
    if !is_visible(node) {
        return Err(VantaError::with_detail(
            ErrorCode::NotReady,
            format!("element '{}' ({}) is not visible", node.name, node.role),
            "not_visible",
        ));
    }
    if !is_enabled(node) {
        return Err(VantaError::with_detail(
            ErrorCode::NotReady,
            format!("element '{}' ({}) is disabled", node.name, node.role),
            "disabled",
        ));
    }
    if !has_non_zero_bounds(node) {
        return Err(VantaError::with_detail(
            ErrorCode::NotReady,
            format!(
                "element '{}' ({}) has zero or missing bounds",
                node.name, node.role
            ),
            "zero_bounds",
        ));
    }
    if !is_not_occluded(node) {
        return Err(VantaError::with_detail(
            ErrorCode::NotReady,
            format!("element '{}' ({}) is occluded", node.name, node.role),
            "occluded",
        ));
    }
    Ok(())
}

pub fn require_actionable_in(arena: &AxArena, id: AxNodeId) -> Result<&AxNode, VantaError> {
    let node = arena
        .get(id)
        .ok_or_else(|| VantaError::new(ErrorCode::NotFound, "node id not found in arena"))?;
    require_actionable(node)?;
    Ok(node)
}
