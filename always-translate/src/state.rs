use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};

use crate::core::{
   CACHE_MAX_SIZE,
   CACHE_PERSISTENT_MAX_SIZE,
   ContextEntry,
   LANGUAGES,
   MAX_CONTEXT_ENTRIES,
   MAX_EMBED_EXTRACT_CHARS,
   MAX_SNIPPET_CHARS,
   MAX_TOTAL_CONTEXT_CHARS,
   Provider,
   TONE_PRESETS,
   TRANSLATION_PROMPT_REVISION,
   fingerprint,
   has_letter,
   json_escape,
   prose_of,
};
use crate::sunbird::plugin::{
   host,
   json::Value as JsonValue,
   settings::{
      self,
      Choice as SettingChoice,
      Field,
      FieldKind,
      Kind as SettingKind,
      Select as SettingSelect,
      SwitchSpec,
      Value as SettingValue,
   },
   storage,
   types::Icon,
};

pub const CHANNELS_STORAGE_KEY: &str = "alwaysTranslate_channels";
pub const CACHE_STORAGE_KEY: &str = "alwaysTranslate_cache_v2";
pub const QUOTA_STORAGE_KEY: &str = "alwaysTranslate_quotaLocks";

const MAX_CHANNEL_HISTORY: usize = 40;
const MAX_TRACKED_CHANNELS: usize = 60;
const MAX_OUTGOING_ENTRIES: usize = 200;

// ─── Settings ───

#[derive(Clone, Debug)]
pub struct PluginSettings {
   pub translation_engine: String,
   pub gemini_api_key:     String,
   pub gemini_model:       String,
   pub openai_api_key:     String,
   pub openai_base_url:    String,
   pub openai_model:       String,
   pub target_lang:        String,
   pub translation_mode:   String,
   pub translation_tone:         String,
   pub translate_embeds:         bool,
   pub preload_channel_messages: bool,
   pub translation_style:        String,
   pub use_custom_color:   bool,
   pub translation_color:  String,
}

impl PluginSettings {
   pub fn load() -> Self {
      Self {
         translation_engine: get_text_or("translationEngine", "gemini"),
         gemini_api_key:     get_text("geminiApiKey"),
         gemini_model:       get_text_or("geminiModel", Provider::Gemini.default_model()),
         openai_api_key:     get_text("openaiApiKey"),
         openai_base_url:    get_text_or("openaiBaseUrl", Provider::OpenAi.default_endpoint()),
         openai_model:       get_text_or("openaiModel", Provider::OpenAi.default_model()),
         target_lang:        get_text_or("targetLang", "auto"),
         translation_mode:   get_text_or("translationMode", "global"),
         translation_tone:         get_text_or("translationTone", "natural"),
         translate_embeds:         get_bool_or("translateEmbeds", true),
         preload_channel_messages: get_bool_or("preloadChannelMessages", false),
         translation_style:        get_text_or("translationStyle", "quote"),
         use_custom_color:   get_bool_or("useCustomColor", false),
         translation_color:  get_text_or("translationColor", "#9aff99"),
      }
   }

   pub fn has_credentials(&self, provider: Provider) -> bool {
      let target = self.provider_target(provider);
      !target.api_key.is_empty()
         || (provider == Provider::OpenAi && crate::core::is_loopback_endpoint(&target.endpoint))
   }

