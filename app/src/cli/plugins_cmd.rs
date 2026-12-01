//! `emily plugins`: which plugins this build has, which are enabled, and the tools they add.

use anyhow::Result;
use emily_plugin::CardSink;

use super::Ctx;
use crate::plugins;

/// Print the plugins.
pub fn run(ctx: &Ctx) -> Result<()> {
    let cfg = ctx.load_config()?;
    let compiled = plugins::compiled(&cfg);
    if compiled.is_empty() {
        println!("No plugins are compiled into this build.");
        return Ok(());
    }
    for (id, enabled) in compiled {
        println!("{id}: {}", if enabled { "enabled" } else { "disabled" });
    }
    let set = plugins::build(&cfg, CardSink::none())?;
    let tools: Vec<String> = set.tools().iter().map(|tool| tool.spec().name).collect();
    if !tools.is_empty() {
        println!("Tools: {}", tools.join(", "));
    }
    Ok(())
}
