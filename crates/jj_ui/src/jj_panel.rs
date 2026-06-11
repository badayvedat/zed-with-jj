use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use buffer_diff::BufferDiff;
use editor::{Editor, MultiBuffer, multibuffer_context_lines};
use fs::Fs;
use gpui::{
    Action, App, AsyncWindowContext, Context, Div, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, Pixels, SharedString, Stateful, Subscription, Task, WeakEntity, Window, actions,
};
use language::{
    Buffer, Capability, DiskState, LanguageRegistry, LineEnding, OffsetRangeExt as _, Point,
    ReplicaId, Rope, TextBuffer,
};
use multi_buffer::PathKey;
use project::{Project, WorktreeId};
use settings::Settings as _;
use ui::prelude::*;
use util::{ResultExt as _, paths::PathStyle, rel_path::RelPath};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::{
    jj::{self, JjFileStatus, JjRepoSnapshot},
    jj_diff_view::JjDiffView,
    jj_panel_settings::JjPanelSettings,
};

actions!(
    jj_panel,
    [
        /// Toggles focus on the Jujutsu panel.
        ToggleFocus
    ]
);

const JJ_PANEL_KEY: &str = "JjPanel";

pub fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<JjPanel>(window, cx);
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DiffTarget {
    WorkingCopyFile(String),
    Change(String),
}

pub struct JjPanel {
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    fs: Arc<dyn Fs>,
    focus_handle: FocusHandle,
    snapshot: Option<JjRepoSnapshot>,
    /// All jj workspace roots found among the project's worktrees.
    roots: Vec<PathBuf>,
    /// The root currently displayed (one of `roots`).
    active_root: Option<PathBuf>,
    refreshing: bool,
    refresh_task: Task<()>,
    /// Debounce for refreshes triggered by project file-change events.
    refresh_debounce: Task<()>,
    /// The item most recently opened as a diff, highlighted in the lists.
    selected: Option<DiffTarget>,
    diff_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl JjPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, _window, cx| {
            cx.new(|cx| Self::new(workspace, cx))
        })
    }

    fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let subscription = cx.subscribe(&project, |this, _project, event, cx| {
            if matches!(
                event,
                project::Event::WorktreeUpdatedEntries(..)
                    | project::Event::WorktreeAdded(..)
                    | project::Event::WorktreeRemoved(..)
            ) {
                this.schedule_refresh(cx);
            }
        });
        let mut this = Self {
            project,
            workspace: workspace.weak_handle(),
            fs: workspace.app_state().fs.clone(),
            focus_handle: cx.focus_handle(),
            snapshot: None,
            roots: Vec::new(),
            active_root: None,
            refreshing: false,
            refresh_task: Task::ready(()),
            refresh_debounce: Task::ready(()),
            selected: None,
            diff_task: Task::ready(()),
            _subscriptions: vec![subscription],
        };
        this.refresh(cx);
        this
    }

    /// Coalesce bursts of file-change events into a single refresh.
    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_debounce = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;
            this.update(cx, |this, cx| this.refresh(cx)).ok();
        });
    }

    fn candidate_roots(&self, cx: &App) -> Vec<PathBuf> {
        self.project
            .read(cx)
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect()
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let candidates = self.candidate_roots(cx);
        let previous_active = self.active_root.clone();
        self.refreshing = true;
        cx.notify();
        self.refresh_task = cx.spawn(async move |this, cx| {
            let (roots, snapshot) = cx
                .background_spawn(async move {
                    let roots = jj::discover_roots(&candidates).await;
                    // Keep the previously-displayed root if it still exists,
                    // otherwise fall back to the first one found.
                    let chosen = previous_active
                        .filter(|root| roots.contains(root))
                        .or_else(|| roots.first().cloned());
                    let snapshot = match chosen {
                        Some(root) => Some(jj::load_snapshot_for(root).await),
                        None => None,
                    };
                    (roots, snapshot)
                })
                .await;
            this.update(cx, |this, cx| {
                this.active_root = snapshot.as_ref().map(|snapshot| snapshot.root.clone());
                this.roots = roots;
                this.snapshot = snapshot;
                this.refreshing = false;
                // The previous selection may no longer exist after a refresh.
                this.selected = None;
                cx.notify();
            })
            .ok();
        });
    }

    fn select_root(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if self.active_root.as_ref() == Some(&root) {
            return;
        }
        self.active_root = Some(root.clone());
        self.refreshing = true;
        self.selected = None;
        cx.notify();
        self.refresh_task = cx.spawn(async move |this, cx| {
            let snapshot = cx
                .background_spawn(async move { jj::load_snapshot_for(root).await })
                .await;
            this.update(cx, |this, cx| {
                this.snapshot = Some(snapshot);
                this.refreshing = false;
                cx.notify();
            })
            .ok();
        });
    }

    /// Load the diff for `target` and open it as a read-only editor tab in the
    /// center pane.
    fn open_diff(&mut self, target: DiffTarget, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.snapshot.as_ref().map(|snapshot| snapshot.root.clone()) else {
            return;
        };
        let workspace = self.workspace.clone();
        let title: SharedString = match &target {
            DiffTarget::WorkingCopyFile(path) => path.clone().into(),
            DiffTarget::Change(change_id) => format!("Change {change_id}").into(),
        };
        // The working copy maps to live files on disk, so its diff is editable;
        // a historical change is a read-only snapshot.
        let editable = matches!(target, DiffTarget::WorkingCopyFile(_));
        self.selected = Some(target.clone());
        cx.notify();
        let collect_root = root.clone();
        self.diff_task = cx.spawn_in(window, async move |_this, cx| {
            let entries = cx
                .background_spawn(async move { collect_diff_entries(&collect_root, &target).await })
                .await;
            if entries.is_empty() {
                return;
            }
            open_diff_view(workspace, title, entries, root, editable, cx)
                .await
                .log_err();
        });
    }
}

