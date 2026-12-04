// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Application state with persistence
//!
//! `AppState` is what goes to `settings.json`: settings, prompts and cheatsheets.
//! `Session` lives only while the app runs: the open chat, its generation and the
//! load errors. `StateFile` refuses to write when an unreadable file could not be
//! moved aside.

use crate::core::models::{
    DEFAULT_ANTHROPIC_MODEL, DEFAULT_GROQ_MODEL, DEFAULT_GROQ_STT_MODEL, DEFAULT_OPENAI_MODEL,
    DEFAULT_OPENAI_STT_MODEL, DEFAULT_VISION_FALLBACK_MODEL, LEGACY_MODELS, MODEL_CATALOG_VERSION,
    display_name, lacks_vision,
};
use crate::core::utils;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::PathBuf;

pub const LIVE_CHUNK_MIN_SECS: u64 = 5;
pub const LIVE_CHUNK_MAX_SECS: u64 = 12;

/// AI provider selection
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiProvider {
    #[default]
    Groq,
    OpenAI,
    Anthropic,
    /// A server the user runs, such as llama.cpp, Ollama, LM Studio or vLLM
    #[serde(rename = "openai-compatible")]
    OpenAICompatible,
}

impl AiProvider {
    pub const ALL: [AiProvider; 4] = [
        Self::Groq,
        Self::OpenAI,
        Self::Anthropic,
        Self::OpenAICompatible,
    ];

    /// Providers with a model catalog, offered for requests with images
    pub const CLOUD: [AiProvider; 3] = [Self::Groq, Self::OpenAI, Self::Anthropic];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Groq => "Groq",
            Self::OpenAI => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::OpenAICompatible => "OpenAI-compatible",
        }
    }

    /// API root, up to and including the version segment
    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Groq => "https://api.groq.com/openai/v1",
            Self::OpenAI => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com/v1",
            Self::OpenAICompatible => "http://127.0.0.1:8080/v1",
        }
    }
}

/// STT provider selection
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SttProvider {
    #[default]
    Groq,
    OpenAI,
}

impl SttProvider {
    pub const ALL: [SttProvider; 2] = [Self::Groq, Self::OpenAI];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Groq => "Groq",
            Self::OpenAI => "OpenAI",
        }
    }
}

/// Application settings. Fields missing from an older file take their default value.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub provider: AiProvider,
    pub groq: ProviderConfig,
    pub openai: ProviderConfig,
    pub anthropic: ProviderConfig,
    pub compatible: CompatibleConfig,
    /// Serves requests with images when the selected model cannot read them
    pub vision_fallback_provider: AiProvider,
    pub vision_fallback_model: String,
    /// Catalog version these settings were migrated to. A file without it predates migration.
    #[serde(default)]
    pub model_catalog: u32,
    pub stt_provider: SttProvider,
    /// Speech-to-text keys stay apart from the chat keys of the same provider.
    pub groq_stt: ProviderConfig,
    pub openai_stt: ProviderConfig,
    pub dark_mode: bool,
    pub window_opacity: f64,
    /// Whether to also record microphone during meetings
    pub meeting_record_mic: bool,
    pub live_chunk_secs: u64,
    pub live_auto_suggest: bool,
    pub live_debug_transcript: bool,
    pub window_x: i32,
    pub window_y: i32,
    pub window_width: i32,
    pub window_height: i32,
}

/// API key and model of one provider. A missing model takes the provider's default on load.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub api_key: String,
    pub model: String,
}

impl ProviderConfig {
    fn with_model(model: &str) -> Self {
        Self {
            model: model.to_string(),
            ..Self::default()
        }
    }
}

/// A server the user runs. It has no catalog and no default model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompatibleConfig {
    /// The key is optional: llama.cpp without `--api-key` and Ollama take none.
    #[serde(flatten)]
    pub config: ProviderConfig,
    /// Up to and including `/v1`
    pub base_url: String,
    /// The server has no catalog, so the user tells whether its model reads images.
    pub vision: bool,
}

impl Default for CompatibleConfig {
    fn default() -> Self {
        Self {
            config: ProviderConfig::default(),
            base_url: AiProvider::OpenAICompatible.default_base_url().to_string(),
            vision: true,
        }
    }
}

