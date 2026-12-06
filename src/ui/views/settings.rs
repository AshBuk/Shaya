// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Settings View - API keys and configuration

use crate::core::api::list_models;
use crate::core::db;
use crate::core::models::{
    ModelInfo, default_vision_model, models_for_provider, stt_models_for_provider,
};
use crate::core::projects::Project;
use crate::core::state::{
    AiProvider, LIVE_CHUNK_MAX_SECS, LIVE_CHUNK_MIN_SECS, ProviderConfig, Settings, SttProvider,
};
use crate::ui::store::Store;
use adw::prelude::*;
use gtk4::{Box as GtkBox, PolicyType, ScrolledWindow, StringList, gio, glib};
use libadwaita as adw;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const CUSTOM_MODEL: &str = "Custom ID";
const VISION_HINT: &str = "Vision models marked with 👁\u{fe0f}";

/// Model list plus an editable ID, for models the built-in catalog does not have.
#[derive(Clone)]
struct ModelPicker {
    list: adw::ComboRow,
    id: adw::EntryRow,
    ids: Rc<RefCell<Vec<String>>>,
    syncing: Rc<Cell<bool>>,
}

impl ModelPicker {
    fn new(group: &adw::PreferencesGroup, title: &str) -> Self {
        let list = adw::ComboRow::new();
        list.set_title(title);
        let id = adw::EntryRow::new();
        id.set_title(&format!("{title} ID"));
        group.add(&list);
        group.add(&id);
        Self {
            list,
            id,
            ids: Rc::default(),
            syncing: Rc::default(),
        }
    }

    /// Replace the choices without reporting a change.
    fn show(&self, choices: Vec<(String, String)>, current: &str) {
        self.fill(choices, current, true);
    }

    /// Offer only the models a server serves, `current` among them. The ID row is
    /// hidden: there is nothing to type when the server tells what it has.
    fn show_served(&self, ids: Vec<String>, current: &str) {
        let choices = ids.into_iter().map(|id| (id.clone(), id)).collect();
        self.fill(choices, current, false);
    }

    fn fill(&self, choices: Vec<(String, String)>, current: &str, custom: bool) {
        self.syncing.set(true);
        let mut labels: Vec<&str> = choices.iter().map(|(_, label)| label.as_str()).collect();
        if custom {
            labels.push(CUSTOM_MODEL);
        }
        self.id.set_visible(custom);
        self.list.set_model(Some(&StringList::new(&labels)));
        *self.ids.borrow_mut() = choices.into_iter().map(|(id, _)| id).collect();
        self.select(current);
        self.id.set_text(current);
        self.syncing.set(false);
    }

    fn select(&self, current: &str) {
        let ids = self.ids.borrow();
        let idx = ids.iter().position(|id| id == current).unwrap_or(ids.len());
        self.list.set_selected(idx as u32);
    }

    fn connect_changed(&self, on_change: impl Fn(&str) + 'static) {
        let on_change = Rc::new(on_change);

        let picker = self.clone();
        let on_list_change = on_change.clone();
        self.list.connect_selected_notify(move |row| {
            if picker.syncing.get() {
                return;
            }
            let selected = picker.ids.borrow().get(row.selected() as usize).cloned();
            if let Some(id) = selected {
                picker.syncing.set(true);
                picker.id.set_text(&id);
                picker.syncing.set(false);
                on_list_change(&id);
            } else {
                picker.id.grab_focus();
            }
        });

        let picker = self.clone();
        self.id.connect_changed(move |row| {
            let text = row.text();
            let id = text.trim();
            if picker.syncing.get() || id.is_empty() {
                return;
            }
            picker.syncing.set(true);
            picker.select(id);
            picker.syncing.set(false);
            on_change(id);
        });
    }
}

fn labeled(model: &ModelInfo) -> (String, String) {
    let label = if model.supports_vision {
        format!("👁\u{fe0f} {}", model.display_name)
    } else {
        model.display_name.to_string()
    };
    (model.id.to_string(), label)
}

fn llm_choices(provider: AiProvider) -> Vec<(String, String)> {
    models_for_provider(provider).iter().map(labeled).collect()
}

