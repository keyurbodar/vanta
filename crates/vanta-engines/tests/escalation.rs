use serde_json::{Value, json};
use vanta_engines::{
    CdpStep, Completion, LaunchOptions, build_escalation_plan, build_export_steps,
    build_hydration_steps, parse_exported_state,
};
use vanta_proto::{
    CookieEntry, EngineKind, ErrorCode, PortableSessionState, StorageEntry, Viewport,
};

fn cookie(name: &str, domain: &str) -> CookieEntry {
    CookieEntry {
        name: name.into(),
        value: "v".into(),
        domain: domain.into(),
        path: "/".into(),
        expires: 2_000_000_000.0,
        http_only: true,
        secure: true,
        same_site: "Lax".into(),
    }
}

fn entry(origin: &str, key: &str) -> StorageEntry {
    StorageEntry {
        origin: origin.into(),
        key: key.into(),
        value: "</script>'\"\\".into(),
    }
}

fn state() -> PortableSessionState {
    PortableSessionState {
        url: "https://App.example.com:443/inbox?q=1#top".into(),
        scroll_x: 0.0,
        scroll_y: 120.5,
        viewport: Viewport {
            width: 1024,
            height: 768,
            device_scale_factor: 2.0,
        },
        cookies: vec![cookie("sid", "app.example.com")],
        local_storage: vec![
            entry("https://app.example.com", "token"),
            entry("https://sso.example.com/", "refresh"),
        ],
        session_storage: vec![entry("https://app.example.com", "tab")],
    }
}

fn summary(steps: &[CdpStep]) -> Vec<String> {
    steps
        .iter()
        .map(|step| match step.method {
            "Page.navigate" => {
                assert_eq!(step.completion, Completion::LoadEvent);
                format!("navigate {}", step.params["url"].as_str().unwrap())
            }
            "Emulation.setScriptExecutionDisabled" => {
                format!("scripts off {}", step.params["value"])
            }
            method => method.to_string(),
        })
        .collect()
}