/// Where a chat request goes
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRoute {
    pub provider: AiProvider,
    pub api_key: String,
    pub model: String,
    pub base_url: String,
    /// The selected model cannot read images, so this request uses the image model.
    pub image_fallback: bool,
}

impl ChatRoute {
    /// What the user still has to enter in Settings before a request can go out
    pub fn missing(&self) -> Option<&'static str> {
        match self.provider {
            AiProvider::OpenAICompatible if self.base_url.trim().is_empty() => {
                Some("Set the server URL in Settings")
            }
            AiProvider::OpenAICompatible => None,
            _ if self.api_key.is_empty() => Some("Set an API key in Settings"),
            _ => None,
        }
    }

    /// Tells the user that images went to another model, which can be another provider.
    pub fn image_notice(&self) -> Option<String> {
        self.image_fallback.then(|| {
            format!(
                "images go to {} {}",
                self.provider.display_name(),
                display_name(&self.model)
            )
        })
    }
}

impl Settings {
    /// Clean up saved model IDs: blank ones, and once, IDs of earlier catalogs.
    /// Without this, requests keep using an ID the provider no longer serves.
    pub fn normalize_models(&mut self) {
        let migrate = self.model_catalog < MODEL_CATALOG_VERSION;
        let refresh = |model: &mut String, default: &str| {
            if model.trim().is_empty() || (migrate && LEGACY_MODELS.contains(&model.as_str())) {
                tracing::info!("Model {:?} is no longer offered, using {}", model, default);
                *model = default.to_string();
            }
        };

        refresh(&mut self.groq.model, DEFAULT_GROQ_MODEL);
        refresh(&mut self.openai.model, DEFAULT_OPENAI_MODEL);
        refresh(&mut self.anthropic.model, DEFAULT_ANTHROPIC_MODEL);
        refresh(&mut self.groq_stt.model, DEFAULT_GROQ_STT_MODEL);
        refresh(&mut self.openai_stt.model, DEFAULT_OPENAI_STT_MODEL);
        if self.vision_fallback_model.trim().is_empty() {
            self.vision_fallback_provider = AiProvider::Groq;
            self.vision_fallback_model = DEFAULT_VISION_FALLBACK_MODEL.to_string();
        }
        self.model_catalog = MODEL_CATALOG_VERSION;
    }

    /// Key and model of an LLM provider
    pub fn llm(&self, provider: AiProvider) -> &ProviderConfig {
        match provider {
            AiProvider::Groq => &self.groq,
            AiProvider::OpenAI => &self.openai,
            AiProvider::Anthropic => &self.anthropic,
            AiProvider::OpenAICompatible => &self.compatible.config,
        }
    }

    fn llm_mut(&mut self, provider: AiProvider) -> &mut ProviderConfig {
        match provider {
            AiProvider::Groq => &mut self.groq,
            AiProvider::OpenAI => &mut self.openai,
            AiProvider::Anthropic => &mut self.anthropic,
            AiProvider::OpenAICompatible => &mut self.compatible.config,
        }
    }

    /// Key and model of a speech-to-text provider
    pub fn stt(&self, provider: SttProvider) -> &ProviderConfig {
        match provider {
            SttProvider::Groq => &self.groq_stt,
            SttProvider::OpenAI => &self.openai_stt,
        }
    }

    fn stt_mut(&mut self, provider: SttProvider) -> &mut ProviderConfig {
        match provider {
            SttProvider::Groq => &mut self.groq_stt,
            SttProvider::OpenAI => &mut self.openai_stt,
        }
    }

    pub fn active_llm(&self) -> &ProviderConfig {
        self.llm(self.provider)
    }

    pub fn active_llm_mut(&mut self) -> &mut ProviderConfig {
        self.llm_mut(self.provider)
    }

    /// Config of the image model's provider, whose key it uses
    pub fn image_llm_mut(&mut self) -> &mut ProviderConfig {
        self.llm_mut(self.vision_fallback_provider)
    }

    pub fn active_stt(&self) -> &ProviderConfig {
        self.stt(self.stt_provider)
    }

    pub fn active_stt_mut(&mut self) -> &mut ProviderConfig {
        self.stt_mut(self.stt_provider)
    }

    fn base_url_for(&self, provider: AiProvider) -> &str {
        match provider {
            AiProvider::OpenAICompatible => &self.compatible.base_url,
            cloud => cloud.default_base_url(),
        }
    }