fn vision_choices(provider: AiProvider) -> Vec<(String, String)> {
    models_for_provider(provider)
        .iter()
        .filter(|m| m.supports_vision)
        .map(labeled)
        .collect()
}

fn stt_choices(provider: SttProvider) -> Vec<(String, String)> {
    stt_models_for_provider(provider)
        .iter()
        .map(|m| (m.id.to_string(), m.display_name.to_string()))
        .collect()
}

/// API key and model of the selected provider. Showing another provider
/// fills the rows without writing them back to its config.
#[derive(Clone)]
struct ConfigRows {
    api_key: adw::PasswordEntryRow,
    model: ModelPicker,
    syncing: Rc<Cell<bool>>,
}

impl ConfigRows {
    fn new(group: &adw::PreferencesGroup, key_title: &str, model_title: &str) -> Self {
        let api_key = adw::PasswordEntryRow::new();
        api_key.set_title(key_title);
        group.add(&api_key);
        Self {
            api_key,
            model: ModelPicker::new(group, model_title),
            syncing: Rc::default(),
        }
    }

    fn show(&self, config: &ProviderConfig, choices: Vec<(String, String)>) {
        self.syncing.set(true);
        self.api_key.set_text(&config.api_key);
        self.syncing.set(false);
        self.model.show(choices, &config.model);
    }

    /// Write edits to the config `active` selects, which follows the provider row.
    fn connect_changed(&self, store: &Store, active: fn(&mut Settings) -> &mut ProviderConfig) {
        let store_c = store.clone();
        let syncing = self.syncing.clone();
        self.api_key.connect_changed(move |row| {
            if !syncing.get() {
                store_c.update(|s| active(&mut s.settings).api_key = row.text().to_string());
            }
        });
        let store = store.clone();
        self.model.connect_changed(move |id| {
            store.update(|s| active(&mut s.settings).model = id.to_string());
        });
    }
}

/// Rows of the LLM provider, with those only an OpenAI-compatible server uses
#[derive(Clone)]
struct ServerRows {
    base_url: adw::EntryRow,
    vision: adw::SwitchRow,
    config: ConfigRows,
}

impl ServerRows {
    /// Show the rows for the selected provider and offer its models: a server is asked for its own.
    fn show(&self, store: &Store) {
        let (provider, config) = {
            let settings = &store.state().settings;
            (settings.provider, settings.active_llm().clone())
        };
        let server = provider == AiProvider::OpenAICompatible;
        self.base_url.set_visible(server);
        self.vision.set_visible(server);
        let api_key = &self.config.api_key;
        api_key.set_show_apply_button(server);
        api_key.set_title(if server {
            "API Key (optional)"
        } else {
            "API Key"
        });
        self.config.show(&config, llm_choices(provider));
        if server {
            self.load_models(store);
        } else {
            self.config.model.list.set_subtitle(VISION_HINT);
        }
    }

    /// Ask the server for its models. A reply for a URL that is no longer set is dropped.
    fn load_models(&self, store: &Store) {
        let (base_url, api_key) = {
            let server = &store.state().settings.compatible;
            (server.base_url.clone(), server.config.api_key.clone())
        };
        let list = &self.config.model.list;
        list.set_subtitle(&format!("Asking {base_url} for its models…"));

        let model = self.config.model.clone();
        let store = store.clone();
        glib::spawn_future_local(async move {
            let url = base_url.clone();
            let result = gio::spawn_blocking(move || list_models(&url, &api_key)).await;
            let current = {
                let settings = &store.state().settings;
                if settings.provider != AiProvider::OpenAICompatible
                    || settings.compatible.base_url != base_url
                {
                    return;
                }
                settings.compatible.config.model.clone()
            };
            // Without a list the ID row stays, so the user can still type one.
            let ids = match result {
                Ok(Ok(ids)) if !ids.is_empty() => ids,
                Ok(Ok(_)) => {
                    let note = "The server lists no models. Enter the ID below";
                    return model.list.set_subtitle(note);
                }
                Ok(Err(e)) => {
                    let note = format!("{e}. Fix the URL or enter the ID below");
                    return model.list.set_subtitle(&note);
                }
                Err(_) => return model.list.set_subtitle("Model list failed"),
            };
            model.list.set_subtitle(&format!("Served by {base_url}"));
            // A fresh setup, or a model this server does not have: take its first one.
            let current = if ids.contains(&current) {
                current
            } else {
                let first = ids[0].clone();
                store.update(|s| s.settings.compatible.config.model = first.clone());
                first
            };
            model.show_served(ids, &current);
        });
    }
}

