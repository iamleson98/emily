//! The icons the windows draw: gpui-kit's default set plus the few more the sidebar uses.
//!
//! Only the icons named here are compiled into the program, not the whole Lucide catalogue.

use std::borrow::Cow;

use gpui_kit::{AssetSource, Result, SharedString};

gpui_kit::assets::icon_assets!(
    SidebarIcons,
    [AudioLines, Brain, Monitor, Puzzle, ShieldCheck]
);

/// Where the windows load their icons from.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = SidebarIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(SidebarIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}
