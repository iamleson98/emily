//! Tool packs: groups of tools the model rarely needs, so most conversations do not pay for
//! their descriptions on every request.
//!
//! Each pack is `always`, `on_demand` or `off` (`[tools.packs]` in the config). An `always` pack
//! is part of the tool list from the start. An `on_demand` pack is left out until the model
//! calls `load_tools`; its tools are then appended at the *end* of the tool list for the rest of
//! the session, so the system prompt and the core tools in front of them stay byte-identical.
//! What that saves depends on the provider: the Anthropic client puts a cache breakpoint after the
//! core tools, so the core stays cached, while the system prompt and history (which come after
//! the tools in its cache order) are written again once after a load. DeepSeek and other
//! OpenAI-style servers render the tools near the start of the prompt, so a load changes the
//! cached prefix once as well, and the next requests are cached again. Either way a pack costs
//! its tokens only in conversations that need it. Loaded packs are forgotten when the session is reset. An `off` pack never loads.
//!
//! Which tool belongs to which pack is a fixed table ([`pack_of_tool`]); the tools themselves
//! are made by the same code as before, so a whole-group switch that is off (`mac_apps`,
//! `stocks`, ...) still keeps its tools out whatever the pack says.

use std::sync::{Arc, Mutex, PoisonError};

use emily_llm::ToolSpec;

use crate::tools::Tool;

/// The Mac control tools: music, volume, apps, clipboard, Shortcuts, screen, UI actions.
pub const CONTROL: &str = "control";
/// File administration: delete, move, new folders, undo.
pub const FILES_ADMIN: &str = "files_admin";
/// Office documents made in one call: Word, Excel and PDF.
pub const OFFICE: &str = "office";
/// Stock quotes and exchange rates.
pub const FINANCE: &str = "finance";
/// Notes, reminders, mail drafts, messages, contacts and calendar.
pub const APPS: &str = "apps";
/// Computer care: disk use, clean-up, downloads, uninstalling apps (macOS only for now).
pub const COMPUTER: &str = "computer";
/// Emily's own browser window: open pages, click, fill forms.
pub const WEB: &str = "web";

/// Recurring and later tasks, check-ins: add, change, stop.
pub const SCHEDULE: &str = "schedule";

/// Every pack, in the order their tools are added to the tool list.
pub const PACK_NAMES: [&str; 8] = [
    COMPUTER,
    FILES_ADMIN,
    OFFICE,
    CONTROL,
    APPS,
    FINANCE,
    WEB,
    SCHEDULE,
];

/// The pack a tool belongs to; `None` for a core tool.
pub fn pack_of_tool(name: &str) -> Option<&'static str> {
    Some(match name {
        "media" | "volume" | "apps" | "appearance" | "clipboard_read" | "clipboard_write"
        | "shortcuts_list" | "shortcuts_run" | "screen_context" | "screen_read" | "open_url"
        | "screen_power" | "ui_look" | "ui_act" => CONTROL,
        "disk_usage" | "cleanup" | "download" | "uninstall_app" => COMPUTER,
        "delete_file" | "move_file" | "make_folder" | "undo_change" => FILES_ADMIN,
        "make_docx" | "make_xlsx" | "make_pdf" => OFFICE,
        "stock_quote" | "exchange_rate" => FINANCE,
        "browser" => WEB,
        "schedule" => SCHEDULE,
        "reminders_list" | "reminders" | "calendar_events" | "calendar_add" | "notes_search"
        | "notes_read" | "notes_create" | "contacts_find" | "mail_draft" | "send_message"
        | "messages_read" => APPS,
        _ => return None,
    })
}

/// A few words about a pack, for the `load_tools` description.
pub fn blurb(pack: &str) -> &'static str {
    match pack {
        CONTROL => "music, volume, apps, clipboard, screen, clicks",
        FILES_ADMIN => "delete_file, move_file, make_folder, undo_change",
        OFFICE => "make_docx, make_xlsx, make_pdf: whole document, one call",
        FINANCE => "stocks, exchange rates",
        APPS => "reminders, calendar, notes, contacts, mail, messages",
        COMPUTER => "disk_usage, cleanup, download, uninstall_app",
        WEB => "browser: pages, forms, clicks",
        SCHEDULE => "repeating tasks, check-ins",
        _ => "",
    }
}

/// How a pack is listed in the `load_tools` description: "office (make_docx, ...)". The one
/// place that writes it, so whoever looks for a pack in that text finds exactly this.
pub fn list_entry(pack: &str) -> String {
    format!("{pack} ({})", blurb(pack))
}

/// One on-demand pack and its tools.
struct Entry {
    name: &'static str,
    tools: Vec<(String, Arc<dyn Tool>)>,
}

/// What `load_tools` did.
#[derive(Debug, Clone, PartialEq)]
pub enum Loaded {
    /// The pack was added now; holds its tools' specs.
    Now(Vec<ToolSpec>),
    /// It was loaded earlier in this session; holds its tools' specs.
    Already(Vec<ToolSpec>),
    /// The pack is always offered: nothing to load.
    Always,
    /// The pack is switched off in the config.
    Off,
    /// No tool of the pack exists on this computer or with these settings.
    Unavailable,
    /// There is no such pack.
    Unknown,
}