/// A list of providers with `current` selected
fn choice_row<T: Copy + PartialEq>(
    title: &str,
    all: &[T],
    current: T,
    name: fn(T) -> &'static str,
) -> adw::ComboRow {
    let row = adw::ComboRow::new();
    row.set_title(title);
    let names: Vec<&str> = all.iter().map(|&p| name(p)).collect();
    row.set_model(Some(&StringList::new(&names)));
    let idx = all.iter().position(|&p| p == current).unwrap_or(0);
    row.set_selected(idx as u32);
    row
}

fn switch_row(title: &str, subtitle: &str, active: bool) -> adw::SwitchRow {
    let row = adw::SwitchRow::new();
    row.set_title(title);
    row.set_subtitle(subtitle);
    row.set_active(active);
    row
}

/// A slider row. `format` shows the value beside it.
fn scale_row(
    title: &str,
    subtitle: &str,
    (min, max, step): (f64, f64, f64),
    value: f64,
    format: fn(f64) -> String,
) -> (adw::ActionRow, gtk4::Scale) {
    let row = adw::ActionRow::new();
    row.set_title(title);
    row.set_subtitle(subtitle);
    let scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, min, max, step);
    scale.set_value(value);
    scale.set_draw_value(true);
    scale.set_value_pos(gtk4::PositionType::Right);
    scale.set_hexpand(true);
    scale.set_width_request(200);
    scale.set_format_value_func(move |_, value| format(value));
    row.add_suffix(&scale);
    row.set_activatable_widget(Some(&scale));
    (row, scale)
}

/// `on_provider_change` runs after another provider is selected.
fn ai_provider_group(
    store: &Store,
    on_provider_change: impl Fn() + 'static,
) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();
    group.set_title("AI Provider");
    let (provider, server) = {
        let settings = &store.state().settings;
        (settings.provider, settings.compatible.clone())
    };

    let provider_row = choice_row(
        "Provider",
        &AiProvider::ALL,
        provider,
        AiProvider::display_name,
    );
    group.add(&provider_row);

    let base_url = adw::EntryRow::new();
    base_url.set_title("Server URL");
    base_url.set_show_apply_button(true);
    base_url.set_text(&server.base_url);
    group.add(&base_url);

    let config = ConfigRows::new(&group, "API Key", "Model");

    let vision = switch_row(
        "Reads Images",
        "Off sends screenshots to the image model below",
        server.vision,
    );
    group.add(&vision);

    let rows = ServerRows {
        base_url,
        vision,
        config,
    };
    rows.show(store);
    rows.config.connect_changed(store, Settings::active_llm_mut);

    let store_c = store.clone();
    rows.base_url.connect_changed(move |row| {
        store_c.update(|s| s.settings.compatible.base_url = row.text().trim().to_string());
    });

    // Applying the URL or the key asks the server for its models again.
    for row in [
        rows.base_url.upcast_ref::<adw::EntryRow>(),
        rows.config.api_key.upcast_ref(),
    ] {
        let (store, rows) = (store.clone(), rows.clone());
        row.connect_apply(move |_| rows.load_models(&store));
    }

    let store_c = store.clone();
    rows.vision.connect_active_notify(move |row| {
        store_c.update(|s| s.settings.compatible.vision = row.is_active());
    });

    let store = store.clone();
    provider_row.connect_selected_notify(move |row| {
        let provider = AiProvider::ALL
            .get(row.selected() as usize)
            .copied()
            .unwrap_or_default();
        store.update(|s| s.settings.provider = provider);
        rows.show(&store);
        on_provider_change();
    });

    group
}

