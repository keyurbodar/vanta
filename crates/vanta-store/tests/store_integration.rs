use std::sync::{Arc, Barrier};
use std::thread;
use tempfile::tempdir;
use vanta_flow_core::{FLOW_SPEC_VERSION, FlowHeader, FlowParam, FlowSpec, FlowStep};
use vanta_proto::{
    ControlMode, EngineKind, ErrorCode, NodeHealth, ProfileMode, RenderMode, SessionConfig,
    SessionState, Viewport,
};
use vanta_store::{HbStore, LATEST_SCHEMA_VERSION, NodeRecord, SessionRecord};
use vanta_vault::VaultKey;

fn assert_send_sync<T: Send + Sync>() {}

fn sample_session(id: &str, node_id: &str, created_at_ms: i64) -> SessionRecord {
    SessionRecord {
        id: id.to_string(),
        engine: EngineKind::Chrome,
        render_mode: RenderMode::Headful,
        state: SessionState::Ready,
        node_id: node_id.to_string(),
        profile_name: Some("default-profile".to_string()),
        profile_mode: ProfileMode::ReadWrite,
        fencing_token: 7,
        read_only: false,
        control_mode: ControlMode::AgentActive,
        created_at_ms,
        updated_at_ms: created_at_ms + 100,
        config: SessionConfig {
            engine: EngineKind::Chrome,
            render_mode: RenderMode::Headful,
            viewport: Viewport {
                width: 1440,
                height: 900,
                device_scale_factor: 2.0,
            },
            profile: Some("default-profile".to_string()),
            profile_mode: ProfileMode::ReadWrite,
            vps_target: Some("eu-1".to_string()),
            zone: Some("eu-central".to_string()),
            proxy_url: None,
            user_agent: Some("VantaTest/1.0".to_string()),
            idle_timeout_secs: 1800,
            read_only_default: false,
            stealth: true,
        },
    }
}

fn sample_node(id: &str, zone: &str) -> NodeRecord {
    NodeRecord {
        id: id.to_string(),
        zone: zone.to_string(),
        endpoint: format!("quic://{id}.{zone}.hb.internal:4433"),
        health: NodeHealth::Healthy,
        tags: vec!["gpu".to_string(), "warm-pool".to_string()],
        engines: vec![EngineKind::Chrome, EngineKind::BloodBrowser],
        ram_total_mb: 32768,
        ram_used_mb: 4096,
        active_sessions: 3,
        last_heartbeat_ms: 1_700_000_000_000,
    }
}

