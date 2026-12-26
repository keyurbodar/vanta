use crate::plan::{CommandLine, LaunchOptions, ProxyUrl, path_arg};
use vanta_proto::{VantaError, require_cap};

pub(crate) fn command_line(
    options: &LaunchOptions,
    proxy: Option<&ProxyUrl>,
) -> Result<CommandLine, VantaError> {
    require_cap(options.engine, "stealth", !options.stealth)?;
    let viewport = options.viewport;
    require_cap(
        options.engine,
        "device scale factor at launch",
        viewport.device_scale_factor == 1.0,
    )?;
    let mut args = vec![
        "serve".into(),
        "--cdp".into(),
        format!("--port={}", options.debug_port),
        "--shared".into(),
        format!("--window-size={},{}", viewport.width, viewport.height),
    ];
    if let Some(dir) = &options.user_data_dir {
        args.push(format!("--user-data-dir={}", path_arg(dir)?));
    }
    if let Some(proxy) = proxy {
        proxy.require_scheme(options.engine, &["http", "https", "socks5", "socks5h"])?;
        args.push(format!("--proxy-server={}", proxy.raw));
    }
    if let Some(agent) = &options.user_agent {
        args.push(format!("--user-agent={agent}"));
    }
    Ok(CommandLine::cdp(args))
}
