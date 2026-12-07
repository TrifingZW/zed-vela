//! Zed Vela: a self-contained Skills configuration dialog for the native agent.
//!
//! Upstream manages skills from the **AI > Skills** settings page. Zed Vela opens
//! this dialog from the agent panel's **Context > Skills** menu entry instead,
//! so skills can be inspected and created without leaving the workspace. The
//! dialog reads the same [`SkillIndex`] the settings page reads and writes
//! skills through the same helpers, so both surfaces stay in sync.

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use agent_skills::{
    MAX_SKILL_FILE_SIZE, SKILL_FILE_NAME, Skill, SkillIndex, SkillSource, SkillsUpdatedHook,
    encode_skill_share_link, existing_skill_path_error, format_skill_file, global_skills_dir,
    load_skills_from_directory, project_skills_relative_path, validate_description, validate_name,
    write_skill_to_disk,
};
use anyhow::{Context as _, Result, anyhow};
use editor::{CurrentLineHighlight, Editor};
use fs::{Fs, RemoveOptions};
use gpui::{
    AnyElement, App, ClipboardItem, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    PromptLevel, ScrollHandle, SharedString, Subscription, Task, TaskExt as _, WeakEntity,
    prelude::*,
};
use language::{Buffer, LanguageRegistry, language_settings::SoftWrap};
use project::{Project, Worktree, WorktreeId};
use ui::{
    Button, ButtonSize, ButtonStyle, ContextMenu, Divider, DropdownMenu, DropdownStyle, Icon,
    IconButton, IconName, IconPosition, IconSize, KeyBinding, Label, LabelSize, Modal, ModalFooter,
    ModalHeader, SwitchField, ToggleState, Tooltip, prelude::*,
};
use util::ResultExt as _;
use util::rel_path::RelPath;
use workspace::{DismissDecision, ModalView, OpenOptions, Workspace};

enum Mode {
    List,
    Form(Box<SkillForm>),
}

struct SkillForm {
    name_editor: Entity<Editor>,
    description_editor: Entity<Editor>,
    body_editor: Entity<Editor>,
    scope: SkillScope,
    disable_model_invocation: bool,
    saving: bool,
    error: Option<SharedString>,
}