   pub fn provider_target(&self, provider: Provider) -> ProviderTarget {
      match provider {
         Provider::Gemini => ProviderTarget {
            provider,
            api_key: self.gemini_api_key.trim().to_owned(),
            model: non_empty_or(&self.gemini_model, provider.default_model()),
            endpoint: String::new(),
         },
         Provider::OpenAi => ProviderTarget {
            provider,
            api_key: self.openai_api_key.trim().to_owned(),
            model: non_empty_or(&self.openai_model, provider.default_model()),
            endpoint: non_empty_or(&self.openai_base_url, provider.default_endpoint()),
         },
      }
   }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderTarget {
   pub provider: Provider,
   pub api_key:  String,
   pub model:    String,
   pub endpoint: String,
}

impl ProviderTarget {
   pub fn scope_hash(&self) -> String {
      let endpoint = if self.provider == Provider::OpenAi {
         self.endpoint.as_str()
      } else {
         self.model.as_str()
      };
      fingerprint(&format!(
         "{}|{}|{}|{}",
         self.provider.key(),
         self.api_key,
         self.model,
         endpoint
      ))
   }
}

fn non_empty_or(val: &str, fallback: &str) -> String {
   let trimmed = val.trim();
   if trimmed.is_empty() {
      fallback.to_owned()
   } else {
      trimmed.to_owned()
   }
}

fn get_text(key: &str) -> String {
   match settings::get(key) {
      SettingValue::Text(t) => t,
      _ => String::new(),
   }
}

fn get_text_or(key: &str, fallback: &str) -> String {
   match settings::get(key) {
      SettingValue::Text(t) if !t.is_empty() => t,
      _ => fallback.to_owned(),
   }
}

fn get_bool_or(key: &str, fallback: bool) -> bool {
   match settings::get(key) {
      SettingValue::Switch(b) => b,
      _ => fallback,
   }
}

fn basic_field(key: &str, title: &str, desc: Option<&str>, kind: SettingKind) -> Field {
   Field {
      key:         key.to_owned(),
      title:       title.to_owned(),
      description: desc.map(str::to_owned),
      kind:        FieldKind::Basic(kind),
   }
}

pub fn define_plugin_settings() {
   let lang_options: Vec<SettingChoice> = LANGUAGES
      .iter()
      .map(|(v, l)| SettingChoice {
         value: (*v).to_owned(),
         label: if *v == "auto" {
            "Discord language".to_owned()
         } else {
            (*l).to_owned()
         },
      })
      .collect();

   let tone_options: Vec<SettingChoice> = TONE_PRESETS
      .iter()
      .map(|(v, l)| SettingChoice {
         value: (*v).to_owned(),
         label: (*l).to_owned(),
      })
      .collect();

   let fields = vec![
      basic_field(
         "translationEngine",
         "Default engine",
         Some("AI provider used unless overridden per channel."),
         SettingKind::Select(SettingSelect {
            options: vec![
               SettingChoice { value: "disable".into(), label: "Off".into() },
               SettingChoice { value: "gemini".into(), label: "Gemini".into() },
               SettingChoice { value: "openai".into(), label: "OpenAI".into() },
            ],
            default: "gemini".into(),
         }),
      ),
      basic_field(
         "geminiApiKey",
         "Gemini API Key",
         Some("Get a key from https://aistudio.google.com/api-keys"),
         SettingKind::Secret(String::new()),
      ),
      basic_field(
         "geminiModel",
         "Gemini Model",
         None,
         SettingKind::Text(Provider::Gemini.default_model().into()),
      ),
      basic_field(
         "openaiApiKey",
         "OpenAI API Key",
         Some("Leave blank if your endpoint doesn't require a key."),
         SettingKind::Secret(String::new()),
      ),
      basic_field(
         "openaiBaseUrl",
         "OpenAI Base URL",
         Some("Custom API URL (supports OpenAI-compatible and localhost endpoints)."),
         SettingKind::Text(Provider::OpenAi.default_endpoint().into()),
      ),
      basic_field(
         "openaiModel",
         "OpenAI Model",
         None,
         SettingKind::Text(Provider::OpenAi.default_model().into()),
      ),
      basic_field(
         "testApiKey",
         "Test API Key",
         Some("Verify the API key, model, and endpoint for the selected default engine."),
         SettingKind::Button(Some(Icon::Mana("Sparkles".into()))),
      ),
      // ── Translation ──
      basic_field(
         "targetLang",
         "Reading language",
         Some("Language to translate incoming messages into."),
         SettingKind::Select(SettingSelect {
            options: lang_options,
            default: "auto".into(),
         }),
      ),
      basic_field(
         "translationTone",
         "Tone",
         Some("Translation style preset."),
         SettingKind::Select(SettingSelect {
            options: tone_options,
            default: "natural".into(),
         }),
      ),
      basic_field(
         "translationMode",
         "Translation scope",
         Some("Translate all channels or only channels added in Channel Manager."),
         SettingKind::Select(SettingSelect {
            options: vec![
               SettingChoice { value: "global".into(), label: "All channels".into() },
               SettingChoice { value: "whitelist".into(), label: "Selected channels only".into() },
            ],
            default: "global".into(),
         }),
      ),
      basic_field(
         "openChannelManager",
         "Channel Manager",
         Some("Configure per-channel language, engine, and custom prompts."),
         SettingKind::Button(Some(Icon::Mana("Language".into()))),
      ),
      basic_field(
         "translateEmbeds",
         "Translate embeds & forwards",
         Some("Translate rich embeds and forwarded messages when there is no message text."),
         SettingKind::Switch(SwitchSpec { default: true, holds: None }),
      ),
      basic_field(
         "preloadChannelMessages",
         "Preload all fetched messages",
         Some("Also translate off-screen messages loaded when opening or scrolling a channel."),
         SettingKind::Switch(SwitchSpec { default: false, holds: None }),
      ),
      // ── Appearance ──
      basic_field(
         "translationStyle",
         "Translation style",
         Some("Visual style for translated lines."),
         SettingKind::Select(SettingSelect {
            options: vec![
               SettingChoice { value: "quote".into(), label: "Quote bar (14px · Full)".into() },
               SettingChoice { value: "quote-sub".into(), label: "Quote subtext (11px · Muted)".into() },
               SettingChoice { value: "plain-small".into(), label: "Compact text (12px · Text only)".into() },
               SettingChoice { value: "none".into(), label: "Clean inline (14px · Full)".into() },
            ],
            default: "quote".into(),
         }),
      ),
      basic_field(
         "useCustomColor",
         "Use custom translation text color",
         Some("When off, uses Discord's default muted text color."),
         SettingKind::Switch(SwitchSpec { default: false, holds: None }),
      ),
      Field {
         key:         "translationColor".into(),
         title:       "Translation text color".into(),
         description: None,
         kind:        FieldKind::Color("#9aff99".into()),
      },
      // ── Maintenance ──
      basic_field(
         "clearCache",
         "Clear All Caches",
         Some("Clears saved translations and resets temporary rate-limit timers."),
         SettingKind::Button(None),
      ),
   ];

   settings::define_page(&fields);
   settings::define_shortcuts(&[settings::Shortcut {
      key:         "translateSendShortcut".into(),
      title:       "Translate & Send shortcut".into(),
      description: Some("Translate the current message box text and send it.".into()),
      default:     settings::Keys {
         key:   "enter".into(),
         ctrl:  false,
         shift: false,
         alt:   true,
      },
   }]);
}

// ─── Per-Channel Config ───

#[derive(Clone, Debug, Default)]
pub struct ChannelConfig {
   pub id:                     u64,
   pub name:                   String,
   pub lang:                   String,
   pub engine:                 String,
   pub ai_custom_prompt:       String,
   pub outgoing_custom_prompt: String,
}

#[derive(Clone, Debug)]
pub struct EffectiveChannel {
   pub allowed:        bool,
   pub config:         Option<ChannelConfig>,
   pub inherited_from: Option<u64>,
}

// ─── Message Snapshot / Context History ───

#[derive(Clone, Debug)]
pub struct StoredMessage {
   pub id:             u64,
   pub channel_id:     u64,
   pub author_id:      Option<u64>,
   pub author_bot:     bool,
   pub msg_type:       Option<u64>,
   pub content:        String,
   pub extracted_text: String,
   pub ref_message_id: Option<u64>,
   pub ref_author_id:  Option<u64>,
   pub ref_content:    Option<String>,
}

impl StoredMessage {
   pub fn translatable_text(&self, include_embeds: bool) -> &str {
      if include_embeds {
         &self.extracted_text
      } else {
         &self.content
      }
   }
}

pub fn extract_text_from_json(msg_val: &JsonValue) -> String {
   let content = msg_val.get("content").and_then(|v| v.text()).unwrap_or_default();
   if !content.is_empty() && has_letter(&prose_of(&content)) {
      return content;
   }
   if let Some(snapshots) = msg_val.get("message_snapshots")
      && let Some(first) = snapshots.items().into_iter().next()
      && let Some(snap_msg) = first.get("message")
   {
      if let Some(sc) = snap_msg.get("content").and_then(|v| v.text()) {
         let trimmed = sc.trim();
         if !trimmed.is_empty() && has_letter(&prose_of(trimmed)) {
            return trimmed.to_owned();
         }
      }
      if let Some(embeds) = snap_msg.get("embeds") {
         let extracted = extract_embeds_json(&embeds);
         if !extracted.is_empty() {
            return extracted;
         }
      }
   }
   if let Some(embeds) = msg_val.get("embeds") {
      let extracted = extract_embeds_json(&embeds);
      if !extracted.is_empty() {
         return extracted;
      }
   }
   content
}

fn extract_embeds_json(embeds: &JsonValue) -> String {
   let mut parts = Vec::new();
   let mut total = 0usize;
   for embed in embeds.items() {
      let kind = embed.get("type").and_then(|v| v.text()).unwrap_or_default();
      if matches!(kind.as_str(), "gifv" | "image" | "video") {
         continue;
      }
      let mut lines = Vec::new();
      if let Some(t) = embed.get("title").and_then(|v| v.text()) {
         let t = t.trim();
         if !t.is_empty() {
            lines.push(t.to_owned());
         }
      }
      if let Some(d) = embed.get("description").and_then(|v| v.text()) {
         let d = d.trim();
         if !d.is_empty() {
            lines.push(d.to_owned());
         }
      }
      if let Some(fields) = embed.get("fields") {
         for field in fields.items().into_iter().take(6) {
            let name = field.get("name").and_then(|v| v.text()).unwrap_or_default();
            let value = field.get("value").and_then(|v| v.text()).unwrap_or_default();
            let name = name.trim();
            let value = value.trim();
            if !name.is_empty() && !value.is_empty() {
               lines.push(format!("{name}: {value}"));
            } else if !value.is_empty() {
               lines.push(value.to_owned());
            }
         }
      }
      let block = lines.join("\n");
      let block = block.trim();
      if block.is_empty() || !has_letter(&prose_of(block)) {
         continue;
      }
      if total + block.len() > MAX_EMBED_EXTRACT_CHARS && !parts.is_empty() {
         break;
      }
      let take: String = block.chars().take(MAX_EMBED_EXTRACT_CHARS.saturating_sub(total)).collect();
      total += take.len();
      parts.push(take);
      if total >= MAX_EMBED_EXTRACT_CHARS {
         break;
      }
   }
   parts.join("\n\n").trim().to_owned()
}

pub fn stored_message_from_json(val: &JsonValue) -> Option<StoredMessage> {
   let id = val.get("id").and_then(|v| v.unsigned())?;
   let channel_id = val.get("channel_id").and_then(|v| v.unsigned())?;
   let author = val.get("author");
   let author_id = author.as_ref().and_then(|a| a.get("id")).and_then(|v| v.unsigned());
   let author_bot = author
      .as_ref()
      .and_then(|a| a.get("bot"))
      .and_then(|v| v.boolean())
      .unwrap_or(false);
   let msg_type = val.get("type").and_then(|v| v.unsigned());
   let content = val.get("content").and_then(|v| v.text()).unwrap_or_default();
   let extracted_text = extract_text_from_json(val);

   let ref_obj = val.get("referenced_message");
   let ref_message_id = val
      .get("message_reference")
      .and_then(|r| r.get("message_id"))
      .and_then(|v| v.unsigned())
      .or_else(|| ref_obj.as_ref().and_then(|r| r.get("id")).and_then(|v| v.unsigned()));
   let ref_author_id = ref_obj
      .as_ref()
      .and_then(|r| r.get("author"))
      .and_then(|a| a.get("id"))
      .and_then(|v| v.unsigned());
   let ref_content = ref_obj.as_ref().and_then(|r| r.get("content")).and_then(|v| v.text());

   Some(StoredMessage {
      id,
      channel_id,
      author_id,
      author_bot,
      msg_type,
      content,
      extracted_text,
      ref_message_id,
      ref_author_id,
      ref_content,
   })
}

// ─── LRU Cache + Backoff + Runtime State ───

#[derive(Clone, Debug)]
pub struct BackoffState {
   pub until:    u64,
   pub failures: u32,
   pub reason:   String,
   pub daily:    bool,
}

#[derive(Clone, Debug)]
pub struct PendingBatchTask {
   pub task_id:     String,
   pub message_id:  u64,
   pub channel_id:  u64,
   pub text:        String,
   pub target_lang: String,
   pub engine:      String,
   pub cache_key:   String,
   pub custom_prompt: String,
   pub tone:        String,
   pub target:      ProviderTarget,
}

pub struct AppState {
   pub discord_locale:      String,
   pub current_user_id:     Option<u64>,
   pub channels:            Vec<ChannelConfig>,
   pub channels_loaded:     bool,
   pub channel_names:       HashMap<u64, String>,
   pub thread_parents:      HashMap<u64, u64>,
   pub thread_checked:      HashSet<u64>,

