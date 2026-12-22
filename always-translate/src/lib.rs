mod api;
mod core;
mod state;
mod ui;

use std::cell::RefCell;

use exports::sunbird::plugin::ui_handler::Event as UiEvent;
use sunbird::plugin::{
   commands::{self, Branch, Command, CommandShape, Invocation, Outcome, Subcommand},
   discord::{self, Endpoint, Interceptor, Method as DiscordMethod, Request as DiscordRequest, Route},
   discord_write::{self, Write as DiscordWriteReq, WriteMethod},
   entities::{Body, Message as DiscordMessage},
   gateway::{self, Filter as GatewayFilter, Payload, Subscription},
   host,
   log::{self, Level},
   messages,
   settings::Value as SettingValue,
   stores,
   types::{Icon, Place},
   ui::{
      Action,
      Button,
      ButtonStyle,
      Choice as UiChoice,
      Component,
      Decorator,
      MenuTarget,
      MessageAction,
      Mounted,
      Node,
      Piece,
      Rendered,
      Toggle,
      add_menu_action,
      add_message_action,
      add_message_button,
      copy,
      current_place,
      decorate,
      mount,
      notify,
      toast,
   },
};
use sunbird_sdk::{Api, Decoration, Event as GatewayEvent, Slot};

use crate::api::{
   detect_outgoing_language,
   fetch_discord_locale,
   hydrate_channels_from_store,
   lookup_thread_parent,
   postprocess_translation,
   safe_translate_single,
   test_api_connection,
   translate_batch_raw,
};
use crate::core::{
   BATCH_DEBOUNCE_MS,
   CACHE_SAVE_DEBOUNCE_MS,
   MAX_BATCH_MESSAGES,
   Provider,
   format_with_style,
   has_letter,
   is_already_in_language,
   language_label,
   may_already_be_in_language,
   parse_hex_color_argb,
   prose_of,
   resolve_reading_language,
   should_translate,
   tokenize_text,
};
use crate::state::{
   ChannelConfig,
   PendingBatchTask,
   PluginSettings,
   STATE,
   StoredMessage,
   define_plugin_settings,
   stored_message_from_json,
};
use crate::ui::{
   ActiveDialog,
   TAG_CH_ENGINE,
   TAG_CH_LANG,
   TAG_CH_OPEN_MANAGER,
   TAG_CH_PROMPT_IN,
   TAG_CH_PROMPT_OUT,
   TAG_CH_REMOVE,
   TAG_CH_SAVE,
   TAG_CH_TOGGLE,
   TAG_CMD_ROOT,
   TAG_COMPOSER_BTN,
   TAG_DECOR_CHANNEL,
   TAG_DECOR_MSG,
   TAG_DECOR_MSG_PLAIN,
   TAG_DEFER_BATCH,
   TAG_DEFER_LOADING,
   TAG_DEFER_LOOKUP,
   TAG_DEFER_SAVE_CACHE,
   TAG_DEFER_THREAD,
   TAG_DISCORD_OBS_MESSAGES,
   TAG_GATEWAY_GUILD_CREATE,
   TAG_GATEWAY_MSG_CREATE,
   TAG_GATEWAY_MSG_DELETE,
   TAG_GATEWAY_MSG_UPDATE,
   TAG_GATEWAY_READY,
   TAG_GATEWAY_USER,
   TAG_HEADER_BTN,
   TAG_MENU_CHANNEL,
   TAG_MGR_ADD_CURRENT,
   TAG_MGR_EDIT_BASE,
   TAG_MGR_REMOVE_BASE,
   TAG_MSG_RETRY_BTN,
   TAG_MSG_RETRY_MENU,
   TAG_OUT_CANCEL,
   TAG_OUT_COPY,
   TAG_OUT_INPUT,
   TAG_OUT_SEND,
   open_channel_dialog,
   open_manager_dialog,
   open_outgoing_dialog,
   show_toast,
};

const LOADING_TEXT: &str = "···";
const LOADING_RGB: u32 = 0x0094_9ba4;
const LOADING_TICK_MS: u32 = 50;
const FADE_TICK_MS: u32 = 16;
const LOADING_INTRO_MS: f32 = 180.0;
const LOADING_BREATHE_PERIOD_MS: f32 = 1400.0;
const FADE_IN_DURATION_MS: u64 = 220;
const FAILED_COLOR: u32 = 0xbbf0_7178;
const CHANNEL_BADGE_COLOR: u32 = 0xaa94_9ba4;

struct HeaderButton {
   node:     Node,
   _mounted: Mounted,
}

#[derive(Default)]
struct Registrations {
   msg_decor:       Option<Decorator>,
   msg_plain_decor: Option<Decorator>,
   chan_decor:      Option<Decorator>,
   header_btn:     Option<HeaderButton>,
   composer_btn:   Option<Mounted>,
   channel_menu:   Option<Action>,
   msg_retry_menu:  Option<Action>,
   msg_retry_btn:   Option<Action>,
   slash_cmd:       Option<Command>,
   gw_subs:        Vec<Subscription>,
   obs_messages:   Option<Interceptor>,
}

thread_local! {
   static REGS: RefCell<Registrations> = RefCell::new(Registrations::default());
   static DIALOG: RefCell<ActiveDialog> = const { RefCell::new(ActiveDialog::None) };
}

fn header_button_component(active: bool) -> Component {
   Component::Button(Button {
      label:    if active { "AlwaysTranslate (ON)" } else { "AlwaysTranslate" }.into(),
      icon:     Some(Icon::Mana("Language".into())),
      style:    ButtonStyle::Icon,
      active,
      disabled: false,
   })
}

fn is_channel_translation_active(channel_id: Option<u64>, cfg: &PluginSettings) -> bool {
   let Some(ch_id) = channel_id else {
      return false;
   };
   let eff = STATE.with_borrow_mut(|st| st.get_channel_config(ch_id, cfg));
   if !eff.allowed {
      return false;
   }
   let engine = STATE.with_borrow(|st| st.effective_engine(eff.config.as_ref(), cfg));
   let Some(provider) = Provider::from_engine(&engine) else {
      return false;
   };
   cfg.has_credentials(provider)
}

fn refresh_header_button(channel_override: Option<u64>) {
   let cfg = PluginSettings::load();
   let ch = channel_override.or_else(|| current_place().channel);
   let active = is_channel_translation_active(ch, &cfg);
   REGS.with_borrow(|r| {
      if let Some(ref hb) = r.header_btn {
         let _ = hb.node.update(&header_button_component(active));
      }
   });
}

fn invalidate_message(id: Option<u64>) {
   REGS.with_borrow(|r| {
      if let Some(ref d) = r.msg_decor {
         d.invalidate(id);
      }
      if let Some(ref d) = r.msg_plain_decor {
         d.invalidate(id);
      }
   });
}

fn invalidate_channels(id: Option<u64>) {
   REGS.with_borrow(|r| {
      if let Some(ref d) = r.chan_decor {
         d.invalidate(id);
      }
   });
}

fn schedule_cache_save() {
   let should_defer = STATE.with_borrow_mut(|st| {
      if st.cache_save_pending || !st.cache_dirty {
         return false;
      }
      st.cache_save_pending = true;
      true
   });
   if should_defer {
      host::defer(TAG_DEFER_SAVE_CACHE, 0);
   }
}