fn sample_flow(name: &str) -> FlowSpec {
    FlowSpec {
        version: FLOW_SPEC_VERSION,
        name: name.to_string(),
        description: Some("Checkout search flow".to_string()),
        origin: Some("https://shop.example.com".to_string()),
        params: vec![FlowParam {
            name: "query".to_string(),
            required: true,
            default_value: None,
            description: Some("Search query".to_string()),
        }],
        steps: vec![FlowStep {
            id: "step-1".to_string(),
            method: "GET".to_string(),
            url_template: "https://shop.example.com/api/search?q={{query}}".to_string(),
            headers: vec![FlowHeader::new("accept", "application/json")],
            body_template: None,
            content_type: None,
            expected_status: Some(200),
        }],
        stripped_telemetry_count: 2,
        redacted_credential_count: 1,
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn store_is_send_and_sync_and_migrates_in_memory() {
    assert_send_sync::<HbStore>();
    let store = HbStore::open_in_memory().expect("open in-memory store");
    assert_eq!(
        store.schema_version().expect("schema version"),
        LATEST_SCHEMA_VERSION
    );
}

#[test]
fn session_crud_round_trip() {
    let store = HbStore::open_in_memory().expect("open store");
    let mut s1 = sample_session("sid-1", "node-eu-1", 1000);
    let s2 = sample_session("sid-2", "node-us-1", 2000);

    store.upsert_session(&s1).expect("upsert s1");
    store.upsert_session(&s2).expect("upsert s2");

    assert_eq!(
        store.get_session("sid-1").expect("get s1"),
        Some(s1.clone())
    );
    assert_eq!(store.get_session("missing").expect("get missing"), None);

    let listed = store.list_sessions().expect("list sessions");
    assert_eq!(listed, vec![s1.clone(), s2.clone()]);

    store
        .update_session_state("sid-1", SessionState::Active, 1500)
        .expect("update state");
    s1.state = SessionState::Active;
    s1.updated_at_ms = 1500;
    assert_eq!(
        store.get_session("sid-1").expect("get updated"),
        Some(s1.clone())
    );

    let err = store
        .update_session_state("does-not-exist", SessionState::Closed, 1600)
        .expect_err("missing session update must fail");
    assert_eq!(err.code, ErrorCode::NotFound);

    s1.control_mode = ControlMode::HumanControl;
    s1.read_only = true;
    store.upsert_session(&s1).expect("upsert modified s1");
    assert_eq!(
        store.get_session("sid-1").expect("get re-upserted"),
        Some(s1)
    );

    assert!(store.delete_session("sid-1").expect("delete s1"));
    assert!(!store.delete_session("sid-1").expect("delete s1 again"));
    assert_eq!(store.list_sessions().expect("list after delete"), vec![s2]);
}

#[test]
fn node_crud_round_trip() {
    let store = HbStore::open_in_memory().expect("open store");
    let mut n1 = sample_node("node-1", "eu-central");
    let n2 = sample_node("node-2", "us-east");

    store.upsert_node(&n1).expect("upsert n1");
    store.upsert_node(&n2).expect("upsert n2");

    assert_eq!(store.get_node("node-1").expect("get n1"), Some(n1.clone()));
    assert_eq!(store.get_node("missing").expect("get missing"), None);
    assert_eq!(
        store.list_nodes().expect("list nodes"),
        vec![n1.clone(), n2.clone()]
    );

    store
        .update_node_heartbeat("node-1", NodeHealth::Degraded, 12000, 9, 1_700_000_005_000)
        .expect("update heartbeat");
    n1.health = NodeHealth::Degraded;
    n1.ram_used_mb = 12000;
    n1.active_sessions = 9;
    n1.last_heartbeat_ms = 1_700_000_005_000;
    assert_eq!(store.get_node("node-1").expect("get updated"), Some(n1));

    let err = store
        .update_node_heartbeat("unknown", NodeHealth::Offline, 0, 0, 1)
        .expect_err("missing node heartbeat must fail");
    assert_eq!(err.code, ErrorCode::NotFound);

    assert!(store.delete_node("node-1").expect("delete n1"));
    assert!(!store.delete_node("node-1").expect("delete n1 again"));
    assert_eq!(store.list_nodes().expect("list remaining"), vec![n2]);
}

#[test]
fn flow_crud_round_trip() {
    let store = HbStore::open_in_memory().expect("open store");
    let mut f1 = sample_flow("search-products");
    let f2 = sample_flow("fetch-orders");

    store.save_flow(&f1).expect("save f1");
    store.save_flow(&f2).expect("save f2");

    assert_eq!(
        store.get_flow("search-products").expect("get f1"),
        Some(f1.clone())
    );
    assert_eq!(store.get_flow("missing").expect("get missing"), None);
    assert_eq!(
        store.list_flows().expect("list flows"),
        vec![f2.clone(), f1.clone()]
    );

    f1.description = Some("Updated description".to_string());
    store.save_flow(&f1).expect("update f1");
    assert_eq!(
        store.get_flow("search-products").expect("get updated f1"),
        Some(f1)
    );

    assert!(store.delete_flow("search-products").expect("delete f1"));
    assert!(!store.delete_flow("search-products").expect("delete again"));
    assert_eq!(store.list_flows().expect("list remaining"), vec![f2]);
}

#[test]
fn vault_secret_crud_and_wrong_key_rejection() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("vault.db");
    let store = HbStore::open(&db_path).expect("open store");

    let key = VaultKey::generate().expect("generate key");
    let wrong_key = VaultKey::generate().expect("generate wrong key");
    let secret_bytes = b"super-secret-oauth-refresh-token-987654321";

    store
        .put_vault_secret("github-oauth", secret_bytes, &key)
        .expect("put vault secret");
    store
        .put_vault_secret("aws-creds", b"aws-secret-value", &key)
        .expect("put second secret");

    assert_eq!(
        store.list_vault_names().expect("list vault names"),
        vec!["aws-creds".to_string(), "github-oauth".to_string()]
    );

    let fetched = store
        .get_vault_secret("github-oauth", &key)
        .expect("get vault secret");
    assert_eq!(fetched, secret_bytes);

    let wrong_err = store
        .get_vault_secret("github-oauth", &wrong_key)
        .expect_err("wrong key must fail");
    assert_eq!(wrong_err.code, ErrorCode::AuthFailed);

    let missing_err = store
        .get_vault_secret("nonexistent", &key)
        .expect_err("missing secret must fail");
    assert_eq!(missing_err.code, ErrorCode::NotFound);

    let raw_conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
    let raw_blob: Vec<u8> = raw_conn
        .query_row(
            "SELECT encrypted_blob FROM vault_entries WHERE name = ?1",
            ["github-oauth"],
            |row| row.get(0),
        )
        .expect("read raw vault blob");
    assert!(!contains_subslice(&raw_blob, secret_bytes));

    assert!(
        store
            .delete_vault_secret("github-oauth")
            .expect("delete vault secret")
    );
    assert!(
        !store
            .delete_vault_secret("github-oauth")
            .expect("delete again")
    );
}

#[test]
fn encrypted_profile_round_trip_wrong_key_and_ciphertext_isolation() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("profiles.db");
    let store = HbStore::open(&db_path).expect("open store");

    let key = VaultKey::generate().expect("key");
    let wrong_key = VaultKey::generate().expect("wrong key");
    let payload_v1 = b"CHROME_PROFILE_COOKIES_SECRET_TOKEN_ALPHA_123456";
    let payload_v2 = b"CHROME_PROFILE_COOKIES_SECRET_TOKEN_BETA_999999";

    let meta_v1 = store
        .put_profile_encrypted("work-profile", payload_v1, &key)
        .expect("put profile v1");
    assert_eq!(meta_v1.name, "work-profile");
    assert_eq!(meta_v1.version, 1);
    assert_eq!(meta_v1.fencing_token, 0);
    assert_eq!(meta_v1.lease_holder_sid, None);

    let dec_v1 = store
        .get_profile_decrypted("work-profile", &key)
        .expect("decrypt v1")
        .expect("profile exists");
    assert_eq!(dec_v1.meta.version, 1);
    assert_eq!(dec_v1.plaintext, payload_v1);

    let wrong_err = store
        .get_profile_decrypted("work-profile", &wrong_key)
        .expect_err("wrong key must be rejected");
    assert_eq!(wrong_err.code, ErrorCode::AuthFailed);

    let meta_v2 = store
        .put_profile_encrypted("work-profile", payload_v2, &key)
        .expect("put profile v2");
    assert_eq!(meta_v2.version, 2);

    let dec_v2 = store
        .get_profile_decrypted("work-profile", &key)
        .expect("decrypt v2")
        .expect("profile exists");
    assert_eq!(dec_v2.meta.version, 2);
    assert_eq!(dec_v2.plaintext, payload_v2);

    assert_eq!(store.list_profiles().expect("list profiles").len(), 1);

    let raw_conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
    let raw_blob: Vec<u8> = raw_conn
        .query_row(
            "SELECT encrypted_blob FROM profiles WHERE name = ?1",
            ["work-profile"],
            |row| row.get(0),
        )
        .expect("query raw blob");
    assert!(!contains_subslice(&raw_blob, payload_v1));
    assert!(!contains_subslice(&raw_blob, payload_v2));

    assert!(
        store
            .delete_profile("work-profile")
            .expect("delete profile")
    );
    assert_eq!(
        store
            .get_profile_decrypted("work-profile", &key)
            .expect("get deleted profile"),
        None
    );
}