   // Translation cache (key -> translated string; empty string = cached unchanged/skip)
   pub cache_map:           HashMap<String, String>,
   pub cache_order:         VecDeque<String>,
   pub cache_dirty:         bool,
   pub cache_save_pending:  bool,
   pub cache_generation:    u64,

   // Displayed/UI state
   pub displayed_by_msg:    HashMap<u64, String>,
   pub in_flight_msgs:      HashSet<u64>,
   pub failed_msgs:         HashSet<u64>,
   pub fade_in_started:     HashMap<u64, u64>,
   pub lookup_attempted:    HashSet<u64>,
   pub loading_started_at:  Option<u64>,
   pub loading_loop_active: bool,

   // Outgoing originals: (channel_id, normalized_translated_text) -> original_text
   pub outgoing_by_text:    HashMap<(u64, String), String>,
   pub outgoing_by_msg:     HashMap<u64, String>,
   pub outgoing_order:      VecDeque<(u64, String)>,
   pub outgoing_in_flight:  HashSet<u64>,

   // Conversation history per channel
   pub msg_by_id:           HashMap<u64, StoredMessage>,
   pub msg_order:           VecDeque<u64>,
   pub channel_history:     HashMap<u64, Vec<u64>>,
   pub tracked_channels:    VecDeque<u64>,