    fn active_lacks_vision(&self) -> bool {
        match self.provider {
            AiProvider::OpenAICompatible => !self.compatible.vision,
            _ => lacks_vision(&self.active_llm().model),
        }
    }

    /// Pick the provider and model for a request
    pub fn chat_route(&self, has_images: bool) -> ChatRoute {
        let image_fallback = has_images && self.active_lacks_vision();
        let (provider, model) = if image_fallback {
            (
                self.vision_fallback_provider,
                self.vision_fallback_model.as_str(),
            )
        } else {
            (self.provider, self.active_llm().model.as_str())
        };
        ChatRoute {
            provider,
            api_key: self.llm(provider).api_key.clone(),
            model: model.to_string(),
            base_url: self.base_url_for(provider).to_string(),
            image_fallback,
        }
    }

    pub fn effective_live_chunk_secs(&self) -> u64 {
        self.live_chunk_secs
            .clamp(LIVE_CHUNK_MIN_SECS, LIVE_CHUNK_MAX_SECS)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            provider: AiProvider::default(),
            groq: ProviderConfig::with_model(DEFAULT_GROQ_MODEL),
            openai: ProviderConfig::with_model(DEFAULT_OPENAI_MODEL),
            anthropic: ProviderConfig::with_model(DEFAULT_ANTHROPIC_MODEL),
            compatible: CompatibleConfig::default(),
            vision_fallback_provider: AiProvider::Groq,
            vision_fallback_model: DEFAULT_VISION_FALLBACK_MODEL.to_string(),
            model_catalog: MODEL_CATALOG_VERSION,
            stt_provider: SttProvider::default(),
            groq_stt: ProviderConfig::with_model(DEFAULT_GROQ_STT_MODEL),
            openai_stt: ProviderConfig::with_model(DEFAULT_OPENAI_STT_MODEL),
            dark_mode: true,
            window_opacity: 1.0,
            meeting_record_mic: false,
            live_chunk_secs: 10,
            live_auto_suggest: true,
            live_debug_transcript: false,
            window_x: 100,
            window_y: 100,
            window_width: 400,
            window_height: 550,
        }
    }
}

/// Chat message role
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    System,
}

/// Image data for Vision API (base64-encoded)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageData {
    pub base64_data: String,
    pub mime_type: String,
}

/// Chat message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    /// Attached image — kept in-memory for current session, not persisted to disk
    #[serde(skip)]
    pub image: Option<ImageData>,
}

/// System prompt
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemPrompt {
    pub id: String,
    pub name: String,
    pub content: String,
}

/// Cheatsheet note (markdown-rendered)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cheatsheet {
    pub id: String,
    pub name: String,
    pub content: String,
}

impl Default for SystemPrompt {
    fn default() -> Self {
        Self {
            id: "default".to_string(),
            name: "Default".to_string(),
            content: "You are a helpful AI assistant.".to_string(),
        }
    }
}

/// What is saved to `settings.json`. Conversations have their own files, see [`crate::core::history`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub settings: Settings,
    pub prompts: Vec<SystemPrompt>,
    /// Active prompt IDs (multiple prompts combined for AI)
    pub active_prompt_ids: Vec<String>,
    pub cheatsheets: Vec<Cheatsheet>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            prompts: vec![SystemPrompt::default()],
            active_prompt_ids: vec!["default".to_string()],
            cheatsheets: Vec::new(),
        }
    }
}

/// What lives only while the app runs. Never written to disk.
#[derive(Debug, Default)]
pub struct Session {
    pub current_messages: Vec<Message>,
    /// Changes whenever the open chat is replaced, so a request that finishes
    /// later can tell its result belongs to a chat that is gone.
    pub chat_generation: u64,
    /// ID of a failed Save to History of the open chat, which a retry reuses
    pub unsaved_conversation: Option<String>,
    /// Why saved settings or conversations could not be loaded, for the user
    pub load_errors: Vec<String>,
}

impl Session {
    /// Replace the open chat. Requests started for the previous one drop their result.
    pub fn replace_chat(&mut self, messages: Vec<Message>) {
        self.current_messages = messages;
        self.chat_generation += 1;
        self.unsaved_conversation = None;
    }
}

