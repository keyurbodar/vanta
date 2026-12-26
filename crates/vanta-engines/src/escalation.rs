use crate::plan::{LaunchOptions, LaunchPlan, build_launch_plan, invalid, validate_viewport};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vanta_proto::{
    CookieEntry, EngineKind, ErrorCode, PortableSessionState, StorageEntry, VantaError, Viewport,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Completion {
    Response,

    LoadEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CdpStep {
    pub method: &'static str,
    pub params: Value,
    pub completion: Completion,
}

impl CdpStep {
    fn new(method: &'static str, params: Value) -> Self {
        Self {
            method,
            params,
            completion: Completion::Response,
        }
    }

    fn navigate(url: &str) -> Self {
        Self {
            method: "Page.navigate",
            params: json!({ "url": url }),
            completion: Completion::LoadEvent,
        }
    }

    fn evaluate(expression: String) -> Self {
        Self::new(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true }),
        )
    }

    fn scripts_disabled(value: bool) -> Self {
        Self::new(
            "Emulation.setScriptExecutionDisabled",
            json!({ "value": value }),
        )
    }

    pub fn check(&self, result: &Value) -> Result<(), VantaError> {
        let failure = match self.method {
            "Page.navigate" => result["errorText"].as_str().filter(|text| !text.is_empty()),
            "Runtime.evaluate" => result.get("exceptionDetails").map(|details| {
                details["exception"]["description"]
                    .as_str()
                    .or(details["text"].as_str())
                    .unwrap_or("script threw")
            }),
            _ => None,
        };
        match failure {
            None => Ok(()),
            Some(text) => Err(VantaError::with_detail(
                ErrorCode::TransportFailed,
                format!("{} failed during session handoff", self.method),
                text,
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EscalationPlan {
    pub launch: LaunchPlan,
    pub steps: Vec<CdpStep>,
}

pub fn build_escalation_plan(
    state: &PortableSessionState,
    target: LaunchOptions,
) -> Result<EscalationPlan, VantaError> {
    if target.engine != EngineKind::Chrome {
        return Err(VantaError::unsupported(target.engine, "escalation target"));
    }
    let steps = build_hydration_steps(state)?;
    let launch = build_launch_plan(LaunchOptions {
        viewport: state.viewport,
        ..target
    })?;
    Ok(EscalationPlan { launch, steps })
}

pub fn build_hydration_steps(state: &PortableSessionState) -> Result<Vec<CdpStep>, VantaError> {
    validate_viewport(&state.viewport)?;
    if !state.scroll_x.is_finite() || !state.scroll_y.is_finite() {
        return Err(invalid("scroll position must be finite"));
    }
    let url = if state.url.is_empty() {
        "about:blank"
    } else {
        state.url.as_str()
    };
    let page_origin = match url {
        "about:blank" => None,
        _ => Some(origin_of(url).ok_or_else(|| invalid("session URL must be http(s)"))?),
    };

    let mut steps = vec![
        CdpStep::new("Page.enable", json!({})),
        CdpStep::new(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": state.viewport.width,
                "height": state.viewport.height,
                "deviceScaleFactor": state.viewport.device_scale_factor,
                "mobile": false,
            }),
        ),
    ];
    if !state.cookies.is_empty() {
        let cookies = state
            .cookies
            .iter()
            .map(cookie_param)
            .collect::<Result<Vec<_>, _>>()?;
        steps.push(CdpStep::new(
            "Network.setCookies",
            json!({ "cookies": cookies }),
        ));
    }

    let origins = storage_by_origin(state)?;
    if !origins.is_empty() {
        steps.push(CdpStep::scripts_disabled(true));
        for storage in &origins {
            let seed_url = if page_origin.as_ref() == Some(&storage.origin) {
                url.split('#').next().unwrap_or(url).to_string()
            } else {
                format!("{}/", storage.origin)
            };
            steps.push(CdpStep::navigate(&seed_url));
            steps.push(CdpStep::evaluate(storage.script()));
        }
        steps.push(CdpStep::scripts_disabled(false));

        if url != "about:blank" {
            steps.push(CdpStep::navigate("about:blank"));
        }
    }
    steps.push(CdpStep::navigate(url));
    if state.scroll_x != 0.0 || state.scroll_y != 0.0 {
        steps.push(CdpStep::evaluate(format!(
            "window.scrollTo({{left:{},top:{},behavior:'instant'}})",
            state.scroll_x, state.scroll_y
        )));
    }
    Ok(steps)
}

struct OriginStorage<'a> {
    origin: String,
    local: Vec<(&'a str, &'a str)>,
    session: Vec<(&'a str, &'a str)>,
}

impl OriginStorage<'_> {
    fn script(&self) -> String {
        let (origin, local, session) = (json!(self.origin), json!(self.local), json!(self.session));
        format!(
            "(()=>{{const o={origin};\
             if(location.origin!==o)throw new Error('expected origin '+o+', got '+location.origin);\
             for(const [k,v] of {local})localStorage.setItem(k,v);\
             for(const [k,v] of {session})sessionStorage.setItem(k,v);\
             return true}})()"
        )
    }
}

fn storage_by_origin(state: &PortableSessionState) -> Result<Vec<OriginStorage<'_>>, VantaError> {
    let mut origins: Vec<OriginStorage<'_>> = Vec::new();
    let local = state.local_storage.iter().map(|entry| (entry, true));
    let session = state.session_storage.iter().map(|entry| (entry, false));
    for (entry, is_local) in local.chain(session) {
        let origin = origin_of(&entry.origin)
            .ok_or_else(|| invalid(format!("storage origin '{}' is not http(s)", entry.origin)))?;
        let at = match origins.iter().position(|known| known.origin == origin) {
            Some(at) => at,
            None => {
                origins.push(OriginStorage {
                    origin,
                    local: Vec::new(),
                    session: Vec::new(),
                });
                origins.len() - 1
            }
        };
        let pair = (entry.key.as_str(), entry.value.as_str());
        if is_local {
            origins[at].local.push(pair);
        } else {
            origins[at].session.push(pair);
        }
    }
    Ok(origins)
}

fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => ":80",
        "https" => ":443",
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .to_ascii_lowercase();
    let host = host.strip_suffix(default_port).unwrap_or(&host);
    if host.is_empty() || host.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return None;
    }
    Some(format!("{scheme}://{host}"))
}

fn cookie_param(cookie: &CookieEntry) -> Result<Value, VantaError> {
    let bare_domain = cookie.domain.trim_start_matches('.');
    if bare_domain.is_empty() {
        return Err(invalid(format!("cookie '{}' has no domain", cookie.name)));
    }
    let path = if cookie.path.starts_with('/') {
        cookie.path.as_str()
    } else {
        "/"
    };
    let mut param = json!({
        "name": cookie.name,
        "value": cookie.value,
        "path": path,
        "httpOnly": cookie.http_only,
        "secure": cookie.secure,
    });
    if cookie.domain.starts_with('.') {
        param["domain"] = json!(cookie.domain);
    } else {
        let scheme = if cookie.secure { "https" } else { "http" };
        param["url"] = json!(format!("{scheme}://{bare_domain}/"));
    }

    if cookie.expires.is_finite() && cookie.expires > 0.0 {
        param["expires"] = json!(cookie.expires);
    }
    let same_site = match cookie.same_site.to_ascii_lowercase().as_str() {
        "strict" => Some("Strict"),
        "lax" => Some("Lax"),
        "none" if cookie.secure => Some("None"),
        _ => None,
    };
    if let Some(same_site) = same_site {
        param["sameSite"] = json!(same_site);
    }
    Ok(param)
}

pub fn build_export_steps() -> [CdpStep; 2] {
    [
        CdpStep::new("Network.getAllCookies", json!({})),
        CdpStep::evaluate(
            "(()=>{const read=s=>Object.keys(s).map(k=>[k,s.getItem(k)]);\
             const web=/^https?:$/.test(location.protocol);\
             return JSON.stringify({url:location.href,origin:location.origin,\
             x:window.scrollX,y:window.scrollY,\
             w:window.innerWidth,h:window.innerHeight,d:window.devicePixelRatio,\
             local:web?read(localStorage):[],session:web?read(sessionStorage):[]})})()"
                .to_string(),
        ),
    ]
}

pub fn parse_exported_state(
    cookies: &Value,
    page: &Value,
) -> Result<PortableSessionState, VantaError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Cookie {
        name: String,
        value: String,
        domain: String,
        path: String,
        #[serde(default = "session_expiry")]
        expires: f64,
        #[serde(default)]
        http_only: bool,
        #[serde(default)]
        secure: bool,
        #[serde(default)]
        same_site: String,
    }
    fn session_expiry() -> f64 {
        -1.0
    }
    #[derive(Deserialize)]
    struct Page {
        url: String,
        origin: String,
        x: f64,
        y: f64,
        w: u32,
        h: u32,
        d: f64,
        local: Vec<(String, String)>,
        session: Vec<(String, String)>,
    }

    let malformed = |error: serde_json::Error| {
        VantaError::with_detail(
            ErrorCode::TransportFailed,
            "engine returned malformed session state",
            error.to_string(),
        )
    };
    build_export_steps()[1].check(page)?;
    let cookies: Vec<Cookie> =
        serde_json::from_value(cookies["cookies"].clone()).map_err(malformed)?;
    let text = page["result"]["value"].as_str().unwrap_or_default();
    let page: Page = serde_json::from_str(text).map_err(malformed)?;

    let entries = |pairs: Vec<(String, String)>| {
        pairs
            .into_iter()
            .map(|(key, value)| StorageEntry {
                origin: page.origin.clone(),
                key,
                value,
            })
            .collect()
    };
    Ok(PortableSessionState {
        scroll_x: page.x,
        scroll_y: page.y,
        viewport: Viewport {
            width: page.w,
            height: page.h,
            device_scale_factor: page.d,
        },
        cookies: cookies
            .into_iter()
            .map(|cookie| CookieEntry {
                name: cookie.name,
                value: cookie.value,
                domain: cookie.domain,
                path: cookie.path,
                expires: cookie.expires,
                http_only: cookie.http_only,
                secure: cookie.secure,
                same_site: cookie.same_site,
            })
            .collect(),
        local_storage: entries(page.local),
        session_storage: entries(page.session),
        url: page.url,
    })
}