fn ensure_loading_loop() {
   let should_start = STATE.with_borrow_mut(|st| {
      if st.loading_loop_active || (st.in_flight_msgs.is_empty() && st.fade_in_started.is_empty()) {
         return false;
      }
      st.loading_loop_active = true;
      true
   });
   if should_start {
      host::defer(TAG_DEFER_LOADING, 0);
   }
}

fn make_rendered(text: &str, cfg: &PluginSettings, fade_started_at: Option<u64>) -> Rendered {
   let base_color = if cfg.use_custom_color {
      parse_hex_color_argb(&cfg.translation_color)
   } else {
      None
   };
   let color = match fade_started_at {
      Some(started) => {
         let elapsed = host::now().saturating_sub(started);
         if elapsed >= FADE_IN_DURATION_MS {
            base_color
         } else {
            let t = (elapsed as f32 / FADE_IN_DURATION_MS as f32).clamp(0.0, 1.0);
            let eased = 1.0 - (1.0 - t).powi(3);
            let alpha = (24.0 + 231.0 * eased).round().clamp(1.0, 255.0) as u32;
            let rgb = base_color.map_or(LOADING_RGB, |c| c & 0x00FF_FFFF);
            Some((alpha << 24) | rgb)
         }
      },
      None => base_color,
   };
   Rendered {
      pieces: vec![Piece {
         text:  format_with_style(text, &cfg.translation_style),
         color,
         icons: Vec::new(),
      }],
      tint:   None,
   }
}

fn make_loading_rendered(started_at: u64, cfg: &PluginSettings) -> Rendered {
   let t = host::now().saturating_sub(started_at) as f32;
   let intro_t = (t / LOADING_INTRO_MS).clamp(0.0, 1.0);
   let intro = 1.0 - (1.0 - intro_t).powi(2);
   let phase = (t / LOADING_BREATHE_PERIOD_MS) * std::f32::consts::TAU;
   let wave = 0.5 - 0.5 * phase.cos();
   let alpha = ((52.0 + 138.0 * wave) * intro).round().clamp(1.0, 255.0) as u32;
   // Avoid `-# ` during loading so Sunbird's LineKind::Subtext doesn't override breathing alpha.
   let text = match cfg.translation_style.as_str() {
      "quote" => format!(">>> {LOADING_TEXT}"),
      "quote-sub" => format!("> {LOADING_TEXT}"),
      _ => LOADING_TEXT.to_owned(),
   };
   Rendered {
      pieces: vec![Piece {
         text,
         color: Some((alpha << 24) | LOADING_RGB),
         icons: Vec::new(),
      }],
      tint:   None,
   }
}

fn make_failed_rendered(cfg: &PluginSettings) -> Rendered {
   // Avoid `-# ` on failure so Sunbird's LineKind::Subtext doesn't override FAILED_COLOR to gray.
   let text = match cfg.translation_style.as_str() {
      "quote" => ">>> ⚠ Translation failed".to_owned(),
      "quote-sub" => "> ⚠ Translation failed".to_owned(),
      _ => "⚠ Translation failed".to_owned(),
   };
   Rendered {
      pieces: vec![Piece {
         text,
         color: Some(FAILED_COLOR),
         icons: Vec::new(),
      }],
      tint:   None,
   }
}

enum EvalOutcome {
   Rendered(Rendered),
   None,
   EnqueueBatch(PendingBatchTask),
}

fn evaluate_message_sync(msg: &StoredMessage, cfg: &PluginSettings) -> EvalOutcome {
   let msg_id = msg.id;
   let ch_id = msg.channel_id;

   let quick = STATE.with_borrow_mut(|st| -> Option<EvalOutcome> {
      if let Some(orig) = st.get_outgoing_original(ch_id, &msg.content, msg_id) {
         st.displayed_by_msg.insert(msg_id, orig.clone());
         return Some(EvalOutcome::Rendered(make_rendered(&orig, cfg, None)));
      }
      let current_uid = st.current_user_id.or_else(host::current_user);
      if current_uid.is_some() && msg.author_id == current_uid {
         return Some(EvalOutcome::None);
      }
      let eff = st.get_channel_config(ch_id, cfg);
      if !eff.allowed {
         if st.thread_checked.insert(ch_id) {
            host::defer(TAG_DEFER_THREAD, ch_id);
         }
         return Some(EvalOutcome::None);
      }
      let engine = st.effective_engine(eff.config.as_ref(), cfg);
      let Some(provider) = Provider::from_engine(&engine) else {
         return Some(EvalOutcome::None);
      };
      // Quiet first-run: stay silent until the user configures an API key
      if !cfg.has_credentials(provider) {
         return Some(EvalOutcome::None);
      }
      let text = msg.translatable_text(cfg.translate_embeds);
      let target_lang = resolve_reading_language(&cfg.target_lang, &st.discord_locale);
      if !should_translate(text, &target_lang, "", &st.discord_locale) {
         return Some(EvalOutcome::None);
      }
      let cache_key = st.cache_key(ch_id, &engine, &target_lang, text, cfg);
      if let Some(cached) = st.cache_get(&cache_key).cloned() {
         if cached.is_empty() {
            return Some(EvalOutcome::None);
         }
         st.displayed_by_msg.insert(msg_id, cached.clone());
         let fade_started = st.fade_in_started.get(&msg_id).copied();
         return Some(EvalOutcome::Rendered(make_rendered(&cached, cfg, fade_started)));
      }
      if st.failed_msgs.contains(&msg_id) {
         return Some(EvalOutcome::Rendered(make_failed_rendered(cfg)));
      }
      if st.in_flight_msgs.contains(&msg_id) {
         let started = *st.loading_started_at.get_or_insert_with(host::now);
         return Some(EvalOutcome::Rendered(make_loading_rendered(started, cfg)));
      }

      let seq = st.next_task_seq;
      st.next_task_seq += 1;
      let custom_prompt = eff
         .config
         .as_ref()
         .map(|c| c.ai_custom_prompt.clone())
         .unwrap_or_default();
      st.in_flight_msgs.insert(msg_id);
      st.loading_started_at.get_or_insert_with(host::now);
      Some(EvalOutcome::EnqueueBatch(PendingBatchTask {
         task_id: format!("t{seq}"),
         message_id: msg_id,
         channel_id: ch_id,
         text: text.to_owned(),
         target_lang,
         engine,
         cache_key,
         custom_prompt,
         tone: cfg.translation_tone.clone(),
         target: cfg.provider_target(provider),
      }))
   });

   match quick {
      Some(outcome) => outcome,
      None => EvalOutcome::None,
   }
}

fn enqueue_for_batch(task: PendingBatchTask, queue_cap: usize) {
   let ch_id = task.channel_id;
   let (start_timer, dropped_ids) = STATE.with_borrow_mut(|st| {
      let q = st.batch_queues.entry(ch_id).or_default();
      q.push(task);
      let mut dropped = Vec::new();
      while q.len() > queue_cap {
         let old = q.remove(0);
         st.in_flight_msgs.remove(&old.message_id);
         dropped.push(old.message_id);
      }
      (st.batch_timer_active.insert(ch_id), dropped)
   });
   for mid in dropped_ids {
      invalidate_message(Some(mid));
   }
   ensure_loading_loop();
   if start_timer {
      host::defer(TAG_DEFER_BATCH, ch_id);
   }
}

