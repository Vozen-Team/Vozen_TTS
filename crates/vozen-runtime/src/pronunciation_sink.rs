//! Opt-in adapter for the direct `/pronunciation` and `/server-pronunciation` leaves.
//!
//! The modal path is deliberately session-bound: Discord can send a modal interaction later, so
//! Rust keeps only a short-lived user/guild binding and never trusts the custom id by itself.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use serenity::{
    builder::{CreateActionRow, CreateInputText, CreateInteractionResponse, CreateModal},
    client::Context,
    model::{
        Permissions,
        application::{ActionRowComponent, InputTextStyle, Interaction, ModalInteraction},
    },
};
use uuid::Uuid;
use vozen_discord::{
    GatewayEventDispatchError, GatewayEventSink, PronunciationCommand, PronunciationInvocation,
    PronunciationOutcome, PronunciationScope, PronunciationService, VoiceResponseLocalizer,
    parse_pronunciation_command,
};
use vozen_store::SqliteStore;

use crate::system_now_ms;

const PRON_FORM_TTL_MS: i64 = 5 * 60_000;
const PRON_FORM_MAX: usize = 256;
/// Discord rejects a card with more than 4,000 characters of text; the rest is for the line that
/// counts the hidden words.
const LIST_TEXT_BUDGET_UTF16: usize = 3_500;

#[derive(Debug, Clone)]
struct PendingPronunciationForm {
    user_id: String,
    guild_id: Option<String>,
    scope: PronunciationScope,
    locale: String,
    guild_locale: Option<String>,
    issued_at_ms: i64,
}

pub struct PronunciationGatewaySink {
    service: PronunciationService,
    localizer: VoiceResponseLocalizer,
    premium_url: String,
    payments_enabled: bool,
    pending_forms: Mutex<BTreeMap<String, PendingPronunciationForm>>,
}

impl PronunciationGatewaySink {
    pub fn new(
        store: Arc<Mutex<SqliteStore>>,
        premium_url: String,
        payments_enabled: bool,
    ) -> Result<Self, GatewayEventDispatchError> {
        Ok(Self {
            service: PronunciationService::new(store),
            localizer: VoiceResponseLocalizer::from_generated_contract()
                .map_err(|_| GatewayEventDispatchError)?,
            premium_url,
            payments_enabled,
            pending_forms: Mutex::new(BTreeMap::new()),
        })
    }

    fn prune_forms(&self, now_ms: i64) {
        if let Ok(mut forms) = self.pending_forms.lock() {
            forms.retain(|_, form| now_ms.saturating_sub(form.issued_at_ms) <= PRON_FORM_TTL_MS);
            if forms.len() > PRON_FORM_MAX {
                let mut oldest = forms
                    .iter()
                    .map(|(id, form)| (id.clone(), form.issued_at_ms))
                    .collect::<Vec<_>>();
                oldest.sort_by_key(|(_, issued_at)| *issued_at);
                for (id, _) in oldest.into_iter().take(forms.len() - PRON_FORM_MAX) {
                    forms.remove(&id);
                }
            }
        }
    }

    fn localized(
        &self,
        key: &str,
        locale: Option<&str>,
        guild_locale: Option<&str>,
        parameters: &BTreeMap<&str, String>,
    ) -> Result<String, GatewayEventDispatchError> {
        self.localizer
            .render_key(key, locale, guild_locale, parameters)
            .ok_or(GatewayEventDispatchError)
    }

    /// Matches the TypeScript `replyCard` presentation used by the real Vozen bot. Serenity 0.12
    /// does not expose Components V2 containers yet, so keep the small envelope as raw JSON just
    /// like the cast sink does. The response remains ephemeral and mention-safe.
    fn card_response_payload(content: &str) -> Value {
        let accent_color = if content.trim_start().starts_with('❌') {
            0xED4245u32
        } else if content.trim_start().starts_with('⚠') {
            0xFEE75Cu32
        } else {
            0x5865F2u32
        };
        json!({
            "type": 4,
            "data": {
                "flags": 32832,
                "components": [{
                    "type": 17,
                    "accent_color": accent_color,
                    "components": [{"type": 10, "content": content}]
                }],
                "allowed_mentions": {"parse": []}
            }
        })
    }

