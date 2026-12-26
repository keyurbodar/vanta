use crate::wire::{WsClient, http_get, parse_ws_url};
use crate::*;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vanta_proto::{
    CookieEntry, EngineKind, PortableSessionState, StorageEntry, VantaError, Viewport,
};

async fn page_client(endpoint: &EngineEndpoint) -> Result<WsClient, VantaError> {
    let addr = SocketAddr::from(([127, 0, 0, 1], endpoint.port));
    let targets: Value = serde_json::from_slice(&http_get(addr, "/json/list").await?)
        .map_err(|error| wire::transport(error.to_string()))?;
    let page = targets
        .as_array()
        .into_iter()
        .flatten()
        .find(|target| target["type"] == "page")
        .and_then(|target| target["webSocketDebuggerUrl"].as_str())
        .ok_or_else(|| wire::transport("no page target"))?;
    let (addr, path) = parse_ws_url(page)?;
    WsClient::connect(addr, path).await
}

async fn run(client: &mut WsClient, step: &CdpStep) -> Result<Value, VantaError> {
    client.forget_events();
    let result = client.call(step.method, &step.params).await?;
    step.check(&result)?;
    if step.completion == Completion::LoadEvent {
        client.wait_event("Page.loadEventFired").await?;
    }
    Ok(result)
}

async fn site(scripts_run: Arc<AtomicU32>) -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let scripts_run = Arc::clone(&scripts_run);
            tokio::spawn(async move {
                let mut buffer = [0; 4096];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                if buffer[..read].starts_with(b"GET /ran") {
                    scripts_run.fetch_add(1, Ordering::SeqCst);
                }
                let body = "<body style='height:5000px'><script>window.seen=[localStorage.token,\
                            sessionStorage.tab,document.cookie];fetch('/ran')</script>";
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all((head + body).as_bytes()).await;
            });
        }
    });
    Ok(addr)
}

fn cookie(name: &str, domain: &str) -> CookieEntry {
    CookieEntry {
        name: name.into(),
        value: "1".into(),
        domain: domain.into(),
        path: "/".into(),
        expires: -1.0,
        http_only: false,
        secure: false,
        same_site: "None".into(),
    }
}

fn state_for(addr: SocketAddr) -> PortableSessionState {
    let entry = |origin: String, key: &str, value: &str| StorageEntry {
        origin,
        key: key.into(),
        value: value.into(),
    };
    let origin = format!("http://{addr}");
    let other = format!("http://localhost:{}", addr.port());
    PortableSessionState {
        url: format!("{origin}/app?x=1#part"),
        scroll_x: 0.0,
        scroll_y: 700.0,
        viewport: Viewport {
            width: 900,
            height: 600,
            device_scale_factor: 1.0,
        },
        cookies: vec![cookie("sid", "127.0.0.1"), cookie("wide", ".example.com")],
        local_storage: vec![
            entry(origin.clone(), "token", "a'\"</script>\u{2028}é"),
            entry(other, "elsewhere", "yes"),
        ],
        session_storage: vec![entry(origin, "tab", "7")],
    }
}

fn no_sandbox(engine: EngineKind) -> LaunchOptions {
    LaunchOptions {
        no_sandbox: true,
        ..LaunchOptions::for_engine(engine)
    }
}

async fn hydrate_and_export(
    client: &mut WsClient,
    steps: &[CdpStep],
) -> Result<PortableSessionState, VantaError> {
    for step in steps {
        run(client, step).await?;
    }
    let [cookies, page] = build_export_steps();
    let cookies = run(client, &cookies).await?;
    let page = run(client, &page).await?;
    parse_exported_state(&cookies, &page)
}