impl SkillForm {
    fn new(
        scope: SkillScope,
        language_registry: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut Context<ConfigureSkillsDialog>,
    ) -> Self {
        let name_editor = single_line_editor("my-new-skill", window, cx);
        let description_editor = single_line_editor(
            "e.g., Fill the PR description following this template.",
            window,
            cx,
        );

        let body_buffer = cx.new(|cx| {
            let buffer = Buffer::local(String::new(), cx);
            buffer.set_language_registry(language_registry.clone());
            buffer
        });
        let body_editor = cx.new(|cx| {
            let mut editor = Editor::for_buffer(body_buffer, None, window, cx);
            editor.set_placeholder_text("Add skill content…", window, cx);
            editor.set_soft_wrap_mode(SoftWrap::EditorWidth, cx);
            editor.set_show_gutter(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.set_show_indent_guides(false, cx);
            editor.set_use_modal_editing(true);
            editor.set_current_line_highlight(Some(CurrentLineHighlight::None));
            editor
        });

        cx.spawn_in(window, {
            let body_editor = body_editor.downgrade();
            async move |_this, cx| {
                let Ok(markdown) = language_registry.language_for_name("Markdown").await else {
                    return;
                };
                body_editor
                    .update(cx, |editor, cx| {
                        editor.buffer().update(cx, |multi_buffer, cx| {
                            if let Some(buffer) = multi_buffer.as_singleton() {
                                buffer.update(cx, |buffer, cx| {
                                    buffer.set_language(Some(markdown), cx);
                                });
                            }
                        });
                    })
                    .log_err();
            }
        })
        .detach();

        Self {
            name_editor,
            description_editor,
            body_editor,
            scope,
            disable_model_invocation: false,
            saving: false,
            error: None,
        }
    }

    fn name(&self, cx: &App) -> String {
        self.name_editor.read(cx).text(cx).trim().to_string()
    }

    fn description(&self, cx: &App) -> String {
        self.description_editor.read(cx).text(cx).trim().to_string()
    }

    fn body(&self, cx: &App) -> String {
        self.body_editor.read(cx).text(cx)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkillScope {
    Global,
    Project(WorktreeId),
}

/// Which machine, and through what, a skill's files are read and deleted.
#[derive(Clone, Copy)]
enum SkillLocation {
    LocalGlobal,
    RemoteGlobal,
    Project,
    BuiltIn,
}

pub(crate) struct ConfigureSkillsDialog {
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    fs: Arc<dyn Fs>,
    language_registry: Arc<LanguageRegistry>,
    mode: Mode,
    /// Skills loaded from disk when no [`SkillIndex`] has been published yet.
    fallback_global_skills: Option<Vec<Skill>>,
    loading_fallback: bool,
    /// Deleted skills stay hidden until the skill index stops listing them.
    hidden_deleted: HashSet<PathBuf>,
    last_copied: Option<PathBuf>,
    error: Option<SharedString>,
    /// Whether the user asked to close the dialog. Clicks outside the dialog
    /// also route through `ModalView::on_before_dismiss`, so dismissal is
    /// gated on this flag rather than on the dismissal source.
    dismissed: bool,
    _subscriptions: Vec<Subscription>,
    _fallback_task: Option<Task<()>>,
}

impl ConfigureSkillsDialog {
    pub(crate) fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let fs = project.read(cx).fs().clone();
        let language_registry = project.read(cx).languages().clone();
        let focus_handle = cx.focus_handle();

        let mut this = Self {
            focus_handle: focus_handle.clone(),
            scroll_handle: ScrollHandle::new(),
            project,
            workspace,
            fs,
            language_registry,
            mode: Mode::List,
            fallback_global_skills: None,
            loading_fallback: false,
            hidden_deleted: HashSet::new(),
            last_copied: None,
            error: None,
            dismissed: false,
            _subscriptions: Vec::new(),
            _fallback_task: None,
        };

        this._subscriptions.push(cx.observe_global_in::<SkillIndex>(
            window,
            |this, _window, cx| {
                // The index is authoritative whenever it has data. Drop the
                // on-disk snapshot so it can't resurrect deleted skills.
                this.fallback_global_skills = None;
                this.prune_hidden_deleted(cx);
                if this.needs_fallback(cx) {
                    this.load_fallback(cx);
                }
                cx.notify();
            },
        ));

        let needs_fallback = this.needs_fallback(cx);
        if needs_fallback {
            this.load_fallback(cx);
        }

        window.focus(&focus_handle, cx);
        this
    }

    fn global_skills_are_remote(&self, cx: &App) -> bool {
        agent::global_skills_are_remote(self.project.read(cx))
    }

    fn needs_fallback(&self, cx: &App) -> bool {
        match cx.try_global::<SkillIndex>() {
            Some(index) if self.global_skills_are_remote(cx) => index
                .remote_global_skills
                .get(&self.project.entity_id())
                .is_none_or(|skills| skills.is_empty()),
            Some(index) => index.global_skills.is_empty(),
            None => true,
        }
    }

    fn global_scope_label(&self, cx: &App) -> SharedString {
        if self.global_skills_are_remote(cx) {
            match self.project.read(cx).remote_connection_options(cx) {
                Some(options) => format!("Global · {}", options.display_name()).into(),
                None => "Global · remote".into(),
            }
        } else {
            "Global".into()
        }
    }

    fn available_scopes(&self, cx: &App) -> Vec<(SkillScope, SharedString)> {
        let mut scopes = vec![(SkillScope::Global, self.global_scope_label(cx))];
        for worktree in self.project.read(cx).visible_worktrees(cx) {
            let worktree = worktree.read(cx);
            scopes.push((
                SkillScope::Project(worktree.id()),
                format!("Project · {}", worktree.root_name_str()).into(),
            ));
        }
        scopes
    }

    fn load_fallback(&mut self, cx: &mut Context<Self>) {
        let project = self.project.clone();
        let fs = self.fs.clone();
        self.loading_fallback = true;
        let task = cx.spawn(async move |this, cx| {
            let remote =
                project.read_with(cx, |project, _| agent::global_skills_are_remote(project));
            let loaded = if remote {
                cx.update(|cx| agent::load_remote_global_skills(&project, cx))
                    .await
            } else {
                load_skills_from_directory(&fs, &global_skills_dir(), SkillSource::Global).await
            };

            let mut errors = Vec::new();
            let skills = loaded
                .into_iter()
                .filter_map(|result| match result {
                    Ok(skill) => Some(skill),
                    Err(error) => {
                        errors.push(error.to_string());
                        None
                    }
                })
                .collect::<Vec<_>>();
            let error = errors.into_iter().next();

            this.update(cx, |this, cx| {
                this.loading_fallback = false;
                this.fallback_global_skills = Some(skills);
                if this.error.is_none() {
                    this.error = error.map(SharedString::from);
                }
                cx.notify();
            })
            .log_err();
        });
        self._fallback_task = Some(task);
    }

    fn prune_hidden_deleted(&mut self, cx: &App) {
        if self.hidden_deleted.is_empty() {
            return;
        }
        let present = self
            .all_skills(cx)
            .into_iter()
            .map(|skill| skill.directory_path)
            .collect::<HashSet<_>>();
        self.hidden_deleted.retain(|path| present.contains(path));
    }

    fn all_skills(&self, cx: &App) -> Vec<Skill> {
        let mut skills = self.global_skills(cx);
        for (_, group_skills) in self.project_skill_groups(cx) {
            skills.extend(group_skills);
        }
        skills
    }

    fn global_skills(&self, cx: &App) -> Vec<Skill> {
        match cx.try_global::<SkillIndex>() {
            Some(index) if self.global_skills_are_remote(cx) => index
                .remote_global_skills
                .get(&self.project.entity_id())
                .filter(|skills| !skills.is_empty())
                .cloned()
                .or_else(|| self.fallback_global_skills.clone())
                .unwrap_or_default(),
            Some(index) if !index.global_skills.is_empty() => index.global_skills.clone(),
            _ => self.fallback_global_skills.clone().unwrap_or_default(),
        }
    }

    fn project_skill_groups(&self, cx: &App) -> Vec<(SharedString, Vec<Skill>)> {
        let Some(index) = cx.try_global::<SkillIndex>() else {
            return Vec::new();
        };
        index
            .project_skills
            .iter()
            .filter_map(|group| {
                let worktree_id = WorktreeId::from_usize(group.worktree_id.0);
                let worktree = self.project.read(cx).worktree_for_id(worktree_id, cx)?;
                let worktree = worktree.read(cx);
                if !worktree.is_visible() {
                    return None;
                }
                // Worktree ids can repeat in collab projects, so also require
                // the skill files to live under this worktree's root.
                let path_style = worktree.path_style();
                let abs_path = worktree.abs_path();
                let skills = group
                    .skills
                    .iter()
                    .filter(|skill| path_style.starts_with(&skill.skill_file_path, &abs_path))
                    .cloned()
                    .collect::<Vec<_>>();
                (!skills.is_empty()).then(|| (group.worktree_root_name.clone(), skills))
            })
            .collect()
    }

    fn filter_hidden(&self, skills: Vec<Skill>) -> Vec<Skill> {
        skills
            .into_iter()
            .filter(|skill| !self.hidden_deleted.contains(&skill.directory_path))
            .collect()
    }

    fn open_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = SkillForm::new(
            SkillScope::Global,
            self.language_registry.clone(),
            window,
            cx,
        );
        let name_focus = form.name_editor.focus_handle(cx);
        self.mode = Mode::Form(Box::new(form));
        self.error = None;
        self.reset_scroll();
        window.focus(&name_focus, cx);
        cx.notify();
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(&self.mode, Mode::Form(form) if form.saving) {
            return;
        }
        self.mode = Mode::List;
        self.reset_scroll();
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn reset_scroll(&mut self) {
        self.scroll_handle.set_offset(gpui::Point {
            x: px(0.0),
            y: px(0.0),
        });
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        if matches!(&self.mode, Mode::Form(form) if form.saving) {
            return;
        }
        self.dismissed = true;
        cx.emit(DismissEvent);
    }

    fn after_mutation(&mut self, cx: &mut Context<Self>) {
        if let Some(hook) = cx.try_global::<SkillsUpdatedHook>() {
            let hook = hook.0.clone();
            hook(cx);
        }
        if self.needs_fallback(cx) {
            self.load_fallback(cx);
        }
    }

    fn save_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Mode::Form(form) = &mut self.mode else {
            return;
        };
        if form.saving {
            return;
        }

        let name = form.name(cx);
        let description = form.description(cx);
        let body = form.body(cx);

        if let Err(error) = validate_name(&name) {
            form.error = Some(error.into());
            cx.notify();
            return;
        }
        if let Err(error) = validate_description(&description) {
            form.error = Some(error.into());
            cx.notify();
            return;
        }
        if body.trim().is_empty() {
            form.error = Some("Skill body cannot be empty.".into());
            cx.notify();
            return;
        }

        let content =
            match format_skill_file(&name, &description, &body, form.disable_model_invocation) {
                Ok(content) => content,
                Err(error) => {
                    form.error = Some(format!("Failed to build SKILL.md: {error:#}").into());
                    cx.notify();
                    return;
                }
            };
        if content.len() > MAX_SKILL_FILE_SIZE {
            form.error = Some(
                format!(
                    "SKILL.md would exceed the {}KB limit.",
                    MAX_SKILL_FILE_SIZE / 1024
                )
                .into(),
            );
            cx.notify();
            return;
        }

        let scope = form.scope;
        let disable_model_invocation = form.disable_model_invocation;
        form.saving = true;
        form.error = None;
        form.name_editor
            .update(cx, |editor, _cx| editor.set_read_only(true));
        form.description_editor
            .update(cx, |editor, _cx| editor.set_read_only(true));
        form.body_editor
            .update(cx, |editor, _cx| editor.set_read_only(true));
        cx.notify();

        let project = self.project.clone();
        let fs = self.fs.clone();
        let created_name = name.clone();
        cx.spawn_in(window, async move |this, cx| {
            let remote =
                project.read_with(cx, |project, _| agent::global_skills_are_remote(project));
            let result = match scope {
                SkillScope::Global if remote => {
                    let create_task = cx.update(|_window, cx| {
                        agent::create_remote_global_skill(
                            &project,
                            &name,
                            &description,
                            &body,
                            disable_model_invocation,
                            cx,
                        )
                    });
                    match create_task {
                        Ok(task) => task.await,
                        Err(error) => Err(error),
                    }
                }
                SkillScope::Global => {
                    write_skill_to_disk(
                        fs.as_ref(),
                        &global_skills_dir(),
                        &name,
                        &description,
                        &body,
                        disable_model_invocation,
                    )
                    .await
                }
                SkillScope::Project(worktree_id) => {
                    let worktree = project
                        .read_with(cx, |project, cx| project.worktree_for_id(worktree_id, cx));
                    match worktree {
                        Some(worktree) => {
                            write_skill_to_worktree(
                                &project,
                                &worktree,
                                &name,
                                &description,
                                &body,
                                disable_model_invocation,
                                cx,
                            )
                            .await
                        }
                        None => Err(anyhow!("The project for this scope is no longer open.")),
                    }
                }
            };

            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(_) => {
                        this.mode = Mode::List;
                        this.error = None;
                        // A skill re-created under the same name must not stay
                        // hidden from an earlier delete of that name.
                        this.hidden_deleted.retain(|path| {
                            path.file_name().and_then(|file_name| file_name.to_str())
                                != Some(created_name.as_str())
                        });
                        this.after_mutation(cx);
                        this.reset_scroll();
                        this.focus_handle.focus(window, cx);
                    }
                    Err(error) => {
                        if let Mode::Form(form) = &mut this.mode {
                            form.saving = false;
                            form.error = Some(error.to_string().into());
                            form.name_editor
                                .update(cx, |editor, _cx| editor.set_read_only(false));
                            form.description_editor
                                .update(cx, |editor, _cx| editor.set_read_only(false));
                            form.body_editor
                                .update(cx, |editor, _cx| editor.set_read_only(false));
                        }
                    }
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    fn toggle_disable_model_invocation(&mut self, cx: &mut Context<Self>) {
        if let Mode::Form(form) = &mut self.mode {
            if form.saving {
                return;
            }
            form.disable_model_invocation = !form.disable_model_invocation;
        }
        cx.notify();
    }

    fn set_scope(&mut self, scope: SkillScope, cx: &mut Context<Self>) {
        if let Mode::Form(form) = &mut self.mode {
            if form.saving {
                return;
            }
            form.scope = scope;
        }
        cx.notify();
    }

    fn open_skill(
        &mut self,
        skill_file_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            self.error = Some("No workspace is available to open the skill.".into());
            cx.notify();
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace
                .open_abs_path(
                    skill_file_path,
                    OpenOptions {
                        focus: Some(true),
                        ..Default::default()
                    },
                    window,
                    cx,
                )
                .detach_and_log_err(cx);
        });
        self.dismiss(cx);
    }

    fn copy_share_link(&mut self, skill: Skill, location: SkillLocation, cx: &mut Context<Self>) {
        let project = self.project.clone();
        let fs = self.fs.clone();
        let directory_path = skill.directory_path.clone();
        let skill_file_path = skill.skill_file_path.clone();
        cx.spawn(async move |this, cx| {
            let content = match location {
                SkillLocation::BuiltIn => return,
                SkillLocation::LocalGlobal => fs.load(&skill_file_path).await,
                SkillLocation::RemoteGlobal => {
                    let files = cx.update(|cx| agent::GlobalSkillFiles::for_project(&project, cx));
                    files.load(&skill_file_path, cx).await
                }
                SkillLocation::Project => project
                    .update(cx, |project, cx| {
                        project.open_local_buffer(&skill_file_path, cx)
                    })
                    .await
                    .map(|buffer| buffer.read_with(cx, |buffer, _| buffer.text())),
            };

            let update = match content {
                Ok(content) => {
                    let link = encode_skill_share_link(&content);
                    this.update(cx, |this, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(link));
                        this.last_copied = Some(directory_path);
                        this.error = None;
                        cx.notify();
                    })
                }
                Err(error) => this.update(cx, |this, cx| {
                    this.error = Some(
                        format!(
                            "Failed to read {} for sharing: {error:#}",
                            skill_file_path.display()
                        )
                        .into(),
                    );
                    cx.notify();
                }),
            };
            update.log_err();
        })
        .detach();
    }

