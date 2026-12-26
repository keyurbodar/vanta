use serde_json::json;
use vanta_cdp_io::CdpTransport;

pub(super) const STEALTH_INIT_SCRIPT: &str = r#"(() => {
  try {
    const proto = Object.getPrototypeOf(navigator);
    Object.defineProperty(proto, 'webdriver', { get: () => undefined, configurable: true });

    if (!window.chrome) {
      Object.defineProperty(window, 'chrome', {
        value: {
          runtime: {
            OnInstalledReason: { INSTALL: 'install', UPDATE: 'update', CHROME_UPDATE: 'chrome_update' },
            PlatformOs: { MAC: 'mac', WIN: 'win', ANDROID: 'android', CROS: 'cros', LINUX: 'linux' },
            connect: () => {},
            sendMessage: () => {},
          },
          loadTimes: () => ({}),
          csi: () => ({}),
          app: { isInstalled: false },
        },
        configurable: true,
      });
    }

    if (!navigator.hardwareConcurrency || navigator.hardwareConcurrency < 4) {
      Object.defineProperty(proto, 'hardwareConcurrency', { get: () => 8, configurable: true });
    }
    if (!navigator.deviceMemory || navigator.deviceMemory < 4) {
      Object.defineProperty(proto, 'deviceMemory', { get: () => 8, configurable: true });
    }

    if (!navigator.languages || navigator.languages.length === 0) {
      Object.defineProperty(proto, 'languages', { get: () => ['en-US', 'en'], configurable: true });
    }
    if (!navigator.plugins || navigator.plugins.length === 0) {
      const fakePlugins = [
        { name: 'PDF Viewer', filename: 'internal-pdf-viewer', description: 'Portable Document Format' },
        { name: 'Chrome PDF Viewer', filename: 'internal-pdf-viewer', description: 'Portable Document Format' },
        { name: 'Chromium PDF Viewer', filename: 'internal-pdf-viewer', description: 'Portable Document Format' },
      ];
      Object.defineProperty(proto, 'plugins', { get: () => fakePlugins, configurable: true });
    }

    const patchWebGL = (ctor) => {
      if (!ctor || !ctor.prototype || !ctor.prototype.getParameter) return;
      const orig = ctor.prototype.getParameter;
      ctor.prototype.getParameter = function(param) {
        if (param === 37445) return 'Intel Inc.';
        if (param === 37446) return 'Intel Iris OpenGL Engine';
        return orig.apply(this, arguments);
      };
    };
    patchWebGL(window.WebGLRenderingContext);
    patchWebGL(window.WebGL2RenderingContext);

    if (navigator.permissions && navigator.permissions.query) {
      const origQuery = navigator.permissions.query.bind(navigator.permissions);
      navigator.permissions.query = (params) => (
        params && params.name === 'notifications'
          ? Promise.resolve({ state: Notification.permission })
          : origQuery(params)
      );
    }

    for (const key of Object.keys(window)) {
      if (key.startsWith('cdc_') || key.startsWith('$cdc_')) {
        try { delete window[key]; } catch (_) {}
      }
    }

    if (typeof window.Worker === 'function') {
      const OrigWorker = window.Worker;
      const workerPatch = `(() => { try {
        const p = Object.getPrototypeOf(self.navigator);
        Object.defineProperty(p, 'webdriver', { get: () => undefined, configurable: true });
        if (!self.navigator.hardwareConcurrency || self.navigator.hardwareConcurrency < 4) {
          Object.defineProperty(p, 'hardwareConcurrency', { get: () => 8, configurable: true });
        }
        if (!self.navigator.deviceMemory || self.navigator.deviceMemory < 4) {
          Object.defineProperty(p, 'deviceMemory', { get: () => 8, configurable: true });
        }
      } catch (_) {} })();\n`;
      window.Worker = new Proxy(OrigWorker, {
        construct(target, args, newTarget) {
          try {
            const url = String(args[0] || '');
            if (url.startsWith('blob:')) {
              return Reflect.construct(target, args, newTarget);
            }
            const opts = args[1] || {};
            if (opts.type !== 'module' && (url.startsWith('/') || url.startsWith(location.origin))) {
              const abs = new URL(url, location.href).href;
              const blob = new Blob([workerPatch + `importScripts(${JSON.stringify(abs)});`], { type: 'application/javascript' });
              return Reflect.construct(target, [URL.createObjectURL(blob), opts], newTarget);
            }
          } catch (_) {}
          return Reflect.construct(target, args, newTarget);
        }
      });
    }
  } catch (_) {}
})();"#;

pub(super) const AD_HOST_SUFFIXES: &[&str] = &[
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "google-analytics.com",
    "googletagmanager.com",
    "adservice.google.com",
    "connect.facebook.net",
    "ads.twitter.com",
    "analytics.tiktok.com",
    "hotjar.com",
    "segment.io",
    "mixpanel.com",
    "amplitude.com",
    "adnxs.com",
    "criteo.com",
    "taboola.com",
    "outbrain.com",
    "pubmatic.com",
    "rubiconproject.com",
];

pub(super) fn is_ad_url(url: &str) -> bool {
    let Some(after_scheme) = url.split("://").nth(1) else {
        return false;
    };
    let host = after_scheme
        .split(['/', '?', '#', ':'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    AD_HOST_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

pub(super) async fn apply_stealth(
    transport: &dyn CdpTransport,
    cdp_session: Option<&str>,
    timeout_ms: u64,
) {
    let script_params = json!({ "source": STEALTH_INIT_SCRIPT }).to_string();
    let _ = transport
        .call(
            "Page.addScriptToEvaluateOnNewDocument",
            Some(&script_params),
            cdp_session,
            timeout_ms,
        )
        .await;

    if let Ok(raw) = transport
        .call("Browser.getVersion", Some("{}"), None, timeout_ms)
        .await
        && let Ok(ver) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(ua) = ver["userAgent"].as_str()
    {
        let clean_ua = ua.replace("HeadlessChrome/", "Chrome/");
        let major = clean_ua
            .split("Chrome/")
            .nth(1)
            .and_then(|s| s.split('.').next())
            .unwrap_or("136");
        let params = json!({
            "userAgent": clean_ua,
            "acceptLanguage": "en-US,en;q=0.9",
            "platform": "Linux x86_64",
            "userAgentMetadata": {
                "brands": [
                    { "brand": "Chromium", "version": major },
                    { "brand": "Google Chrome", "version": major },
                    { "brand": "Not_A Brand", "version": "24" }
                ],
                "fullVersion": format!("{major}.0.0.0"),
                "platform": "Linux",
                "platformVersion": "6.8.0",
                "architecture": "x86",
                "model": "",
                "mobile": false
            }
        })
        .to_string();
        let _ = transport
            .call(
                "Emulation.setUserAgentOverride",
                Some(&params),
                cdp_session,
                timeout_ms,
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ad_host_filter_matches_trackers_and_allows_normal_sites() {
        assert!(is_ad_url(
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js"
        ));
        assert!(is_ad_url("https://www.google-analytics.com/g/collect"));
        assert!(is_ad_url("https://doubleclick.net/pixel"));
        assert!(!is_ad_url("https://news.ycombinator.com/"));
        assert!(!is_ad_url("https://github.com/browserbase/stagehand"));
    }
}
