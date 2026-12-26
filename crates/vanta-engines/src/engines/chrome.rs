use crate::plan::{CommandLine, LaunchOptions, ProxyUrl, invalid, path_arg};
use vanta_proto::{RenderMode, VantaError};

pub(crate) fn command_line(
    options: &LaunchOptions,
    proxy: Option<&ProxyUrl>,
) -> Result<CommandLine, VantaError> {
    let viewport = options.viewport;
    let mut args = vec![
        format!("--remote-debugging-port={}", options.debug_port),
        format!("--window-size={},{}", viewport.width, viewport.height),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-background-networking".into(),
        "--disable-sync".into(),
        "--disable-dev-shm-usage".into(),
        "--disable-background-timer-throttling".into(),
        "--disable-backgrounding-occluded-windows".into(),
        "--disable-renderer-backgrounding".into(),
        "--password-store=basic".into(),
        "--enable-features=WebMCP".into(),
    ];
    match options.render_mode {
        RenderMode::Headless => args.push("--headless=new".into()),

        RenderMode::Headful => args.extend([
            "--ozone-platform=x11".into(),
            "--window-position=0,0".into(),
            "--disable-gpu-vsync".into(),
        ]),
    }
    if viewport.device_scale_factor != 1.0 {
        args.push(format!(
            "--force-device-scale-factor={}",
            viewport.device_scale_factor
        ));
    }
    if options.stealth {
        args.push("--disable-blink-features=AutomationControlled".into());
    }
    if options.no_sandbox {
        args.push("--no-sandbox".into());
    }
    if let Some(dir) = &options.user_data_dir {
        args.push(format!("--user-data-dir={}", path_arg(dir)?));
    }
    if let Some(proxy) = proxy {
        proxy.require_scheme(options.engine, &["http", "https", "socks4", "socks5"])?;
        proxy.reject_credentials(options.engine)?;
        args.push(format!(
            "--proxy-server={}://{}:{}",
            proxy.scheme, proxy.host, proxy.port
        ));

        args.push("--webrtc-ip-handling-policy=disable_non_proxied_udp".into());
    }
    if let Some(agent) = &options.user_agent {
        args.push(format!("--user-agent={agent}"));
    }
    if !options.extensions.is_empty() {
        let paths = options
            .extensions
            .iter()
            .map(|path| path_arg(path))
            .collect::<Result<Vec<_>, _>>()?;
        if paths.iter().any(|path| path.contains(',')) {
            return Err(invalid("Chrome extension paths cannot contain a comma"));
        }
        let joined = paths.join(",");
        args.push(format!("--disable-extensions-except={joined}"));
        args.push(format!("--load-extension={joined}"));
    }
    Ok(CommandLine::cdp(args))
}
