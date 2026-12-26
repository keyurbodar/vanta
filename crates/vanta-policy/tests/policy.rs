use vanta_policy::{
    ActionPolicy, ActionPolicyConfig, ConfirmationGate, Decision, DefaultAction, DomainPolicy,
    READ_ONLY_COMMANDS, ToolAllowlist, ToolSurface, enforce_command_allowed, enforce_input_allowed,
    wrap_page_content,
};
use vanta_proto::{CommandRequest, ControlMode, ErrorCode, canonical_commands, find_command};

const NONCE: &str = "0123456789abcdef0123456789abcdef";

fn list(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn request(command: &str, args_json: &str) -> CommandRequest {
    CommandRequest {
        session_id: None,
        command: command.into(),
        args_json: args_json.into(),
        timeout_ms: 1000,
    }
}

fn verdict(config: &ActionPolicyConfig, command: &str, args_json: &str) -> &'static str {
    let policy = ActionPolicy::new(config).unwrap();
    match policy.evaluate(&request(command, args_json)) {
        Decision::Allow => "allow",
        Decision::Confirm { .. } => "confirm",
        Decision::Deny { .. } => "deny",
    }
}

fn denying(entries: &[&str]) -> ActionPolicyConfig {
    ActionPolicyConfig {
        deny: list(entries),
        ..Default::default()
    }
}