async fn flush_channel_batch(channel_id: u64) {
   host::sleep(BATCH_DEBOUNCE_MS).await;

   loop {
      let (tasks, generation) = STATE.with_borrow_mut(|st| {
         let queue = st.batch_queues.remove(&channel_id).unwrap_or_default();
         if queue.is_empty() {
            st.batch_timer_active.remove(&channel_id);
         }
         (queue, st.cache_generation)
      });

      if tasks.is_empty() {
         break;
      }

      let cfg = PluginSettings::load();

      // Split into chunks of MAX_BATCH_MESSAGES grouped by (target_lang, custom_prompt, engine)
      let queued_count = tasks.len();
      let mut groups: Vec<Vec<PendingBatchTask>> = Vec::new();
      for task in tasks {
         if let Some(g) = groups.iter_mut().find(|g| {
            g.len() < MAX_BATCH_MESSAGES
               && g[0].target_lang == task.target_lang
               && g[0].custom_prompt == task.custom_prompt
               && g[0].engine == task.engine
         }) {
            g.push(task);
         } else {
            groups.push(vec![task]);
         }
      }

      log::write(
         Level::Info,
         &format!(
            "[batch] ch={channel_id} queued={queued_count} -> {} group(s) (max={MAX_BATCH_MESSAGES})",
            groups.len()
         ),
      );

      for group in groups {
         run_batch_group(channel_id, group, generation, &cfg).await;
      }

      let more = STATE.with_borrow(|st| {
         st.batch_queues
            .get(&channel_id)
            .is_some_and(|q| !q.is_empty())
      });
      if !more {
         STATE.with_borrow_mut(|st| {
            st.batch_timer_active.remove(&channel_id);
         });
         break;
      }
   }
}

async fn run_batch_group(
   channel_id: u64,
   group: Vec<PendingBatchTask>,
   generation: u64,
   _cfg: &PluginSettings,
) {
   if group.is_empty() {
      return;
   }
   let first = &group[0];
   let target = first.target.clone();
   let target_lang = first.target_lang.clone();
   let custom_prompt = first.custom_prompt.clone();
   let tone = first.tone.clone();

   let mut tokenized_entries = Vec::new();
   let mut api_messages: Vec<(String, String)> = Vec::new();
   let mut msg_ids = Vec::new();

   for task in group {
      msg_ids.push(task.message_id);
      let tok = tokenize_text(&task.text, false, false);
      if !has_letter(&prose_of(&tok.tokenized)) {
         STATE.with_borrow_mut(|st| {
            st.in_flight_msgs.remove(&task.message_id);
         });
         invalidate_message(Some(task.message_id));
         continue;
      }
      api_messages.push((task.task_id.clone(), tok.tokenized.clone()));
      tokenized_entries.push((task, tok));
   }

   if api_messages.is_empty() {
      return;
   }

   let sent_count = api_messages.len();
   let t0 = host::now();
   log::write(
      Level::Info,
      &format!(
         "[batch] sending {sent_count} msg(s) ch={channel_id} -> {} ({}) lang={target_lang}",
         target.provider.display_name(),
         target.model
      ),
   );

   let context = STATE.with_borrow(|st| st.build_context(channel_id, &msg_ids, true));

   match translate_batch_raw(&target, &api_messages, &target_lang, &custom_prompt, &tone, &context).await {
      Ok(results) => {
         let elapsed = host::now().saturating_sub(t0);
         let now = host::now();
         let mut updated_ids = Vec::new();
         let mut ok_count = 0usize;
         let mut skip_count = 0usize;
         let mut fail_count = 0usize;
         let fade_single = sent_count == 1;
         STATE.with_borrow_mut(|st| {
            let valid_gen = st.cache_generation == generation;
            for (task, tok) in tokenized_entries {
               st.in_flight_msgs.remove(&task.message_id);
               updated_ids.push(task.message_id);
               if !valid_gen {
                  continue;
               }
               if let Some(raw_tr) = results.get(&task.task_id) {
                  match postprocess_translation(
                     &task.text,
                     &tok.tokenized,
                     raw_tr,
                     &tok.tokens,
                     &task.target_lang,
                     false,
                  ) {
                     Ok(Some(clean)) => {
                        ok_count += 1;
                        st.failed_msgs.remove(&task.message_id);
                        st.cache_set(task.cache_key, clean.clone());
                        st.displayed_by_msg.insert(task.message_id, clean);
                        if fade_single {
                           st.fade_in_started.insert(task.message_id, now);
                        }
                     },
                     Ok(None) => {
                        skip_count += 1;
                        st.failed_msgs.remove(&task.message_id);
                        st.cache_set(task.cache_key, String::new());
                     },
                     Err(err) => {
                        fail_count += 1;
                        st.mark_failed(task.message_id);
                        log::write(Level::Debug, &format!("Batch postprocess failed: {}", err.message));
                     },
                  }
               } else {
                  fail_count += 1;
                  st.mark_failed(task.message_id);
               }
            }
         });
         log::write(
            Level::Info,
            &format!("[batch] done {elapsed}ms ch={channel_id}: ok={ok_count} skip={skip_count} fail={fail_count} (sent={sent_count})"),
         );
         schedule_cache_save();
         if fade_single && ok_count > 0 {
            ensure_loading_loop();
         }
         for id in updated_ids {
            invalidate_message(Some(id));
         }
      },
      Err(err) => {
         let elapsed = host::now().saturating_sub(t0);
         log::write(
            Level::Warn,
            &format!("[batch] failed {elapsed}ms ch={channel_id} ({sent_count} msg(s)): {}", err.display_with_status()),
         );
         show_toast(&format!("Translation error {}: {}", err.display_with_status(), target.model), true);
         let mut ids = Vec::new();
         STATE.with_borrow_mut(|st| {
            for (task, _) in tokenized_entries {
               st.in_flight_msgs.remove(&task.message_id);
               st.mark_failed(task.message_id);
               ids.push(task.message_id);
            }
         });
         for id in ids {
            invalidate_message(Some(id));
         }
      },
   }
}

