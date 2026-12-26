use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use vanta_mesh::*;
use vanta_proto::ErrorCode;

fn config() -> VpsInitConfig {
    let ca = MeshCa::generate("mesh").unwrap();
    VpsInitConfig {
        ssh_target: "ubuntu@203.0.113.7".into(),
        node_name: "eu-1".into(),
        zone: "eu-central".into(),
        ctl_endpoint: "ctl.example.com:7443".into(),
        listen_port: 7443,
        binary_url: "https://example.com/releases/v1/vanta-node".into(),
        binary_sha256: "a".repeat(64),
        identity: ca.issue(&["eu-1"]).unwrap(),
        ctl_trust: CtlTrust::Ca(ca.cert_pem().into()),
        limits: CgroupLimits::default(),
    }
}

fn assert_rejected(mutate: impl FnOnce(&mut VpsInitConfig), what: &str) {
    let mut config = config();
    mutate(&mut config);
    let error = generate_vps_init_script(&config).expect_err(what);
    assert_eq!(error.code, ErrorCode::InvalidArgument, "{what}");
}

#[test]
fn injection_is_rejected_in_every_text_field() {
    let payloads = [
        "$(id)", "`id`", ";id", "&&id", "|id", "'id'", "\"id\"", "\nid", "\0", " id", ">x", "*",
        "\\", "%n", "${IFS}", "#", "é",
    ];
    for payload in payloads {
        let (p, what) = (payload, payload);
        assert_rejected(|c| c.node_name = format!("eu{p}"), what);
        assert_rejected(|c| c.zone = format!("eu{p}"), what);
        assert_rejected(|c| c.ctl_endpoint = format!("ctl{p}:7443"), what);
        assert_rejected(|c| c.ctl_endpoint = format!("ctl:7443{p}"), what);
        assert_rejected(|c| c.binary_url = format!("https://e.com/{p}"), what);
        assert_rejected(|c| c.binary_sha256 = format!("{}{p}", "a".repeat(64)), what);
        assert_rejected(|c| c.ssh_target = format!("root@h{p}"), what);
        assert_rejected(|c| c.ssh_target = format!("r{p}@h"), what);
    }

    assert_rejected(
        |c| {
            let pem = c.identity.cert_pem().to_owned();
            c.ctl_trust = CtlTrust::PinnedCert(format!("{pem}'; id; '"));
        },
        "PEM",
    );
}

#[test]
fn malformed_values_are_rejected() {
    for bad in ["", "-flag", ".hidden", &"a".repeat(64)] {
        assert_rejected(|c| c.node_name = bad.into(), bad);
        assert_rejected(|c| c.zone = bad.into(), bad);
    }
    for bad in [
        "",
        "ctl",
        "ctl:",
        ":7443",
        "ctl:0",
        "ctl:+1",
        "ctl:65536",
        "-ctl:1",
        "0.0.0.0:7443",
        "[fe80::1%1]:7443",
        "http://ctl:1",
    ] {
        assert_rejected(|c| c.ctl_endpoint = bad.into(), bad);
    }
    for good in ["10.0.0.1:7443", "[2001:db8::1]:7443", "ctl:1"] {
        let mut config = config();
        config.ctl_endpoint = good.into();
        generate_vps_init_script(&config).unwrap();
    }
    assert_rejected(|c| c.binary_url = "http://e.com/x".into(), "plain http");
    assert_rejected(|c| c.ctl_trust = CtlTrust::Ca("".into()), "no cert");
    assert_rejected(|c| c.listen_port = 443, "privileged port");
    assert_rejected(|c| c.limits.memory_max_percent = 101, "memory");
    assert_rejected(|c| c.limits.cpu_quota_percent = Some(0), "cpu");
}

#[test]
fn ssh_argv_cannot_be_turned_into_options() {
    let mut config = config();
    assert_eq!(
        config.ssh_argv().unwrap(),
        ["ssh", "--", "ubuntu@203.0.113.7", "sudo -n bash -s"]
    );
    for bad in [
        "host",
        "-oProxyCommand=id@h",
        "root@-oProxyCommand=id",
        "@h",
    ] {
        config.ssh_target = bad.into();
        assert!(config.ssh_argv().is_err(), "{bad}");
    }
}