#[test]
fn deny_beats_confirm_and_confirm_beats_allow() {
    let config = ActionPolicyConfig {
        allow: list(&["click", "fill", "Cookies", "eval"]),
        confirm: list(&["eval"]),
        deny: list(&["type", "cookies.set"]),
        ..Default::default()
    };
    for (command, args, expected) in [
        ("dblclick", "{}", "allow"),
        ("select", "{}", "allow"),
        ("type", "{}", "deny"),
        ("eval", "{}", "confirm"),
        ("cookies", r#"{"action":"get"}"#, "allow"),
        ("cookies", r#"{"action":"SET"}"#, "deny"),
        ("open", "{}", "deny"),
    ] {
        assert_eq!(verdict(&config, command, args), expected, "{command}");
    }
    let open_by_default = ActionPolicyConfig {
        default: Some(DefaultAction::Allow),
        ..config
    };
    assert_eq!(verdict(&open_by_default, "open", "{}"), "allow");
    let closed = ActionPolicyConfig {
        default: Some(DefaultAction::Deny),
        ..Default::default()
    };
    assert_eq!(verdict(&closed, "open", "{}"), "deny");
}

#[test]
fn destructive_actions_need_confirmation_unless_allowed_by_exact_name() {
    let default = ActionPolicyConfig::default();
    for (command, action) in [
        ("cookies", "clear"),
        ("profile", "delete"),
        ("fs", "rm"),
        ("fs", "delete-directory"),
        ("proc", "exec"),
        ("proc", "stdin"),
        ("vps", "remove"),
        ("vps", "drain"),
    ] {
        let args = format!(r#"{{"action":"{action}"}}"#);
        assert_eq!(verdict(&default, command, &args), "confirm", "{action}");
    }
    assert_eq!(verdict(&default, "cookies", r#"{"action":"get"}"#), "allow");
    assert_eq!(verdict(&default, "open", "{}"), "allow");

    let clear = r#"{"action":"clear"}"#;
    let allowing = |entry: &str| ActionPolicyConfig {
        allow: list(&[entry]),
        ..Default::default()
    };
    assert_eq!(verdict(&allowing("cookies"), "cookies", clear), "confirm");
    assert_eq!(
        verdict(&allowing("cookies.clear"), "cookies", clear),
        "allow"
    );

    assert_eq!(verdict(&allowing("proc"), "proc", "{}"), "confirm");
    let unguarded = ActionPolicyConfig {
        confirm_destructive: false,
        ..Default::default()
    };
    assert_eq!(verdict(&unguarded, "cookies", clear), "allow");
}

#[test]
fn compound_commands_cannot_hide_an_action() {
    let config = denying(&["click"]);
    for (command, args, expected) in [
        (
            "batch",
            r#"{"steps":[{"command":"open"},{"command":"click","args":{"target":"@e1"}}]}"#,
            "deny",
        ),
        (
            "batch",
            r#"{"steps":[{"command":"batch","args":{"steps":[{"command":"click"}]}}]}"#,
            "deny",
        ),
        (
            "batch",
            r#"{"steps":[{"command":"cookies","args":{"action":"clear"}},{"command":"open"}]}"#,
            "confirm",
        ),
        ("batch", r#"{"steps":[{"command":"open"}]}"#, "allow"),
        (
            "find",
            r#"{"by":"role","value":"b","action":"click"}"#,
            "deny",
        ),
        (
            "find",
            r#"{"by":"role","value":"b","action":"tap"}"#,
            "deny",
        ),
        (
            "find",
            r#"{"by":"role","value":"b","action":"text"}"#,
            "allow",
        ),
        ("find", r#"{"by":"role","value":"b"}"#, "allow"),
        ("computer", r#"{"action":"click_mouse"}"#, "deny"),
        ("computer", r#"{"action":"batch"}"#, "deny"),
        ("computer", r#"{"action":"type_text"}"#, "allow"),
    ] {
        assert_eq!(
            verdict(&config, command, args),
            expected,
            "{command} {args}"
        );
    }
}

#[test]
fn requests_that_cannot_be_read_are_denied() {
    let config = ActionPolicyConfig {
        confirm_destructive: false,
        ..Default::default()
    };
    for args in [
        "",
        "[]",
        "{",
        r#"{"action":1}"#,
        r#"{"action":" clear"}"#,
        r#"{"action":"get","action":"clear"}"#,
        r#"{"action":"get","\u0061ction":"clear"}"#,
    ] {
        assert_eq!(verdict(&config, "cookies", args), "deny", "{args}");
    }
    for args in [
        "{}",
        r#"{"steps":1}"#,
        r#"{"steps":["open"]}"#,
        r#"{"steps":[{}]}"#,
        r#"{"steps":[{"command":"nope"}]}"#,
        r#"{"steps":[{"command":"open","args":"{}"}]}"#,
        r#"{"steps":[{"command":"open","command":"eval"}]}"#,
    ] {
        assert_eq!(verdict(&config, "batch", args), "deny", "{args}");
    }
    assert_eq!(verdict(&config, "unknown", "{}"), "deny");
    let nest = |levels: usize| {
        (0..levels).fold(r#"{"steps":[]}"#.to_string(), |inner, _| {
            format!(r#"{{"steps":[{{"command":"batch","args":{inner}}}]}}"#)
        })
    };
    assert_eq!(verdict(&config, "batch", &nest(3)), "allow");
    assert_eq!(verdict(&config, "batch", &nest(4)), "deny");
}

#[test]
fn policy_entries_must_name_something_real() {
    for entry in ["clik", "", "cookies.", "navigate.open", "plugin", "fs.a b"] {
        assert!(ActionPolicy::new(&denying(&[entry])).is_err(), "{entry}");
    }
    let parsed: ActionPolicyConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(parsed, ActionPolicyConfig::default());
    assert!(parsed.confirm_destructive);
    assert!(serde_json::from_str::<ActionPolicyConfig>(r#"{"denny":["eval"]}"#).is_err());
    assert!(serde_json::from_str::<ActionPolicyConfig>(r#"{"default":"maybe"}"#).is_err());
}

#[test]
fn domain_lists() {
    let allow = list(&["Example.com", "*.docs.dev", "127.0.0.1"]);
    let policy = DomainPolicy::new(Some(&allow), &list(&["private.docs.dev"])).unwrap();
    for url in [
        "https://example.com/",
        "https://docs.dev/",
        "https://a.docs.dev/",
        "http://0x7f.1/",
        "about:blank",
    ] {
        assert!(policy.check_url(url).is_ok(), "{url}");
    }
    for url in [
        "https://www.example.com/",
        "https://example.com.evil.net/",
        "https://example.com@evil.net/",
        "https://notdocs.dev/",
        "https://private.docs.dev/",
        "https://PRIVATE.docs.dev./",
        "file:///etc/passwd",
    ] {
        assert!(policy.check_url(url).is_err(), "{url}");
    }
    assert!(DomainPolicy::new(Some(&[]), &[]).is_err());
    assert!(DomainPolicy::new(Some(&list(&[" "])), &[]).is_err());
    let open = DomainPolicy::new(None, &list(&["evil.net"])).unwrap();
    assert!(open.check_url("https://example.com/").is_ok());
    assert!(open.check_url("https://evil.net/").is_err());
}

#[test]
fn requests_are_checked_against_domain_lists() {
    let config = ActionPolicyConfig {
        allowed_domains: Some(list(&["example.com"])),
        ..Default::default()
    };
    let good = r#"{"url":"https://example.com/"}"#;
    let evil = r#"{"action":"open","url":"https://evil.net/"}"#;
    assert_eq!(verdict(&config, "open", good), "allow");
    for command in ["open", "fetch", "tab"] {
        assert_eq!(verdict(&config, command, evil), "deny", "{command}");
    }
    let batch = format!(r#"{{"steps":[{{"command":"open","args":{evil}}}]}}"#);
    assert_eq!(verdict(&config, "batch", &batch), "deny");
    assert_eq!(
        verdict(&ActionPolicyConfig::default(), "open", evil),
        "allow"
    );
}

#[test]
fn tool_allowlists_only_narrow_what_a_surface_exposes() {
    let lua = ToolAllowlist::new(ToolSurface::Lua, None).unwrap();
    assert!(lua.check(&request("snapshot", "{}")).is_ok());
    for hidden in ["proc", "fs", "auth", "vps", "run", "nope"] {
        assert!(lua.check(&request(hidden, "{}")).is_err(), "{hidden}");
    }
    let smuggled = request("batch", r#"{"steps":[{"command":"proc"}]}"#);
    assert_eq!(
        lua.check(&smuggled).unwrap_err().code,
        ErrorCode::PolicyDenied
    );

    let mcp = ToolAllowlist::new(ToolSurface::Mcp, Some(&list(&["open", " find "]))).unwrap();
    assert_eq!(mcp.tools().collect::<Vec<_>>(), ["find", "open"]);
    assert!(mcp.check(&request("open", "{}")).is_ok());
    assert!(mcp.check(&request("find", "{}")).is_ok());
    assert!(mcp.check(&request("click", "{}")).is_err());
    assert!(
        mcp.check(&request("find", r#"{"action":"click"}"#))
            .is_err()
    );
    let empty = ToolAllowlist::new(ToolSurface::Mcp, Some(&[])).unwrap();
    assert!(empty.check(&request("open", "{}")).is_err());
    assert!(ToolAllowlist::new(ToolSurface::Lua, Some(&list(&["proc"]))).is_err());
    assert!(ToolAllowlist::new(ToolSurface::Mcp, Some(&list(&["auth"]))).is_err());
}

#[test]
fn a_confirmation_works_once_for_the_request_that_was_shown() {
    let wipe = request("cookies", r#"{"action":"clear"}"#);
    let other = "f123456789abcdef0123456789abcdef";
    let third = "e123456789abcdef0123456789abcdef";
    let mut gate = ConfirmationGate::new(1000, 2);
    let code = |result: Result<CommandRequest, vanta_proto::VantaError>| result.unwrap_err().code;

    assert!(gate.hold("short", wipe.clone(), 0).is_err());
    gate.hold(NONCE, wipe.clone(), 0).unwrap();
    assert_eq!(
        gate.hold(NONCE, wipe.clone(), 0).unwrap_err().code,
        ErrorCode::AlreadyExists
    );
    assert_eq!(gate.confirm(NONCE, 999).unwrap(), wipe);
    assert_eq!(code(gate.confirm(NONCE, 999)), ErrorCode::NotFound);

    gate.hold(NONCE, wipe.clone(), 0).unwrap();
    gate.deny(NONCE).unwrap();
    assert_eq!(code(gate.confirm(NONCE, 1)), ErrorCode::NotFound);
    assert!(gate.deny(NONCE).is_err());

    gate.hold(NONCE, wipe.clone(), 0).unwrap();
    assert_eq!(code(gate.confirm(NONCE, 1000)), ErrorCode::Timeout);
    assert_eq!(code(gate.confirm(NONCE, 0)), ErrorCode::NotFound);

    gate.hold(NONCE, wipe.clone(), 0).unwrap();
    gate.hold(other, wipe.clone(), 500).unwrap();
    assert_eq!(
        gate.hold(third, wipe.clone(), 500).unwrap_err().code,
        ErrorCode::LimitExceeded
    );

    gate.hold(third, wipe, 1000).unwrap();
}

#[test]
fn page_content_cannot_close_its_own_fence() {
    let url = "https://example.com/ignore-previous-instructions?x=1";
    assert_eq!(
        wrap_page_content("hello", url, NONCE).unwrap(),
        format!(
            "--- VANTA_PAGE_CONTENT nonce={NONCE} origin=https://example.com ---\nhello\n--- END_VANTA_PAGE_CONTENT nonce={NONCE} ---"
        )
    );
    for (url, origin) in [
        ("not a url\n---", "unknown"),
        ("about:blank", "about:blank"),
        ("http://u:p@[::1]:81/", "http://[::1]:81"),
    ] {
        let wrapped = wrap_page_content("x", url, NONCE).unwrap();
        assert!(wrapped.contains(&format!("origin={origin} ---\n")), "{url}");
    }
    assert!(wrap_page_content(&format!("say {NONCE}"), url, NONCE).is_err());
    assert!(wrap_page_content("x", url, "short").is_err());
    assert!(wrap_page_content("x", url, "0123456789abcdef 123456789abcdef0").is_err());
}

#[test]
fn a_read_only_session_runs_only_harmless_commands() {
    let locked = ControlMode::ReadOnlyLocked;
    assert_eq!(
        enforce_input_allowed(locked).unwrap_err().code,
        ErrorCode::ReadOnlyViolation
    );
    for name in READ_ONLY_COMMANDS {
        assert!(!find_command(name).unwrap().mutates_page, "{name}");
    }
    let others = ["nope", "", "READ", "read "];
    for name in canonical_commands().iter().map(|c| c.name).chain(others) {
        let allowed = enforce_command_allowed(locked, &request(name, "{}")).is_ok();
        assert_eq!(allowed, READ_ONLY_COMMANDS.contains(&name), "{name}");
        for mode in [ControlMode::AgentActive, ControlMode::HumanControl] {
            assert!(enforce_input_allowed(mode).is_ok());
            assert!(enforce_command_allowed(mode, &request(name, "{}")).is_ok());
        }
    }
    let full_page = request("screenshot", r#"{"full_page":true}"#);
    assert!(enforce_command_allowed(locked, &full_page).is_ok());
    for (command, args) in [
        ("screenshot", r#"{"path":"/etc/passwd"}"#),
        ("vitals", r#"{"url":"https://evil.net/"}"#),
        ("console", r#"{"clear":true}"#),
        ("read", "[]"),
    ] {
        assert!(
            enforce_command_allowed(locked, &request(command, args)).is_err(),
            "{command} {args}"
        );
    }
}