async fn translate_live_message(msg: StoredMessage, cfg: PluginSettings) {
   let msg_id = msg.id;
   let ch_id = msg.channel_id;
   let (eff, locale, generation) = STATE.with_borrow_mut(|st| {
      let eff = st.get_channel_config(ch_id, &cfg);
      (eff, st.discord_locale.clone(), st.cache_generation)
   });
   if !eff.allowed {
      return;
   }
   let engine = STATE.with_borrow(|st| st.effective_engine(eff.config.as_ref(), &cfg));
   let Some(provider) = Provider::from_engine(&engine) else {
      return;
   };
   if !cfg.has_credentials(provider) {
      return;
   }
   let target_lang = resolve_reading_language(&cfg.target_lang, &locale);
   let text = msg.translatable_text(cfg.translate_embeds);
   if !should_translate(text, &target_lang, "", &locale) {
      return;
   }

   let cache_key = STATE.with_borrow_mut(|st| st.cache_key(ch_id, &engine, &target_lang, text, &cfg));
   if let Some(cached) = STATE.with_borrow(|st| st.cache_get(&cache_key).cloned()) {
      if !cached.is_empty() {
         STATE.with_borrow_mut(|st| {
            st.displayed_by_msg.insert(msg_id, cached);
         });
         invalidate_message(Some(msg_id));
      }
      return;
   }

   let already = STATE.with_borrow_mut(|st| {
      let inserted = st.in_flight_msgs.insert(msg_id);
      if inserted {
         st.loading_started_at.get_or_insert_with(host::now);
      }
      !inserted
   });
   if already {
      return;
   }
   ensure_loading_loop();
   invalidate_message(Some(msg_id));

   let custom_prompt = eff
      .config
      .as_ref()
      .map(|c| c.ai_custom_prompt.clone())
      .unwrap_or_default();

   let t0 = host::now();
   log::write(
      Level::Info,
      &format!(
         "[live] sending msg={msg_id} ch={ch_id} -> {} ({}) lang={target_lang}",
         provider.display_name(),
         cfg.provider_target(provider).model
      ),
   );

   match safe_translate_single(
      text,
      &target_lang,
      provider,
      ch_id,
      Some(msg_id),
      &custom_prompt,
      &cfg,
   )
   .await
   {
      Ok(Some(translated)) => {
         let elapsed = host::now().saturating_sub(t0);
         log::write(Level::Info, &format!("[live] done {elapsed}ms msg={msg_id}: ok"));
         let now = host::now();
         STATE.with_borrow_mut(|st| {
            st.in_flight_msgs.remove(&msg_id);
            st.failed_msgs.remove(&msg_id);
            if st.cache_generation == generation {
               st.cache_set(cache_key, translated.clone());
               st.displayed_by_msg.insert(msg_id, translated);
               st.fade_in_started.insert(msg_id, now);
            }
         });
         schedule_cache_save();
         ensure_loading_loop();
      },
      Ok(None) => {
         let elapsed = host::now().saturating_sub(t0);
         log::write(Level::Info, &format!("[live] done {elapsed}ms msg={msg_id}: skip"));
         STATE.with_borrow_mut(|st| {
            st.in_flight_msgs.remove(&msg_id);
            st.failed_msgs.remove(&msg_id);
            if st.cache_generation == generation {
               st.cache_set(cache_key, String::new());
            }
         });
         schedule_cache_save();
      },
      Err(err) => {
         let elapsed = host::now().saturating_sub(t0);
         log::write(
            Level::Warn,
            &format!("[live] failed {elapsed}ms msg={msg_id}: {}", err.display_with_status()),
         );
         STATE.with_borrow_mut(|st| {
            st.in_flight_msgs.remove(&msg_id);
            st.mark_failed(msg_id);
         });
         show_toast(&format!("Translation error {}", err.display_with_status()), true);
      },
   }
   invalidate_message(Some(msg_id));
}

async fn retry_stored_message(msg: StoredMessage) {
   let current_uid = STATE.with_borrow(|st| st.current_user_id).or_else(host::current_user);
   if current_uid.is_some() && msg.author_id == current_uid {
      return;
   }
   let cfg = PluginSettings::load();
   let msg_id = msg.id;
   let ch_id = msg.channel_id;
   let text = msg.translatable_text(cfg.translate_embeds).to_owned();
   STATE.with_borrow_mut(|st| {
      st.record_message(msg.clone());
      st.failed_msgs.remove(&msg_id);
      st.displayed_by_msg.remove(&msg_id);
      let eff = st.get_channel_config(ch_id, &cfg);
      let engine = st.effective_engine(eff.config.as_ref(), &cfg);
      if let Some(provider) = Provider::from_engine(&engine) {
         let scope = cfg.provider_target(provider).scope_hash();
         st.backoffs.remove(&scope);
      }
      let target_lang = resolve_reading_language(&cfg.target_lang, &st.discord_locale);
      let cache_key = st.cache_key(ch_id, &engine, &target_lang, &text, &cfg);
      st.cache_remove(&cache_key);
   });
   invalidate_message(Some(msg_id));
   translate_live_message(msg, cfg).await;
}

async fn translate_and_send_composer(channel_override: Option<u64>) {
   let cfg = PluginSettings::load();
   let Some(ch_id) = channel_override.or_else(|| current_place().channel) else {
      return;
   };

   let mut eff = STATE.with_borrow_mut(|st| st.get_channel_config(ch_id, &cfg));
   if !eff.allowed {
      let should_lookup = STATE.with_borrow_mut(|st| st.thread_checked.insert(ch_id));
      if should_lookup && lookup_thread_parent(ch_id).await.is_some() {
         eff = STATE.with_borrow_mut(|st| st.get_channel_config(ch_id, &cfg));
      }
      if !eff.allowed {
         return;
      }
   }

   let engine = STATE.with_borrow(|st| st.effective_engine(eff.config.as_ref(), &cfg));
   if engine == "disable" {
      return;
   }

   let Some(original) = messages::composer_text() else {
      toast("Type a message first.");
      return;
   };
   if original.trim().is_empty() {
      toast("Type a message first.");
      return;
   }

   let busy = STATE.with_borrow_mut(|st| !st.outgoing_in_flight.insert(ch_id));
   if busy {
      show_toast("A translation is already in progress in this channel.", false);
      return;
   }
   let _guard = OutgoingGuard(ch_id);

   let (current_uid, locale) = STATE.with_borrow(|st| {
      let uid = st.current_user_id.or_else(host::current_user);
      (uid, st.discord_locale.clone())
   });
   let Some(provider) = Provider::from_engine(&engine) else {
      show_toast("Select Gemini or OpenAI in Settings → Sunbird → AlwaysTranslate first.", true);
      return;
   };
   if !cfg.has_credentials(provider) {
      show_toast("Set your API key in Settings → Sunbird → AlwaysTranslate first.", true);
      return;
   }

   let mut target_lang = eff
      .config
      .as_ref()
      .map(|c| c.lang.clone())
      .filter(|s| !s.is_empty())
      .unwrap_or_else(|| "auto".into());

   toast("Translating…");

   if target_lang == "auto" {
      match detect_outgoing_language(ch_id, provider, current_uid, &cfg).await {
         Ok(Some(lang)) => {
            target_lang = lang;
            if is_already_in_language(&original, &target_lang, true)
               || !should_translate(&original, &target_lang, "", &locale)
            {
               send_text_message(ch_id, &original).await;
               return;
            }
         },
         Ok(None) => {
            show_toast(
               "Could not detect the other person's language. Set a channel language first.",
               true,
            );
            return;
         },
         Err(err) => {
            show_toast(
               &format!("Language detection failed {}. Set a channel language or try again.", err.display_with_status()),
               true,
            );
            return;
         },
      }
   }

   let out_prompt = eff
      .config
      .as_ref()
      .map(|c| c.outgoing_custom_prompt.clone())
      .unwrap_or_default();

   let translated = match safe_translate_single(&original, &target_lang, provider, ch_id, None, &out_prompt, &cfg).await
   {
      Ok(Some(res)) => res,
      Ok(None) => {
         if may_already_be_in_language(&original, &target_lang) {
            send_text_message(ch_id, &original).await;
         } else {
            show_toast("The translator returned your message unchanged.", true);
         }
         return;
      },
      Err(err) => {
         show_toast(&format!("Couldn't translate your message {}", err.display_with_status()), true);
         return;
      },
   };

   let lang_name = language_label(&target_lang);
   match open_outgoing_dialog(ch_id, lang_name, original, translated) {
      Ok(dlg) => DIALOG.set(dlg),
      Err(err) => show_toast(&format!("Could not open translation dialog: {err}"), true),
   }
}