#[test]
fn unit_carries_limits_and_debug_hides_the_key() {
    let mut config = config();
    config.limits.cpu_quota_percent = Some(400);
    let unit = generate_systemd_unit(&config).unwrap();
    for line in [
        "MemoryHigh=80%",
        "MemoryMax=90%",
        "TasksMax=8192",
        "CPUQuota=400%",
        "Delegate=yes",
        "User=vanta",
    ] {
        assert!(unit.lines().any(|l| l == line), "missing {line}");
    }
    assert!(unit.contains("--ctl ctl.example.com:7443 "));
    assert!(unit.contains("--ctl-ca "));
    assert!(!unit.contains("PRIVATE KEY"));
    assert!(!format!("{config:?}").contains("PRIVATE KEY"));
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/bash\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct Sandbox {
    root: PathBuf,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "vanta-mesh-bootstrap-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        for dir in [
            "bin",
            "etc/systemd/system",
            "usr/local/bin",
            "run/systemd/system",
            "cg",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }

        for tool in [
            "bash",
            "cat",
            "chmod",
            "cmp",
            "cp",
            "cut",
            "flock",
            "grep",
            "head",
            "mktemp",
            "od",
            "rm",
            "sed",
            "sha256sum",
            "touch",
            "tr",
        ] {
            let real = ["/usr/bin", "/bin"].map(|dir| Path::new(dir).join(tool));
            let real = real.iter().find(|path| path.exists()).expect(tool);
            std::os::unix::fs::symlink(real, root.join("bin").join(tool)).unwrap();
        }
        fs::write(root.join("cg/cgroup.controllers"), "cpu memory").unwrap();
        fs::write(root.join("release"), "fake vanta-node binary").unwrap();
        let r = root.display();
        let stub = |name: &str, body: String| write_exec(&root.join("bin").join(name), &body);
        stub(
            "id",
            format!("if [ $# -eq 1 ]; then echo 0; else test -e {r}/user; fi"),
        );
        stub(
            "useradd",
            format!("touch {r}/user; echo useradd >> {r}/log"),
        );
        stub("chown", String::new());
        stub("sleep", String::new());
        stub("google-chrome-stable", String::new());
        stub("dpkg", "echo amd64".into());
        stub(
            "apt-get",
            format!(
                "read -r && echo ate-the-script >> {r}/log\necho \"apt-get ${{*: -1}}\" | sed 's|/.*/||' >> {r}/log\n\
                 case $* in *chrome.deb) made=google-chrome-stable;; *' xvfb') made=Xvfb;; *) exit;; esac\n\
                 echo '#!/bin/bash' > {r}/bin/$made; chmod 755 {r}/bin/$made"
            ),
        );
        stub(
            "ip",
            "echo '1.1.1.1 via 198.51.100.1 dev eth0 src 198.51.100.9 uid 0'".into(),
        );
        stub(
            "install",
            "a=(); while [ $# -gt 0 ]; do case $1 in -o|-g) shift 2;; *) a+=(\"$1\"); shift;; esac; done\nexec /usr/bin/install \"${a[@]}\"".into(),
        );
        stub(
            "curl",
            format!(
                "echo curl >> {r}/log; while [ \"$1\" != --output ]; do shift; done; cp {r}/release \"$2\""
            ),
        );
        stub(
            "systemctl",
            format!(
                "case $1 in restart) echo restart >> {r}/log; touch {r}/active;; is-active) test -e {r}/active;; esac"
            ),
        );
        Self { root }
    }

    fn run(&self, script: &str) -> Output {
        self.run_with(script, &[])
    }

    fn run_with(&self, script: &str, env: &[(&str, &str)]) -> Output {
        let r = self.root.display().to_string();
        let script = script
            .replace("/etc/", &format!("{r}/etc/"))
            .replace("/usr/local/bin/", &format!("{r}/usr/local/bin/"))
            .replace("/run/", &format!("{r}/run/"))
            .replace("/sys/fs/cgroup/", &format!("{r}/cg/"));
        let mut child = Command::new("bash")
            .arg("-s")
            .env("PATH", format!("{r}/bin"))
            .env_remove("VANTA_CHROME_BIN")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(script.as_bytes()).unwrap();
        drop(stdin);
        child.wait_with_output().unwrap()
    }

    fn take_log(&self) -> String {
        let path = self.root.join("log");
        let log = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(path);
        log.replace('\n', " ").trim().to_owned()
    }
}

