use crate::core::LANGUAGES;
use crate::state::{ChannelConfig, PluginSettings, STATE};
use crate::sunbird::plugin::{
   host,
   ui::{
      Align,
      Button,
      ButtonStyle,
      Component,
      Dialog,
      DialogSize,
      Input,
      InputStyle,
      Mounted,
      Node,
      Scroll,
      Select,
      SelectEntry,
      Space,
      Stack,
      Text,
      TextStyle,
      Toggle,
      notify,
      open_dialog,
      toast,
   },
};

// Top-level action & decorator tags
pub const TAG_DECOR_MSG: u32 = 1;
pub const TAG_DECOR_MSG_PLAIN: u32 = 17;
pub const TAG_DECOR_CHANNEL: u32 = 2;
pub const TAG_HEADER_BTN: u32 = 3;
pub const TAG_COMPOSER_BTN: u32 = 7;
pub const TAG_MENU_CHANNEL: u32 = 4;
pub const TAG_CMD_ROOT: u32 = 6;
pub const TAG_MSG_RETRY_MENU: u32 = 8;
pub const TAG_MSG_RETRY_BTN: u32 = 9;
pub const TAG_MSG_RETRY_CLICK: u32 = 16;
pub const TAG_GATEWAY_READY: u32 = 10;
pub const TAG_GATEWAY_USER: u32 = 11;
pub const TAG_GATEWAY_MSG_CREATE: u32 = 12;
pub const TAG_GATEWAY_MSG_UPDATE: u32 = 13;
pub const TAG_GATEWAY_MSG_DELETE: u32 = 14;
pub const TAG_GATEWAY_GUILD_CREATE: u32 = 15;
pub const TAG_DISCORD_OBS_MESSAGES: u32 = 20;

// Deferred task tags
pub const TAG_DEFER_LOOKUP: u32 = 30;
pub const TAG_DEFER_BATCH: u32 = 31;
pub const TAG_DEFER_LOADING: u32 = 32;
pub const TAG_DEFER_SAVE_CACHE: u32 = 33;
pub const TAG_DEFER_THREAD: u32 = 35;
pub const TAG_DEFER_RETRY: u32 = 37;

// Channel settings dialog tags
pub const TAG_CH_ROOT: u32 = 100;
pub const TAG_CH_TOGGLE: u32 = 101;
pub const TAG_CH_LANG: u32 = 102;
pub const TAG_CH_ENGINE: u32 = 103;
pub const TAG_CH_PROMPT_IN: u32 = 104;
pub const TAG_CH_PROMPT_OUT: u32 = 105;
pub const TAG_CH_SAVE: u32 = 106;
pub const TAG_CH_REMOVE: u32 = 107;
pub const TAG_CH_OPEN_MANAGER: u32 = 108;

// Channel manager dialog tags
pub const TAG_MGR_ROOT: u32 = 200;
pub const TAG_MGR_ADD_CURRENT: u32 = 201;
pub const TAG_MGR_EDIT_BASE: u32 = 1000;
pub const TAG_MGR_REMOVE_BASE: u32 = 2000;

// Outgoing review/edit dialog tags
pub const TAG_OUT_ROOT: u32 = 300;
pub const TAG_OUT_INPUT: u32 = 301;
pub const TAG_OUT_SEND: u32 = 302;
pub const TAG_OUT_COPY: u32 = 303;
pub const TAG_OUT_CANCEL: u32 = 304;

#[derive(Clone, Debug)]
pub struct ChannelDialogDraft {
   pub channel_id:             u64,
   pub channel_label:          String,
   pub enabled_in_list:        bool,
   pub lang:                   String,
   pub engine:                 String,
   pub ai_custom_prompt:       String,
   pub outgoing_custom_prompt: String,
}

#[derive(Clone, Debug)]
pub struct OutgoingDialogDraft {
   pub channel_id: u64,
   pub original:   String,
   pub translated: String,
}

pub enum ActiveDialog {
   None,
   Channel {
      _mounted:     Mounted,
      toggle_node:  Node,
      toggle_label: String,
      draft:        ChannelDialogDraft,
   },
   Manager {
      _mounted:    Mounted,
      channel_ids: Vec<u64>,
   },
   Outgoing {
      _mounted: Mounted,
      draft:    OutgoingDialogDraft,
   },
}

