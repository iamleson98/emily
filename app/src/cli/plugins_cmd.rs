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
    for (manifest, enabled) in compiled {
        let state = if enabled { "enabled" } else { "disabled" };
        println!("{} ({}): {state}", manifest.title, manifest.id);
    }
    let built = plugins::build(&cfg, CardSink::none())?;
    for failure in &built.failures {
        println!("Could not start {failure}");
    }
    let set = built.set;
    let tools: Vec<String> = set.tools().iter().map(|tool| tool.spec().name).collect();
    if !tools.is_empty() {
        println!("Tools: {}", tools.join(", "));
    }
    Ok(())
}