struct OutgoingGuard(u64);
impl Drop for OutgoingGuard {
   fn drop(&mut self) {
      STATE.with_borrow_mut(|st| {
         st.outgoing_in_flight.remove(&self.0);
      });
   }
}

async fn send_text_message(channel_id: u64, content: &str) {
   let body_json = format!("{{\"content\":{}}}", core::json_escape(content));
   let res = discord_write::send(DiscordWriteReq {
      method: WriteMethod::Post,
      path:   format!("/channels/{channel_id}/messages"),
      body:   Some(body_json),
   })
   .await;
   if let Err(err) = res {
      show_toast(&format!("Failed to send translated message ({err:?})."), true);
   }
}

fn perform_clear_all_caches() {
   let ok = STATE.with_borrow_mut(|st| st.clear_all_caches());
   invalidate_message(None);
   invalidate_channels(None);
   if ok {
      toast("AlwaysTranslate: All caches and backoff states cleared.");
   } else {
      notify("AlwaysTranslate", Some("Memory cleared, but saving empty cache failed."), false);
   }
}

fn register_slash_command() -> Option<Command> {
   let subs = vec![
      Branch::Subcommand(Subcommand {
         name:        "panel".into(),
         description: "Open AlwaysTranslate settings for this channel".into(),
         options:     Vec::new(),
      }),
      Branch::Subcommand(Subcommand {
         name:        "channels".into(),
         description: "Open AlwaysTranslate Channel Manager".into(),
         options:     Vec::new(),
      }),
      Branch::Subcommand(Subcommand {
         name:        "clear".into(),
         description: "Clear all translation caches and backoff locks".into(),
         options:     Vec::new(),
      }),
      Branch::Subcommand(Subcommand {
         name:        "status".into(),
         description: "Show current AlwaysTranslate status".into(),
         options:     Vec::new(),
      }),
   ];

   commands::declare_command(
      TAG_CMD_ROOT,
      "alwaystranslate",
      "Manage AlwaysTranslate settings, outgoing translation, and cache.",
      Some(&Icon::Mana("Language".into())),
      &CommandShape::Subcommands(subs),
   )
   .ok()
}

struct AlwaysTranslate;

#[sunbird_sdk::plugin(
   grants: [gateway, discord_write, http, messages],
   description: "Automatically translate messages as you chat",
   version: "1.0.0",
   author: "komi-juru",
   min_sunbird: "2026.12.19.2012",
)]
impl Plugin for AlwaysTranslate {
   async fn init() -> Result<(), String> {
      define_plugin_settings();

      STATE.with_borrow_mut(|st| {
         st.load_channels();
         st.load_cache();
         st.load_daily_locks();
         st.current_user_id = host::current_user();
      });

      let locale = fetch_discord_locale().await;
      STATE.with_borrow_mut(|st| {
         st.discord_locale = locale;
      });
      hydrate_channels_from_store().await;

      let mut regs = Registrations::default();

      // 1. Inline message translation decorators (markup + 12px plain-small)
      regs.msg_decor = decorate(TAG_DECOR_MSG, Decoration::MessageContentMarkup.name(), 0).ok();
      regs.msg_plain_decor = decorate(TAG_DECOR_MSG_PLAIN, Decoration::MessageContent.name(), 0).ok();

      // 2. Channel list badge decorator
      regs.chan_decor = decorate(TAG_DECOR_CHANNEL, Decoration::ChannelEnd.name(), 0).ok();

      // 3. Header bar button (highlights when active in current channel)
      let init_cfg = PluginSettings::load();
      let init_active = is_channel_translation_active(current_place().channel, &init_cfg);
      if let Ok(btn) = Node::create(TAG_HEADER_BTN, &header_button_component(init_active))
         && let Ok(mounted) = mount(Slot::HeaderActions.name(), &btn)
      {
         regs.header_btn = Some(HeaderButton {
            node:     btn,
            _mounted: mounted,
         });
      }

      // 3b. Composer action button (Translate & Send — zero Clyde errors)
      if let Ok(cbtn) = Node::create(
         TAG_COMPOSER_BTN,
         &Component::Button(Button {
            label:    "Translate & Send".into(),
            icon:     Some(Icon::Mana("Language".into())),
            style:    ButtonStyle::Icon,
            active:   false,
            disabled: false,
         }),
      ) {
         regs.composer_btn = mount(Slot::ComposerActions.name(), &cbtn).ok();
      }

      // 4. Channel right-click menu
      regs.channel_menu = add_menu_action(
         TAG_MENU_CHANNEL,
         MenuTarget::Channel,
         &MessageAction {
            row:         UiChoice {
               label:  "AlwaysTranslate Settings".into(),
               icon:   Some(Icon::Mana("Language".into())),
               danger: false,
            },
            priority:    10,
            conditional: false,
            children:    Vec::new(),
         },
      )
      .ok();

      // 4b. Message right-click menu & hover toolbar retry button
      let retry_action = MessageAction {
         row:         UiChoice {
            label:  "Retry Translation".into(),
            icon:   Some(Icon::Mana("Language".into())),
            danger: false,
         },
         priority:    10,
         conditional: true,
         children:    Vec::new(),
      };
      regs.msg_retry_menu = add_message_action(TAG_MSG_RETRY_MENU, &retry_action).ok();
      regs.msg_retry_btn = add_message_button(TAG_MSG_RETRY_BTN, &retry_action).ok();

      // 5. Slash command /alwaystranslate
      regs.slash_cmd = register_slash_command();

      // 7. Gateway subscriptions
      let empty_filter = GatewayFilter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let gw_pairs = [
         (TAG_GATEWAY_READY, GatewayEvent::Ready.name()),
         (TAG_GATEWAY_USER, GatewayEvent::UserUpdate.name()),
         (TAG_GATEWAY_MSG_CREATE, GatewayEvent::MessageCreate.name()),
         (TAG_GATEWAY_MSG_UPDATE, GatewayEvent::MessageUpdate.name()),
         (TAG_GATEWAY_MSG_DELETE, GatewayEvent::MessageDelete.name()),
         (TAG_GATEWAY_GUILD_CREATE, GatewayEvent::GuildCreate.name()),
      ];
      for (tag, ev) in gw_pairs {
         if let Ok(sub) = gateway::subscribe(tag, ev, empty_filter) {
            regs.gw_subs.push(sub);
         }
      }

      // 8. Observe GET /channels/{id}/messages responses to cache history for instant renders
      regs.obs_messages = Some(discord::observe(
         TAG_DISCORD_OBS_MESSAGES,
         &Route {
            method:   Some(DiscordMethod::Get),
            endpoint: Endpoint::Named(Api::Messages.name().to_owned()),
         },
      ));

      REGS.set(regs);
      invalidate_channels(None);
      Ok(())
   }