/// The file the state is saved to
#[derive(Debug)]
pub struct StateFile {
    path: PathBuf,
    /// Set when an unreadable file could not be moved aside: saving would destroy it.
    blocked: bool,
}

/// What [`StateFile::load`] found
#[derive(Debug)]
pub struct Loaded {
    pub file: StateFile,
    pub state: AppState,
    /// Why the saved state could not be read, for the user
    pub error: Option<String>,
}

impl StateFile {
    /// `settings.json` in the user's config directory
    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("shaya")
            .join("settings.json")
    }

    /// Read the state at `path`. A missing file gives the defaults.
    pub fn load(path: PathBuf) -> Loaded {
        let parsed = match fs::read_to_string(&path) {
            Ok(content) => serde_json::from_str::<AppState>(&content).map_err(|e| e.to_string()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(AppState::default()),
            Err(e) => Err(e.to_string()),
        };
        match parsed {
            Ok(mut state) => {
                state.settings.normalize_models();
                Loaded {
                    file: Self {
                        path,
                        blocked: false,
                    },
                    state,
                    error: None,
                }
            }
            Err(reason) => Self::recover_from_unreadable(path, &reason),
        }
    }

    /// Start with defaults without losing the old file, which holds API keys and prompts.
    fn recover_from_unreadable(path: PathBuf, reason: &str) -> Loaded {
        tracing::error!("Failed to load {:?}: {}", path, reason);
        let backup = path.with_extension(format!("corrupt-{}.json", Utc::now().timestamp()));
        let (error, blocked) = match fs::rename(&path, &backup) {
            Ok(()) => (
                format!(
                    "Settings could not be read ({reason}). The old file was kept at {}",
                    backup.display()
                ),
                false,
            ),
            Err(e) => (
                format!(
                    "Settings could not be read ({reason}) or moved aside ({e}). \
                     Saving is off so {} stays intact",
                    path.display()
                ),
                true,
            ),
        };
        Loaded {
            file: Self { path, blocked },
            state: AppState::default(),
            error: Some(error),
        }
    }

    pub fn save(&self, state: &AppState) -> anyhow::Result<()> {
        let path = &self.path;
        if self.blocked {
            anyhow::bail!("Saving is off because {} could not be read", path.display());
        }
        if let Some(parent) = path.parent() {
            utils::ensure_private_dir(parent)?;
        }
        let content = serde_json::to_string_pretty(state)?;
        utils::write_private(path, content.as_bytes())?;
        tracing::info!("Settings saved to {:?}", path);
        Ok(())
    }
}