   // Debounced batching per channel
   pub batch_queues:        HashMap<u64, Vec<PendingBatchTask>>,
   pub batch_timer_active:  HashSet<u64>,
   pub next_task_seq:       u64,

   // Language detection cache: channel_id -> (sample_key, lang, expires_at)
   pub detected_langs:      HashMap<u64, (String, String, u64)>,

   // Backoff & daily quota locks: scope_hash -> BackoffState
   pub backoffs:            HashMap<String, BackoffState>,

   // Toast deduplication
   pub recent_toasts:       HashMap<String, u64>,
}

impl Default for AppState {
   fn default() -> Self {
      Self {
         discord_locale:      "en".into(),
         current_user_id:     None,
         channels:            Vec::new(),
         channels_loaded:     false,
         channel_names:       HashMap::new(),
         thread_parents:      HashMap::new(),
         thread_checked:      HashSet::new(),
         cache_map:           HashMap::new(),
         cache_order:         VecDeque::new(),
         cache_dirty:         false,
         cache_save_pending:  false,
         cache_generation:    1,
         displayed_by_msg:    HashMap::new(),
         in_flight_msgs:      HashSet::new(),
         failed_msgs:         HashSet::new(),
         fade_in_started:     HashMap::new(),
         lookup_attempted:    HashSet::new(),
         loading_started_at:  None,
         loading_loop_active: false,
         outgoing_by_text:    HashMap::new(),
         outgoing_by_msg:     HashMap::new(),
         outgoing_order:      VecDeque::new(),
         outgoing_in_flight:  HashSet::new(),
         msg_by_id:           HashMap::new(),
         msg_order:           VecDeque::new(),
         channel_history:     HashMap::new(),
         tracked_channels:    VecDeque::new(),
         batch_queues:        HashMap::new(),
         batch_timer_active:  HashSet::new(),
         next_task_seq:       1,
         detected_langs:      HashMap::new(),
         backoffs:            HashMap::new(),
         recent_toasts:       HashMap::new(),
      }
   }
}

thread_local! {
   pub static STATE: RefCell<AppState> = RefCell::new(AppState::default());
}

impl AppState {
   pub fn load_channels(&mut self) {
      if self.channels_loaded {
         return;
      }
      self.channels_loaded = true;
      let Some(raw) = storage::get(CHANNELS_STORAGE_KEY) else {
         return;
      };
      let Some(val) = JsonValue::parse(&raw) else {
         return;
      };
      self.channels.clear();
      for item in val.items() {
         let Some(id) = item.get("id").and_then(|v| v.unsigned()) else {
            continue;
         };
         self.channels.push(ChannelConfig {
            id,
            name: item.get("name").and_then(|v| v.text()).unwrap_or_default(),
            lang: item
               .get("lang")
               .and_then(|v| v.text())
               .filter(|s| !s.is_empty())
               .unwrap_or_else(|| "auto".into()),
            engine: item
               .get("engine")
               .and_then(|v| v.text())
               .filter(|s| !s.is_empty())
               .unwrap_or_else(|| "default".into()),
            ai_custom_prompt: item.get("aiCustomPrompt").and_then(|v| v.text()).unwrap_or_default(),
            outgoing_custom_prompt: item
               .get("outgoingCustomPrompt")
               .and_then(|v| v.text())
               .unwrap_or_default(),
         });
      }
   }

