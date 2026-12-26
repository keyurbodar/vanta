use super::BrowserSession;
use super::args::{invalid, not_found, not_ready};
use super::locator::{Target, parse_target};
use super::native::NativeInput;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use vanta_cdp_io::CdpTransport;
use vanta_proto::{ErrorCode, VantaError};

const POLL: Duration = Duration::from_millis(50);

const ACTIONABLE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub(super) struct Frame {
    pub frame_id: String,

    pub cdp_session: Option<String>,

    pub parent_session: Option<String>,
}

impl Frame {
    pub(super) fn is_remote(&self) -> bool {
        self.cdp_session != self.parent_session
    }
}

#[derive(Debug, Clone)]
pub(super) struct Element {
    pub object_id: String,
    pub role: String,
    pub name: String,
}

pub(super) struct Page<'a> {
    pub session: &'a BrowserSession,

    pub tab: Option<String>,
    pub timeout_ms: u64,

    pub native: Option<NativeInput>,

    pub acts: bool,
    frames: Vec<Frame>,
}

const THIS_ELEMENT: &str = "const el=this.nodeType===1?this:this.parentElement;\
    if(!el||!el.isConnected)return{hb_error:'not_found',message:'element is no longer in the page; take a new snapshot'};\
    const fail=(code,message)=>({hb_error:code,message});";

impl<'a> Page<'a> {
    pub(super) fn new(session: &'a BrowserSession, timeout_ms: u64) -> Self {
        Self {
            session,
            tab: session.active_tab(),
            timeout_ms,
            native: None,
            acts: false,
            frames: session.frames.lock().clone(),
        }
    }

    pub(super) fn dom_session(&self) -> Option<&str> {
        match self.frames.last() {
            Some(frame) => frame.cdp_session.as_deref(),
            None => self.tab.as_deref(),
        }
    }

    pub(super) fn frames(&self) -> &[Frame] {
        &self.frames
    }