impl AppState {
    /// Get combined active system prompts content
    pub fn active_prompt(&self) -> String {
        self.prompts
            .iter()
            .filter(|p| self.active_prompt_ids.contains(&p.id))
            .map(|p| p.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Check if prompt is active
    pub fn is_prompt_active(&self, id: &str) -> bool {
        self.active_prompt_ids.iter().any(|i| i == id)
    }

    /// Toggle prompt active state
    pub fn toggle_prompt(&mut self, id: &str) {
        if let Some(pos) = self.active_prompt_ids.iter().position(|i| i == id) {
            self.active_prompt_ids.remove(pos);
        } else {
            self.active_prompt_ids.push(id.to_string());
        }
    }

    /// Add new prompt, returns its ID
    pub fn add_prompt(&mut self, name: String, content: String) -> String {
        let id = utils::unique_id(format!("prompt-{}", Utc::now().timestamp_millis()), |id| {
            self.prompts.iter().any(|p| p.id == id)
        });
        self.prompts.push(SystemPrompt {
            id: id.clone(),
            name,
            content,
        });
        id
    }

    /// Remove prompt by ID
    pub fn remove_prompt(&mut self, id: &str) -> bool {
        if let Some(pos) = self.prompts.iter().position(|p| p.id == id) {
            self.prompts.remove(pos);
            self.active_prompt_ids.retain(|i| i != id);
            return true;
        }
        false
    }

    /// Add new cheatsheet, returns its ID
    pub fn add_cheatsheet(&mut self, name: String, content: String) -> String {
        let id = utils::unique_id(format!("cheat-{}", Utc::now().timestamp_millis()), |id| {
            self.cheatsheets.iter().any(|c| c.id == id)
        });
        self.cheatsheets.push(Cheatsheet {
            id: id.clone(),
            name,
            content,
        });
        id
    }

    /// Remove cheatsheet by ID
    pub fn remove_cheatsheet(&mut self, id: &str) {
        self.cheatsheets.retain(|c| c.id != id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_in(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("settings.json")
    }

    #[test]
    fn saved_state_round_trips_with_private_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = config_in(&dir);
        let Loaded {
            file, mut state, ..
        } = StateFile::load(path.clone());
        state.settings.groq.api_key = "secret".to_string();

        file.save(&state).unwrap();

        assert_eq!(
            StateFile::load(path.clone()).state.settings.groq.api_key,
            "secret"
        );
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn corrupt_file_is_kept_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_in(&dir);
        fs::write(&path, r#"{"settings": {"groq": {"api_key": "sec"#).unwrap();

        let loaded = StateFile::load(path.clone());

        assert!(loaded.error.is_some());
        assert!(!path.exists());
        let kept: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(kept.len(), 1);
        let content = fs::read_to_string(kept[0].as_ref().unwrap().path()).unwrap();
        assert!(content.contains("api_key"));

        // Saving defaults afterwards leaves the kept copy alone.
        loaded.file.save(&loaded.state).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn save_is_refused_when_unreadable_file_could_not_be_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_in(&dir);
        let file = StateFile {
            path: path.clone(),
            blocked: true,
        };
        fs::write(&path, "original").unwrap();

        assert!(file.save(&AppState::default()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    }

    #[test]
    fn missing_fields_take_defaults_instead_of_resetting_everything() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_in(&dir);
        fs::write(
            &path,
            r#"{"settings": {
                "groq": {"api_key": "kept"},
                "openai_stt": {"api_key": "stt"},
                "compatible": {"model": "local"}
            }}"#,
        )
        .unwrap();

        let Loaded { state, error, .. } = StateFile::load(path);

        assert!(error.is_none());
        let settings = &state.settings;
        assert_eq!(settings.groq.api_key, "kept");
        assert_eq!(settings.groq.model, DEFAULT_GROQ_MODEL);
        assert_eq!(settings.openai_stt.model, DEFAULT_OPENAI_STT_MODEL);
        assert_eq!(settings.anthropic, Settings::default().anthropic);
        assert_eq!(settings.compatible.config.model, "local");
        assert_eq!(settings.compatible.base_url, "http://127.0.0.1:8080/v1");
        assert!(settings.compatible.vision);
        assert_eq!(settings.window_width, 400);
        assert_eq!(state.prompts.len(), 1);
    }

    #[test]
    fn every_provider_keeps_its_own_key_and_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_in(&dir);
        let Loaded {
            file, mut state, ..
        } = StateFile::load(path.clone());
        let config = |name: String| ProviderConfig {
            api_key: format!("{name} key"),
            model: format!("{name} model"),
        };
        // Through the active provider, as the settings view does
        let settings = &mut state.settings;
        for provider in AiProvider::ALL {
            settings.provider = provider;
            *settings.active_llm_mut() = config(format!("{provider:?}"));
        }
        for provider in SttProvider::ALL {
            settings.stt_provider = provider;
            *settings.active_stt_mut() = config(format!("{provider:?} stt"));
        }
        settings.compatible.base_url = "http://box:1234/v1".to_string();
        settings.compatible.vision = false;
        file.save(&state).unwrap();

        let settings = StateFile::load(path).state.settings;

        for provider in AiProvider::ALL {
            assert_eq!(settings.llm(provider), &config(format!("{provider:?}")));
        }
        for provider in SttProvider::ALL {
            assert_eq!(settings.stt(provider), &config(format!("{provider:?} stt")));
        }
        assert_eq!(settings.compatible.base_url, "http://box:1234/v1");
        assert!(!settings.compatible.vision);
    }

    #[test]
    fn settings_in_the_flat_format_reset_and_keep_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_in(&dir);
        fs::write(
            &path,
            r#"{"settings": {"groq_api_key": "old", "groq_model": "old"},
                "prompts": [{"id": "p", "name": "Kept", "content": ""}]}"#,
        )
        .unwrap();

        let Loaded { state, error, .. } = StateFile::load(path);

        assert!(error.is_none());
        assert_eq!(state.settings.groq, Settings::default().groq);
        assert_eq!(state.prompts[0].name, "Kept");
    }

