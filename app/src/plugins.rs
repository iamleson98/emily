//! The plugins that are compiled into this build. This is the only file that names them.
//!
//! A plugin is a crate that implements [`emily_plugin::Plugin`]. To add one:
//!
//! 1. add the crate as an optional dependency in `app/Cargo.toml` and a feature that turns it on
//!    (`plugin-<id> = ["dep:emily-<id>"]`);
//! 2. add one [`Entry`] to [`registry`], behind `#[cfg(feature = "plugin-<id>")]`: the plugin's
//!    [`Manifest`] (id, title, settings, default), an optional status function, and the function
//!    that builds it from a [`PluginContext`]. Settings draws the plugin from the manifest.
//!
//! At start-up [`build`] builds only the plugins whose `[plugins.<id>] enabled` says yes, so a
//! plugin that is not compiled in or not enabled costs nothing: no tools, no prompt text, no
//! memory, no start-up time. The core talks to the result only through [`PluginSet`].

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use emily_core::{Config, paths};
use emily_plugin::{CardSink, Manifest, Plugin, PluginContext, PluginSet, Status};

/// One compiled-in plugin.
struct Entry {
    /// What the plugin says about itself: id, title, settings, default.
    manifest: &'static Manifest,
    /// Read-only status lines for Settings, given the models folder.
    status: Option<fn(&Path) -> Vec<Status>>,
    /// Build it. The error is shown with the plugin's name.
    build: fn(PluginContext) -> Result<Arc<dyn Plugin>>,
}

/// Every plugin compiled into this build.
#[allow(unused_mut, clippy::vec_init_then_push)] // Empty until a plugin feature is on.
fn registry() -> Vec<Entry> {
    let mut entries = Vec::new();
    #[cfg(feature = "plugin-japanese")]
    entries.push(Entry {
        manifest: &emily_japanese::MANIFEST,
        status: Some(emily_japanese::status),
        build: |context| Ok(Arc::new(emily_japanese::JapanesePlugin::new(context)?)),
    });
    #[cfg(test)]
    entries.push(Entry {
        manifest: &tests::DEMO,
        status: None,
        build: tests::build_demo,
    });
    entries
}

