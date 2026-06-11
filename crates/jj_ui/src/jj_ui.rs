use gpui::App;
use workspace::Workspace;

pub mod jj;
mod jj_diff_view;
pub mod jj_panel;
mod jj_panel_settings;

pub use jj_panel::JjPanel;

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _cx| {
        jj_panel::register(workspace);
    })
    .detach();
}