   async fn setting_changed(_key: String, _value: SettingValue) {
      STATE.with_borrow_mut(|st| {
         st.lookup_attempted.clear();
         st.failed_msgs.clear();
      });
      invalidate_message(None);
      invalidate_channels(None);
      refresh_header_button(None);
   }

   async fn setting_pressed(key: String) {
      match key.as_str() {
         "testApiKey" => {
            let cfg = PluginSettings::load();
            toast("Testing API key…");
            match test_api_connection(&cfg).await {
               Ok(msg) => notify("AlwaysTranslate", Some(&msg), false),
               Err(err) => notify("AlwaysTranslate", Some(&err), false),
            }
         },
         "translateSendShortcut" => {
            translate_and_send_composer(None).await;
         },
         "openChannelManager" => {
            let ch = current_place().channel;
            if let Ok(dlg) = open_manager_dialog(ch) {
               DIALOG.set(dlg);
            }
         },
         "clearCache" => {
            perform_clear_all_caches();
         },
         _ => {},
      }
   }

   fn render(tag: u32, id: u64) -> Option<Rendered> {
      let cfg = PluginSettings::load();
      match tag {
         TAG_DECOR_CHANNEL => {
            let eff = STATE.with_borrow_mut(|st| st.get_channel_config(id, &cfg));
            if !eff.allowed {
               return None;
            }
            let ch_cfg = eff.config?;
            let eng = STATE.with_borrow(|st| st.effective_engine(Some(&ch_cfg), &cfg));
            if eng == "disable" {
               return None;
            }
            let badge = if !ch_cfg.lang.is_empty() && ch_cfg.lang != "auto" {
               ch_cfg.lang.to_ascii_uppercase()
            } else {
               "TR".into()
            };
            Some(Rendered {
               pieces: vec![Piece {
                  text:  badge,
                  color: Some(CHANNEL_BADGE_COLOR),
                  icons: Vec::new(),
               }],
               tint:   None,
            })
         },
         TAG_DECOR_MSG | TAG_DECOR_MSG_PLAIN => {
            let use_plain = cfg.translation_style == "plain-small";
            if (tag == TAG_DECOR_MSG_PLAIN) != use_plain {
               return None;
            }

            // Fast path during fade-in: skip channel/language/cache-key recomputation
            if let Some((text, started)) = STATE.with_borrow(|st| {
               let &started = st.fade_in_started.get(&id)?;
               let text = st.displayed_by_msg.get(&id)?.clone();
               Some((text, started))
            }) {
               return Some(make_rendered(&text, &cfg, Some(started)));
            }

            // Fast path: check cached message or drawn message synchronously
            let msg_opt = STATE.with_borrow(|st| st.msg_by_id.get(&id).cloned()).or_else(|| {
               let drawn = stores::drawn_message(id)?;
               let stored = stored_message_from_json(&drawn.json())?;
               STATE.with_borrow_mut(|st| st.record_message(stored.clone()));
               Some(stored)
            });

            let Some(msg) = msg_opt else {
               let should_lookup = STATE.with_borrow_mut(|st| {
                  if st.lookup_attempted.len() > 2000 {
                     st.lookup_attempted.clear();
                  }
                  st.lookup_attempted.insert(id)
               });
               if should_lookup {
                  host::defer(TAG_DEFER_LOOKUP, id);
               }
               return None;
            };

            match evaluate_message_sync(&msg, &cfg) {
               EvalOutcome::Rendered(r) => Some(r),
               EvalOutcome::None => None,
               EvalOutcome::EnqueueBatch(task) => {
                  let started = STATE.with_borrow_mut(|st| *st.loading_started_at.get_or_insert_with(host::now));
                  let cap = if cfg.preload_channel_messages {
                     MAX_BATCH_MESSAGES * 2
                  } else {
                     MAX_BATCH_MESSAGES
                  };
                  enqueue_for_batch(task, cap);
                  Some(make_loading_rendered(started, &cfg))
               },
            }
         },
         _ => None,
      }
   }

   async fn deferred(tag: u32, id: u64) {
      match tag {
         TAG_DEFER_LOOKUP => {
            if let Some(m) = stores::find_message(id).await
               && let Some(stored) = stored_message_from_json(&m.json())
            {
               STATE.with_borrow_mut(|st| st.record_message(stored));
               invalidate_message(Some(id));
            }
         },
         TAG_DEFER_BATCH => {
            flush_channel_batch(id).await;
         },
         TAG_DEFER_LOADING => {
            loop {
               let tick_ms = STATE.with_borrow(|st| {
                  if st.fade_in_started.is_empty() {
                     LOADING_TICK_MS
                  } else {
                     FADE_TICK_MS
                  }
               });
               host::sleep(tick_ms).await;
               let now = host::now();
               let (ids, done) = STATE.with_borrow_mut(|st| {
                  let mut ids: Vec<u64> = st.in_flight_msgs.iter().copied().collect();
                  if st.in_flight_msgs.is_empty() {
                     st.loading_started_at = None;
                  }
                  let mut finished_fades = Vec::new();
                  for (&mid, &started) in &st.fade_in_started {
                     ids.push(mid);
                     if now.saturating_sub(started) >= FADE_IN_DURATION_MS {
                        finished_fades.push(mid);
                     }
                  }
                  for mid in finished_fades {
                     st.fade_in_started.remove(&mid);
                  }
                  let empty = st.in_flight_msgs.is_empty() && st.fade_in_started.is_empty();
                  if empty {
                     st.loading_loop_active = false;
                  }
                  (ids, empty)
               });
               for mid in ids {
                  invalidate_message(Some(mid));
               }
               if done {
                  break;
               }
            }
         },
         TAG_DEFER_SAVE_CACHE => {
            host::sleep(CACHE_SAVE_DEBOUNCE_MS).await;
            STATE.with_borrow_mut(|st| {
               st.cache_save_pending = false;
               st.flush_cache_to_disk();
            });
         },
         TAG_DEFER_THREAD => {
            if let Some(_parent) = lookup_thread_parent(id).await {
               let cfg = PluginSettings::load();
               let allowed = STATE.with_borrow_mut(|st| st.get_channel_config(id, &cfg).allowed);
               if allowed {
                  invalidate_message(None);
                  invalidate_channels(Some(id));
               }
            }
         },
         _ => {},
      }
   }

