use proptest::prelude::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use vanta_flow_core::{
    FlowHeader, FlowSpec, FlowStep, HarCaptureEntry, REDACTED_PLACEHOLDER, TypedInput,
    build_flow_from_capture, is_credential_header, is_secret_body_key, is_secret_query_param,
    render_step,
};
use vanta_proto::ErrorCode;

const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded; charset=UTF-8";

fn capture(content_type: Option<&str>, body: &str, inputs: &[TypedInput]) -> FlowSpec {
    let entry = HarCaptureEntry {
        method: "POST".into(),
        url: "https://api.example.com/v1/login".into(),
        headers: content_type
            .map(|ct| FlowHeader::new("Content-Type", ct))
            .into_iter()
            .collect(),
        body: Some(body.into()),
        status: Some(200),
        resource_type: Some("fetch".into()),
        timestamp_ms: None,
    };
    build_flow_from_capture("flow", &[entry], inputs).expect("valid capture")
}

fn body_of(spec: &FlowSpec) -> &str {
    spec.steps[0].body_template.as_deref().expect("body")
}

fn try_render(
    content_type: Option<&str>,
    template: &str,
    value: &str,
) -> Result<String, ErrorCode> {
    let step = FlowStep {
        id: "step_1".into(),
        method: "POST".into(),
        url_template: "https://api.example.com/".into(),
        headers: Vec::new(),
        body_template: Some(template.into()),
        content_type: content_type.map(str::to_string),
        expected_status: None,
    };
    let params = BTreeMap::from([("v".to_string(), value.to_string())]);
    render_step(&step, &params)
        .map(|rendered| rendered.body.expect("body"))
        .map_err(|err| err.code)
}

fn render(content_type: Option<&str>, template: &str, value: &str) -> String {
    try_render(content_type, template, value).expect("renders")
}

fn parse(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|err| panic!("{err}: {body}"))
}

fn form_pairs(body: &str) -> Vec<(String, String)> {
    let url = url::Url::parse(&format!("http://x/?{body}")).expect("url");
    url.query_pairs().into_owned().collect()
}

#[test]
fn no_planted_secret_survives_capture() {
    let entry = |url: &str, content_type: &str, body: &str| HarCaptureEntry {
        method: "POST".into(),
        url: url.into(),
        headers: vec![
            FlowHeader::new("X-Auth-Key", "PLANTED-01"),
            FlowHeader::new("X-Session-Id", "PLANTED-02"),
            FlowHeader::new("X-Access-Key", "PLANTED-03"),
            FlowHeader::new("Ocp-Apim-Subscription-Key", "PLANTED-04"),
            FlowHeader::new("X-Algolia-API-Key", "publishable"),
            FlowHeader::new("Content-Type", content_type),
        ],
        body: Some(body.into()),
        status: Some(200),
        resource_type: Some("fetch".into()),
        timestamp_ms: None,
    };
    let entries = [
        entry(
            "https://api.example.com/v1?key=PLANTED-05&code=PLANTED-06&pass=PLANTED-07\
             &X-Amz-Signature=PLANTED-08&X-Amz-Credential=PLANTED-09\
             &X-Amz-Security-Token=PLANTED-10&sig=PLANTED-11&signature=PLANTED-12&page=2",
            JSON,
            r#"{"user":"alice","password":"PLANTED-13","pass":"PLANTED-14",
                "access_token":"PLANTED-15","refresh_token":"PLANTED-16",
                "client_secret":"PLANTED-17","secret":"PLANTED-18","token":"PLANTED-19",
                "api_key":"PLANTED-20","apikey":"PLANTED-21","authorization":"PLANTED-22",
                "credential":"PLANTED-23"}"#,
        ),
        entry(
            "https://api.example.com/oauth",
            FORM,
            "grant_type=password&password=PLANTED-24&pass=PLANTED-25&access_token=PLANTED-26\
             &refresh_token=PLANTED-27&client_secret=PLANTED-28&secret=PLANTED-29\
             &token=PLANTED-30&api_key=PLANTED-31&apikey=PLANTED-32&authorization=PLANTED-33\
             &credential=PLANTED-34",
        ),
    ];

    let spec = build_flow_from_capture("flow", &entries, &[]).expect("valid capture");
    let saved = serde_json::to_string(&spec).expect("serialize");
    assert!(!saved.contains("PLANTED"), "{saved}");

    assert_eq!(spec.redacted_credential_count, 34 + 4);

    assert_eq!(
        spec.steps[0].url_template,
        "https://api.example.com/v1?page=2"
    );
    assert!(saved.contains("publishable"));
    assert_eq!(parse(body_of(&spec))["user"], "alice");
    let form = spec.steps[1].body_template.as_deref().expect("form body");
    assert!(form.starts_with("grant_type=password&password=REDACTED&"));
}

