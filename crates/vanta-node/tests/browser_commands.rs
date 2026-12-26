mod common;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use common::{Driver, Site, chrome_binary, node_config};
use serde_json::{Value, json};
use tempfile::TempDir;
use vanta_node::NodeRuntime;
use vanta_proto::ErrorCode;

struct Fixture {
    browser: Driver,
    site: Site,
    jail: TempDir,
}

async fn open(body: &str, more: Vec<(&'static str, &'static str, String)>) -> Option<Fixture> {
    let chrome = chrome_binary()?;
    let mut pages = vec![(
        "/",
        "text/html; charset=utf-8",
        format!("<!DOCTYPE html><html><head><title>Home</title></head><body>{body}</body></html>"),
    )];
    pages.extend(more);
    let site = Site::start(pages).await;
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
    let browser = Driver::new(&runtime, "s");
    browser.ok("open", json!({ "url": site.url("/") })).await;
    Some(Fixture {
        browser,
        site,
        jail,
    })
}

impl Fixture {
    async fn done(self) {
        self.browser.runtime.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn interaction() {
    let Some(f) = open(
        r#"<style>body{margin:0;height:4000px}</style>
        <input id="text" placeholder="Your name"><input id="box" type="checkbox"><label for="box">Agree</label>
        <select id="one"><option value="a">Apple</option><option value="b">Banana</option></select>
        <select id="many" multiple><option>x</option><option>y</option><option>z</option></select>
        <button id="b" class="go primary" data-kind="cta">Go</button><button disabled id="off">Off</button>
        <div id="pad" style="width:80px;height:80px;background:#ccc" tabindex="0">pad</div>
        <div id="src" draggable="true" style="width:60px;height:60px">src</div><div id="dst" style="width:60px;height:60px">dst</div>
        <input type="file" id="file"><div id="late" style="display:none">late</div>
        <p id="far" style="position:absolute;top:3500px">far</p>
        <script>window.log=[];const on=(id,...t)=>t.forEach(t=>document.getElementById(id).addEventListener(t,e=>{log.push(id+':'+t+(e.key?':'+e.key:''));if(t==='dragover')e.preventDefault()}));
        on('b','click','dblclick');on('pad','mouseenter','focus','keydown','mousedown','mouseup');on('dst','dragover','drop');on('text','input','change');on('one','change');on('box','change');</script>"#,
        vec![],
    )
    .await
    else {
        return;
    };
    let b = &f.browser;
    let log = async || b.eval("log.splice(0).join(' ')").await;

    for target in [
        "#b",
        ".go",
        "button[data-kind=cta]",
        "text=Go",
        "role=button[name=\"Go\"]",
    ] {
        b.ok("click", json!({ "target": target })).await;
        assert_eq!(log().await, "b:click", "{target}");
    }
    b.ok("dblclick", json!({ "target": "#b" })).await;
    assert_eq!(log().await, "b:click b:click b:dblclick");
    let refused = b.run("click", json!({ "target": "#off" })).await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::NotReady);
    let missing = b.run("click", json!({ "target": "#nope" })).await;
    assert_eq!(missing.unwrap_err().code, ErrorCode::NotFound);

    b.ok("fill", json!({ "target": "#text", "value": "one" }))
        .await;
    b.ok("fill", json!({ "target": "#text", "value": "two" }))
        .await;
    b.ok("type", json!({ "target": "#text", "text": " more" }))
        .await;
    assert_eq!(b.eval("text.value").await, "two more");
    b.ok("press", json!({ "key": "Control+a" })).await;
    b.ok("press", json!({ "key": "Backspace" })).await;
    assert_eq!(b.eval("text.value").await, "");
    b.ok("keyboard", json!({ "action": "type", "text": "typed" }))
        .await;
    assert_eq!(b.eval("text.value").await, "typed");
    log().await;

    b.ok("hover", json!({ "target": "#pad" })).await;
    b.ok("focus", json!({ "target": "#pad" })).await;
    b.ok("press", json!({ "key": "Enter" })).await;
    let seen = log().await;
    for event in ["pad:mouseenter", "pad:focus", "pad:keydown:Enter"] {
        assert!(seen.as_str().unwrap().contains(event), "{event} in {seen}");
    }

    b.ok("check", json!({ "target": "#box" })).await;
    b.ok("check", json!({ "target": "#box" })).await;
    assert_eq!(b.eval("box.checked").await, true);
    b.ok("uncheck", json!({ "target": "label=Agree" })).await;
    assert_eq!(b.eval("box.checked").await, false);
    assert_eq!(log().await, "box:change box:change");

    b.ok("select", json!({ "target": "#one", "value": "Banana" }))
        .await;
    assert_eq!(b.eval("one.value").await, "b");
    b.ok("select", json!({ "target": "#many", "value": ["x", "z"] }))
        .await;
    assert_eq!(
        b.eval("[...many.selectedOptions].map(o=>o.value)").await,
        json!(["x", "z"])
    );
    log().await;

    b.ok("drag", json!({ "source": "#src", "target": "#dst" }))
        .await;
    assert!(log().await.as_str().unwrap().contains("dst:drop"));

    f.browser
        .ok(
            "fs",
            json!({ "action": "write", "path": "up.txt", "content": "hello" }),
        )
        .await;
    b.ok("upload", json!({ "target": "#file", "files": ["up.txt"] }))
        .await;
    assert_eq!(b.eval("file.files[0].text()").await, "hello");
    let outside = b
        .run(
            "upload",
            json!({ "target": "#file", "files": ["/etc/passwd"] }),
        )
        .await;
    assert_eq!(outside.unwrap_err().code, ErrorCode::PolicyDenied);

    b.ok("scroll", json!({ "direction": "down", "amount": 700 }))
        .await;
    b.ok("wait", json!({ "fn": "scrollY >= 600" })).await;
    b.ok("scrollintoview", json!({ "target": "#far" })).await;
    assert_eq!(
        b.eval("(r=>r.top>=0&&r.bottom<=innerHeight)(far.getBoundingClientRect())")
            .await,
        true
    );
    b.eval("scrollTo(0,0)").await;
    log().await;

    let at = b
        .eval("(r=>[r.x+5,r.y+5])(pad.getBoundingClientRect())")
        .await;
    b.ok("mouse", json!({ "action": "move", "x": at[0], "y": at[1] }))
        .await;
    b.ok("mouse", json!({ "action": "down" })).await;
    b.ok("mouse", json!({ "action": "up" })).await;
    let seen = log().await;
    assert!(seen.as_str().unwrap().contains("pad:mousedown"), "{seen}");
    f.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inspection_and_waits() {
    let Some(f) = open(
        r#"<h1>Title</h1><button id="b" onclick="console.log('clicked',{n:1})">Press me</button>
        <button id="b2">Second</button><input id="i" value="v"><input type="checkbox" id="c" checked>
        <p id="hidden" style="display:none">hidden</p><p class="row">r1</p><p class="row">r2</p>
        <script>setTimeout(()=>{hidden.style.display='block';hidden.textContent='shown now'},400)</script>"#,
        vec![
            ("/next", "text/html", "<title>Next</title><h1>Next</h1>".into()),
            ("/api", "application/json", r#"{"real":true}"#.into()),
        ],
    )
    .await
    else {
        return;
    };
    let b = &f.browser;

    b.ok("wait", json!({ "target": "#hidden" })).await;
    b.ok("wait", json!({ "text": "shown now" })).await;
    b.ok("wait", json!({ "ms": 20 })).await;
    b.ok("wait", json!({ "url": "**/" })).await;
    b.ok("wait", json!({ "load": "networkidle" })).await;
    let impatient = Driver {
        timeout_ms: 300,
        ..Driver::new(&b.runtime, "s")
    };
    let late = impatient.run("wait", json!({ "target": "#never" })).await;
    assert_eq!(late.unwrap_err().code, ErrorCode::Timeout);

    for (kind, target, expected) in [
        ("visible", "#b", true),
        ("enabled", "#b", true),
        ("checked", "#c", true),
        ("checked", "#i", false),
        ("visible", "#absent", false),
    ] {
        let is = b.run("is", json!({ "kind": kind, "target": target })).await;
        let holds = is.as_ref().is_ok_and(|is| is[kind] == true);
        assert_eq!(holds, expected, "is {kind} {target}: {is:?}");
    }

    let found = b
        .ok(
            "find",
            json!({ "by": "role", "value": "button", "name": "Press me", "action": "click" }),
        )
        .await;
    assert_eq!(found["name"], "Press me");
    let second = b
        .ok(
            "find",
            json!({ "by": "css", "value": ".row", "nth": 1, "action": "text" }),
        )
        .await;
    assert_eq!(second["result"]["text"], "r2");
    assert_eq!(
        b.ok("find", json!({ "by": "text", "value": "Second" }))
            .await["found"],
        true
    );

    assert_eq!(
        b.ok("get", json!({ "kind": "text", "target": "h1" })).await["text"],
        "Title"
    );
    assert_eq!(
        b.ok("get", json!({ "kind": "value", "target": "#i" }))
            .await["value"],
        "v"
    );
    assert_eq!(
        b.ok("get", json!({ "kind": "count", "target": ".row" }))
            .await["count"],
        2
    );
    assert_eq!(
        b.ok("get", json!({ "kind": "url" })).await["url"],
        f.site.url("/")
    );

    let console = b.ok("console", json!({ "clear": true })).await;
    let messages = console["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message["text"].as_str().unwrap().starts_with("clicked")),
        "{console}"
    );
    assert_eq!(b.ok("console", json!({})).await["messages"], json!([]));
    b.eval("void setTimeout(()=>{throw new Error('boom')})")
        .await;
    b.ok("wait", json!({ "ms": 100 })).await;
    let errors = b.ok("errors", json!({})).await;
    assert!(
        errors["errors"][0]["text"]
            .as_str()
            .unwrap()
            .contains("boom"),
        "{errors}"
    );

    b.ok("snapshot", json!({})).await;
    b.eval("void(document.querySelector('h1').textContent='Renamed')")
        .await;
    let diff = b.ok("diff", json!({ "kind": "snapshot" })).await;
    assert_eq!(diff["changed"], true, "{diff}");
    assert!(diff.to_string().contains("Renamed"));

    b.ok("highlight", json!({ "target": "#b" })).await;
    let pdf = b.ok("pdf", json!({})).await;
    let pdf = BASE64.decode(pdf["data_base64"].as_str().unwrap()).unwrap();
    assert!(pdf.starts_with(b"%PDF"));
    b.ok("pdf", json!({ "path": "out/page.pdf" })).await;
    assert!(f.jail.path().join("out/page.pdf").is_file());
    let shot = b
        .ok("screenshot", json!({ "target": "#b", "path": "b.png" }))
        .await;
    assert!(shot["size_bytes"].as_u64().unwrap() > 0);

    let ask = "fetch('/api').then(r=>r.text()).catch(()=>'failed')";
    assert_eq!(b.eval(ask).await, r#"{"real":true}"#);
    b.ok(
        "network",
        json!({ "action": "route", "url": "**/api", "body": { "fake": true } }),
    )
    .await;
    assert_eq!(b.eval(ask).await, r#"{"fake":true}"#);
    b.ok("network", json!({ "action": "unroute" })).await;
    b.ok("network", json!({ "action": "block", "url": "**/api" }))
        .await;
    assert_eq!(b.eval(ask).await, "failed");
    b.ok("network", json!({ "action": "unroute" })).await;
    assert_eq!(f.site.requests_for("/api").len(), 1);
    let requests = b
        .ok("network", json!({ "action": "requests", "filter": "/api" }))
        .await;
    assert_eq!(
        requests["requests"].as_array().unwrap().len(),
        3,
        "{requests}"
    );
    let har = b.ok("network", json!({ "action": "har" })).await;
    assert!(har.to_string().contains("\"entries\""), "{har}");

    assert!(
        b.ok("read", json!({}))
            .await
            .to_string()
            .contains("Renamed")
    );
    b.ok("vitals", json!({})).await;
    b.ok("a11y", json!({})).await;

    b.ok("open", json!({ "url": f.site.url("/next") })).await;
    assert_eq!(b.ok("back", json!({})).await["title"], "Home");
    assert_eq!(b.ok("forward", json!({})).await["title"], "Next");
    b.eval("window.stale=1").await;
    b.ok("reload", json!({})).await;
    assert_eq!(b.eval("typeof stale").await, "undefined");
    let compared = b
        .ok(
            "diff",
            json!({ "kind": "url", "baseline": f.site.url("/"), "url": f.site.url("/next") }),
        )
        .await;
    assert_eq!(compared["changed"], true);
    f.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cookies_storage_headers_and_settings() {
    let Some(f) = open("state", vec![("/echo", "text/html", "echo".into())]).await else {
        return;
    };
    let b = &f.browser;

    b.ok(
        "cookies",
        json!({ "action": "set", "name": "a", "value": "1" }),
    )
    .await;
    b.ok(
        "cookies",
        json!({ "action": "set", "name": "h", "value": "2", "http_only": true }),
    )
    .await;
    assert_eq!(b.eval("document.cookie").await, "a=1");
    let cookies = b.ok("cookies", json!({})).await;
    assert_eq!(cookies["cookies"].as_array().unwrap().len(), 2, "{cookies}");

    for (kind, area) in [("local", "localStorage"), ("session", "sessionStorage")] {
        b.ok(
            "storage",
            json!({ "kind": kind, "action": "set", "key": "k'\"", "value": "v" }),
        )
        .await;
        assert_eq!(b.eval(&format!("{area}.getItem('k\\'\"')")).await, "v");
        let one = b
            .ok(
                "storage",
                json!({ "kind": kind, "action": "get", "key": "k'\"" }),
            )
            .await;
        assert_eq!(one["value"], "v");
        let all = b.ok("storage", json!({ "kind": kind })).await;
        assert_eq!(all["entries"], json!({ "k'\"": "v" }));
    }

    let exported = b
        .ok("state", json!({ "action": "export", "path": "state.json" }))
        .await;
    assert_eq!(exported["path"], "state.json", "{exported}");
    let other = Driver::new(&b.runtime, "other");
    other.ok("open", json!({ "url": "about:blank" })).await;
    other
        .ok("state", json!({ "action": "import", "path": "state.json" }))
        .await;
    assert_eq!(other.eval("location.href").await, f.site.url("/"));
    assert_eq!(other.eval("document.cookie").await, "a=1");
    assert_eq!(
        other
            .eval("localStorage.length+sessionStorage.length")
            .await,
        2
    );

    b.ok("cookies", json!({ "action": "clear" })).await;
    assert_eq!(b.ok("cookies", json!({})).await["cookies"], json!([]));
    b.ok("storage", json!({ "kind": "local", "action": "clear" }))
        .await;
    assert_eq!(b.eval("localStorage.length").await, 0);
    assert_eq!(
        other.eval("localStorage.length").await,
        1,
        "sessions share storage"
    );

    b.ok("headers", json!({ "headers": { "X-Probe": "yes" } }))
        .await;
    b.ok("set", json!({ "setting": "useragent", "value": "Agent/1" }))
        .await;
    b.ok(
        "set",
        json!({ "setting": "viewport", "width": 640, "height": 480 }),
    )
    .await;
    b.ok(
        "set",
        json!({ "setting": "timezone", "value": "Asia/Tokyo" }),
    )
    .await;
    b.ok("set", json!({ "setting": "media", "value": "dark" }))
        .await;
    b.ok(
        "set",
        json!({ "setting": "geo", "latitude": 1.5, "longitude": 2.5 }),
    )
    .await;

    for tab in [false, true] {
        if tab {
            b.ok("tab", json!({ "action": "new" })).await;
        }
        b.ok("open", json!({ "url": f.site.url("/echo") })).await;
        let seen = b
            .eval("[navigator.userAgent,innerWidth,innerHeight,Intl.DateTimeFormat().resolvedOptions().timeZone,matchMedia('(prefers-color-scheme:dark)').matches]")
            .await;
        assert_eq!(
            seen,
            json!(["Agent/1", 640, 480, "Asia/Tokyo", true]),
            "new tab: {tab}"
        );
    }
    let echoes = f.site.requests_for("/echo");
    assert_eq!(echoes.len(), 2);
    assert!(
        echoes
            .iter()
            .all(|request| request.contains("X-Probe: yes")),
        "{echoes:?}"
    );
    b.ok("set", json!({ "setting": "offline", "value": true }))
        .await;
    assert_eq!(
        b.eval("fetch('/echo').then(()=>'up',()=>'down')").await,
        "down"
    );
    b.ok("set", json!({ "setting": "offline", "value": false }))
        .await;
    assert_eq!(
        b.eval("fetch('/echo').then(()=>'up',()=>'down')").await,
        "up"
    );

    b.ok("clipboard", json!({ "action": "write", "text": "héllo" }))
        .await;
    assert_eq!(
        b.ok("clipboard", json!({ "action": "read" })).await["text"],
        "héllo"
    );
    f.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tabs_frames_and_dialogs() {
    let inner = "<title>Inner</title><button onclick=\"this.textContent='pressed'\" style='margin:30px'>inner</button>";
    let Some(f) = open(
        "<iframe id='same' src='/inner' style='margin-left:120px'></iframe><iframe id='cross' style='margin-left:60px'></iframe>
         <script>cross.src=`http://localhost:${location.port}/inner`</script><button id='ask' onclick=\"window.said=prompt('Name?','x')\">ask</button>
         <a id='pop' target='_blank' href='/inner'>pop</a>",
        vec![("/inner", "text/html", inner.into())],
    )
    .await
    else {
        return;
    };
    let b = &f.browser;

    for frame in ["#same", "#cross"] {
        b.ok("frame", json!({ "target": frame })).await;
        assert_eq!(b.eval("document.title").await, "Inner", "{frame}");
        b.ok("click", json!({ "target": "button" })).await;
        assert_eq!(
            b.eval("document.querySelector('button').textContent").await,
            "pressed",
            "{frame}"
        );
        let snapshot = b.ok("snapshot", json!({})).await;
        assert!(
            snapshot["snapshot"].as_str().unwrap().contains("pressed"),
            "{frame}: {snapshot}"
        );
        b.ok("frame", json!({ "target": "main" })).await;
        assert_eq!(b.eval("document.title").await, "Home");
    }

    let clicked = b.ok("click", json!({ "target": "#ask" })).await;
    assert_eq!(clicked["dialog"]["message"], "Name?", "{clicked}");
    let blocked = b.run("eval", json!({ "script": "1" })).await;
    assert_eq!(blocked.unwrap_err().code, ErrorCode::NotReady);
    assert_eq!(
        b.ok("dialog", json!({ "action": "status" })).await["open"],
        true
    );
    b.ok("dialog", json!({ "action": "accept", "text": "Ada" }))
        .await;
    b.ok("wait", json!({ "fn": "window.said === 'Ada'" })).await;
    b.ok("click", json!({ "target": "#ask" })).await;
    b.ok("dialog", json!({ "action": "dismiss" })).await;
    b.ok("wait", json!({ "fn": "window.said === null" })).await;

    let tabs = async || b.ok("tab", json!({ "action": "list" })).await["tabs"].take();
    b.ok("click", json!({ "target": "#pop" })).await;
    b.ok("wait", json!({ "ms": 300 })).await;
    let open = tabs().await;
    assert_eq!(open.as_array().unwrap().len(), 2, "{open}");
    assert_eq!(open[0]["active"], true);
    b.ok("tab", json!({ "action": "switch", "index": 1 })).await;
    assert_eq!(b.eval("document.title").await, "Inner");
    b.ok("tab", json!({ "action": "new", "url": f.site.url("/") }))
        .await;
    assert_eq!(b.eval("document.title").await, "Home");
    let refused = b
        .run(
            "tab",
            json!({ "action": "new", "url": "http://169.254.169.254/" }),
        )
        .await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::SsrfBlocked);
    assert_eq!(tabs().await.as_array().unwrap().len(), 3);
    b.ok("tab", json!({ "action": "close" })).await;
    b.ok("tab", json!({ "action": "close", "index": 0 })).await;
    let open = tabs().await;
    assert_eq!(open.as_array().unwrap().len(), 1, "{open}");
    assert_eq!(b.eval("document.title").await, "Inner");

    b.ok("tab", json!({ "action": "close" })).await;
    assert_eq!(b.eval("location.href").await, "about:blank");

    b.ok("open", json!({ "url": f.site.url("/") })).await;
    b.eval("void window.open('/inner')").await;
    b.ok("wait", json!({ "ms": 300 })).await;
    b.ok("tab", json!({ "action": "switch", "index": 1 })).await;
    assert_eq!(b.eval("document.title").await, "Inner");
    b.eval("void setTimeout(()=>window.close(), 50)").await;
    b.ok("wait", json!({ "ms": 400 })).await;
    assert_eq!(b.eval("document.title").await, "Home");
    f.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn debugging_downloads_webmcp_and_computer() {
    let Some(f) = open(
        r#"<a id="dl" href="/file.bin" download="file.bin">get</a><button onclick="document.title='hit'" style="position:fixed;left:0;top:200px;width:90px;height:90px">x</button>
        <script>navigator.modelContext?.registerTool({name:'add',description:'adds',inputSchema:{type:'object'},execute:async({a,b})=>({sum:a+b})})</script>"#,
        vec![("/file.bin", "application/octet-stream", "payload".into())],
    )
    .await
    else {
        return;
    };
    let b = &f.browser;

    b.ok("trace", json!({ "action": "start" })).await;
    b.eval("document.body.offsetWidth").await;
    let trace = b
        .ok("trace", json!({ "action": "stop", "path": "trace.json" }))
        .await;
    assert!(trace["size_bytes"].as_u64().unwrap() > 100, "{trace}");
    b.ok("profiler", json!({ "action": "start" })).await;
    b.eval("(()=>{let n=0;for(let i=0;i<1e6;i++)n+=i;return n})()")
        .await;
    let profile = b.ok("profiler", json!({ "action": "stop" })).await;
    let profile = std::fs::read_to_string(f.jail.path().join(profile["path"].as_str().unwrap()));
    assert!(profile.unwrap().contains("\"nodes\""));

    let saved = b
        .ok("download", json!({ "target": "#dl", "path": "got.bin" }))
        .await;
    assert_eq!(
        std::fs::read(f.jail.path().join("got.bin")).unwrap(),
        b"payload",
        "{saved}"
    );

    b.ok("webmcp", json!({ "action": "enable" })).await;
    let tools = b.ok("webmcp", json!({ "action": "list" })).await;
    assert_eq!(tools["tools"][0]["name"], "add", "{tools}");
    let sum = b
        .ok(
            "webmcp",
            json!({ "action": "call", "tool": "add", "input": { "a": 2, "b": 3 } }),
        )
        .await;
    assert_eq!(sum["result"]["sum"], 5, "{sum}");

    b.ok("computer", json!({ "action": "click", "x": 40, "y": 240 }))
        .await;
    assert_eq!(b.eval("document.title").await, "hit");
    f.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_and_batches_drive_the_browser() {
    let Some(f) = open(
        "<button id='b' onclick='document.title=\"done\"'>b</button>",
        vec![],
    )
    .await
    else {
        return;
    };
    let b = &f.browser;
    let run = b
        .ok(
            "run",
            json!({ "script": "hb.click('#b'); return hb.get('title').title" }),
        )
        .await;
    assert_eq!(run["ok"], true, "{run}");
    assert_eq!(run["value_json"], "\"done\"");
    let batch = b
        .ok(
            "batch",
            json!({ "steps": [
            { "command": "eval", "args": { "script": "40+2" } },
            { "command": "fs", "args": { "action": "list" } },
        ] }),
        )
        .await;
    assert_eq!(batch["results"][0]["value"], Value::from(42), "{batch}");
    let nested = b
        .ok(
            "batch",
            json!({ "steps": [{ "command": "batch", "args": { "steps": [] } }] }),
        )
        .await;
    assert_eq!(nested["ok"], false);
    f.done().await;
}