   async fn gateway_event(tag: u32, payload: &Payload) {
      match tag {
         TAG_GATEWAY_READY => {
            let val = payload.json();
            if let Some(u) = val.get("user") {
               if let Some(uid) = u.get("id").and_then(|v| v.unsigned()) {
                  STATE.with_borrow_mut(|st| st.current_user_id = Some(uid));
               }
               if let Some(loc) = u.get("locale").and_then(|v| v.text())
                  && !loc.is_empty()
               {
                  STATE.with_borrow_mut(|st| st.discord_locale = loc);
               }
            }
         },
         TAG_GATEWAY_USER => {
            let val = payload.json();
            if let Some(uid) = val.get("id").and_then(|v| v.unsigned()) {
               STATE.with_borrow_mut(|st| st.current_user_id = Some(uid));
            }
            if let Some(loc) = val.get("locale").and_then(|v| v.text())
               && !loc.is_empty()
            {
               STATE.with_borrow_mut(|st| st.discord_locale = loc);
            }
         },
         TAG_GATEWAY_MSG_CREATE | TAG_GATEWAY_MSG_UPDATE => {
            let Some(msg) = stored_message_from_json(&payload.json()) else {
               return;
            };
            let msg_id = msg.id;
            let ch_id = msg.channel_id;
            STATE.with_borrow_mut(|st| {
               st.record_message(msg.clone());
               st.lookup_attempted.remove(&msg_id);
            });

            let cfg = PluginSettings::load();
            if let Some(active) = current_place().channel
               && active != ch_id
            {
               return;
            }
            refresh_header_button(Some(ch_id));
            let current_uid = STATE.with_borrow(|st| st.current_user_id).or_else(host::current_user);
            if current_uid.is_some() && msg.author_id == current_uid {
               // Still trigger render so outgoing original displays under sent translated message
               invalidate_message(Some(msg_id));
               return;
            }
            translate_live_message(msg, cfg).await;
         },
         TAG_GATEWAY_MSG_DELETE => {
            if let (Some(ch), Some(mid)) = (payload.channel(), payload.id()) {
               STATE.with_borrow_mut(|st| st.delete_message(ch, mid));
            }
         },
         TAG_GATEWAY_GUILD_CREATE => {
            let val = payload.json();
            if let Some(chs) = val.get("channels") {
               let mut names = Vec::new();
               let mut parents = Vec::new();
               for ch in chs.items() {
                  if let Some(id) = ch.get("id").and_then(|v| v.unsigned()) {
                     if let Some(name) = ch.get("name").and_then(|v| v.text())
                        && !name.is_empty()
                     {
                        names.push((id, name));
                     }
                     if let Some(pid) = ch.get("parent_id").and_then(|v| v.unsigned()) {
                        parents.push((id, pid));
                     }
                  }
               }
               STATE.with_borrow_mut(|st| {
                  for (id, n) in names {
                     st.channel_names.insert(id, n);
                  }
                  for (id, p) in parents {
                     st.thread_parents.insert(id, p);
                  }
               });
               invalidate_channels(None);
            }
         },
         _ => {},
      }
   }

   async fn discord_response(tag: u32, _request: DiscordRequest, status: u16, body: &Body) {
      if tag != TAG_DISCORD_OBS_MESSAGES || !(200..300).contains(&status) {
         return;
      }
      let Some(val) = body.json() else {
         return;
      };
      let mut stored = Vec::new();
      for item in val.items() {
         if let Some(m) = stored_message_from_json(&item) {
            stored.push(m);
         }
      }
      if !stored.is_empty() {
         let ch_id = stored[0].channel_id;
         STATE.with_borrow_mut(|st| {
            for m in &stored {
               st.record_message(m.clone());
            }
         });
         let cfg = PluginSettings::load();
         if cfg.preload_channel_messages && current_place().channel == Some(ch_id) {
            let cap = MAX_BATCH_MESSAGES * 2;
            for msg in &stored {
               if let EvalOutcome::EnqueueBatch(task) = evaluate_message_sync(msg, &cfg) {
                  enqueue_for_batch(task, cap);
               }
            }
         }
      }
   }

   fn action_visible(tag: u32, message: &DiscordMessage) -> bool {
      let Some(msg_id) = message.id() else {
         return false;
      };
      let current_uid = STATE.with_borrow(|st| st.current_user_id).or_else(host::current_user);
      let author_id = message.author().and_then(|u| u.id());
      if current_uid.is_some() && author_id == current_uid {
         return false;
      }
      match tag {
         TAG_MSG_RETRY_BTN => STATE.with_borrow(|st| st.failed_msgs.contains(&msg_id)),
         TAG_MSG_RETRY_MENU => {
            if STATE.with_borrow(|st| st.failed_msgs.contains(&msg_id) || st.displayed_by_msg.contains_key(&msg_id)) {
               return true;
            }
            let Some(ch_id) = message.channel() else {
               return false;
            };
            let cfg = PluginSettings::load();
            let eff = STATE.with_borrow_mut(|st| st.get_channel_config(ch_id, &cfg));
            eff.allowed && message.content().is_some_and(|c| !c.trim().is_empty())
         },
         _ => false,
      }
   }

   async fn message_action(tag: u32, _child: Option<u32>, message: &DiscordMessage) {
      if tag != TAG_MSG_RETRY_MENU && tag != TAG_MSG_RETRY_BTN {
         return;
      }
      let stored = stored_message_from_json(&message.json()).or_else(|| {
         let id = message.id()?;
         STATE.with_borrow(|st| st.msg_by_id.get(&id).cloned())
      });
      if let Some(msg) = stored {
         retry_stored_message(msg).await;
      }
   }

   async fn menu_action(tag: u32, _child: Option<u32>, target: MenuTarget, id: u64) {
      if tag == TAG_MENU_CHANNEL && target == MenuTarget::Channel {
         let cfg = PluginSettings::load();
         if let Ok(dlg) = open_channel_dialog(id, &cfg) {
            DIALOG.set(dlg);
         }
      }
   }