/// The on-demand packs of one registry and which of them are loaded. Shared by the registry
/// (which offers the loaded tools) and `load_tools` (which loads).
#[derive(Default)]
pub struct PackSet {
    on_demand: Vec<Entry>,
    always: Vec<&'static str>,
    off: Vec<&'static str>,
    /// Indices into `on_demand`, in load order.
    loaded: Mutex<Vec<usize>>,
}

impl PackSet {
    /// The same packs without the tools named in `deny` (a pack left with none is dropped), and
    /// with nothing loaded. For a registry of a background run that must not have them.
    pub(crate) fn without(&self, deny: &[&str]) -> PackSet {
        let on_demand = self
            .on_demand
            .iter()
            .filter_map(|e| {
                let tools: Vec<(String, Arc<dyn Tool>)> = e
                    .tools
                    .iter()
                    .filter(|(name, _)| !deny.contains(&name.as_str()))
                    .map(|(name, tool)| (name.clone(), Arc::clone(tool)))
                    .collect();
                (!tools.is_empty()).then_some(Entry {
                    name: e.name,
                    tools,
                })
            })
            .collect();
        PackSet {
            on_demand,
            always: self.always.clone(),
            off: self.off.clone(),
            loaded: Mutex::new(Vec::new()),
        }
    }

    /// Add the tools of an on-demand pack.
    pub(crate) fn add_on_demand(&mut self, name: &'static str, tools: Vec<Arc<dyn Tool>>) {
        let tools = tools.into_iter().map(|t| (t.spec().name, t)).collect();
        self.on_demand.push(Entry { name, tools });
    }

    /// Note a pack that is always offered.
    pub(crate) fn add_always(&mut self, name: &'static str) {
        self.always.push(name);
    }

    /// Note a pack that is switched off.
    pub(crate) fn add_off(&mut self, name: &'static str) {
        self.off.push(name);
    }

    /// The on-demand packs, in tool-list order.
    pub fn on_demand_names(&self) -> Vec<&'static str> {
        self.on_demand.iter().map(|e| e.name).collect()
    }

    fn loaded(&self) -> std::sync::MutexGuard<'_, Vec<usize>> {
        self.loaded.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The specs of the tools of one pack (loaded or not).
    pub fn pack_specs(&self, name: &str) -> Vec<ToolSpec> {
        self.on_demand
            .iter()
            .filter(|e| e.name == name)
            .flat_map(|e| e.tools.iter().map(|(_, t)| t.spec()))
            .collect()
    }

    /// Load a pack for the rest of the session.
    pub fn load(&self, name: &str) -> Loaded {
        let name = name.trim().to_lowercase();
        if let Some(at) = self.on_demand.iter().position(|e| e.name == name) {
            let mut loaded = self.loaded();
            let already = loaded.contains(&at);
            if !already {
                loaded.push(at);
            }
            drop(loaded);
            let specs = self.pack_specs(&name);
            return if already {
                Loaded::Already(specs)
            } else {
                Loaded::Now(specs)
            };
        }
        if self.always.contains(&name.as_str()) {
            Loaded::Always
        } else if self.off.contains(&name.as_str()) {
            Loaded::Off
        } else if PACK_NAMES.contains(&name.as_str()) {
            Loaded::Unavailable
        } else {
            Loaded::Unknown
        }
    }

    /// Specs of the loaded packs' tools, in load order.
    pub fn loaded_specs(&self) -> Vec<ToolSpec> {
        self.loaded()
            .iter()
            .flat_map(|&i| self.on_demand[i].tools.iter().map(|(_, t)| t.spec()))
            .collect()
    }

    /// A tool of a loaded pack.
    pub fn get_loaded(&self, tool: &str) -> Option<Arc<dyn Tool>> {
        self.loaded().iter().find_map(|&i| {
            self.on_demand[i]
                .tools
                .iter()
                .find(|(n, _)| n == tool)
                .map(|(_, t)| Arc::clone(t))
        })
    }

    /// Load the on-demand pack that holds `tool` (the model called a tool it had not loaded) and
    /// return the tool. `None` when no on-demand pack has it: an `off` pack has no tools here,
    /// and a switched-off group never made them.
    pub fn load_for_tool(&self, tool: &str) -> Option<Arc<dyn Tool>> {
        let at = self
            .on_demand
            .iter()
            .position(|e| e.tools.iter().any(|(n, _)| n == tool))?;
        let mut loaded = self.loaded();
        if !loaded.contains(&at) {
            loaded.push(at);
        }
        drop(loaded);
        self.get_loaded(tool)
    }

    /// Every tool of every on-demand pack, loaded or not.
    pub fn every_tool(&self) -> Vec<Arc<dyn Tool>> {
        self.on_demand
            .iter()
            .flat_map(|e| e.tools.iter().map(|(_, t)| Arc::clone(t)))
            .collect()
    }

    /// Forget which packs are loaded (the session ended).
    pub fn unload_all(&self) {
        self.loaded().clear();
    }

    /// Names of the loaded packs, in load order.
    pub fn loaded_names(&self) -> Vec<&'static str> {
        self.loaded()
            .iter()
            .map(|&i| self.on_demand[i].name)
            .collect()
    }
}
