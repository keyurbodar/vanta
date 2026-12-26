#![forbid(unsafe_code)]

use bytes::BytesMut;
use std::hint::black_box;
use std::time::Instant;
use vanta_axtree::{AxArena, AxBounds, AxNode, SnapshotOptions, format_snapshot_into};

fn build_arena_with_nodes(target_nodes: usize) -> AxArena {
    assert!(target_nodes >= 2, "arena needs at least root + container");
    let mut arena = AxArena::with_capacity(target_nodes);
    let root = arena.insert_root(AxNode::new("RootWebArea", "Vanta Zero-Alloc Test"));
    let nav = arena
        .insert_child(root, AxNode::new("navigation", "Main"))
        .expect("root exists");

    for i in 0..(target_nodes - 2) {
        let mut node = if i % 2 == 0 {
            AxNode::new("link", format!("Link {i}"))
        } else {
            AxNode::new("button", format!("Button {i}"))
        };
        node.backend_dom_node_id = Some((i + 1) as i64);
        node.bounds = Some(AxBounds::new(0.0, (i * 24) as f64, 160.0, 22.0));
        arena.insert_child(nav, node).expect("nav exists");
    }

    assert_eq!(arena.len(), target_nodes);
    arena.rebuild_refs(false);
    arena
}

fn assert_zero_realloc_and_latency(target_nodes: usize, max_mean_us_release: u128) {
    let arena = build_arena_with_nodes(target_nodes);
    let opts = SnapshotOptions {
        compact: true,
        ..SnapshotOptions::default()
    };

    let mut buf = BytesMut::with_capacity(target_nodes * 128);

    for _ in 0..16 {
        buf.clear();
        format_snapshot_into(&arena, &opts, &mut buf).expect("warmup format succeeds");
    }

    let ptr_before = buf.as_ptr();
    let cap_before = buf.capacity();
    let expected_len = buf.len();
    assert!(expected_len > 0, "formatted snapshot must be non-empty");

    const ITERATIONS: usize = 1_000;
    let started = Instant::now();
    for _ in 0..ITERATIONS {
        buf.clear();
        format_snapshot_into(black_box(&arena), black_box(&opts), black_box(&mut buf))
            .expect("format_snapshot_into succeeds");
        assert_eq!(
            buf.as_ptr(),
            ptr_before,
            "BytesMut buffer pointer moved for {target_nodes}-node arena (reallocation occurred)"
        );
        assert_eq!(
            buf.capacity(),
            cap_before,
            "BytesMut buffer capacity grew for {target_nodes}-node arena (reallocation occurred)"
        );
        assert_eq!(
            buf.len(),
            expected_len,
            "snapshot byte length drifted for {target_nodes}-node arena"
        );
    }
    let elapsed = started.elapsed();
    let mean_ns = elapsed.as_nanos() / (ITERATIONS as u128);

    #[cfg(not(debug_assertions))]
    {
        let max_mean_ns = max_mean_us_release * 1_000;
        assert!(
            mean_ns < max_mean_ns,
            "format_snapshot_into on {target_nodes}-node arena took {mean_ns} ns/iter (limit: {max_mean_ns} ns / {max_mean_us_release} us)"
        );
    }

    #[cfg(debug_assertions)]
    {
        let _ = (mean_ns, max_mean_us_release);
    }
}

#[test]
fn format_snapshot_into_50_nodes_zero_realloc_sub_100us() {
    assert_zero_realloc_and_latency(50, 100);
}

#[test]
fn format_snapshot_into_250_nodes_zero_realloc_sub_100us() {
    assert_zero_realloc_and_latency(250, 100);
}
