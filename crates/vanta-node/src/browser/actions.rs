use super::args::{
    TARGET, field, flag, invalid, not_ready, number, required, strings, target, text,
    unknown_action, unsigned,
};
use super::keys::{Key, key_for_char, parse_chord, parse_key};
use super::page::{Element, Page};
use base64::Engine as _;
use serde_json::{Value, json};
use std::time::Duration;
use vanta_proto::{ErrorCode, VantaError};

const DEFAULT_SCROLL_PX: f64 = 300.0;
const DRAG_STEPS: u32 = 10;

const DRAG_START: Duration = Duration::from_millis(300);

const NATIVE_KEY_GAP: Duration = Duration::from_millis(4);

impl Page<'_> {
    pub(super) async fn mouse(
        &self,
        kind: &str,
        (x, y): (f64, f64),
        extra: Value,
    ) -> Result<(), VantaError> {
        if let Some(native) = &self.native {
            self.acting_natively(native, |native| {
                native.mouse(kind, (x, y), &extra, self.held_modifiers())
            })
            .await?;
            *self.session.pointer.lock() = (x, y);
            return Ok(());
        }
        let mut params = json!({ "type": kind, "x": x, "y": y });
        if let (Some(params), Some(extra)) = (params.as_object_mut(), extra.as_object()) {
            params.extend(extra.clone());
        }
        self.input("Input.dispatchMouseEvent", params).await?;
        *self.session.pointer.lock() = (x, y);
        Ok(())
    }

    fn held_modifiers(&self) -> u32 {
        *self.session.modifiers.lock()
    }

    async fn key(&self, key: &Key, down: bool, modifiers: u32) -> Result<(), VantaError> {
        match &self.native {
            Some(native) => {
                self.acting_natively(native, |native| {
                    native.key(&key.key, &key.code, down, modifiers)
                })
                .await
            }
            None => self
                .input("Input.dispatchKeyEvent", key.event(down, modifiers))
                .await
                .map(drop),
        }
    }

    async fn click_at(&self, at: (f64, f64), button: &str, count: u64) -> Result<(), VantaError> {
        self.mouse("mouseMoved", at, json!({})).await?;
        for nth in 1..=count {
            let press = json!({ "button": button, "clickCount": nth });
            self.mouse("mousePressed", at, press.clone()).await?;
            self.mouse("mouseReleased", at, press).await?;
        }
        Ok(())
    }

    async fn focus_element(&self, element: &Element) -> Result<(), VantaError> {
        self.act_on(
            element,
            "const f=el.tagName==='LABEL'&&el.control||el;f.focus();\
             const root=f.getRootNode();\
             if(root.activeElement!==f&&!f.contains(root.activeElement))return fail('not_ready','element cannot take focus');\
             return true",
            Value::Null,
        )
        .await
        .map(drop)
    }

    async fn type_text(&self, text: &str, delay: Duration) -> Result<(), VantaError> {
        let delay = match self.native {
            Some(_) => delay.max(NATIVE_KEY_GAP),
            None => delay,
        };
        for ch in text.chars() {
            match key_for_char(ch) {
                Some(key) => {
                    for down in [true, false] {
                        self.key(&key, down, 0).await?;
                    }
                }
                None if self.native.is_some() => {
                    let key = Key::character(ch);
                    for down in [true, false] {
                        self.key(&key, down, 0).await?;
                    }
                }
                None => {
                    self.input("Input.insertText", json!({ "text": ch.to_string() }))
                        .await?;
                }
            }
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
        Ok(())
    }

    async fn press_chord(&self, chord: &str) -> Result<(), VantaError> {
        let (modifiers, key) = parse_chord(chord)?;
        let mut held = *self.session.modifiers.lock();
        for modifier in &modifiers {
            held |= modifier.modifier_bit();
            self.key(modifier, true, held).await?;
        }
        for down in [true, false] {
            self.key(&key, down, held).await?;
        }
        for modifier in modifiers.iter().rev() {
            held &= !modifier.modifier_bit();
            self.key(modifier, false, held).await?;
        }
        Ok(())
    }

    pub(super) async fn click(&self, args: &Value, count: u64) -> Result<Value, VantaError> {
        let element = self.resolve(target(args)?).await?;
        self.click_element(&element, text(args, &["button"]).unwrap_or("left"), count)
            .await
    }

    pub(super) async fn click_element(
        &self,
        element: &Element,
        button: &str,
        count: u64,
    ) -> Result<Value, VantaError> {
        if !matches!(button, "left" | "right" | "middle") {
            return Err(invalid(format!("unknown mouse button '{button}'")));
        }
        let at = self.actionable_point(element, true).await?;
        self.click_at(at, button, count).await?;
        Ok(json!({
            "clicked": true,
            "click_count": count,
            "x": at.0,
            "y": at.1,
            "role": element.role,
            "name": element.name,
        }))
    }

    pub(super) async fn hover(&self, element: &Element) -> Result<Value, VantaError> {
        let at = self.actionable_point(element, false).await?;
        self.mouse("mouseMoved", at, json!({})).await?;
        Ok(json!({ "hovered": true, "x": at.0, "y": at.1 }))
    }

    pub(super) async fn focus(&self, element: &Element) -> Result<Value, VantaError> {
        self.focus_element(element).await?;
        Ok(json!({ "focused": true, "role": element.role, "name": element.name }))
    }

    pub(super) async fn fill(&self, element: &Element, value: &str) -> Result<Value, VantaError> {
        let mode = self
            .act_on(
                element,
                "const f=el.tagName==='LABEL'&&el.control||el;\
                 if(f.matches(':disabled')||f.readOnly)return fail('not_ready','element is disabled or read-only');\
                 if(!f.checkVisibility({visibilityProperty:true}))return fail('not_ready','element is not visible');\
                 f.scrollIntoView({block:'nearest',inline:'nearest',behavior:'instant'});f.focus();\
                 if(f.tagName==='INPUT'){\
                   if(['checkbox','radio','file','button','submit','reset','image'].includes(f.type))return fail('invalid_argument','cannot fill an input of type '+f.type);\
                   if(['date','time','month','week','datetime-local','color','range'].includes(f.type)){\
                     Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(f,a.value);\
                     if(f.type!=='range'&&f.value!==a.value)return fail('invalid_argument','malformed value for an input of type '+f.type);\
                     f.dispatchEvent(new Event('input',{bubbles:true}));f.dispatchEvent(new Event('change',{bubbles:true}));return 'set'}\
                   f.select();return 'type'}\
                 if(f.tagName==='TEXTAREA'){f.select();return 'type'}\
                 if(f.isContentEditable){getSelection().selectAllChildren(f);return 'type'}\
                 return fail('invalid_argument','element is not editable')",
                json!({ "value": value }),
            )
            .await?;
        if mode == "type" {
            if value.is_empty() {
                self.press_chord("Delete").await?;
            } else {
                self.input("Input.insertText", json!({ "text": value }))
                    .await?;
            }
        }
        Ok(json!({
            "filled": true,
            "role": element.role,
            "name": element.name,
            "value_len": value.len(),
        }))
    }

    pub(super) async fn type_into(&self, args: &Value) -> Result<Value, VantaError> {
        let typed = required(args, &["value", "text"])?;
        if let Some(target) = text(args, TARGET) {
            let element = self.resolve(target).await?;
            self.focus_element(&element).await?;
            if flag(args, &["clear"]) {
                self.fill(&element, "").await?;
            }
        }
        let delay = Duration::from_millis(unsigned(args, &["delay", "delay_ms"]).unwrap_or(0));
        self.type_text(typed, delay).await?;
        Ok(json!({ "typed": true, "value_len": typed.len() }))
    }

    pub(super) async fn press(&self, args: &Value) -> Result<Value, VantaError> {
        let key = required(args, &["key", "keys"])?;
        if let Some(target) = text(args, TARGET) {
            let element = self.resolve(target).await?;
            self.focus_element(&element).await?;
        }
        self.press_chord(key).await?;
        Ok(json!({ "pressed": key }))
    }

    pub(super) async fn set_checked(
        &self,
        element: &Element,
        want: bool,
    ) -> Result<Value, VantaError> {
        const STATE: &str = "const f=el.tagName==='LABEL'&&el.control||el;\
            if(f.tagName==='INPUT'&&(f.type==='checkbox'||f.type==='radio'))return{checked:f.checked,radio:f.type==='radio'};\
            if(f.hasAttribute('aria-checked'))return{checked:f.getAttribute('aria-checked')==='true',radio:f.getAttribute('role')==='radio'};\
            return fail('invalid_argument','element is not a checkbox, radio, or switch')";
        let before = self.on_element(element, STATE, Value::Null).await?;
        let changed = before["checked"] != want;
        if changed {
            if !want && before["radio"] == true {
                return Err(invalid("a radio button cannot be unchecked; check another"));
            }
            match self.actionable_point(element, true).await {
                Ok(at) => self.click_at(at, "left", 1).await?,

                Err(error)
                    if matches!(
                        error.detail.as_deref(),
                        Some("not_visible" | "zero_bounds" | "occluded")
                    ) =>
                {
                    self.act_on(element, "el.click();return true", Value::Null)
                        .await?;
                }
                Err(error) => return Err(error),
            }
            let after = self.on_element(element, STATE, Value::Null).await?;
            if after["checked"] != want {
                return Err(not_ready("the page did not accept the change"));
            }
        }
        Ok(json!({ "checked": want, "changed": changed }))
    }

    pub(super) async fn select(
        &self,
        element: &Element,
        args: &Value,
    ) -> Result<Value, VantaError> {
        let wanted = strings(args, &["values", "value", "label"]);
        if wanted.is_empty() {
            return Err(invalid("missing 'value' for select"));
        }
        let selected = self
            .act_on(
                element,
                "if(el.tagName!=='SELECT')return fail('invalid_argument','element is not a <select>');\
                 if(el.matches(':disabled'))return fail('not_ready','element is disabled');\
                 if(a.length>1&&!el.multiple)return fail('invalid_argument','this <select> takes one value');\
                 const picks=[];for(const want of a){\
                   const o=[...el.options].find(o=>o.value===want)||[...el.options].find(o=>o.label.trim()===want||o.text.trim()===want);\
                   if(!o)return fail('not_found','no option '+JSON.stringify(want));\
                   if(o.disabled)return fail('not_ready','option '+JSON.stringify(want)+' is disabled');picks.push(o)}\
                 el.focus();for(const o of el.options)o.selected=picks.includes(o);\
                 el.dispatchEvent(new Event('input',{bubbles:true}));el.dispatchEvent(new Event('change',{bubbles:true}));\
                 return picks.map(o=>o.value)",
                json!(wanted),
            )
            .await?;
        Ok(json!({ "selected": selected }))
    }

    pub(super) async fn scroll(&self, args: &Value) -> Result<Value, VantaError> {
        let amount = number(args, &["amount", "pixels", "px"]).unwrap_or(DEFAULT_SCROLL_PX);
        let direction = text(args, &["direction"]).unwrap_or("down");
        let step = match direction {
            "down" => json!({ "y": amount }),
            "up" => json!({ "y": -amount }),
            "right" => json!({ "x": amount }),
            "left" => json!({ "x": -amount }),
            "top" => json!({ "top": true }),
            "bottom" => json!({ "bottom": true }),
            other => {
                return Err(invalid(format!(
                    "unknown scroll direction '{other}' (expected up, down, left, right, top, bottom)"
                )));
            }
        };
        const SCROLL: &str = "const s=(b,a)=>{const behavior='instant';\
            if(a.top)b.scrollTo({top:0,behavior});else if(a.bottom)b.scrollTo({top:b.scrollHeight,behavior});\
            else b.scrollBy({left:a.x||0,top:a.y||0,behavior});return{scroll_x:b.scrollLeft,scroll_y:b.scrollTop}};";
        match text(args, TARGET) {
            Some(target) => {
                let element = self.resolve(target).await?;
                self.act_on(&element, &format!("{SCROLL}return s(el,a)"), step)
                    .await
            }
            None => {
                let script = format!(
                    "(()=>{{{SCROLL}return s(document.scrollingElement||document.documentElement,{step})}})()"
                );
                self.acting(self.eval(&script)).await
            }
        }
    }

    pub(super) async fn scroll_into_view(&self, element: &Element) -> Result<Value, VantaError> {
        self.act_on(
            element,
            "el.scrollIntoView({block:'center',inline:'center',behavior:'instant'});\
             const r=el.getBoundingClientRect();return{scrolled:true,x:r.x,y:r.y,width:r.width,height:r.height}",
            Value::Null,
        )
        .await
    }

    pub(super) async fn drag(&self, args: &Value) -> Result<Value, VantaError> {
        let source = self.resolve(required(args, &["source", "from"])?).await?;
        let destination = self.resolve(required(args, &["target", "to"])?).await?;
        let from = self.actionable_point(&source, true).await?;

        let to = self.actionable_point(&destination, false).await?;
        if self.actionable_point(&source, true).await? != from {
            return Err(not_ready("source and target do not fit in one viewport"));
        }

        let mut events = self.session.transport.subscribe_events();
        self.input("Input.setInterceptDrags", json!({ "enabled": true }))
            .await?;
        let outcome = self.drag_between(from, to, &mut events).await;

        let restored = self
            .call("Input.setInterceptDrags", json!({ "enabled": false }))
            .await;
        let native = outcome?;
        restored?;
        Ok(json!({
            "dragged": true,
            "native": native,
            "from": { "x": from.0, "y": from.1 },
            "to": { "x": to.0, "y": to.1 },
        }))
    }

    async fn drag_between(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        events: &mut tokio::sync::broadcast::Receiver<vanta_cdp_io::CdpEventFrame>,
    ) -> Result<bool, VantaError> {
        let held = json!({ "button": "left", "buttons": 1 });
        self.mouse("mouseMoved", from, json!({})).await?;
        self.mouse(
            "mousePressed",
            from,
            json!({ "button": "left", "buttons": 1, "clickCount": 1 }),
        )
        .await?;
        for step in 1..=DRAG_STEPS {
            let t = f64::from(step) / f64::from(DRAG_STEPS);
            let at = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
            self.mouse("mouseMoved", at, held.clone()).await?;
        }
        let intercepted = tokio::time::timeout(DRAG_START, async {
            loop {
                match events.recv().await {
                    Ok(event) if event.method == "Input.dragIntercepted" => {
                        let params: Value = serde_json::from_str(&event.params?).ok()?;
                        return Some(params["data"].clone());
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => return None,
                }
            }
        })
        .await
        .ok()
        .flatten();
        if let Some(data) = &intercepted {
            for kind in ["dragEnter", "dragOver", "drop"] {
                self.input(
                    "Input.dispatchDragEvent",
                    json!({ "type": kind, "x": to.0, "y": to.1, "data": data }),
                )
                .await?;
            }
        }
        self.mouse(
            "mouseReleased",
            to,
            json!({ "button": "left", "clickCount": 1 }),
        )
        .await?;
        Ok(intercepted.is_some())
    }

    pub(super) async fn upload(&self, args: &Value) -> Result<Value, VantaError> {
        let names = strings(args, &["files", "file", "path"]);
        if names.is_empty() {
            return Err(invalid("missing 'files' for upload"));
        }
        let mut paths = Vec::with_capacity(names.len());
        for name in &names {
            let entry = self.session.fs.stat(name)?;
            if !entry.is_file {
                return Err(invalid(format!("'{name}' is not a file")));
            }
            paths.push(self.session.fs.root().join(entry.path));
        }
        let element = self.resolve(target(args)?).await?;
        self.on_element(
            &element,
            "if(el.tagName!=='INPUT'||el.type!=='file')return fail('invalid_argument','element is not a file input');\
             if(a>1&&!el.multiple)return fail('invalid_argument','this input takes one file');return true",
            json!(paths.len()),
        )
        .await?;
        self.acting(self.call_dom(
            "DOM.setFileInputFiles",
            json!({ "files": paths, "objectId": element.object_id }),
        ))
        .await?;
        Ok(json!({ "uploaded": names }))
    }

    pub(super) async fn mouse_command(&self, args: &Value) -> Result<Value, VantaError> {
        let last = *self.session.pointer.lock();
        let at = (
            number(args, &["x"]).unwrap_or(last.0),
            number(args, &["y"]).unwrap_or(last.1),
        );
        let button = text(args, &["button"]).unwrap_or("left");
        let press = json!({ "button": button, "clickCount": 1 });
        match required(args, &["action"])? {
            "move" => self.mouse("mouseMoved", at, json!({})).await?,
            "down" => self.mouse("mousePressed", at, press).await?,
            "up" => self.mouse("mouseReleased", at, press).await?,
            "click" => self.click_at(at, button, 1).await?,
            "dblclick" => self.click_at(at, button, 2).await?,
            "wheel" | "scroll" => {
                let delta = json!({
                    "deltaX": number(args, &["delta_x", "deltaX", "dx"]).unwrap_or(0.0),
                    "deltaY": number(args, &["delta_y", "deltaY", "dy"]).unwrap_or(0.0),
                });
                self.mouse("mouseWheel", at, delta).await?;
            }
            other => {
                return Err(unknown_action(
                    "mouse",
                    other,
                    "move, down, up, click, dblclick, wheel",
                ));
            }
        }
        Ok(json!({ "ok": true, "x": at.0, "y": at.1 }))
    }

    pub(super) async fn keyboard(&self, args: &Value) -> Result<Value, VantaError> {
        let action = required(args, &["action"])?;
        match action {
            "down" | "up" => {
                let key = parse_key(required(args, &["key"])?)?;
                let held = if action == "down" {
                    self.held_modifiers() | key.modifier_bit()
                } else {
                    self.held_modifiers() & !key.modifier_bit()
                };
                self.input("Input.dispatchKeyEvent", key.event(action == "down", held))
                    .await?;
                *self.session.modifiers.lock() = held;
            }
            "press" => self.press_chord(required(args, &["key"])?).await?,
            "type" => {
                self.type_text(required(args, &["text"])?, Duration::ZERO)
                    .await?;
            }
            "insert" | "inserttext" => {
                let text = required(args, &["text"])?;
                self.input("Input.insertText", json!({ "text": text }))
                    .await?;
            }
            other => {
                return Err(unknown_action(
                    "keyboard",
                    other,
                    "down, up, press, type, insert",
                ));
            }
        }
        Ok(json!({ "ok": true }))
    }

    pub(super) async fn download(&self, args: &Value) -> Result<Value, VantaError> {
        const STAGING: &str = ".downloads";
        let fs = &self.session.fs;
        fs.mkdir(STAGING, true)?;
        let mut events = self.session.transport.subscribe_events();
        self.call_browser(
            "Browser.setDownloadBehavior",
            json!({
                "behavior": "allowAndName",
                "downloadPath": fs.root().join(STAGING),
                "eventsEnabled": true,
            }),
        )
        .await?;
        if let Some(target) = text(args, TARGET) {
            let element = self.resolve(target).await?;
            self.click_element(&element, "left", 1).await?;
        }
        let wait = async {
            let mut begun: Option<Value> = None;
            loop {
                let event = match events.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return Err(not_ready("browser closed during the download")),
                };
                let params: Value = event
                    .params
                    .as_deref()
                    .and_then(|raw| serde_json::from_str(raw).ok())
                    .unwrap_or(Value::Null);
                match (event.method.as_str(), &begun) {
                    ("Browser.downloadWillBegin", None) => begun = Some(params),
                    ("Browser.downloadProgress", Some(download))
                        if params["guid"] == download["guid"] =>
                    {
                        match params["state"].as_str() {
                            Some("completed") => return Ok(download.clone()),
                            Some("canceled") => {
                                return Err(VantaError::new(
                                    ErrorCode::TransportFailed,
                                    "the download was cancelled",
                                ));
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        };
        let download = tokio::time::timeout(Duration::from_millis(self.timeout_ms), wait)
            .await
            .map_err(|_| VantaError::new(ErrorCode::Timeout, "no download finished in time"))??;
        let guid = download["guid"].as_str().unwrap_or_default();

        let suggested = download["suggestedFilename"]
            .as_str()
            .and_then(|name| std::path::Path::new(name).file_name()?.to_str())
            .unwrap_or(guid);
        let destination = text(args, &["path"]).unwrap_or(suggested);
        let entry = fs.move_path(&format!("{STAGING}/{guid}"), destination)?;
        Ok(json!({
            "path": entry.path,
            "size_bytes": entry.size_bytes,
            "url": download["url"],
            "suggested_filename": suggested,
        }))
    }

    pub(super) fn deliver(&self, args: &Value, data_base64: &str) -> Result<Value, VantaError> {
        let Some(path) = text(args, &["path", "output_path"]) else {
            return Ok(json!({ "data_base64": data_base64 }));
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data_base64)
            .map_err(|error| {
                VantaError::with_detail(
                    ErrorCode::Internal,
                    "browser returned malformed base64",
                    error.to_string(),
                )
            })?;
        let entry = self.session.fs.write(path, &bytes)?;
        Ok(json!({ "path": entry.path, "size_bytes": entry.size_bytes }))
    }

    pub(super) async fn act(
        &self,
        element: &Element,
        action: &str,
        args: &Value,
    ) -> Result<Value, VantaError> {
        let value = || required(args, &["action_value", "text", "input"]);
        match action {
            "click" => self.click_element(element, "left", 1).await,
            "dblclick" => self.click_element(element, "left", 2).await,
            "hover" => self.hover(element).await,
            "focus" => self.focus(element).await,
            "fill" => self.fill(element, value()?).await,
            "type" => {
                self.focus_element(element).await?;
                self.type_text(value()?, Duration::ZERO).await?;
                Ok(json!({ "typed": true }))
            }
            "check" => self.set_checked(element, true).await,
            "uncheck" => self.set_checked(element, false).await,
            "select" => self.select(element, &json!({ "value": value()? })).await,
            "text" => {
                let text = self
                    .on_element(element, "return el.innerText??el.textContent", Value::Null)
                    .await?;
                Ok(json!({ "text": text }))
            }
            other => Err(unknown_action(
                "find",
                other,
                "click, dblclick, hover, focus, fill, type, check, uncheck, select, text",
            )),
        }
    }

    pub(super) async fn computer(&self, args: &Value) -> Result<Value, VantaError> {
        match required(args, &["action"])? {
            "screenshot" => self.screenshot(args).await,
            "cursor" | "cursor_position" => {
                let (x, y) = *self.session.pointer.lock();
                Ok(json!({ "x": x, "y": y }))
            }
            "batch" => {
                let steps = field(args, &["actions", "steps"])
                    .and_then(Value::as_array)
                    .ok_or_else(|| invalid("missing 'actions' for computer batch"))?;
                let mut results = Vec::with_capacity(steps.len());
                for step in steps {
                    if step["action"] == "batch" {
                        return Err(invalid("computer batches cannot be nested"));
                    }
                    results.push(Box::pin(self.computer(step)).await?);
                }
                Ok(json!({ "results": results }))
            }
            action => {
                let page = self.with_native_input().await?;
                match action {
                    "key" | "press" => page.press(args).await,
                    "type" => {
                        page.type_text(required(args, &["text"])?, Duration::ZERO)
                            .await?;
                        Ok(json!({ "typed": true }))
                    }
                    _ => page.mouse_command(args).await,
                }
            }
        }
    }
}
