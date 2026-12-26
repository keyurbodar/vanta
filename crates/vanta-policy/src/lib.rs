#![forbid(unsafe_code)]

pub mod egress;
mod host;
mod json;
pub mod policy;

pub use egress::{
    AddressClass, EgressConfig, EgressPolicy, EgressTarget, NetworkEgressPolicy, classify_ip,
};
pub use policy::{
    ActionPolicy, ActionPolicyConfig, ConfirmationGate, Decision, DefaultAction, DomainPolicy,
    READ_ONLY_COMMANDS, ToolAllowlist, ToolSurface, ViewerAccess, ViewerEffect, ViewerInput,
    ViewerMessage, enforce_command_allowed, enforce_input_allowed, wrap_page_content,
};