/// Key of the image model's provider. Hidden while that provider is the one
/// selected above, whose rows already edit the same key.
#[derive(Clone)]
struct ImageKeyRow {
    row: adw::PasswordEntryRow,
    syncing: Rc<Cell<bool>>,
}

impl ImageKeyRow {
    fn show(&self, store: &Store) {
        let (key, separate) = {
            let settings = &store.state().settings;
            let provider = settings.vision_fallback_provider;
            (
                settings.llm(provider).api_key.clone(),
                provider != settings.provider,
            )
        };
        self.syncing.set(true);
        self.row.set_text(&key);
        self.syncing.set(false);
        self.row.set_visible(separate);
    }
}

/// Model for requests with images when the selected model cannot read them
fn image_model_group(store: &Store) -> (adw::PreferencesGroup, ImageKeyRow) {
    let group = adw::PreferencesGroup::new();
    group.set_title("Image Model");
    group.set_description(Some(
        "Used when the selected model cannot read images. \
         It shares the API key of its provider with the AI Provider section.",
    ));
    let (provider, model) = {
        let settings = &store.state().settings;
        (
            settings.vision_fallback_provider,
            settings.vision_fallback_model.clone(),
        )
    };

    let provider_row = choice_row(
        "Provider",
        &AiProvider::CLOUD,
        provider,
        AiProvider::display_name,
    );
    group.add(&provider_row);

    let key = ImageKeyRow {
        row: adw::PasswordEntryRow::new(),
        syncing: Rc::default(),
    };
    key.row.set_title("API Key");
    group.add(&key.row);
    key.show(store);

    let store_c = store.clone();
    let syncing = key.syncing.clone();
    key.row.connect_changed(move |row| {
        if !syncing.get() {
            store_c.update(|s| s.settings.image_llm_mut().api_key = row.text().to_string());
        }
    });

    let picker = ModelPicker::new(&group, "Model");
    picker.show(vision_choices(provider), &model);

    let store_c = store.clone();
    picker.connect_changed(move |id| {
        store_c.update(|s| s.settings.vision_fallback_model = id.to_string());
    });

    let (store, key_c) = (store.clone(), key.clone());
    provider_row.connect_selected_notify(move |row| {
        let provider = AiProvider::CLOUD
            .get(row.selected() as usize)
            .copied()
            .unwrap_or_default();
        let model = default_vision_model(provider);
        store.update(|s| {
            s.settings.vision_fallback_provider = provider;
            s.settings.vision_fallback_model = model.to_string();
        });
        key_c.show(&store);
        picker.show(vision_choices(provider), model);
    });

    (group, key)
}

fn stt_group(store: &Store) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();
    group.set_title("Speech-to-Text");
    let (provider, config) = {
        let settings = &store.state().settings;
        (settings.stt_provider, settings.active_stt().clone())
    };

    let provider_row = choice_row(
        "STT Provider",
        &SttProvider::ALL,
        provider,
        SttProvider::display_name,
    );
    group.add(&provider_row);

    let rows = ConfigRows::new(&group, "STT API Key", "STT Model");
    rows.show(&config, stt_choices(provider));
    rows.connect_changed(store, Settings::active_stt_mut);

    let store = store.clone();
    provider_row.connect_selected_notify(move |row| {
        let provider = SttProvider::ALL
            .get(row.selected() as usize)
            .copied()
            .unwrap_or_default();
        store.update(|s| s.settings.stt_provider = provider);
        let config = store.state().settings.active_stt().clone();
        rows.show(&config, stt_choices(provider));
    });

    group
}