#[test]
fn secret_names_match_without_catching_ordinary_fields() {
    for name in ["X-Auth", "x-goog-authenticated-user", "Session", "X-Key"] {
        assert!(is_credential_header(name), "{name}");
    }
    for name in ["X-Algolia-Api-Key", "Accept", "Content-Type", "X-Custom"] {
        assert!(!is_credential_header(name), "{name}");
    }
    for name in ["KEY", "code", "pass", "X-Goog-Signature"] {
        assert!(is_secret_query_param(name), "{name}");
    }
    for name in ["keyword", "zipcode", "passengers", "page"] {
        assert!(!is_secret_query_param(name), "{name}");
    }
    for name in ["accessToken", "user[password]", "user[pass]", "API-Key"] {
        assert!(is_secret_body_key(name), "{name}");
    }
    for name in [
        "key",
        "code",
        "author",
        "compass",
        "passengers",
        "max_tokens",
        "shipping",
    ] {
        assert!(!is_secret_body_key(name), "{name}");
    }
}

#[test]
fn mfa_otp_pin_and_pkce_secrets_are_redacted_everywhere() {
    for name in [
        "X-OTP",
        "X-PIN",
        "X-Code-Verifier",
        "X-Passcode",
        "X-MFA",
        "X-MFA-Code",
        "X-Verification-Code",
    ] {
        assert!(is_credential_header(name), "header {name}");
    }
    assert!(!is_credential_header("X-Shipping-Zone"));

    for name in [
        "otp",
        "pin",
        "code_verifier",
        "passcode",
        "mfa",
        "mfa_code",
        "verification_code",
    ] {
        assert!(is_secret_query_param(name), "query {name}");
        assert!(is_secret_body_key(name), "body {name}");
    }
    assert!(!is_secret_query_param("shipping"));

    let entries = [
        HarCaptureEntry {
            method: "POST".into(),
            url: "https://api.example.com/verify?otp=SEC-01&pin=SEC-02&code_verifier=SEC-03\
                  &passcode=SEC-04&mfa=SEC-05&mfa_code=SEC-06&verification_code=SEC-07&page=1"
                .into(),
            headers: vec![
                FlowHeader::new("X-OTP", "SEC-08"),
                FlowHeader::new("X-PIN", "SEC-09"),
                FlowHeader::new("X-Code-Verifier", "SEC-10"),
                FlowHeader::new("X-Passcode", "SEC-11"),
                FlowHeader::new("X-MFA", "SEC-12"),
                FlowHeader::new("X-MFA-Code", "SEC-13"),
                FlowHeader::new("X-Verification-Code", "SEC-14"),
                FlowHeader::new("Content-Type", JSON),
            ],
            body: Some(
                r#"{"user":"alice","otp":"SEC-15","pin":"SEC-16","code_verifier":"SEC-17",
                    "passcode":"SEC-18","mfa":"SEC-19","mfa_code":"SEC-20",
                    "verification_code":"SEC-21"}"#
                    .into(),
            ),
            status: Some(200),
            resource_type: Some("fetch".into()),
            timestamp_ms: None,
        },
        HarCaptureEntry {
            method: "POST".into(),
            url: "https://api.example.com/verify-form".into(),
            headers: vec![FlowHeader::new("Content-Type", FORM)],
            body: Some(
                "user=alice&otp=SEC-22&pin=SEC-23&code_verifier=SEC-24&passcode=SEC-25\
                 &mfa=SEC-26&mfa_code=SEC-27&verification_code=SEC-28"
                    .into(),
            ),
            status: Some(200),
            resource_type: Some("fetch".into()),
            timestamp_ms: None,
        },
    ];

    let spec = build_flow_from_capture("mfa-flow", &entries, &[]).expect("valid capture");
    let saved = serde_json::to_string(&spec).expect("serialize");
    assert!(!saved.contains("SEC-"), "{saved}");
    assert_eq!(spec.redacted_credential_count, 28);
    assert_eq!(
        spec.steps[0].url_template,
        "https://api.example.com/verify?page=1"
    );
    assert_eq!(parse(body_of(&spec))["user"], "alice");
    assert_eq!(parse(body_of(&spec))["otp"], REDACTED_PLACEHOLDER);
    assert_eq!(parse(body_of(&spec))["code_verifier"], REDACTED_PLACEHOLDER);
    let form = spec.steps[1].body_template.as_deref().expect("form body");
    assert!(form.starts_with("user=alice&otp=REDACTED&pin=REDACTED&"));
}

