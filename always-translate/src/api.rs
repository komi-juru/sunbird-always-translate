use std::collections::HashMap;

use sunbird_sdk::{USER_SETTINGS, UserSettings};

use crate::core::{
   ContextEntry,
   Provider,
   build_batch_translation_prompt,
   build_batch_user_prompt,
   build_chat_system_prompt,
   build_chat_user_prompt,
   build_detection_prompt,
   build_outgoing_system_prompt,
   build_outgoing_user_prompt,
   detect_script_locally,
   extract_json_candidate,
   has_letter,
   is_latin_script_target,
   is_loopback_endpoint,
   json_escape,
   may_already_be_in_language,
   normalize_language_code,
   prose_of,
   restore_tokens,
   split_translation_text,
   strip_think_tags,
   strip_unicode_emojis,
   tokenize_text,
   validate_chat_endpoint,
};
use crate::state::{
   PluginSettings,
   ProviderTarget,
   STATE,
   StoredMessage,
   format_duration_short,
   stored_message_from_json,
};
use crate::sunbird::plugin::{
   host,
   http::{self, FetchError, Method, Request},
   json::Value as JsonValue,
   log::{self, Level},
   stores::{self, Cell},
};

const GEMINI_TEMPERATURE: f32 = 0.3;
const DETECT_CACHE_TTL_MS: u64 = 10 * 60_000;

#[derive(Clone, Debug)]
pub struct ApiError {
   pub status:         Option<u16>,
   pub message:        String,
   pub retry_after_ms: u64,
   pub daily_quota:    bool,
   pub retryable:      bool,
}

impl ApiError {
   pub fn simple(message: impl Into<String>) -> Self {
      Self {
         status:         None,
         message:        message.into(),
         retry_after_ms: 0,
         daily_quota:    false,
         retryable:      false,
      }
   }

   pub fn display_with_status(&self) -> String {
      match self.status {
         Some(s) if s > 0 => format!("({s}) {}", self.message),
         _ => self.message.clone(),
      }
   }
}

pub fn describe_api_error(status: Option<u16>, code: Option<&str>, message: &str) -> String {
   let lower = message.to_ascii_lowercase();
   if lower.contains("timeout") || lower.contains("timed out") {
      return "Request timed out".into();
   }
   if lower.contains("api key") && lower.contains("missing") {
      return "API key missing".into();
   }
   if code == Some("API_KEY_INVALID")
      || status == Some(401)
      || (lower.contains("api") && lower.contains("invalid"))
   {
      return "Invalid API key".into();
   }
   if status == Some(403) || lower.contains("access denied") {
      return "Access denied: check API permissions or region".into();
   }
   if status == Some(402) || lower.contains("insufficient") && lower.contains("balance") {
      return "Insufficient API balance".into();
   }
   if status == Some(404) {
      return "Model or API endpoint not found".into();
   }
   if status == Some(456) || lower.contains("per day") || lower.contains("daily") {
      return "API daily quota exceeded".into();
   }
   if status == Some(429) || code == Some("RESOURCE_EXHAUSTED") || lower.contains("rate limit") {
      return "API rate limit exceeded".into();
   }
   if status.is_some_and(|s| s >= 500) {
      return "API server unavailable".into();
   }
   if lower.contains("safety") || lower.contains("blocked") {
      return "Translation blocked by content filter".into();
   }
   if status == Some(400) || status == Some(422) {
      return "Invalid API request: check model and settings".into();
   }
   if let Some(s) = status {
      format!("API request failed (HTTP {s})")
   } else if !message.is_empty() {
      message.to_owned()
   } else {
      "Translation failed".into()
   }
}

fn next_pacific_midnight_ms(now_ms: u64) -> u64 {
   // Approximate Pacific midnight (UTC-8 = +8h from UTC midnight, conservative).
   const DAY_MS: u64 = 86_400_000;
   const OFFSET_MS: u64 = 8 * 3_600_000;
   let shifted = now_ms.saturating_sub(OFFSET_MS);
   let next_day = ((shifted / DAY_MS) + 1) * DAY_MS + OFFSET_MS;
   next_day.saturating_sub(now_ms).clamp(60_000, DAY_MS)
}

