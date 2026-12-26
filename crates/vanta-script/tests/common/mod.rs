use serde_json::{Value, json};
use vanta_proto::{CommandResponse, ErrorCode, VantaError};
use vanta_script::ScriptExecutor;

#[derive(Default)]
pub struct Recorder {
    pub calls: Vec<(String, Value)>,
}

impl ScriptExecutor for Recorder {
    fn execute(&mut self, command: &str, args_json: &str) -> CommandResponse {
        let args: Value = serde_json::from_str(args_json).unwrap();
        self.calls.push((command.to_owned(), args.clone()));
        let output = match command {
            "open" => json!({ "url": args["url"], "status": 200 }),
            "get" => json!("Example {{vars.secret}}"),
            "eval" => json!([1, null, { "empty": [], "none": null }]),
            "read" => return CommandResponse::ok("not json", 0),
            "click" if args["target"] == "#missing" => {
                return CommandResponse::err(VantaError::new(ErrorCode::NotFound, "no element"), 0);
            }
            _ => json!({ "echo": args }),
        };
        CommandResponse::ok(output.to_string(), 0)
    }
}
