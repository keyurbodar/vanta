use proptest::prelude::*;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use vanta_policy::{
    AddressClass, EgressConfig, EgressPolicy, EgressTarget, NetworkEgressPolicy, classify_ip,
};
use vanta_proto::ErrorCode;

fn list(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn policy(config: EgressConfig) -> EgressPolicy {
    EgressPolicy::new(&config).unwrap()
}

fn allowing(rules: &[&str]) -> EgressConfig {
    EgressConfig {
        allow: Some(list(rules)),
        ..Default::default()
    }
}

fn url_refusal(policy: &EgressPolicy, url: &str) -> Option<ErrorCode> {
    policy.check_url(url).err().map(|e| e.code)
}

fn ip_refusal(policy: &EgressPolicy, host: &str, ip: &str) -> Option<ErrorCode> {
    policy
        .check_resolved_ip(host, ip.parse().unwrap())
        .err()
        .map(|e| e.code)
}

#[test]
fn special_ranges_start_and_end_where_the_rfcs_say() {
    for ip in [
        "0.0.0.0",
        "0.255.255.255",
        "10.0.0.0",
        "10.255.255.255",
        "100.64.0.0",
        "100.127.255.255",
        "127.0.0.0",
        "127.255.255.255",
        "169.254.0.0",
        "169.254.255.255",
        "172.16.0.0",
        "172.31.255.255",
        "192.0.0.0",
        "192.0.0.255",
        "192.0.2.1",
        "192.88.99.1",
        "192.168.0.0",
        "192.168.255.255",
        "198.18.0.0",
        "198.19.255.255",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "240.0.0.1",
        "255.255.255.255",
        "::",
        "::1",
        "::7f00:1",
        "::8.8.8.8",
        "::ffff:0:127.0.0.1",
        "64:ff9b::10.0.0.1",
        "64:ff9b:1::1",
        "100::1",
        "2001::1",
        "2001:2::1",
        "2001:20::1",
        "2001:db8::1",
        "2002:7f00:1::1",
        "2002:808:808::1",
        "3fff::1",
        "5f00::1",
        "fc00::",
        "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "fe80::",
        "febf:ffff::1",
        "fec0::1",
        "ff02::1",
    ] {
        assert_ne!(
            classify_ip(ip.parse().unwrap()),
            AddressClass::Global,
            "{ip}"
        );
    }
    for ip in [
        "1.1.1.1",
        "9.255.255.255",
        "11.0.0.0",
        "100.63.255.255",
        "100.128.0.0",
        "126.255.255.255",
        "128.0.0.0",
        "169.253.255.255",
        "169.255.0.0",
        "172.15.255.255",
        "172.32.0.0",
        "192.0.1.1",
        "192.167.255.255",
        "192.169.0.0",
        "198.17.255.255",
        "198.20.0.0",
        "223.255.255.255",
        "168.63.129.17",
        "::ffff:8.8.8.8",
        "64:ff9b::8.8.8.8",
        "2001:200::1",
        "2001:4860:4860::8888",
        "2606:4700::1111",
        "2a00:1450::1",
    ] {
        assert_eq!(
            classify_ip(ip.parse().unwrap()),
            AddressClass::Global,
            "{ip}"
        );
    }
}

#[test]
fn metadata_services_are_recognized_however_they_are_written() {
    for ip in [
        "169.254.169.254",
        "169.254.170.2",
        "100.100.100.200",
        "168.63.129.16",
        "::ffff:169.254.169.254",
        "64:ff9b::169.254.169.254",
        "fd00:ec2::254",
        "fd20:ce::254",
    ] {
        assert_eq!(
            classify_ip(ip.parse().unwrap()),
            AddressClass::Metadata,
            "{ip}"
        );
    }
}

#[test]
fn default_policy_refuses_private_destinations_in_every_url_spelling() {
    let policy = EgressPolicy::default();
    for url in [
        "http://127.0.0.1/",
        "http://127.1/",
        "http://2130706433/",
        "http://0x7f000001/",
        "http://0X7F.1/",
        "http://0177.0.0.1/",
        "http://127.0.0.1./",
        "http://0/",
        "http://0x/",
        "http://user:pass@10.0.0.1/",
        "http://example.com@10.0.0.1/",
        "http://example.com:80@10.0.0.1/",
        "http://10.0.0.1\\@example.com/",
        "http://10.0.0.1#@example.com/",
        "http://10.0.0.1?@example.com/",
        "https://[::1]/",
        "http://[::ffff:127.0.0.1]/",
        "http://[::ffff:7f00:1]/",
        "http://[fd00::1]:8080/",
        "http://[fe80::1]/",
        "http://169.254.169.254/latest/meta-data/",
        "http://[fd00:ec2::254]/",
        "http://localhost:3000/",
        "http://LOCALHOST./",
        "http://app.localhost/",
        "http://metadata.google.internal/",
        "http://METADATA.google.internal./computeMetadata/v1/",
        "http://redis:6379/",
        "http://printer.local/",
        "ws://192.168.1.1/",
        "HTTP:\\\\10.0.0.1\\",
    ] {
        assert_eq!(
            url_refusal(&policy, url),
            Some(ErrorCode::SsrfBlocked),
            "{url}"
        );
    }
}

#[test]
fn urls_a_browser_might_read_differently_are_refused() {
    let policy = EgressPolicy::default();
    for url in [
        "",
        "example.com",
        "http:example.com",
        "http:/example.com",
        "http://",
        "http:///10.0.0.1/",
        "http://exa mple.com/",
        "http://a..b/",
        "http://.com/",
        "http://1.2.3.4.5/",
        "http://256.1.1.1/",
        "http://08.1.1.1/",
        "http://4294967296/",
        "http://+1.1.1.1/",
        "http://%31%32%37.0.0.1/",
        "http://127。0。0。1/",
        "http://１２７.0.0.1/",
        "http://10.0.0\t.1/",
        "http://10.0.0.1\n/",
        " http://example.com/",
        "http://[::1/",
        "http://[::1]evil.com/",
        "http://[fe80::1%25eth0]/",
        "http://example.com:99999/",
        "http://example.com:+80/",
    ] {
        assert_eq!(
            url_refusal(&policy, url),
            Some(ErrorCode::InvalidArgument),
            "{url:?}"
        );
    }
    for url in [
        "file:///etc/passwd",
        "data:text/html,x",
        "javascript:alert(1)",
        "chrome://settings",
        "ftp://example.com/",
        "about:config",
        "view-source:http://example.com/",
    ] {
        assert_eq!(
            url_refusal(&policy, url),
            Some(ErrorCode::PolicyDenied),
            "{url}"
        );
    }
}

#[test]
fn public_urls_yield_their_destination() {
    let policy = EgressPolicy::default();
    let name = |host: &str, port| EgressTarget::Name {
        host: host.into(),
        port,
    };
    for (url, target) in [
        ("about:blank", EgressTarget::Blank),
        ("https://Example.com/a?b#c", name("example.com", 443)),
        ("ws://example.com:8080", name("example.com", 8080)),
        ("http://example.com.:/", name("example.com", 80)),
        ("https://a.com/?u=http://10.0.0.1/", name("a.com", 443)),
        (
            "http://8.8.8.8/",
            EgressTarget::Address {
                ip: Ipv4Addr::new(8, 8, 8, 8).into(),
                port: 80,
            },
        ),
    ] {
        assert_eq!(policy.check_url(url).unwrap(), target, "{url}");
    }
}

#[test]
fn errors_do_not_repeat_url_credentials() {
    let policy = EgressPolicy::default();
    for url in ["http://user:hunter2@10.0.0.1/", "http://user:hunter2@a..b/"] {
        let error = policy.check_url(url).unwrap_err();
        assert!(!format!("{error:?}").contains("hunter2"));
    }
}

#[test]
fn one_private_answer_refuses_the_whole_resolution() {
    let policy = EgressPolicy::default();
    let check = |host: &str, ips: &[&str]| {
        let ips: Vec<IpAddr> = ips.iter().map(|ip| ip.parse().unwrap()).collect();
        policy.check_resolved_ips(host, &ips).map_err(|e| e.code)
    };
    assert_eq!(
        check("example.com", &["93.184.216.34", "2606:4700::1111"])
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        check("example.com", &["93.184.216.34", "127.0.0.1"]),
        Err(ErrorCode::SsrfBlocked)
    );
    assert_eq!(
        check("localhost", &["93.184.216.34"]),
        Err(ErrorCode::SsrfBlocked)
    );
    assert_eq!(check("example.com", &[]), Err(ErrorCode::NotFound));

    assert_eq!(
        check("example.com", &["::ffff:8.8.8.8"]),
        Ok(vec![Ipv4Addr::new(8, 8, 8, 8).into()])
    );
}

#[test]
fn private_networks_open_only_by_their_own_switch() {
    let everything = policy(allowing(&["*", "0.0.0.0/0", "::/0", "10.0.0.0/8"]));
    assert_eq!(
        url_refusal(&everything, "http://10.0.0.1/"),
        Some(ErrorCode::SsrfBlocked)
    );

    let lan = policy(EgressConfig {
        allow_private_networks: true,
        ..Default::default()
    });
    for url in [
        "http://10.0.0.1/",
        "http://localhost:3000/",
        "http://[::1]/",
        "http://redis/",
    ] {
        assert_eq!(url_refusal(&lan, url), None, "{url}");
    }
    for url in [
        "http://169.254.169.254/",
        "http://169.254.1.1/",
        "http://[fe80::1]/",
        "http://[64:ff9b::a9fe:a9fe]/",
        "http://[2002:a9fe:a9fe::1]/",
        "http://[::169.254.169.254]/",
        "http://metadata.google.internal/",
        "http://[fd00:ec2::254]/",
        "http://0.0.0.0/",
    ] {
        assert_eq!(
            url_refusal(&lan, url),
            Some(ErrorCode::SsrfBlocked),
            "{url}"
        );
    }

    let cloud = policy(EgressConfig {
        allow_metadata: true,
        ..Default::default()
    });
    assert_eq!(url_refusal(&cloud, "http://169.254.169.254/"), None);
    assert_eq!(
        url_refusal(&cloud, "http://10.0.0.1/"),
        Some(ErrorCode::SsrfBlocked)
    );
}

#[test]
fn allow_and_block_rules() {
    let rules = policy(EgressConfig {
        block: list(&["bad.example.com", "1.1.1.9", "93.184.0.0/16"]),
        ..allowing(&["*.example.com", "exact.test.org", "1.1.1.0/24"])
    });
    for url in [
        "https://example.com/",
        "https://a.b.example.com/",
        "https://EXACT.test.org./",
        "http://1.1.1.1/",
    ] {
        assert_eq!(url_refusal(&rules, url), None, "{url}");
    }
    for url in [
        "https://bad.example.com/",
        "http://1.1.1.9/",
        "http://8.8.8.8/",
        "http://93.184.216.34/",
    ] {
        assert_eq!(
            url_refusal(&rules, url),
            Some(ErrorCode::PolicyDenied),
            "{url}"
        );
    }

    for host in [
        "notexample.com",
        "sub.exact.test.org",
        "example.com.evil.net",
    ] {
        assert_eq!(url_refusal(&rules, &format!("http://{host}/")), None);
        assert_eq!(
            ip_refusal(&rules, host, "8.8.8.8"),
            Some(ErrorCode::PolicyDenied)
        );
        assert_eq!(ip_refusal(&rules, host, "1.1.1.1"), None);
    }
    assert_eq!(
        ip_refusal(&rules, "example.com", "93.184.216.34"),
        Some(ErrorCode::PolicyDenied)
    );

    let names_only = policy(allowing(&["example.com"]));
    assert_eq!(
        url_refusal(&names_only, "https://other.com/"),
        Some(ErrorCode::PolicyDenied)
    );
    let block_all = policy(EgressConfig {
        block: list(&["*"]),
        ..Default::default()
    });
    assert_eq!(
        url_refusal(&block_all, "http://8.8.8.8/"),
        Some(ErrorCode::PolicyDenied)
    );
}

#[test]
fn blocked_ipv4_ranges_cover_ipv6_spellings() {
    let policy = policy(EgressConfig {
        block: list(&["8.8.8.0/24"]),
        ..Default::default()
    });
    for host in ["8.8.8.8", "[::ffff:8.8.8.8]", "[64:ff9b::8.8.8.8]"] {
        assert_eq!(
            url_refusal(&policy, &format!("http://{host}/")),
            Some(ErrorCode::PolicyDenied)
        );
    }
}

#[test]
fn malformed_rules_are_refused() {
    for rule in [
        "",
        "ex*mple.com",
        "*.",
        "**",
        "*.1.1.1.1",
        "example.com:80",
        "http://example.com",
        "10.0.0.1/8",
        "10.0.0.0/33",
        "::ffff:10.0.0.0/104",
        "a b",
        "user@example.com",
    ] {
        let config = EgressConfig {
            block: list(&[rule]),
            ..Default::default()
        };
        assert!(EgressPolicy::new(&config).is_err(), "{rule}");
    }
    assert!(EgressPolicy::new(&allowing(&[])).is_err());
}

#[test]
fn settings_decode_with_safe_defaults_and_refuse_typos() {
    let config: EgressConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(config, EgressConfig::default());
    assert!(!config.allow_private_networks && !config.allow_metadata);
    assert!(serde_json::from_str::<EgressConfig>(r#"{"blocked":["evil.com"]}"#).is_err());
}

#[test]
fn network_policy_body_matches_kernel_images() {
    let filtered = policy(allowing(&["example.com"])).network_policy();
    assert_eq!(
        serde_json::to_string(&filtered).unwrap(),
        r#"{"filtered":true}"#
    );
    assert!(!EgressPolicy::default().network_policy().filtered);
    assert!(serde_json::from_str::<NetworkEgressPolicy>("{}").is_err());
    assert!(serde_json::from_str::<NetworkEgressPolicy>(r#"{"filtered":true,"x":1}"#).is_err());
}

#[test]
fn a_damaged_network_policy_restores_as_filtered() {
    assert!(!NetworkEgressPolicy::restore(None).filtered);
    assert!(!NetworkEgressPolicy::restore(Some(r#"{"filtered":false}"#)).filtered);
    for text in [
        r#"{"filtered":true}"#,
        "",
        "{",
        "{}",
        r#"{"filtered":"no"}"#,
    ] {
        assert!(NetworkEgressPolicy::restore(Some(text)).filtered, "{text}");
    }
}

#[test]
fn a_filtered_session_cannot_give_a_context_its_own_proxy() {
    let filtered = NetworkEgressPolicy { filtered: true };
    let open = NetworkEgressPolicy { filtered: false };
    let create = "Target.createBrowserContext";
    let send = "Target.sendMessageToTarget";
    let wrap = |method: &str, params: &str| {
        let inner = format!(r#"{{"id":1,"method":"{method}","params":{params}}}"#);
        serde_json::json!({ "sessionId": "s", "message": inner }).to_string()
    };
    for params in [
        r#"{"proxyServer":"http://p:1"}"#,
        r#"{"proxyServer":""}"#,
        r#"{"proxyBypassList":null}"#,
        r#"{"\u0070roxyServer":"x"}"#,
        "[]",
    ] {
        let once = wrap(create, params);
        let twice = wrap(send, &once);
        for (method, params) in [(create, params), (send, &once), (send, &twice)] {
            let refused = filtered.check_cdp_command(method, Some(params));
            assert_eq!(refused.unwrap_err().code, ErrorCode::PolicyDenied);
            assert!(open.check_cdp_command(method, Some(params)).is_ok());
        }
        assert!(
            filtered
                .check_cdp_command("Page.navigate", Some(params))
                .is_ok()
        );
    }
    assert!(filtered.check_cdp_command(create, Some("{")).is_err());
    assert!(filtered.check_cdp_command(send, None).is_err());
    for params in [None, Some("null"), Some(r#"{"disposeOnDetach":true}"#)] {
        assert!(filtered.check_cdp_command(create, params).is_ok());
    }
    let harmless = wrap("Page.reload", "{}");
    assert!(filtered.check_cdp_command(send, Some(&harmless)).is_ok());
}

fn in_v4(base: [u8; 4], prefix: u32) -> impl Strategy<Value = Ipv4Addr> {
    let base = u32::from_be_bytes(base);
    any::<u32>().prop_map(move |bits| Ipv4Addr::from_bits(base | (bits & (u32::MAX >> prefix))))
}

fn private_v4() -> impl Strategy<Value = Ipv4Addr> {
    prop_oneof![
        in_v4([10, 0, 0, 0], 8),
        in_v4([100, 64, 0, 0], 10),
        in_v4([127, 0, 0, 0], 8),
        in_v4([169, 254, 0, 0], 16),
        in_v4([172, 16, 0, 0], 12),
        in_v4([192, 168, 0, 0], 16),
        Just(Ipv4Addr::new(169, 254, 169, 254)),
        Just(Ipv4Addr::new(100, 100, 100, 200)),
        Just(Ipv4Addr::new(168, 63, 129, 16)),
    ]
}

fn private_v6() -> impl Strategy<Value = Ipv6Addr> {
    let within = |base: u128, prefix: u32| {
        any::<u128>()
            .prop_map(move |bits| Ipv6Addr::from_bits(base | (bits & (u128::MAX >> prefix))))
    };
    prop_oneof![
        Just(Ipv6Addr::LOCALHOST),
        Just(Ipv6Addr::UNSPECIFIED),
        Just("fd00:ec2::254".parse().unwrap()),
        within(0xfc00 << 112, 7),
        within(0xfe80 << 112, 10),
        within(0xfec0 << 112, 10),
        within(0xff00 << 112, 8),
        within(0x2002 << 112, 16),
    ]
}

fn guarded_policies() -> [EgressPolicy; 2] {
    [
        EgressPolicy::default(),
        policy(allowing(&["*", "0.0.0.0/0", "::/0"])),
    ]
}

fn v4_spellings(ip: Ipv4Addr) -> Vec<String> {
    let bits = ip.to_bits();
    let [a, b, c, d] = ip.octets();
    let (high, low) = (bits >> 16, bits & 0xffff);
    vec![
        ip.to_string(),
        format!("{ip}."),
        bits.to_string(),
        format!("0x{bits:x}"),
        format!("0{bits:o}"),
        format!("{a}.{}", bits & 0xff_ffff),
        format!("{a}.{b}.{low}"),
        format!("0x{a:X}.0{b:o}.{c}.0x{d:x}"),
        format!("[::ffff:{ip}]"),
        format!("[::{ip}]"),
        format!("[64:ff9b::{high:x}:{low:x}]"),
        format!("[2002:{high:x}:{low:x}::1]"),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 4096, failure_persistence: None, ..Default::default() })]

    #[test]
    fn private_ipv4_is_blocked_in_every_spelling(ip in private_v4()) {
        for policy in guarded_policies() {
            for host in v4_spellings(ip) {
                let url = format!("http://user@{host}:8080/x");
                prop_assert_eq!(url_refusal(&policy, &url), Some(ErrorCode::SsrfBlocked), "{}", url);
            }
            for ip in [IpAddr::V4(ip), ip.to_ipv6_mapped().into(), ip.to_ipv6_compatible().into()] {
                let refusal = policy.check_resolved_ip("example.com", ip).unwrap_err();
                prop_assert_eq!(refusal.code, ErrorCode::SsrfBlocked);
            }
        }
    }

    #[test]
    fn private_ipv6_is_blocked(ip in private_v6()) {
        for policy in guarded_policies() {
            let url = format!("https://[{ip}]/");
            prop_assert_eq!(url_refusal(&policy, &url), Some(ErrorCode::SsrfBlocked), "{}", url);
            let refusal = policy.check_resolved_ip("example.com", ip.into()).unwrap_err();
            prop_assert_eq!(refusal.code, ErrorCode::SsrfBlocked);
        }
    }

    #[test]
    fn addresses_std_calls_private_are_never_global(v4 in any::<Ipv4Addr>(), v6 in any::<Ipv6Addr>()) {
        let special_v4 = v4.is_private() || v4.is_loopback() || v4.is_link_local()
            || v4.is_multicast() || v4.is_broadcast() || v4.is_documentation() || v4.is_unspecified();
        prop_assert!(!special_v4 || classify_ip(v4.into()) != AddressClass::Global);
        let special_v6 = v6.is_loopback() || v6.is_unspecified() || v6.is_multicast()
            || v6.is_unique_local() || v6.is_unicast_link_local();
        prop_assert!(!special_v6 || classify_ip(v6.into()) != AddressClass::Global);
    }

    #[test]
    fn any_text_is_checked_without_panicking(text in ".*", host in "[0-9a-fxX.:\\[\\]@%\\\\/-]{0,40}") {
        let policy = EgressPolicy::default();
        let _ = policy.check_url(&text);

        if let Ok(EgressTarget::Address { ip, .. }) = policy.check_url(&format!("http://{host}")) {
            prop_assert_eq!(classify_ip(ip), AddressClass::Global);
        }
    }
}