   pub fn save_channels(&self) {
      let mut out = String::from("[");
      for (i, ch) in self.channels.iter().enumerate() {
         if i > 0 {
            out.push(',');
         }
         out.push_str(&format!(
            "{{\"id\":{},\"name\":{},\"lang\":{},\"engine\":{},\"aiCustomPrompt\":{},\"outgoingCustomPrompt\":{}}}",
            json_escape(&ch.id.to_string()),
            json_escape(&ch.name),
            json_escape(&ch.lang),
            json_escape(&ch.engine),
            json_escape(&ch.ai_custom_prompt),
            json_escape(&ch.outgoing_custom_prompt),
         ));
      }
      out.push(']');
      let _ = storage::set(CHANNELS_STORAGE_KEY, &out);
   }

   pub fn get_channel_config(&mut self, channel_id: u64, cfg: &PluginSettings) -> EffectiveChannel {
      self.load_channels();
      let is_whitelist = cfg.translation_mode == "whitelist";
      if let Some(ch) = self.channels.iter().find(|c| c.id == channel_id).cloned() {
         return EffectiveChannel {
            allowed:        true,
            config:         Some(ch),
            inherited_from: None,
         };
      }
      if let Some(&parent_id) = self.thread_parents.get(&channel_id)
         && let Some(ch) = self.channels.iter().find(|c| c.id == parent_id).cloned()
      {
         return EffectiveChannel {
            allowed:        true,
            config:         Some(ch),
            inherited_from: Some(parent_id),
         };
      }
      EffectiveChannel {
         allowed:        !is_whitelist,
         config:         None,
         inherited_from: None,
      }
   }

