use crate::plan::{
    CommandLine, ControlProtocol, LaunchOptions, ProfileFile, ProxyUrl, invalid, path_arg,
};
use serde_json::{Value, json};
use vanta_proto::{RenderMode, VantaError, require_cap};

pub(crate) fn command_line(
    options: &LaunchOptions,
    proxy: Option<&ProxyUrl>,
) -> Result<CommandLine, VantaError> {
    require_cap(options.engine, "stealth", !options.stealth)?;

    require_cap(
        options.engine,
        "extensions at launch",
        options.extensions.is_empty(),
    )?;

    let viewport = options.viewport;
    let mut args = vec![
        format!("--remote-debugging-port={}", options.debug_port),
        "--no-remote".into(),
        "--new-instance".into(),
    ];
    let mut env = Vec::new();
    match options.render_mode {
        RenderMode::Headless => {
            args.push("--headless".into());
            env.push(("MOZ_HEADLESS_WIDTH".into(), viewport.width.to_string()));
            env.push(("MOZ_HEADLESS_HEIGHT".into(), viewport.height.to_string()));
        }
        RenderMode::Headful => {
            args.extend([
                "-width".into(),
                viewport.width.to_string(),
                "-height".into(),
                viewport.height.to_string(),
            ]);

            env.push(("MOZ_ENABLE_WAYLAND".into(), "0".into()));
        }
    }
    if let Some(dir) = &options.user_data_dir {
        args.extend(["-profile".into(), path_arg(dir)?.into()]);
    }

    Ok(CommandLine {
        protocol: ControlProtocol::WebDriverBidi,
        args,
        env,
        profile_files: vec![ProfileFile {
            name: "user.js".into(),
            contents: render_prefs(&prefs(options, proxy)?),
        }],
    })
}

fn prefs(
    options: &LaunchOptions,
    proxy: Option<&ProxyUrl>,
) -> Result<Vec<(&'static str, Value)>, VantaError> {
    let mut prefs = vec![
        ("browser.shell.checkDefaultBrowser", json!(false)),
        ("browser.startup.page", json!(0)),
        ("browser.aboutwelcome.enabled", json!(false)),
        ("datareporting.policy.dataSubmissionEnabled", json!(false)),
        ("app.update.disabledForTesting", json!(true)),
        (
            "layout.css.devPixelsPerPx",
            json!(options.viewport.device_scale_factor.to_string()),
        ),
    ];
    if let Some(agent) = &options.user_agent {
        prefs.push(("general.useragent.override", json!(agent)));
    }
    let Some(proxy) = proxy else {
        prefs.push(("network.proxy.type", json!(5)));
        return Ok(prefs);
    };
    proxy.reject_credentials(options.engine)?;
    let host = json!(proxy.host.trim_matches(['[', ']']));
    let port = json!(proxy.port);
    prefs.push(("network.proxy.type", json!(1)));

    prefs.push(("network.proxy.allow_hijacking_localhost", json!(true)));
    let (web_host, web_port, socks_host, socks_port) = match proxy.scheme.as_str() {
        "http" => (host, port, json!(""), json!(0)),
        "socks4" | "socks5" => (json!(""), json!(0), host, port),
        other => {
            require_cap(options.engine, &format!("{other} proxy"), false)?;
            return Err(invalid("unsupported proxy scheme"));
        }
    };
    prefs.extend([
        ("network.proxy.http", web_host.clone()),
        ("network.proxy.http_port", web_port.clone()),
        ("network.proxy.ssl", web_host),
        ("network.proxy.ssl_port", web_port),
        ("network.proxy.socks", socks_host),
        ("network.proxy.socks_port", socks_port),
        (
            "network.proxy.socks_version",
            json!(if proxy.scheme == "socks4" { 4 } else { 5 }),
        ),
        ("network.proxy.socks_remote_dns", json!(true)),
    ]);
    Ok(prefs)
}

fn render_prefs(prefs: &[(&str, Value)]) -> String {
    prefs
        .iter()
        .map(|(name, value)| format!("user_pref(\"{name}\", {value});\n"))
        .collect()
}
