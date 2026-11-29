//! Opt-in MCP provisioning of a separate, host-managed demo ledger.

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::{
    ErrorData,
    model::{CallToolRequestParams, CallToolResult, Tool, ToolAnnotations},
};
use secrecy::SecretString;
use serde_json::{Map, Value, json};

use super::{HostTool, HostToolEffect, HostToolHandler, catalog, tool_error};
use crate::{
    capability::Capability,
    commands::init::create_demo_ledger_from_profile,
    db::Actor,
    demo::{DemoAnchor, DemoProfile},
    error::CliError,
    identity::VerifiedAgent,
    request::CalendarDateArg,
};

/// An opt-in host tool that creates synthetic books in one fresh local file.
///
/// Only the trusted host supplies the destination and optional encryption key.
/// The MCP client submits the same typed profile as the CLI. The host can
/// register the generated ledger as a separate target after creation.
pub struct DemoLedgerTool {
    path: PathBuf,
    passphrase: Option<SecretString>,
}

impl DemoLedgerTool {
    /// Name to use when composing this tool with other application host tools.
    pub const NAME: &str = "demo_ledger_create";

    /// Configure the host-controlled destination and its optional passphrase.
    #[must_use]
    pub fn new(path: PathBuf, passphrase: Option<SecretString>) -> Self {
        Self { path, passphrase }
    }
}

impl HostToolHandler for DemoLedgerTool {
    fn tools(&self) -> Vec<HostTool> {
        vec![HostTool {
            tool: Tool::new(
                Self::NAME,
                "Create a fresh verified demo ledger with fictional books shaped by the interview choices.",
                Arc::new(input_schema()),
            )
            .with_annotations(
                ToolAnnotations::new().read_only(false).destructive(false).open_world(false),
            ),
            capability: Capability::Admin,
            effect: HostToolEffect::Mutation,
        }]
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        identity: VerifiedAgent,
    ) -> Result<CallToolResult, ErrorData> {
        if request.name != Self::NAME {
            return Err(ErrorData::invalid_params("unknown demo tool", None));
        }
        let mut arguments = request.arguments.unwrap_or_default();
        // The tool call is the boundary that reads the clock for the generator.
        let anchor = match arguments
            .remove(AS_OF)
            .as_ref()
            .map(anchor_date)
            .transpose()
        {
            Ok(date) => date.map_or_else(DemoAnchor::today, DemoAnchor::new),
            Err(error) => return Ok(tool_error(&error)),
        };
        let profile = match DemoProfile::try_from(arguments) {
            Ok(profile) => profile,
            Err(error) => return Ok(tool_error(&error)),
        };
        let actor = match identity.uri().parse() {
            // The host grant is verified against the startup ledger. Record
            // that caller's label without transferring authority to a new root.
            Ok(label) => Actor::new(label),
            Err(error) => return Ok(tool_error(&CliError::from(error))),
        };
        let path = self.path.clone();
        let passphrase = self.passphrase.clone();
        let result = tokio::task::spawn_blocking(move || {
            create_demo_ledger_from_profile(&path, passphrase.as_ref(), &actor, &profile, anchor)?;
            Ok(CallToolResult::structured(json!({
                "summary": "Created verified synthetic demo books.",
                "is_demo": true,
                "books": profile.books().len(),
                "as_of": anchor.date(),
            })))
        })
        .await;
        Ok(match result {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => tool_error(&error),
            Err(_) => tool_error(&CliError::General("demo creation did not complete".into())),
        })
    }
}

/// Optional last date of the books; the profile itself never contains a date.
const AS_OF: &str = "as_of";

/// The profile fields plus the optional `as_of` date.
fn input_schema() -> Map<String, Value> {
    let mut schema = catalog::input_schema::<DemoProfile>(DemoLedgerTool::NAME);
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert(
            AS_OF.into(),
            json!({
                "type": "string",
                "format": "date",
                "description": "Last date of the books (YYYY-MM-DD, default: today). Activity covers that month and the two before it; nothing is dated later."
            }),
        );
    }
    schema
}

fn anchor_date(value: &Value) -> Result<chrono::NaiveDate, CliError> {
    let text = value
        .as_str()
        .ok_or_else(|| CliError::Validation("as_of must be a YYYY-MM-DD date".into()))?;
    Ok(text.parse::<CalendarDateArg>()?.into())
}
