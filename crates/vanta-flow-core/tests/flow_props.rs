use proptest::prelude::*;
use std::collections::BTreeMap;
use url::Url;
use vanta_flow_core::{
    FlowHeader, FlowStep, HarCaptureEntry, HeaderClass, TypedInput, build_flow_from_capture,
    classify_header, is_credential_header, is_secret_query_param, render_step,
};
use vanta_proto::ErrorCode;

fn random_secret_value() -> impl Strategy<Value = String> {
    "[A-Za-z0-9_-]{12,32}".prop_map(|s| format!("SECRETVAL_{s}"))
}

fn secret_header_name_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("Authorization".to_string()),
        Just("authorization".to_string()),
        Just("AUTHORIZATION".to_string()),
        Just("Proxy-Authorization".to_string()),
        Just("Cookie".to_string()),
        Just("cookie".to_string()),
        Just("Set-Cookie".to_string()),
        Just("X-CSRF-Token".to_string()),
        Just("x-csrf-token".to_string()),
        Just("X-XSRF-Token".to_string()),
        "[A-Za-z]{1,6}".prop_map(|p| format!("X-{p}-Token")),
        "[A-Za-z]{1,6}".prop_map(|p| format!("X-{p}-Csrf")),
        "[A-Za-z]{1,6}".prop_map(|p| format!("X-{p}-Api-Key")),
        "[A-Za-z]{1,6}".prop_map(|p| format!("X-{p}-ApiKey")),
        "[A-Za-z]{1,6}".prop_map(|p| format!("X-{p}-Secret")),
    ]
}

fn secret_query_key_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("token".to_string()),
        Just("access_token".to_string()),
        Just("refresh_token".to_string()),
        Just("csrf".to_string()),
        Just("csrf_token".to_string()),
        Just("api_key".to_string()),
        Just("apikey".to_string()),
        Just("api-key".to_string()),
        Just("secret".to_string()),
        Just("client_secret".to_string()),
        Just("password".to_string()),
        Just("auth".to_string()),
        Just("session_id".to_string()),
        "[a-z]{1,5}".prop_map(|p| format!("{p}_token")),
        "[a-z]{1,5}".prop_map(|p| format!("{p}_secret")),
        "[a-z]{1,5}".prop_map(|p| format!("{p}_apikey")),
    ]
}

fn telemetry_segment_strategy() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("collect"),
        Just("track"),
        Just("beacon"),
        Just("analytics"),
        Just("pixel"),
        Just("telemetry"),
        Just("metrics"),
        Just("rum"),
        Just("sentry"),
    ]
}