#[test]
fn profile_rw_lease_exclusivity_release_expiry_and_monotonic_fencing() {
    let store = HbStore::open_in_memory().expect("open store");
    let key = VaultKey::generate().expect("key");

    let missing_err = store
        .acquire_profile_rw_lease("missing", "sid-a", 10_000, 5_000)
        .expect_err("missing profile cannot be leased");
    assert_eq!(missing_err.code, ErrorCode::NotFound);

    store
        .put_profile_encrypted("shared-prof", b"profile-tar-zstd", &key)
        .expect("create profile");

    let bad_ttl = store
        .acquire_profile_rw_lease("shared-prof", "sid-a", 10_000, 0)
        .expect_err("zero ttl must fail");
    assert_eq!(bad_ttl.code, ErrorCode::InvalidArgument);

    let tok1 = store
        .acquire_profile_rw_lease("shared-prof", "sid-a", 10_000, 5_000)
        .expect("sid-a acquires lease");
    assert_eq!(tok1, 1);

    let conflict = store
        .acquire_profile_rw_lease("shared-prof", "sid-b", 12_000, 5_000)
        .expect_err("sid-b must be rejected while sid-a holds active lease");
    assert_eq!(conflict.code, ErrorCode::LeaseConflict);

    let tok2 = store
        .acquire_profile_rw_lease("shared-prof", "sid-a", 12_000, 5_000)
        .expect("sid-a renews lease");
    assert_eq!(tok2, 2);

    let wrong_holder = store
        .release_profile_lease("shared-prof", "sid-b", tok2)
        .expect_err("sid-b cannot release sid-a's lease");
    assert_eq!(wrong_holder.code, ErrorCode::LeaseConflict);

    let stale_token = store
        .release_profile_lease("shared-prof", "sid-a", tok1)
        .expect_err("stale token cannot release lease");
    assert_eq!(stale_token.code, ErrorCode::LeaseConflict);

    store
        .release_profile_lease("shared-prof", "sid-a", tok2)
        .expect("sid-a releases lease");

    let tok3 = store
        .acquire_profile_rw_lease("shared-prof", "sid-b", 13_000, 5_000)
        .expect("sid-b acquires after release");
    assert_eq!(tok3, 3);

    let still_active = store
        .acquire_profile_rw_lease("shared-prof", "sid-c", 17_999, 5_000)
        .expect_err("lease still active at 17_999");
    assert_eq!(still_active.code, ErrorCode::LeaseConflict);

    let tok4 = store
        .acquire_profile_rw_lease("shared-prof", "sid-c", 18_000, 5_000)
        .expect("sid-c acquires after expiry");
    assert_eq!(tok4, 4);

    let meta = store
        .get_profile_meta("shared-prof")
        .expect("get meta")
        .expect("exists");
    assert_eq!(meta.fencing_token, 4);
    assert_eq!(meta.lease_holder_sid.as_deref(), Some("sid-c"));
    assert_eq!(meta.lease_mode, Some(ProfileMode::ReadWrite));
    assert_eq!(meta.lease_expires_at_ms, Some(23_000));
}