    fn delete_skill(
        &mut self,
        skill: Skill,
        location: SkillLocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let directory_path = skill.directory_path.clone();
        if !self.hidden_deleted.insert(directory_path.clone()) {
            return;
        }
        self.error = None;
        cx.notify();

        let project = self.project.clone();
        let fs = self.fs.clone();
        let name = skill.name.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = match location {
                SkillLocation::BuiltIn => Ok(()),
                SkillLocation::LocalGlobal => fs
                    .trash(
                        &directory_path,
                        RemoveOptions {
                            recursive: true,
                            ignore_if_not_exists: true,
                        },
                    )
                    .await
                    .map(|_| ()),
                SkillLocation::RemoteGlobal => {
                    let trash_task = cx.update(|_window, cx| {
                        agent::trash_remote_global_skill(&project, &directory_path, cx)
                    });
                    match trash_task {
                        Ok(task) => task.await,
                        Err(error) => Err(error),
                    }
                }
                SkillLocation::Project => {
                    let project_path = project.read_with(cx, |project, cx| {
                        project.project_path_for_absolute_path(&directory_path, cx)
                    });
                    match project_path {
                        Some(project_path) => {
                            let trash_task = project.update(cx, |project, cx| {
                                let entry_id = project
                                    .entry_for_path(&project_path, cx)
                                    .map(|entry| entry.id);
                                // A missing entry means it was already deleted outside Zed.
                                entry_id.and_then(|entry_id| project.trash_entry(entry_id, cx))
                            });
                            match trash_task {
                                Some(task) => task.await.map(|_| ()),
                                None => Ok(()),
                            }
                        }
                        None => Err(anyhow!(
                            "The skill directory is outside the project's worktrees."
                        )),
                    }
                }
            };

            this.update_in(cx, |this, _window, cx| {
                match result {
                    Ok(()) => this.after_mutation(cx),
                    Err(error) => {
                        this.hidden_deleted.remove(&directory_path);
                        this.error = Some(format!("Failed to delete \"{name}\": {error:#}").into());
                    }
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.prune_hidden_deleted(cx);
        if let Some(hook) = cx.try_global::<SkillsUpdatedHook>() {
            let hook = hook.0.clone();
            hook(cx);
        }
        if self.needs_fallback(cx) {
            self.load_fallback(cx);
        }
        cx.notify();
    }

    fn render_list(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let global_skills = self.filter_hidden(self.global_skills(cx));
        let project_groups = self
            .project_skill_groups(cx)
            .into_iter()
            .map(|(name, skills)| (name, self.filter_hidden(skills)))
            .filter(|(_, skills)| !skills.is_empty())
            .collect::<Vec<_>>();
        let builtin_skills = agent_skills::builtin_skills();

        let has_installed_skills = !global_skills.is_empty() || !project_groups.is_empty();

        let mut sections = Vec::new();
        if !global_skills.is_empty() {
            let subtitle = self
                .global_skills_are_remote(cx)
                .then(|| self.project.read(cx).remote_connection_options(cx))
                .flatten()
                .map(|options| SharedString::from(format!("on {}", options.display_name())));
            sections.push(self.render_section(
                "Global".into(),
                subtitle,
                &global_skills,
                if self.global_skills_are_remote(cx) {
                    SkillLocation::RemoteGlobal
                } else {
                    SkillLocation::LocalGlobal
                },
                cx,
            ));
        }
        for (name, skills) in &project_groups {
            sections.push(self.render_section(
                format!("Project · {name}").into(),
                None,
                skills,
                SkillLocation::Project,
                cx,
            ));
        }
        if !builtin_skills.is_empty() {
            sections.push(self.render_section(
                "Built-in".into(),
                Some("Shipped with Zed".into()),
                &builtin_skills,
                SkillLocation::BuiltIn,
                cx,
            ));
        }

        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .when_some(self.error.clone(), |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .when(self.loading_fallback && !has_installed_skills, |this| {
                this.child(
                    Label::new("Loading skills…")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when(!self.loading_fallback && !has_installed_skills, |this| {
                this.child(
                    Label::new("No global or project skills yet. Create one to get started.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .children(sections)
            .into_any_element()
    }

    fn render_section(
        &self,
        title: SharedString,
        subtitle: Option<SharedString>,
        skills: &[Skill],
        location: SkillLocation,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut rows = Vec::new();
        for (index, skill) in skills.iter().enumerate() {
            rows.push(self.render_skill_row(skill, location, cx));
            if index + 1 < skills.len() {
                rows.push(Divider::horizontal().into_any_element());
            }
        }

        v_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .child(h_flex().gap_2().child(Label::new(title)).when_some(
                subtitle,
                |this, subtitle| {
                    this.child(
                        Label::new(subtitle)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                },
            ))
            .child(v_flex().w_full().min_w_0().children(rows))
            .into_any_element()
    }

    fn render_skill_row(
        &self,
        skill: &Skill,
        location: SkillLocation,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let built_in = matches!(location, SkillLocation::BuiltIn);
        let group = format!("skill-{}", skill.directory_path.display());
        let copied = self.last_copied.as_deref() == Some(skill.directory_path.as_path());
        let warning = skill.load_warnings.first().map(|warning| warning.message());

        let (share_icon, share_color) = if copied {
            (IconName::Check, Color::Success)
        } else {
            (IconName::Link, Color::Muted)
        };

        let title = h_flex()
            .gap_1()
            .min_w_0()
            .child(Label::new(skill.name.clone()))
            .when_some(warning, |this, warning| {
                this.child(
                    h_flex()
                        .id(SharedString::from(format!(
                            "warning-{}",
                            skill.directory_path.display()
                        )))
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::XSmall)
                                .color(Color::Warning),
                        )
                        .tooltip(Tooltip::text(warning)),
                )
            });

        let actions = h_flex()
            .gap_1()
            .when(!built_in, |this| {
                let skill = skill.clone();
                let location = location;
                this.child(
                    IconButton::new(
                        SharedString::from(format!("share-{}", skill.directory_path.display())),
                        share_icon,
                    )
                    .tab_index(0_isize)
                    .shape(ui::IconButtonShape::Square)
                    .icon_size(IconSize::Small)
                    .icon_color(share_color)
                    .tooltip(Tooltip::text("Copy Share Link"))
                    .visible_on_hover(&group)
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        this.copy_share_link(skill.clone(), location, cx);
                    })),
                )
            })
            .when(!built_in, |this| {
                let skill = skill.clone();
                let location = location;
                this.child(
                    IconButton::new(
                        SharedString::from(format!("delete-{}", skill.directory_path.display())),
                        IconName::Trash,
                    )
                    .tab_index(0_isize)
                    .shape(ui::IconButtonShape::Square)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Delete Skill"))
                    .visible_on_hover(&group)
                    .on_click(cx.listener(move |_this, _, window, cx| {
                        let skill = skill.clone();
                        let prompt = format!("Delete the skill \"{}\"?", skill.name);
                        let detail = format!(
                            "This will move {} to the trash.",
                            skill.directory_path.display()
                        );
                        let answer = window.prompt(
                            PromptLevel::Info,
                            &prompt,
                            Some(&detail),
                            &["Delete", "Cancel"],
                            cx,
                        );
                        let location = location;
                        cx.spawn_in(window, async move |this, cx| {
                            if answer.await != Ok(0) {
                                return;
                            }
                            this.update_in(cx, |this, window, cx| {
                                this.delete_skill(skill, location, window, cx);
                            })
                            .log_err();
                        })
                        .detach();
                    })),
                )
            })
            .when(!built_in, |this| {
                let skill_file_path = skill.skill_file_path.clone();
                this.child(
                    Button::new(
                        SharedString::from(format!("open-{}", skill.directory_path.display())),
                        "Open",
                    )
                    .style(ButtonStyle::OutlinedGhost)
                    .size(ButtonSize::Medium)
                    .tab_index(0_isize)
                    .end_icon(
                        Icon::new(IconName::ArrowUpRight)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_skill(skill_file_path.clone(), window, cx);
                    })),
                )
            })
            .when(built_in, |this| {
                this.child(
                    Label::new("Read-only")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
            });

        h_flex()
            .group(group)
            .w_full()
            .min_w_0()
            .justify_between()
            .gap_4()
            .py_2()
            .child(
                v_flex().gap_0p5().min_w_0().flex_1().child(title).child(
                    Label::new(skill.description.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .line_clamp(5),
                ),
            )
            .child(actions)
            .into_any_element()
    }

    fn render_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let (name_editor, description_editor, body_editor, disable_model_invocation, scope) =
            match &self.mode {
                Mode::Form(form) => (
                    form.name_editor.clone(),
                    form.description_editor.clone(),
                    form.body_editor.clone(),
                    form.disable_model_invocation,
                    form.scope,
                ),
                Mode::List => return gpui::Empty.into_any_element(),
            };
        let error = match &self.mode {
            Mode::Form(form) => form.error.clone(),
            Mode::List => None,
        };
        let saving = matches!(&self.mode, Mode::Form(form) if form.saving);

        let scopes = self.available_scopes(cx);
        let toggle_state: ToggleState = disable_model_invocation.into();

        v_flex()
            .w_full()
            .min_w_0()
            .gap_5()
            .child(render_editor_field("Name", &name_editor, false, cx))
            .child(render_editor_field(
                "Description",
                &description_editor,
                false,
                cx,
            ))
            .child(render_editor_field("Body", &body_editor, true, cx))
            .child(self.render_scope_selector(&scopes, scope, window, cx))
            .child(
                SwitchField::new(
                    "disable-model-invocation",
                    Some("Disable model invocation"),
                    Some(
                        "Hide this skill from the model's catalog. It can still be invoked via \
                         slash command."
                            .into(),
                    ),
                    toggle_state,
                    cx.listener(|this, _state: &ToggleState, _window, cx| {
                        this.toggle_disable_model_invocation(cx);
                    }),
                )
                .disabled(saving),
            )
            .when_some(error, |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .into_any_element()
    }

    fn render_scope_selector(
        &self,
        scopes: &[(SkillScope, SharedString)],
        selected: SkillScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected_label = scopes
            .iter()
            .find(|(scope, _)| *scope == selected)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| "Global".into());
        let dialog = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
            for (scope, label) in scopes.iter().cloned() {
                let is_selected = scope == selected;
                let dialog = dialog.clone();
                menu.push_item(
                    ui::ContextMenuEntry::new(label)
                        .toggleable(IconPosition::End, is_selected)
                        .handler(move |_window, cx| {
                            dialog
                                .update(cx, |this, cx| this.set_scope(scope, cx))
                                .log_err();
                        }),
                );
            }
            menu
        });

        v_flex()
            .gap_1()
            .child(Label::new("Scope").size(LabelSize::Small))
            .child(
                DropdownMenu::new("skill-scope-selector", selected_label, menu)
                    .style(DropdownStyle::Outlined)
                    .trigger_size(ButtonSize::Compact)
                    .full_width(true)
                    .aria_label("Skill scope")
                    .disabled(matches!(&self.mode, Mode::Form(form) if form.saving)),
            )
            .into_any_element()
    }

    fn render_header(&self) -> ModalHeader {
        match &self.mode {
            Mode::List => ModalHeader::new().headline("Skills"),
            Mode::Form(_) => ModalHeader::new().headline("New Skill"),
        }
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> ModalFooter {
        let cancel_binding = KeyBinding::for_action_in(&menu::Cancel, &self.focus_handle, cx)
            .map(|key_binding| key_binding.size(rems_from_px(12_f32)));

        match &self.mode {
            Mode::List => ModalFooter::new()
                .start_slot(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("refresh-skills", "Refresh")
                                .style(ButtonStyle::OutlinedGhost)
                                .start_icon(
                                    Icon::new(IconName::RotateCw)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                        )
                        .child(
                            Button::new("create-skill", "Create Skill")
                                .style(ButtonStyle::Outlined)
                                .start_icon(
                                    Icon::new(IconName::Plus)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_form(window, cx);
                                })),
                        ),
                )
                .end_slot(
                    h_flex().gap_2().child(
                        Button::new("close-configure-skills", "Done")
                            .key_binding(cancel_binding)
                            .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                    ),
                ),
            Mode::Form(form) => ModalFooter::new().end_slot(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("cancel-skill-form", "Cancel")
                            .key_binding(cancel_binding)
                            .disabled(form.saving)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.go_back(window, cx);
                            })),
                    )
                    .child(
                        Button::new("save-skill-form", "Create Skill")
                            .style(ButtonStyle::Filled)
                            .disabled(form.saving)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_form(window, cx);
                            })),
                    ),
            ),
        }
    }
}

