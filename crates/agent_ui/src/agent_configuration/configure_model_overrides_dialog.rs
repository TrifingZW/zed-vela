//! Zed Vela: per-model token limit overrides for the native agent.
//!
//! This dialog edits `language_models.model_overrides` without replacing any
//! provider model configuration. It is opened from the agent panel, like the
//! independent model and skills configuration dialogs.

use std::sync::Arc;

use collections::{BTreeMap, HashMap, HashSet};
use editor::{Editor, EditorEvent};
use fs::Fs;
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    ReadGlobal, ScrollHandle, SharedString, Subscription, Window, prelude::*,
};
use language_model::{
    IconOrSvg, LanguageModel, LanguageModelId, LanguageModelOverrides, LanguageModelProviderId,
    LanguageModelRegistry,
};
use settings::{LanguageModelOverrideContent, SettingsStore};
use ui::{
    Button, ButtonSize, ButtonStyle, Divider, DividerColor, Icon, IconName, IconSize, KeyBinding,
    Label, LabelSize, Modal, ModalFooter, ModalHeader, prelude::*,
};
use workspace::{DismissDecision, ModalView, Workspace};

type ModelKey = (LanguageModelProviderId, LanguageModelId);

const PROVIDER_MODEL_PAGE_SIZE: usize = 40;

#[derive(Clone)]
enum Mode {
    Providers,
    Provider(LanguageModelProviderId),
}

#[derive(Clone, Copy)]
enum LimitField {
    MaxTokenCount,
    MaxInputTokens,
    MaxOutputTokens,
}

struct ModelOverrideInputs {
    max_token_count: Entity<Editor>,
    max_input_tokens: Entity<Editor>,
    max_output_tokens: Entity<Editor>,
    _subscriptions: Vec<Subscription>,
}

struct ModelRow {
    key: ModelKey,
    model_name: SharedString,
    model_id: SharedString,
    defaults: (Option<u64>, Option<u64>, Option<u64>),
    overrides: LanguageModelOverrides,
    effective_input_capacity: Option<u64>,
}

struct ProviderSummary {
    provider_id: LanguageModelProviderId,
    provider_name: SharedString,
    provider_icon: IconOrSvg,
    override_count: usize,
}

pub(crate) struct ConfigureModelOverridesDialog {
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    mode: Mode,
    provider_model_limit: usize,
    search: Entity<Editor>,
    inputs: HashMap<ModelKey, ModelOverrideInputs>,
    error: Option<SharedString>,
    inputs_dirty: bool,
    dismissed: bool,
    _subscriptions: Vec<Subscription>,
}