#[test]
fn concurrent_lease_acquisition_allows_exactly_one_winner() {
    let store = Arc::new(HbStore::open_in_memory().expect("open store"));
    let key = VaultKey::generate().expect("key");
    store
        .put_profile_encrypted("contended", b"data", &key)
        .expect("create profile");

    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);

    for idx in 0..threads {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let sid = format!("sid-{idx}");
            barrier.wait();
            store.acquire_profile_rw_lease("contended", &sid, 50_000, 10_000)
        }));
    }

    let mut winners = 0usize;
    let mut conflicts = 0usize;
    for handle in handles {
        match handle.join().expect("thread join") {
            Ok(token) => {
                assert_eq!(token, 1);
                winners += 1;
            }
            Err(err) => {
                assert_eq!(err.code, ErrorCode::LeaseConflict);
                conflicts += 1;
            }
        }
    }

    assert_eq!(winners, 1);
    assert_eq!(conflicts, threads - 1);
}

#[test]
fn wal_file_persists_all_state_across_reopen() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("nested/vanta.db");
    let key = VaultKey::generate().expect("key");

    let session = sample_session("sid-persist", "node-persist", 42_000);
    let node = sample_node("node-persist", "ap-south");
    let flow = sample_flow("login-flow");
    let profile_bytes = b"encrypted-profile-tar-zstd-payload";
    let vault_bytes = b"api-key-12345";

    {
        let store = HbStore::open(&db_path).expect("open file store");
        assert_eq!(
            store
                .journal_mode()
                .expect("journal mode")
                .to_ascii_lowercase(),
            "wal"
        );
        assert_eq!(
            store.schema_version().expect("schema version"),
            LATEST_SCHEMA_VERSION
        );

        store.upsert_session(&session).expect("upsert session");
        store.upsert_node(&node).expect("upsert node");
        store.save_flow(&flow).expect("save flow");
        store
            .put_profile_encrypted("persist-profile", profile_bytes, &key)
            .expect("put profile");
        let tok = store
            .acquire_profile_rw_lease("persist-profile", "sid-persist", 100_000, 30_000)
            .expect("acquire lease");
        assert_eq!(tok, 1);
        store
            .put_vault_secret("persist-secret", vault_bytes, &key)
            .expect("put vault secret");
    }

    let reopened = HbStore::open(&db_path).expect("reopen file store");
    assert_eq!(
        reopened
            .journal_mode()
            .expect("journal mode")
            .to_ascii_lowercase(),
        "wal"
    );
    assert_eq!(
        reopened.schema_version().expect("schema version"),
        LATEST_SCHEMA_VERSION
    );

    assert_eq!(
        reopened.get_session("sid-persist").expect("get session"),
        Some(session)
    );
    assert_eq!(
        reopened.get_node("node-persist").expect("get node"),
        Some(node)
    );
    assert_eq!(
        reopened.get_flow("login-flow").expect("get flow"),
        Some(flow)
    );

    let dec = reopened
        .get_profile_decrypted("persist-profile", &key)
        .expect("decrypt profile")
        .expect("profile exists");
    assert_eq!(dec.plaintext, profile_bytes);
    assert_eq!(dec.meta.fencing_token, 1);
    assert_eq!(dec.meta.lease_holder_sid.as_deref(), Some("sid-persist"));

    let conflict = reopened
        .acquire_profile_rw_lease("persist-profile", "sid-other", 110_000, 30_000)
        .expect_err("lease must persist across reopen");
    assert_eq!(conflict.code, ErrorCode::LeaseConflict);

    let tok2 = reopened
        .acquire_profile_rw_lease("persist-profile", "sid-other", 130_000, 30_000)
        .expect("lease takeover after expiry");
    assert_eq!(tok2, 2);

    assert_eq!(
        reopened
            .get_vault_secret("persist-secret", &key)
            .expect("get vault secret"),
        vault_bytes
    );
}