impl ModalView for ConfigureSkillsDialog {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> DismissDecision {
        // Zed Vela: the dialog is dismissed explicitly, so clicking outside of it
        // doesn't close it.
        DismissDecision::Dismiss(self.dismissed)
    }

    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Focusable for ConfigureSkillsDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<DismissEvent> for ConfigureSkillsDialog {}

impl Render for ConfigureSkillsDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header();
        let footer = self.render_footer(cx);
        let is_form = matches!(&self.mode, Mode::Form(_));
        let body = if is_form {
            self.render_form(window, cx)
        } else {
            self.render_list(cx)
        };

        div()
            .elevation_3(cx)
            .w(rems(52.))
            .key_context("ConfigureSkillsDialog")
            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                this.focus_handle.focus(window, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                if matches!(&this.mode, Mode::Form(form) if form.saving) {
                    return;
                }

                if matches!(&this.mode, Mode::List) {
                    this.dismiss(cx);
                } else {
                    this.go_back(window, cx);
                }
            }))
            .child(
                Modal::new("configure-skills", None)
                    .header(header)
                    .child(
                        div()
                            .id("configure-skills-scroll")
                            .w_full()
                            .min_w_0()
                            .max_h(vh(0.7, window))
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .p(DynamicSpacing::Base12.px(cx))
                            .child(body),
                    )
                    .footer(footer),
            )
    }
}

