use crate::plan::{CommandLine, LaunchOptions, ProxyUrl, path_arg};
use vanta_proto::VantaError;

pub(crate) fn command_line(
    options: &LaunchOptions,
    proxy: Option<&ProxyUrl>,
) -> Result<CommandLine, VantaError> {
    let mut args = vec![
        "serve".into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        options.debug_port.to_string(),
    ];
    if options.stealth {
        args.push("--stealth".into());
    }
    if options.allow_private_networks {
        args.push("--allow-private-network".into());
    }
    if let Some(dir) = &options.user_data_dir {
        args.extend(["--storage-dir".into(), path_arg(dir)?.into()]);
    }
    if let Some(proxy) = proxy {
        proxy.require_scheme(options.engine, &["http", "https", "socks5", "socks5h"])?;
        args.extend(["--proxy".into(), proxy.raw.clone()]);
    }
    if let Some(agent) = &options.user_agent {
        args.extend(["--user-agent".into(), agent.clone()]);
    }
    Ok(CommandLine::cdp(args))
}