fn live_group(store: &Store) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();
    group.set_title("Live Assistant");
    let (chunk_secs, auto_suggest, debug) = {
        let settings = &store.state().settings;
        (
            settings.effective_live_chunk_secs(),
            settings.live_auto_suggest,
            settings.live_debug_transcript,
        )
    };

    let (chunk_row, chunk_scale) = scale_row(
        "Chunk Duration",
        "System audio chunk size in seconds\nGroq bills a minimum of 10s",
        (LIVE_CHUNK_MIN_SECS as f64, LIVE_CHUNK_MAX_SECS as f64, 1.0),
        chunk_secs as f64,
        |value| format!("{value:.0}s"),
    );
    let store_c = store.clone();
    chunk_scale.connect_value_changed(move |scale| {
        let value = (scale.value().round() as u64).clamp(LIVE_CHUNK_MIN_SECS, LIVE_CHUNK_MAX_SECS);
        store_c.update(|s| s.settings.live_chunk_secs = value);
    });
    group.add(&chunk_row);

    let auto_suggest_row = switch_row(
        "Auto Suggest",
        "Answer automatically after speech pauses",
        auto_suggest,
    );
    let store_c = store.clone();
    auto_suggest_row.connect_active_notify(move |row| {
        store_c.update(|s| s.settings.live_auto_suggest = row.is_active());
    });
    group.add(&auto_suggest_row);

    let debug_row = switch_row(
        "Transcript Debug",
        "Show recent live transcript in the chat status area",
        debug,
    );
    let store = store.clone();
    debug_row.connect_active_notify(move |row| {
        store.update(|s| s.settings.live_debug_transcript = row.is_active());
    });
    group.add(&debug_row);

    group
}

fn appearance_group(store: &Store) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();
    group.set_title("Appearance");
    let (dark_mode, opacity) = {
        let settings = &store.state().settings;
        (settings.dark_mode, settings.window_opacity)
    };

    let dark_mode_row = switch_row("Dark Mode", "Use dark theme", dark_mode);
    let store_c = store.clone();
    dark_mode_row.connect_active_notify(move |row| {
        let is_dark = row.is_active();
        store_c.update(|s| s.settings.dark_mode = is_dark);
        if let Some(display) = gtk4::gdk::Display::default() {
            adw::StyleManager::for_display(&display).set_color_scheme(if is_dark {
                adw::ColorScheme::ForceDark
            } else {
                adw::ColorScheme::ForceLight
            });
        }
        let opacity = store_c.state().settings.window_opacity;
        crate::ui::theme::apply(is_dark, opacity);
    });
    group.add(&dark_mode_row);

    let (opacity_row, opacity_scale) = scale_row(
        "Background Opacity",
        "Text stays fully opaque",
        (0.3, 1.0, 0.05),
        opacity,
        |value| format!("{:.0}%", value * 100.0),
    );
    let store = store.clone();
    opacity_scale.connect_value_changed(move |scale| {
        let opacity = scale.value();
        store.update(|s| s.settings.window_opacity = opacity);
        let dark_mode = store.state().settings.dark_mode;
        crate::ui::theme::apply(dark_mode, opacity);
    });
    group.add(&opacity_row);

    group
}

/// Projects with their MCP access and the commands that connect MCP clients
fn projects_group(store: &Store) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();
    group.set_title("Projects");
    group.set_description(Some(
        "New conversations, meetings and notes go to the project chosen in the header. \
         An MCP client such as Claude Code or Codex reads a project while its MCP access is on \
         and may send what it reads to its AI provider.",
    ));

    let new_project = adw::EntryRow::new();
    new_project.set_title("New project");
    new_project.set_show_apply_button(true);
    let store_c = store.clone();
    new_project.connect_apply(move |row| match store_c.add_project(&row.text()) {
        Ok(()) => row.set_text(""),
        Err(e) => super::show_error(row, "Project not added", &e),
    });
    group.add(&new_project);

    let rows: Rc<RefCell<Vec<adw::ExpanderRow>>> = Rc::default();
    let fill = {
        let (group, store) = (group.clone(), store.clone());
        move || {
            for row in rows.borrow_mut().drain(..) {
                group.remove(&row);
            }
            let projects = store.projects().unwrap_or_else(|e| {
                tracing::error!("Failed to list projects: {e:#}");
                Vec::new()
            });
            for project in projects {
                let row = project_row(&store, project);
                group.add(&row);
                rows.borrow_mut().push(row);
            }
        }
    };
    fill();
    store.connect_projects_changed(fill);
    group
}