pub fn show_toast(message: &str, critical: bool) {
   let now = host::now();
   let cooldown = if critical { 10_000 } else { 2_500 };
   let key = format!("{critical}:{}", message.to_ascii_lowercase());
   let skip = STATE.with_borrow_mut(|st| {
      if let Some(&last) = st.recent_toasts.get(&key)
         && now.saturating_sub(last) < cooldown
      {
         return true;
      }
      st.recent_toasts.insert(key, now);
      if st.recent_toasts.len() > 50 {
         st.recent_toasts.retain(|_, &mut t| now.saturating_sub(t) < 30_000);
      }
      false
   });
   if skip {
      return;
   }
   if critical {
      notify("AlwaysTranslate", Some(message), false);
   } else {
      toast(message);
   }
}

fn col(gap: Space) -> Component {
   Component::Column(Stack {
      gap,
      align: Align::Stretch,
      wrap: false,
   })
}

fn row(gap: Space) -> Component {
   Component::Row(Stack {
      gap,
      align: Align::Center,
      wrap: true,
   })
}

fn label_text(text: &str) -> Result<Node, String> {
   Node::create(
      0,
      &Component::Text(Text {
         value: text.to_owned(),
         style: TextStyle::Label,
         color: None,
      }),
   )
   .map_err(|e| format!("{e:?}"))
}

fn muted_text(text: &str) -> Result<Node, String> {
   Node::create(
      0,
      &Component::Text(Text {
         value: text.to_owned(),
         style: TextStyle::Muted,
         color: None,
      }),
   )
   .map_err(|e| format!("{e:?}"))
}

pub fn open_channel_dialog(channel_id: u64, cfg: &PluginSettings) -> Result<ActiveDialog, String> {
   let (eff, label) = STATE.with_borrow_mut(|st| {
      let eff = st.get_channel_config(channel_id, cfg);
      let name = st
         .channel_names
         .get(&channel_id)
         .cloned()
         .or_else(|| eff.config.as_ref().map(|c| c.name.clone()).filter(|s| !s.is_empty()))
         .unwrap_or_else(|| channel_id.to_string());
      (eff, name)
   });

   let has_own = eff.config.is_some() && eff.inherited_from.is_none();
   let draft = ChannelDialogDraft {
      channel_id,
      channel_label: label.clone(),
      enabled_in_list: has_own,
      lang: eff
         .config
         .as_ref()
         .map(|c| c.lang.clone())
         .filter(|s| !s.is_empty())
         .unwrap_or_else(|| "auto".into()),
      engine: eff
         .config
         .as_ref()
         .map(|c| c.engine.clone())
         .filter(|s| !s.is_empty())
         .unwrap_or_else(|| "default".into()),
      ai_custom_prompt: eff
         .config
         .as_ref()
         .map(|c| c.ai_custom_prompt.clone())
         .unwrap_or_default(),
      outgoing_custom_prompt: eff
         .config
         .as_ref()
         .map(|c| c.outgoing_custom_prompt.clone())
         .unwrap_or_default(),
   };

   let root = Node::create(TAG_CH_ROOT, &col(Space::Md)).map_err(|e| format!("{e:?}"))?;

   if let Some(parent_id) = eff.inherited_from {
      let note = muted_text(&format!("Inheriting settings from parent channel ({parent_id})."))?;
      root.insert(&note, None);
   }

   let toggle_label: String = if cfg.translation_mode == "whitelist" {
      "Enable translation in this channel".into()
   } else {
      "Save custom config for this channel".into()
   };
   let toggle = Node::create(
      TAG_CH_TOGGLE,
      &Component::Toggle(Toggle {
         label: toggle_label.clone(),
         on:    draft.enabled_in_list,
      }),
   )
   .map_err(|e| format!("{e:?}"))?;
   root.insert(&toggle, None);

   // Outgoing / channel language select
   root.insert(&label_text("Outgoing language")?, None);
   let lang_entries: Vec<SelectEntry> = LANGUAGES
      .iter()
      .map(|(v, l)| SelectEntry {
         value: (*v).to_owned(),
         label: if *v == "auto" {
            "Default (Auto)".to_owned()
         } else {
            (*l).to_owned()
         },
      })
      .collect();
   let lang_sel = Node::create_select(
      TAG_CH_LANG,
      &Select {
         entries:  lang_entries,
         selected: Some(draft.lang.clone()),
      },
   )
   .map_err(|e| format!("{e:?}"))?;
   root.insert(&lang_sel, None);

   // Engine select
   root.insert(&label_text("Engine")?, None);
   let eng_sel = Node::create_select(
      TAG_CH_ENGINE,
      &Select {
         entries:  vec![
            SelectEntry { value: "default".into(), label: "Default".into() },
            SelectEntry { value: "disable".into(), label: "Disable".into() },
            SelectEntry { value: "gemini".into(), label: "Gemini".into() },
            SelectEntry { value: "openai".into(), label: "OpenAI".into() },
         ],
         selected: Some(draft.engine.clone()),
      },
   )
   .map_err(|e| format!("{e:?}"))?;
   root.insert(&eng_sel, None);

   // Incoming custom prompt
   root.insert(&label_text("Custom prompt (incoming)")?, None);
   let in_prompt = Node::create(
      TAG_CH_PROMPT_IN,
      &Component::Input(Input {
         initial:     draft.ai_custom_prompt.clone(),
         placeholder: "Optional instructions for incoming translations...".into(),
         style:       InputStyle::Plain,
         multiline:   false,
      }),
   )
   .map_err(|e| format!("{e:?}"))?;
   root.insert(&in_prompt, None);

   // Outgoing custom prompt
   root.insert(&label_text("Custom prompt (outgoing)")?, None);
   let out_prompt = Node::create(
      TAG_CH_PROMPT_OUT,
      &Component::Input(Input {
         initial:     draft.outgoing_custom_prompt.clone(),
         placeholder: "Optional instructions for outgoing translations...".into(),
         style:       InputStyle::Plain,
         multiline:   false,
      }),
   )
   .map_err(|e| format!("{e:?}"))?;
   root.insert(&out_prompt, None);

   // Footer buttons
   let footer = Node::create(0, &row(Space::Sm)).map_err(|e| format!("{e:?}"))?;
   let save_btn = Node::create(
      TAG_CH_SAVE,
      &Component::Button(Button {
         label:    "Save".into(),
         icon:     None,
         style:    ButtonStyle::Primary,
         active:   false,
         disabled: false,
      }),
   )
   .map_err(|e| format!("{e:?}"))?;
   footer.insert(&save_btn, None);

   if has_own {
      let rm_btn = Node::create(
         TAG_CH_REMOVE,
         &Component::Button(Button {
            label:    "Remove".into(),
            icon:     None,
            style:    ButtonStyle::Danger,
            active:   false,
            disabled: false,
         }),
      )
      .map_err(|e| format!("{e:?}"))?;
      footer.insert(&rm_btn, None);
   }

   let mgr_btn = Node::create(
      TAG_CH_OPEN_MANAGER,
      &Component::Button(Button {
         label:    "Channel Manager".into(),
         icon:     None,
         style:    ButtonStyle::Secondary,
         active:   false,
         disabled: false,
      }),
   )
   .map_err(|e| format!("{e:?}"))?;
   footer.insert(&mgr_btn, None);

   let subtitle = format!("#{label}");
   let mounted = open_dialog(
      &Dialog {
         title:    "AlwaysTranslate — Channel".into(),
         subtitle: Some(subtitle),
         size:     DialogSize::Medium,
      },
      &root,
      Some(&footer),
   )
   .map_err(|e| format!("{e:?}"))?;

   Ok(ActiveDialog::Channel {
      _mounted: mounted,
      toggle_node: toggle,
      toggle_label,
      draft,
   })
}

