use gpui_kit::{AssetSource, Result, SharedString};
use std::borrow::Cow;

// Embed only the workspace's extra icons, alongside the component defaults.
gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        Music,
        GripVertical,
        Repeat,
        Clock,
        X,
        Search,
        Library,
        Volume2,
        SlidersHorizontal,
        Tag,
        Headphones,
        List,
        ListMusic,
        LayoutGrid,
        FileText,
        Trash
    ]
);

pub struct NativeAssets;
impl AssetSource for NativeAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            Ok(Some(bytes))
        } else {
            gpui_kit::assets::Assets.load(path)
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut entries = gpui_kit::assets::Assets.list(path)?;
        entries.extend(ExtraIcons.list(path)?);
        Ok(entries)
    }
}
