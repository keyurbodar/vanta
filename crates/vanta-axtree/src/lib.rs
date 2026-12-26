#![forbid(unsafe_code)]

pub mod arena;
pub mod diff;
pub mod selectors;
pub mod snapshot;

pub use arena::{AxArena, AxBounds, AxNode, AxNodeId, RefEntry, RefTable, is_interactive_role};
pub use diff::{
    SnapshotDiff, SnapshotDiffStats, diff_arenas, diff_snapshots, diff_snapshots_into, strip_refs,
    strip_refs_into,
};
pub use selectors::{
    ActionabilityReport, Locator, check_actionability, has_non_zero_bounds, is_enabled,
    is_not_occluded, is_visible, require_actionable, require_actionable_in,
};
pub use snapshot::{
    SnapshotOptions, format_snapshot, format_snapshot_and_build_refs, format_snapshot_into,
    format_snapshot_into_string, parse_cdp_axtree, parse_cdp_axtree_value,
};
