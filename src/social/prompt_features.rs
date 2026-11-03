//! Deterministic relevance for optional prompt policies and document tools.
//! Signals select context; they never authorize an operation or a notification.

use anyhow::Result;

use super::{config::SocialConfig, message_context, native_faces};
use crate::model::social::{
    ChatMessage, DeliveryStatus, GroupState, Quote, VoiceInput, VoiceStatus,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Features {
    pub documents: bool,
    pub quotes: bool,
    pub voice: bool,
    pub native_faces: bool,
    pub mentions: bool,
    pub images: bool,
}

/// Scope readiness is stable across request revisions. Relevance never changes
/// the tool set: app-server declares dynamic tools only when a thread starts.
pub(super) fn apply_scope(config: &mut SocialConfig, private: bool, scope: &str) {
    config.input_policy.resolve_scope(private, scope);
    config.documents_bound = !private
        && config.documents.enabled
        && config.documents.credential_file.is_some()
        && config.documents.bindings.contains_key(scope);
    if config.input_policy.conditional {
        config.enabled_tools.retain(|name| {
            (name != "group_documents" || config.documents_bound)
                && (name != "group_profile_manage" || !private)
        });
    }
}

pub(super) fn detect(state: &GroupState, id: u64, config: &SocialConfig) -> Result<Features> {
    let request = state
        .requests
        .get(&id)
        .ok_or_else(|| anyhow::anyhow!("request_missing"))?;
    let mut features = Features::default();
    // All task sources remain relevant on follow-ups such as “继续改”, even
    // when an earlier source has left the recent conversation window.
    for seq in &request.source_seqs {
        features.message(&state.record(*seq)?.message);
    }
    for record in message_context::request_window(state, id, config) {
        if !request.source_seqs.contains(&record.seq) {
            features.message(&record.message);
        }
    }

    // Match the bounded delivered-reply view in the prompt. A recent document
    // link can be the referent of “继续改” even when the original task is done.
    // General bot prose is not a new request to create a document.
    let mut delivered = state
        .requests
        .values()
        .filter(|request| {
            !request.control
                && request
                    .source_seqs
                    .iter()
                    .any(|seq| *seq >= state.context_start_seq)
        })
        .flat_map(|request| &request.bubbles)
        .filter(|bubble| bubble.status == DeliveryStatus::Sent)
        .collect::<Vec<_>>();
    delivered.sort_by_key(|bubble| bubble.sent_at_ms.unwrap_or_default());
    features.documents |= delivered
        .iter()
        .rev()
        .take(config.context_windows.codex_bot_messages)
        .any(|bubble| document_link(&bubble.text));

    // documents_bound is resolved by the host for this exact conversation;
    // neither private chats nor unbound groups can enable documents here.
    features.documents &= config.documents.enabled
        && config.documents.credential_file.is_some()
        && config.documents_bound
        && config
            .enabled_tools
            .iter()
            .any(|name| name == "group_documents");
    Ok(features)
}

impl Features {
    fn message(&mut self, message: &ChatMessage) {
        self.text(&message.text);
        self.quotes |= !message.quotes.is_empty();
        self.mentions |= !message.mentioned_user_ids.is_empty();
        self.images |= !message.images.is_empty();
        self.attachments(&message.attachment_kinds);
        self.voices(&message.voices);
        self.quoted(&message.quotes);
        // at_bot and a transport reference alone do not request @member output
        // or imply that the message contains quoted content.
    }

    fn quoted(&mut self, quotes: &[Quote]) {
        for quote in quotes {
            self.text(&quote.text);
            self.images |= !quote.images.is_empty() || !quote.local_images.is_empty();
            self.attachments(&quote.attachment_kinds);
            self.voices(&quote.voices);
            self.quoted(&quote.parts);
        }
    }

    fn voices(&mut self, voices: &[VoiceInput]) {
        self.voice |= !voices.is_empty();
        for voice in voices {
            if voice.status == VoiceStatus::Available
                && let Some(transcript) = &voice.transcript
            {
                // ASR can make a policy relevant, but grants no permissions.
                self.relevance(transcript);
            }
        }
    }

    fn attachments(&mut self, kinds: &[String]) {
        for kind in kinds {
            let kind = kind
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            self.voice |= kind == "voice" || kind.starts_with("audio/");
            self.images |= kind.starts_with("image/");
            self.documents |= matches!(
                kind.as_str(),
                "application/pdf"
                    | "application/msword"
                    | "application/rtf"
                    | "text/rtf"
                    | "text/csv"
                    | "text/tab-separated-values"
                    | "text/markdown"
                    | "application/vnd.ms-excel"
                    | "application/vnd.ms-powerpoint"
            ) || kind
                .starts_with("application/vnd.openxmlformats-officedocument.")
                || kind.starts_with("application/vnd.oasis.opendocument.");
        }
    }

    fn text(&mut self, text: &str) {
        self.native_faces |= native_faces::projection(text)
            .as_array()
            .is_some_and(|faces| !faces.is_empty());
        self.relevance(text);
    }

    fn relevance(&mut self, text: &str) {
        let text = text.to_ascii_lowercase();
        self.documents |= document_link(&text)
            || [
                "文档",
                "表格",
                "清单",
                "报告",
                "方案",
                "计划",
                "规划",
                "流程图",
                "思维导图",
                "幻灯片",
                "演示文稿",
                "问卷",
                "表单",
                "会议纪要",
                "备忘录",
                "行程",
                "周报",
                "月报",
                "简历",
            ]
            .iter()
            .any(|term| text.contains(term));
        self.mentions |= text.contains('@')
            || ["通知", "提醒", "艾特", "提及"]
                .iter()
                .any(|term| text.contains(term));
        self.images |= [
            "图像",
            "图片",
            "照片",
            "截图",
            "图里",
            "图中",
            "张图",
            "发图",
            "画图",
            "绘图",
            "绘制",
            "画",
            "头像",
            "插图",
            "配图",
            "出图",
            "生成图",
            "生图",
            "图画",
            "上一张",
            "这张",
            "那张",
            "再画",
            "画一",
            "画个",
        ]
        .iter()
        .any(|term| text.contains(term));
        // Match English words and filename extensions, not arbitrary substrings
        // such as “platform” (form) or “photogenic” (photo).
        for word in text.split(|character: char| !character.is_ascii_alphanumeric()) {
            self.documents |= matches!(
                word,
                "document"
                    | "documents"
                    | "spreadsheet"
                    | "spreadsheets"
                    | "worksheet"
                    | "slides"
                    | "checklist"
                    | "report"
                    | "table"
                    | "diagram"
                    | "mindmap"
                    | "plan"
                    | "outline"
                    | "proposal"
                    | "form"
                    | "word"
                    | "excel"
                    | "powerpoint"
                    | "ppt"
                    | "pptx"
                    | "pdf"
                    | "doc"
                    | "docx"
                    | "xls"
                    | "xlsx"
                    | "csv"
                    | "odt"
                    | "ods"
                    | "odp"
            );
            self.mentions |= matches!(word, "notify" | "mention" | "remind");
            self.images |= matches!(
                word,
                "image"
                    | "images"
                    | "picture"
                    | "pictures"
                    | "photo"
                    | "photos"
                    | "screenshot"
                    | "draw"
                    | "drawing"
                    | "illustration"
            );
        }
    }
}

fn document_link(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    ["docs.qq.com/", "doc.weixin.qq.com/", "docs.google.com/"]
        .iter()
        .any(|host| text.contains(host))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::social::{
        Bubble, ImageAttachment, MessageRecord, OutputImage, RequestRecord, RequestStatus,
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    fn config() -> SocialConfig {
        let mut config = SocialConfig {
            documents_bound: true,
            ..SocialConfig::default()
        };
        config.documents.enabled = true;
        config.documents.credential_file = Some("/example/documents.toml".into());
        config
    }

    fn state(text: &str) -> GroupState {
        GroupState {
            messages: vec![record(1, text)],
            requests: [(
                1,
                RequestRecord {
                    id: 1,
                    source_seqs: vec![1],
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        }
    }

    fn record(seq: u64, text: &str) -> MessageRecord {
        MessageRecord {
            seq,
            message: ChatMessage {
                id: format!("synthetic-message-{seq}"),
                text: text.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn scope_readiness_changes_tools_but_message_relevance_does_not() {
        let mut base = config();
        base.input_policy.conditional = true;
        base.documents
            .bindings
            .insert("synthetic-group".into(), "folder".into());
        let mut bound = base.clone();
        apply_scope(&mut bound, false, "synthetic-group");
        let mut unbound = base.clone();
        apply_scope(&mut unbound, false, "another-group");
        let mut private = base.clone();
        apply_scope(&mut private, true, "synthetic-group");
        assert!(
            bound
                .enabled_tools
                .iter()
                .any(|name| name == "group_documents")
        );
        assert!(
            !unbound
                .enabled_tools
                .iter()
                .any(|name| name == "group_documents")
        );
        assert!(
            !private
                .enabled_tools
                .iter()
                .any(|name| matches!(name.as_str(), "group_documents" | "group_profile_manage"))
        );
        let ordinary = state("hello");
        let docs = state("请帮我写文档");
        assert!(!detect(&ordinary, 1, &bound).unwrap().documents);
        assert!(detect(&docs, 1, &bound).unwrap().documents);
        assert_eq!(
            super::super::integration_control::key(&bound, &ordinary).unwrap(),
            super::super::integration_control::key(&bound, &docs).unwrap()
        );
        assert_ne!(
            super::super::integration_control::key(&bound, &ordinary).unwrap(),
            super::super::integration_control::key(&unbound, &ordinary).unwrap()
        );
        let loaded: SocialConfig = toml::from_str("").unwrap();
        assert!(!loaded.input_policy.conditional);
        assert!(!loaded.documents_bound);
        assert!(toml::from_str::<SocialConfig>("documents_bound = true").is_err());
    }

    #[test]
    fn changing_one_group_override_leaves_other_conversations_settings_and_keys_unchanged() {
        let state = state("hello");
        let base = SocialConfig::default();
        let mut changed = base.clone();
        changed.input_policy.groups.insert(
            "target-group".into(),
            super::super::config::GroupInputPolicy { conditional: true },
        );
        let effective = |config: &SocialConfig, private, scope| {
            let mut config =
                super::super::control::effective_config_for_scope(config, &state, Some(1), private)
                    .unwrap();
            apply_scope(&mut config, private, scope);
            config
        };
        for (private, scope) in [
            (false, "other-group"),
            (true, "target-group"),
            (true, "private-user"),
        ] {
            let before = effective(&base, private, scope);
            let after = effective(&changed, private, scope);
            assert!(!after.input_policy.conditional);
            // Steering compares the complete serialized effective settings.
            assert_eq!(
                serde_json::to_vec(&before).unwrap(),
                serde_json::to_vec(&after).unwrap()
            );
            assert_eq!(
                super::super::integration_control::key(&before, &state).unwrap(),
                super::super::integration_control::key(&after, &state).unwrap()
            );
        }
        let before = effective(&base, false, "target-group");
        let after = effective(&changed, false, "target-group");
        assert!(after.input_policy.conditional);
        assert!(after.input_policy.groups.is_empty());
        assert_ne!(
            super::super::integration_control::key(&before, &state).unwrap(),
            super::super::integration_control::key(&after, &state).unwrap()
        );
        assert!(std::ptr::eq(
            super::super::tool_catalog::catalog_for(&before),
            super::super::tool_catalog::catalog()
        ));
        assert!(!std::ptr::eq(
            super::super::tool_catalog::catalog_for(&after),
            super::super::tool_catalog::catalog()
        ));
        let legacy_prompt = super::super::runtime::codex_prompt(&state, 1, &before).unwrap();
        let conditional_prompt = super::super::runtime::codex_prompt(&state, 1, &after).unwrap();
        assert!(legacy_prompt.contains(super::super::voice::ASR_POLICY));
        assert!(!conditional_prompt.contains(super::super::voice::ASR_POLICY));
    }

    #[test]
    fn chinese_image_requests_receive_rules_without_an_existing_attachment() {
        for text in ["画只猫", "绘制一只猫", "做个头像", "生成一张插图"] {
            assert!(detect(&state(text), 1, &config()).unwrap().images, "{text}");
        }
    }

    #[test]
    fn new_fields_refresh_verified_policy_without_rotating_tools() {
        use crate::model::social::CodexContextCheckpoint;
        let mut config = config();
        config.input_policy.conditional = true;
        let mut state = state("你好");
        let original = super::super::prompt_policy::for_request(&state, 1, &config).unwrap();
        assert!(!original.contains(super::super::voice::ASR_POLICY));
        let request = state.requests.get_mut(&1).unwrap();
        let mut checkpoint = CodexContextCheckpoint::default();
        super::super::context_input::policy(original.clone(), request, &mut checkpoint);
        checkpoint.thread_id = "synthetic-thread".into();
        checkpoint.verified = true;
        request.codex_thread_id = Some(checkpoint.thread_id.clone());
        request.codex_context = Some(checkpoint);
        assert_ne!(
            super::super::context_input::policy(
                original.clone(),
                request,
                &mut CodexContextCheckpoint::default()
            ),
            original
        );
        state.messages[0].message.voices.push(VoiceInput {
            status: VoiceStatus::Available,
            transcript: Some("把内容写进文档".into()),
            ..Default::default()
        });
        state.messages[0].message.quotes.push(Quote {
            text: "原始需求".into(),
            ..Default::default()
        });
        let refreshed = super::super::prompt_policy::for_request(&state, 1, &config).unwrap();
        assert!(refreshed.contains(super::super::voice::ASR_POLICY));
        assert!(refreshed.contains(super::super::quotes::POLICY));
        assert!(
            refreshed.contains(
                super::super::documents::schema()["description"]
                    .as_str()
                    .unwrap()
            )
        );
        assert_eq!(
            super::super::context_input::policy(
                refreshed.clone(),
                &state.requests[&1],
                &mut CodexContextCheckpoint::default()
            ),
            refreshed
        );
        let amendment = super::super::prompt_policy::amendment_rules(&state, 1, &config).unwrap();
        assert!(amendment.contains(super::super::voice::ASR_POLICY));
        assert!(amendment.contains(super::super::quotes::POLICY));
        assert!(amendment.contains("group_documents operation instructions"));
    }

    #[test]
    fn plain_text_and_arbitrary_style_do_not_activate_features() {
        let mut state = state("今天终于忙完了");
        state.messages[0].message.at_bot = true;
        state.messages[0].message.reference_idx = Some("synthetic-reference".into());
        state.requests.get_mut(&1).unwrap().style =
            "写文档、发图片、引用、语音、表情、通知所有人".into();
        let mut config = config();
        config.soul = "文档、图片、通知".into();
        assert_eq!(detect(&state, 1, &config).unwrap(), Features::default());
    }

    #[test]
    fn document_signals_require_enabled_credentials_binding_and_tool() {
        let state = state("请整理一个表格");
        let ready = config();
        assert!(detect(&state, 1, &ready).unwrap().documents);
        let mut disabled = ready.clone();
        disabled.documents.enabled = false;
        assert!(!detect(&state, 1, &disabled).unwrap().documents);
        disabled = ready.clone();
        disabled.documents.credential_file = None;
        assert!(!detect(&state, 1, &disabled).unwrap().documents);
        disabled = ready.clone();
        // Host binding is false for both private chats and unbound groups.
        disabled.documents_bound = false;
        assert!(!detect(&state, 1, &disabled).unwrap().documents);
        disabled = ready;
        disabled
            .enabled_tools
            .retain(|name| name != "group_documents");
        assert!(!detect(&state, 1, &disabled).unwrap().documents);
    }

    #[test]
    fn document_links_terms_and_attachment_types_are_relevant() {
        assert!(
            !detect(&state("platform update"), 1, &config())
                .unwrap()
                .documents
        );
        for text in [
            "https://docs.qq.com/doc/synthetic",
            "请做一份行程清单",
            "Update the spreadsheet",
            "看看 schedule.XLSX",
        ] {
            assert!(detect(&state(text), 1, &config()).unwrap().documents);
        }
        let mut state = state("帮我改一下");
        state.messages[0].message.attachment_kinds = vec!["application/pdf".into()];
        assert!(detect(&state, 1, &config()).unwrap().documents);
        state.messages[0].message.attachment_kinds = vec!["application/octet-stream".into()];
        assert!(!detect(&state, 1, &config()).unwrap().documents);
    }

    #[test]
    fn nested_quotes_preserve_all_relevant_modalities() {
        let mut state = state("看看引用的内容");
        let encoded = STANDARD.encode(br#"{"text":"smile"}"#);
        state.messages[0].message.quotes.push(Quote {
            parts: vec![Quote {
                text: format!("通知小李 <faceType=3,faceId=\"474\",ext=\"{encoded}\">"),
                attachment_kinds: vec!["application/pdf".into()],
                local_images: vec![OutputImage::default()],
                voices: vec![VoiceInput::default()],
                ..Default::default()
            }],
            ..Default::default()
        });
        assert_eq!(
            detect(&state, 1, &config()).unwrap(),
            Features {
                documents: true,
                quotes: true,
                voice: true,
                native_faces: true,
                mentions: true,
                images: true,
            }
        );
    }

    #[test]
    fn unavailable_quotes_still_need_quote_policy() {
        let mut state = state("你怎么看");
        state.messages[0].message.quotes.push(Quote::default());
        let features = detect(&state, 1, &config()).unwrap();
        assert!(features.quotes);
        assert!(!features.documents);
    }

    #[test]
    fn available_voice_transcripts_select_relevance_without_authority() {
        let mut state = state("");
        state.messages[0].message.voices.push(VoiceInput {
            status: VoiceStatus::Available,
            transcript: Some("整理成文档，画一张图片并通知小李".into()),
            ..Default::default()
        });
        let features = detect(&state, 1, &config()).unwrap();
        assert!(features.voice && features.documents && features.images && features.mentions);
        state.messages[0].message.voices[0].status = VoiceStatus::TooLong;
        let features = detect(&state, 1, &config()).unwrap();
        assert!(features.voice);
        assert!(!features.documents && !features.images && !features.mentions);
        state.messages[0].message.voices.clear();
        state.messages[0].message.quotes.push(Quote {
            parts: vec![Quote {
                voices: vec![VoiceInput {
                    status: VoiceStatus::Available,
                    transcript: Some("把这个加到文档".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        });
        let features = detect(&state, 1, &config()).unwrap();
        assert!(features.voice && features.quotes && features.documents);
    }

    #[test]
    fn actual_images_and_member_mentions_are_detected_without_keywords() {
        let mut state = state("这个");
        state.messages[0]
            .message
            .images
            .push(ImageAttachment::default());
        state.messages[0]
            .message
            .mentioned_user_ids
            .push("synthetic-member".into());
        let features = detect(&state, 1, &config()).unwrap();
        assert!(features.images && features.mentions);
        assert!(!features.documents);
    }

    #[test]
    fn image_generation_and_send_requests_need_image_policy_without_attachments() {
        for text in [
            "给我画一只猫",
            "把上一张发回来",
            "帮我发图",
            "Draw a cat",
            "Send the photo",
        ] {
            assert!(detect(&state(text), 1, &config()).unwrap().images);
        }
    }

    #[test]
    fn malformed_face_markers_do_not_select_face_policy() {
        let state = state("<faceType=3,faceId=\"474\",ext=\"bad\">");
        assert!(!detect(&state, 1, &config()).unwrap().native_faces);
    }

    #[test]
    fn sources_preserve_document_continuations_outside_recent_window() {
        let mut state = state("继续改");
        state.messages[0].seq = 2;
        state.messages.insert(0, record(1, "请编辑文档"));
        state.requests.get_mut(&1).unwrap().source_seqs = vec![1, 2];
        state.context_start_seq = 2;
        let mut config = config();
        config.context_windows.codex_messages = Some(1);
        assert!(detect(&state, 1, &config).unwrap().documents);
    }

    #[test]
    fn context_matches_request_window_and_ignores_completed_or_old_sources() {
        let mut state = state("今天怎么样");
        state.messages.push(record(2, "请修改文档"));
        assert!(detect(&state, 1, &config()).unwrap().documents);
        state.messages[1].applied_request = Some(2);
        state.messages[1].applied_revision = Some(1);
        state.requests.insert(
            2,
            RequestRecord {
                id: 2,
                source_seqs: vec![2],
                status: RequestStatus::Completed,
                generated_revision: 1,
                delivered_revision: 1,
                ..Default::default()
            },
        );
        assert!(!detect(&state, 1, &config()).unwrap().documents);
        let mut config = config();
        config.enabled_tools.retain(|name| name != "message_lookup");
        assert!(detect(&state, 1, &config).unwrap().documents);
        state.context_start_seq = 3;
        assert!(!detect(&state, 1, &config).unwrap().documents);
    }

    #[test]
    fn delivered_document_links_use_the_same_bounded_bot_context() {
        let mut state = state("继续改");
        state.requests.get_mut(&1).unwrap().bubbles = vec![
            Bubble {
                text: "https://docs.qq.com/doc/synthetic".into(),
                status: DeliveryStatus::Sent,
                sent_at_ms: Some(1),
                ..Default::default()
            },
            Bubble {
                text: "稍后继续".into(),
                status: DeliveryStatus::Sent,
                sent_at_ms: Some(2),
                ..Default::default()
            },
        ];
        let mut config = config();
        assert!(detect(&state, 1, &config).unwrap().documents);
        config.context_windows.codex_bot_messages = 1;
        assert!(!detect(&state, 1, &config).unwrap().documents);
        config.context_windows.codex_bot_messages = 2;
        state.requests.get_mut(&1).unwrap().bubbles[0].status = DeliveryStatus::Pending;
        assert!(!detect(&state, 1, &config).unwrap().documents);
        state.requests.get_mut(&1).unwrap().bubbles[0].status = DeliveryStatus::Sent;
        state.context_start_seq = 2;
        assert!(!detect(&state, 1, &config).unwrap().documents);
    }

    #[test]
    fn missing_request_or_source_fails_like_prompt_assembly() {
        assert!(detect(&GroupState::default(), 1, &config()).is_err());
        let mut state = state("hello");
        state.messages.clear();
        assert!(detect(&state, 1, &config()).is_err());
    }
}