pub fn open_manager_dialog(current_channel: Option<u64>) -> Result<ActiveDialog, String> {
   let channels: Vec<ChannelConfig> = STATE.with_borrow_mut(|st| {
      st.load_channels();
      st.channels.clone()
   });

   let root = Node::create(TAG_MGR_ROOT, &col(Space::Sm)).map_err(|e| format!("{e:?}"))?;
   let scroll = Node::create(
      0,
      &Component::Scroll(Scroll {
         max_height: Some(380),
         columns:    1,
      }),
   )
   .map_err(|e| format!("{e:?}"))?;
   let list_col = Node::create(0, &col(Space::Sm)).map_err(|e| format!("{e:?}"))?;

   let mut ids = Vec::new();
   if channels.is_empty() {
      list_col.insert(&muted_text("No channels configured yet.")?, None);
   } else {
      for (idx, ch) in channels.iter().enumerate() {
         ids.push(ch.id);
         let name = STATE.with_borrow(|st| {
            st.channel_names
               .get(&ch.id)
               .cloned()
               .filter(|s| !s.is_empty())
               .unwrap_or_else(|| {
                  if ch.name.is_empty() {
                     ch.id.to_string()
                  } else {
                     ch.name.clone()
                  }
               })
         });
         let card = Node::create(0, &col(Space::Xs)).map_err(|e| format!("{e:?}"))?;
         let title = Node::create(
            0,
            &Component::Text(Text {
               value: format!("#{name}"),
               style: TextStyle::Heading,
               color: None,
            }),
         )
         .map_err(|e| format!("{e:?}"))?;
         card.insert(&title, None);

         let prompt_tag = if ch.ai_custom_prompt.is_empty() {
            ""
         } else {
            " · Custom prompt"
         };
         let meta = muted_text(&format!(
            "Engine: {} · Language: {}{prompt_tag}",
            if ch.engine.is_empty() { "default" } else { &ch.engine },
            if ch.lang.is_empty() { "auto" } else { &ch.lang },
         ))?;
         card.insert(&meta, None);

         let btns = Node::create(0, &row(Space::Xs)).map_err(|e| format!("{e:?}"))?;
         let edit = Node::create(
            TAG_MGR_EDIT_BASE + idx as u32,
            &Component::Button(Button {
               label:    "Edit".into(),
               icon:     None,
               style:    ButtonStyle::Secondary,
               active:   false,
               disabled: false,
            }),
         )
         .map_err(|e| format!("{e:?}"))?;
         let remove = Node::create(
            TAG_MGR_REMOVE_BASE + idx as u32,
            &Component::Button(Button {
               label:    "Remove".into(),
               icon:     None,
               style:    ButtonStyle::Danger,
               active:   false,
               disabled: false,
            }),
         )
         .map_err(|e| format!("{e:?}"))?;
         btns.insert(&edit, None);
         btns.insert(&remove, None);
         card.insert(&btns, None);
         list_col.insert(&card, None);
      }
   }

   scroll.insert(&list_col, None);
   root.insert(&scroll, None);

   let footer = Node::create(0, &row(Space::Sm)).map_err(|e| format!("{e:?}"))?;
   if current_channel.is_some() {
      let add_btn = Node::create(
         TAG_MGR_ADD_CURRENT,
         &Component::Button(Button {
            label:    "Configure current channel".into(),
            icon:     None,
            style:    ButtonStyle::Primary,
            active:   false,
            disabled: false,
         }),
      )
      .map_err(|e| format!("{e:?}"))?;
      footer.insert(&add_btn, None);
   }

   let mounted = open_dialog(
      &Dialog {
         title:    "AlwaysTranslate — Channels".into(),
         subtitle: Some(format!("{} configured", channels.len())),
         size:     DialogSize::Medium,
      },
      &root,
      Some(&footer),
   )
   .map_err(|e| format!("{e:?}"))?;

   Ok(ActiveDialog::Manager {
      _mounted:    mounted,
      channel_ids: ids,
   })
}

