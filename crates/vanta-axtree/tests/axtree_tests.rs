#![forbid(unsafe_code)]

use bytes::BytesMut;
use proptest::prelude::*;
use vanta_axtree::{
    AxArena, AxBounds, AxNode, Locator, RefTable, SnapshotOptions, check_actionability,
    diff_arenas, diff_snapshots, diff_snapshots_into, format_snapshot,
    format_snapshot_and_build_refs, format_snapshot_into, has_non_zero_bounds, is_enabled,
    is_not_occluded, is_visible, parse_cdp_axtree, require_actionable, require_actionable_in,
    strip_refs,
};
use vanta_proto::ErrorCode;

fn sample_cdp_json() -> &'static str {
    r#"{
        "nodes": [
            {
                "nodeId": "1",
                "ignored": false,
                "role": { "type": "role", "value": "RootWebArea" },
                "name": { "type": "computedString", "value": "Login Page" },
                "backendDOMNodeId": 100,
                "childIds": ["2", "3"]
            },
            {
                "nodeId": "2",
                "ignored": false,
                "role": { "type": "role", "value": "heading" },
                "name": { "type": "computedString", "value": "Sign In" },
                "backendDOMNodeId": 101,
                "properties": [
                    { "name": "level", "value": { "type": "integer", "value": 1 } }
                ]
            },
            {
                "nodeId": "3",
                "ignored": false,
                "role": { "type": "role", "value": "generic" },
                "name": { "type": "computedString", "value": "" },
                "backendDOMNodeId": 102,
                "childIds": ["4", "5", "6", "7"]
            },
            {
                "nodeId": "4",
                "ignored": false,
                "role": { "type": "role", "value": "textbox" },
                "name": { "type": "computedString", "value": "Email" },
                "backendDOMNodeId": 103,
                "bounds": { "x": 10, "y": 40, "width": 240, "height": 32 },
                "properties": [
                    { "name": "placeholder", "value": { "type": "string", "value": "you@example.com" } },
                    { "name": "required", "value": { "type": "boolean", "value": true } },
                    { "name": "data-testid", "value": { "type": "string", "value": "email-input" } }
                ]
            },
            {
                "nodeId": "5",
                "ignored": false,
                "role": { "type": "role", "value": "checkbox" },
                "name": { "type": "computedString", "value": "Remember me" },
                "backendDOMNodeId": 104,
                "bounds": { "x": 10, "y": 80, "width": 16, "height": 16 },
                "properties": [
                    { "name": "checked", "value": { "type": "tristate", "value": "true" } }
                ]
            },
            {
                "nodeId": "6",
                "ignored": false,
                "role": { "type": "role", "value": "button" },
                "name": { "type": "computedString", "value": "Continue" },
                "backendDOMNodeId": 105,
                "bounds": { "x": 10, "y": 110, "width": 120, "height": 36 },
                "properties": [
                    { "name": "testid", "value": { "type": "string", "value": "submit-btn" } }
                ]
            },
            {
                "nodeId": "7",
                "ignored": false,
                "role": { "type": "role", "value": "button" },
                "name": { "type": "computedString", "value": "Cancel" },
                "backendDOMNodeId": 106,
                "bounds": { "x": 140, "y": 110, "width": 100, "height": 36 },
                "properties": [
                    { "name": "disabled", "value": { "type": "boolean", "value": true } }
                ]
            }
        ]
    }"#
}

#[test]
fn parse_cdp_axtree_builds_deterministic_arena_and_refs() {
    let arena = parse_cdp_axtree(sample_cdp_json()).expect("valid CDP JSON");
    assert_eq!(arena.len(), 7);
    assert_eq!(arena.roots().len(), 1);

    assert_eq!(arena.refs().len(), 5);
    assert_eq!(arena.refs().resolve_backend_dom_node_id("@e1"), Some(101));
    assert_eq!(arena.refs().resolve_backend_dom_node_id("@e2"), Some(103));
    assert_eq!(arena.refs().resolve_backend_dom_node_id("@e3"), Some(104));
    assert_eq!(arena.refs().resolve_backend_dom_node_id("@e4"), Some(105));
    assert_eq!(arena.refs().resolve_backend_dom_node_id("@e5"), Some(106));
}