#[test]
fn script_installs_once_and_is_idempotent() {
    let sandbox = Sandbox::new("idempotent");
    let sum = Command::new("sha256sum")
        .arg(sandbox.root.join("release"))
        .output()
        .unwrap();
    let mut config = config();
    config.binary_sha256 = String::from_utf8(sum.stdout).unwrap()[..64].to_owned();
    let script = generate_vps_init_script(&config).unwrap();
    assert!(script.contains("\nset -euo pipefail\n"));

    let run = |script: &str, expect: &str| {
        let out = sandbox.run(script);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(sandbox.take_log(), expect);
    };
    run(&script, "useradd curl restart");
    let tls = sandbox.root.join("etc/vanta/tls");
    let key = fs::read_to_string(tls.join("node.key")).unwrap();
    assert_eq!(key.trim(), config.identity.key_pem().trim());
    let mode = fs::metadata(tls.join("node.key"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o640);
    let unit =
        fs::read_to_string(sandbox.root.join("etc/systemd/system/vanta-node.service")).unwrap();
    assert!(unit.contains("--name eu-1 --zone eu-central"));

    run(&script, "");

    config.zone = "us-east".into();
    run(&generate_vps_init_script(&config).unwrap(), "restart");

    config.binary_sha256 = "0".repeat(64);
    let out = sandbox.run(&generate_vps_init_script(&config).unwrap());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("checksum mismatch"));
    assert_eq!(sandbox.take_log(), "curl");
    let installed = fs::read_to_string(sandbox.root.join("usr/local/bin/vanta-node")).unwrap();
    assert_eq!(installed, "fake vanta-node binary");

    let cut = script.len() * 9 / 10;
    sandbox.run(&script[..cut]);
    assert_eq!(sandbox.take_log(), "");
}

fn options() -> NodeServeOptions {
    NodeServeOptions {
        api_token: Some("api-t0ken$x".into()),
        jwt_secret: Some("jwt-s3cret-0123456789abcdef012345".into()),
        ..NodeServeOptions::default()
    }
}

#[test]
fn nodes_are_reachable_and_their_secrets_stay_out_of_the_unit() {
    let unit = render_systemd_unit(&config(), &options()).unwrap();
    let exec = unit.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
    assert!(exec.contains(" --bind 0.0.0.0:10001 "), "{exec}");
    assert!(
        exec.contains(" --webrtc-public-ip ${VANTA_WEBRTC_PUBLIC_IP} "),
        "{exec}"
    );

    assert!(exec.contains(" --listen-port 7443 "), "{exec}");
    assert!(
        unit.lines()
            .any(|l| l == "EnvironmentFile=/etc/vanta/node.env")
    );
    let script = render_bootstrap_script(&config(), &options()).unwrap();
    for needed in [
        "--bind",
        "EnvironmentFile",
        "VANTA_API_TOKEN",
        "VANTA_JWT_SECRET",
        "--webrtc-public-ip",
    ] {
        assert!(script.contains(needed), "{needed}");
    }
    let debug = format!("{:?}", options());
    for secret in ["api-t0ken", "jwt-s3cret"] {
        assert!(!unit.contains(secret) && !debug.contains(secret));
    }
}

