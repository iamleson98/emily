//! The plugins that are compiled into this build. This is the only file that names them.
//!
//! A plugin is a crate that implements [`emily_plugin::Plugin`]. To add one:
//!
//! 1. add the crate as an optional dependency in `app/Cargo.toml` and a feature that turns it on
//!    (`plugin-<id> = ["dep:emily-<id>"]`);
//! 2. add one [`Entry`] to [`registry`], behind `#[cfg(feature = "plugin-<id>")]`: its id,
//!    whether it is on without a `[plugins.<id>]` table, and the function that builds it from a
//!    [`PluginContext`].
//!
//! At start-up [`build`] builds only the plugins whose `[plugins.<id>] enabled` says yes, so a
//! plugin that is not compiled in or not enabled costs nothing: no tools, no prompt text, no
//! memory, no start-up time. The core talks to the result only through [`PluginSet`].

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use emily_core::{Config, paths};
use emily_plugin::{CardSink, Plugin, PluginContext, PluginSet};

/// One compiled-in plugin.
struct Entry {
    /// The plugin's id: its `[plugins.<id>]` table.
    id: &'static str,
    /// Whether it is on when the config has no `enabled` for it.
    enabled_by_default: bool,
    /// Build it. The error is shown with the plugin's name.
    build: fn(PluginContext) -> Result<Arc<dyn Plugin>>,
}

/// Every plugin compiled into this build.
#[allow(unused_mut, clippy::vec_init_then_push)] // Empty until a plugin feature is on.
fn registry() -> Vec<Entry> {
    let mut entries = Vec::new();
    #[cfg(feature = "plugin-japanese")]
    entries.push(Entry {
        id: "japanese",
        enabled_by_default: true,
        build: |context| Ok(Arc::new(emily_japanese::JapanesePlugin::new(context)?)),
    });
    #[cfg(test)]
    entries.push(Entry {
        id: "demo",
        enabled_by_default: false,
        build: tests::build_demo,
    });
    entries
}

