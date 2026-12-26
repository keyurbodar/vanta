use std::path::{Path, PathBuf};
use vanta_engines::{
    ControlProtocol, EngineLocator, LaunchOptions, LaunchPlan, build_launch_plan, resolve_engine,
};
use vanta_proto::{EngineKind, ErrorCode, RenderMode, SessionConfig, VantaError, Viewport};

const ALL: [EngineKind; 5] = [
    EngineKind::Chrome,
    EngineKind::BloodBrowser,
    EngineKind::Firefox,
    EngineKind::Lightpanda,
    EngineKind::Obscura,
];

fn options(engine: EngineKind) -> LaunchOptions {
    LaunchOptions {
        debug_port: 9333,
        ..LaunchOptions::for_engine(engine)
    }
}

fn plan(options: LaunchOptions) -> LaunchPlan {
    build_launch_plan(options).unwrap()
}

fn code(options: LaunchOptions) -> ErrorCode {
    build_launch_plan(options).unwrap_err().code
}

fn has(plan: &LaunchPlan, arg: &str) -> bool {
    plan.args().iter().any(|have| have == arg)
}

fn has_pair(plan: &LaunchPlan, name: &str, value: &str) -> bool {
    plan.args().windows(2).any(|pair| pair == [name, value])
}

#[test]
fn chrome_is_the_default_everywhere() {
    assert_eq!(LaunchOptions::default().engine, EngineKind::Chrome);
    assert_eq!(
        LaunchOptions::from(&SessionConfig::default()).engine,
        EngineKind::Chrome
    );
    assert_eq!(plan(LaunchOptions::default()).engine(), EngineKind::Chrome);
    let empty: LaunchOptions = serde_json::from_str("{}").unwrap();
    assert_eq!(empty.engine, EngineKind::Chrome);
    assert_eq!(resolve_engine(None, None), Ok(EngineKind::Chrome));
    assert_eq!(resolve_engine(None, Some("")), Ok(EngineKind::Chrome));
}

#[test]
fn engine_choice_prefers_the_flag_and_rejects_unknown_names() {
    assert_eq!(
        resolve_engine(Some("blood-browser"), Some("firefox")),
        Ok(EngineKind::BloodBrowser)
    );
    assert_eq!(
        resolve_engine(None, Some("firefox")),
        Ok(EngineKind::Firefox)
    );
    let error = resolve_engine(Some("netscape"), Some("chrome")).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgument);
}

#[test]
fn session_config_carries_over() {
    let config = SessionConfig {
        engine: EngineKind::Obscura,
        proxy_url: Some("http://p:1".into()),
        user_agent: Some("UA".into()),
        stealth: true,
        ..SessionConfig::default()
    };
    let options = LaunchOptions::from(&config);
    assert_eq!(options.engine, EngineKind::Obscura);
    assert_eq!(options.proxy_url.as_deref(), Some("http://p:1"));
    assert_eq!(options.user_agent.as_deref(), Some("UA"));
    assert!(options.stealth);
}

#[test]
fn chrome_headless_with_every_option() {
    let plan = plan(LaunchOptions {
        viewport: Viewport {
            width: 800,
            height: 600,
            device_scale_factor: 1.5,
        },
        user_data_dir: Some("/data/p1".into()),
        proxy_url: Some("socks5://10.0.0.1:1080".into()),
        user_agent: Some("My UA".into()),
        stealth: true,
        no_sandbox: true,
        extensions: vec!["/ext/a".into(), "/ext/b".into()],
        extra_args: vec!["--lang=de".into()],
        ..options(EngineKind::Chrome)
    });
    assert_eq!(plan.protocol(), ControlProtocol::Cdp);
    for arg in [
        "--remote-debugging-port=9333",
        "--headless=new",
        "--window-size=800,600",
        "--force-device-scale-factor=1.5",
        "--user-data-dir=/data/p1",
        "--proxy-server=socks5://10.0.0.1:1080",
        "--webrtc-ip-handling-policy=disable_non_proxied_udp",
        "--user-agent=My UA",
        "--disable-blink-features=AutomationControlled",
        "--no-sandbox",
        "--load-extension=/ext/a,/ext/b",
        "--disable-extensions-except=/ext/a,/ext/b",
    ] {
        assert!(has(&plan, arg), "missing {arg}");
    }
    assert_eq!(plan.args().last().unwrap(), "--lang=de");
}

#[test]
fn chrome_headful_targets_the_given_display() {
    let plan = plan(LaunchOptions {
        render_mode: RenderMode::Headful,
        display: Some(":99".into()),
        ..options(EngineKind::Chrome)
    });
    assert!(!plan.args().iter().any(|arg| arg.starts_with("--headless")));
    assert!(has(&plan, "--ozone-platform=x11"));
    assert_eq!(plan.env(), [("DISPLAY".to_string(), ":99".to_string())]);
}