#[test]
fn unusable_serve_options_are_rejected() {
    let refuse = |change: fn(&mut NodeServeOptions)| {
        let mut options = options();
        change(&mut options);
        let error = render_bootstrap_script(&config(), &options).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
    };
    refuse(|o| o.http_bind = "127.0.0.1:10001".parse().unwrap());
    refuse(|o| o.http_bind = "0.0.0.0:80".parse().unwrap());
    refuse(|o| o.webrtc_public_ip = Some("0.0.0.0".parse().unwrap()));
    refuse(|o| o.api_token = Some(String::new()));
    refuse(|o| o.jwt_secret = Some("short".into()));
    for bad in ["\"", "'", "\\", "\n", " ", "`", "é"] {
        let mut options = options();
        options.api_token = Some(format!("token{bad}"));
        assert!(
            render_bootstrap_script(&config(), &options).is_err(),
            "{bad}"
        );
    }
}

fn env_file(sandbox: &Sandbox) -> String {
    let path = sandbox.root.join("etc/vanta/node.env");
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    fs::read_to_string(path).unwrap()
}

#[test]
fn the_script_writes_the_environment_file() {
    let sandbox = Sandbox::new("env");
    let sum = Command::new("sha256sum")
        .arg(sandbox.root.join("release"))
        .output()
        .unwrap();
    let mut config = config();
    config.binary_sha256 = String::from_utf8(sum.stdout).unwrap()[..64].to_owned();
    let run = |config: &VpsInitConfig, options: &NodeServeOptions| {
        let out = sandbox.run(&render_bootstrap_script(config, options).unwrap());
        assert!(out.status.success(), "{out:?}");
        env_file(&sandbox)
    };
    assert_eq!(
        run(&config, &options()),
        "VANTA_API_TOKEN=\"api-t0ken$x\"\n\
         VANTA_JWT_SECRET=\"jwt-s3cret-0123456789abcdef012345\"\n\
         VANTA_WEBRTC_PUBLIC_IP=\"203.0.113.7\"\n"
    );

    fs::remove_file(sandbox.root.join("etc/vanta/node.env")).unwrap();
    config.ssh_target = "root@vps.example.com".into();
    let made = run(&config, &NodeServeOptions::default());
    assert!(
        made.contains("VANTA_WEBRTC_PUBLIC_IP=\"198.51.100.9\""),
        "{made}"
    );
    for name in ["VANTA_API_TOKEN", "VANTA_JWT_SECRET"] {
        let line = made.lines().find(|l| l.starts_with(name)).unwrap();
        assert_eq!(line.len(), name.len() + "=\"\"".len() + 64, "{line}");
    }
    sandbox.take_log();
    assert_eq!(run(&config, &NodeServeOptions::default()), made);
    assert_eq!(sandbox.take_log(), "", "nothing changed, so no restart");
}

fn sandboxed_config(sandbox: &Sandbox) -> VpsInitConfig {
    let sum = Command::new("sha256sum")
        .arg(sandbox.root.join("release"))
        .output()
        .unwrap();
    let mut config = config();
    config.binary_sha256 = String::from_utf8(sum.stdout).unwrap()[..64].to_owned();
    config
}

fn sandboxed_script(sandbox: &Sandbox, options: &NodeServeOptions) -> String {
    render_bootstrap_script(&sandboxed_config(sandbox), options).unwrap()
}

fn headful() -> NodeServeOptions {
    NodeServeOptions {
        headful: true,
        ..options()
    }
}

#[test]
fn only_headful_units_ask_for_a_display() {
    let exec = |options: &NodeServeOptions| {
        let unit = render_systemd_unit(&config(), options).unwrap();
        let exec = unit.lines().find(|l| l.starts_with("ExecStart="));
        exec.unwrap().to_owned()
    };
    assert!(!NodeServeOptions::default().headful);
    let headless = exec(&options());
    assert!(!headless.contains("--headful") && !headless.contains("--display"));
    let headful = exec(&headful());
    assert!(headful.contains(" --headful --display :1 "), "{headful}");
    assert_eq!(headful.replace(" --headful --display :1", ""), headless);
}