/// One file's before/after contents for a diff.
struct DiffEntry {
    path: String,
    old_text: Option<String>,
    new_text: Option<String>,
}

/// Gather the before/after contents of every file touched by `target`.
async fn collect_diff_entries(root: &Path, target: &DiffTarget) -> Vec<DiffEntry> {
    match target {
        DiffTarget::WorkingCopyFile(path) => vec![DiffEntry {
            path: path.clone(),
            old_text: jj::file_content(root, "@-", path).await,
            new_text: jj::file_content(root, "@", path).await,
        }],
        DiffTarget::Change(change_id) => {
            let base = format!("{change_id}-");
            let mut entries = Vec::new();
            for path in jj::change_files(root, change_id).await.unwrap_or_default() {
                let old_text = jj::file_content(root, &base, &path).await;
                let new_text = jj::file_content(root, change_id, &path).await;
                entries.push(DiffEntry {
                    path,
                    old_text,
                    new_text,
                });
            }
            entries
        }
    }
}

/// A synthetic [`language::File`] for a buffer holding file contents fetched
/// from jj. It gives the multibuffer a path to display (otherwise excerpts and
/// the tab show "untitled").
struct JjBlob {
    path: Arc<RelPath>,
    worktree_id: WorktreeId,
    is_deleted: bool,
    display_name: String,
}

impl language::File for JjBlob {
    fn as_local(&self) -> Option<&dyn language::LocalFile> {
        None
    }

    fn disk_state(&self) -> DiskState {
        DiskState::Historic {
            was_deleted: self.is_deleted,
        }
    }

    fn path_style(&self, _: &App) -> PathStyle {
        PathStyle::local()
    }

    fn path(&self) -> &Arc<RelPath> {
        &self.path
    }

    fn full_path(&self, _: &App) -> PathBuf {
        self.path.as_std_path().to_path_buf()
    }

    fn file_name<'a>(&'a self, _: &'a App) -> &'a str {
        &self.display_name
    }

    fn worktree_id(&self, _: &App) -> WorktreeId {
        self.worktree_id
    }

    fn to_proto(&self, _: &App) -> language::proto::File {
        unimplemented!()
    }

    fn is_private(&self) -> bool {
        false
    }

    fn can_open(&self) -> bool {
        true
    }
}