    fn add_modal(
        &self,
        command: &serenity::model::application::CommandInteraction,
        scope: PronunciationScope,
    ) -> Result<CreateInteractionResponse, GatewayEventDispatchError> {
        let session_id = Uuid::new_v4().to_string();
        let prefix = match scope {
            PronunciationScope::Personal => "pronAdd",
            PronunciationScope::Server => "spronAdd",
        };
        let session = PendingPronunciationForm {
            user_id: command.user.id.get().to_string(),
            guild_id: command.guild_id.map(|id| id.get().to_string()),
            scope,
            locale: command.locale.clone(),
            guild_locale: command.guild_locale.clone(),
            issued_at_ms: system_now_ms(),
        };
        self.prune_forms(session.issued_at_ms);
        self.pending_forms
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .insert(session_id.clone(), session);

        let title_key = match scope {
            PronunciationScope::Personal => "pron.modalTitle",
            PronunciationScope::Server => "spron.modalTitle",
        };
        let say_key = match scope {
            PronunciationScope::Personal => "pron.modalSay",
            PronunciationScope::Server => "spron.modalSay",
        };
        let title = self.localized(
            title_key,
            Some(&command.locale),
            command.guild_locale.as_deref(),
            &BTreeMap::new(),
        )?;
        let term_label = self.localized(
            "pron.modalTerm",
            Some(&command.locale),
            command.guild_locale.as_deref(),
            &BTreeMap::new(),
        )?;
        let say_label = self.localized(
            say_key,
            Some(&command.locale),
            command.guild_locale.as_deref(),
            &BTreeMap::new(),
        )?;
        Ok(CreateInteractionResponse::Modal(
            CreateModal::new(format!("{prefix}:{session_id}"), title).components(vec![
                CreateActionRow::InputText(
                    CreateInputText::new(InputTextStyle::Short, term_label, "term")
                        .max_length(100)
                        .required(true),
                ),
                CreateActionRow::InputText(
                    CreateInputText::new(InputTextStyle::Short, say_label, "say")
                        .max_length(200)
                        .required(true),
                ),
            ]),
        ))
    }

    async fn handle_modal(
        &self,
        context: &Context,
        modal: ModalInteraction,
    ) -> Result<bool, GatewayEventDispatchError> {
        let Some(content) = self.modal_content(&modal)? else {
            return Ok(false);
        };
        context
            .http
            .create_interaction_response(
                modal.id,
                &modal.token,
                &Self::card_response_payload(&content),
                Vec::new(),
            )
            .await
            .map_err(|error| {
                eprintln!("[pronunciation] modal card response failed: {error}");
                GatewayEventDispatchError
            })?;
        Ok(true)
    }