#[test]
fn a_missing_browser_and_display_server_are_installed_once() {
    let sandbox = Sandbox::new("install");
    fs::remove_file(sandbox.root.join("bin/google-chrome-stable")).unwrap();
    fs::write(
        sandbox.root.join("etc/os-release"),
        "NAME=\"Linux Mint\"\nID=linuxmint\nID_LIKE=\"ubuntu debian\"\n",
    )
    .unwrap();
    let config = sandboxed_config(&sandbox);
    let run = |options: &NodeServeOptions, expect: &str| {
        let out = sandbox.run(&render_bootstrap_script(&config, options).unwrap());
        assert!(out.status.success(), "{out:?}");
        assert_eq!(sandbox.take_log(), expect);
    };
    run(
        &options(),
        "curl apt-get update apt-get chrome.deb useradd curl restart",
    );
    run(&options(), "");
    run(&headful(), "apt-get update apt-get xvfb restart");
    run(&headful(), "");
}

#[test]
fn a_snap_is_no_browser_for_the_service() {
    let sandbox = Sandbox::new("snap");
    let bin = sandbox.root.join("bin");
    fs::rename(bin.join("google-chrome-stable"), bin.join("chromium")).unwrap();
    fs::write(sandbox.root.join("etc/os-release"), "ID=ubuntu\n").unwrap();
    let script = sandboxed_script(&sandbox, &options());
    assert!(sandbox.run(&script).status.success());
    assert_eq!(sandbox.take_log(), "useradd curl restart");

    fs::remove_file(bin.join("chromium")).unwrap();
    write_exec(
        &bin.join("chromium-browser"),
        "exec /snap/bin/chromium \"$@\"",
    );
    assert!(sandbox.run(&script).status.success());
    assert_eq!(
        sandbox.take_log(),
        "curl apt-get update apt-get chrome.deb restart"
    );
}

#[test]
fn what_cannot_be_installed_is_named_before_anything_changes() {
    let refusal = |name: &str, os: &str, arch: &str, options: &NodeServeOptions, gone: &str| {
        let sandbox = Sandbox::new(name);
        fs::write(sandbox.root.join("etc/os-release"), os).unwrap();
        write_exec(&sandbox.root.join("bin/dpkg"), &format!("echo {arch}"));
        let _ = fs::remove_file(sandbox.root.join("bin").join(gone));
        let out = sandbox.run(&sandboxed_script(&sandbox, options));
        assert!(!out.status.success());
        assert_eq!(sandbox.take_log(), "");
        String::from_utf8(out.stderr).unwrap()
    };
    let chrome = "google-chrome-stable";
    let fedora = refusal("fedora", "ID=fedora\n", "amd64", &options(), chrome);
    assert!(fedora.contains("Debian and Ubuntu") && fedora.contains("VANTA_CHROME_BIN"));
    let arm = refusal("arm", "ID=ubuntu\n", "arm64", &options(), chrome);
    assert!(arm.contains("architecture") && arm.contains("VANTA_CHROME_BIN"));
    let display = refusal("no-x", "ID=arch\n", "amd64", &headful(), "Xvfb");
    assert!(display.contains("Xvfb"), "{display}");
}

#[test]
fn a_named_browser_is_used_and_remembered() {
    let sandbox = Sandbox::new("named");
    fs::remove_file(sandbox.root.join("bin/google-chrome-stable")).unwrap();
    let browser = sandbox.root.join("my-chrome");
    let named = browser.to_str().unwrap();
    let script = sandboxed_script(&sandbox, &options());

    for bad in [named, "relative", "/a b", "/a\"b", "/home/me/chrome"] {
        let out = sandbox.run_with(&script, &[("VANTA_CHROME_BIN", bad)]);
        assert!(!out.status.success(), "{bad}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("VANTA_CHROME_BIN"));
    }
    assert_eq!(sandbox.take_log(), "");

    write_exec(&browser, "");
    let out = sandbox.run_with(&script, &[("VANTA_CHROME_BIN", named)]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(sandbox.take_log(), "useradd curl restart");
    let line = format!("VANTA_CHROME_BIN=\"{named}\"\n");
    assert!(env_file(&sandbox).ends_with(&line));

    assert!(sandbox.run(&script).status.success());
    assert_eq!(sandbox.take_log(), "");
    assert!(env_file(&sandbox).ends_with(&line));
}