fn parse_http_error(status: u16, raw: &str, headers: &[(String, String)], is_gemini: bool) -> ApiError {
   let mut code: Option<String> = None;
   let mut msg = raw.to_owned();
   if let Some(val) = JsonValue::parse(raw)
      && let Some(err) = val.get("error")
   {
      if let Some(m) = err.get("message").and_then(|v| v.text()) {
         msg = m;
      }
      if let Some(details) = err.get("details") {
         for d in details.items() {
            if let Some(reason) = d.get("reason").and_then(|v| v.text()) {
               code = Some(reason);
               break;
            }
         }
      }
      if code.is_none() {
         code = err
            .get("status")
            .and_then(|v| v.text())
            .or_else(|| err.get("code").and_then(|v| v.text()));
      }
   }

   let mut retry_after_ms = headers
      .iter()
      .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
      .and_then(|(_, v)| v.trim().parse::<u64>().ok())
      .map(|s| (s * 1000).min(300_000))
      .unwrap_or(0);

   // Extract Gemini `"retryDelay": "12.5s"` if present
   if is_gemini && status == 429 {
      if let Some(pos) = raw.find("\"retryDelay\"")
         && let Some(colon) = raw[pos..].find(':')
      {
         let after = raw[pos + colon + 1..].trim_start();
         if let Some(quoted) = after.strip_prefix('"')
            && let Some(end) = quoted.find('"')
         {
            let delay_str = quoted[..end].trim_end_matches('s');
            if let Ok(secs) = delay_str.parse::<f64>()
               && secs.is_finite()
               && secs > 0.0
            {
               retry_after_ms = retry_after_ms.max((secs * 1000.0) as u64).min(300_000);
            }
         }
      }
   }

   let lower_all = format!("{} {}", msg, raw).to_ascii_lowercase();
   let daily_quota = is_gemini && status == 429 && (lower_all.contains("per day") || lower_all.contains("daily"));
   let friendly = if daily_quota {
      "Daily quota reached.".to_owned()
   } else {
      describe_api_error(Some(status), code.as_deref(), &msg)
   };

   ApiError {
      status:         Some(status),
      message:        friendly,
      retry_after_ms,
      daily_quota,
      retryable:      status >= 500,
   }
}

pub struct CompletionRequest {
   pub system:        String,
   pub user:          String,
   pub json:          bool,
   pub gemini_schema: Option<&'static str>,
   pub max_tokens:    u32,
   pub temperature:   f32,
   pub retry:         bool,
}

const GEMINI_BATCH_SCHEMA: &str =
   r#"{"type":"ARRAY","items":{"type":"OBJECT","properties":{"id":{"type":"STRING"},"text":{"type":"STRING"}},"required":["id","text"]}}"#;