#[test]
fn chrome_is_sandboxed_and_unmasked_unless_asked() {
    let plan = plan(options(EngineKind::Chrome));
    assert!(!has(&plan, "--no-sandbox"));
    assert!(!has(&plan, "--disable-blink-features=AutomationControlled"));
}

#[test]
fn blood_browser_plan() {
    let plan = plan(LaunchOptions {
        user_data_dir: Some("/data/p1".into()),
        proxy_url: Some("http://user:pw@proxy:3128".into()),
        user_agent: Some("UA".into()),
        ..options(EngineKind::BloodBrowser)
    });
    assert_eq!(plan.program(), Path::new("blood-browser"));
    assert_eq!(plan.protocol(), ControlProtocol::Cdp);
    assert_eq!(
        plan.args(),
        [
            "serve",
            "--cdp",
            "--port=9333",
            "--shared",
            "--window-size=1280,720",
            "--user-data-dir=/data/p1",
            "--proxy-server=http://user:pw@proxy:3128",
            "--user-agent=UA",
        ]
    );
}

#[test]
fn firefox_plan_and_profile() {
    let plan = plan(LaunchOptions {
        user_data_dir: Some("/data/ff".into()),
        proxy_url: Some("socks5://[::1]:1080".into()),
        user_agent: Some("a \"quoted\" UA".into()),
        ..options(EngineKind::Firefox)
    });
    assert_eq!(plan.protocol(), ControlProtocol::WebDriverBidi);
    assert!(has(&plan, "--remote-debugging-port=9333"));
    assert!(has(&plan, "--headless"));
    assert!(has_pair(&plan, "-profile", "/data/ff"));
    assert!(
        plan.env()
            .contains(&("MOZ_HEADLESS_WIDTH".into(), "1280".into()))
    );
    let [prefs] = plan.profile_files() else {
        panic!("expected user.js only")
    };
    assert_eq!(prefs.name, "user.js");
    for line in [
        r#"user_pref("network.proxy.type", 1);"#,
        r#"user_pref("network.proxy.socks", "::1");"#,
        r#"user_pref("network.proxy.socks_port", 1080);"#,
        r#"user_pref("network.proxy.http", "");"#,
        r#"user_pref("general.useragent.override", "a \"quoted\" UA");"#,
    ] {
        assert!(prefs.contents.contains(line), "missing {line}");
    }
}