    /// Runs a submitted form and returns the answer, or `None` for a form of another feature.
    fn modal_content(
        &self,
        modal: &ModalInteraction,
    ) -> Result<Option<String>, GatewayEventDispatchError> {
        let Some((prefix, session_id)) = parse_pronunciation_modal_id(&modal.data.custom_id) else {
            return Ok(None);
        };
        let expired = || {
            self.localized(
                "error.generic",
                Some(&modal.locale),
                modal.guild_locale.as_deref(),
                &BTreeMap::new(),
            )
            .map(Some)
        };
        let now_ms = system_now_ms();
        self.prune_forms(now_ms);
        let session = self
            .pending_forms
            .lock()
            .map_err(|_| GatewayEventDispatchError)?
            .remove(session_id);
        let Some(session) = session else {
            return expired();
        };
        let guild_id = modal.guild_id.map(|id| id.get().to_string());
        if session.user_id != modal.user.id.get().to_string()
            || session.guild_id != guild_id
            || session.scope != prefix
            || now_ms.saturating_sub(session.issued_at_ms) > PRON_FORM_TTL_MS
        {
            return expired();
        }
        let value = |custom_id: &str| {
            modal
                .data
                .components
                .iter()
                .flat_map(|row| row.components.iter())
                .find_map(|component| match component {
                    ActionRowComponent::InputText(input) if input.custom_id == custom_id => {
                        input.value.clone()
                    }
                    _ => None,
                })
                .map(|value| value.trim().to_owned())
        };
        let term = value("term").unwrap_or_default();
        let replacement = value("say").unwrap_or_default();
        let parameters = BTreeMap::new();
        let content = if term.is_empty() || replacement.is_empty() {
            self.localized(
                "pron.empty",
                Some(&session.locale),
                session.guild_locale.as_deref(),
                &parameters,
            )?
        } else {
            let can_manage_guild = modal
                .member
                .as_ref()
                .and_then(|member| member.permissions)
                .is_some_and(|permissions| permissions.contains(Permissions::MANAGE_GUILD));
            let outcome = self.service.execute(
                PronunciationInvocation {
                    user_id: &session.user_id,
                    guild_id: session.guild_id.as_deref(),
                    can_manage_guild,
                    now_ms,
                },
                PronunciationCommand::Add {
                    scope: session.scope,
                    term,
                    replacement,
                },
            );
            self.response_localized(&session.locale, session.guild_locale.as_deref(), outcome)?
        };
        Ok(Some(content))
    }

    fn response(
        &self,
        command: &serenity::model::application::CommandInteraction,
        outcome: PronunciationOutcome,
    ) -> Result<String, GatewayEventDispatchError> {
        self.response_localized(&command.locale, command.guild_locale.as_deref(), outcome)
    }

    fn response_localized(
        &self,
        locale: &str,
        guild_locale: Option<&str>,
        outcome: PronunciationOutcome,
    ) -> Result<String, GatewayEventDispatchError> {
        let mut parameters = BTreeMap::new();
        match outcome {
            PronunciationOutcome::List {
                scope,
                entries,
                limit,
            } => {
                parameters.insert("count", entries.len().to_string());
                // Words saved under a plan that ended keep working, so never show 50/3.
                parameters.insert("limit", limit.max(entries.len()).to_string());
                let key = match scope {
                    PronunciationScope::Personal => "pron.listHeader",
                    PronunciationScope::Server => "spron.listHeader",
                };
                let header = self.localized(key, Some(locale), guild_locale, &parameters)?;
                let empty_key = match scope {
                    PronunciationScope::Personal => "pron.listEmpty",
                    PronunciationScope::Server => "spron.listEmpty",
                };
                let body = if entries.is_empty() {
                    self.localized(empty_key, Some(locale), guild_locale, &BTreeMap::new())?
                } else {
                    let mut used = header.encode_utf16().count();
                    let mut lines = entries
                        .iter()
                        .map(|entry| format!("- {} -> {}", entry.term, entry.replacement))
                        .take_while(|line| {
                            used += 1 + line.encode_utf16().count();
                            used <= LIST_TEXT_BUDGET_UTF16
                        })
                        .collect::<Vec<_>>();
                    let hidden = entries.len() - lines.len();
                    if hidden > 0 {
                        let command = match scope {
                            PronunciationScope::Personal => "/pronunciation remove",
                            PronunciationScope::Server => "/server-pronunciation remove",
                        };
                        lines.push(self.localized(
                            "pron.listMore",
                            Some(locale),
                            guild_locale,
                            &BTreeMap::from([
                                ("count", hidden.to_string()),
                                ("command", command.to_owned()),
                            ]),
                        )?);
                    }
                    lines.join("\n")
                };
                Ok(format!("{header}\n{body}"))
            }
            PronunciationOutcome::OpenAddForm { .. } => Err(GatewayEventDispatchError),
            PronunciationOutcome::Added {
                scope,
                term,
                replacement,
                ..
            } => {
                parameters.insert("term", term);
                parameters.insert("replacement", replacement);
                self.localized(
                    match scope {
                        PronunciationScope::Personal => "pron.set",
                        PronunciationScope::Server => "spron.set",
                    },
                    Some(locale),
                    guild_locale,
                    &parameters,
                )
            }
            PronunciationOutcome::Limit { scope, limit } => {
                parameters.insert("limit", limit.to_string());
                let mut content = self.localized(
                    match scope {
                        PronunciationScope::Personal => "pron.limitHit",
                        PronunciationScope::Server => "spron.limitHit",
                    },
                    Some(locale),
                    guild_locale,
                    &parameters,
                )?;
                if self.payments_enabled && scope == PronunciationScope::Personal && limit == 3 {
                    let mut upsell = BTreeMap::new();
                    upsell.insert("url", self.premium_url.clone());
                    content.push('\n');
                    content.push_str(&self.localized(
                        "pron.limitUpsell",
                        Some(locale),
                        guild_locale,
                        &upsell,
                    )?);
                }
                Ok(content)
            }
            PronunciationOutcome::Removed { scope, term } => {
                parameters.insert("term", term);
                self.localized(
                    match scope {
                        PronunciationScope::Personal => "pron.removed",
                        PronunciationScope::Server => "spron.removed",
                    },
                    Some(locale),
                    guild_locale,
                    &parameters,
                )
            }
            PronunciationOutcome::NotFound { scope, term } => {
                parameters.insert("term", term);
                self.localized(
                    match scope {
                        PronunciationScope::Personal => "pron.notFound",
                        PronunciationScope::Server => "spron.notFound",
                    },
                    Some(locale),
                    guild_locale,
                    &parameters,
                )
            }
            PronunciationOutcome::NeedsManageGuild | PronunciationOutcome::GuildRequired => self
                .localized(
                    "error.needManageGuild",
                    Some(locale),
                    guild_locale,
                    &BTreeMap::new(),
                ),
            PronunciationOutcome::StoreUnavailable => self.localized(
                "error.generic",
                Some(locale),
                guild_locale,
                &BTreeMap::new(),
            ),
        }
    }
}