/// Build a read-only multibuffer diff editor (one excerpt set per file, with
/// inline hunks) and open it as a tab in the active pane.
async fn open_diff_view(
    workspace: WeakEntity<Workspace>,
    title: SharedString,
    entries: Vec<DiffEntry>,
    root: PathBuf,
    editable: bool,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    let Some(worktree_id) = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().map(|wt| wt.read(cx).id())
    }) else {
        return Ok(());
    };

    // Build buffers and diffs for each file (async: grammar + base-text load).
    let mut built = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        let rel_path: Arc<RelPath> = RelPath::new(Path::new(&entry.path), PathStyle::local())
            .map(|rel| rel.into_owned().into())
            .unwrap_or_else(|_| {
                RelPath::new(Path::new("file"), PathStyle::Posix)
                    .unwrap()
                    .into_owned()
                    .into()
            });

        // For an editable working-copy diff, the "new" side is the live file on
        // disk so edits save normally. Otherwise it's a read-only snapshot.
        let new_buffer = if editable {
            let abs_path = root.join(&entry.path);
            project
                .update(cx, |project, cx| project.open_local_buffer(&abs_path, cx))
                .await
                .ok()
        } else {
            None
        };

        let new_buffer = match new_buffer {
            Some(buffer) => buffer,
            None => {
                let display_name = Path::new(&entry.path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(entry.path.as_str())
                    .to_string();
                let blob = Arc::new(JjBlob {
                    path: rel_path.clone(),
                    worktree_id,
                    is_deleted: entry.new_text.is_none(),
                    display_name,
                }) as Arc<dyn language::File>;
                build_buffer(
                    entry.new_text.unwrap_or_default(),
                    blob,
                    &language_registry,
                    cx,
                )
                .await?
            }
        };

        let diff = build_buffer_diff(entry.old_text, &new_buffer, &language_registry, cx).await?;
        built.push((index, rel_path, new_buffer, diff));
    }

    workspace.update_in(cx, |workspace, window, cx| {
        let capability = if editable {
            Capability::ReadWrite
        } else {
            Capability::ReadOnly
        };
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::new(capability);
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });
        let context_lines = multibuffer_context_lines(cx);

        for (index, rel_path, new_buffer, diff) in built {
            let snapshot = new_buffer.read(cx).snapshot();
            let diff_snapshot = diff.read(cx).snapshot(cx);
            let mut ranges: Vec<_> = diff_snapshot
                .hunks(&snapshot)
                .map(|hunk| hunk.buffer_range.to_point(&snapshot))
                .collect();
            // Files with no textual hunks (e.g. pure renames) still get a tab.
            if ranges.is_empty() {
                ranges.push(Point::zero()..snapshot.max_point());
            }
            let path_key = PathKey::with_sort_prefix(index as u64, rel_path);
            multibuffer.update(cx, |multibuffer, cx| {
                multibuffer.set_excerpts_for_path(
                    path_key,
                    new_buffer,
                    ranges,
                    context_lines,
                    cx,
                );
                multibuffer.add_diff(diff, cx);
            });
        }

        let editor = cx.new(|cx| {
            let mut editor = Editor::for_multibuffer(multibuffer, Some(project.clone()), window, cx);
            editor.set_read_only(!editable);
            editor
        });
        let diff_view = cx.new(|_| JjDiffView::new(editor, title));
        let pane = workspace.active_pane().clone();
        workspace.add_item(pane, Box::new(diff_view), None, true, true, window, cx);
    })?;
    Ok(())
}

