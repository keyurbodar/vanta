#![forbid(unsafe_code)]

use bytes::BytesMut;
use divan::Bencher;
use vanta_axtree::{
    AxArena, AxBounds, AxNode, SnapshotOptions, diff_snapshots, format_snapshot_into,
};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}

fn build_synthetic_arena(num_items: usize) -> AxArena {
    let mut arena = AxArena::with_capacity(num_items * 3 + 2);
    let root = arena.insert_root(AxNode::new("RootWebArea", "Vanta Benchmark Page"));
    let nav = arena
        .insert_child(root, AxNode::new("navigation", "Primary"))
        .expect("root exists");

    for i in 0..num_items {
        let row = arena
            .insert_child(nav, AxNode::new("generic", ""))
            .expect("nav exists");

        let mut link = AxNode::new("link", format!("Item {i}"));
        link.backend_dom_node_id = Some((i * 2 + 1) as i64);
        link.bounds = Some(AxBounds::new(0.0, (i * 32) as f64, 200.0, 28.0));
        arena.insert_child(row, link);

        let mut btn = AxNode::new("button", format!("Action {i}"));
        btn.backend_dom_node_id = Some((i * 2 + 2) as i64);
        btn.bounds = Some(AxBounds::new(210.0, (i * 32) as f64, 90.0, 28.0));
        arena.insert_child(row, btn);
    }

    arena.rebuild_refs(false);
    arena
}

#[divan::bench(args = [50, 250])]
fn bench_format_axtree(bencher: Bencher, num_items: usize) {
    let arena = build_synthetic_arena(num_items);
    let opts = SnapshotOptions {
        compact: true,
        ..SnapshotOptions::default()
    };
    let mut buf = BytesMut::with_capacity(num_items * 128);

    bencher.bench_local(|| {
        buf.clear();
        format_snapshot_into(
            divan::black_box(&arena),
            divan::black_box(&opts),
            divan::black_box(&mut buf),
        )
        .expect("format succeeds");
        divan::black_box(buf.len())
    });
}

#[divan::bench]
fn bench_diff_snapshots(bencher: Bencher) {
    let arena_a = build_synthetic_arena(100);
    let mut arena_b = arena_a.clone();
    let last_root = arena_b.roots()[0];
    let mut extra = AxNode::new("button", "New Toast Dismiss");
    extra.backend_dom_node_id = Some(9999);
    arena_b.insert_child(last_root, extra);
    arena_b.rebuild_refs(false);

    let opts = SnapshotOptions {
        compact: true,
        ..SnapshotOptions::default()
    };
    let mut buf_a = BytesMut::with_capacity(16_384);
    let mut buf_b = BytesMut::with_capacity(16_384);
    format_snapshot_into(&arena_a, &opts, &mut buf_a).expect("format a");
    format_snapshot_into(&arena_b, &opts, &mut buf_b).expect("format b");
    let snap_a = std::str::from_utf8(&buf_a).expect("utf8").to_string();
    let snap_b = std::str::from_utf8(&buf_b).expect("utf8").to_string();

    bencher.bench_local(|| {
        divan::black_box(diff_snapshots(
            divan::black_box(&snap_a),
            divan::black_box(&snap_b),
        ))
    });
}