    #[test]
    fn retired_model_ids_move_to_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_in(&dir);
        fs::write(
            &path,
            r#"{"settings": {
                "groq": {"model": "meta-llama/llama-4-scout-17b-16e-instruct"},
                "anthropic": {"model": "claude-haiku-5-5"}
            }}"#,
        )
        .unwrap();

        let settings = StateFile::load(path).state.settings;

        assert_eq!(settings.groq.model, DEFAULT_GROQ_MODEL);
        assert_eq!(settings.anthropic.model, "claude-haiku-5-5");
    }

    #[test]
    fn custom_model_ids_survive_loading() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_in(&dir);
        let Loaded {
            file, mut state, ..
        } = StateFile::load(path.clone());
        state.settings.openai.model = "my-custom-model".to_string();
        state.settings.anthropic.model = "claude-opus-4-6".to_string();
        state.settings.groq_stt.model = "my-whisper".to_string();
        file.save(&state).unwrap();

        let settings = StateFile::load(path).state.settings;

        assert_eq!(settings.openai.model, "my-custom-model");
        assert_eq!(settings.anthropic.model, "claude-opus-4-6");
        assert_eq!(settings.groq_stt.model, "my-whisper");
    }

    #[test]
    fn text_model_sends_images_to_the_configured_provider() {
        let mut settings = Settings {
            vision_fallback_provider: AiProvider::Anthropic,
            vision_fallback_model: "claude-haiku-5-5".to_string(),
            ..Settings::default()
        };
        settings.groq.api_key = "groq".to_string();
        settings.anthropic.api_key = "anthropic".to_string();

        let text = settings.chat_route(false);
        assert_eq!(text.provider, AiProvider::Groq);
        assert_eq!(text.model, DEFAULT_GROQ_MODEL);
        assert_eq!(text.image_notice(), None);

        let image = settings.chat_route(true);
        assert_eq!(image.provider, AiProvider::Anthropic);
        assert_eq!(image.api_key, "anthropic");
        assert_eq!(image.model, "claude-haiku-5-5");
        assert!(image.image_notice().unwrap().contains("Anthropic"));
    }

    #[test]
    fn vision_and_custom_models_keep_their_images() {
        let vision = Settings {
            provider: AiProvider::Anthropic,
            ..Settings::default()
        };
        let mut custom = Settings::default();
        custom.groq.model = "my-vision-model".to_string();

        assert!(!vision.chat_route(true).image_fallback);
        assert_eq!(custom.chat_route(true).model, "my-vision-model");
    }

    #[test]
    fn compatible_server_needs_a_url_not_a_key() {
        let mut settings = Settings {
            provider: AiProvider::OpenAICompatible,
            ..Settings::default()
        };

        let route = settings.chat_route(false);
        assert_eq!(route.missing(), None);
        assert_eq!(route.base_url, "http://127.0.0.1:8080/v1");

        settings.compatible.base_url = " ".to_string();
        assert!(settings.chat_route(false).missing().is_some());
        assert!(Settings::default().chat_route(false).missing().is_some());
    }

    #[test]
    fn compatible_text_model_sends_images_to_the_image_model() {
        let mut settings = Settings {
            provider: AiProvider::OpenAICompatible,
            ..Settings::default()
        };
        settings.compatible.config.model = "qwen3.5-4b".to_string();
        assert_eq!(settings.chat_route(true).model, "qwen3.5-4b");

        settings.compatible.vision = false;
        let route = settings.chat_route(true);
        assert_eq!(route.provider, AiProvider::Groq);
        assert_eq!(route.base_url, AiProvider::Groq.default_base_url());
    }

    #[test]
    fn replacing_the_chat_changes_its_generation_and_forgets_a_failed_save() {
        let mut session = Session {
            unsaved_conversation: Some("1".to_string()),
            ..Session::default()
        };
        let before = session.chat_generation;

        session.replace_chat(Vec::new());

        assert_ne!(session.chat_generation, before);
        assert_eq!(session.unsaved_conversation, None);
    }

    #[test]
    fn ids_made_in_one_millisecond_stay_unique() {
        let mut state = AppState::default();
        let ids: Vec<_> = (0..3)
            .map(|_| state.add_prompt(String::new(), String::new()))
            .collect();

        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[1], ids[2]);
    }
}