#[async_trait::async_trait]
impl GatewayEventSink for PronunciationGatewaySink {
    async fn on_message(
        &self,
        _context: Context,
        _message: serenity::model::channel::Message,
    ) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }

    async fn on_interaction(
        &self,
        context: Context,
        interaction: Interaction,
    ) -> Result<(), GatewayEventDispatchError> {
        if let Interaction::Modal(modal) = interaction {
            self.handle_modal(&context, modal).await?;
            return Ok(());
        }
        let Interaction::Command(command) = interaction else {
            return Ok(());
        };
        let Some(parsed) =
            parse_pronunciation_command(&command.data).map_err(|_| GatewayEventDispatchError)?
        else {
            return Ok(());
        };
        let guild_id = command.guild_id.map(|id| id.get().to_string());
        let user_id = command.user.id.get().to_string();
        let can_manage_guild = command
            .member
            .as_ref()
            .and_then(|member| member.permissions)
            .is_some_and(|permissions| permissions.contains(Permissions::MANAGE_GUILD));
        let outcome = self.service.execute(
            PronunciationInvocation {
                user_id: &user_id,
                guild_id: guild_id.as_deref(),
                can_manage_guild,
                now_ms: system_now_ms(),
            },
            parsed.clone(),
        );
        if let PronunciationOutcome::OpenAddForm { scope } = outcome {
            let modal = self.add_modal(&command, scope)?;
            command
                .create_response(&context, modal)
                .await
                .map_err(|error| {
                    eprintln!("[pronunciation] add modal response failed: {error}");
                    GatewayEventDispatchError
                })?;
            return Ok(());
        }
        let content = self.response(&command, outcome)?;
        context
            .http
            .create_interaction_response(
                command.id,
                &command.token,
                &Self::card_response_payload(&content),
                Vec::new(),
            )
            .await
            .map_err(|error| {
                eprintln!("[pronunciation] command card response failed: {error}");
                GatewayEventDispatchError
            })?;
        Ok(())
    }

    async fn on_guild_delete(&self, _guild_id: &str) -> Result<(), GatewayEventDispatchError> {
        Ok(())
    }
}