/// Build a buffer from `text`, attaching `blob` as its file (for path display
/// and language detection).
async fn build_buffer(
    mut text: String,
    blob: Arc<dyn language::File>,
    language_registry: &Arc<LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<Buffer>> {
    let line_ending = LineEnding::detect(&text);
    LineEnding::normalize(&mut text);
    let text = Rope::from(text);
    let language = cx.update(|_, cx| language_registry.language_for_file(&blob, Some(&text), cx))?;
    let language = if let Some(language) = language {
        language_registry
            .load_language(&language)
            .await
            .ok()
            .and_then(|language| language.log_err())
    } else {
        None
    };
    let buffer = cx.new(|cx| {
        let buffer = TextBuffer::new_normalized(
            ReplicaId::LOCAL,
            cx.entity_id().as_non_zero_u64().into(),
            line_ending,
            text,
        );
        let mut buffer = Buffer::build(buffer, Some(blob), Capability::ReadWrite);
        buffer.set_language_async(language, cx);
        buffer
    });
    Ok(buffer)
}

/// Compute a [`BufferDiff`] of `new_buffer` against `old_text` as base.
async fn build_buffer_diff(
    mut old_text: Option<String>,
    new_buffer: &Entity<Buffer>,
    language_registry: &Arc<LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<BufferDiff>> {
    if let Some(old_text) = &mut old_text {
        LineEnding::normalize(old_text);
    }

    let language = new_buffer.read_with(cx, |buffer, _| buffer.language().cloned());
    let new_snapshot = new_buffer.read_with(cx, |buffer, _| buffer.snapshot());

    let diff = cx.new(|cx| {
        BufferDiff::new(
            &new_snapshot.text,
            language,
            Some(language_registry.clone()),
            cx,
        )
    });

    diff.update(cx, |diff, cx| {
        diff.set_base_text(
            old_text.map(|old_text| Arc::from(old_text.as_str())),
            new_snapshot.text.clone(),
            cx,
        )
    })
    .await;

    Ok(diff)
}

impl Panel for JjPanel {
    fn persistent_name() -> &'static str {
        "JjPanel"
    }

    fn panel_key() -> &'static str {
        JJ_PANEL_KEY
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        JjPanelSettings::get_global(cx).dock
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings.jj_panel.get_or_insert_default().dock = Some(position.into())
        });
    }

    fn default_size(&self, _: &Window, cx: &App) -> Pixels {
        JjPanelSettings::get_global(cx).default_width
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<ui::IconName> {
        Some(ui::IconName::GitBranch).filter(|_| JjPanelSettings::get_global(cx).button)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Jujutsu Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn starts_open(&self, _: &Window, cx: &App) -> bool {
        JjPanelSettings::get_global(cx).starts_open
    }

    fn activation_priority(&self) -> u32 {
        4
    }

    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        if active {
            self.refresh(cx);
        }
    }
}

impl Focusable for JjPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for JjPanel {}

impl JjPanel {
    fn render_empty(&self, refreshing: bool) -> AnyElement {
        v_flex()
            .p_3()
            .gap_1()
            .child(Label::new("Jujutsu"))
            .child(
                Label::new(if refreshing {
                    "Looking for a Jujutsu repository…"
                } else {
                    "No Jujutsu repository"
                })
                .color(Color::Muted),
            )
            .into_any_element()
    }

