use crate::ControlPlane;
use crate::control::validate_name;
use crate::dispatch::{action_and_args, require_string, take_string, unknown_action};
use crate::error::{invalid, not_found};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vanta_proto::{CommandRequest, ErrorCode, VantaError};
use vanta_telemetry::{Category, Event};

const VAULT_PREFIX: &str = "auth:";
const REDACTED: &str = "[redacted]";

#[derive(Serialize, Deserialize)]
struct Credential {
    url: Option<String>,
    username: Option<String>,
    password: String,
}

impl Credential {
    fn to_json(&self, name: &str, password: &str) -> Value {
        json!({
            "name": name,
            "url": self.url,
            "username": self.username,
            "password": password,
        })
    }
}

fn vault_entry(name: &str) -> Result<String, VantaError> {
    validate_name("credential name", name)?;
    Ok(format!("{VAULT_PREFIX}{name}"))
}

impl ControlPlane {
    pub(crate) fn auth_command(&self, request: &CommandRequest) -> Result<Value, VantaError> {
        let (action, mut args) = action_and_args(request)?;
        if action == "list" {
            return self.list_credentials();
        }
        let name = require_string(&mut args, "name")?;
        let entry = vault_entry(&name)?;
        let result = match action.as_str() {
            "save" => {
                let credential = Credential {
                    url: take_string(&mut args, "url")?,
                    username: take_string(&mut args, "username")?,
                    password: require_string(&mut args, "password")?,
                };
                if let Some(unknown) = args.keys().next() {
                    return Err(invalid(format!("unknown argument '{unknown}'")));
                }
                let secret = serde_json::to_vec(&credential).map_err(|_| {
                    VantaError::new(ErrorCode::Internal, "cannot encode the credential")
                })?;
                self.store
                    .put_vault_secret(&entry, &secret, &self.config.vault_key)?;
                credential.to_json(&name, REDACTED)
            }
            "get" => {
                let credential = self.credential(&name, &entry)?;
                credential.to_json(&name, &credential.password)
            }
            "delete" => {
                if !self.store.delete_vault_secret(&entry)? {
                    return Err(not_found("credential", &name));
                }
                json!({ "deleted": name })
            }
            _ => return Err(unknown_action("auth", "save, get, list, delete")),
        };
        self.telemetry.publish(Event::new(
            Category::System,
            format!("auth.{action}"),
            json!({ "name": name }),
        ));
        Ok(result)
    }

    fn list_credentials(&self) -> Result<Value, VantaError> {
        let mut credentials = Vec::new();
        for entry in self.store.list_vault_names()? {
            if let Some(name) = entry.strip_prefix(VAULT_PREFIX) {
                let credential = self.credential(name, &entry)?;
                credentials.push(credential.to_json(name, REDACTED));
            }
        }
        Ok(json!({ "credentials": credentials }))
    }

    fn credential(&self, name: &str, entry: &str) -> Result<Credential, VantaError> {
        let secret = self
            .store
            .get_vault_secret(entry, &self.config.vault_key)
            .map_err(|error| match error.code {
                ErrorCode::NotFound => not_found("credential", name),
                _ => error,
            })?;
        serde_json::from_slice(&secret).map_err(|_| {
            VantaError::new(
                ErrorCode::Internal,
                format!("stored credential '{name}' is unreadable"),
            )
        })
    }
}