#[test]
fn stale_writer_is_fenced_out() {
    let store = HbStore::open_in_memory().expect("open store");
    let key = VaultKey::generate().expect("key");
    store
        .put_profile_encrypted_at("work", b"v1", &key, 1_000)
        .expect("create profile");

    let tok_a = store
        .acquire_profile_rw_lease("work", "sid-a", 10_000, 5_000)
        .expect("a leases");
    let meta = store
        .put_profile_encrypted_fenced_at("work", "sid-a", tok_a, b"from-a", &key, 11_000)
        .expect("the lease holder writes");
    assert_eq!((meta.version, meta.fencing_token), (2, tok_a));
    assert_eq!(meta.lease_holder_sid.as_deref(), Some("sid-a"));

    let assert_fenced = |sid: &str, token: u64, now_ms: i64| {
        let err = store
            .put_profile_encrypted_fenced_at("work", sid, token, b"stale", &key, now_ms)
            .expect_err("stale write must be rejected");
        assert_eq!(err.code, ErrorCode::LeaseConflict, "{sid} {token} {now_ms}");
    };

    assert_fenced("sid-a", tok_a, 15_000);

    let tok_b = store
        .acquire_profile_rw_lease("work", "sid-b", 15_000, 5_000)
        .expect("b takes over");
    store
        .put_profile_encrypted_fenced_at("work", "sid-b", tok_b, b"from-b", &key, 15_500)
        .expect("b writes");
    assert_fenced("sid-a", tok_a, 16_000);
    assert_fenced("sid-a", tok_b, 16_000);
    assert_fenced("sid-b", tok_a, 16_000);
    assert_fenced("sid-b", tok_b + 1, 16_000);

    store
        .release_profile_lease("work", "sid-b", tok_b)
        .expect("b releases");
    assert_fenced("sid-b", tok_b, 16_000);

    let stored = store
        .get_profile_decrypted("work", &key)
        .expect("get profile")
        .expect("profile exists");
    assert_eq!(stored.plaintext, b"from-b");
    assert_eq!(stored.meta.version, 3);

    let tok_c = store
        .acquire_profile_rw_lease("work", "sid-c", 17_000, 5_000)
        .expect("c leases");
    store.delete_profile("work").expect("delete");
    assert_fenced("sid-c", tok_c, 17_500);
    assert_eq!(store.get_profile_meta("work").expect("get meta"), None);

    let missing = store
        .put_profile_encrypted_fenced_at("never", "sid-a", 1, b"x", &key, 1_000)
        .expect_err("unknown profile");
    assert_eq!(missing.code, ErrorCode::NotFound);
}