fn project_row(store: &Store, project: Project) -> adw::ExpanderRow {
    let mcp_state = |on| {
        if on {
            "MCP access on"
        } else {
            "MCP access off"
        }
    };
    let row = adw::ExpanderRow::new();
    row.set_use_markup(false);
    row.set_title(&project.name);
    row.set_subtitle(mcp_state(project.mcp_access));

    let name = adw::EntryRow::new();
    name.set_title("Name");
    name.set_text(&project.name);
    name.set_show_apply_button(true);
    let (store_c, id) = (store.clone(), project.id);
    name.connect_apply(move |entry| {
        if let Err(e) = store_c.rename_project(id, &entry.text()) {
            super::show_error(entry, "Project not renamed", &e);
        }
    });
    row.add_row(&name);

    let access = switch_row(
        "MCP access",
        "MCP clients can search and read this project",
        project.mcp_access,
    );
    let (store_c, row_c) = (store.clone(), row.clone());
    let reverting = Cell::new(false);
    access.connect_active_notify(move |switch| {
        let on = switch.is_active();
        if reverting.get() {
            return;
        }
        match store_c.set_mcp_access(id, on) {
            Ok(()) => row_c.set_subtitle(mcp_state(on)),
            Err(e) => {
                reverting.set(true);
                switch.set_active(!on);
                reverting.set(false);
                super::show_error(switch, "MCP access not changed", &e);
            }
        }
    });
    row.add_row(&access);

    let capture = switch_row(
        "Screenshots Without Asking",
        "Agents get a screenshot at once; Shaya shows a notice each time",
        project.capture_access,
    );
    let store_c = store.clone();
    let reverting = Cell::new(false);
    capture.connect_active_notify(move |switch| {
        let on = switch.is_active();
        if reverting.get() {
            return;
        }
        if let Err(e) = store_c.set_capture_access(id, on) {
            reverting.set(true);
            switch.set_active(!on);
            reverting.set(false);
            super::show_error(switch, "Screenshot permission not changed", &e);
        }
    });
    row.add_row(&capture);

    for (client, title) in [("claude", "Claude Code"), ("codex", "Codex")] {
        let command = crate::mcp::add_command(client, &project);
        let line = adw::ActionRow::new();
        line.set_title(title);
        line.set_subtitle(&glib::markup_escape_text(&command));
        line.set_subtitle_selectable(true);
        let copy = gtk4::Button::from_icon_name("edit-copy-symbolic");
        copy.set_valign(gtk4::Align::Center);
        copy.add_css_class("flat");
        copy.set_tooltip_text(Some("Copy the command that connects this project"));
        copy.connect_clicked(move |btn| btn.clipboard().set_text(&command));
        line.add_suffix(&copy);
        row.add_row(&line);
    }

    if project.id != db::PERSONAL {
        let delete = gtk4::Button::with_label("Delete Project");
        delete.add_css_class("destructive-action");
        delete.set_halign(gtk4::Align::End);
        delete.set_margin_top(8);
        delete.set_margin_bottom(8);
        delete.set_margin_end(8);
        let store_c = store.clone();
        delete.connect_clicked(move |btn| {
            if let Err(e) = store_c.delete_project(id) {
                super::show_error(btn, "Project not deleted", &e);
            }
        });
        row.add_row(&delete);
    }
    row
}

/// Build the settings view
pub fn build(store: Store) -> GtkBox {
    let page = adw::PreferencesPage::new();
    let (image_group, image_key) = image_model_group(&store);
    let store_c = store.clone();
    page.add(&ai_provider_group(&store, move || image_key.show(&store_c)));
    page.add(&image_group);
    page.add(&stt_group(&store));
    page.add(&live_group(&store));
    page.add(&appearance_group(&store));
    page.add(&projects_group(&store));

    // Wrap in ScrolledWindow to allow vertical resize
    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .vexpand(true)
        .child(&page)
        .build();

    let vbox = GtkBox::new(gtk4::Orientation::Vertical, 0);
    vbox.append(&scroll);
    vbox
}