#[test]
fn firefox_without_proxy_undoes_an_earlier_one() {
    let plan = plan(options(EngineKind::Firefox));
    assert!(
        plan.profile_files()[0]
            .contents
            .contains(r#"user_pref("network.proxy.type", 5);"#)
    );
}

#[test]
fn lightpanda_plan() {
    let plan = plan(LaunchOptions {
        proxy_url: Some("http://user:pw@proxy:3128".into()),
        user_agent: Some("bot/1".into()),
        ..options(EngineKind::Lightpanda)
    });
    assert_eq!(plan.program(), Path::new("lightpanda"));
    assert_eq!(
        plan.args(),
        [
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "9333",
            "--http-proxy",
            "http://user:pw@proxy:3128",
            "--user-agent",
            "bot/1",
        ]
    );
    let refused = LaunchOptions {
        user_agent: Some("Mozilla/5.0".into()),
        ..options(EngineKind::Lightpanda)
    };
    assert_eq!(code(refused), ErrorCode::InvalidArgument);
}

#[test]
fn obscura_plan() {
    let plan = plan(LaunchOptions {
        stealth: true,
        allow_private_networks: true,
        user_data_dir: Some("/data/o".into()),
        proxy_url: Some("socks5://proxy:1080".into()),
        user_agent: Some("UA".into()),
        ..options(EngineKind::Obscura)
    });
    assert_eq!(plan.program(), Path::new("obscura"));
    assert_eq!(
        plan.args(),
        [
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "9333",
            "--stealth",
            "--allow-private-network",
            "--storage-dir",
            "/data/o",
            "--proxy",
            "socks5://proxy:1080",
            "--user-agent",
            "UA",
        ]
    );
}

#[test]
fn unsupported_options_fail_instead_of_being_dropped() {
    let cases: Vec<(&str, LaunchOptions)> = [
        EngineKind::BloodBrowser,
        EngineKind::Lightpanda,
        EngineKind::Obscura,
    ]
    .into_iter()
    .flat_map(|engine| {
        [
            (
                "headful",
                LaunchOptions {
                    render_mode: RenderMode::Headful,
                    ..options(engine)
                },
            ),
            (
                "extensions",
                LaunchOptions {
                    extensions: vec!["/ext".into()],
                    ..options(engine)
                },
            ),
        ]
    })
    .chain(
        [
            EngineKind::BloodBrowser,
            EngineKind::Lightpanda,
            EngineKind::Firefox,
        ]
        .map(|engine| {
            (
                "stealth",
                LaunchOptions {
                    stealth: true,
                    ..options(engine)
                },
            )
        }),
    )
    .chain([
        (
            "profile",
            LaunchOptions {
                user_data_dir: Some("/p".into()),
                ..options(EngineKind::Lightpanda)
            },
        ),
        (
            "socks",
            LaunchOptions {
                proxy_url: Some("socks5://p:1".into()),
                ..options(EngineKind::Lightpanda)
            },
        ),
        (
            "firefox extensions",
            LaunchOptions {
                extensions: vec!["/ext".into()],
                ..options(EngineKind::Firefox)
            },
        ),
        (
            "firefox TLS proxy",
            LaunchOptions {
                proxy_url: Some("https://p:1".into()),
                ..options(EngineKind::Firefox)
            },
        ),
    ])
    .collect();
    for (what, options) in cases {
        let engine = options.engine;
        assert_eq!(
            code(options),
            ErrorCode::UnsupportedByEngine,
            "{engine}: {what}"
        );
    }
}

#[test]
fn proxy_errors_never_echo_credentials() {
    let with_proxy = |engine, url: &str| -> VantaError {
        build_launch_plan(LaunchOptions {
            proxy_url: Some(url.into()),
            ..options(engine)
        })
        .unwrap_err()
    };
    for error in [
        with_proxy(EngineKind::Chrome, "http://user:hunter2@proxy:3128"),
        with_proxy(EngineKind::Firefox, "http://user:hunter2@proxy:3128"),
        with_proxy(EngineKind::Chrome, "user:hunter2@proxy"),
        with_proxy(EngineKind::Chrome, "http://user:hunter2@proxy"),
    ] {
        assert!(!format!("{error:?}").contains("hunter2"), "{error:?}");
    }
    for url in [
        "proxy:3128",
        "http://proxy",
        "http://proxy:0",
        "http://:80",
        "http://a:1/path",
        "http://a b:1",
        "http://::1:80",
        "http://a:1;socks=b:2",
    ] {
        assert_eq!(
            with_proxy(EngineKind::Chrome, url).code,
            ErrorCode::InvalidArgument,
            "{url}"
        );
    }
}

#[test]
fn bad_input_is_rejected_for_every_engine() {
    let viewport = |width, device_scale_factor| Viewport {
        width,
        height: 1,
        device_scale_factor,
    };
    for engine in ALL {
        for viewport in [viewport(0, 1.0), viewport(1, 0.0), viewport(1, f64::NAN)] {
            let bad = LaunchOptions {
                viewport,
                ..options(engine)
            };
            assert_eq!(code(bad), ErrorCode::InvalidArgument);
        }
        for arg in ["--remote-debugging-port=1", "--user-data-dir=/x", "--port"] {
            let bad = LaunchOptions {
                extra_args: vec![arg.into()],
                ..options(engine)
            };
            assert_eq!(code(bad), ErrorCode::InvalidArgument, "{arg}");
        }
        let bad = LaunchOptions {
            user_agent: Some("a\r\nX: y".into()),
            ..options(engine)
        };
        assert_eq!(code(bad), ErrorCode::InvalidArgument);
    }
}

#[cfg(unix)]
#[test]
fn locator_searches_overrides_and_reports_what_is_missing() {
    use std::os::unix::fs::PermissionsExt;
    let dir: PathBuf = std::env::temp_dir().join(format!("hb-locator-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let chromium = dir.join("chromium");
    let not_executable = dir.join("google-chrome");
    for (path, mode) in [(&chromium, 0o755), (&not_executable, 0o644)] {
        std::fs::write(path, "").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    let locator = EngineLocator::new(vec![dir.join("missing"), dir.clone()]);
    assert_eq!(locator.locate(EngineKind::Chrome), Ok(chromium.clone()));
    assert_eq!(locator.available(), [EngineKind::Chrome]);
    let error = locator.locate(EngineKind::BloodBrowser).unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    assert!(error.message.contains("VANTA_BLOOD_BROWSER_BIN"));

    let broken = locator.with_override(EngineKind::Chrome, &not_executable);
    assert_eq!(
        broken.locate(EngineKind::Chrome).unwrap_err().code,
        ErrorCode::NotFound
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