#[test]
fn snapshot_flags_interactive_compact_depth_selector_and_refs() {
    let arena = parse_cdp_axtree(sample_cdp_json()).expect("valid CDP JSON");

    let interactive_opts = SnapshotOptions {
        interactive_only: true,
        ..SnapshotOptions::default()
    };
    let mut buf = BytesMut::new();
    let refs = format_snapshot_and_build_refs(&arena, &interactive_opts, &mut buf).expect("format");
    let snap = std::str::from_utf8(&buf).expect("utf8");
    assert_eq!(refs.len(), 4);
    assert!(
        snap.contains("- textbox \"Email\" [ref=@e1] [placeholder=\"you@example.com\"] [required]")
    );
    assert!(snap.contains("- checkbox \"Remember me\" [ref=@e2] [checked]"));
    assert!(snap.contains("- button \"Continue\" [ref=@e3]"));
    assert!(snap.contains("- button \"Cancel\" [ref=@e4] [disabled]"));
    assert!(!snap.contains("heading"));
    assert!(!snap.contains("generic"));

    let compact_opts = SnapshotOptions {
        compact: true,
        ..SnapshotOptions::default()
    };
    let compact_snap = format_snapshot(&arena, &compact_opts).expect("compact");
    assert!(!compact_snap.contains("- generic\n"));
    assert!(compact_snap.contains("- heading \"Sign In\""));

    let depth_opts = SnapshotOptions {
        max_depth: Some(0),
        ..SnapshotOptions::default()
    };
    let depth_snap = format_snapshot(&arena, &depth_opts).expect("depth");
    assert_eq!(depth_snap.lines().count(), 1);
    assert!(depth_snap.contains("RootWebArea"));

    let scoped_opts = SnapshotOptions {
        selector: Some("testid=submit-btn".to_string()),
        ..SnapshotOptions::default()
    };
    let scoped_snap = format_snapshot(&arena, &scoped_opts).expect("scoped");
    assert_eq!(scoped_snap.trim(), "- button \"Continue\" [ref=@e4]");

    let no_refs_opts = SnapshotOptions {
        include_refs: false,
        interactive_only: true,
        ..SnapshotOptions::default()
    };
    let no_refs_snap = format_snapshot(&arena, &no_refs_opts).expect("no refs");
    assert!(!no_refs_snap.contains("[ref=@e"));
}