/// Whether the config switches the plugin on (`enabled`), else the plugin's own default.
fn is_enabled(cfg: &Config, entry: &Entry) -> bool {
    cfg.plugins
        .get(entry.manifest.id)
        .and_then(|table| table.get("enabled"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(entry.manifest.enabled_by_default)
}

/// The manifests of the compiled-in plugins.
pub fn manifests() -> Vec<&'static Manifest> {
    registry().iter().map(|e| e.manifest).collect()
}

/// The compiled-in plugins and whether each is enabled by this config.
pub fn compiled(cfg: &Config) -> Vec<(&'static Manifest, bool)> {
    registry()
        .iter()
        .map(|e| (e.manifest, is_enabled(cfg, e)))
        .collect()
}

/// The status lines of the compiled-in plugins that have any, by plugin id.
pub fn statuses(models_dir: &Path) -> Vec<(&'static str, Vec<Status>)> {
    registry()
        .iter()
        .filter_map(|e| Some((e.manifest.id, e.status?(models_dir))))
        .collect()
}

/// The plugins that were built, and one message for each enabled plugin that could not be.
pub struct Built {
    /// The plugins that work.
    pub set: PluginSet,
    /// `plugin \`id\`: why`, for each plugin that failed.
    pub failures: Vec<String>,
}

/// Build the enabled plugins. `ui` shows their overlay cards. A table for a plugin that is not
/// compiled in is only warned about: the same config file works with any build. A plugin that
/// fails does not stop the others.
pub fn build(cfg: &Config, ui: CardSink) -> Result<Built> {
    let wanted = wanted(cfg);
    if wanted.is_empty() {
        return Ok(Built {
            set: PluginSet::default(),
            failures: Vec::new(),
        });
    }
    Ok(build_in(
        &wanted,
        cfg,
        ui,
        &paths::data_dir()?,
        &paths::models_dir()?,
    ))
}

/// The entries the config switches on (after warning about tables nobody reads).
fn wanted(cfg: &Config) -> Vec<Entry> {
    let entries = registry();
    for id in cfg.plugins.keys() {
        if !entries.iter().any(|e| e.manifest.id == id) {
            tracing::warn!(plugin = %id, "config has a [plugins] table for a plugin this build does not have");
        }
    }
    entries.into_iter().filter(|e| is_enabled(cfg, e)).collect()
}

/// Build each of `wanted` on its own, giving it a folder under `data_dir/plugins`.
fn build_in(
    wanted: &[Entry],
    cfg: &Config,
    ui: CardSink,
    data_dir: &Path,
    models_dir: &Path,
) -> Built {
    let mut built = Vec::new();
    let mut failures = Vec::new();
    for entry in wanted {
        let id = entry.manifest.id;
        let result = context_for(cfg, id, ui.clone(), data_dir, models_dir).and_then(entry.build);
        match result {
            Ok(plugin) => {
                tracing::info!(plugin = id, "plugin enabled");
                built.push(plugin);
            }
            Err(e) => failures.push(format!("plugin `{id}`: {e:#}")),
        }
    }
    Built {
        set: PluginSet::new(built),
        failures,
    }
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
    use anyhow::Context;
    use emily_plugin::{Setting, SettingKind, Unit};

    /// The test plugin: one setting of each kind.
    pub(super) static DEMO: Manifest = Manifest {
        id: "demo",
        title: "Demo",
        blurb: "A plugin for tests.",
        enabled_by_default: false,
        settings: &[
            Setting {
                key: "count",
                label: "Count",
                description: "How many.",
                kind: SettingKind::Number {
                    min: 1,
                    max: 9,
                    step: 2,
                    default: 3,
                    unit: Unit::Plain,
                },
            },
            Setting {
                key: "mode",
                label: "Mode",
                description: "Which way.",
                kind: SettingKind::Choice {
                    options: &[("fast", "Fast"), ("slow", "Slow")],
                    default: "slow",
                },
            },
            Setting {
                key: "loud",
                label: "Loud",
                description: "Be loud.",
                kind: SettingKind::Toggle { default: false },
            },
        ],
    };

    /// A second test plugin, always on, to show one failing plugin does not stop another.
    static GOOD: Manifest = Manifest {
        id: "good",
        title: "Good",
        blurb: "",
        enabled_by_default: true,
        settings: &[],
    };

    /// A plugin that only checks the settings it is given.
    struct Demo(&'static str);

    impl Plugin for Demo {
        fn id(&self) -> &'static str {
            self.0
        }
    }

    pub(super) fn build_demo(context: PluginContext) -> Result<Arc<dyn Plugin>> {
        if let Some(greeting) = context.config.get("greeting") {
            greeting.as_str().context("`greeting` must be text")?;
        }
        assert!(context.data_dir.ends_with("plugins/demo"));
        assert!(context.data_dir.is_dir());
        assert!(context.config.get("enabled").is_none());
        Ok(Arc::new(Demo("demo")))
    }

    fn build_good(_: PluginContext) -> Result<Arc<dyn Plugin>> {
        Ok(Arc::new(Demo("good")))
    }

    fn config(toml: &str) -> Config {
        Config::from_toml(toml).expect("config")
    }

    /// Build the enabled plugins of `toml` (and the `good` one) with their folders under a
    /// scratch dir.
    fn build_scratch(toml: &str) -> Built {
        let cfg = config(toml);
        let dir = tempfile::tempdir().expect("tempdir");
        let mut wanted = wanted(&cfg);
        wanted.push(Entry {
            manifest: &GOOD,
            status: None,
            build: build_good,
        });
        build_in(&wanted, &cfg, CardSink::none(), dir.path(), dir.path())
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
        let ids = build_scratch("").set.ids();
        assert!(!ids.contains(&"demo"));
    }

    /// Whether the demo plugin is enabled by `cfg`.
    fn demo(cfg: &Config) -> Option<bool> {
        compiled(cfg)
            .into_iter()
            .find(|(manifest, _)| manifest.id == "demo")
            .map(|(_, enabled)| enabled)
    }

    #[test]
    fn the_registry_lists_manifests_and_statuses() {
        let cfg = config("");
        assert!(compiled(&cfg).iter().any(|(m, _)| m.title == "Demo"));
        // The demo has no status function.
        assert!(statuses(Path::new(".")).iter().all(|(id, _)| *id != "demo"));
    }

    #[cfg(feature = "plugin-japanese")]
    #[test]
    fn the_japanese_tutor_is_on_by_default_and_can_be_switched_off() {
        let on = |cfg: &Config| {
            compiled(cfg)
                .iter()
                .any(|(m, on)| m.id == "japanese" && *on)
        };
        assert!(on(&config("")));
        assert!(!on(&config("[plugins.japanese]\nenabled = false")));
        let off = build_scratch("[plugins.japanese]\nenabled = false");
        assert!(!off.set.ids().contains(&"japanese"));
        let set = build_scratch("").set;
        let names: Vec<String> = set.tools().iter().map(|t| t.spec().name).collect();
        assert_eq!(names, ["japanese"]);
        assert!(
            statuses(Path::new("."))
                .iter()
                .any(|(id, _)| *id == "japanese")
        );
    }

    #[cfg(feature = "plugin-japanese")]
    #[test]
    fn the_japanese_tutor_reports_bad_settings_by_name() {
        let built = build_scratch("[plugins.japanese]\npause_ms = 5");
        let message = built.failures.join("\n");
        assert!(message.contains("plugin `japanese`"), "{message}");
        assert!(message.contains("pause_ms"), "{message}");
    }

    #[test]
    fn unknown_plugin_tables_are_not_an_error() {
        let built = build_scratch("[plugins.nope]\nenabled = true");
        assert!(built.failures.is_empty());
        assert!(!built.set.ids().contains(&"nope"));
    }

    #[test]
    fn an_enabled_plugin_gets_its_own_settings_and_folder() {
        let built = build_scratch("[plugins.demo]\nenabled = true\ngreeting = \"hi\"");
        assert!(built.set.ids().contains(&"demo"));
    }

    #[test]
    fn a_plugin_with_bad_settings_is_named_and_does_not_stop_the_others() {
        let built = build_scratch("[plugins.demo]\nenabled = true\ngreeting = 3");
        assert_eq!(built.failures.len(), 1);
        let message = &built.failures[0];
        assert!(message.starts_with("plugin `demo`"), "{message}");
        assert!(message.contains("greeting"), "{message}");
        assert!(built.set.ids().contains(&"good"));
        assert!(!built.set.ids().contains(&"demo"));
    }
}