fn parse_pronunciation_modal_id(custom_id: &str) -> Option<(PronunciationScope, &str)> {
    let (prefix, id) = custom_id.split_once(':')?;
    if id.is_empty() || id.contains(':') || Uuid::parse_str(id).is_err() {
        return None;
    }
    let scope = match prefix {
        "pronAdd" => PronunciationScope::Personal,
        "spronAdd" => PronunciationScope::Server,
        _ => return None,
    };
    Some((scope, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vozen_core::PronunciationEntry;

    #[test]
    fn list_response_keeps_node_shape_and_scope_copy() {
        let sink = PronunciationGatewaySink::new(
            Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store"))),
            "https://vozen.org/premium#plans".into(),
            true,
        )
        .expect("sink");
        let command: serenity::model::application::CommandInteraction = serde_json::from_str(
            r#"{"id":"1","application_id":"1","data":{"id":"1","name":"pronunciation","type":1,"options":[{"name":"list","type":1,"options":[]}]},"guild_id":"2","channel_id":"3","member":null,"user":{"id":"4","username":"user","discriminator":"0"},"token":"token","version":1,"app_permissions":null,"locale":"en-US","guild_locale":null,"entitlements":[],"authorizing_integration_owners":{},"context":null,"attachment_size_limit":0}"#,
        ).expect("command");
        let content = sink
            .response(
                &command,
                PronunciationOutcome::List {
                    scope: PronunciationScope::Personal,
                    entries: vec![PronunciationEntry {
                        term: "gg".into(),
                        replacement: "good game".into(),
                    }],
                    limit: 3,
                },
            )
            .expect("response");
        assert!(content.contains("Your pronunciations"));
        assert!(content.contains("- gg -> good game"));
    }

    #[test]
    fn an_expired_pronunciation_form_gets_an_answer() {
        let sink = PronunciationGatewaySink::new(
            Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store"))),
            "https://vozen.org/#premium".into(),
            true,
        )
        .expect("sink");
        let form = |custom_id: &str| {
            let modal = json!({
                "id": "1", "application_id": "1", "channel_id": "3", "guild_id": "2",
                "data": {"custom_id": custom_id, "components": [
                    {"type": 1, "components": [{"type": 4, "custom_id": "term", "value": "gg"}]},
                    {"type": 1, "components": [{"type": 4, "custom_id": "say", "value": "good game"}]}
                ]},
                "user": {"id": "4", "username": "user", "discriminator": "0"},
                "token": "token", "version": 1, "locale": "pt-BR", "entitlements": [],
                "attachment_size_limit": 0
            });
            let modal: ModalInteraction = serde_json::from_value(modal).expect("modal");
            sink.modal_content(&modal).expect("content")
        };
        let expired = "Ocorreu um erro. Tenta outra vez.";
        let id = Uuid::new_v4().to_string();
        let form_id = format!("pronAdd:{id}");
        assert_eq!(form("another:form"), None);
        // Nobody opened this form since the last restart.
        assert_eq!(form(&form_id).as_deref(), Some(expired));

        let mut pending = PendingPronunciationForm {
            user_id: "4".into(),
            guild_id: Some("2".into()),
            scope: PronunciationScope::Personal,
            locale: "pt-BR".into(),
            guild_locale: None,
            issued_at_ms: system_now_ms(),
        };
        let open = |pending: &PendingPronunciationForm| {
            let mut forms = sink.pending_forms.lock().expect("forms");
            forms.insert(id.clone(), pending.clone());
        };
        open(&pending);
        assert!(form(&form_id).expect("answer").contains("good game"));
        pending.user_id = "5".into();
        open(&pending);
        assert_eq!(form(&form_id).as_deref(), Some(expired));
    }

    #[test]
    fn list_never_shows_more_saved_words_than_its_limit() {
        let store = Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store")));
        let sink = PronunciationGatewaySink::new(
            store.clone(),
            "https://vozen.org/premium#plans".into(),
            false,
        )
        .expect("sink");
        let user = |user_id| PronunciationInvocation {
            user_id,
            guild_id: None,
            can_manage_guild: false,
            now_ms: 1_700_000_000_000,
        };
        for (user_id, saved, header) in [("ended-plan", 50, "(50/50)"), ("free", 2, "(2/3)")] {
            for index in 0..saved {
                store
                    .lock()
                    .expect("store")
                    .add_user_pronunciation(user_id, &format!("word{index}"), "say", 50)
                    .expect("saved word");
            }
            let list = PronunciationCommand::List {
                scope: PronunciationScope::Personal,
            };
            let content = sink
                .response_localized("en-US", None, sink.service.execute(user(user_id), list))
                .expect("list");
            assert!(content.contains(header), "{content}");
        }
        assert_eq!(
            sink.service.execute(
                user("ended-plan"),
                PronunciationCommand::Add {
                    scope: PronunciationScope::Personal,
                    term: "one more".into(),
                    replacement: "say".into(),
                },
            ),
            PronunciationOutcome::Limit {
                scope: PronunciationScope::Personal,
                limit: 3,
            }
        );
    }

    #[test]
    fn long_lists_fit_one_discord_card_and_say_how_many_words_are_hidden() {
        let sink = PronunciationGatewaySink::new(
            Arc::new(Mutex::new(SqliteStore::open_in_memory().expect("store"))),
            "https://vozen.org/premium#plans".into(),
            true,
        )
        .expect("sink");
        let list = |scope, locale, entries| {
            sink.response_localized(
                locale,
                None,
                PronunciationOutcome::List {
                    scope,
                    entries,
                    limit: 50,
                },
            )
            .expect("list")
        };
        for (scope, command) in [
            (PronunciationScope::Personal, "`/pronunciation remove`"),
            (PronunciationScope::Server, "`/server-pronunciation remove`"),
        ] {
            for locale in ["en-US", "pt-BR", "el", "hu", "ka", "ja"] {
                for (term, replacement) in [("t", "r"), ("\u{1F600}", "\u{1F600}")] {
                    let entries = (0..50)
                        .map(|_| PronunciationEntry {
                            term: term.repeat(100),
                            replacement: replacement.repeat(200),
                        })
                        .collect::<Vec<_>>();
                    let whole_line = format!("- {} -> {}", entries[0].term, entries[0].replacement);
                    let content = list(scope, locale, entries);
                    assert!(content.encode_utf16().count() < 4_000, "{locale}");
                    let shown = content.lines().filter(|line| *line == whole_line).count();
                    assert!(shown > 0, "{locale}");
                    assert_eq!(content.lines().count(), shown + 2, "{locale}");
                    let more = content.lines().last().expect("last line");
                    assert!(more.contains(&(50 - shown).to_string()), "{more}");
                    assert!(more.contains(command), "{more}");
                }
            }
        }
        let short = list(
            PronunciationScope::Personal,
            "en-US",
            vec![PronunciationEntry {
                term: "gg".into(),
                replacement: "good game".into(),
            }],
        );
        assert_eq!(
            short.lines().skip(1).collect::<Vec<_>>(),
            ["- gg -> good game"]
        );
    }

    #[test]
    fn modal_ids_are_strict_and_scope_bound() {
        let id = Uuid::new_v4().to_string();
        assert_eq!(
            parse_pronunciation_modal_id(&format!("pronAdd:{id}")),
            Some((PronunciationScope::Personal, id.as_str()))
        );
        assert_eq!(
            parse_pronunciation_modal_id(&format!("spronAdd:{id}")),
            Some((PronunciationScope::Server, id.as_str()))
        );
        assert!(parse_pronunciation_modal_id("pronAdd:1").is_none());
        assert!(parse_pronunciation_modal_id(&format!("pronAdd:{id}:extra")).is_none());
        assert!(
            parse_pronunciation_modal_id("other:00000000-0000-0000-0000-000000000000").is_none()
        );
    }
}