#[test]
fn semantic_locators_and_actionability_checks() {
    let arena = parse_cdp_axtree(sample_cdp_json()).expect("valid CDP JSON");

    let btn_id = Locator::parse("@e4").unwrap().resolve(&arena).unwrap();
    assert_eq!(arena.get(btn_id).unwrap().name, "Continue");

    let email_id = Locator::parse(r#"role=textbox[name="Email"]"#)
        .unwrap()
        .resolve(&arena)
        .unwrap();
    assert_eq!(arena.get(email_id).unwrap().backend_dom_node_id, Some(103));

    let ph_id = Locator::parse("placeholder=you@example.com")
        .unwrap()
        .resolve(&arena)
        .unwrap();
    assert_eq!(ph_id, email_id);

    let tid_id = Locator::parse("testid=email-input")
        .unwrap()
        .resolve(&arena)
        .unwrap();
    assert_eq!(tid_id, email_id);

    let second_btn = Locator::parse("role=button >> nth=1")
        .unwrap()
        .resolve(&arena)
        .unwrap();
    assert_eq!(arena.get(second_btn).unwrap().name, "Cancel");

    let continue_node = arena.get(btn_id).unwrap();
    assert!(is_visible(continue_node));
    assert!(is_enabled(continue_node));
    assert!(has_non_zero_bounds(continue_node));
    assert!(is_not_occluded(continue_node));
    assert!(check_actionability(continue_node).is_actionable());
    assert!(require_actionable(continue_node).is_ok());
    assert!(require_actionable_in(&arena, btn_id).is_ok());

    let cancel_node = arena.get(second_btn).unwrap();
    let err = require_actionable(cancel_node).unwrap_err();
    assert_eq!(err.code, ErrorCode::NotReady);
    assert_eq!(err.detail.as_deref(), Some("disabled"));

    let mut occluded_node = continue_node.clone();
    occluded_node.occluded = true;
    let err = require_actionable(&occluded_node).unwrap_err();
    assert_eq!(err.detail.as_deref(), Some("occluded"));

    let mut zero_bounds_node = continue_node.clone();
    zero_bounds_node.bounds = Some(AxBounds::new(0.0, 0.0, 0.0, 20.0));
    let err = require_actionable(&zero_bounds_node).unwrap_err();
    assert_eq!(err.detail.as_deref(), Some("zero_bounds"));
}

#[test]
fn delta_diff_ignores_ref_renumbering_and_reports_only_changed_nodes() {
    let prev = "\
- heading \"Dashboard\" [level=1]
- button \"Refresh\" [ref=@e1]
- button \"Logout\" [ref=@e2]
";

    let shifted = "\
- heading \"Dashboard\" [level=1]
- button \"Refresh\" [ref=@e10]
- button \"Logout\" [ref=@e11]
";
    let no_change = diff_snapshots(prev, shifted);
    assert!(!no_change.changed);
    assert_eq!(no_change.added_lines, 0);
    assert_eq!(no_change.removed_lines, 0);
    assert_eq!(no_change.unchanged_lines, 3);
    assert!(no_change.unified_diff.is_empty());

    let updated = "\
- heading \"Dashboard\" [level=1]
- button \"Refresh\" [ref=@e1]
- button \"Export CSV\" [ref=@e2]
- button \"Logout\" [ref=@e3]
";
    let delta = diff_snapshots(prev, updated);
    assert!(delta.changed);
    assert_eq!(delta.added_lines, 1);
    assert_eq!(delta.removed_lines, 0);
    assert_eq!(delta.unchanged_lines, 3);
    assert!(
        delta
            .unified_diff
            .contains("+- button \"Export CSV\" [ref=@e2]")
    );
    assert!(!delta.unified_diff.contains("+- button \"Logout\""));
}

#[test]
fn diff_arenas_detects_state_mutation() {
    let before = parse_cdp_axtree(sample_cdp_json()).expect("valid CDP JSON");
    let mut after = before.clone();

    let submit_id = Locator::testid("submit-btn").resolve(&after).unwrap();
    after.get_mut(submit_id).unwrap().disabled = true;

    let opts = SnapshotOptions {
        interactive_only: true,
        ..SnapshotOptions::default()
    };
    let diff = diff_arenas(&before, &after, &opts).expect("diff arenas");
    assert!(diff.changed);
    assert_eq!(diff.added_lines, 1);
    assert_eq!(diff.removed_lines, 1);
    assert!(diff.unified_diff.contains("[disabled]"));
}

#[test]
fn strip_refs_removes_ref_annotations_cleanly() {
    let line = "- button \"Save\" [ref=@e42] [disabled]\n";
    assert_eq!(strip_refs(line), "- button \"Save\" [disabled]\n");
    assert_eq!(strip_refs(&strip_refs(line)), strip_refs(line));
}

#[test]
fn diff_snapshots_into_matches_diff_snapshots_and_reuses_buffer() {
    let prev = "\
- heading \"Dashboard\" [level=1]
- button \"Refresh\" [ref=@e1]
- button \"Logout\" [ref=@e2]
";
    let shifted = "\
- heading \"Dashboard\" [level=1]
- button \"Refresh\" [ref=@e10]
- button \"Logout\" [ref=@e11]
";
    let updated = "\
- heading \"Dashboard\" [level=1]
- button \"Refresh\" [ref=@e1]
- button \"Export CSV\" [ref=@e2]
- button \"Logout\" [ref=@e3]
";

    let mut buf = String::with_capacity(512);
    buf.push_str("stale content that must be cleared");
    let initial_cap = buf.capacity();

    for (a, b) in [
        (prev, prev),
        (prev, shifted),
        (prev, updated),
        (updated, prev),
        ("", ""),
        ("[ref=@e1]", ""),
    ] {
        let expected = diff_snapshots(a, b);
        let stats = diff_snapshots_into(a, b, &mut buf);
        assert_eq!(stats.changed, expected.changed);
        assert_eq!(stats.added_lines, expected.added_lines);
        assert_eq!(stats.removed_lines, expected.removed_lines);
        assert_eq!(stats.unchanged_lines, expected.unchanged_lines);
        assert_eq!(buf, expected.unified_diff);
    }

    assert_eq!(
        buf.capacity(),
        initial_cap,
        "reusable buffer should not reallocate for small diffs"
    );
}

fn arb_role() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("button"),
        Just("link"),
        Just("textbox"),
        Just("checkbox"),
        Just("heading"),
        Just("generic"),
        Just("tab"),
    ]
}