#[test]
fn everything_is_in_place_before_the_page_loads() {
    let plan = build_escalation_plan(&state(), LaunchOptions::default()).unwrap();
    assert_eq!(plan.launch.engine(), EngineKind::Chrome);
    assert!(
        plan.launch
            .args()
            .contains(&"--window-size=1024,768".to_string())
    );
    assert_eq!(
        summary(&plan.steps),
        [
            "Page.enable",
            "Emulation.setDeviceMetricsOverride",
            "Network.setCookies",
            "scripts off true",
            "navigate https://App.example.com:443/inbox?q=1",
            "Runtime.evaluate",
            "navigate https://sso.example.com/",
            "Runtime.evaluate",
            "scripts off false",
            "navigate about:blank",
            "navigate https://App.example.com:443/inbox?q=1#top",
            "Runtime.evaluate",
        ]
    );
    assert_eq!(
        plan.steps[1].params,
        json!({"width": 1024, "height": 768, "deviceScaleFactor": 2.0, "mobile": false})
    );
    let seed = plan.steps[5].params["expression"].as_str().unwrap();
    assert!(seed.contains(r#"const o="https://app.example.com""#));
    assert!(seed.contains(r#"[["token","</script>'\"\\"]])localStorage"#));
    assert!(seed.contains(r#"[["tab","</script>'\"\\"]])sessionStorage"#));
    let scroll = plan.steps[11].params["expression"].as_str().unwrap();
    assert!(scroll.contains("top:120.5"));
}

#[test]
fn a_session_without_storage_loads_once() {
    let state = PortableSessionState {
        cookies: vec![],
        local_storage: vec![],
        session_storage: vec![],
        scroll_y: 0.0,
        url: String::new(),
        ..state()
    };
    assert_eq!(
        summary(&build_hydration_steps(&state).unwrap()),
        [
            "Page.enable",
            "Emulation.setDeviceMetricsOverride",
            "navigate about:blank",
        ]
    );
}

fn cookie_json(cookie: CookieEntry) -> Value {
    let state = PortableSessionState {
        cookies: vec![cookie],
        ..state()
    };
    build_hydration_steps(&state).unwrap()[2].params["cookies"][0].clone()
}

#[test]
fn cookies_keep_their_scope_and_drop_what_chrome_rejects() {
    assert_eq!(
        cookie_json(cookie("__Host-sid", "app.example.com")),
        json!({
            "name": "__Host-sid", "value": "v", "path": "/", "httpOnly": true, "secure": true,
            "url": "https://app.example.com/", "expires": 2_000_000_000.0, "sameSite": "Lax",
        })
    );
    let wide = cookie_json(cookie("wide", ".example.com"));
    assert_eq!(wide["domain"], ".example.com");
    assert!(wide.get("url").is_none());

    let session = cookie_json(CookieEntry {
        expires: -1.0,
        same_site: String::new(),
        ..cookie("s", "a.com")
    });
    assert!(session.get("expires").is_none() && session.get("sameSite").is_none());

    let insecure_none = CookieEntry {
        secure: false,
        same_site: "none".into(),
        ..cookie("s", "a.com")
    };
    let secure_none = CookieEntry {
        secure: true,
        ..insecure_none.clone()
    };
    assert!(cookie_json(insecure_none).get("sameSite").is_none());
    assert_eq!(cookie_json(secure_none)["sameSite"], "None");
}

#[test]
fn unusable_state_is_rejected() {
    let bad = [
        PortableSessionState {
            url: "javascript:alert(1)".into(),
            ..state()
        },
        PortableSessionState {
            url: "file:///etc/passwd".into(),
            ..state()
        },
        PortableSessionState {
            local_storage: vec![entry("null", "k")],
            ..state()
        },
        PortableSessionState {
            cookies: vec![cookie("s", "")],
            ..state()
        },
        PortableSessionState {
            scroll_y: f64::NAN,
            ..state()
        },
        PortableSessionState {
            viewport: Viewport {
                width: 0,
                ..Viewport::default()
            },
            ..state()
        },
    ];
    for state in bad {
        let error = build_escalation_plan(&state, LaunchOptions::default()).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument, "{state:?}");
    }
    for engine in [EngineKind::Firefox, EngineKind::BloodBrowser] {
        let error = build_escalation_plan(&state(), LaunchOptions::for_engine(engine)).unwrap_err();
        assert_eq!(error.code, ErrorCode::UnsupportedByEngine);
    }
}

#[test]
fn steps_detect_failures_inside_successful_responses() {
    let steps = build_hydration_steps(&state()).unwrap();
    let (navigate, evaluate) = (&steps[4], &steps[5]);
    assert!(navigate.check(&json!({"frameId": "1"})).is_ok());
    let error = navigate
        .check(&json!({"frameId": "1", "errorText": "net::ERR_NAME_NOT_RESOLVED"}))
        .unwrap_err();
    assert_eq!(error.detail.as_deref(), Some("net::ERR_NAME_NOT_RESOLVED"));
    assert!(evaluate.check(&json!({"result": {"value": true}})).is_ok());
    let thrown = json!({"exceptionDetails": {
        "text": "Uncaught", "exception": {"description": "Error: expected origin"}}});
    let error = evaluate.check(&thrown).unwrap_err();
    assert_eq!(error.detail.as_deref(), Some("Error: expected origin"));
}

#[test]
fn exported_answers_become_portable_state() {
    let [cookies, page] = build_export_steps();
    assert_eq!(cookies.method, "Network.getAllCookies");
    assert_eq!(page.method, "Runtime.evaluate");

    let cookies = json!({"cookies": [
        {"name": "sid", "value": "1", "domain": ".a.com", "path": "/", "expires": -1,
         "size": 4, "httpOnly": true, "secure": true, "session": true, "sameSite": "Strict"},
        {"name": "bare", "value": "2", "domain": "a.com", "path": "/x"},
    ]});
    let value = json!({
        "url": "https://a.com/p", "origin": "https://a.com", "x": 0, "y": 10.5,
        "w": 800, "h": 600, "d": 1, "local": [["k", "v"]], "session": [["s", "t"]],
    })
    .to_string();
    let page = json!({"result": {"type": "string", "value": value}});
    let state = parse_exported_state(&cookies, &page).unwrap();
    assert_eq!(state.url, "https://a.com/p");
    assert_eq!(state.scroll_y, 10.5);
    assert_eq!(state.viewport.width, 800);
    assert_eq!(state.cookies[0].same_site, "Strict");
    assert!(state.cookies[0].http_only);
    assert_eq!(state.cookies[1].expires, -1.0);
    assert_eq!(state.local_storage[0].origin, "https://a.com");
    assert_eq!(state.session_storage[0].key, "s");
    build_escalation_plan(&state, LaunchOptions::default()).unwrap();

    for (cookies, page) in [(&json!({}), &page), (&cookies, &json!({}))] {
        let error = parse_exported_state(cookies, page).unwrap_err();
        assert_eq!(error.code, ErrorCode::TransportFailed);
    }
}