   pub fn upsert_channel(&mut self, updated: ChannelConfig) {
      self.load_channels();
      if let Some(existing) = self.channels.iter_mut().find(|c| c.id == updated.id) {
         *existing = updated;
      } else {
         self.channels.push(updated);
      }
      self.save_channels();
   }

   pub fn remove_channel(&mut self, channel_id: u64) {
      self.load_channels();
      self.channels.retain(|c| c.id != channel_id);
      self.save_channels();
   }

   pub fn effective_engine(&self, config: Option<&ChannelConfig>, cfg: &PluginSettings) -> String {
      match config {
         Some(c) if !c.engine.is_empty() && c.engine != "default" => c.engine.clone(),
         _ => cfg.translation_engine.clone(),
      }
   }

   pub fn cache_key(
      &mut self,
      channel_id: u64,
      engine: &str,
      target_lang: &str,
      source_text: &str,
      cfg: &PluginSettings,
   ) -> String {
      let ch = self.get_channel_config(channel_id, cfg).config;
      let prompt = ch.as_ref().map(|c| c.ai_custom_prompt.as_str()).unwrap_or("");
      let (model, endpoint) = Provider::from_engine(engine)
         .map(|p| {
            let t = cfg.provider_target(p);
            (t.model, t.endpoint)
         })
         .unwrap_or_default();
      let ctx = format!(
         "{engine}|{model}|{endpoint}|{target_lang}|{prompt}|{}|{TRANSLATION_PROMPT_REVISION}",
         cfg.translation_tone
      );
      format!("v2:{}:{}", fingerprint(&ctx), fingerprint(source_text))
   }

   pub fn load_cache(&mut self) {
      let Some(raw) = storage::get(CACHE_STORAGE_KEY) else {
         return;
      };
      let Some(val) = JsonValue::parse(&raw) else {
         return;
      };
      for (k, v) in val.entries() {
         let text = v
            .text()
            .or_else(|| v.get("t").and_then(|x| x.text()))
            .unwrap_or_default();
         self.cache_map.insert(k.clone(), text);
         self.cache_order.push_back(k);
      }
      while self.cache_order.len() > CACHE_PERSISTENT_MAX_SIZE {
         if let Some(old) = self.cache_order.pop_front() {
            self.cache_map.remove(&old);
         }
      }
   }

   pub fn cache_get(&self, key: &str) -> Option<&String> {
      self.cache_map.get(key)
   }

   pub fn cache_set(&mut self, key: String, value: String) {
      if !self.cache_map.contains_key(&key) {
         self.cache_order.push_back(key.clone());
      }
      self.cache_map.insert(key, value);
      while self.cache_order.len() > CACHE_MAX_SIZE.max(CACHE_PERSISTENT_MAX_SIZE) {
         if let Some(old) = self.cache_order.pop_front() {
            self.cache_map.remove(&old);
         }
      }
      self.cache_dirty = true;
   }

   pub fn cache_remove(&mut self, key: &str) {
      if self.cache_map.remove(key).is_some() {
         self.cache_order.retain(|k| k != key);
         self.cache_dirty = true;
      }
   }

   pub fn mark_failed(&mut self, msg_id: u64) {
      if self.failed_msgs.len() >= 500 {
         self.failed_msgs.clear();
      }
      self.failed_msgs.insert(msg_id);
   }

   pub fn flush_cache_to_disk(&mut self) -> bool {
      if !self.cache_dirty {
         return true;
      }
      self.cache_dirty = false;
      let start = self.cache_order.len().saturating_sub(CACHE_PERSISTENT_MAX_SIZE);
      let mut out = String::from("{");
      let mut first = true;
      for key in self.cache_order.iter().skip(start) {
         if let Some(val) = self.cache_map.get(key) {
            if !first {
               out.push(',');
            }
            first = false;
            out.push_str(&json_escape(key));
            out.push(':');
            out.push_str(&json_escape(val));
         }
      }
      out.push('}');
      storage::set(CACHE_STORAGE_KEY, &out).is_ok()
   }

   pub fn clear_all_caches(&mut self) -> bool {
      self.cache_generation = self.cache_generation.wrapping_add(1);
      self.cache_map.clear();
      self.cache_order.clear();
      self.cache_dirty = false;
      self.displayed_by_msg.clear();
      self.in_flight_msgs.clear();
      self.failed_msgs.clear();
      self.fade_in_started.clear();
      self.loading_started_at = None;
      self.lookup_attempted.clear();
      self.outgoing_by_text.clear();
      self.outgoing_by_msg.clear();
      self.outgoing_order.clear();
      self.detected_langs.clear();
      self.backoffs.clear();
      self.batch_queues.clear();
      storage::delete(QUOTA_STORAGE_KEY);
      storage::set(CACHE_STORAGE_KEY, "{}").is_ok()
   }