fn gemini_thinking_json(model: &str) -> Option<&'static str> {
   let lower = model.to_ascii_lowercase();
   if lower.contains("pro") {
      return None;
   }
   if lower.starts_with("gemini-3") {
      return Some(r#"{"thinkingLevel":"MINIMAL"}"#);
   }
   if lower.starts_with("gemini-2.5") {
      return Some(r#"{"thinkingBudget":0}"#);
   }
   None
}

async fn run_gemini(target: &ProviderTarget, req: &CompletionRequest) -> Result<String, ApiError> {
   let model = target.model.trim();
   if model.is_empty()
      || model.len() > 100
      || !model
         .bytes()
         .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
   {
      return Err(ApiError::simple("Invalid Gemini model name"));
   }

   let mut gen_cfg = format!(r#"{{"temperature":{}"#, req.temperature);
   if let Some(tc) = gemini_thinking_json(model) {
      gen_cfg.push_str(r#","thinkingConfig":"#);
      gen_cfg.push_str(tc);
   }
   if req.json {
      gen_cfg.push_str(r#","responseMimeType":"application/json""#);
   }
   if let Some(schema) = req.gemini_schema {
      gen_cfg.push_str(r#","responseSchema":"#);
      gen_cfg.push_str(schema);
   }
   gen_cfg.push('}');

   let body = format!(
      r#"{{"systemInstruction":{{"parts":[{{"text":{}}}]}},"contents":[{{"role":"user","parts":[{{"text":{}}}]}}],"generationConfig":{}}}"#,
      json_escape(&req.system),
      json_escape(&req.user),
      gen_cfg,
   );

   let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent");
   let res = http::fetch(Request {
      method:  Method::Post,
      url,
      headers: vec![
         ("Content-Type".into(), "application/json".into()),
         ("x-goog-api-key".into(), target.api_key.clone()),
      ],
      body:    Some(body.into_bytes()),
   })
   .await
   .map_err(|err| map_fetch_error(err))?;

   let raw = String::from_utf8_lossy(&res.body).into_owned();
   if !(200..300).contains(&res.status) {
      return Err(parse_http_error(res.status, &raw, &res.headers, true));
   }

   let val = JsonValue::parse(&raw).ok_or_else(|| ApiError::simple("Invalid JSON from Gemini API"))?;
   let cand = val.get("candidates").and_then(|c| c.items().into_iter().next());
   let text = cand
      .as_ref()
      .and_then(|c| c.get("content"))
      .and_then(|c| c.get("parts"))
      .and_then(|p| p.items().into_iter().next())
      .and_then(|p| p.get("text"))
      .and_then(|t| t.text());

   if let Some(t) = text
      && !t.trim().is_empty()
   {
      return Ok(t.trim().to_owned());
   }

   let blocked = val
      .get("promptFeedback")
      .and_then(|f| f.get("blockReason"))
      .and_then(|v| v.text())
      .is_some()
      || cand
         .as_ref()
         .and_then(|c| c.get("finishReason"))
         .and_then(|v| v.text())
         .is_some_and(|r| matches!(r.as_str(), "SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST"));

   Err(ApiError {
      status:         None,
      message:        if blocked {
         "Translation blocked by content filter".into()
      } else {
         "Empty response from Gemini API".into()
      },
      retry_after_ms: 0,
      daily_quota:    false,
      retryable:      !blocked,
   })
}

async fn run_openai(target: &ProviderTarget, req: &CompletionRequest) -> Result<String, ApiError> {
   let url = validate_chat_endpoint(&target.endpoint)
      .ok_or_else(|| ApiError::simple("API endpoint must be an https:// URL (or http://localhost)"))?;

   let model = target.model.trim();
   let lower = model.to_ascii_lowercase();
   let is_gpt5 = lower.starts_with("gpt-5");
   let is_o_series = lower.starts_with('o') && lower.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
   let reasoning = is_gpt5 || is_o_series;
   let max_tokens = if is_o_series {
      req.max_tokens + 4096
   } else {
      req.max_tokens
   };

   let mut body = format!(
      r#"{{"model":{},"messages":[{{"role":"system","content":{}}},{{"role":"user","content":{}}}],"max_completion_tokens":{}"#,
      json_escape(model),
      json_escape(&req.system),
      json_escape(&req.user),
      max_tokens,
   );
   if req.json {
      body.push_str(r#","response_format":{"type":"json_object"}"#);
   }
   if reasoning {
      let effort = if is_gpt5 { "none" } else { "low" };
      body.push_str(&format!(r#","reasoning_effort":"{effort}""#));
   } else {
      body.push_str(&format!(r#","temperature":{}"#, req.temperature));
   }
   body.push('}');

   let mut headers = vec![("Content-Type".into(), "application/json".into())];
   if !target.api_key.is_empty() {
      headers.push(("Authorization".into(), format!("Bearer {}", target.api_key)));
   }

   let res = http::fetch(Request {
      method: Method::Post,
      url,
      headers,
      body: Some(body.into_bytes()),
   })
   .await
   .map_err(map_fetch_error)?;

   let raw = String::from_utf8_lossy(&res.body).into_owned();
   if !(200..300).contains(&res.status) {
      return Err(parse_http_error(res.status, &raw, &res.headers, false));
   }

   let val = JsonValue::parse(&raw).ok_or_else(|| ApiError::simple("Invalid JSON from OpenAI API"))?;
   let content = val
      .get("choices")
      .and_then(|c| c.items().into_iter().next())
      .and_then(|c| c.get("message"))
      .and_then(|m| m.get("content"))
      .and_then(|v| v.text());

   if let Some(text) = content
      && !text.trim().is_empty()
   {
      return Ok(text.trim().to_owned());
   }
   Err(ApiError {
      status:         None,
      message:        "Empty response from OpenAI API".into(),
      retry_after_ms: 0,
      daily_quota:    false,
      retryable:      true,
   })
}

fn map_fetch_error(err: FetchError) -> ApiError {
   match err {
      FetchError::BadUrl => ApiError::simple("Invalid API URL"),
      FetchError::Timeout => ApiError {
         status:         None,
         message:        "Request timed out".into(),
         retry_after_ms: 0,
         daily_quota:    false,
         retryable:      false,
      },
      FetchError::TooLarge => ApiError::simple("API response too large"),
      FetchError::Network(msg) => ApiError {
         status:         None,
         message:        if msg.is_empty() {
            "Network connection failed".into()
         } else {
            format!("Network error: {msg}")
         },
         retry_after_ms: 0,
         daily_quota:    false,
         retryable:      true,
      },
   }
}

pub async fn complete(target: &ProviderTarget, req: &CompletionRequest, bypass_backoff: bool) -> Result<String, ApiError> {
   if target.api_key.is_empty()
      && !(target.provider == Provider::OpenAi && is_loopback_endpoint(&target.endpoint))
   {
      return Err(ApiError::simple(format!(
         "{} API key missing",
         target.provider.display_name()
      )));
   }

   let scope = target.scope_hash();
   if !bypass_backoff {
      let paused = STATE.with_borrow(|st| st.check_backoff(&scope));
      if let Some((rem_ms, reason)) = paused {
         return Err(ApiError::simple(format!(
            "{reason} Try again in {}.",
            format_duration_short(rem_ms)
         )));
      }
   }

   let attempt = async || match target.provider {
      Provider::Gemini => run_gemini(target, req).await,
      Provider::OpenAi => run_openai(target, req).await,
   };

   let result = match attempt().await {
      Ok(ok) => Ok(ok),
      Err(err) if req.retry && err.retryable => attempt().await,
      Err(err) => Err(err),
   };

   match &result {
      Ok(_) => {
         STATE.with_borrow_mut(|st| st.record_backoff_success(&scope));
      },
      Err(err) => {
         if err.daily_quota {
            let wait = next_pacific_midnight_ms(host::now());
            STATE.with_borrow_mut(|st| {
               st.record_backoff_failure(&scope, wait, err.message.clone(), true);
            });
         } else if matches!(err.status, Some(401 | 402 | 403 | 429)) || err.status.is_some_and(|s| s >= 500) {
            STATE.with_borrow_mut(|st| {
               st.record_backoff_failure(&scope, err.retry_after_ms, err.message.clone(), false);
            });
         }
      },
   }

   result
}

// ─── High-Level Translation Helpers ───

pub async fn translate_direct_raw(
   target: &ProviderTarget,
   text: &str,
   target_lang: &str,
   custom_prompt: &str,
   tone: &str,
   context: &[ContextEntry],
) -> Result<String, ApiError> {
   let system = build_outgoing_system_prompt(target_lang, custom_prompt, tone);
   let user = build_outgoing_user_prompt(text, context);
   let raw = complete(
      target,
      &CompletionRequest {
         system,
         user,
         json: false,
         gemini_schema: None,
         max_tokens: 1024,
         temperature: GEMINI_TEMPERATURE,
         retry: true,
      },
      false,
   )
   .await?;
   Ok(strip_think_tags(&raw))
}

pub async fn translate_batch_raw(
   target: &ProviderTarget,
   messages: &[(String, String)],
   target_lang: &str,
   custom_prompt: &str,
   tone: &str,
   context: &[ContextEntry],
) -> Result<HashMap<String, String>, ApiError> {
   if messages.is_empty() {
      return Ok(HashMap::new());
   }
   let req = match target.provider {
      Provider::Gemini => CompletionRequest {
         system:        build_batch_translation_prompt(target_lang, custom_prompt, tone),
         user:          build_batch_user_prompt(messages, context),
         json:          true,
         gemini_schema: Some(GEMINI_BATCH_SCHEMA),
         max_tokens:    8192,
         temperature:   GEMINI_TEMPERATURE,
         retry:         true,
      },
      Provider::OpenAi => CompletionRequest {
         system:        build_chat_system_prompt(),
         user:          build_chat_user_prompt(target_lang, custom_prompt, tone, messages, context),
         json:          true,
         gemini_schema: None,
         max_tokens:    8192,
         temperature:   GEMINI_TEMPERATURE,
         retry:         true,
      },
   };

   let raw = complete(target, &req, false).await?;
   parse_batch_response(&raw, messages)
}

fn parse_batch_response(raw: &str, expected: &[(String, String)]) -> Result<HashMap<String, String>, ApiError> {
   let candidate = extract_json_candidate(raw);
   let val = JsonValue::parse(&candidate)
      .ok_or_else(|| ApiError::simple("Invalid JSON response from translator"))?;

   let mut out = HashMap::new();
   let items = val.items();
   if !items.is_empty() {
      for item in items {
         if let (Some(id), Some(text)) = (
            item.get("id").and_then(|v| v.text()),
            item.get("text").and_then(|v| v.text()),
         ) {
            out.insert(id, text);
         }
      }
   } else {
      for (k, v) in val.entries() {
         if let Some(text) = v.text() {
            out.insert(k, text);
         }
      }
   }

   if out.is_empty() && !expected.is_empty() {
      return Err(ApiError::simple("API response is missing translations"));
   }
   Ok(out)
}

pub fn postprocess_translation(
   original: &str,
   tokenized_input: &str,
   raw_translated: &str,
   tokens: &[String],
   target_lang: &str,
   hide_emojis: bool,
) -> Result<Option<String>, ApiError> {
   let trimmed = raw_translated.trim();
   if trimmed.is_empty() {
      return Ok(None);
   }
   let restored = restore_tokens(trimmed, tokens)
      .ok_or_else(|| ApiError::simple("API response damaged a link or code placeholder"))?;
   let cleaned = if hide_emojis {
      strip_unicode_emojis(&restored).trim().to_owned()
   } else {
      restored.trim().to_owned()
   };
   if cleaned.is_empty() {
      return Ok(None);
   }
   if cleaned == original.trim() || trimmed == tokenized_input.trim() {
      if is_latin_script_target(target_lang) && !may_already_be_in_language(original, target_lang) {
         return Ok(None);
      }
      return Ok(None);
   }
   Ok(Some(cleaned))
}

pub async fn safe_translate_single(
   text: &str,
   target_lang: &str,
   provider: Provider,
   channel_id: u64,
   message_id: Option<u64>,
   custom_prompt: &str,
   cfg: &PluginSettings,
) -> Result<Option<String>, ApiError> {
   let tok = tokenize_text(text, false, false);
   if !has_letter(&prose_of(&tok.tokenized)) {
      return Ok(None);
   }
   let target = cfg.provider_target(provider);
   let batch_ids: Vec<u64> = message_id.into_iter().collect();
   let context = STATE.with_borrow(|st| st.build_context(channel_id, &batch_ids, true));

   let chunks = split_translation_text(&tok.tokenized);
   let mut combined = String::new();
   for chunk in &chunks {
      if chunk.text.trim().is_empty() {
         combined.push_str(&chunk.text);
      } else {
         let part = translate_direct_raw(
            &target,
            &chunk.text,
            target_lang,
            custom_prompt,
            &cfg.translation_tone,
            &context,
         )
         .await?;
         if part.trim().is_empty() {
            return Ok(None);
         }
         combined.push_str(&part);
      }
      combined.push_str(&chunk.separator);
   }

   postprocess_translation(
      text,
      &tok.tokenized,
      &combined,
      &tok.tokens,
      target_lang,
      false,
   )
}

// ─── Outgoing Language Detection ───

pub async fn detect_outgoing_language(
   channel_id: u64,
   provider: Provider,
   current_user_id: Option<u64>,
   cfg: &PluginSettings,
) -> Result<Option<String>, ApiError> {
   hydrate_channel_history(channel_id).await;

   let sample: Option<(u64, String)> = STATE.with_borrow(|st| {
      let ids = st.channel_history.get(&channel_id)?;
      let mut newest: Option<&StoredMessage> = None;
      for id in ids {
         let Some(m) = st.msg_by_id.get(id) else {
            continue;
         };
         if m.author_bot || m.author_id.is_none() || (current_user_id.is_some() && m.author_id == current_user_id) {
            continue;
         }
         if let Some(t) = m.msg_type
            && t != 0
            && t != 19
         {
            continue;
         }
         let prose = prose_of(&m.content);
         if prose.chars().filter(|c| c.is_alphabetic()).count() < 2 {
            continue;
         }
         if newest.is_none_or(|prev| m.id > prev.id) {
            newest = Some(m);
         }
      }
      newest.map(|m| {
         let t: String = prose_of(&m.content).chars().take(2000).collect();
         (m.id, t)
      })
   });

   let now = host::now();
   let cached = STATE.with_borrow(|st| st.detected_langs.get(&channel_id).cloned());
   let Some((sample_id, sample_text)) = sample else {
      return Ok(cached.and_then(|(_, lang, exp)| (exp > now).then_some(lang)));
   };

   if let Some(local) = detect_script_locally(&sample_text) {
      let lang = local.to_owned();
      STATE.with_borrow_mut(|st| {
         st.detected_langs
            .insert(channel_id, (sample_id.to_string(), lang.clone(), now + DETECT_CACHE_TTL_MS));
      });
      return Ok(Some(lang));
   }

   let sample_key = format!("{sample_id}:{sample_text}");
   if let Some((k, lang, exp)) = cached
      && (k == sample_key || exp > now)
   {
      return Ok(Some(lang));
   }

   let target = cfg.provider_target(provider);
   let raw = complete(
      &target,
      &CompletionRequest {
         system:        build_detection_prompt(),
         user:          json_escape(&sample_text),
         json:          true,
         gemini_schema: None,
         max_tokens:    100,
         temperature:   0.0,
         retry:         true,
      },
      false,
   )
   .await?;

   let candidate = extract_json_candidate(&raw);
   let parsed = JsonValue::parse(&candidate);
   let confident = parsed
      .as_ref()
      .and_then(|v| v.get("confident"))
      .and_then(|v| v.boolean())
      .unwrap_or(false);
   let lang = if confident {
      parsed
         .as_ref()
         .and_then(|v| v.get("language"))
         .and_then(|v| v.text())
         .and_then(|code| normalize_language_code(&code))
         .map(str::to_owned)
   } else {
      None
   };

   if let Some(ref l) = lang {
      STATE.with_borrow_mut(|st| {
         st.detected_langs
            .insert(channel_id, (sample_key, l.clone(), host::now() + DETECT_CACHE_TTL_MS));
      });
   }
   Ok(lang)
}

// ─── Test API Key ───

pub async fn test_api_connection(cfg: &PluginSettings) -> Result<String, String> {
   let provider = Provider::from_engine(&cfg.translation_engine)
      .ok_or_else(|| "Select Gemini or OpenAI as Default engine first.".to_owned())?;
   let target = cfg.provider_target(provider);
   let label = provider.display_name();

   let t0 = host::now();
   let res = complete(
      &target,
      &CompletionRequest {
         system:        "Reply with OK.".into(),
         user:          "ping".into(),
         json:          false,
         gemini_schema: None,
         max_tokens:    16,
         temperature:   0.0,
         retry:         false,
      },
      true,
   )
   .await;
   let ms = host::now().saturating_sub(t0);

   match res {
      Ok(_) => Ok(format!("{label} OK ({ms}ms) — {}", target.model)),
      Err(err) => Err(format!("{label} failed {}: {}", err.display_with_status(), target.model)),
   }
}

// ─── SQLite Store Lookups ───

fn cell_text(cell: &Cell) -> Option<String> {
   match cell {
      Cell::Text(s) => Some(s.clone()),
      Cell::Blob(bytes) => String::from_utf8(bytes.clone()).ok(),
      _ => None,
   }
}

pub async fn fetch_discord_locale() -> String {
   if let Ok(rows) = stores::sql(USER_SETTINGS.to_owned(), Vec::new()).await
      && let Some(Cell::Blob(proto)) = rows.rows.first().and_then(|r| r.first())
      && let Some(locale) = UserSettings::new(proto).locale()
      && !locale.is_empty()
   {
      return locale.to_owned();
   }
   if let Ok(rows) = stores::sql(
      "SELECT CAST(v AS TEXT) FROM meta WHERE k = 'me' LIMIT 1".to_owned(),
      Vec::new(),
   )
   .await
      && let Some(raw) = rows.rows.first().and_then(|r| r.first()).and_then(cell_text)
      && let Some(val) = JsonValue::parse(&raw)
      && let Some(locale) = val.get("locale").and_then(|v| v.text())
      && !locale.is_empty()
   {
      return locale;
   }
   "en".into()
}

pub async fn hydrate_channel_history(channel_id: u64) {
   let already = STATE.with_borrow(|st| st.channel_history.get(&channel_id).map_or(0, Vec::len));
   if already >= 10 {
      return;
   }
   let prefix = format!("{channel_id:020}:%");
   let Ok(rows) = stores::sql(
      "SELECT CAST(v AS TEXT) FROM messages WHERE k LIKE ? ORDER BY substr(k, 22) DESC LIMIT 20".to_owned(),
      vec![prefix],
   )
   .await
   else {
      return;
   };
   let mut found = Vec::new();
   for row in &rows.rows {
      if let Some(raw) = row.first().and_then(cell_text)
         && let Some(val) = JsonValue::parse(&raw)
         && let Some(msg) = stored_message_from_json(&val)
      {
         found.push(msg);
      }
   }
   if !found.is_empty() {
      STATE.with_borrow_mut(|st| {
         for msg in found {
            st.record_message(msg);
         }
      });
   }
}

pub async fn hydrate_channels_from_store() {
   let Ok(rows) = stores::sql(
      "SELECT CAST(v AS TEXT) FROM channels LIMIT 2000".to_owned(),
      Vec::new(),
   )
   .await
   else {
      return;
   };
   let mut names = Vec::new();
   let mut parents = Vec::new();
   for row in &rows.rows {
      if let Some(raw) = row.first().and_then(cell_text)
         && let Some(val) = JsonValue::parse(&raw)
         && let Some(id) = val.get("id").and_then(|v| v.unsigned())
      {
         if let Some(name) = val.get("name").and_then(|v| v.text())
            && !name.is_empty()
         {
            names.push((id, name));
         }
         if let Some(parent_id) = val.get("parent_id").and_then(|v| v.unsigned()) {
            parents.push((id, parent_id));
         }
      }
   }
   STATE.with_borrow_mut(|st| {
      for (id, name) in names {
         st.channel_names.insert(id, name);
      }
      for (id, parent_id) in parents {
         st.thread_parents.insert(id, parent_id);
      }
   });
}

pub async fn lookup_thread_parent(channel_id: u64) -> Option<u64> {
   let key = format!("{channel_id:020}");
   if let Ok(rows) = stores::sql(
      "SELECT CAST(v AS TEXT) FROM channels WHERE k = ? OR k LIKE ? LIMIT 1".to_owned(),
      vec![key.clone(), format!("%:{key}")],
   )
   .await
      && let Some(raw) = rows.rows.first().and_then(|r| r.first()).and_then(cell_text)
      && let Some(val) = JsonValue::parse(&raw)
   {
      if let Some(name) = val.get("name").and_then(|v| v.text())
         && !name.is_empty()
      {
         STATE.with_borrow_mut(|st| {
            st.channel_names.insert(channel_id, name);
         });
      }
      if let Some(parent_id) = val.get("parent_id").and_then(|v| v.unsigned()) {
         STATE.with_borrow_mut(|st| {
            st.thread_parents.insert(channel_id, parent_id);
         });
         return Some(parent_id);
      }
   }
   log::write(Level::Debug, &format!("No thread parent cached for {channel_id}"));
   None
}
