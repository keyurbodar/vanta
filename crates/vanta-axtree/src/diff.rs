use crate::arena::AxArena;
use crate::snapshot::{SnapshotOptions, format_snapshot};
use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};
use std::fmt::Write as _;
use vanta_proto::VantaError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotDiff {
    pub changed: bool,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub unchanged_lines: usize,
    pub unified_diff: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotDiffStats {
    pub changed: bool,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub unchanged_lines: usize,
}

pub fn strip_refs_into(snapshot: &str, out: &mut String) {
    out.clear();
    let bytes = snapshot.as_bytes();
    let mut i = 0usize;
    let mut copy_start = 0usize;

    while i < bytes.len() {
        if (bytes[i] == b' ' || bytes[i] == b'[')
            && let Some(skip) = ref_annotation_len(&bytes[i..])
        {
            out.push_str(&snapshot[copy_start..i]);
            i += skip;
            copy_start = i;
            continue;
        }
        i += 1;
    }

    out.push_str(&snapshot[copy_start..]);
}

pub fn strip_refs(snapshot: &str) -> String {
    let mut out = String::with_capacity(snapshot.len());
    strip_refs_into(snapshot, &mut out);
    out
}

fn ref_annotation_len(bytes: &[u8]) -> Option<usize> {
    if let Some(rest) = bytes.strip_prefix(b" [ref=@e")
        && let Some(end_offset) = find_ref_end(rest)
    {
        return Some(b" [ref=@e".len() + end_offset);
    }
    if let Some(rest) = bytes.strip_prefix(b"[ref=@e")
        && let Some(end_offset) = find_ref_end(rest)
    {
        return Some(b"[ref=@e".len() + end_offset);
    }
    None
}

fn find_ref_end(after_prefix: &[u8]) -> Option<usize> {
    let mut digits = 0usize;
    while digits < after_prefix.len() && after_prefix[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits > 0 && after_prefix.get(digits) == Some(&b']') {
        Some(digits + 1)
    } else {
        None
    }
}

fn eq_ignoring_refs(previous: &str, current: &str) -> Option<usize> {
    let a = previous.as_bytes();
    let b = current.as_bytes();
    let mut ia = 0usize;
    let mut ib = 0usize;
    let mut lines = 0usize;
    let mut has_bytes = false;
    let mut last_byte = 0u8;

    loop {
        while ia < a.len() && (a[ia] == b' ' || a[ia] == b'[') {
            if let Some(skip) = ref_annotation_len(&a[ia..]) {
                ia += skip;
            } else {
                break;
            }
        }
        while ib < b.len() && (b[ib] == b' ' || b[ib] == b'[') {
            if let Some(skip) = ref_annotation_len(&b[ib..]) {
                ib += skip;
            } else {
                break;
            }
        }

        match (a.get(ia), b.get(ib)) {
            (None, None) => {
                if has_bytes && last_byte != b'\n' {
                    lines += 1;
                }
                return Some(lines);
            }
            (Some(&ca), Some(&cb)) if ca == cb => {
                has_bytes = true;
                last_byte = ca;
                if ca == b'\n' {
                    lines += 1;
                }
                ia += 1;
                ib += 1;
            }
            _ => return None,
        }
    }
}

pub fn diff_snapshots_into(previous: &str, current: &str, out: &mut String) -> SnapshotDiffStats {
    out.clear();

    if let Some(unchanged_lines) = eq_ignoring_refs(previous, current) {
        return SnapshotDiffStats {
            changed: false,
            added_lines: 0,
            removed_lines: 0,
            unchanged_lines,
        };
    }

    let prev_stripped = strip_refs(previous);
    let curr_stripped = strip_refs(current);

    let prev_orig: Vec<&str> = previous.lines().collect();
    let curr_orig: Vec<&str> = current.lines().collect();

    let diff = TextDiff::from_lines(&prev_stripped, &curr_stripped);

    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;
    let unchanged_lines: usize = diff
        .ops()
        .iter()
        .filter(|op| matches!(op.tag(), similar::DiffTag::Equal))
        .map(|op| op.old_range().len())
        .sum();

    for group in diff.grouped_ops(1) {
        let has_change = group
            .iter()
            .any(|op| !matches!(op.tag(), similar::DiffTag::Equal));
        if !has_change {
            continue;
        }

        if let (Some(first), Some(last)) = (group.first(), group.last()) {
            let old_start = first.old_range().start + 1;
            let old_len = last.old_range().end - first.old_range().start;
            let new_start = first.new_range().start + 1;
            let new_len = last.new_range().end - first.new_range().start;
            let _ = writeln!(out, "@@ -{old_start},{old_len} +{new_start},{new_len} @@");
        }

        for op in group {
            for change in diff.iter_changes(&op) {
                match change.tag() {
                    ChangeTag::Delete => {
                        removed_lines += 1;
                        let line = change
                            .old_index()
                            .and_then(|idx| prev_orig.get(idx).copied())
                            .unwrap_or_else(|| change.value().trim_end_matches('\n'));
                        let _ = writeln!(out, "-{line}");
                    }
                    ChangeTag::Insert => {
                        added_lines += 1;
                        let line = change
                            .new_index()
                            .and_then(|idx| curr_orig.get(idx).copied())
                            .unwrap_or_else(|| change.value().trim_end_matches('\n'));
                        let _ = writeln!(out, "+{line}");
                    }
                    ChangeTag::Equal => {
                        let line = change
                            .new_index()
                            .and_then(|idx| curr_orig.get(idx).copied())
                            .unwrap_or_else(|| change.value().trim_end_matches('\n'));
                        let _ = writeln!(out, " {line}");
                    }
                }
            }
        }
    }

    let changed = added_lines > 0 || removed_lines > 0;
    SnapshotDiffStats {
        changed,
        added_lines,
        removed_lines,
        unchanged_lines,
    }
}

pub fn diff_snapshots(previous: &str, current: &str) -> SnapshotDiff {
    let mut unified_diff = String::new();
    let stats = diff_snapshots_into(previous, current, &mut unified_diff);
    SnapshotDiff {
        changed: stats.changed,
        added_lines: stats.added_lines,
        removed_lines: stats.removed_lines,
        unchanged_lines: stats.unchanged_lines,
        unified_diff,
    }
}

pub fn diff_arenas(
    previous: &AxArena,
    current: &AxArena,
    opts: &SnapshotOptions,
) -> Result<SnapshotDiff, VantaError> {
    let prev_str = format_snapshot(previous, opts)?;
    let curr_str = format_snapshot(current, opts)?;
    Ok(diff_snapshots(&prev_str, &curr_str))
}
