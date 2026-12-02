//! `load_tools`: add an on-demand tool pack to the conversation (see [`crate::packs`]).

use std::sync::Arc;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{Tool, ToolContext, str_field};
use crate::error::AgentError;
use crate::packs::{self, Loaded, PackSet};

/// Adds a pack's tools to the tool list for the rest of the session.
pub struct LoadTools {
    packs: Arc<PackSet>,
}

impl LoadTools {
    /// A tool loading from `packs`.
    pub fn new(packs: Arc<PackSet>) -> Self {
        Self { packs }
    }
}

/// "Pack `apps` (reminders, calendar), ..." for the spec. Built from the config only (never from
/// what is loaded), so the spec never changes during a session and the cached prefix holds.
fn pack_list(packs: &PackSet) -> String {
    packs
        .on_demand_names()
        .into_iter()
        .map(|n| format!("{n} ({})", packs::blurb(n)))
        .collect::<Vec<_>>()
        .join("; ")
}

#[async_trait]
impl Tool for LoadTools {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "load_tools".into(),
            description: format!(
                "Add a group of tools for the rest of this conversation. Call it when the user \
                 needs something only such a tool does, then use the tools in your next step. \
                 Packs: {}.",
                pack_list(&self.packs)
            ),
            input_schema: json!({
                "type": "object",
                "properties": {"pack": {"type": "string"}},
                "required": ["pack"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let pack = str_field(&input, "pack")?;
        let names = |specs: &[ToolSpec]| {
            specs
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self.packs.load(pack) {
            Loaded::Already(specs) => Ok(format!(
                "The {} tools are already loaded: {}.",
                pack.trim().to_lowercase(),
                names(&specs)
            )),
            Loaded::Now(specs) => {
                let key = pack.trim().to_lowercase();
                let guidance = crate::prompt::pack_guidance(&key, &specs);
                Ok(format!(
                    "Loaded the {key} tools: {}. Use them now.\n{guidance}",
                    names(&specs)
                )
                .trim_end()
                .to_owned())
            }
            Loaded::Always => Ok(format!("The {pack} tools are already available.")),
            Loaded::Off => Err(AgentError::tool(format!(
                "the {pack} tools are switched off in the settings; tell the user you cannot \
                 do that"
            ))),
            Loaded::Unavailable => Err(AgentError::tool(format!(
                "there are no {pack} tools on this computer; tell the user you cannot do that"
            ))),
            Loaded::Unknown => Err(AgentError::tool(format!(
                "unknown pack `{pack}`; available: {}",
                self.packs.on_demand_names().join(", ")
            ))),
        }
    }
}