#[tokio::test]
#[ignore = "needs Chrome"]
async fn chrome_hydrates_state_before_page_scripts_run() -> Result<(), Box<dyn std::error::Error>> {
    let scripts_run = Arc::new(AtomicU32::new(0));
    let addr = site(Arc::clone(&scripts_run)).await?;
    let state = state_for(addr);
    let plan = build_escalation_plan(&state, no_sandbox(EngineKind::Chrome))?;
    let engine = TokioProcessLauncher::from_env()
        .launch(&plan.launch)
        .await?;
    let mut client = page_client(&engine.endpoint).await?;
    let exported = hydrate_and_export(&mut client, &plan.steps).await?;

    assert_eq!(exported.url, state.url);
    assert_eq!(exported.scroll_y, 700.0);
    assert_eq!(exported.viewport, state.viewport);
    assert_eq!(exported.local_storage, state.local_storage[..1]);
    assert_eq!(exported.session_storage, state.session_storage);
    let mut domains: Vec<_> = exported.cookies.iter().map(|c| c.domain.as_str()).collect();
    domains.sort_unstable();
    assert_eq!(domains, [".example.com", "127.0.0.1"]);

    let seen = client
        .call(
            "Runtime.evaluate",
            &json!({"expression": "window.seen", "returnByValue": true}),
        )
        .await?;
    assert_eq!(
        seen["result"]["value"],
        json!([state.local_storage[0].value, "7", "sid=1"])
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(scripts_run.load(Ordering::SeqCst), 1, "seeding ran scripts");

    run(
        &mut client,
        &CdpStep {
            method: "Page.navigate",
            params: json!({"url": format!("http://localhost:{}/", addr.port())}),
            completion: Completion::LoadEvent,
        },
    )
    .await?;
    let elsewhere = client
        .call(
            "Runtime.evaluate",
            &json!({"expression": "localStorage.elsewhere"}),
        )
        .await?;
    assert_eq!(elsewhere["result"]["value"], "yes");
    engine.process.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs Chrome and blood-browser"]
async fn blood_browser_session_escalates_to_chrome() -> Result<(), Box<dyn std::error::Error>> {
    let addr = site(Arc::default()).await?;
    let launcher = TokioProcessLauncher::from_env();
    let source = launcher
        .launch(&build_launch_plan(LaunchOptions::for_engine(
            EngineKind::BloodBrowser,
        ))?)
        .await?;
    let mut client = page_client(&source.endpoint).await?;
    let original = state_for(addr);
    let exported = hydrate_and_export(&mut client, &build_hydration_steps(&original)?).await?;
    assert_eq!(exported.url, original.url);
    assert_eq!(exported.local_storage, original.local_storage[..1]);
    assert_eq!(exported.session_storage, original.session_storage);

    let plan = build_escalation_plan(&exported, no_sandbox(EngineKind::Chrome))?;
    let target = launcher.launch(&plan.launch).await?;
    let mut client = page_client(&target.endpoint).await?;
    let arrived = hydrate_and_export(&mut client, &plan.steps).await?;
    assert_eq!(arrived.url, original.url);
    assert_eq!(arrived.scroll_y, exported.scroll_y);
    assert_eq!(arrived.local_storage, exported.local_storage);
    assert_eq!(arrived.session_storage, exported.session_storage);
    assert_eq!(arrived.cookies.len(), exported.cookies.len());
    source.process.shutdown().await?;
    target.process.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs at least one engine"]
async fn installed_engines_launch_and_stop() -> Result<(), Box<dyn std::error::Error>> {
    let launcher = TokioProcessLauncher::from_env();
    let engines = launcher.locator.available();
    assert!(!engines.is_empty(), "no engine installed");
    for engine in engines {
        let started = std::time::Instant::now();
        let mut launched = launcher
            .launch(&build_launch_plan(no_sandbox(engine))?)
            .await?;
        let ready = started.elapsed();
        assert!(launched.process.is_alive());
        assert_ne!(launched.endpoint.port, 0);
        let endpoint = launched.endpoint.clone();
        let stopping = std::time::Instant::now();
        launched.process.shutdown().await?;
        println!(
            "{engine}: ready in {ready:?}, stopped in {:?}, {endpoint:?}",
            stopping.elapsed()
        );
        assert!(
            stopping.elapsed() < launcher.shutdown_grace,
            "{engine} had to be killed"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs Chrome and an X display in DISPLAY"]
async fn chrome_runs_headful() -> Result<(), Box<dyn std::error::Error>> {
    let plan = build_launch_plan(LaunchOptions {
        render_mode: vanta_proto::RenderMode::Headful,
        display: Some(std::env::var("DISPLAY")?),
        ..no_sandbox(EngineKind::Chrome)
    })?;
    let engine = TokioProcessLauncher::from_env().launch(&plan).await?;
    let agent = engine.endpoint.user_agent.clone().unwrap_or_default();
    assert!(!agent.contains("Headless"), "{agent}");
    engine.process.shutdown().await?;
    Ok(())
}
