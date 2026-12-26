use proptest::collection::vec;
use proptest::prelude::*;
use std::collections::BTreeSet;
use std::num::NonZeroU32;
use vanta_proto::{EngineKind, NodeHealth, NodeInfo, RenderMode};
use vanta_sched_core::{
    LeaseHolder, LeaseKind, LeaseManager, PlacementPolicy, PlacementRequest, PlacementStrategy,
    place, rank,
};

fn engine() -> impl Strategy<Value = EngineKind> {
    prop_oneof![
        Just(EngineKind::Chrome),
        Just(EngineKind::BloodBrowser),
        Just(EngineKind::Firefox),
    ]
}

fn health() -> impl Strategy<Value = NodeHealth> {
    prop_oneof![
        4 => Just(NodeHealth::Healthy),
        1 => Just(NodeHealth::Degraded),
        1 => Just(NodeHealth::Draining),
        1 => Just(NodeHealth::Offline),
    ]
}

fn ram() -> impl Strategy<Value = u64> {
    prop_oneof![9 => 0..64_000_u64, 1 => any::<u64>()]
}

prop_compose! {
    fn node()(
        health in health(),
        engines in vec(engine(), 0..4),
        supports_headful in any::<bool>(),
        warm_chrome_slots in 0..3_u32,
        (total_ram_mb, free_ram_mb) in (ram(), ram()),
        active_sessions in 0..4_u32,
        zone in prop_oneof![Just("us-east"), Just("eu-central")],
    ) -> NodeInfo {
        NodeInfo {
            id: String::new(),
            name: String::new(),
            zone: zone.to_owned(),
            endpoint: String::new(),
            health,
            engines,
            supports_headful,
            warm_chrome_slots,
            total_ram_mb,
            free_ram_mb,
            cpu_cores: 4,
            active_sessions,
            tags: vec![],
            last_heartbeat_ms: 0,
        }
    }
}

fn fleet() -> impl Strategy<Value = Vec<NodeInfo>> {
    vec(node(), 0..8).prop_map(|mut nodes| {
        for (i, node) in nodes.iter_mut().enumerate() {
            node.id = format!("n{i}");
        }
        nodes
    })
}

prop_compose! {
    fn request()(
        engine in engine(),
        headful in any::<bool>(),
        ram_mb in ram(),
        us_only in any::<bool>(),
        profile_nodes in proptest::collection::btree_set("n[0-7]", 0..3),
    ) -> PlacementRequest {
        PlacementRequest {
            engine,
            render_mode: if headful { RenderMode::Headful } else { RenderMode::Headless },
            ram_mb,
            vps_target: None,
            zone: us_only.then(|| "us".to_owned()),
            tags: vec![],
            profile_nodes,
        }
    }
}

prop_compose! {
    fn policy()(
        pack in any::<bool>(),
        min_free_ram_percent in 0..=100_u8,
        warm_slot_bonus in any::<u32>(),
        profile_locality_bonus in any::<u32>(),
    ) -> PlacementPolicy {
        PlacementPolicy {
            strategy: if pack { PlacementStrategy::Pack } else { PlacementStrategy::Spread },
            min_free_ram_percent,
            warm_slot_bonus,
            profile_locality_bonus,
        }
    }
}

proptest! {
    #[test]
    fn placement_never_breaks_a_hard_filter(
        nodes in fleet(), request in request(), policy in policy(),
    ) {
        if let Ok(best) = place(&request, &nodes, &policy) {
            let node = nodes.iter().find(|n| n.id == best.node_id).unwrap();
            prop_assert_eq!(node.health, NodeHealth::Healthy);
            prop_assert!(node.engines.contains(&request.engine));
            prop_assert!(request.render_mode == RenderMode::Headless || node.supports_headful);
            prop_assert!(request.zone.is_none() || node.zone == "us-east");
            let left = u128::from(node.free_ram_mb) - u128::from(request.ram_mb);
            let reserve = u128::from(node.total_ram_mb) * u128::from(policy.min_free_ram_percent);
            prop_assert!(left * 100 >= reserve);
        }
    }

    #[test]
    fn ranking_ignores_input_order_and_covers_every_node(
        (nodes, shuffled) in fleet().prop_flat_map(|n| (Just(n.clone()), Just(n).prop_shuffle())),
        request in request(),
        policy in policy(),
    ) {
        let (ranked, rejected) = rank(&request, &nodes, &policy);
        prop_assert_eq!(&ranked, &rank(&request, &shuffled, &policy).0);
        let seen: BTreeSet<_> = ranked
            .iter()
            .map(|n| &n.node_id)
            .chain(rejected.iter().map(|n| &n.node_id))
            .collect();
        prop_assert_eq!(seen.len(), nodes.len());
    }

    #[test]
    fn a_warm_slot_never_hurts_a_node(nodes in fleet(), policy in policy(), pick in 0..8_usize) {
        prop_assume!(pick < nodes.len());
        let request = PlacementRequest {
            engine: EngineKind::Chrome,
            render_mode: RenderMode::Headless,
            ram_mb: 500,
            vps_target: None,
            zone: None,
            tags: vec![],
            profile_nodes: BTreeSet::new(),
        };
        let position = |nodes: &[NodeInfo]| {
            let (ranked, _) = rank(&request, nodes, &policy);
            ranked.iter().position(|n| n.node_id == nodes[pick].id)
        };
        let before = position(&nodes);
        let mut warmer = nodes.clone();
        warmer[pick].warm_chrome_slots += 1;
        prop_assert!(position(&warmer) <= before);
    }

    #[test]
    fn write_grants_never_overlap_and_tokens_rise(
        requests in vec((0..4_usize, 0..1_000_i64, 1..200_u32), 1..60),
    ) {
        let mut manager = LeaseManager::new();
        let mut clock = 0;
        let mut last: Option<(usize, u64, i64)> = None;
        for (n, now, ttl) in requests {
            clock = clock.max(now);
            let holder = LeaseHolder::new(format!("vps-{n}"), "s");
            let ttl = NonZeroU32::new(ttl).unwrap();
            let granted = manager.acquire_write("p", &holder, ttl, now);
            let free = last.is_none_or(|(owner, _, expires)| owner == n || expires <= clock);
            prop_assert_eq!(granted.is_ok(), free);
            if let Ok(lease) = granted {
                let LeaseKind::Write { fencing_token } = lease.kind else {
                    return Err(TestCaseError::fail("write request returned a read lease"));
                };
                if let Some((owner, token, expires)) = last {
                    let retry = owner == n && expires > clock;
                    let valid = if retry { fencing_token == token } else { fencing_token > token };
                    prop_assert!(valid);
                }
                last = Some((n, fencing_token, lease.expires_at_ms));
            }
        }
    }
}