    pub(super) async fn call_in(
        &self,
        cdp_session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, VantaError> {
        let raw = self
            .session
            .transport
            .call(
                method,
                Some(&params.to_string()),
                cdp_session,
                self.timeout_ms,
            )
            .await?;
        serde_json::from_str(&raw).map_err(|error| {
            VantaError::with_detail(
                ErrorCode::Internal,
                format!("malformed {method} response"),
                error.to_string(),
            )
        })
    }

    pub(super) async fn call(&self, method: &str, params: Value) -> Result<Value, VantaError> {
        self.call_in(self.tab.as_deref(), method, params).await
    }

    pub(super) async fn acting<T>(
        &self,
        work: impl Future<Output = Result<T, VantaError>>,
    ) -> Result<T, VantaError> {
        let control = self.session.control()?;
        let _turn = control.agent_turn().await?;
        work.await
    }

    pub(super) async fn input(&self, method: &str, params: Value) -> Result<Value, VantaError> {
        self.acting(self.call(method, params)).await
    }

    pub(super) async fn acting_natively(
        &self,
        native: &NativeInput,
        act: impl FnOnce(&NativeInput) -> Result<(), VantaError>,
    ) -> Result<(), VantaError> {
        let acted = self.acting(async { act(native) }).await;
        if let Err(error) = &acted
            && error.code == ErrorCode::HumanTakeoverActive
        {
            native.release();
        }
        acted
    }

    pub(super) async fn call_dom(&self, method: &str, params: Value) -> Result<Value, VantaError> {
        self.call_in(self.dom_session(), method, params).await
    }

    pub(super) async fn call_browser(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, VantaError> {
        self.call_in(None, method, params).await
    }

    async fn evaluate(&self, expression: &str, options: Value) -> Result<Value, VantaError> {
        let mut params = options;
        params["expression"] = json!(expression);
        if let Some(frame) = self.frames.last().filter(|frame| !frame.is_remote()) {
            let context = self
                .session
                .observed
                .context_of(frame.cdp_session.as_deref(), &frame.frame_id)
                .ok_or_else(|| {
                    not_ready("the selected frame is gone or loading; run `frame main`")
                })?;
            params["contextId"] = json!(context);
        }
        script_result(self.call_dom("Runtime.evaluate", params).await?)
    }

    pub(super) async fn eval(&self, expression: &str) -> Result<Value, VantaError> {
        let options = json!({ "returnByValue": true, "awaitPromise": true });
        let result = self.evaluate(expression, options).await?;
        reported_error(result.get("value").cloned().unwrap_or(Value::Null))
    }

    pub(super) async fn eval_raw(&self, script: &str) -> Result<Value, VantaError> {
        let options = json!({
            "returnByValue": true,
            "awaitPromise": true,
            "userGesture": true,
        });
        let result = self.evaluate(script, options).await?;
        Ok(result.get("value").cloned().unwrap_or(Value::Null))
    }

    pub(super) async fn eval_with_gesture(&self, expression: &str) -> Result<Value, VantaError> {
        let options = json!({ "returnByValue": true, "awaitPromise": true, "userGesture": true });
        let result = self.evaluate(expression, options).await?;
        reported_error(result.get("value").cloned().unwrap_or(Value::Null))
    }

    pub(super) async fn on_element(
        &self,
        element: &Element,
        body: &str,
        args: Value,
    ) -> Result<Value, VantaError> {
        let raw = self
            .call_dom(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": element.object_id,
                    "functionDeclaration": format!("async function(a){{{THIS_ELEMENT}{body}}}"),
                    "arguments": [{ "value": args }],
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        let result = script_result(raw)?;
        reported_error(result.get("value").cloned().unwrap_or(Value::Null))
    }

    pub(super) async fn act_on(
        &self,
        element: &Element,
        body: &str,
        args: Value,
    ) -> Result<Value, VantaError> {
        self.acting(self.on_element(element, body, args)).await
    }

    pub(super) async fn resolve(&self, target: &str) -> Result<Element, VantaError> {
        self.resolve_target(&parse_target(target)?).await
    }

    pub(super) async fn resolve_target(&self, target: &Target) -> Result<Element, VantaError> {
        match target {
            Target::Query { list, index } => self.resolve_query(list, *index).await,
            Target::Ref(locator) => {
                let found = self.resolve_ax(&self.session.driver, locator)?;
                self.element_of(found).await
            }
            Target::Semantic { locator, fallback } => match self.find_semantic(locator).await {
                Err(error) if error.code == ErrorCode::NotFound => match fallback {
                    Some(list) => self.resolve_query(list, 0).await,
                    None => Err(error),
                },
                Ok(found) => self.element_of(found).await,
                Err(error) => Err(error),
            },
        }
    }

    pub(super) async fn count(&self, target: &Target) -> Result<usize, VantaError> {
        if let Target::Query { list, .. } = target {
            let count = self.eval(&format!("({list}).length")).await?;
            return Ok(usize::try_from(count.as_u64().unwrap_or(0)).unwrap_or(usize::MAX));
        }
        match self.resolve_target(target).await {
            Ok(_) => {}
            Err(error) if error.code == ErrorCode::NotFound => return Ok(0),
            Err(error) => return Err(error),
        }
        let Target::Semantic { locator, .. } = target else {
            return Ok(1);
        };
        let mut index = 0;
        let mut count = 0;
        while let Ok(found) = self.resolve_ax(
            &self.session.finder,
            &json!({ "Nth": { "inner": locator, "index": index } }),
        ) {
            index += 1;
            count += usize::from(found.role != "RootWebArea");
        }
        Ok(count.max(1))
    }

    async fn resolve_query(&self, list: &str, index: usize) -> Result<Element, VantaError> {
        let object = self
            .evaluate(&format!("({list})[{index}]"), json!({}))
            .await?;
        let Some(object_id) = object["objectId"].as_str() else {
            return Err(not_found("no element matches the selector"));
        };
        let mut element = Element {
            object_id: object_id.to_owned(),
            role: String::new(),
            name: String::new(),
        };
        let about = self
            .on_element(
                &element,
                "return{role:el.getAttribute('role')||el.tagName.toLowerCase(),\
                 name:(el.getAttribute('aria-label')||el.innerText||el.getAttribute('placeholder')||'').trim().slice(0,200)}",
                Value::Null,
            )
            .await?;
        element.role = about["role"].as_str().unwrap_or_default().to_owned();
        element.name = about["name"].as_str().unwrap_or_default().to_owned();
        Ok(element)
    }

    fn resolve_ax(
        &self,
        driver: &super::AxDriver,
        locator: &Value,
    ) -> Result<vanta_cdp_io::ResolvedTarget, VantaError> {
        let locator = serde_json::from_value(locator.clone())
            .map_err(|error| invalid(format!("invalid locator: {error}")))?;
        driver.resolve(self.dom_session(), &locator)
    }

    async fn find_semantic(
        &self,
        locator: &Value,
    ) -> Result<vanta_cdp_io::ResolvedTarget, VantaError> {
        let options = serde_json::from_value(json!({
            "interactive_only": false,
            "compact": false,
            "max_depth": null,
            "selector": null,
            "include_refs": false,
        }))
        .map_err(|error| invalid(format!("invalid snapshot options: {error}")))?;
        self.session
            .finder
            .snapshot(self.dom_session(), &options)
            .await?;

        let first = self.resolve_ax(&self.session.finder, locator)?;
        if first.role != "RootWebArea" {
            return Ok(first);
        }
        self.resolve_ax(
            &self.session.finder,
            &json!({ "Nth": { "inner": locator, "index": 1 } }),
        )
    }

    async fn element_of(&self, found: vanta_cdp_io::ResolvedTarget) -> Result<Element, VantaError> {
        let stale = || not_found("element is no longer in the page; take a new snapshot");
        let backend_id = found.backend_dom_node_id.ok_or_else(stale)?;
        let node = self
            .call_dom("DOM.resolveNode", json!({ "backendNodeId": backend_id }))
            .await
            .map_err(|error| match error.code {
                ErrorCode::Timeout | ErrorCode::TransportFailed => error,
                _ => stale(),
            })?;
        let object_id = node["object"]["objectId"].as_str().ok_or_else(stale)?;
        Ok(Element {
            object_id: object_id.to_owned(),
            role: found.role,
            name: found.name,
        })
    }

    pub(super) async fn actionable_point(
        &self,
        element: &Element,
        hit: bool,
    ) -> Result<(f64, f64), VantaError> {
        const STATE: &str = "\
            if(!el.checkVisibility({visibilityProperty:true}))return{why:'is not visible',tag:'not_visible'};\
            let r=el.getBoundingClientRect();\
            if(r.bottom<=0||r.right<=0||r.top>=innerHeight||r.left>=innerWidth||r.top+r.height/2<0||r.top+r.height/2>innerHeight||r.left+r.width/2<0||r.left+r.width/2>innerWidth){\
              el.scrollIntoView({block:'center',inline:'center',behavior:'instant'});r=el.getBoundingClientRect()}\
            if(!(r.width>0&&r.height>0))return{why:'has no size',tag:'zero_bounds'};\
            if(a.hit&&(el.matches(':disabled')||el.getAttribute('aria-disabled')==='true'))return{why:'is disabled',tag:'disabled'};\
            const x=(Math.max(r.left,0)+Math.min(r.right,innerWidth))/2,y=(Math.max(r.top,0)+Math.min(r.bottom,innerHeight))/2;\
            if(a.hit){const top=el.getRootNode().elementFromPoint(x,y);\
              if(!(top&&(el.contains(top)||top.closest('label')?.control===el)))\
                return{why:'is covered by '+(top?'<'+top.tagName.toLowerCase()+'>':'nothing clickable'),tag:'occluded'}}\
            return{x,y}";
        let deadline =
            Instant::now() + ACTIONABLE_TIMEOUT.min(Duration::from_millis(self.timeout_ms));
        loop {
            let args = json!({ "hit": hit });

            let state = if self.acts {
                self.act_on(element, STATE, args).await?
            } else {
                self.on_element(element, STATE, args).await?
            };
            if let (Some(x), Some(y)) = (state["x"].as_f64(), state["y"].as_f64()) {
                let (dx, dy) = self.frame_offset().await?;
                return Ok((x + dx, y + dy));
            }
            if Instant::now() >= deadline {
                let why = state["why"].as_str().unwrap_or("is not actionable");
                return Err(VantaError::with_detail(
                    ErrorCode::NotReady,
                    format!("element '{}' ({}) {why}", element.name, element.role),
                    state["tag"].as_str().unwrap_or("not_actionable"),
                ));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn frame_offset(&self) -> Result<(f64, f64), VantaError> {
        let mut offset = (0.0, 0.0);
        let mut depth = self.frames.len();
        while let Some(frame) = depth.checked_sub(1).map(|at| &self.frames[at]) {
            let parent = frame.parent_session.as_deref();
            let owner = self
                .call_in(
                    parent,
                    "DOM.getFrameOwner",
                    json!({ "frameId": frame.frame_id }),
                )
                .await?;
            let model = self
                .call_in(
                    parent,
                    "DOM.getBoxModel",
                    json!({ "backendNodeId": owner["backendNodeId"] }),
                )
                .await?;
            let corner = &model["model"]["content"];
            offset.0 += corner[0].as_f64().unwrap_or_default();
            offset.1 += corner[1].as_f64().unwrap_or_default();

            depth = self.frames[..depth - 1]
                .iter()
                .rposition(Frame::is_remote)
                .map_or(0, |at| at + 1);
        }
        Ok(offset)
    }

    pub(super) async fn poll_until<T, F>(
        &self,
        what: &str,
        mut check: impl FnMut() -> F,
    ) -> Result<T, VantaError>
    where
        F: Future<Output = Result<Option<T>, VantaError>>,
    {
        let deadline = Instant::now() + Duration::from_millis(self.timeout_ms);
        loop {
            match check().await {
                Ok(Some(value)) => return Ok(value),
                Ok(None) => {}

                Err(error) if matches!(error.code, ErrorCode::Internal | ErrorCode::NotReady) => {}
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(VantaError::new(
                    ErrorCode::Timeout,
                    format!("timed out after {} ms waiting for {what}", self.timeout_ms),
                ));
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

fn script_result(mut response: Value) -> Result<Value, VantaError> {
    if let Some(details) = response.get("exceptionDetails") {
        let text = details["exception"]["description"]
            .as_str()
            .or(details["exception"]["value"].as_str())
            .or(details["text"].as_str())
            .unwrap_or("uncaught exception");
        return Err(VantaError::with_detail(
            ErrorCode::Internal,
            "JavaScript evaluation failed",
            text,
        ));
    }
    Ok(response["result"].take())
}

fn reported_error(value: Value) -> Result<Value, VantaError> {
    let Some(code) = value.get("hb_error").and_then(Value::as_str) else {
        return Ok(value);
    };
    let code = match code {
        "not_found" => ErrorCode::NotFound,
        "invalid_argument" => ErrorCode::InvalidArgument,
        _ => ErrorCode::NotReady,
    };
    let message = value["message"].as_str().unwrap_or("element script failed");
    Err(VantaError::new(code, message))
}