fn single_line_editor(
    placeholder: &str,
    window: &mut Window,
    cx: &mut Context<ConfigureSkillsDialog>,
) -> Entity<Editor> {
    let placeholder = placeholder.to_string();
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_placeholder_text(placeholder.as_str(), window, cx);
        editor
    })
}

fn render_editor_field(
    title: &'static str,
    editor: &Entity<Editor>,
    multiline: bool,
    cx: &App,
) -> AnyElement {
    let colors = cx.theme().colors();
    let focus_handle = editor.focus_handle(cx).tab_index(0).tab_stop(true);
    let container = if multiline {
        v_flex().w_full().min_w_0().h(px(220.)).px_2().py_1()
    } else {
        v_flex().w_full().min_w_0().h_8().px_2()
    };

    v_flex()
        .gap_1()
        .child(Label::new(title).size(LabelSize::Small))
        .child(
            container
                .rounded_md()
                .border_2()
                .border_color(colors.border)
                .bg(colors.editor_background)
                .track_focus(&focus_handle)
                .focus(|style| style.border_color(colors.border_focused))
                .child(editor.clone()),
        )
        .into_any_element()
}

async fn write_skill_to_worktree(
    project: &Entity<Project>,
    worktree: &Entity<Worktree>,
    name: &str,
    description: &str,
    body: &str,
    disable_model_invocation: bool,
    cx: &mut gpui::AsyncApp,
) -> Result<PathBuf> {
    let skills_dir = RelPath::from_unix_str(project_skills_relative_path())?;
    let skill_dir = skills_dir.join(RelPath::from_unix_str(name)?);
    let skill_file_path = skill_dir.join(RelPath::from_unix_str(SKILL_FILE_NAME)?);
    let skill_dir_abs_path = worktree.read_with(cx, |worktree, _| worktree.absolutize(&skill_dir));

    let Some(host_check) = project.read_with(cx, |project, cx| {
        project.host_path_is_dir(&skill_dir_abs_path, cx)
    }) else {
        anyhow::bail!("You can't create skills in a project someone shared with you.");
    };
    let existing_is_dir = host_check.await.with_context(|| {
        format!(
            "failed to check whether {} already exists",
            skill_dir_abs_path.display()
        )
    })?;
    if let Some(is_dir) = existing_is_dir {
        return Err(existing_skill_path_error(name, &skill_dir_abs_path, is_dir));
    }

    let content = format_skill_file(name, description, body, disable_model_invocation)?;
    let skill_file_abs_path =
        worktree.read_with(cx, |worktree, _| worktree.absolutize(&skill_file_path));
    worktree
        .update(cx, |worktree, cx| {
            worktree.create_entry(
                skill_file_path.as_rel_path().into(),
                false,
                Some(content.into_bytes()),
                cx,
            )
        })
        .await
        .with_context(|| format!("failed to write {}", skill_file_abs_path.display()))?;

    Ok(skill_file_abs_path)
}
