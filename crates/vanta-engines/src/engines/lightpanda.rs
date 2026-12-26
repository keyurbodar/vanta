use crate::plan::{CommandLine, LaunchOptions, ProxyUrl, invalid};
use vanta_proto::{VantaError, require_cap};

pub(crate) fn command_line(
    options: &LaunchOptions,
    proxy: Option<&ProxyUrl>,
) -> Result<CommandLine, VantaError> {
    let engine = options.engine;
    require_cap(engine, "stealth", !options.stealth)?;
    require_cap(
        engine,
        "persistent profile",
        options.user_data_dir.is_none(),
    )?;
    let mut args = vec![
        "serve".into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        options.debug_port.to_string(),
    ];
    if let Some(proxy) = proxy {
        proxy.require_scheme(engine, &["http", "https"])?;
        args.extend(["--http-proxy".into(), proxy.raw.clone()]);
    }
    if let Some(agent) = &options.user_agent {
        if agent.to_ascii_lowercase().contains("mozilla") {
            return Err(invalid(
                "Lightpanda refuses user agents containing 'Mozilla'",
            ));
        }
        args.extend(["--user-agent".into(), agent.clone()]);
    }
    let mut line = CommandLine::cdp(args);
    line.env
        .push(("LIGHTPANDA_DISABLE_TELEMETRY".into(), "true".into()));
    Ok(line)
}