   async fn ui_event(tag: u32, event: UiEvent, place: Place) {
      if tag == TAG_HEADER_BTN && matches!(event, UiEvent::Press) {
         let cfg = PluginSettings::load();
         let ch = place.channel.or_else(|| current_place().channel);
         let res = match ch {
            Some(id) => open_channel_dialog(id, &cfg),
            None => open_manager_dialog(None),
         };
         if let Ok(dlg) = res {
            DIALOG.set(dlg);
         }
         return;
      }

      if tag == TAG_COMPOSER_BTN && matches!(event, UiEvent::Press) {
         translate_and_send_composer(place.channel).await;
         return;
      }

      if matches!(event, UiEvent::Dismissed) {
         DIALOG.set(ActiveDialog::None);
         return;
      }

      match tag {
         TAG_CH_TOGGLE => {
            if let UiEvent::Toggled(on) = event {
               DIALOG.with_borrow_mut(|d| {
                  if let ActiveDialog::Channel {
                     toggle_node,
                     toggle_label,
                     draft,
                     ..
                  } = d
                  {
                     draft.enabled_in_list = on;
                     let _ = toggle_node.update(&Component::Toggle(Toggle {
                        label: toggle_label.clone(),
                        on,
                     }));
                  }
               });
            }
         },
         TAG_CH_LANG => {
            if let UiEvent::Input(val) = event {
               DIALOG.with_borrow_mut(|d| {
                  if let ActiveDialog::Channel { draft, .. } = d {
                     draft.lang = val;
                  }
               });
            }
         },
         TAG_CH_ENGINE => {
            if let UiEvent::Input(val) = event {
               DIALOG.with_borrow_mut(|d| {
                  if let ActiveDialog::Channel { draft, .. } = d {
                     draft.engine = val;
                  }
               });
            }
         },
         TAG_CH_PROMPT_IN => {
            if let UiEvent::Input(val) = event {
               DIALOG.with_borrow_mut(|d| {
                  if let ActiveDialog::Channel { draft, .. } = d {
                     draft.ai_custom_prompt = val;
                  }
               });
            }
         },
         TAG_CH_PROMPT_OUT => {
            if let UiEvent::Input(val) = event {
               DIALOG.with_borrow_mut(|d| {
                  if let ActiveDialog::Channel { draft, .. } = d {
                     draft.outgoing_custom_prompt = val;
                  }
               });
            }
         },
         TAG_CH_SAVE if matches!(event, UiEvent::Press) => {
            let draft = DIALOG.with_borrow(|d| match d {
               ActiveDialog::Channel { draft, .. } => Some(draft.clone()),
               _ => None,
            });
            if let Some(d) = draft {
               let cfg = PluginSettings::load();
               let should_save = if cfg.translation_mode == "whitelist" {
                  d.enabled_in_list
               } else {
                  d.enabled_in_list
                     || d.lang != "auto"
                     || d.engine != "default"
                     || !d.ai_custom_prompt.trim().is_empty()
                     || !d.outgoing_custom_prompt.trim().is_empty()
               };
               STATE.with_borrow_mut(|st| {
                  if should_save {
                     st.upsert_channel(ChannelConfig {
                        id:                     d.channel_id,
                        name:                   d.channel_label.clone(),
                        lang:                   d.lang.clone(),
                        engine:                 d.engine.clone(),
                        ai_custom_prompt:       d.ai_custom_prompt.trim().to_owned(),
                        outgoing_custom_prompt: d.outgoing_custom_prompt.trim().to_owned(),
                     });
                  } else {
                     st.remove_channel(d.channel_id);
                  }
               });
               DIALOG.set(ActiveDialog::None);
               invalidate_message(None);
               invalidate_channels(Some(d.channel_id));
               refresh_header_button(None);
               toast("Channel settings saved.");
            }
         },
         TAG_CH_REMOVE if matches!(event, UiEvent::Press) => {
            let ch_id = DIALOG.with_borrow(|d| match d {
               ActiveDialog::Channel { draft, .. } => Some(draft.channel_id),
               _ => None,
            });
            if let Some(id) = ch_id {
               STATE.with_borrow_mut(|st| st.remove_channel(id));
               DIALOG.set(ActiveDialog::None);
               invalidate_message(None);
               invalidate_channels(Some(id));
               refresh_header_button(None);
               toast("Channel configuration removed.");
            }
         },
         TAG_CH_OPEN_MANAGER if matches!(event, UiEvent::Press) => {
            let ch = current_place().channel;
            if let Ok(dlg) = open_manager_dialog(ch) {
               DIALOG.set(dlg);
            }
         },
         TAG_MGR_ADD_CURRENT if matches!(event, UiEvent::Press) => {
            if let Some(ch) = current_place().channel {
               let cfg = PluginSettings::load();
               if let Ok(dlg) = open_channel_dialog(ch, &cfg) {
                  DIALOG.set(dlg);
               }
            }
         },
         t if t >= TAG_MGR_EDIT_BASE && t < TAG_MGR_REMOVE_BASE && matches!(event, UiEvent::Press) => {
            let idx = (t - TAG_MGR_EDIT_BASE) as usize;
            let target_id = DIALOG.with_borrow(|d| match d {
               ActiveDialog::Manager { channel_ids, .. } => channel_ids.get(idx).copied(),
               _ => None,
            });
            if let Some(ch_id) = target_id {
               let cfg = PluginSettings::load();
               if let Ok(dlg) = open_channel_dialog(ch_id, &cfg) {
                  DIALOG.set(dlg);
               }
            }
         },
         t if t >= TAG_MGR_REMOVE_BASE && matches!(event, UiEvent::Press) => {
            let idx = (t - TAG_MGR_REMOVE_BASE) as usize;
            let target_id = DIALOG.with_borrow(|d| match d {
               ActiveDialog::Manager { channel_ids, .. } => channel_ids.get(idx).copied(),
               _ => None,
            });
            if let Some(ch_id) = target_id {
               STATE.with_borrow_mut(|st| st.remove_channel(ch_id));
               invalidate_message(None);
               invalidate_channels(Some(ch_id));
               refresh_header_button(None);
               let cur = current_place().channel;
               if let Ok(dlg) = open_manager_dialog(cur) {
                  DIALOG.set(dlg);
               }
            }
         },
         TAG_OUT_INPUT => {
            match event {
               UiEvent::Input(val) => {
                  DIALOG.with_borrow_mut(|d| {
                     if let ActiveDialog::Outgoing { draft, .. } = d {
                        draft.translated = val;
                     }
                  });
               },
               UiEvent::Submit(val) => {
                  let draft = DIALOG.with_borrow(|d| match d {
                     ActiveDialog::Outgoing { draft, .. } => Some(draft.clone()),
                     _ => None,
                  });
                  DIALOG.set(ActiveDialog::None);
                  if let Some(d) = draft {
                     let text = if val.trim().is_empty() { d.translated } else { val };
                     if !text.trim().is_empty() {
                        STATE.with_borrow_mut(|st| {
                           st.remember_outgoing(d.channel_id, &text, &d.original);
                        });
                        send_text_message(d.channel_id, &text).await;
                     }
                  }
               },
               _ => {},
            }
         },
         TAG_OUT_SEND if matches!(event, UiEvent::Press) => {
            let draft = DIALOG.with_borrow(|d| match d {
               ActiveDialog::Outgoing { draft, .. } => Some(draft.clone()),
               _ => None,
            });
            DIALOG.set(ActiveDialog::None);
            if let Some(d) = draft
               && !d.translated.trim().is_empty()
            {
               STATE.with_borrow_mut(|st| {
                  st.remember_outgoing(d.channel_id, &d.translated, &d.original);
               });
               send_text_message(d.channel_id, &d.translated).await;
            }
         },
         TAG_OUT_COPY if matches!(event, UiEvent::Press) => {
            let text = DIALOG.with_borrow(|d| match d {
               ActiveDialog::Outgoing { draft, .. } => Some(draft.translated.clone()),
               _ => None,
            });
            DIALOG.set(ActiveDialog::None);
            if let Some(t) = text {
               copy(&t);
               toast("Translation copied to clipboard.");
            }
         },
         TAG_OUT_CANCEL if matches!(event, UiEvent::Press) => {
            DIALOG.set(ActiveDialog::None);
         },
         _ => {},
      }
   }

   async fn invoked(tag: u32, invocation: Invocation, place: Place) -> Outcome {
      if tag != TAG_CMD_ROOT {
         return Outcome::None;
      }
      let sub = invocation.path.first().map(String::as_str).unwrap_or("status");
      let cfg = PluginSettings::load();
      match sub {
         "panel" => {
            let ch = place.channel.or_else(|| current_place().channel);
            let res = match ch {
               Some(id) => open_channel_dialog(id, &cfg),
               None => open_manager_dialog(None),
            };
            if let Ok(dlg) = res {
               DIALOG.set(dlg);
            }
            Outcome::None
         },
         "channels" => {
            if let Ok(dlg) = open_manager_dialog(place.channel.or_else(|| current_place().channel)) {
               DIALOG.set(dlg);
            }
            Outcome::None
         },
         "clear" => {
            perform_clear_all_caches();
            Outcome::None
         },
         _ => {
            let count = STATE.with_borrow(|st| st.cache_map.len());
            Outcome::Reply(format!(
               "**AlwaysTranslate Status**\nEngine: `{}`\nReading language: `{}`\nScope: `{}`\nCached translations: `{count}`",
               cfg.translation_engine,
               cfg.target_lang,
               cfg.translation_mode,
            ))
         },
      }
   }
}