impl ConfigureModelOverridesDialog {
    pub fn register(
        workspace: &mut Workspace,
        _window: Option<&mut Window>,
        _cx: &mut Context<Workspace>,
    ) {
        workspace.register_action(
            |workspace, _: &zed_actions::agent::ConfigureModelOverrides, window, cx| {
                workspace.toggle_modal(window, cx, |window, cx| Self::new(window, cx));
            },
        );
    }

    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let search = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search providers", window, cx);
            editor
        });
        let search_subscription =
            cx.subscribe_in(&search, window, |this, _, event: &EditorEvent, _, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    this.inputs_dirty = true;
                    cx.notify();
                }
            });

        let registry = LanguageModelRegistry::global(cx);
        let registry_subscription = cx.subscribe(&registry, |this, _, _event, cx| {
            this.inputs_dirty = true;
            cx.notify();
        });
        let settings_subscription = cx.observe_global_in::<SettingsStore>(window, |this, _, cx| {
            this.inputs_dirty = true;
            cx.notify();
        });

        Self {
            focus_handle,
            scroll_handle: ScrollHandle::new(),
            mode: Mode::Providers,
            provider_model_limit: PROVIDER_MODEL_PAGE_SIZE,
            search,
            inputs: HashMap::default(),
            error: None,
            inputs_dirty: true,
            dismissed: false,
            _subscriptions: vec![
                search_subscription,
                registry_subscription,
                settings_subscription,
            ],
        }
    }

    fn open_provider(
        &mut self,
        provider_id: LanguageModelProviderId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mode = Mode::Provider(provider_id);
        self.provider_model_limit = PROVIDER_MODEL_PAGE_SIZE;
        self.error = None;
        self.inputs_dirty = true;
        self.search.update(cx, |editor, cx| {
            editor.set_text("", window, cx);
            editor.set_placeholder_text("Search models", window, cx);
        });
        self.scroll_handle.set_offset(gpui::Point {
            x: px(0.0),
            y: px(0.0),
        });
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_pending(cx);
        if self.error.is_some() {
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }

        self.mode = Mode::Providers;
        self.provider_model_limit = PROVIDER_MODEL_PAGE_SIZE;
        self.error = None;
        self.inputs_dirty = true;
        self.search.update(cx, |editor, cx| {
            editor.set_text("", window, cx);
            editor.set_placeholder_text("Search providers", window, cx);
        });
        self.scroll_handle.set_offset(gpui::Point {
            x: px(0.0),
            y: px(0.0),
        });
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn show_more(&mut self, cx: &mut Context<Self>) {
        self.provider_model_limit = self
            .provider_model_limit
            .saturating_add(PROVIDER_MODEL_PAGE_SIZE);
        self.inputs_dirty = true;
        cx.notify();
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_pending(cx);
        if self.error.is_some() {
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }

        self.dismissed = true;
        cx.emit(DismissEvent);
    }

    fn commit_pending(&mut self, cx: &mut Context<Self>) {
        let pending = self
            .inputs
            .iter()
            .flat_map(|(key, inputs)| {
                [
                    (
                        key.clone(),
                        LimitField::MaxTokenCount,
                        inputs.max_token_count.clone(),
                    ),
                    (
                        key.clone(),
                        LimitField::MaxInputTokens,
                        inputs.max_input_tokens.clone(),
                    ),
                    (
                        key.clone(),
                        LimitField::MaxOutputTokens,
                        inputs.max_output_tokens.clone(),
                    ),
                ]
            })
            .collect::<Vec<_>>();

        for (key, field, editor) in pending {
            self.commit_field(&key, field, &editor, cx);
        }
    }

    fn commit_field(
        &mut self,
        key: &ModelKey,
        field: LimitField,
        editor: &Entity<Editor>,
        cx: &mut Context<Self>,
    ) {
        let value = match parse_token_limit(&editor.read(cx).text(cx)) {
            Ok(value) => value,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return;
            }
        };

        let current = LanguageModelRegistry::read_global(cx)
            .model_override_for(&key.0, &key.1)
            .and_then(|overrides| match field {
                LimitField::MaxTokenCount => overrides.max_token_count,
                LimitField::MaxInputTokens => overrides.max_input_tokens,
                LimitField::MaxOutputTokens => overrides.max_output_tokens,
            });
        if value == current {
            return;
        }

        self.error = None;
        write_override(
            key,
            move |content| match field {
                LimitField::MaxTokenCount => content.max_token_count = value,
                LimitField::MaxInputTokens => content.max_input_tokens = value,
                LimitField::MaxOutputTokens => content.max_output_tokens = value,
            },
            cx,
        );
        cx.notify();
    }

    fn reset_model(&mut self, key: &ModelKey, cx: &mut Context<Self>) {
        write_override(
            key,
            |content| {
                content.max_token_count = None;
                content.max_input_tokens = None;
                content.max_output_tokens = None;
            },
            cx,
        );
        self.error = None;
        cx.notify();
    }

    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Mode::Provider(provider_id) = &self.mode else {
            self.inputs.clear();
            return;
        };
        let provider_id = provider_id.clone();
        let query = self.search.read(cx).text(cx).trim().to_lowercase();
        let rows = filter_model_rows(self.provider_model_rows(&provider_id, cx), &query);
        let rows = rows
            .into_iter()
            .take(self.provider_model_limit)
            .collect::<Vec<_>>();
        let mut keys = HashSet::default();

        for row in rows {
            keys.insert(row.key.clone());
            let inputs = self.inputs.entry(row.key.clone()).or_insert_with(|| {
                Self::create_inputs(row.key.clone(), row.overrides, row.defaults, window, cx)
            });

            Self::sync_input(
                &inputs.max_token_count,
                row.overrides.max_token_count,
                row.defaults.0,
                window,
                cx,
            );
            Self::sync_input(
                &inputs.max_input_tokens,
                row.overrides.max_input_tokens,
                row.defaults.1,
                window,
                cx,
            );
            Self::sync_input(
                &inputs.max_output_tokens,
                row.overrides.max_output_tokens,
                row.defaults.2,
                window,
                cx,
            );
        }

        self.inputs.retain(|key, _| keys.contains(key));
    }

    fn create_inputs(
        key: ModelKey,
        overrides: LanguageModelOverrides,
        defaults: (Option<u64>, Option<u64>, Option<u64>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ModelOverrideInputs {
        let (max_token_count, max_token_count_subscription) = Self::create_input(
            key.clone(),
            LimitField::MaxTokenCount,
            overrides.max_token_count,
            defaults.0,
            window,
            cx,
        );
        let (max_input_tokens, max_input_tokens_subscription) = Self::create_input(
            key.clone(),
            LimitField::MaxInputTokens,
            overrides.max_input_tokens,
            defaults.1,
            window,
            cx,
        );
        let (max_output_tokens, max_output_tokens_subscription) = Self::create_input(
            key,
            LimitField::MaxOutputTokens,
            overrides.max_output_tokens,
            defaults.2,
            window,
            cx,
        );

        ModelOverrideInputs {
            max_token_count,
            max_input_tokens,
            max_output_tokens,
            _subscriptions: vec![
                max_token_count_subscription,
                max_input_tokens_subscription,
                max_output_tokens_subscription,
            ],
        }
    }

    fn create_input(
        key: ModelKey,
        field: LimitField,
        value: Option<u64>,
        default: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<Editor>, Subscription) {
        let placeholder = Self::placeholder(default);
        let initial = value.map(|value| value.to_string()).unwrap_or_default();
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(&placeholder, window, cx);
            if !initial.is_empty() {
                editor.set_text(initial, window, cx);
            }
            editor
        });
        let subscription = cx.subscribe_in(
            &editor,
            window,
            move |this, editor, event: &EditorEvent, _, cx| {
                if matches!(event, EditorEvent::Blurred) {
                    this.commit_field(&key, field, editor, cx);
                }
            },
        );
        (editor, subscription)
    }

    fn sync_input(
        editor: &Entity<Editor>,
        value: Option<u64>,
        default: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = Self::placeholder(default);
        let is_focused = editor.read(cx).focus_handle(cx).is_focused(window);
        editor.update(cx, |editor, cx| {
            editor.set_placeholder_text(&placeholder, window, cx);
            if is_focused {
                return;
            }

            let desired = value.map(|value| value.to_string()).unwrap_or_default();
            if editor.text(cx) != desired {
                editor.set_text(desired, window, cx);
            }
        });
    }

    fn placeholder(default: Option<u64>) -> String {
        match default {
            Some(value) => format!("Inherit: {}", crate::humanize_token_count(value)),
            None => "Inherit: unlimited".to_string(),
        }
    }

    fn provider_summaries(&self, cx: &App) -> Vec<ProviderSummary> {
        let registry = LanguageModelRegistry::read_global(cx);
        let mut providers: BTreeMap<LanguageModelProviderId, ProviderSummary> = BTreeMap::default();

        for provider in registry.visible_providers() {
            let provider_id = provider.id();
            providers
                .entry(provider_id.clone())
                .or_insert_with(|| ProviderSummary {
                    provider_id,
                    provider_name: provider.name().0,
                    provider_icon: provider.icon(),
                    override_count: 0,
                });
        }

        for (provider_id, _) in registry.model_overrides().keys() {
            let entry = providers.entry(provider_id.clone()).or_insert_with(|| {
                let provider = registry.provider(provider_id);
                ProviderSummary {
                    provider_id: provider_id.clone(),
                    provider_name: provider
                        .as_ref()
                        .map(|provider| provider.name().0)
                        .unwrap_or_else(|| provider_id.0.clone()),
                    provider_icon: provider
                        .as_ref()
                        .map(|provider| provider.icon())
                        .unwrap_or_default(),
                    override_count: 0,
                }
            });
            entry.override_count += 1;
        }

        providers.into_values().collect()
    }

    fn provider_model_rows(
        &self,
        provider_id: &LanguageModelProviderId,
        cx: &App,
    ) -> Vec<ModelRow> {
        let registry = LanguageModelRegistry::read_global(cx);
        let mut rows = Vec::new();
        let mut listed = HashSet::default();

        for model in registry.provided_models_without_overrides(provider_id, cx) {
            let overrides = registry
                .model_override_for(provider_id, &model.id)
                .unwrap_or_default();
            let mut effective = model.clone();
            effective.apply_overrides(overrides);
            listed.insert(model.id.clone());
            rows.push(ModelRow {
                key: (provider_id.clone(), model.id.clone()),
                model_name: model.name().0.clone(),
                model_id: model.id.0.clone(),
                defaults: (
                    Some(model.max_token_count),
                    Some(model.max_input_tokens),
                    model.max_output_tokens,
                ),
                overrides,
                effective_input_capacity: Some(input_capacity(&effective)),
            });
        }

        for ((override_provider_id, model_id), overrides) in registry.model_overrides() {
            if override_provider_id != provider_id || listed.contains(model_id) {
                continue;
            }
            rows.push(ModelRow {
                key: (provider_id.clone(), model_id.clone()),
                model_name: model_id.0.clone(),
                model_id: model_id.0.clone(),
                defaults: (None, None, None),
                overrides: *overrides,
                effective_input_capacity: None,
            });
        }

        rows
    }

    fn filter_provider_summaries(
        &self,
        rows: Vec<ProviderSummary>,
        cx: &App,
    ) -> Vec<ProviderSummary> {
        let query = self.search.read(cx).text(cx).trim().to_lowercase();
        if query.is_empty() {
            return rows;
        }

        rows.into_iter()
            .filter(|provider| {
                provider
                    .provider_name
                    .as_ref()
                    .to_lowercase()
                    .contains(&query)
                    || provider
                        .provider_id
                        .0
                        .as_ref()
                        .to_lowercase()
                        .contains(&query)
            })
            .collect()
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.search.read(cx).text(cx).trim().to_lowercase();
        let content = match &self.mode {
            Mode::Providers => {
                let rows = self.filter_provider_summaries(self.provider_summaries(cx), cx);
                self.render_provider_list(rows, cx)
            }
            Mode::Provider(provider_id) => {
                let rows = filter_model_rows(self.provider_model_rows(provider_id, cx), &query);
                self.render_provider_models(rows, cx)
            }
        };

        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .child(
                Label::new(
                    "Overrides replace the common Agent token limits for a model. \
                     Empty fields inherit the provider's configuration.",
                )
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .child(render_compact_input(&self.search, cx))
            .when_some(self.error.clone(), |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .child(content)
            .into_any_element()
    }

    fn render_provider_list(
        &self,
        providers: Vec<ProviderSummary>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .when(providers.is_empty(), |this| {
                this.child(
                    Label::new("No providers match the current search.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .children(
                providers
                    .into_iter()
                    .map(|provider| self.render_provider_summary(provider, cx))
                    .collect::<Vec<_>>(),
            )
            .into_any_element()
    }

    fn render_provider_summary(
        &self,
        provider: ProviderSummary,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let provider_id = provider.provider_id;
        let icon = match provider.provider_icon {
            IconOrSvg::Svg(path) => Icon::from_external_svg(path),
            IconOrSvg::Icon(name) => Icon::new(name),
        }
        .color(Color::Muted);
        let override_label = match provider.override_count {
            0 => "No overrides".to_string(),
            1 => "1 model overridden".to_string(),
            count => format!("{count} models overridden"),
        };

        h_flex()
            .w_full()
            .min_w_0()
            .justify_between()
            .gap_4()
            .py_1()
            .child(
                h_flex().min_w_0().gap_2().child(icon).child(
                    v_flex()
                        .min_w_0()
                        .gap_0p5()
                        .child(Label::new(provider.provider_name))
                        .child(
                            Label::new(override_label)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                ),
            )
            .child(
                Button::new(format!("open-model-overrides-{}", provider_id.0), "Open")
                    .style(ButtonStyle::OutlinedGhost)
                    .size(ButtonSize::Medium)
                    .end_icon(
                        Icon::new(IconName::ChevronRight)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .tab_index(0isize)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_provider(provider_id.clone(), window, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_provider_models(&self, rows: Vec<ModelRow>, cx: &mut Context<Self>) -> AnyElement {
        let total = rows.len();
        let remaining = total.saturating_sub(self.provider_model_limit);

        v_flex()
            .w_full()
            .min_w_0()
            .gap_3()
            .child(
                Label::new(format!("{total} models"))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
            .when(total == 0, |this| {
                this.child(
                    Label::new("No models match the current search.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .children(
                rows.into_iter()
                    .take(self.provider_model_limit)
                    .map(|model| self.render_model(model, cx))
                    .collect::<Vec<_>>(),
            )
            .when(remaining > 0, |this| {
                this.child(
                    Button::new(
                        "show-more-model-overrides",
                        format!("Show {} more", remaining.min(PROVIDER_MODEL_PAGE_SIZE)),
                    )
                    .style(ButtonStyle::OutlinedGhost)
                    .on_click(cx.listener(|this, _, _, cx| this.show_more(cx))),
                )
            })
            .into_any_element()
    }

    fn render_model(&self, model: ModelRow, cx: &mut Context<Self>) -> AnyElement {
        let Some(inputs) = self.inputs.get(&model.key) else {
            return div().into_any_element();
        };

        let key = model.key.clone();
        let has_override = !model.overrides.is_empty();

        v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .gap_2()
                    .child(
                        v_flex()
                            .min_w_0()
                            .gap_0p5()
                            .child(Label::new(model.model_name))
                            .child(
                                Label::new(model.model_id)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .when(has_override, |this| {
                        let key = key.clone();
                        this.child(
                            Button::new(
                                format!("reset-model-override-{}-{}", key.0.0, key.1.0),
                                "Reset",
                            )
                            .style(ButtonStyle::OutlinedGhost)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.reset_model(&key, cx);
                                },
                            )),
                        )
                    }),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .child(render_limit_field(
                        "Context Window",
                        &inputs.max_token_count,
                        model.defaults.0,
                        cx,
                    ))
                    .child(render_limit_field(
                        "Input Limit",
                        &inputs.max_input_tokens,
                        model.defaults.1,
                        cx,
                    ))
                    .child(render_limit_field(
                        "Max Output Tokens",
                        &inputs.max_output_tokens,
                        model.defaults.2,
                        cx,
                    )),
            )
            .child(
                Label::new(match model.effective_input_capacity {
                    Some(capacity) => format!(
                        "Effective input capacity: {}",
                        crate::humanize_token_count(capacity)
                    ),
                    None => "This model is not currently offered by its provider.".to_string(),
                })
                .size(LabelSize::XSmall)
                .color(Color::Muted),
            )
            .child(Divider::horizontal().color(DividerColor::BorderFaded))
            .into_any_element()
    }

    fn render_header(&self, cx: &App) -> ModalHeader {
        match &self.mode {
            Mode::Providers => ModalHeader::new().headline("Model Overrides"),
            Mode::Provider(provider_id) => {
                let provider_name = LanguageModelRegistry::read_global(cx)
                    .provider(provider_id)
                    .map(|provider| provider.name().0)
                    .unwrap_or_else(|| provider_id.0.clone());
                ModalHeader::new().headline(provider_name)
            }
        }
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> ModalFooter {
        let cancel_binding = KeyBinding::for_action_in(&menu::Cancel, &self.focus_handle, cx);

        match &self.mode {
            Mode::Providers => ModalFooter::new().end_slot(
                h_flex().gap_2().child(
                    Button::new("close-model-overrides", "Done")
                        .key_binding(cancel_binding)
                        .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx))),
                ),
            ),
            Mode::Provider(_) => ModalFooter::new().end_slot(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("back-from-model-overrides", "Back")
                            .style(ButtonStyle::OutlinedGhost)
                            .key_binding(cancel_binding)
                            .on_click(cx.listener(|this, _, window, cx| this.go_back(window, cx))),
                    )
                    .child(
                        Button::new("close-model-overrides", "Done")
                            .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx))),
                    ),
            ),
        }
    }
}

impl ModalView for ConfigureModelOverridesDialog {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> DismissDecision {
        // The dialog is dismissed explicitly; clicking outside leaves it open.
        DismissDecision::Dismiss(self.dismissed)
    }

    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Focusable for ConfigureModelOverridesDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<DismissEvent> for ConfigureModelOverridesDialog {}

impl Render for ConfigureModelOverridesDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.inputs_dirty {
            self.sync_inputs(window, cx);
            self.inputs_dirty = false;
        }

        let header = self.render_header(cx);
        let footer = self.render_footer(cx);
        let body = self.render_body(cx);

        div()
            .elevation_3(cx)
            .w(rems(60.))
            .key_context("ConfigureModelOverridesDialog")
            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                this.focus_handle.focus(window, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                if matches!(this.mode, Mode::Providers) {
                    this.dismiss(window, cx);
                } else {
                    this.go_back(window, cx);
                }
            }))
            .child(
                Modal::new("configure-model-overrides", None)
                    .header(header)
                    .child(
                        div()
                            .id("configure-model-overrides-scroll")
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

fn render_limit_field(
    title: &'static str,
    editor: &Entity<Editor>,
    default: Option<u64>,
    cx: &App,
) -> AnyElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(Label::new(title).size(LabelSize::Small))
        .child(
            Label::new(ConfigureModelOverridesDialog::placeholder(default))
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        )
        .child(render_compact_input(editor, cx))
        .into_any_element()
}

fn render_compact_input(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors();
    let focus_handle = editor.focus_handle(cx).tab_index(0).tab_stop(true);
    h_flex()
        .w_full()
        .min_w_0()
        .h_8()
        .px_2()
        .rounded_md()
        .border_2()
        .border_color(colors.border)
        .bg(colors.editor_background)
        .track_focus(&focus_handle)
        .focus(|style| style.border_color(colors.border_focused))
        .child(editor.clone())
}

fn input_capacity(model: &LanguageModel) -> u64 {
    model.max_input_tokens.min(
        model
            .max_token_count
            .saturating_sub(model.max_output_tokens.unwrap_or(0)),
    )
}

fn filter_model_rows(mut rows: Vec<ModelRow>, query: &str) -> Vec<ModelRow> {
    if query.is_empty() {
        return rows;
    }

    rows.retain(|model| {
        model.model_name.as_ref().to_lowercase().contains(query)
            || model.model_id.as_ref().to_lowercase().contains(query)
    });
    rows
}

fn parse_token_limit(text: &str) -> Result<Option<u64>, SharedString> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }

    let value = text
        .parse::<u64>()
        .map_err(|_| SharedString::from("Token limits must be whole numbers."))?;
    if value == 0 {
        return Err("Token limits must be greater than zero.".into());
    }
    Ok(Some(value))
}

fn write_override(
    key: &ModelKey,
    update: impl Send + 'static + FnOnce(&mut LanguageModelOverrideContent),
    cx: &mut App,
) {
    let provider_id: Arc<str> = Arc::from(key.0.0.as_ref());
    let model_id: Arc<str> = Arc::from(key.1.0.as_ref());

    SettingsStore::global(cx).update_settings_file(<dyn Fs>::global(cx), move |settings, _| {
        let language_models = settings.language_models.get_or_insert_default();
        let should_clear = {
            let overrides = language_models.model_overrides.get_or_insert_default();
            let models = overrides.entry(provider_id.clone()).or_default();
            let content = models.entry(model_id.clone()).or_default();
            update(content);

            if content == &LanguageModelOverrideContent::default() {
                models.remove(&model_id);
            }
            if models.is_empty() {
                overrides.remove(&provider_id);
            }
            overrides.is_empty()
        };

        if should_clear {
            language_models.model_overrides = None;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_limit_parsing_accepts_empty_and_positive_values() {
        assert_eq!(parse_token_limit("  "), Ok(None));
        assert_eq!(parse_token_limit("32000"), Ok(Some(32_000)));
    }

    #[test]
    fn token_limit_parsing_rejects_zero_and_non_numbers() {
        assert!(parse_token_limit("0").is_err());
        assert!(parse_token_limit("32k").is_err());
    }
}