proptest! {
    #[test]
    fn proptest_deterministic_ref_round_trip(
        nodes in prop::collection::vec(
            (arb_role(), "[A-Za-z0-9 _-]{0,20}", any::<bool>(), 1i64..100_000i64),
            1..40
        )
    ) {
        let mut arena = AxArena::with_capacity(nodes.len() + 1);
        let root = arena.insert_root(AxNode::new("RootWebArea", "PropPage"));
        for (idx, (role, name, disabled, backend_id)) in nodes.into_iter().enumerate() {
            let mut node = AxNode::new(role, name);
            node.cdp_node_id = format!("n{idx}");
            node.backend_dom_node_id = Some(backend_id);
            node.disabled = disabled;
            node.bounds = Some(AxBounds::new(0.0, 0.0, 100.0, 24.0));
            arena.insert_child(root, node);
        }

        arena.rebuild_refs(false);
        let first_entries = arena.refs().entries().to_vec();

        arena.rebuild_refs(false);
        prop_assert_eq!(arena.refs().entries(), first_entries.as_slice());

        for (i, entry) in arena.refs().entries().iter().enumerate() {
            let expected_idx = u32::try_from(i + 1).unwrap();
            let expected_ref = RefTable::format_ref(expected_idx);
            prop_assert_eq!(entry.index, expected_idx);
            prop_assert_eq!(&entry.ref_id, &expected_ref);
            prop_assert_eq!(RefTable::parse_ref_index(&expected_ref), Some(expected_idx));

            let resolved_id = arena.refs().resolve_node_id(&expected_ref);
            prop_assert_eq!(resolved_id, Some(entry.node_id));
            prop_assert_eq!(arena.refs().ref_for_node(entry.node_id), Some(expected_ref.as_str()));
            prop_assert_eq!(
                arena.refs().resolve_backend_dom_node_id(&expected_ref),
                entry.backend_dom_node_id
            );

            let node = arena.get(entry.node_id).unwrap();
            prop_assert_eq!(node.backend_dom_node_id, entry.backend_dom_node_id);
        }

        let opts = SnapshotOptions::default();
        let mut buf1 = BytesMut::with_capacity(4096);
        let mut buf2 = BytesMut::with_capacity(4096);
        format_snapshot_into(&arena, &opts, &mut buf1).unwrap();
        format_snapshot_into(&arena, &opts, &mut buf2).unwrap();
        prop_assert_eq!(&buf1, &buf2);

        let self_diff = diff_arenas(&arena, &arena, &opts).unwrap();
        prop_assert!(!self_diff.changed);
        prop_assert_eq!(self_diff.added_lines, 0);
        prop_assert_eq!(self_diff.removed_lines, 0);
        prop_assert!(self_diff.unified_diff.is_empty());
    }

    #[test]
    fn proptest_strip_refs_is_idempotent(s in "([a-zA-Z0-9 \"\\[\\]@=-]{0,60}\\n){0,10}") {
        let once = strip_refs(&s);
        let twice = strip_refs(&once);
        prop_assert_eq!(once, twice);
    }
}