    fn render_snapshot(&self, snapshot: &JjRepoSnapshot, cx: &Context<Self>) -> AnyElement {
        let root_name = snapshot
            .root
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| snapshot.root.to_string_lossy().to_string());

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .p_2()
                    .gap_1p5()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(Icon::new(IconName::GitBranch).size(IconSize::Small))
                    .child(Label::new(root_name).size(LabelSize::Small)),
            )
            .when_some(self.render_root_switcher(cx), |this, switcher| {
                this.child(switcher)
            })
            .child(
                v_flex()
                    .p_2()
                    .gap_2()
                    .when_some(self.render_workspaces(snapshot, cx), |this, workspaces| {
                        this.child(workspaces)
                    })
                    .child(self.render_working_copy(snapshot, cx))
                    .child(self.render_log(snapshot, cx)),
            )
            .into_any_element()
    }

    /// A row of buttons to switch between jj workspace roots open in this
    /// project. Only shown when more than one was detected.
    fn render_root_switcher(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.roots.len() < 2 {
            return None;
        }
        let colors = cx.theme().colors();
        Some(
            h_flex()
                .flex_wrap()
                .p_2()
                .gap_1()
                .border_b_1()
                .border_color(colors.border)
                .children(self.roots.iter().enumerate().map(|(ix, root)| {
                    let is_active = self.active_root.as_ref() == Some(root);
                    let name = root
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| root.to_string_lossy().to_string());
                    let root = root.clone();
                    h_flex()
                        .id(("jj-root", ix))
                        .px_1p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .when(is_active, |this| this.bg(colors.element_selected))
                        .hover(|this| this.bg(colors.element_hover))
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            this.select_root(root.clone(), cx);
                        }))
                        .child(Label::new(name).size(LabelSize::Small))
                }))
                .into_any_element(),
        )
    }

    /// The repo's workspaces (`jj workspace list`), with the active one marked.
    /// Only shown when the repo has more than one workspace.
    fn render_workspaces(
        &self,
        snapshot: &JjRepoSnapshot,
        _cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        if snapshot.workspaces.len() < 2 {
            return None;
        }
        let active_change_id = snapshot.working_copy_change_id();
        Some(
            v_flex()
                .gap_0p5()
                .child(
                    Label::new(format!("Workspaces ({})", snapshot.workspaces.len()))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .children(snapshot.workspaces.iter().map(|workspace| {
                    let is_active = active_change_id
                        .is_some_and(|id| jj::change_ids_match(id, &workspace.change_id));
                    h_flex()
                        .gap_1p5()
                        .when(is_active, |this| {
                            this.child(
                                Label::new("@").color(Color::Accent).size(LabelSize::Small),
                            )
                        })
                        .child(
                            Label::new(workspace.name.clone())
                                .size(LabelSize::Small)
                                .color(if is_active { Color::Default } else { Color::Muted }),
                        )
                        .child(
                            Label::new(workspace.change_id.clone())
                                .size(LabelSize::Small)
                                .color(Color::Accent),
                        )
                }))
        )
    }

    fn render_row(
        &self,
        id: impl Into<ElementId>,
        target: DiffTarget,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let is_selected = self.selected.as_ref() == Some(&target);
        let colors = cx.theme().colors();
        h_flex()
            .id(id)
            .w_full()
            .px_1()
            .gap_1p5()
            .rounded_sm()
            .cursor_pointer()
            .when(is_selected, |this| this.bg(colors.element_selected))
            .hover(|this| this.bg(colors.element_hover))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_diff(target.clone(), window, cx);
            }))
    }

    fn render_working_copy(
        &self,
        snapshot: &JjRepoSnapshot,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .gap_0p5()
            .child(
                Label::new(format!("Working copy ({})", snapshot.working_copy.len()))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .when(snapshot.working_copy.is_empty(), |this| {
                this.child(Label::new("No changes").color(Color::Muted))
            })
            .children(snapshot.working_copy.iter().enumerate().map(|(ix, change)| {
                let (marker, color) = match change.status {
                    JjFileStatus::Added => ("A", Color::Created),
                    JjFileStatus::Modified => ("M", Color::Modified),
                    JjFileStatus::Deleted => ("D", Color::Deleted),
                    JjFileStatus::Renamed => ("R", Color::Modified),
                    JjFileStatus::Copied => ("C", Color::Created),
                };
                self.render_row(
                    ("jj-working-copy", ix),
                    DiffTarget::WorkingCopyFile(change.path.clone()),
                    cx,
                )
                .child(Label::new(marker).color(color).size(LabelSize::Small))
                .child(Label::new(change.path.clone()).size(LabelSize::Small))
            }))
    }

    fn render_log(&self, snapshot: &JjRepoSnapshot, cx: &Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_0p5()
            .child(
                Label::new("Recent changes")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .children(snapshot.log.iter().enumerate().map(|(ix, change)| {
                let description = if change.description.is_empty() {
                    "(no description set)".to_string()
                } else {
                    change.description.clone()
                };
                self.render_row(
                    ("jj-log", ix),
                    DiffTarget::Change(change.change_id.clone()),
                    cx,
                )
                .when(change.is_working_copy, |this| {
                    this.child(Label::new("@").color(Color::Accent).size(LabelSize::Small))
                })
                .child(
                    Label::new(change.change_id.clone())
                        .color(Color::Accent)
                        .size(LabelSize::Small),
                )
                .when(!change.bookmarks.is_empty(), |this| {
                    this.child(
                        Label::new(change.bookmarks.clone())
                            .color(Color::Info)
                            .size(LabelSize::Small),
                    )
                })
                .child(Label::new(description).size(LabelSize::Small))
            }))
    }

}

impl Render for JjPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.snapshot {
            Some(snapshot) => self.render_snapshot(snapshot, cx),
            None => self.render_empty(self.refreshing),
        };

        v_flex()
            .id("jj_panel")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_y_scroll()
            .bg(cx.theme().colors().panel_background)
            .child(content)
    }
}