   pub fn remember_outgoing(&mut self, channel_id: u64, translated: &str, original: &str) {
      let key = (channel_id, translated.trim().to_owned());
      if !self.outgoing_by_text.contains_key(&key) {
         self.outgoing_order.push_back(key.clone());
      }
      self.outgoing_by_text.insert(key, original.to_owned());
      while self.outgoing_order.len() > MAX_OUTGOING_ENTRIES {
         if let Some(old) = self.outgoing_order.pop_front() {
            self.outgoing_by_text.remove(&old);
         }
      }
   }

   pub fn get_outgoing_original(&mut self, channel_id: u64, content: &str, message_id: u64) -> Option<String> {
      if let Some(orig) = self.outgoing_by_msg.get(&message_id) {
         return Some(orig.clone());
      }
      let key = (channel_id, content.trim().to_owned());
      if let Some(orig) = self.outgoing_by_text.get(&key).cloned() {
         self.outgoing_by_msg.insert(message_id, orig.clone());
         return Some(orig);
      }
      None
   }

   pub fn record_message(&mut self, msg: StoredMessage) {
      let id = msg.id;
      let ch_id = msg.channel_id;
      if !self.msg_by_id.contains_key(&id) {
         self.msg_order.push_back(id);
      }
      self.msg_by_id.insert(id, msg);
      while self.msg_order.len() > 2000 {
         if let Some(old) = self.msg_order.pop_front() {
            self.msg_by_id.remove(&old);
         }
      }

      if !self.channel_history.contains_key(&ch_id) {
         self.tracked_channels.push_back(ch_id);
         while self.tracked_channels.len() > MAX_TRACKED_CHANNELS {
            if let Some(old_ch) = self.tracked_channels.pop_front() {
               self.channel_history.remove(&old_ch);
            }
         }
      }
      let list = self.channel_history.entry(ch_id).or_default();
      if !list.contains(&id) {
         list.push(id);
         if list.len() > MAX_CHANNEL_HISTORY {
            list.remove(0);
         }
      }
   }

   pub fn delete_message(&mut self, channel_id: u64, message_id: u64) {
      self.msg_by_id.remove(&message_id);
      if let Some(list) = self.channel_history.get_mut(&channel_id) {
         list.retain(|&id| id != message_id);
      }
   }

   pub fn build_context(&self, channel_id: u64, batch_ids: &[u64], use_context: bool) -> Vec<ContextEntry> {
      if !use_context {
         return Vec::new();
      }
      let Some(ids) = self.channel_history.get(&channel_id) else {
         return Vec::new();
      };
      let batch_set: HashSet<u64> = batch_ids.iter().copied().collect();
      let earliest = batch_ids.iter().copied().min();

      let mut selected: Vec<StoredMessage> = Vec::new();
      let mut selected_ids: HashSet<u64> = HashSet::new();

      // Reply targets first (up to 2)
      for &bid in &batch_set {
         if selected.len() >= 2 {
            break;
         }
         if let Some(m) = self.msg_by_id.get(&bid)
            && let Some(ref_id) = m.ref_message_id
            && !batch_set.contains(&ref_id)
            && !selected_ids.contains(&ref_id)
         {
            if let Some(target) = self.msg_by_id.get(&ref_id) {
               if !snippet_of(&target.content).is_empty() {
                  selected.push(target.clone());
                  selected_ids.insert(ref_id);
               }
            } else if let Some(ref rc) = m.ref_content
               && !snippet_of(rc).is_empty()
            {
               selected.push(StoredMessage {
                  id:             ref_id,
                  channel_id,
                  author_id:      m.ref_author_id,
                  author_bot:     false,
                  msg_type:       None,
                  content:        rc.clone(),
                  extracted_text: rc.clone(),
                  ref_message_id: None,
                  ref_author_id:  None,
                  ref_content:    None,
               });
               selected_ids.insert(ref_id);
            }
         }
      }

      // Preceding messages
      let mut all: Vec<&StoredMessage> = ids.iter().filter_map(|id| self.msg_by_id.get(id)).collect();
      all.sort_by_key(|m| m.id);
      let mut preceding: Vec<StoredMessage> = Vec::new();
      for m in all.into_iter().rev() {
         if preceding.len() >= MAX_CONTEXT_ENTRIES {
            break;
         }
         if batch_set.contains(&m.id) || selected_ids.contains(&m.id) {
            continue;
         }
         if let Some(e) = earliest
            && m.id >= e
         {
            continue;
         }
         if snippet_of(&m.content).is_empty() {
            continue;
         }
         preceding.push(m.clone());
         selected_ids.insert(m.id);
      }

      selected.extend(preceding);
      selected.sort_by_key(|m| m.id);
      if selected.len() > MAX_CONTEXT_ENTRIES {
         selected = selected.split_off(selected.len() - MAX_CONTEXT_ENTRIES);
      }

      let mut speakers: HashMap<u64, String> = HashMap::new();
      let mut speaker_label = |author_id: Option<u64>| -> String {
         let Some(aid) = author_id else {
            return "U?".into();
         };
         if let Some(existing) = speakers.get(&aid) {
            return existing.clone();
         }
         let label = format!("U{}", speakers.len() + 1);
         speakers.insert(aid, label.clone());
         label
      };

      let mut entries = Vec::new();
      let mut total = 0usize;
      for m in selected {
         let text = snippet_of(&m.content);
         if text.is_empty() {
            continue;
         }
         if total + text.len() > MAX_TOTAL_CONTEXT_CHARS && !entries.is_empty() {
            break;
         }
         let ref_author = m
            .ref_message_id
            .and_then(|rid| self.msg_by_id.get(&rid).and_then(|rm| rm.author_id))
            .or(m.ref_author_id);
         let speaker = speaker_label(m.author_id);
         let reply_to = ref_author.map(|ra| speaker_label(Some(ra)));
         total += text.len();
         entries.push(ContextEntry {
            speaker,
            text,
            reply_to,
         });
      }
      entries
   }

