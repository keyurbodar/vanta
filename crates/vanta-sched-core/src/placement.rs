use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BTreeSet;
use vanta_proto::{
    EngineKind, ErrorCode, NodeHealth, NodeInfo, RenderMode, SessionConfig, VantaError,
    engine_caps, require_cap,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PlacementStrategy {
    Pack,

    #[default]
    Spread,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementPolicy {
    pub strategy: PlacementStrategy,

    pub min_free_ram_percent: u8,
    pub warm_slot_bonus: u32,
    pub profile_locality_bonus: u32,
}

impl Default for PlacementPolicy {
    fn default() -> Self {
        Self {
            strategy: PlacementStrategy::default(),
            min_free_ram_percent: 10,
            warm_slot_bonus: 300,
            profile_locality_bonus: 200,
        }
    }
}

pub const MAX_RAM_SCORE: u32 = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementRequest {
    pub engine: EngineKind,
    pub render_mode: RenderMode,

    pub ram_mb: u64,

    pub vps_target: Option<String>,

    pub zone: Option<String>,

    pub tags: Vec<String>,

    pub profile_nodes: BTreeSet<String>,
}

impl PlacementRequest {
    pub fn from_config(config: &SessionConfig, ram_mb: u64) -> Self {
        let constraint = |value: &Option<String>| value.clone().filter(|v| v != "auto");
        Self {
            engine: config.engine,
            render_mode: config.render_mode,
            ram_mb,
            vps_target: constraint(&config.vps_target),
            zone: constraint(&config.zone),
            tags: Vec::new(),
            profile_nodes: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RejectReason {
    NotTarget,
    Unhealthy,
    EngineUnavailable,
    HeadfulUnsupported,
    WrongZone,
    MissingTag,
    LowRam,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRejection {
    pub node_id: String,
    pub reason: RejectReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoredNode {
    pub node_id: String,
    pub score: u64,

    pub has_warm_slot: bool,
    pub has_profile: bool,
}

pub fn place(
    request: &PlacementRequest,
    nodes: &[NodeInfo],
    policy: &PlacementPolicy,
) -> Result<ScoredNode, VantaError> {
    if request.render_mode == RenderMode::Headful {
        let supported = engine_caps(request.engine).has_webrtc_headful;
        require_cap(request.engine, "headful", supported)?;
    }
    let (ranked, rejected) = rank(request, nodes, policy);
    if let Some(best) = ranked.into_iter().next() {
        return Ok(best);
    }
    if let Some(target) = &request.vps_target
        && rejected.iter().all(|r| r.reason == RejectReason::NotTarget)
    {
        return Err(VantaError::new(
            ErrorCode::NotFound,
            format!("no node is named '{target}'"),
        ));
    }
    let detail = serde_json::to_string(&rejected)
        .map_err(|error| VantaError::new(ErrorCode::Internal, error.to_string()))?;
    Err(VantaError::with_detail(
        ErrorCode::LimitExceeded,
        "no node can host this session",
        detail,
    ))
}

pub fn rank(
    request: &PlacementRequest,
    nodes: &[NodeInfo],
    policy: &PlacementPolicy,
) -> (Vec<ScoredNode>, Vec<NodeRejection>) {
    let mut fitting = Vec::new();
    let mut rejected = Vec::new();
    for node in nodes {
        match reject_reason(request, node, policy) {
            None => fitting.push((score(request, node, policy), node.active_sessions)),
            Some(reason) => rejected.push(NodeRejection {
                node_id: node.id.clone(),
                reason,
            }),
        }
    }
    fitting.sort_by(|(a, a_sessions), (b, b_sessions)| {
        let by_sessions = match policy.strategy {
            PlacementStrategy::Pack => b_sessions.cmp(a_sessions),
            PlacementStrategy::Spread => a_sessions.cmp(b_sessions),
        };
        Reverse(a.score)
            .cmp(&Reverse(b.score))
            .then(by_sessions)
            .then_with(|| a.node_id.cmp(&b.node_id))
    });
    let ranked = fitting.into_iter().map(|(node, _)| node).collect();
    (ranked, rejected)
}

fn reject_reason(
    request: &PlacementRequest,
    node: &NodeInfo,
    policy: &PlacementPolicy,
) -> Option<RejectReason> {
    let is_target = |target: &String| *target == node.id || *target == node.name;
    if !request.vps_target.as_ref().is_none_or(is_target) {
        return Some(RejectReason::NotTarget);
    }
    if node.health != NodeHealth::Healthy {
        return Some(RejectReason::Unhealthy);
    }
    if !node.engines.contains(&request.engine) {
        return Some(RejectReason::EngineUnavailable);
    }
    if request.render_mode == RenderMode::Headful
        && !(node.supports_headful && engine_caps(request.engine).has_webrtc_headful)
    {
        return Some(RejectReason::HeadfulUnsupported);
    }
    if !request
        .zone
        .as_ref()
        .is_none_or(|zone| zone_matches(zone, &node.zone))
    {
        return Some(RejectReason::WrongZone);
    }
    if !request.tags.iter().all(|tag| node.tags.contains(tag)) {
        return Some(RejectReason::MissingTag);
    }
    let fits = free_after(request, node).is_some_and(|free| {
        u128::from(free) * 100
            >= u128::from(node.total_ram_mb) * u128::from(policy.min_free_ram_percent)
    });
    if !fits {
        return Some(RejectReason::LowRam);
    }
    None
}

fn zone_matches(wanted: &str, zone: &str) -> bool {
    zone.strip_prefix(wanted)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

fn free_after(request: &PlacementRequest, node: &NodeInfo) -> Option<u64> {
    if node.total_ram_mb == 0 || node.free_ram_mb > node.total_ram_mb {
        return None;
    }
    node.free_ram_mb.checked_sub(request.ram_mb)
}

fn score(request: &PlacementRequest, node: &NodeInfo, policy: &PlacementPolicy) -> ScoredNode {
    let max = u64::from(MAX_RAM_SCORE);
    let free = u128::from(free_after(request, node).unwrap_or(0));
    let free_share = free * u128::from(max) / u128::from(node.total_ram_mb.max(1));
    let free_share = u64::try_from(free_share).unwrap_or(max).min(max);
    let ram_score = match policy.strategy {
        PlacementStrategy::Pack => max - free_share,
        PlacementStrategy::Spread => free_share,
    };

    let has_warm_slot = request.engine == EngineKind::Chrome && node.warm_chrome_slots > 0;
    let has_profile = request.profile_nodes.contains(&node.id);
    let bonus = |earned: bool, amount: u32| if earned { u64::from(amount) } else { 0 };
    ScoredNode {
        node_id: node.id.clone(),
        score: ram_score
            + bonus(has_warm_slot, policy.warm_slot_bonus)
            + bonus(has_profile, policy.profile_locality_bonus),
        has_warm_slot,
        has_profile,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, free_ram_mb: u64) -> NodeInfo {
        NodeInfo {
            id: id.to_owned(),
            name: format!("{id}-name"),
            zone: "us-east".to_owned(),
            endpoint: String::new(),
            health: NodeHealth::Healthy,
            engines: vec![EngineKind::Chrome, EngineKind::BloodBrowser],
            supports_headful: true,
            warm_chrome_slots: 0,
            total_ram_mb: 10_000,
            free_ram_mb,
            cpu_cores: 4,
            active_sessions: 0,
            tags: vec!["gpu".to_owned()],
            last_heartbeat_ms: 0,
        }
    }

    fn request() -> PlacementRequest {
        PlacementRequest::from_config(&SessionConfig::default(), 500)
    }

    fn policy(strategy: PlacementStrategy) -> PlacementPolicy {
        PlacementPolicy {
            strategy,
            ..PlacementPolicy::default()
        }
    }

    fn winner(
        request: &PlacementRequest,
        nodes: &[NodeInfo],
        strategy: PlacementStrategy,
    ) -> String {
        place(request, nodes, &policy(strategy)).unwrap().node_id
    }

    #[test]
    fn pack_fills_and_spread_balances() {
        let nodes = [node("full", 4_000), node("empty", 9_000)];
        assert_eq!(winner(&request(), &nodes, PlacementStrategy::Pack), "full");
        assert_eq!(
            winner(&request(), &nodes, PlacementStrategy::Spread),
            "empty"
        );
    }

    #[test]
    fn warm_slot_and_profile_locality_outweigh_a_small_ram_gap() {
        let mut nodes = [node("a", 9_000), node("b", 7_500)];
        nodes[1].warm_chrome_slots = 1;
        assert_eq!(winner(&request(), &nodes, PlacementStrategy::Spread), "b");

        let blood = PlacementRequest {
            engine: EngineKind::BloodBrowser,
            ..request()
        };
        assert_eq!(winner(&blood, &nodes, PlacementStrategy::Spread), "a");

        let local = PlacementRequest {
            profile_nodes: BTreeSet::from(["b".to_owned()]),
            ..blood
        };
        assert_eq!(winner(&local, &nodes, PlacementStrategy::Spread), "b");
    }

    #[test]
    fn each_hard_filter_rejects() {
        let base = PlacementRequest {
            render_mode: RenderMode::Headful,
            zone: Some("us".to_owned()),
            tags: vec!["gpu".to_owned()],
            vps_target: Some("n-name".to_owned()),
            ..request()
        };
        let reason = |change: fn(&mut NodeInfo)| {
            let mut candidate = node("n", 5_000);
            change(&mut candidate);
            reject_reason(&base, &candidate, &PlacementPolicy::default())
        };
        assert_eq!(reason(|_| {}), None);
        assert_eq!(reason(|n| n.name.clear()), Some(RejectReason::NotTarget));
        for health in [
            |n: &mut NodeInfo| n.health = NodeHealth::Degraded,
            |n: &mut NodeInfo| n.health = NodeHealth::Draining,
            |n: &mut NodeInfo| n.health = NodeHealth::Offline,
        ] {
            assert_eq!(reason(health), Some(RejectReason::Unhealthy));
        }
        assert_eq!(
            reason(|n| n.engines.clear()),
            Some(RejectReason::EngineUnavailable)
        );
        assert_eq!(
            reason(|n| n.supports_headful = false),
            Some(RejectReason::HeadfulUnsupported)
        );
        assert_eq!(
            reason(|n| n.zone = "usa".to_owned()),
            Some(RejectReason::WrongZone)
        );
        assert_eq!(reason(|n| n.tags.clear()), Some(RejectReason::MissingTag));
        assert_eq!(reason(|n| n.free_ram_mb = 1_500), None);
        assert_eq!(
            reason(|n| n.free_ram_mb = 1_499),
            Some(RejectReason::LowRam)
        );
        assert_eq!(
            reason(|n| n.free_ram_mb = 10_001),
            Some(RejectReason::LowRam)
        );
    }

    #[test]
    fn errors_say_why_nothing_fits() {
        let policy = PlacementPolicy::default();
        let mut sick = node("n", 5_000);
        sick.health = NodeHealth::Offline;
        let error = place(&request(), &[sick], &policy).unwrap_err();
        assert_eq!(error.code, ErrorCode::LimitExceeded);
        assert_eq!(
            error.detail.unwrap(),
            r#"[{"node_id":"n","reason":"unhealthy"}]"#
        );

        let unknown = PlacementRequest {
            vps_target: Some("nope".to_owned()),
            ..request()
        };
        let error = place(&unknown, &[node("n", 5_000)], &policy).unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);

        let headful_blood = PlacementRequest {
            engine: EngineKind::BloodBrowser,
            render_mode: RenderMode::Headful,
            ..request()
        };
        let error = place(&headful_blood, &[node("n", 5_000)], &policy).unwrap_err();
        assert_eq!(error.code, ErrorCode::UnsupportedByEngine);
    }

    #[test]
    fn auto_means_unconstrained() {
        let config = SessionConfig {
            vps_target: Some("auto".to_owned()),
            zone: Some("auto".to_owned()),
            ..SessionConfig::default()
        };
        assert_eq!(PlacementRequest::from_config(&config, 500), request());
    }
}