#[test]
fn json_redaction_reaches_every_shape_of_value() {
    let body = r#"{ "n": 1.10, "a": [{"Password" : "s\"1"}], "token": 991, "secret": null,
        "credentials": {"id": "s2", "list": ["s3", 992]}, "max_tokens": 100, "after": "ok",
        "pass\u0077ord": "s4", "variables": "{\"token\":\"s5\",\"q\":\"x\"}" }"#;

    for content_type in [Some(JSON), Some("text/plain"), Some(FORM), None] {
        let spec = capture(content_type, body, &[]);
        assert_eq!(
            body_of(&spec),
            r#"{ "n": 1.10, "a": [{"Password" : "REDACTED"}], "token": "REDACTED", "secret": null,
        "credentials": {"id": "REDACTED", "list": ["REDACTED", "REDACTED"]}, "max_tokens": 100, "after": "ok",
        "pass\u0077ord": "REDACTED", "variables": "{\"token\":\"REDACTED\",\"q\":\"x\"}" }"#
        );
        assert_eq!(spec.redacted_credential_count, 7);
    }

    let spec = capture(Some(JSON), r#"{"password":"s6\"#, &[]);
    assert_eq!(body_of(&spec), r#"{"password":"REDACTED"#);
}

#[test]
fn form_redaction_decodes_names_and_nested_json() {
    let body = "a=1&pass%77ord=s1&payload=%7B%22token%22%3A%22s2%22%7D&token=&b=x+y";
    for content_type in [Some(FORM), None] {
        assert_eq!(
            body_of(&capture(content_type, body, &[])),
            "a=1&pass%77ord=REDACTED&payload=%7B%22token%22%3A%22REDACTED%22%7D&token=&b=x+y"
        );
    }
}

#[test]
fn typed_secrets_become_slots_and_partial_matches_are_redacted() {
    let inputs = [
        TypedInput::new("password", "hunter\"2"),
        TypedInput::new("pin", "12345"),
    ];
    let spec = capture(
        Some(JSON),
        r#"{"password":"hunter\"2","token":"hunter\"2-extra","zip":12345,"big":123456}"#,
        &inputs,
    );
    assert_eq!(
        body_of(&spec),
        r#"{"password":"{{password}}","token":"REDACTED","zip":{{pin}},"big":123456}"#
    );
    assert_eq!(spec.redacted_credential_count, 1);
    assert_eq!(spec.params.len(), 2);

    let params = BTreeMap::from([
        ("password".to_string(), "a\"b\\".to_string()),
        ("pin".to_string(), "67890".to_string()),
    ]);
    let body = render_step(&spec.steps[0], &params)
        .expect("renders")
        .body
        .expect("body");
    assert_eq!(
        parse(&body),
        json!({"password": "a\"b\\", "token": REDACTED_PLACEHOLDER, "zip": 67890, "big": 123456})
    );

    let spec = capture(Some(FORM), "password=hunter%222&x=1", &inputs);
    assert_eq!(body_of(&spec), "password={{password}}&x=1");
}

#[test]
fn json_values_cannot_inject_fields() {
    let attack = r#"x","admin":true,"y":""#;
    for content_type in [
        Some(JSON),
        Some("application/vnd.api+json"),
        Some("text/plain"),
        None,
    ] {
        let body = render(content_type, r#"{"name":"{{v}}"}"#, attack);
        assert_eq!(parse(&body), json!({ "name": attack }));
    }

    let body = render(
        Some(JSON),
        r#"{"variables":"{\"name\":\"{{v}}\"}"}"#,
        attack,
    );
    let inner = parse(parse(&body)["variables"].as_str().expect("string"));
    assert_eq!(inner, json!({ "name": attack }));

    let template = r#"{"n":{{v}},"k":"v"}"#;
    assert_eq!(render(Some(JSON), template, "42"), r#"{"n":42,"k":"v"}"#);
    for attack in [r#"1,"admin":true"#, r#"{"$ne":null}"#, "[1]", ""] {
        let body = render(Some(JSON), template, attack);
        assert_eq!(parse(&body), json!({ "n": attack, "k": "v" }));
    }
    assert_eq!(render(Some(JSON), "{{v}}", r#"{"a":1}"#), r#"{"a":1}"#);

    assert_eq!(
        try_render(Some(JSON), r#"{"name":"\{{v}}"}"#, attack),
        Err(ErrorCode::InvalidArgument)
    );
}

#[test]
fn form_values_cannot_inject_fields() {
    let attack = "bob&role=admin";
    for content_type in [Some(FORM), None] {
        assert_eq!(
            render(content_type, "name={{v}}&x=1", attack),
            "name=bob%26role%3Dadmin&x=1"
        );
    }

    let nested = r#"x","admin":true,"y":""#;
    let body = render(Some(FORM), "payload=%7B%22name%22%3A%22{{v}}%22%7D", nested);
    let pairs = form_pairs(&body);
    assert_eq!(pairs.len(), 1);
    assert_eq!(parse(&pairs[0].1), json!({ "name": nested }));
}

#[test]
fn content_type_header_decides_the_encoding() {
    let step = FlowStep {
        id: "step_1".into(),
        method: "POST".into(),
        url_template: "https://api.example.com/".into(),
        headers: vec![FlowHeader::new("content-type", FORM)],
        body_template: Some("name={{v}}".into()),
        content_type: Some("text/plain".into()),
        expected_status: None,
    };
    let params = BTreeMap::from([("v".to_string(), "a&b=c".to_string())]);
    let body = render_step(&step, &params).expect("renders").body;
    assert_eq!(body.as_deref(), Some("name=a%26b%3Dc"));
}

proptest! {
    #[test]
    fn any_value_round_trips_through_every_body_encoding(value in any::<String>()) {
        let body = render(Some(JSON), r#"{"a":"{{v}}","b":1}"#, &value);
        prop_assert_eq!(parse(&body), json!({ "a": value, "b": 1 }));

        let body = render(Some(JSON), r#"{"a":"{\"b\":\"{{v}}\"}"}"#, &value);
        let inner = parse(parse(&body)["a"].as_str().expect("string"));
        prop_assert_eq!(inner, json!({ "b": value }));

        let body = render(Some(FORM), "a={{v}}&b=1", &value);
        let expected = [("a".to_string(), value), ("b".to_string(), "1".to_string())];
        prop_assert_eq!(form_pairs(&body), expected);
    }

    #[test]
    fn capture_never_panics_on_arbitrary_bodies(
        body in "[\\[\\]{}\":,\\\\=&%a-zé ]{0,40}",
        input in "[\"\\\\a-zé]{3,5}",
    ) {
        let inputs = [TypedInput::new("v", input)];
        for content_type in [Some(JSON), Some(FORM), Some("text/plain"), None] {
            let spec = capture(content_type, &body, &inputs);
            let params = BTreeMap::from([("v".to_string(), "x".to_string())]);

            let _ = render_step(&spec.steps[0], &params);
        }
    }
}
