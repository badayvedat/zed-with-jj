use gpui::Pixels;
use settings::{RegisterSetting, Settings};
use ui::px;
use workspace::dock::DockPosition;

#[derive(Debug, Clone, PartialEq, RegisterSetting)]
pub struct JjPanelSettings {
    pub button: bool,
    pub dock: DockPosition,
    pub default_width: Pixels,
    pub starts_open: bool,
}

impl Settings for JjPanelSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let jj_panel = content.jj_panel.clone().unwrap();
        Self {
            button: jj_panel.button.unwrap(),
            dock: jj_panel.dock.unwrap().into(),
            default_width: px(jj_panel.default_width.unwrap()),
            starts_open: jj_panel.starts_open.unwrap(),
        }
    }
}