#[test]
fn fenced_write_uses_the_wall_clock() {
    let store = HbStore::open_in_memory().expect("open store");
    let key = VaultKey::generate().expect("key");
    store
        .put_profile_encrypted("work", b"v1", &key)
        .expect("create profile");

    let old = store
        .acquire_profile_rw_lease("work", "sid-a", 1_000, 1_000)
        .expect("lease");
    let err = store
        .put_profile_encrypted_fenced("work", "sid-a", old, b"stale", &key)
        .expect_err("expired lease");
    assert_eq!(err.code, ErrorCode::LeaseConflict);

    let current = store
        .acquire_profile_rw_lease("work", "sid-a", 1_000, i64::MAX - 1_000)
        .expect("lease");
    store
        .put_profile_encrypted_fenced("work", "sid-a", current, b"v2", &key)
        .expect("current lease writes");
}

#[test]
fn fencing_token_stays_monotonic_across_delete_and_reopen() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("hb.db");
    let key = VaultKey::generate().expect("key");

    {
        let store = HbStore::open(&db_path).expect("open store");
        store
            .put_profile_encrypted("work", b"v1", &key)
            .expect("create profile");
        for (sid, expected) in [("sid-1", 1), ("sid-2", 2)] {
            let token = store
                .acquire_profile_rw_lease("work", sid, 10_000, 5_000)
                .expect("lease");
            assert_eq!(token, expected);
            store
                .release_profile_lease("work", sid, token)
                .expect("release");
        }
        assert!(store.delete_profile("work").expect("delete"));
    }

    let store = HbStore::open(&db_path).expect("reopen store");
    let recreated = store
        .put_profile_encrypted("work", b"new", &key)
        .expect("recreate profile");
    assert_eq!(recreated.fencing_token, 2);
    let token = store
        .acquire_profile_rw_lease("work", "sid-3", 10_000, 5_000)
        .expect("lease");
    assert_eq!(token, 3);
}

#[test]
fn upgrading_an_older_database_keeps_tokens_granted_before_the_watermark_table() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("hb.db");
    let key = VaultKey::generate().expect("key");
    {
        let store = HbStore::open(&db_path).expect("open store");
        store
            .put_profile_encrypted("work", b"v1", &key)
            .expect("create profile");
        store
            .acquire_profile_rw_lease("work", "sid-1", 10_000, 5_000)
            .expect("lease");
    }
    rusqlite::Connection::open(&db_path)
        .expect("open raw database")
        .execute_batch("DROP TABLE profile_token_watermarks;")
        .expect("restore the older schema");

    let store = HbStore::open(&db_path).expect("upgrade store");
    store.delete_profile("work").expect("delete");
    store
        .put_profile_encrypted("work", b"new", &key)
        .expect("recreate profile");
    let token = store
        .acquire_profile_rw_lease("work", "sid-2", 20_000, 5_000)
        .expect("lease");
    assert_eq!(token, 2);
}

#[cfg(unix)]
#[test]
fn database_files_are_owner_only() {
    use std::fs::{Permissions, metadata, set_permissions};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("hb.db");
    let files = ["hb.db", "hb.db-wal", "hb.db-shm"].map(|name| dir.path().join(name));
    let assert_owner_only = || {
        for file in &files {
            let mode = metadata(file).expect("database file").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", file.display());
        }
    };

    let _first = HbStore::open(&db_path).expect("open store");
    assert_owner_only();

    for file in &files {
        set_permissions(file, Permissions::from_mode(0o644)).expect("loosen");
    }
    let _second = HbStore::open(&db_path).expect("reopen store");
    assert_owner_only();
}