pub fn open_outgoing_dialog(
   channel_id: u64,
   target_lang_label: &str,
   original: String,
   translated: String,
) -> Result<ActiveDialog, String> {
   let root = Node::create(TAG_OUT_ROOT, &col(Space::Sm)).map_err(|e| format!("{e:?}"))?;

   let orig_label = muted_text(&format!("Original: {}", original.trim()))?;
   root.insert(&orig_label, None);

   let input = Node::create(
      TAG_OUT_INPUT,
      &Component::Input(Input {
         initial:     translated.clone(),
         placeholder: "Translated message (Enter to send)...".into(),
         style:       InputStyle::Plain,
         multiline:   false,
      }),
   )
   .map_err(|e| format!("{e:?}"))?;
   root.insert(&input, None);

   let footer = Node::create(0, &row(Space::Sm)).map_err(|e| format!("{e:?}"))?;
   let send_btn = Node::create(
      TAG_OUT_SEND,
      &Component::Button(Button {
         label:    "Send".into(),
         icon:     None,
         style:    ButtonStyle::Primary,
         active:   false,
         disabled: false,
      }),
   )
   .map_err(|e| format!("{e:?}"))?;
   let copy_btn = Node::create(
      TAG_OUT_COPY,
      &Component::Button(Button {
         label:    "Copy".into(),
         icon:     None,
         style:    ButtonStyle::Secondary,
         active:   false,
         disabled: false,
      }),
   )
   .map_err(|e| format!("{e:?}"))?;
   let cancel_btn = Node::create(
      TAG_OUT_CANCEL,
      &Component::Button(Button {
         label:    "Cancel".into(),
         icon:     None,
         style:    ButtonStyle::Ghost,
         active:   false,
         disabled: false,
      }),
   )
   .map_err(|e| format!("{e:?}"))?;
   footer.insert(&send_btn, None);
   footer.insert(&copy_btn, None);
   footer.insert(&cancel_btn, None);

   let mounted = open_dialog(
      &Dialog {
         title:    format!("Translate → {target_lang_label}"),
         subtitle: None,
         size:     DialogSize::Small,
      },
      &root,
      Some(&footer),
   )
   .map_err(|e| format!("{e:?}"))?;

   Ok(ActiveDialog::Outgoing {
      _mounted: mounted,
      draft:    OutgoingDialogDraft {
         channel_id,
         original,
         translated,
      },
   })
}