   pub fn load_daily_locks(&mut self) {
      let Some(raw) = storage::get(QUOTA_STORAGE_KEY) else {
         return;
      };
      let Some(val) = JsonValue::parse(&raw) else {
         return;
      };
      let now = host::now();
      for (k, v) in val.entries() {
         if let Some(until) = v.unsigned()
            && until > now
         {
            self.backoffs.insert(
               k,
               BackoffState {
                  until,
                  failures: 1,
                  reason: "Daily quota reached.".into(),
                  daily: true,
               },
            );
         }
      }
   }

   pub fn save_daily_locks(&self) {
      let now = host::now();
      let mut out = String::from("{");
      let mut first = true;
      for (k, b) in &self.backoffs {
         if b.daily && b.until > now {
            if !first {
               out.push(',');
            }
            first = false;
            out.push_str(&json_escape(k));
            out.push(':');
            out.push_str(&b.until.to_string());
         }
      }
      out.push('}');
      let _ = storage::set(QUOTA_STORAGE_KEY, &out);
   }

   pub fn check_backoff(&self, scope: &str) -> Option<(u64, String)> {
      let now = host::now();
      let b = self.backoffs.get(scope)?;
      if b.until > now {
         Some((b.until - now, b.reason.clone()))
      } else {
         None
      }
   }

   pub fn record_backoff_success(&mut self, scope: &str) {
      if let Some(removed) = self.backoffs.remove(scope)
         && removed.daily
      {
         self.save_daily_locks();
      }
   }

   pub fn record_backoff_failure(&mut self, scope: &str, wait_ms: u64, reason: String, daily: bool) {
      let now = host::now();
      let entry = self.backoffs.entry(scope.to_owned()).or_insert(BackoffState {
         until:    0,
         failures: 0,
         reason:   String::new(),
         daily:    false,
      });
      entry.failures = entry.failures.saturating_add(1);
      let backoff_ms = if daily {
         wait_ms
      } else if wait_ms > 0 {
         wait_ms.min(300_000)
      } else {
         (2_000u64 << (entry.failures.saturating_sub(1).min(5))).min(120_000)
      };
      entry.until = now + backoff_ms;
      entry.reason = reason;
      entry.daily = daily;
      if daily {
         self.save_daily_locks();
      }
   }
}

fn snippet_of(content: &str) -> String {
   let cleaned = prose_of(content);
   let cleaned = cleaned.trim();
   if cleaned.is_empty() {
      return String::new();
   }
   if cleaned.chars().count() > MAX_SNIPPET_CHARS {
      let mut s: String = cleaned.chars().take(MAX_SNIPPET_CHARS - 1).collect();
      s.push('…');
      s
   } else {
      cleaned.to_owned()
   }
}

pub fn format_duration_short(ms: u64) -> String {
   let secs = (ms + 999) / 1000;
   if secs < 60 {
      format!("{secs}s")
   } else if secs < 3600 {
      format!("{}m", (secs + 59) / 60)
   } else {
      format!("{}h", (secs + 3599) / 3600)
   }
}
