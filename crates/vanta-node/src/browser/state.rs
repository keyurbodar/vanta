use super::args::{
    TARGET, field, flag, invalid, not_found, not_ready, number, required, target, text,
    unknown_action, unsigned,
};
use super::page::{Frame, Page};
use serde_json::{Map, Value, json};
use std::time::Duration;
use vanta_engines::{Completion, build_export_steps, build_hydration_steps, parse_exported_state};
use vanta_proto::{ErrorCode, PortableSessionState, VantaError};

const DEVICES: &[(&str, u32, u32, f64, &str)] = &[
    (
        "iphone 15",
        393,
        852,
        3.0,
        "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1",
    ),
    (
        "ipad",
        820,
        1180,
        2.0,
        "Mozilla/5.0 (iPad; CPU OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1",
    ),
    (
        "pixel 8",
        412,
        915,
        2.625,
        "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36",
    ),
];

impl Page<'_> {
    pub(super) async fn cookies(&self, args: &Value) -> Result<Value, VantaError> {
        match text(args, &["action"]).unwrap_or("get") {
            "get" | "list" => {
                let mut cookies = if flag(args, &["all"]) {
                    self.call("Network.getAllCookies", json!({})).await?
                } else {
                    let params = match text(args, &["url"]) {
                        Some(url) => json!({ "urls": [url] }),
                        None => json!({}),
                    };
                    self.call("Network.getCookies", params).await?
                };
                let mut cookies = cookies["cookies"].take();
                if let (Some(name), Some(list)) = (text(args, &["name"]), cookies.as_array_mut()) {
                    list.retain(|cookie| cookie["name"] == name);
                }
                Ok(json!({ "cookies": cookies }))
            }
            "set" => {
                let given: Vec<&Value> = match field(args, &["cookies"]).and_then(Value::as_array) {
                    Some(list) => list.iter().collect(),
                    None => vec![args],
                };
                let mut set = 0;
                for cookie in given {
                    self.set_cookie(cookie).await?;
                    set += 1;
                }
                Ok(json!({ "set": set }))
            }
            "delete" | "remove" => {
                let mut params = json!({ "name": required(args, &["name"])? });
                self.add_cookie_scope(args, &mut params).await?;
                self.call("Network.deleteCookies", params).await?;
                Ok(json!({ "deleted": true }))
            }
            "clear" => {
                self.call("Network.clearBrowserCookies", json!({})).await?;
                Ok(json!({ "cleared": true }))
            }
            other => Err(unknown_action("cookies", other, "get, set, delete, clear")),
        }
    }

    async fn set_cookie(&self, cookie: &Value) -> Result<(), VantaError> {
        let mut params = json!({
            "name": required(cookie, &["name"])?,
            "value": required(cookie, &["value"])?,
        });
        self.add_cookie_scope(cookie, &mut params).await?;
        for (names, key) in [
            (&["http_only", "httpOnly"][..], "httpOnly"),
            (&["secure"][..], "secure"),
        ] {
            if let Some(value) = field(cookie, names).and_then(Value::as_bool) {
                params[key] = json!(value);
            }
        }
        if let Some(same_site) = text(cookie, &["same_site", "sameSite"]) {
            params["sameSite"] = json!(match same_site.to_ascii_lowercase().as_str() {
                "strict" => "Strict",
                "lax" => "Lax",
                "none" => "None",
                _ => return Err(invalid("same_site must be Strict, Lax, or None")),
            });
        }
        if let Some(expires) = number(cookie, &["expires"]).filter(|at| *at > 0.0) {
            params["expires"] = json!(expires);
        }
        let set = self.call("Network.setCookie", params).await?;
        if set["success"] == false {
            return Err(invalid("the browser refused the cookie"));
        }
        Ok(())
    }

    async fn add_cookie_scope(&self, args: &Value, params: &mut Value) -> Result<(), VantaError> {
        for key in ["url", "domain", "path"] {
            if let Some(value) = text(args, &[key]) {
                params[key] = json!(value);
            }
        }
        if params.get("url").is_none() && params.get("domain").is_none() {
            let url = self.eval("location.href").await?;
            if !url.as_str().is_some_and(|url| url.starts_with("http")) {
                return Err(invalid("give a 'url' or 'domain', or open a page first"));
            }
            params["url"] = url;
        }
        Ok(())
    }

    pub(super) async fn storage(&self, args: &Value) -> Result<Value, VantaError> {
        let area = match text(args, &["kind", "area"]).unwrap_or("local") {
            "local" | "localStorage" => "localStorage",
            "session" | "sessionStorage" => "sessionStorage",
            other => {
                return Err(invalid(format!(
                    "unknown storage '{other}' (expected local or session)"
                )));
            }
        };
        let key = text(args, &["key", "name"]).map(|key| json!(key));
        let missing_key = || invalid("missing 'key'");
        let script = match text(args, &["action"]).unwrap_or("get") {
            "get" | "list" => match &key {
                Some(key) => format!("({{value:{area}.getItem({key})}})"),
                None => format!(
                    "({{entries:Object.fromEntries(Object.keys({area}).map(k=>[k,{area}.getItem(k)]))}})"
                ),
            },
            "set" => {
                let value =
                    match field(args, &["value"]).ok_or_else(|| invalid("missing 'value'"))? {
                        Value::String(value) => value.clone(),
                        other => other.to_string(),
                    };
                let key = key.ok_or_else(missing_key)?;
                format!("({area}.setItem({key},{}),{{set:true}})", json!(value))
            }
            "remove" | "delete" => {
                let key = key.ok_or_else(missing_key)?;
                format!("({area}.removeItem({key}),{{removed:true}})")
            }
            "clear" => format!("({area}.clear(),{{cleared:true}})"),
            other => return Err(unknown_action("storage", other, "get, set, remove, clear")),
        };
        self.eval(&script).await
    }

    pub(super) async fn headers(&self, args: &Value) -> Result<Value, VantaError> {
        let headers: Map<String, Value> = match field(args, &["headers", "value"]) {
            None if flag(args, &["clear"]) || text(args, &["action"]) == Some("clear") => {
                Map::new()
            }
            Some(Value::Object(headers)) => headers.clone(),
            Some(Value::String(raw)) => serde_json::from_str(raw)
                .map_err(|error| invalid(format!("headers must be a JSON object: {error}")))?,
            _ => return Err(invalid("missing object 'headers'")),
        };
        if headers.values().any(|value| !value.is_string()) {
            return Err(invalid("header values must be strings"));
        }
        let count = headers.len();
        self.session
            .set_sticky(
                self,
                "Network.setExtraHTTPHeaders",
                json!({ "headers": headers }),
            )
            .await?;
        Ok(json!({ "headers": count }))
    }

    pub(super) async fn set(&self, args: &Value) -> Result<Value, VantaError> {
        let setting = required(args, &["setting", "name"])?;
        let value = text(args, &["value"]);
        let need = || value.ok_or_else(|| invalid(format!("'set {setting}' needs a 'value'")));
        let session = self.session;
        match setting {
            "viewport" => {
                let (width, height) = match value.and_then(|v| v.split_once(['x', ','])) {
                    Some((w, h)) => (w.trim().parse().ok(), h.trim().parse().ok()),
                    None => (unsigned(args, &["width"]), unsigned(args, &["height"])),
                };
                let (Some(width), Some(height)) = (width, height) else {
                    return Err(invalid(
                        "viewport needs 'width' and 'height', or '1280x720'",
                    ));
                };
                let scale = number(args, &["scale", "device_scale_factor"]).unwrap_or(1.0);
                self.set_viewport(width, height, scale, flag(args, &["mobile"]))
                    .await?;
            }
            "device" => {
                let name = need()?.to_ascii_lowercase();
                let Some((_, width, height, scale, agent)) =
                    DEVICES.iter().find(|device| device.0 == name)
                else {
                    let known: Vec<&str> = DEVICES.iter().map(|device| device.0).collect();
                    return Err(invalid(format!(
                        "unknown device '{name}' (expected {})",
                        known.join(", ")
                    )));
                };
                self.set_viewport(u64::from(*width), u64::from(*height), *scale, true)
                    .await?;
                session
                    .set_sticky(
                        self,
                        "Emulation.setUserAgentOverride",
                        json!({ "userAgent": agent }),
                    )
                    .await?;
            }
            "useragent" | "user_agent" | "user-agent" | "ua" => {
                session
                    .set_sticky(
                        self,
                        "Emulation.setUserAgentOverride",
                        json!({ "userAgent": need()? }),
                    )
                    .await?;
            }
            "geo" | "geolocation" => {
                let (latitude, longitude) = match value.and_then(|v| v.split_once(',')) {
                    Some((lat, lon)) => (lat.trim().parse().ok(), lon.trim().parse().ok()),
                    None => (
                        number(args, &["latitude", "lat"]),
                        number(args, &["longitude", "lon", "lng"]),
                    ),
                };
                let (Some(latitude), Some(longitude)): (Option<f64>, Option<f64>) =
                    (latitude, longitude)
                else {
                    return Err(invalid("geo needs 'latitude' and 'longitude'"));
                };
                self.call_browser(
                    "Browser.grantPermissions",
                    json!({ "permissions": ["geolocation"] }),
                )
                .await?;
                session
                    .set_sticky(
                        self,
                        "Emulation.setGeolocationOverride",
                        json!({ "latitude": latitude, "longitude": longitude, "accuracy": 10 }),
                    )
                    .await?;
            }
            "timezone" | "tz" => {
                session
                    .set_sticky(
                        self,
                        "Emulation.setTimezoneOverride",
                        json!({ "timezoneId": need()? }),
                    )
                    .await?;
            }
            "locale" => {
                session
                    .set_sticky(
                        self,
                        "Emulation.setLocaleOverride",
                        json!({ "locale": need()? }),
                    )
                    .await?;
            }
            "media" => {
                let params = match need()? {
                    scheme @ ("dark" | "light") => json!({
                        "features": [{ "name": "prefers-color-scheme", "value": scheme }],
                    }),
                    "reduced-motion" => json!({
                        "features": [{ "name": "prefers-reduced-motion", "value": "reduce" }],
                    }),
                    media @ ("print" | "screen") => json!({ "media": media }),
                    other => {
                        return Err(invalid(format!(
                            "unknown media '{other}' (expected dark, light, reduced-motion, print, screen)"
                        )));
                    }
                };
                session
                    .set_sticky(self, "Emulation.setEmulatedMedia", params)
                    .await?;
            }
            "offline" => {
                let offline = field(args, &["value"]).is_none_or(|value| {
                    value
                        .as_bool()
                        .unwrap_or(!matches!(value.as_str(), Some("off" | "false" | "0")))
                });
                session
                    .set_sticky(
                        self,
                        "Network.emulateNetworkConditions",
                        json!({
                            "offline": offline,
                            "latency": 0,
                            "downloadThroughput": -1,
                            "uploadThroughput": -1,
                        }),
                    )
                    .await?;
            }
            "headers" => return self.headers(args).await,
            other => {
                return Err(invalid(format!(
                    "unknown setting '{other}' (expected viewport, device, useragent, geo, timezone, locale, media, offline, headers)"
                )));
            }
        }
        Ok(json!({ "set": setting }))
    }

    async fn set_viewport(
        &self,
        width: u64,
        height: u64,
        scale: f64,
        mobile: bool,
    ) -> Result<(), VantaError> {
        let side = 1..=10_000_000;
        if !side.contains(&width) || !side.contains(&height) || scale <= 0.0 {
            return Err(invalid("viewport is out of range"));
        }
        self.session
            .set_sticky(
                self,
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": width,
                    "height": height,
                    "deviceScaleFactor": scale,
                    "mobile": mobile,
                }),
            )
            .await
    }

    pub(super) async fn clipboard(&self, args: &Value) -> Result<Value, VantaError> {
        let action = required(args, &["action"])?;
        let secure = self.eval("isSecureContext").await? == true;
        if secure {
            self.call_browser(
                "Browser.grantPermissions",
                json!({ "permissions": ["clipboardReadWrite", "clipboardSanitizedWrite"] }),
            )
            .await?;
        }
        match action {
            "write" | "copy" | "set" => {
                let content = match text(args, &["text", "value"]) {
                    Some(content) => json!(content),
                    None => self.eval("String(getSelection())").await?,
                };
                let script = if secure {
                    format!("navigator.clipboard.writeText({content}).then(()=>true)")
                } else {
                    format!(
                        "(()=>{{const put=e=>{{e.preventDefault();e.stopImmediatePropagation();e.clipboardData.setData('text/plain',{content})}};\
                         addEventListener('copy',put,{{capture:true,once:true}});\
                         try{{return document.execCommand('copy')}}finally{{removeEventListener('copy',put,true)}}}})()"
                    )
                };
                if self.eval_with_gesture(&script).await? != true {
                    return Err(not_ready("the page did not allow copying"));
                }
                Ok(json!({ "written": true }))
            }
            "read" | "get" => {
                let text = if secure {
                    self.eval_with_gesture("navigator.clipboard.readText()")
                        .await?
                } else {
                    self.paste_into_scratch().await?
                };
                Ok(json!({ "text": text }))
            }
            "paste" => {
                self.edit_command("Paste").await?;
                Ok(json!({ "pasted": true }))
            }
            "clear" => {
                let blank = json!({ "action": "write", "text": "" });
                Box::pin(self.clipboard(&blank)).await
            }
            other => Err(unknown_action(
                "clipboard",
                other,
                "read, write, paste, clear",
            )),
        }
    }

    async fn edit_command(&self, name: &str) -> Result<(), VantaError> {
        self.input(
            "Input.dispatchKeyEvent",
            json!({ "type": "rawKeyDown", "key": "Unidentified", "commands": [name] }),
        )
        .await
        .map(drop)
    }

    async fn paste_into_scratch(&self) -> Result<Value, VantaError> {
        self.eval(
            "(()=>{const t=document.createElement('textarea');t.id='hb-clipboard-scratch';t.style.cssText='position:fixed;opacity:0;top:0;left:0';\
             t.hbFocus=document.activeElement;for(const k of ['paste','input'])t.addEventListener(k,e=>e.stopPropagation());\
             document.documentElement.append(t);t.focus();return true})()",
        )
        .await?;
        let pasted = self.edit_command("Paste").await;
        let text = self
            .eval(
                "(()=>{const t=document.getElementById('hb-clipboard-scratch');if(!t)return'';const v=t.value;t.remove();t.hbFocus?.focus?.();return v})()",
            )
            .await;
        pasted?;
        text
    }

    pub(super) async fn state(&self, args: &Value) -> Result<Value, VantaError> {
        match required(args, &["action"])? {
            "export" | "save" => {
                let [cookies, document] = build_export_steps();
                let cookies = self.call(cookies.method, cookies.params).await?;
                let document = self.call(document.method, document.params).await?;
                let state = parse_exported_state(&cookies, &document)?;
                self.save_json(args, "state", json!(state))
            }
            "import" | "load" => {
                let state = match (field(args, &["state"]), text(args, &["path"])) {
                    (Some(state), _) => state.clone(),
                    (None, Some(path)) => serde_json::from_slice(&self.session.fs.read(path)?)
                        .map_err(|error| invalid(format!("not a session state file: {error}")))?,
                    (None, None) => return Err(invalid("missing 'state' or 'path'")),
                };
                let state: PortableSessionState = serde_json::from_value(state)
                    .map_err(|error| invalid(format!("not a session state: {error}")))?;
                self.import(&state).await
            }
            other => Err(unknown_action("state", other, "export, import")),
        }
    }

    async fn import(&self, state: &PortableSessionState) -> Result<Value, VantaError> {
        let steps = build_hydration_steps(state)?;

        for step in &steps {
            if let ("Page.navigate", Some(url)) = (step.method, step.params["url"].as_str()) {
                self.session.gate.check_destination(url).await?;
            }
        }
        self.session.leave_frames();
        let outcome: Result<(), VantaError> = async {
            for step in steps {
                let mut events = self.session.transport.subscribe_events();
                let result = self.call(step.method, step.params.clone()).await?;
                step.check(&result)?;
                if step.completion != Completion::LoadEvent {
                    continue;
                }
                let loaded = async {
                    loop {
                        match events.recv().await {
                            Ok(event)
                                if event.method == "Page.loadEventFired"
                                    && event.session_id == self.tab =>
                            {
                                return Ok(());
                            }
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(_) => return Err(not_ready("browser closed during the import")),
                        }
                    }
                };
                tokio::time::timeout(Duration::from_millis(self.timeout_ms), loaded)
                    .await
                    .map_err(|_| {
                        VantaError::new(ErrorCode::Timeout, "a page did not load during the import")
                    })??;
            }
            Ok(())
        }
        .await;

        let scripts = self
            .call(
                "Emulation.setScriptExecutionDisabled",
                json!({ "value": false }),
            )
            .await;
        outcome?;
        scripts?;
        Ok(json!({
            "imported": true,
            "url": state.url,
            "cookies": state.cookies.len(),
            "local_storage": state.local_storage.len(),
            "session_storage": state.session_storage.len(),
        }))
    }

    async fn list_tabs(&self) -> Result<Vec<Value>, VantaError> {
        let targets = self.call_browser("Target.getTargets", json!({})).await?;
        let pages: Vec<&Value> = targets["targetInfos"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|target| target["type"] == "page")
            .collect();
        let mut tabs = self.session.tabs.lock();

        tabs.order
            .retain(|id| pages.iter().any(|page| page["targetId"] == id.as_str()));
        for page in &pages {
            if let Some(id) = page["targetId"].as_str()
                && !tabs.order.iter().any(|known| known == id)
            {
                tabs.order.push(id.to_owned());
            }
        }
        Ok(tabs
            .order
            .iter()
            .enumerate()
            .filter_map(|(index, id)| {
                let page = pages.iter().find(|page| page["targetId"] == id.as_str())?;
                Some(json!({
                    "index": index,
                    "id": id,
                    "url": page["url"],
                    "title": page["title"],
                    "active": tabs.active.as_deref() == Some(id),
                }))
            })
            .collect())
    }

    pub(super) async fn tab(&self, args: &Value) -> Result<Value, VantaError> {
        let tabs = self.list_tabs().await?;
        let wanted = || -> Result<Option<&Value>, VantaError> {
            let found = if let Some(id) = text(args, &["id", "target_id"]) {
                tabs.iter().find(|tab| tab["id"] == id)
            } else if let Some(index) = unsigned(args, &["index", "tab"]) {
                tabs.iter().find(|tab| tab["index"] == index)
            } else {
                return Ok(None);
            };
            found.map(Some).ok_or_else(|| not_found("no such tab"))
        };
        match text(args, &["action"]).unwrap_or("list") {
            "list" => Ok(json!({ "tabs": tabs })),
            "new" | "open" => {
                let url = text(args, &["url"]);
                if let Some(url) = url {
                    self.session.gate.check_destination(url).await?;
                }
                let id = self.open_blank_tab().await?;
                self.session.activate_tab(&id, self.timeout_ms).await?;
                if let Some(url) = url {
                    let page = Page::new(self.session, self.timeout_ms);
                    page.open(url).await?;
                }
                let index = self
                    .list_tabs()
                    .await?
                    .iter()
                    .position(|tab| tab["id"] == id);
                Ok(json!({ "id": id, "index": index, "url": url.unwrap_or("about:blank") }))
            }
            "switch" | "select" | "activate" => {
                let tab = wanted()?.ok_or_else(|| invalid("missing 'index' or 'id'"))?;
                let id = tab["id"].as_str().unwrap_or_default();
                self.session.activate_tab(id, self.timeout_ms).await?;
                Ok(json!({ "id": id, "index": tab["index"], "url": tab["url"] }))
            }
            "close" => {
                let tab = match wanted()? {
                    Some(tab) => tab,
                    None => tabs
                        .iter()
                        .find(|tab| tab["active"] == true)
                        .ok_or_else(|| not_found("the active tab is already closed"))?,
                };
                let id = tab["id"].as_str().unwrap_or_default();
                if tab["active"] == true {
                    let next = tabs.iter().rfind(|other| other["id"] != id);
                    let next = match next.and_then(|tab| tab["id"].as_str()) {
                        Some(next) => next.to_owned(),
                        None => self.open_blank_tab().await?,
                    };
                    self.session.activate_tab(&next, self.timeout_ms).await?;
                }
                self.call_browser("Target.closeTarget", json!({ "targetId": id }))
                    .await?;

                self.poll_until("the tab to close", || async {
                    let open = self.tab_ids().await?;
                    Ok((!open.iter().any(|open| open == id)).then_some(()))
                })
                .await?;
                self.session.forget_tab(id);
                Ok(json!({ "closed": id }))
            }
            other => Err(unknown_action("tab", other, "list, new, switch, close")),
        }
    }

    pub(super) async fn tab_ids(&self) -> Result<Vec<String>, VantaError> {
        let tabs = self.list_tabs().await?;
        Ok(tabs
            .iter()
            .filter_map(|tab| tab["id"].as_str().map(str::to_owned))
            .collect())
    }

    pub(super) async fn open_blank_tab(&self) -> Result<String, VantaError> {
        let created = self
            .call_browser("Target.createTarget", json!({ "url": "about:blank" }))
            .await?;
        created["targetId"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| VantaError::new(ErrorCode::Internal, "browser returned no new tab"))
    }

    pub(super) async fn frame(&self, args: &Value) -> Result<Value, VantaError> {
        let selector = text(args, TARGET);
        match selector.or(text(args, &["action"])) {
            None | Some("main" | "top") => {
                self.session.leave_frames();
                return Ok(json!({ "frame": "main" }));
            }
            Some("parent") => {
                let mut frames = self.frames().to_vec();
                frames.pop();
                let depth = frames.len();
                self.session.enter_frames(frames);
                return Ok(json!({ "depth": depth }));
            }
            Some(_) => {}
        }
        let element = self.resolve(target(args)?).await?;
        self.on_element(
            &element,
            "return ['IFRAME','FRAME'].includes(el.tagName)||fail('invalid_argument','element is not a frame')",
            Value::Null,
        )
        .await?;
        let node = self
            .call_dom("DOM.describeNode", json!({ "objectId": element.object_id }))
            .await?;
        let node = &node["node"];
        let frame_id = node["frameId"]
            .as_str()
            .ok_or_else(|| not_ready("the frame has not loaded"))?;
        let parent_session = self.dom_session().map(str::to_owned);
        let cdp_session = if node["contentDocument"].is_object() {
            parent_session.clone()
        } else {
            self.call_browser("Target.getTargets", json!({})).await?;
            Some(self.session.attach(frame_id, self.timeout_ms).await?)
        };
        let mut frames = self.frames().to_vec();
        frames.push(Frame {
            frame_id: frame_id.to_owned(),
            cdp_session,
            parent_session,
        });
        self.session.enter_frames(frames);
        let inner = Page::new(self.session, self.timeout_ms);
        let url = inner
            .poll_until("the frame's document", || async {
                Ok(Some(inner.eval("location.href").await?))
            })
            .await?;
        Ok(json!({ "frame": frame_id, "url": url }))
    }

    pub(super) async fn dialog(&self, args: &Value) -> Result<Value, VantaError> {
        let open = self.session.observed.dialog.borrow().clone();
        let action = text(args, &["action"]).unwrap_or("status");
        if action == "status" {
            return Ok(json!({ "open": open.is_some(), "dialog": open.map(|d| d.to_json()) }));
        }
        if !matches!(action, "accept" | "dismiss") {
            return Err(unknown_action("dialog", action, "accept, dismiss, status"));
        }
        let open = open.ok_or_else(|| not_found("no dialog is open"))?;
        let mut params = json!({ "accept": action == "accept" });
        if let Some(answer) = text(args, &["text", "prompt_text"]) {
            params["promptText"] = json!(answer);
        }
        self.call_in(
            open.cdp_session.as_deref(),
            "Page.handleJavaScriptDialog",
            params,
        )
        .await?;

        let mut dialogs = self.session.observed.dialog.subscribe();
        let closed =
            dialogs.wait_for(|now| now.as_ref().is_none_or(|now| now.opened != open.opened));
        let _ = tokio::time::timeout(Duration::from_millis(self.timeout_ms), closed).await;
        Ok(json!({ "handled": action, "dialog": open.to_json() }))
    }
}