/// Whether the config switches the plugin on (`enabled`), else the plugin's own default.
fn is_enabled(cfg: &Config, entry: &Entry) -> bool {
    cfg.plugins
        .get(entry.id)
        .and_then(|table| table.get("enabled"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(entry.enabled_by_default)
}

/// The ids of the compiled-in plugins and whether each is enabled by this config.
pub fn compiled(cfg: &Config) -> Vec<(&'static str, bool)> {
    registry()
        .iter()
        .map(|e| (e.id, is_enabled(cfg, e)))
        .collect()
}

/// Build the enabled plugins. `ui` shows their overlay cards. A table for a plugin that is not
/// compiled in is only warned about: the same config file works with any build.
pub fn build(cfg: &Config, ui: CardSink) -> Result<PluginSet> {
    let wanted = wanted(cfg);
    if wanted.is_empty() {
        return Ok(PluginSet::default());
    }
    build_in(&wanted, cfg, ui, &paths::data_dir()?, &paths::models_dir()?)
}

/// The entries the config switches on (after warning about tables nobody reads).
fn wanted(cfg: &Config) -> Vec<Entry> {
    let entries = registry();
    for id in cfg.plugins.keys() {
        if !entries.iter().any(|e| e.id == id) {
            tracing::warn!(plugin = %id, "config has a [plugins] table for a plugin this build does not have");
        }
    }
    entries.into_iter().filter(|e| is_enabled(cfg, e)).collect()
}

/// Build `wanted`, giving each plugin its own folder under `data_dir/plugins`.
fn build_in(
    wanted: &[Entry],
    cfg: &Config,
    ui: CardSink,
    data_dir: &Path,
    models_dir: &Path,
) -> Result<PluginSet> {
    let mut built = Vec::new();
    for entry in wanted {
        let plugin = context_for(cfg, entry.id, ui.clone(), data_dir, models_dir)
            .and_then(entry.build)
            .with_context(|| format!("plugin `{}`", entry.id))?;
        tracing::info!(plugin = entry.id, "plugin enabled");
        built.push(plugin);
    }
    Ok(PluginSet::new(built))
}

/// What the plugin `id` is built with: its table without `enabled`, and its own data folder.
fn context_for(
    cfg: &Config,
    id: &str,
    ui: CardSink,
    data_dir: &Path,
    models_dir: &Path,
) -> Result<PluginContext> {
    let mut config = cfg
        .plugins
        .get(id)
        .cloned()
        .unwrap_or_else(|| toml::Value::Table(toml::Table::new()));
    if let Some(table) = config.as_table_mut() {
        table.remove("enabled");
    }
    let data_dir = data_dir.join("plugins").join(id);
    paths::ensure_dir(&data_dir)?;
    Ok(PluginContext {
        config,
        data_dir,
        models_dir: models_dir.to_path_buf(),
        ui,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plugin that only checks the settings it is given.
    struct Demo;

    impl Plugin for Demo {
        fn id(&self) -> &'static str {
            "demo"
        }
    }

    pub(super) fn build_demo(context: PluginContext) -> Result<Arc<dyn Plugin>> {
        if let Some(greeting) = context.config.get("greeting") {
            greeting.as_str().context("`greeting` must be text")?;
        }
        assert!(context.data_dir.ends_with("plugins/demo"));
        assert!(context.data_dir.is_dir());
        assert!(context.config.get("enabled").is_none());
        Ok(Arc::new(Demo))
    }

    fn config(toml: &str) -> Config {
        Config::from_toml(toml).expect("config")
    }

    /// Build the enabled plugins of `toml` with their folders under a scratch dir.
    fn build_scratch(toml: &str) -> Result<PluginSet> {
        let cfg = config(toml);
        let dir = tempfile::tempdir().expect("tempdir");
        build_in(
            &wanted(&cfg),
            &cfg,
            CardSink::none(),
            dir.path(),
            dir.path(),
        )
    }

    #[test]
    fn a_plugin_is_off_unless_the_config_turns_it_on() {
        assert_eq!(demo(&config("")), Some(false));
        assert_eq!(demo(&config("[plugins.demo]\nenabled = true")), Some(true));
        assert_eq!(
            demo(&config("[plugins.demo]\nenabled = false")),
            Some(false)
        );
        // Plugins that are on by default are built without any config.
        let ids = build_scratch("").expect("build").ids();
        assert!(!ids.contains(&"demo"));
    }

    /// Whether the demo plugin is enabled by `cfg`.
    fn demo(cfg: &Config) -> Option<bool> {
        compiled(cfg)
            .into_iter()
            .find(|(id, _)| *id == "demo")
            .map(|(_, enabled)| enabled)
    }

    #[cfg(feature = "plugin-japanese")]
    #[test]
    fn the_japanese_tutor_is_on_by_default_and_can_be_switched_off() {
        assert!(compiled(&config("")).contains(&("japanese", true)));
        let off = config("[plugins.japanese]\nenabled = false");
        assert!(compiled(&off).contains(&("japanese", false)));
        assert!(
            build_scratch("[plugins.japanese]\nenabled = false")
                .expect("build")
                .is_empty()
        );
        let set = build_scratch("").expect("build");
        let names: Vec<String> = set.tools().iter().map(|t| t.spec().name).collect();
        assert_eq!(names, ["japanese"]);
    }

    #[cfg(feature = "plugin-japanese")]
    #[test]
    fn the_japanese_tutor_reports_bad_settings_by_name() {
        let error = build_scratch("[plugins.japanese]\npause_ms = 5")
            .err()
            .expect("error");
        let message = format!("{error:#}");
        assert!(message.contains("plugin `japanese`"), "{message}");
        assert!(message.contains("pause_ms"), "{message}");
    }

    #[test]
    fn unknown_plugin_tables_are_not_an_error() {
        let set = build_scratch("[plugins.nope]\nenabled = true").expect("build");
        assert!(!set.ids().contains(&"nope"));
    }

    #[test]
    fn an_enabled_plugin_gets_its_own_settings_and_folder() {
        let set =
            build_scratch("[plugins.demo]\nenabled = true\ngreeting = \"hi\"").expect("build");
        assert!(set.ids().contains(&"demo"));
    }

    #[test]
    fn a_plugin_with_bad_settings_is_named_in_the_error() {
        let error = build_scratch("[plugins.demo]\nenabled = true\ngreeting = 3")
            .err()
            .expect("error");
        let message = format!("{error:#}");
        assert!(message.contains("plugin `demo`"), "{message}");
        assert!(message.contains("greeting"), "{message}");
    }
}