proptest! {
    #[test]
    fn no_credential_header_or_secret_query_param_or_userinfo_ever_survives(
        secret_hdr_name in secret_header_name_strategy(),
        secret_hdr_val in random_secret_value(),
        secret_q_key in secret_query_key_strategy(),
        secret_q_val in random_secret_value(),
        user in "[a-z]{4,10}",
        pass in random_secret_value(),
        safe_q_val in "[a-z]{4,12}",
    ) {
        let entry = HarCaptureEntry {
            method: "POST".into(),
            url: format!(
                "https://{user}:{pass}@api.example.com/v1/items?q={safe_q_val}&{secret_q_key}={secret_q_val}"
            ),
            headers: vec![
                FlowHeader::new("Authorization", format!("Bearer {secret_hdr_val}")),
                FlowHeader::new("Cookie", format!("sid={secret_hdr_val}")),
                FlowHeader::new("X-CSRF-Token", secret_hdr_val.clone()),
                FlowHeader::new(secret_hdr_name.clone(), secret_hdr_val.clone()),
                FlowHeader::new("Accept", "application/json"),
                FlowHeader::new("Content-Type", "application/json"),
            ],
            body: Some(format!(r#"{{"q":"{safe_q_val}"}}"#)),
            status: Some(200),
            resource_type: Some("fetch".into()),
            timestamp_ms: Some(12345),
        };

        let spec = build_flow_from_capture("prop_flow", &[entry], &[])
            .expect("build_flow_from_capture succeeds");

        prop_assert_eq!(spec.steps.len(), 1);
        let step = &spec.steps[0];

        for h in &step.headers {
            prop_assert!(
                !is_credential_header(&h.name),
                "credential header survived: {}",
                h.name
            );
            prop_assert_eq!(classify_header(&h.name), HeaderClass::Kept);
        }

        let parsed = Url::parse(&step.url_template).expect("saved url_template is valid URL");
        prop_assert!(parsed.username().is_empty(), "userinfo username survived");
        prop_assert!(parsed.password().is_none(), "userinfo password survived");
        for (k, _) in parsed.query_pairs() {
            prop_assert!(
                !is_secret_query_param(&k),
                "secret query param survived: {k}"
            );
        }

        let serialized = serde_json::to_string(&spec).expect("serialize FlowSpec");
        prop_assert!(!serialized.contains(&secret_hdr_val));
        prop_assert!(!serialized.contains(&secret_q_val));
        prop_assert!(!serialized.contains(&pass));

        let roundtrip: vanta_flow_core::FlowSpec =
            serde_json::from_str(&serialized).expect("deserialize FlowSpec");
        prop_assert_eq!(roundtrip, spec);
    }

    #[test]
    fn telemetry_endpoints_are_always_stripped(
        seg in telemetry_segment_strategy(),
        prefix in prop::option::of("[a-z]{2,6}"),
        ext in prop::option::of(prop_oneof![Just(".gif"), Just(".png"), Just(".js")]),
    ) {
        let url = match (prefix, ext) {
            (Some(p), Some(e)) => format!("https://app.example.com/{p}/{seg}{e}?v=1"),
            (Some(p), None) => format!("https://app.example.com/{p}/{seg}?v=1"),
            (None, Some(e)) => format!("https://app.example.com/{seg}{e}?v=1"),
            (None, None) => format!("https://app.example.com/{seg}?v=1"),
        };
        let entry = HarCaptureEntry {
            method: "POST".into(),
            url,
            headers: vec![FlowHeader::new("Content-Type", "application/json")],
            body: Some("{}".into()),
            status: Some(204),
            resource_type: Some("beacon".into()),
            timestamp_ms: None,
        };
        let spec = build_flow_from_capture("telemetry_test", &[entry], &[])
            .expect("build_flow_from_capture succeeds");
        prop_assert!(spec.steps.is_empty());
        prop_assert_eq!(spec.stripped_telemetry_count, 1);
    }

    #[test]
    fn publishable_algolia_key_always_survives_any_casing(
        key_val in "[a-f0-9]{16,32}",
    ) {
        let entry = HarCaptureEntry {
            method: "POST".into(),
            url: "https://search.example.com/1/indexes/docs/query".into(),
            headers: vec![
                FlowHeader::new("X-Algolia-API-Key", key_val.clone()),
                FlowHeader::new("X-Secret-Api-Key", "must_be_redacted"),
            ],
            body: Some(r#"{"query":"rust"}"#.into()),
            status: Some(200),
            resource_type: Some("fetch".into()),
            timestamp_ms: None,
        };
        let spec = build_flow_from_capture("algolia_flow", &[entry], &[])
            .expect("build_flow_from_capture succeeds");
        prop_assert_eq!(spec.steps.len(), 1);
        let headers = &spec.steps[0].headers;
        prop_assert!(headers.iter().any(|h| h.name.eq_ignore_ascii_case("x-algolia-api-key") && h.value == key_val));
        prop_assert!(!headers.iter().any(|h| h.name.eq_ignore_ascii_case("x-secret-api-key")));
    }

    #[test]
    fn short_inputs_under_3_chars_are_never_templated(
        short_val in "[a-z0-9]{1,2}",
    ) {
        let entry = HarCaptureEntry {
            method: "GET".into(),
            url: format!("https://api.example.com/items/{short_val}?q={short_val}"),
            headers: vec![FlowHeader::new("X-Tag", short_val.clone())],
            body: Some(short_val.clone()),
            status: Some(200),
            resource_type: Some("xhr".into()),
            timestamp_ms: None,
        };
        let inputs = vec![TypedInput::new("short", short_val)];
        let spec = build_flow_from_capture("short_input_flow", &[entry], &inputs)
            .expect("build_flow_from_capture succeeds");
        prop_assert!(spec.params.is_empty());
        prop_assert!(!spec.steps[0].url_template.contains("{{"));
    }

    #[test]
    fn crlf_and_nul_in_header_params_are_always_rejected(
        prefix in "[A-Za-z0-9 _-]{0,16}",
        bad_seq in prop_oneof![Just("\r\n"), Just("\n"), Just("\r"), Just("\0")],
        suffix in "[A-Za-z0-9: _-]{0,16}",
    ) {
        let step = FlowStep {
            id: "step_1".into(),
            method: "GET".into(),
            url_template: "https://api.example.com/items?q={{val}}".into(),
            headers: vec![FlowHeader::new("X-Custom-Header", "{{val}}")],
            body_template: None,
            content_type: None,
            expected_status: Some(200),
        };
        let mut params = BTreeMap::new();
        params.insert("val".into(), format!("{prefix}{bad_seq}{suffix}"));
        let err = render_step(&step, &params).expect_err("CRLF/NUL must be rejected");
        prop_assert_eq!(err.code, ErrorCode::InvalidArgument);
    }

    #[test]
    fn url_slots_are_percent_encoded_and_body_slots_are_raw(
        raw_val in "[A-Za-z0-9 &=/+?%#]{3,24}",
    ) {
        let step = FlowStep {
            id: "step_1".into(),
            method: "POST".into(),
            url_template: "https://api.example.com/search?q={{q}}".into(),
            headers: vec![FlowHeader::new("Content-Type", "text/plain")],
            body_template: Some("payload={{q}}".into()),
            content_type: Some("text/plain".into()),
            expected_status: Some(200),
        };
        let mut params = BTreeMap::new();
        params.insert("q".into(), raw_val.clone());

        let rendered = render_step(&step, &params).expect("render succeeds");

        let expected_body = format!("payload={raw_val}");
        prop_assert_eq!(rendered.body.as_deref(), Some(expected_body.as_str()));

        let parsed = Url::parse(&rendered.url).expect("rendered URL is valid");
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        prop_assert_eq!(pairs, vec![("q".to_string(), raw_val)]);
    }
}
