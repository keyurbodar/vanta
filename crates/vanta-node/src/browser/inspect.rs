use super::args::{
    TARGET, field, flag, invalid, not_ready, number, required, target, text, unknown_action,
    unsigned,
};
use super::diff::diff_lines;
use super::events::{Fulfillment, RequestRecord, Route, glob_match};
use super::locator::{Target, by_kind, parse_target, role_named};
use super::page::Page;
use base64::Engine as _;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use vanta_proto::{ErrorCode, VantaError};

const NAV_READY_TIMEOUT: Duration = Duration::from_secs(5);
const NAV_POLL: Duration = Duration::from_millis(50);
const NETWORK_IDLE: Duration = Duration::from_millis(500);

impl Page<'_> {
    pub(super) async fn open(&self, url: &str) -> Result<Value, VantaError> {
        let gate = &self.session.gate;
        if self.session.is_live() {
            gate.check_destination(url).await?;
        } else {
            gate.policy().check_url(url)?;
        }
        self.session.leave_frames();
        let started = Instant::now();
        let navigation = self.input("Page.navigate", json!({ "url": url })).await?;
        if let Some(error) = navigation["errorText"].as_str().filter(|e| !e.is_empty()) {
            if error.ends_with("ERR_ACCESS_DENIED")
                && let Some(refusal) = self.session.observed.blocked_since(started)
            {
                return Err(refusal);
            }

            if navigation["isDownload"] != true {
                return Err(VantaError::with_detail(
                    ErrorCode::TransportFailed,
                    "navigation failed",
                    error,
                ));
            }
        }
        let (url, title) = self.document_ready(url).await?;
        Ok(json!({
            "url": url,
            "title": title,
            "engine": self.session.config.engine,
        }))
    }

    async fn document_ready(&self, requested: &str) -> Result<(String, String), VantaError> {
        let deadline =
            Instant::now() + NAV_READY_TIMEOUT.min(Duration::from_millis(self.timeout_ms));
        let (mut url, mut title) = (requested.to_owned(), String::new());
        loop {
            let state = self
                .eval_in_tab(
                    "({readyState:document.readyState,href:window.location.href,title:document.title})",
                )
                .await;
            if let Ok(state) = state {
                if let Some(href) = state["href"].as_str() {
                    url = href.to_owned();
                }
                if let Some(name) = state["title"].as_str() {
                    title = name.to_owned();
                }
                let arrived = requested == "about:blank" || url != "about:blank";
                if state["readyState"] == "complete" && arrived {
                    return Ok((url, title));
                }
            }
            if Instant::now() >= deadline {
                return Ok((url, title));
            }
            tokio::time::sleep(NAV_POLL).await;
        }
    }

    async fn eval_in_tab(&self, expression: &str) -> Result<Value, VantaError> {
        let mut result = self
            .call(
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true }),
            )
            .await?;
        if result.get("exceptionDetails").is_some() {
            return Err(not_ready("document is not ready"));
        }
        Ok(result["result"]["value"].take())
    }

    pub(super) async fn history(&self, delta: i64) -> Result<Value, VantaError> {
        let history = self.call("Page.getNavigationHistory", json!({})).await?;
        let current = history["currentIndex"].as_i64().unwrap_or(0);
        let entries = history["entries"].as_array().cloned().unwrap_or_default();
        let entry_at = |index: i64| usize::try_from(index).ok().and_then(|i| entries.get(i));
        let Some(entry) = entry_at(current + delta) else {
            return Ok(json!({
                "navigated": false,
                "url": entry_at(current).map(|entry| &entry["url"]),
            }));
        };
        self.session.leave_frames();
        self.input(
            "Page.navigateToHistoryEntry",
            json!({ "entryId": entry["id"] }),
        )
        .await?;
        let committed = self
            .poll_until("the history entry to load", || async {
                let now = self.call("Page.getNavigationHistory", json!({})).await?;
                Ok((now["currentIndex"].as_i64() == Some(current + delta)).then_some(()))
            })
            .await;
        committed?;
        let (url, title) = self
            .document_ready(entry["url"].as_str().unwrap_or("about:blank"))
            .await?;
        Ok(json!({ "navigated": true, "url": url, "title": title }))
    }

    pub(super) async fn reload(&self, args: &Value) -> Result<Value, VantaError> {
        const LOADED_AT: &str = "performance.timeOrigin";
        self.session.leave_frames();
        let before = self.eval_in_tab(LOADED_AT).await.unwrap_or(Value::Null);
        self.input(
            "Page.reload",
            json!({ "ignoreCache": flag(args, &["ignore_cache", "ignoreCache"]) }),
        )
        .await?;
        if before.is_number() {
            self.poll_until("the page to reload", || async {
                Ok((self.eval_in_tab(LOADED_AT).await? != before).then_some(()))
            })
            .await?;
        }
        let (url, title) = self.document_ready("about:blank").await?;
        Ok(json!({ "reloaded": true, "url": url, "title": title }))
    }

    pub(super) async fn snapshot(&self, args: &Value) -> Result<Value, VantaError> {
        let options = serde_json::from_value(json!({
            "interactive_only": flag(args, &["interactive", "interactive_only", "i"]),
            "compact": flag(args, &["compact", "c"]),
            "max_depth": unsigned(args, &["depth", "max_depth", "maxDepth", "d"]),
            "selector": text(args, &["selector", "s"]),
            "include_refs": field(args, &["include_refs", "refs"])
                .and_then(Value::as_bool)
                .unwrap_or(true),
        }))
        .map_err(|error| invalid(format!("invalid snapshot options: {error}")))?;
        let snapshot = self
            .session
            .driver
            .snapshot(self.dom_session(), &options)
            .await?;
        let diff = flag(args, &["diff"]).then(|| json!(snapshot.diff));
        Ok(json!({
            "snapshot": snapshot.text,
            "diff": diff,
            "node_count": snapshot.node_count,
            "ref_count": snapshot.ref_count,
        }))
    }

    pub(super) async fn diff(&self, args: &Value) -> Result<Value, VantaError> {
        match text(args, &["kind"]).unwrap_or("snapshot") {
            "snapshot" => {
                let baseline = text(args, &["baseline"])
                    .map(str::to_owned)
                    .or_else(|| self.session.driver.last_snapshot(self.dom_session()))
                    .ok_or_else(|| {
                        not_ready("no earlier snapshot to compare with; pass 'baseline'")
                    })?;
                let now = self.snapshot(args).await?;
                Ok(diff_lines(
                    &baseline,
                    now["snapshot"].as_str().unwrap_or_default(),
                ))
            }
            "url" => {
                let first = required(args, &["baseline", "url1", "from"])?;
                let second = required(args, &["url", "url2", "to"])?;
                let mut snapshots = Vec::with_capacity(2);
                for url in [first, second] {
                    self.open(url).await?;

                    let page = Page::new(self.session, self.timeout_ms);
                    snapshots.push(text_of(&page.snapshot(args).await?["snapshot"]));
                }
                Ok(diff_lines(&snapshots[0], &snapshots[1]))
            }
            other => Err(invalid(format!(
                "unsupported diff kind '{other}' (expected snapshot or url)"
            ))),
        }
    }

    pub(super) async fn get(&self, args: &Value) -> Result<Value, VantaError> {
        let kind = text(args, &["kind", "what"]).unwrap_or("url");
        let selected = text(args, TARGET);
        let value = match (kind, selected) {
            ("url", _) => self.eval("window.location.href").await?,
            ("title", _) => self.eval("document.title").await?,
            ("text", None) => {
                self.eval("document.body ? document.body.innerText : ''")
                    .await?
            }
            ("html", None) => {
                self.eval("document.documentElement ? document.documentElement.outerHTML : ''")
                    .await?
            }
            ("count", Some(target)) => json!(self.count(&parse_target(target)?).await?),
            ("text" | "html" | "value" | "attr" | "box" | "styles", Some(target)) => {
                let element = self.resolve(target).await?;
                let (body, extra) = match kind {
                    "text" => ("return el.innerText??el.textContent", Value::Null),
                    "html" => ("return el.innerHTML", Value::Null),
                    "value" => (
                        "return 'value' in el?el.value:fail('invalid_argument','element has no value')",
                        Value::Null,
                    ),
                    "attr" => (
                        "return el.getAttribute(a)",
                        json!(required(args, &["attr", "name"])?),
                    ),
                    "box" => (
                        "const r=el.getBoundingClientRect();return{x:r.x,y:r.y,width:r.width,height:r.height}",
                        Value::Null,
                    ),
                    _ => (
                        "const s=getComputedStyle(el);return Object.fromEntries([...(a?[a]:s)].map(k=>[k,s.getPropertyValue(k)]))",
                        json!(text(args, &["property", "attr"])),
                    ),
                };
                self.on_element(&element, body, extra).await?
            }
            ("value" | "attr" | "count" | "box" | "styles", None) => {
                return Err(invalid(format!("'get {kind}' needs a 'target'")));
            }
            _ => {
                return Err(invalid(format!(
                    "unsupported get kind '{kind}' (expected text, html, value, attr, title, url, count, box, styles)"
                )));
            }
        };
        Ok(json!({ kind: value }))
    }

    pub(super) async fn is(&self, args: &Value) -> Result<Value, VantaError> {
        let kind = required(args, &["kind", "state"])?;
        let result = self.has_state(target(args)?, kind).await?;
        Ok(json!({ "kind": kind, "result": result, kind: result }))
    }

    async fn has_state(&self, target: &str, kind: &str) -> Result<bool, VantaError> {
        let body = match kind {
            "visible" | "hidden" => {
                "const r=el.getBoundingClientRect();return el.checkVisibility({visibilityProperty:true})&&r.width>0&&r.height>0"
            }
            "enabled" | "disabled" => {
                "return !(el.matches(':disabled')||el.getAttribute('aria-disabled')==='true')"
            }
            "checked" => {
                "const f=el.tagName==='LABEL'&&el.control||el;return f.checked===true||f.getAttribute('aria-checked')==='true'"
            }
            other => {
                return Err(invalid(format!(
                    "unknown state '{other}' (expected visible, hidden, enabled, disabled, checked)"
                )));
            }
        };
        let negated = matches!(kind, "hidden" | "disabled");
        let holds = match self.resolve(target).await {
            Ok(element) => self.on_element(&element, body, Value::Null).await,
            Err(error) => Err(error),
        };
        match holds {
            Ok(value) => Ok((value == true) != negated),

            Err(error)
                if error.code == ErrorCode::NotFound && matches!(kind, "visible" | "hidden") =>
            {
                Ok(negated)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn find(&self, args: &Value) -> Result<Value, VantaError> {
        let by = required(args, &["by"])?;
        let value = required(args, &["value"])?;
        let exact = flag(args, &["exact"]);
        let quoted = if exact {
            format!("\"{value}\"")
        } else {
            value.to_owned()
        };
        let mut wanted = match by {
            "role" if text(args, &["name"]).is_some() => {
                role_named(value, text(args, &["name"]), exact)
            }
            "role" | "css" | "selector" | "xpath" | "first" | "last" | "nth" => by_kind(
                if matches!(by, "first" | "last" | "nth") {
                    "css"
                } else {
                    by
                },
                value,
            )?
            .ok_or_else(|| invalid("unreachable locator kind"))?,
            _ => by_kind(by, &quoted)?.ok_or_else(|| {
                invalid(format!(
                    "unknown locator '{by}' (expected role, text, label, placeholder, alt, title, testid, css, xpath, first, last, nth)"
                ))
            })?,
        };
        let count = self.count(&wanted).await?;
        if count == 0 {
            return Err(VantaError::new(
                ErrorCode::NotFound,
                format!("no element found by {by} '{value}'"),
            ));
        }
        let nth = match by {
            "last" => Some(count - 1),
            _ => {
                unsigned(args, &["nth", "index"]).map(|n| usize::try_from(n).unwrap_or(usize::MAX))
            }
        };
        if let Some(nth) = nth {
            wanted = match wanted {
                Target::Query { list, .. } => Target::Query { list, index: nth },
                Target::Semantic { locator, .. } => Target::Semantic {
                    locator: json!({ "Nth": { "inner": locator, "index": nth } }),
                    fallback: None,
                },
                other => other,
            };
        }
        let element = self.resolve_target(&wanted).await?;
        let mut found = json!({
            "found": true,
            "count": count,
            "role": element.role,
            "name": element.name,
        });
        if let Some(action) = text(args, &["action"]) {
            found["action"] = json!(action);
            found["result"] = self.act(&element, action, args).await?;
        }
        Ok(found)
    }

    pub(super) async fn wait(&self, args: &Value) -> Result<Value, VantaError> {
        let started = Instant::now();
        let target = text(args, TARGET);
        let ms = unsigned(args, &["ms", "time"])
            .or_else(|| target.and_then(|target| target.parse().ok()));
        let what = if let Some(ms) = ms {
            if ms > self.timeout_ms {
                return Err(invalid(format!(
                    "cannot wait {ms} ms within a {} ms timeout",
                    self.timeout_ms
                )));
            }
            tokio::time::sleep(Duration::from_millis(ms)).await;
            "time"
        } else if let Some(target) = target {
            let state = text(args, &["state"]).unwrap_or("visible");
            self.poll_until(&format!("'{target}' to be {state}"), || async {
                let holds = match state {
                    "attached" | "detached" => {
                        let count = self.count(&parse_target(target)?).await?;
                        (count > 0) == (state == "attached")
                    }
                    _ => match self.has_state(target, state).await {
                        Ok(holds) => holds,
                        Err(error) if error.code == ErrorCode::NotFound => false,
                        Err(error) => return Err(error),
                    },
                };
                Ok(holds.then_some(()))
            })
            .await?;
            "selector"
        } else if let Some(wanted) = text(args, &["text"]) {
            let script = format!("!!document.body?.innerText.includes({})", json!(wanted));
            self.poll_until(&format!("text '{wanted}'"), || async {
                Ok((self.eval(&script).await? == true).then_some(()))
            })
            .await?;
            "text"
        } else if let Some(pattern) = text(args, &["url"]) {
            self.poll_until(&format!("URL '{pattern}'"), || async {
                let url = self.eval("location.href").await?;
                Ok(glob_match(pattern, url.as_str().unwrap_or_default()).then_some(()))
            })
            .await?;
            "url"
        } else if let Some(state) = text(args, &["load", "load_state"]) {
            let ready = match state {
                "load" | "networkidle" => "document.readyState==='complete'",
                "domcontentloaded" => "document.readyState!=='loading'",
                other => {
                    return Err(invalid(format!(
                        "unknown load state '{other}' (expected load, domcontentloaded, networkidle)"
                    )));
                }
            };
            self.poll_until(state, || async {
                let settled = state != "networkidle"
                    || self
                        .session
                        .observed
                        .network_idle_for(self.tab.as_deref())
                        .is_some_and(|idle| idle >= NETWORK_IDLE);
                Ok((settled && self.eval(ready).await? == true).then_some(()))
            })
            .await?;
            "load"
        } else if let Some(condition) = text(args, &["fn", "function"]) {
            self.poll_until("the condition", || async {
                let value = self.eval(&format!("!!({condition})")).await?;
                Ok((value == true).then_some(()))
            })
            .await?;
            "fn"
        } else {
            return Err(invalid(
                "wait needs one of 'selector', 'text', 'url', 'load', 'fn', or 'ms'",
            ));
        };
        Ok(json!({
            "waited": true,
            "for": what,
            "elapsed_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        }))
    }

    pub(super) async fn highlight(&self, args: &Value) -> Result<Value, VantaError> {
        self.call_dom("Overlay.enable", json!({})).await?;
        let Some(target) = text(args, TARGET) else {
            self.call_dom("Overlay.hideHighlight", json!({})).await?;
            return Ok(json!({ "highlighted": false }));
        };
        let element = self.resolve(target).await?;
        self.scroll_into_view(&element).await?;
        self.call_dom(
            "Overlay.highlightNode",
            json!({
                "objectId": element.object_id,
                "highlightConfig": {
                    "showInfo": true,
                    "contentColor": { "r": 111, "g": 168, "b": 220, "a": 0.45 },
                    "borderColor": { "r": 255, "g": 80, "b": 80, "a": 0.9 },
                },
            }),
        )
        .await?;
        Ok(json!({ "highlighted": true, "role": element.role, "name": element.name }))
    }

    pub(super) async fn screenshot(&self, args: &Value) -> Result<Value, VantaError> {
        let format = text(args, &["format"]).unwrap_or("png");
        if !matches!(format, "png" | "jpeg" | "webp") {
            return Err(invalid(format!("unsupported screenshot format '{format}'")));
        }
        let mut params = json!({ "format": format });
        if let Some(quality) = unsigned(args, &["quality"]) {
            params["quality"] = json!(quality.min(100));
        }
        if let Some(target) = text(args, TARGET) {
            let element = self.resolve(target).await?;
            let (x, y) = self.actionable_point(&element, false).await?;
            let size = self
                .on_element(
                    &element,
                    "const r=el.getBoundingClientRect();return{w:r.width,h:r.height}",
                    Value::Null,
                )
                .await?;
            let (w, h) = (
                size["w"].as_f64().unwrap_or(1.0),
                size["h"].as_f64().unwrap_or(1.0),
            );

            let scroll = self.eval_in_tab("({x:scrollX,y:scrollY})").await?;
            params["clip"] = json!({
                "x": x - w / 2.0 + scroll["x"].as_f64().unwrap_or(0.0),
                "y": y - h / 2.0 + scroll["y"].as_f64().unwrap_or(0.0),
                "width": w,
                "height": h,
                "scale": 1,
            });
        } else if flag(args, &["full_page", "fullPage"]) {
            let metrics = self.call("Page.getLayoutMetrics", json!({})).await?;
            let size = &metrics["cssContentSize"];
            params["captureBeyondViewport"] = json!(true);
            if size["width"].is_number() {
                params["clip"] = json!({
                    "x": 0, "y": 0, "width": size["width"], "height": size["height"], "scale": 1,
                });
            }
        }
        let shot = self.call("Page.captureScreenshot", params).await?;
        let data = shot["data"].as_str().ok_or_else(|| {
            VantaError::new(ErrorCode::Internal, "browser returned no image data")
        })?;
        let mut output = self.deliver(args, data)?;
        output["format"] = json!(format);
        Ok(output)
    }

    pub(super) async fn pdf(&self, args: &Value) -> Result<Value, VantaError> {
        let mut params = json!({
            "printBackground": field(args, &["print_background", "background"])
                .and_then(Value::as_bool)
                .unwrap_or(true),
            "landscape": flag(args, &["landscape"]),
            "preferCSSPageSize": flag(args, &["prefer_css_page_size"]),
        });
        for (name, key) in [
            ("scale", "scale"),
            ("paper_width", "paperWidth"),
            ("paper_height", "paperHeight"),
        ] {
            if let Some(value) = number(args, &[name, key]) {
                params[key] = json!(value);
            }
        }
        if let Some(ranges) = text(args, &["pages", "page_ranges"]) {
            params["pageRanges"] = json!(ranges);
        }
        let printed = self.call("Page.printToPDF", params).await?;
        let data = printed["data"]
            .as_str()
            .ok_or_else(|| VantaError::new(ErrorCode::Internal, "browser returned no PDF data"))?;
        let mut output = self.deliver(args, data)?;
        output["format"] = json!("pdf");
        Ok(output)
    }

    pub(super) async fn read(&self, args: &Value) -> Result<Value, VantaError> {
        const READ: &str = "const e=el.cloneNode(true);e.querySelectorAll('script,style,noscript,nav,footer,aside,[hidden],[aria-hidden=true]').forEach(n=>n.remove());\
            const out=[],push=t=>{t=t.replace(/\\s+/g,' ').trim();if(t)out.push(t)};\
            const inline=n=>[...n.childNodes].map(c=>c.nodeType===3?c.data:c.nodeType!==1?'':c.tagName==='A'&&c.href?'['+c.textContent.trim()+']('+c.href+')':c.tagName==='IMG'?(c.alt?'!['+c.alt+']('+c.src+')':''):c.tagName==='BR'?' ':c.tagName==='CODE'?'`'+c.textContent+'`':inline(c)).join('');\
            const BLOCK='address,article,blockquote,details,div,dl,fieldset,figure,form,h1,h2,h3,h4,h5,h6,header,hr,li,main,ol,p,pre,section,table,ul';\
            const walk=n=>{const t=n.tagName;let run=[];const flush=()=>{if(run.length){const s=document.createElement('span');s.append(...run.map(r=>r.cloneNode(true)));push(inline(s));run=[]}};\
              if(/^H[1-6]$/.test(t))return push('#'.repeat(+t[1])+' '+inline(n));\
              if(t==='PRE')return void out.push('```\\n'+n.textContent.trimEnd()+'\\n```');\
              if(t==='LI'&&!n.querySelector(BLOCK))return push('- '+inline(n));\
              if(t==='TR')return push([...n.cells].map(c=>inline(c).trim()).join(' | '));\
              if(t==='BLOCKQUOTE')return push('> '+inline(n));\
              for(const c of n.childNodes){if(c.nodeType===1&&(c.matches(BLOCK+',tr,tbody,thead,tfoot')||c.querySelector(BLOCK))){flush();walk(c)}else run.push(c)}flush()};\
            walk(e);return{title:document.title,url:location.href,markdown:out.join('\\n\\n')}";
        let element = match text(args, TARGET) {
            Some(target) => self.resolve(target).await?,
            None => match self.resolve("css=main, article, [role=main]").await {
                Ok(main) => main,
                Err(error) if error.code == ErrorCode::NotFound => self.resolve("css=body").await?,
                Err(error) => return Err(error),
            },
        };
        self.on_element(&element, READ, Value::Null).await
    }

    pub(super) async fn vitals(&self) -> Result<Value, VantaError> {
        self.eval(
            "(async()=>{const seen=t=>new Promise(r=>{let all=[];try{const o=new PerformanceObserver(l=>all.push(...l.getEntries()));\
               o.observe({type:t,buffered:true,...(t==='event'?{durationThreshold:16}:{})});setTimeout(()=>{all.push(...o.takeRecords());o.disconnect();r(all)},100)}catch{r([])}});\
             const [lcp,cls,ev]=await Promise.all(['largest-contentful-paint','layout-shift','event'].map(seen));\
             const nav=performance.getEntriesByType('navigation')[0],fcp=performance.getEntriesByName('first-contentful-paint')[0];\
             let worst=0,sum=0,start=0,last=0;for(const s of cls){if(s.hadRecentInput)continue;\
               if(s.startTime-last>1000||s.startTime-start>5000){sum=0;start=s.startTime}sum+=s.value;last=s.startTime;worst=Math.max(worst,sum)}\
             const inp=ev.filter(e=>e.interactionId).map(e=>e.duration);\
             return{ttfb_ms:nav?nav.responseStart:null,fcp_ms:fcp?fcp.startTime:null,lcp_ms:lcp.length?lcp.at(-1).startTime:null,cls:worst,inp_ms:inp.length?Math.max(...inp):null,\
               dom_content_loaded_ms:nav?nav.domContentLoadedEventEnd:null,load_ms:nav?nav.loadEventEnd:null}})()",
        )
        .await
    }

    pub(super) async fn a11y(&self) -> Result<Value, VantaError> {
        self.eval(
            "(()=>{const out=[],add=(rule,el)=>out.push({rule,html:el.outerHTML.slice(0,200)});\
             const named=e=>!!(e.getAttribute('aria-label')||e.getAttribute('aria-labelledby')||e.title||(e.innerText||'').trim()||e.querySelector('img[alt]:not([alt=\"\"]),svg title'));\
             if(!document.documentElement.lang)add('html-has-lang',document.documentElement.cloneNode());\
             if(!document.title)add('document-title',document.documentElement.cloneNode());\
             document.querySelectorAll('img:not([alt]):not([role=presentation]):not([aria-hidden=true])').forEach(e=>add('image-alt',e));\
             document.querySelectorAll('button,[role=button],a[href]').forEach(e=>named(e)||add(e.tagName==='A'?'link-name':'button-name',e));\
             document.querySelectorAll('input:not([type=hidden]):not([type=submit]):not([type=button]):not([type=reset]):not([type=image]),select,textarea').forEach(e=>e.labels?.length||e.getAttribute('aria-label')||e.getAttribute('aria-labelledby')||e.title||add('label',e));\
             const ids={};document.querySelectorAll('[id]').forEach(e=>{if(ids[e.id])add('duplicate-id',e);ids[e.id]=1});\
             return{violations:out,violation_count:out.length}})()",
        )
        .await
    }

    pub(super) async fn network(&self, args: &Value) -> Result<Value, VantaError> {
        let observed = &self.session.observed;
        let pattern = || required(args, &["pattern", "url"]);
        match text(args, &["action"]).unwrap_or("requests") {
            "requests" | "list" => {
                let filter = text(args, &["filter", "pattern"]);
                let requests: Vec<Value> = observed
                    .requests()
                    .iter()
                    .filter(|record| filter.is_none_or(|f| glob_match(f, &record.url)))
                    .map(|record| {
                        json!({
                            "url": record.url,
                            "method": record.method,
                            "type": record.resource_type,
                            "status": record.status,
                            "mime_type": record.mime_type,
                            "error": record.error,
                        })
                    })
                    .collect();
                if flag(args, &["clear"]) {
                    observed.clear_requests();
                }
                Ok(json!({ "requests": requests }))
            }
            "clear" => {
                observed.clear_requests();
                Ok(json!({ "cleared": true }))
            }
            action @ ("route" | "intercept" | "mock" | "block" | "abort") => {
                if !self.session.gates_whole_browser() {
                    return Err(VantaError::unsupported(
                        self.session.config.engine,
                        "network routes",
                    ));
                }
                let pattern = pattern()?.to_owned();
                let body = field(args, &["body"]);
                let aborts = matches!(action, "block" | "abort") || flag(args, &["abort"]);
                if !aborts && body.is_none() {
                    return Err(invalid("a route needs a 'body' to answer with, or 'abort'"));
                }
                let fulfill = body.filter(|_| !aborts).map(|body| {
                    let (bytes, default_type) = match body {
                        Value::String(text) => (text.clone(), "text/plain; charset=utf-8"),
                        other => (other.to_string(), "application/json"),
                    };
                    Fulfillment {
                        status: unsigned(args, &["status"])
                            .and_then(|s| u16::try_from(s).ok())
                            .filter(|s| (200..600).contains(s))
                            .unwrap_or(200),
                        content_type: text(args, &["content_type", "contentType"])
                            .unwrap_or(default_type)
                            .to_owned(),
                        body_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                    }
                });
                let mut routes = observed.routes.lock();
                routes.retain(|route| route.pattern != pattern);
                routes.push(Route { pattern, fulfill });
                Ok(json!({ "routes": routes.len() }))
            }
            "unroute" => {
                let mut routes = observed.routes.lock();
                match text(args, &["pattern", "url"]) {
                    Some(pattern) => routes.retain(|route| route.pattern != pattern),
                    None => routes.clear(),
                }
                Ok(json!({ "routes": routes.len() }))
            }
            "har" | "export" => {
                let har = json!({ "log": {
                    "version": "1.2",
                    "creator": { "name": "vanta", "version": env!("CARGO_PKG_VERSION") },
                    "entries": observed.requests().iter().map(har_entry).collect::<Vec<_>>(),
                }});
                self.save_json(args, "har", har)
            }
            "to_flow" | "record_flow" => {
                let name = text(args, &["name", "flow_name"]).unwrap_or("recorded-flow");
                let entries: Vec<vanta_flow_core::HarCaptureEntry> = observed
                    .requests()
                    .iter()
                    .map(|r| {
                        let headers: Vec<vanta_flow_core::FlowHeader> = r
                            .request_headers
                            .as_object()
                            .into_iter()
                            .flatten()
                            .filter_map(|(k, v)| {
                                Some(vanta_flow_core::FlowHeader {
                                    name: k.clone(),
                                    value: v.as_str()?.to_owned(),
                                })
                            })
                            .collect();
                        vanta_flow_core::HarCaptureEntry {
                            method: r.method.clone(),
                            url: r.url.clone(),
                            headers,
                            body: None,
                            status: r.status.and_then(|s| u16::try_from(s).ok()),
                            resource_type: (!r.resource_type.is_empty())
                                .then(|| r.resource_type.clone()),
                            timestamp_ms: Some((r.wall_time * 1_000.0) as i64),
                        }
                    })
                    .collect();
                let typed: Vec<vanta_flow_core::TypedInput> = args["typed_inputs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| {
                        Some(vanta_flow_core::TypedInput {
                            name: v["name"]
                                .as_str()
                                .or_else(|| v["param_name"].as_str())?
                                .to_owned(),
                            value: v["value"].as_str()?.to_owned(),
                        })
                    })
                    .collect();
                let flow = vanta_flow_core::build_flow_from_capture(name, &entries, &typed)?;
                let value = serde_json::to_value(&flow).map_err(|err| {
                    VantaError::with_detail(
                        ErrorCode::Internal,
                        "failed to serialize FlowSpec",
                        err.to_string(),
                    )
                })?;
                self.save_json(args, "flow", value)
            }
            "bandwidth" => {
                let mut bw = observed.bandwidth.lock();
                if let Some(v) = args["block_ads"].as_bool() {
                    bw.block_ads = v;
                }
                if let Some(v) = args["block_images"].as_bool() {
                    bw.block_images = v;
                }
                if let Some(v) = args["block_media"].as_bool() {
                    bw.block_media = v;
                }
                if let Some(v) = args["block_stylesheets"].as_bool() {
                    bw.block_stylesheets = v;
                }
                Ok(json!({
                    "block_ads": bw.block_ads,
                    "block_images": bw.block_images,
                    "block_media": bw.block_media,
                    "block_stylesheets": bw.block_stylesheets,
                }))
            }
            "downloads" => {
                let list: Vec<Value> = observed
                    .downloads
                    .lock()
                    .iter()
                    .map(|d| {
                        json!({
                            "guid": d.guid,
                            "url": d.url,
                            "filename": d.suggested_filename,
                            "state": d.state,
                            "total_bytes": d.total_bytes,
                            "received_bytes": d.received_bytes,
                        })
                    })
                    .collect();
                Ok(json!({ "downloads": list, "count": list.len() }))
            }
            other => Err(unknown_action(
                "network",
                other,
                "requests, clear, route, block, unroute, har, to_flow, bandwidth, downloads",
            )),
        }
    }

    pub(super) fn save_json(
        &self,
        args: &Value,
        name: &str,
        value: Value,
    ) -> Result<Value, VantaError> {
        match text(args, &["path", "output_path"]) {
            None => Ok(json!({ name: value })),
            Some(path) => {
                let entry = self.session.fs.write(path, value.to_string().as_bytes())?;
                Ok(json!({ "path": entry.path, "size_bytes": entry.size_bytes }))
            }
        }
    }

    pub(super) async fn trace(&self, args: &Value) -> Result<Value, VantaError> {
        match required(args, &["action"])? {
            "start" => {
                let categories = text(args, &["categories"]).unwrap_or(
                    "devtools.timeline,v8.execute,disabled-by-default-devtools.timeline,blink.user_timing,loading",
                );
                self.call_browser(
                    "Tracing.start",
                    json!({
                        "transferMode": "ReturnAsStream",
                        "traceConfig": { "includedCategories": categories.split(',').collect::<Vec<_>>() },
                    }),
                )
                .await?;
                Ok(json!({ "tracing": true }))
            }
            "stop" => {
                let mut events = self.session.transport.subscribe_events();
                self.call_browser("Tracing.end", json!({})).await?;
                let complete = async {
                    loop {
                        match events.recv().await {
                            Ok(event) if event.method == "Tracing.tracingComplete" => {
                                let params: Value = serde_json::from_str(&event.params?).ok()?;
                                return params["stream"].as_str().map(str::to_owned);
                            }
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(_) => return None,
                        }
                    }
                };
                let stream = tokio::time::timeout(Duration::from_millis(self.timeout_ms), complete)
                    .await
                    .map_err(|_| VantaError::new(ErrorCode::Timeout, "the trace did not finish"))?
                    .ok_or_else(|| not_ready("the browser returned no trace"))?;
                let raw = self.read_stream(&stream).await?;
                let entry = self
                    .session
                    .fs
                    .write(text(args, &["path"]).unwrap_or("trace.json"), &raw)?;
                Ok(json!({ "path": entry.path, "size_bytes": entry.size_bytes }))
            }
            other => Err(unknown_action("trace", other, "start, stop")),
        }
    }

    async fn read_stream(&self, handle: &str) -> Result<Vec<u8>, VantaError> {
        let mut bytes = Vec::new();
        loop {
            let chunk = self
                .call_browser("IO.read", json!({ "handle": handle }))
                .await?;
            let data = chunk["data"].as_str().unwrap_or_default();
            if chunk["base64Encoded"] == true {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|error| {
                        VantaError::with_detail(
                            ErrorCode::Internal,
                            "browser returned malformed base64",
                            error.to_string(),
                        )
                    })?;
                bytes.extend(decoded);
            } else {
                bytes.extend_from_slice(data.as_bytes());
            }
            if chunk["eof"] != false {
                break;
            }
        }
        self.call_browser("IO.close", json!({ "handle": handle }))
            .await?;
        Ok(bytes)
    }

    pub(super) async fn profiler(&self, args: &Value) -> Result<Value, VantaError> {
        match required(args, &["action"])? {
            "start" => {
                self.call("Profiler.enable", json!({})).await?;
                self.call("Profiler.start", json!({})).await?;
                Ok(json!({ "profiling": true }))
            }
            "stop" => {
                let stopped = self.call("Profiler.stop", json!({})).await?;
                self.call("Profiler.disable", json!({})).await?;
                let entry = self.session.fs.write(
                    text(args, &["path"]).unwrap_or("profile.cpuprofile"),
                    stopped["profile"].to_string().as_bytes(),
                )?;
                Ok(json!({
                    "path": entry.path,
                    "size_bytes": entry.size_bytes,
                    "node_count": stopped["profile"]["nodes"].as_array().map_or(0, Vec::len),
                }))
            }
            other => Err(unknown_action("profiler", other, "start, stop")),
        }
    }

    pub(super) async fn webmcp(&self, args: &Value) -> Result<Value, VantaError> {
        const RECORDER: &str = "(()=>{if(navigator.modelContext)return;const tools=new Map();\
            const add=t=>{if(!t?.name||typeof t.execute!=='function')throw new TypeError('a tool needs a name and an execute function');tools.set(t.name,t)};\
            const context={registerTool(t){add(t);return{unregister:()=>tools.delete(t.name)}},unregisterTool:n=>void tools.delete(n),\
              provideContext(c){tools.clear();(c?.tools||[]).forEach(add)},clearContext:()=>tools.clear()};\
            Object.defineProperty(navigator,'modelContext',{value:context,configurable:true});\
            Object.defineProperty(navigator,'modelContextTesting',{value:{\
              listTools:()=>[...tools.values()].map(t=>({name:t.name,description:t.description||'',inputSchema:t.inputSchema||null})),\
              executeTool:async(n,input)=>{const t=tools.get(n);if(!t)throw new Error('unknown tool '+n);return t.execute(JSON.parse(input),{requestUserInteraction:f=>f()})}\
            },configurable:true})})()";
        const UNAVAILABLE: &str = "if(!navigator.modelContextTesting)return{hb_error:'not_ready',message:'WebMCP is not active in this page; run webmcp enable'};";
        match required(args, &["action"])? {
            "enable" => {
                let script = json!({ "source": RECORDER });
                self.session
                    .set_sticky(self, "Page.addScriptToEvaluateOnNewDocument", script)
                    .await?;
                self.reload(&Value::Null).await?;
                Ok(json!({ "enabled": true }))
            }
            "list" | "discover" => {
                let tools = self
                    .eval(&format!(
                        "(async()=>{{{UNAVAILABLE}return await navigator.modelContextTesting.listTools()}})()"
                    ))
                    .await?;
                Ok(json!({ "tools": tools }))
            }
            "call" | "invoke" => {
                let tool = required(args, &["tool", "name"])?;
                let input = field(args, &["input", "arguments", "args"])
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let result = self
                    .eval(&format!(
                        "(async()=>{{{UNAVAILABLE}return await navigator.modelContextTesting.executeTool({},{})}})()",
                        json!(tool),
                        json!(input.to_string())
                    ))
                    .await?;
                Ok(json!({ "tool": tool, "result": result }))
            }
            other => Err(unknown_action("webmcp", other, "enable, list, call")),
        }
    }
}

fn har_entry(record: &RequestRecord) -> Value {
    let headers = |headers: &Value| -> Vec<Value> {
        headers
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect()
    };
    let time = record
        .ended
        .map_or(-1.0, |ended| (ended - record.started).max(0.0) * 1_000.0);
    json!({
        "startedDateTime": rfc3339(record.wall_time),
        "time": time.max(0.0),
        "request": {
            "method": record.method,
            "url": record.url,
            "httpVersion": "",
            "cookies": [],
            "headers": headers(&record.request_headers),
            "queryString": [],
            "headersSize": -1,
            "bodySize": -1,
        },
        "response": {
            "status": record.status.unwrap_or(0),
            "statusText": record.status_text,
            "httpVersion": "",
            "cookies": [],
            "headers": headers(&record.response_headers),
            "content": { "size": -1, "mimeType": record.mime_type },
            "redirectURL": "",
            "headersSize": -1,
            "bodySize": record.encoded_bytes.unwrap_or(-1.0),
            "_error": record.error,
        },
        "cache": {},
        "timings": { "send": 0, "wait": time, "receive": 0 },
    })
}

fn rfc3339(unix: f64) -> String {
    let millis = (unix.max(0.0) * 1_000.0) as u64;
    let (secs, millis) = (millis / 1_000, millis % 1_000);
    let (days, time) = (secs / 86_400, secs % 86_400);

    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        time / 3_600,
        time / 60 % 60,
        time % 60
    )
}

fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use super::rfc3339;

    #[test]
    fn har_timestamps_are_utc() {
        assert_eq!(rfc3339(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400.5), "2000-02-29T00:00:00.500Z");
        assert_eq!(rfc3339(1_798_243_199.0), "2026-12-25T23:59:59.000Z");
    }
}
