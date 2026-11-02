//! Synthetic, offline measurement of the application-owned model input.
//! Never loads deployed config, account state, chat archives, or model services.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{Value, json};

use super::{codex_prompt_with_reserve, execution_request, prompt_append};
use crate::{
    codex::app_server::{
        protocol::{ThreadStartParams, TurnInputItem, TurnStartParams},
        social_tool_policy,
    },
    model::social::{
        ChatMessage, GroupProfile, GroupProfileFields, GroupState, ImageAttachment,
        ParticipationMode, Quote, RequestRecord, RequestStatus, VoiceInput, VoiceStatus,
    },
    social::{self, config::SocialConfig, history::History, input_budget, media::MediaStore},
};

const SCENARIOS: [&str; 6] = ["text", "image", "voice", "quote", "long_task", "stickers"];
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const SNAPSHOT_TIME: &str = "2026-11-03T00:00:00.000000000+00:00";

#[derive(Clone, Serialize)]
struct Measure {
    utf8_bytes: usize,
    unicode_chars: usize,
    estimated_text_tokens: usize,
}
impl Measure {
    fn of(text: &str) -> Self {
        Self {
            utf8_bytes: text.len(),
            unicode_chars: text.chars().count(),
            estimated_text_tokens: input_budget::estimate(text),
        }
    }
}

#[derive(Serialize)]
struct Segment {
    name: String,
    start_byte: usize,
    end_byte: usize,
    measure: Measure,
}

#[derive(Default)]
struct Segments(Vec<(usize, usize, String)>);
impl Segments {
    fn mark(&mut self, name: &str, whole: &str, text: &str) -> Result<()> {
        ensure!(!text.is_empty(), "empty_baseline_segment");
        let start = whole
            .find(text)
            .with_context(|| format!("missing_baseline_segment:{name}"))?;
        ensure!(
            whole.matches(text).count() == 1,
            "ambiguous_baseline_segment:{name}"
        );
        self.0.push((start, start + text.len(), name.into()));
        Ok(())
    }
    fn span(&mut self, name: &str, start: usize, end: usize) {
        if start != end {
            self.0.push((start, end, name.into()));
        }
    }
    fn finish(mut self, whole: &str) -> Result<Vec<Segment>> {
        self.0.sort_by_key(|v| v.0);
        let mut result = Vec::new();
        let mut cursor = 0;
        for (start, end, name) in self.0 {
            ensure!(
                start >= cursor && end <= whole.len(),
                "overlapping_baseline_segments"
            );
            if start > cursor {
                result.push(segment(
                    "framing_headers_and_separators",
                    whole,
                    cursor,
                    start,
                ));
            }
            result.push(segment(&name, whole, start, end));
            cursor = end;
        }
        if cursor < whole.len() {
            result.push(segment(
                "framing_headers_and_separators",
                whole,
                cursor,
                whole.len(),
            ));
        }
        let rebuilt: String = result
            .iter()
            .map(|s| &whole[s.start_byte..s.end_byte])
            .collect();
        ensure!(rebuilt == whole, "baseline_reconstruction_failed");
        ensure!(
            result.iter().map(|s| s.measure.utf8_bytes).sum::<usize>() == whole.len(),
            "baseline_byte_total_mismatch"
        );
        ensure!(
            result
                .iter()
                .map(|s| s.measure.unicode_chars)
                .sum::<usize>()
                == whole.chars().count(),
            "baseline_char_total_mismatch"
        );
        Ok(result)
    }
}
fn segment(name: &str, whole: &str, start: usize, end: usize) -> Segment {
    Segment {
        name: name.into(),
        start_byte: start,
        end_byte: end,
        measure: Measure::of(&whole[start..end]),
    }
}

struct Sample {
    name: &'static str,
    prompt: String,
    // Only application-owned fields of thread/start; environment registration is excluded.
    thread_fields: Value,
    turn_fields: Value,
    report: Value,
}

fn push_message(state: &mut GroupState, text: &str) -> Result<u64> {
    state
        .ingest(
            ChatMessage {
                id: format!("synthetic-message-{}", state.next_seq),
                author_id: "synthetic-person-a".into(),
                author_name: Some("示例成员甲".into()),
                text: text.into(),
                timestamp_ms: 1_793_664_000_000 + state.next_seq as i64 * 1000,
                ..Default::default()
            },
            100,
        )?
        .context("synthetic_message_missing")
}

// The live clock is not an input dependency of this synthetic comparison. Replace
// only its application-owned field; do not normalize any policy or conversation text.
fn fixed_snapshot(prefix: String) -> Result<(String, String)> {
    let (policy, context) = prefix
        .rsplit_once("\n\n")
        .context("baseline_context_boundary")?;
    let mut context: Value = serde_json::from_str(context)?;
    context["context_snapshot_at"] = json!(SNAPSHOT_TIME);
    let context = serde_json::to_string(&context)?;
    Ok((format!("{policy}\n\n{context}"), context))
}

async fn sample(name: &'static str) -> Result<Sample> {
    let temp = tempfile::tempdir()?;
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
    let mut config = SocialConfig {
        data_dir: temp.path().into(),
        mode: ParticipationMode::Social,
        persona_files: true,
        identity: social::persona::DEFAULT_IDENTITY.into(),
        group_profile: Some(GroupProfile {
            fields: GroupProfileFields {
                purpose: "虚构的两人日常交流群；所有样本均为合成数据。".into(),
                role: "陪聊，也认真帮助解决问题。".into(),
                style: "自然、轻松，认真问题充分回答。".into(),
                boundaries: "只使用本会话提供的背景。".into(),
            },
            revision: 1,
            ..Default::default()
        }),
        ..Default::default()
    };
    // These six cases differ only in their stated input feature. The plain-text
    // case intentionally disables stickers, so `stickers` is an exact on/off pair.
    config.memory.enabled = true;
    config.stickers.enabled = name == "stickers";
    let mut state = GroupState {
        group_profile: config.group_profile.clone(),
        ..Default::default()
    };
    push_message(&mut state, "刚忙完，准备休息一下。")?;
    let text = match name {
        "image" => "这张图里是什么？",
        "voice" => "",
        "quote" => "你觉得刚才这个主意怎么样？",
        "long_task" => {
            "请为一个虚构的小型工具设计实现方案，列出接口、错误处理和测试步骤，再给出可运行示例。"
        }
        _ => "今天终于忙完了，聊两句。",
    };
    let seq = push_message(&mut state, text)?;
    let source = &mut state.messages.last_mut().expect("source").message;
    source.at_bot = true;
    source.reference_idx = Some("synthetic-reference".into());
    if name == "image" {
        source.images.push(ImageAttachment {
            url: "https://example.com/synthetic.png".into(),
            content_type: "image/png".into(),
        });
        source.attachment_kinds.push("image/png".into());
    }
    if name == "voice" {
        source.voices.push(VoiceInput {
            status: VoiceStatus::Available,
            transcript: Some("今天终于忙完了，聊两句。".into()),
            ..Default::default()
        });
        source.attachment_kinds.push("voice".into());
    }
    if name == "quote" {
        source.quotes.push(Quote {
            text: "周末一起看一部电影。".into(),
            author_id: Some("synthetic-person-b".into()),
            author_name: Some("示例成员乙".into()),
            ..Default::default()
        });
    }
    state.requests.insert(
        1,
        RequestRecord {
            id: 1,
            revision: 1,
            owner_id: "synthetic-person-a".into(),
            contributor_ids: vec!["synthetic-person-a".into()],
            source_seqs: vec![seq],
            status: RequestStatus::Queued,
            long_task: name == "long_task",
            ..Default::default()
        },
    );
    state.next_request = 2;
    let history = History::new(temp.path(), "synthetic-group")?;
    history.save(&state)?;
    let workspace = temp.path().join("workspace");
    social::store::private_directory(&workspace)?;
    let scope = super::ConversationTarget::Group("synthetic-group".into()).scope_tag();
    let media = MediaStore::new(temp.path(), &scope)?;
    if name == "image" {
        // Populate the exact cache key before collect/prepare; this path cannot
        // download anything. All image bytes are a public-domain synthetic pixel.
        let image = format!("data:image/png;base64,{PNG}");
        assert_eq!(
            STANDARD.decode(PNG)?.get(..8),
            Some(&b"\x89PNG\r\n\x1a\n"[..])
        );
        media.stage_bound_inputs(
            &workspace,
            &[image],
            &["remote:https://example.com/synthetic.png".into()],
        )?;
    }
    let images = social::image_inputs::collect(&state, 1, &config)?;
    let (data, mut bindings, keys) =
        social::image_inputs::prepare(&images, &media, &workspace).await?;
    social::image_inputs::add_provenance(&mut bindings, &state)?;
    let mut suffix = String::new();
    social::memory_context::append(&mut suffix, &config, &history, false, &state, 1);
    ensure!(
        !suffix.contains(social::memory_context::UNAVAILABLE),
        "synthetic_memory_unavailable"
    );
    prompt_append::sticker_policy(&mut suffix, &config);
    if config.stickers.enabled {
        let bound = social::sticker_agent::bind(&data, &bindings, &state);
        let known = social::sticker_agent::known_inputs(&config, &scope, &bound)?;
        prompt_append::sticker_inputs(&mut suffix, &known)?;
    }
    prompt_append::visual_bindings(&mut suffix, &bindings)?;
    let mut files = media.stage_bound_inputs(&workspace, &data, &keys)?;
    for file in &mut files {
        // Time elapsed during a local test is irrelevant to the request size.
        file["expires_in_seconds"] = json!(86400);
        // The cache nonce is random but not a model-visible semantic input.
        // Preserve its length and the original path/index shape for byte counts.
        let path = file["path"]
            .as_str()
            .context("synthetic_image_path_missing")?;
        let (prefix, nonce) = path
            .rsplit_once('-')
            .context("synthetic_image_nonce_missing")?;
        let nonce = nonce
            .strip_suffix(".png")
            .context("synthetic_png_suffix_missing")?;
        file["path"] = json!(format!("{prefix}-{}.png", "0".repeat(nonce.len())));
    }
    prompt_append::staged_files(&mut suffix, &files)?;
    let (visual_data, animation_bindings) = social::stickers::visual_preview(&data)?;
    ensure!(
        animation_bindings.is_empty(),
        "synthetic_png_must_not_be_animated"
    );
    // Worker prepares this again after suffix construction, reserving its estimate.
    let (prefix, _) = codex_prompt_with_reserve(
        &state,
        1,
        &config,
        Some(&history),
        input_budget::estimate(&suffix),
    )?;
    let (prefix, context) = fixed_snapshot(prefix)?;
    let request = execution_request(&state, format!("{prefix}{suffix}"), &config)?;
    let prompt = request.prompt;
    let mut segments = Segments::default();
    let behavior = config
        .behavior
        .response_prompt(config.mode, &config.reply_format)?;
    segments.span(
        "main_instructions",
        0,
        prompt
            .find(&behavior)
            .context("baseline_behavior_missing")?,
    );
    for (label, value) in [
        ("behavior.response_prompt", behavior.as_str()),
        ("message_context.POLICY", social::message_context::POLICY),
        ("quotes.POLICY", social::quotes::POLICY),
        ("native_faces.POLICY", social::native_faces::POLICY),
        ("voice.ASR_POLICY", social::voice::ASR_POLICY),
        ("identity", config.identity.as_str()),
        ("soul", config.soul.as_str()),
        ("persona_control.POLICY", social::persona_control::POLICY),
        ("group_profile.POLICY", social::group_profile::POLICY),
        ("mentions.POLICY", social::mentions::POLICY),
        ("interaction.POLICY", social::interaction::POLICY),
        ("expression_policy", config.stickers.usage_instructions()),
        ("memory_agent.POLICY", social::memory_agent::POLICY),
        ("context_json", context.as_str()),
    ] {
        segments.mark(label, &prompt, value)?;
    }
    segments.mark(
        "group_profile_snapshot",
        &prompt,
        &social::group_profile::snapshot(config.group_profile.as_ref()).to_string(),
    )?;
    segments.mark(
        "integrations_instructions",
        &prompt,
        &social::integration_control::prompt(&config),
    )?;
    let memory_json = suffix
        .lines()
        .find(|line| line.starts_with('{'))
        .context("baseline_memory_json_missing")?;
    let _: Value = serde_json::from_str(memory_json)?;
    segments.mark("memory_snapshot_json", &prompt, memory_json)?;
    if config.stickers.enabled {
        segments.mark("stickers.POLICY", &prompt, social::stickers::POLICY)?;
        segments.mark(
            "sticker_agent.POLICY",
            &prompt,
            social::sticker_agent::POLICY,
        )?;
    }
    if !bindings.is_empty() {
        segments.mark(
            "visual_bindings_json",
            &prompt,
            &serde_json::to_string(&bindings)?,
        )?;
    }
    if !files.is_empty() {
        segments.mark(
            "staged_image_files_json",
            &prompt,
            &serde_json::to_string(&files)?,
        )?;
    }
    for (name, start) in [
        (
            "memory_snapshot_instructions",
            "Current scoped memory snapshot (",
        ),
        ("visual_bindings_instructions", "Visual input bindings:"),
        (
            "staged_image_instructions",
            "Application-staged image files",
        ),
        ("sticker_input_instructions", "Host sticker_inputs ("),
        ("sticker_settings", "Application sticker settings:"),
    ] {
        if let Some(line) = suffix.lines().find(|line| line.starts_with(start)) {
            segments.mark(name, &prompt, line)?;
        }
    }
    let segments = segments.finish(&prompt)?;
    let budget_definitions =
        social_tool_policy::definitions(&config.enabled_tools, social::tool_catalog::catalog());
    let mut tools = prompt_append::tool_names(&config, false);
    let native_execution = tools.iter().any(|t| t == "workspace_exec");
    if native_execution {
        social_tool_policy::remove_native_wrappers(&mut tools, false);
    }
    let thread_fields = serde_json::to_value(ThreadStartParams {
        dynamic_tools: Some(social_tool_policy::definitions(
            &tools,
            social::tool_catalog::catalog(),
        )),
        ..Default::default()
    })?;
    let schema = social::reply::bubble_schema(&social::interaction::reply_config(
        &config,
        config.interactions.enabled,
    ));
    let mut input = vec![TurnInputItem::Text {
        text: prompt.clone(),
    }];
    input.extend(
        visual_data
            .iter()
            .cloned()
            .map(|url| TurnInputItem::Image { url }),
    );
    let turn_fields = serde_json::to_value(TurnStartParams {
        environments: None,
        thread_id: "synthetic-thread".into(),
        input,
        approval_policy: None,
        approvals_reviewer: None,
        sandbox_policy: None,
        permissions: None,
        runtime_workspace_roots: None,
        model: request.model,
        effort: Some(request.reasoning_effort.as_str().into()),
        service_tier: None,
        collaboration_mode: None,
        output_schema: Some(schema),
    })?;
    ensure!(
        turn_fields["input"][0]["text"] == prompt,
        "baseline_wire_prompt_mismatch"
    );
    let dynamic_tools = serde_json::to_string(&thread_fields["dynamicTools"])?;
    let output_schema = serde_json::to_string(&turn_fields["outputSchema"])?;
    let exact_text = format!("{prompt}{dynamic_tools}{output_schema}");
    let tools_report: Vec<_> = thread_fields["dynamicTools"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|ns| ns["tools"].as_array().into_iter().flatten())
        .map(|tool| json!({"name":tool["name"], "measure": Measure::of(&tool.to_string())}))
        .collect();
    let report = json!({
        "scenario":name,
        "fixture":{"mode":"mode-3","persona":"built-in default IDENTITY and SOUL in memory; no deployed persona files loaded","group_profile":"synthetic four-field profile","memory":"empty synthetic scoped store and synthetic member mapping","enabled_skills":[],"native_execution":native_execution,"native_browser":false,"stickers_enabled":config.stickers.enabled,"long_task":name=="long_task","clock_normalization":{"context_snapshot_at":SNAPSHOT_TIME,"staged_image_expires_in_seconds":86400,"staged_image_nonce":"same-length zeroes"}},
        "prompt":Measure::of(&prompt), "segments":segments,
        "dynamic_tools_wire":Measure::of(&dynamic_tools), "dynamic_tools":tools_report,
        "output_schema":Measure::of(&output_schema),
        "application_text_total":Measure::of(&exact_text),
        "budget_estimate_uses_pre_filter_definitions":Measure::of(&serde_json::to_string(&budget_definitions)?),
        "configured_tool_names":config.enabled_tools,"wire_tool_names":tools,
        "images":{"count":visual_data.len(),"pixel_tokens":"not measured","data_url_wire_bytes":visual_data.iter().map(String::len).sum::<usize>()},
        "transport_only":{"thread_fields":Measure::of(&thread_fields.to_string()),"turn_fields":Measure::of(&turn_fields.to_string()),"note":"Escaping, method parameters and base64 are wire bytes, not billed model tokens; do not add these to application_text_total."},
        "token_estimate":"input_budget::estimate: ceil(ASCII bytes/4)+non-ASCII scalar count. Segment estimates may round independently; application_text_total is recomputed from concatenated text, not a segment sum."
    });
    Ok(Sample {
        name,
        prompt,
        thread_fields,
        turn_fields,
        report,
    })
}

#[tokio::test]
async fn synthetic_baseline_covers_real_prompt_and_wire_fields() -> Result<()> {
    let mut samples = Vec::new();
    for name in SCENARIOS {
        samples.push(sample(name).await?);
    }
    for sample in &samples {
        let names = sample.report["wire_tool_names"].as_array().unwrap();
        assert!(!names.iter().any(|name| name == "workspace_exec"));
        assert_eq!(
            names.iter().any(|name| name == "sticker_lookup"),
            sample.name == "stickers"
        );
        assert!(sample.prompt.contains(social::voice::ASR_POLICY));
        assert!(sample.prompt.contains(social::quotes::POLICY));
        assert!(sample.prompt.contains(social::native_faces::POLICY));
        assert_eq!(
            sample.turn_fields["input"].as_array().unwrap().len(),
            if sample.name == "image" { 2 } else { 1 }
        );
    }
    let text = &samples[0];
    let stickers = &samples[5];
    assert!(stickers.prompt.len() > text.prompt.len());
    // Canonicalized clocks and synthetic storage yield repeatable full exports.
    let repeated = sample("text").await?;
    assert_eq!(text.prompt, repeated.prompt);
    assert_eq!(text.thread_fields, repeated.thread_fields);
    assert_eq!(text.turn_fields, repeated.turn_fields);
    Ok(())
}

fn write_new(directory: &Path, name: &str, content: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join(name))?;
    file.write_all(content)?;
    Ok(())
}

#[tokio::test]
#[ignore = "offline export; requires CLAWMINGLE_BASELINE_OUTPUT pointing to a fresh ignored .local directory"]
async fn export_synthetic_prompt_baseline() -> Result<()> {
    let path =
        std::env::var_os("CLAWMINGLE_BASELINE_OUTPUT").context("set_CLAWMINGLE_BASELINE_OUTPUT")?;
    let path = std::path::PathBuf::from(path);
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize()?;
    ensure!(
        path.is_absolute() && path.starts_with(root.join(".local")),
        "baseline_output_must_be_under_this_worktree_local"
    );
    let relative = path.strip_prefix(&root)?;
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_))),
        "baseline_output_not_normalized"
    );
    let mut parent = root.clone();
    for part in relative.components() {
        parent.push(part);
        match fs::symlink_metadata(&parent) {
            Ok(metadata) => ensure!(
                !metadata.file_type().is_symlink(),
                "baseline_output_symlink"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    ensure!(!path.exists(), "baseline_output_must_be_new");
    let ignored = std::process::Command::new("git")
        .args(["check-ignore", "--quiet", "--"])
        .arg(&path)
        .current_dir(&root)
        .status()?;
    ensure!(ignored.success(), "baseline_output_not_ignored");
    social::store::private_directory(&path)?;
    ensure!(
        path.canonicalize()?
            .starts_with(root.join(".local").canonicalize()?),
        "baseline_output_escaped_local"
    );
    let mut reports = Vec::new();
    for name in SCENARIOS {
        let sample = sample(name).await?;
        write_new(
            &path,
            &format!("{name}.prompt.txt"),
            sample.prompt.as_bytes(),
        )?;
        write_new(
            &path,
            &format!("{name}.thread-fields.json"),
            &serde_json::to_vec_pretty(&sample.thread_fields)?,
        )?;
        write_new(
            &path,
            &format!("{name}.turn-fields.json"),
            &serde_json::to_vec_pretty(&sample.turn_fields)?,
        )?;
        reports.push(sample.report);
    }
    let report = json!({"format_version":1,"scope":"Complete application-generated text, dynamicTools and outputSchema for fresh synthetic group requests. No real config, chat, credentials, network or model execution.","excluded":["Codex built-in system/developer instructions","native tool/MCP schemas and skill contents loaded later by Codex","native environment registration and model-specific framing","pre-existing model history and follow-up tool/model rounds","image tokenizer cost","provider-specific tokenizer and actual billed/cached tokens"],"samples":reports});
    write_new(
        &path,
        "measurements.json",
        &serde_json::to_vec_pretty(&report)?,
    )?;
    println!(
        "Exported {} synthetic samples; measurement artifacts remain ignored.",
        SCENARIOS.len()
    );
    assert_eq!(fs::read_dir(&path)?.count(), SCENARIOS.len() * 3 + 1);
    Ok(())
}

// Stage 1 deliberately leaves the original sample() and its legacy segment
// assertions above untouched. This parallel renderer is checked byte-for-byte
// against it with the opt-in disabled, including the actual protocol fields.
async fn stage1_sample(
    name: &'static str,
    conditional: bool,
    documents_bound: bool,
    text_override: Option<&str>,
) -> Result<Sample> {
    let temp = tempfile::tempdir()?;
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
    let mut config = SocialConfig {
        data_dir: temp.path().into(),
        mode: ParticipationMode::Social,
        persona_files: true,
        identity: social::persona::DEFAULT_IDENTITY.into(),
        group_profile: Some(GroupProfile {
            fields: GroupProfileFields {
                purpose: "虚构的两人日常交流群；所有样本均为合成数据。".into(),
                role: "陪聊，也认真帮助解决问题。".into(),
                style: "自然、轻松，认真问题充分回答。".into(),
                boundaries: "只使用本会话提供的背景。".into(),
            },
            revision: 1,
            ..Default::default()
        }),
        ..Default::default()
    };
    // These six cases differ only in their stated input feature. The plain-text
    // case intentionally disables stickers, so `stickers` is an exact on/off pair.
    config.input_policy.conditional = conditional;
    if documents_bound {
        config.documents.enabled = true;
        // Configuration evidence only: no credential file is created or read.
        config.documents.credential_file = Some(temp.path().join("synthetic-documents.toml"));
        config
            .documents
            .bindings
            .insert("synthetic-group".into(), "synthetic-folder".into());
    }
    social::prompt_features::apply_scope(&mut config, false, "synthetic-group");
    config.memory.enabled = true;
    config.stickers.enabled = name == "stickers";
    let mut state = GroupState {
        group_profile: config.group_profile.clone(),
        ..Default::default()
    };
    push_message(&mut state, "刚忙完，准备休息一下。")?;
    let text = match name {
        "image" => "这张图里是什么？",
        "voice" => "",
        "quote" => "你觉得刚才这个主意怎么样？",
        "long_task" => {
            "请为一个虚构的小型工具设计实现方案，列出接口、错误处理和测试步骤，再给出可运行示例。"
        }
        _ => "今天终于忙完了，聊两句。",
    };
    let seq = push_message(&mut state, text_override.unwrap_or(text))?;
    let source = &mut state.messages.last_mut().expect("source").message;
    source.at_bot = true;
    source.reference_idx = Some("synthetic-reference".into());
    if name == "image" {
        source.images.push(ImageAttachment {
            url: "https://example.com/synthetic.png".into(),
            content_type: "image/png".into(),
        });
        source.attachment_kinds.push("image/png".into());
    }
    if name == "voice" {
        source.voices.push(VoiceInput {
            status: VoiceStatus::Available,
            transcript: Some("今天终于忙完了，聊两句。".into()),
            ..Default::default()
        });
        source.attachment_kinds.push("voice".into());
    }
    if name == "quote" {
        source.quotes.push(Quote {
            text: "周末一起看一部电影。".into(),
            author_id: Some("synthetic-person-b".into()),
            author_name: Some("示例成员乙".into()),
            ..Default::default()
        });
    }
    state.requests.insert(
        1,
        RequestRecord {
            id: 1,
            revision: 1,
            owner_id: "synthetic-person-a".into(),
            contributor_ids: vec!["synthetic-person-a".into()],
            source_seqs: vec![seq],
            status: RequestStatus::Queued,
            long_task: name == "long_task",
            ..Default::default()
        },
    );
    state.next_request = 2;
    let history = History::new(temp.path(), "synthetic-group")?;
    history.save(&state)?;
    let workspace = temp.path().join("workspace");
    social::store::private_directory(&workspace)?;
    let scope = super::ConversationTarget::Group("synthetic-group".into()).scope_tag();
    let media = MediaStore::new(temp.path(), &scope)?;
    if name == "image" {
        // Populate the exact cache key before collect/prepare; this path cannot
        // download anything. All image bytes are a public-domain synthetic pixel.
        let image = format!("data:image/png;base64,{PNG}");
        assert_eq!(
            STANDARD.decode(PNG)?.get(..8),
            Some(&b"\x89PNG\r\n\x1a\n"[..])
        );
        media.stage_bound_inputs(
            &workspace,
            &[image],
            &["remote:https://example.com/synthetic.png".into()],
        )?;
    }
    let images = social::image_inputs::collect(&state, 1, &config)?;
    let (data, mut bindings, keys) =
        social::image_inputs::prepare(&images, &media, &workspace).await?;
    social::image_inputs::add_provenance(&mut bindings, &state)?;
    let mut suffix = String::new();
    social::memory_context::append(&mut suffix, &config, &history, false, &state, 1);
    ensure!(
        !suffix.contains(social::memory_context::UNAVAILABLE),
        "synthetic_memory_unavailable"
    );
    prompt_append::sticker_policy(&mut suffix, &config);
    if config.stickers.enabled {
        let bound = social::sticker_agent::bind(&data, &bindings, &state);
        let known = social::sticker_agent::known_inputs(&config, &scope, &bound)?;
        prompt_append::sticker_inputs(&mut suffix, &known)?;
    }
    prompt_append::visual_bindings(&mut suffix, &bindings)?;
    let mut files = media.stage_bound_inputs(&workspace, &data, &keys)?;
    for file in &mut files {
        // Time elapsed during a local test is irrelevant to the request size.
        file["expires_in_seconds"] = json!(86400);
        // The cache nonce is random but not a model-visible semantic input.
        // Preserve its length and the original path/index shape for byte counts.
        let path = file["path"]
            .as_str()
            .context("synthetic_image_path_missing")?;
        let (prefix, nonce) = path
            .rsplit_once('-')
            .context("synthetic_image_nonce_missing")?;
        let nonce = nonce
            .strip_suffix(".png")
            .context("synthetic_png_suffix_missing")?;
        file["path"] = json!(format!("{prefix}-{}.png", "0".repeat(nonce.len())));
    }
    prompt_append::staged_files(&mut suffix, &files)?;
    let (visual_data, animation_bindings) = social::stickers::visual_preview(&data)?;
    ensure!(
        animation_bindings.is_empty(),
        "synthetic_png_must_not_be_animated"
    );
    // Worker prepares this again after suffix construction, reserving its estimate.
    let (prefix, _) = codex_prompt_with_reserve(
        &state,
        1,
        &config,
        Some(&history),
        input_budget::estimate(&suffix),
    )?;
    let (prefix, _) = fixed_snapshot(prefix)?;
    let request = execution_request(&state, format!("{prefix}{suffix}"), &config)?;
    let prompt = request.prompt;
    let mut tools = prompt_append::tool_names(&config, false);
    let native_execution = tools.iter().any(|t| t == "workspace_exec");
    if native_execution {
        social_tool_policy::remove_native_wrappers(&mut tools, false);
    }
    let thread_fields = serde_json::to_value(ThreadStartParams {
        dynamic_tools: Some(social_tool_policy::definitions(
            &tools,
            social::tool_catalog::catalog_for(&config),
        )),
        ..Default::default()
    })?;
    let schema = social::reply::bubble_schema(&social::interaction::reply_config(
        &config,
        config.interactions.enabled,
    ));
    let mut input = vec![TurnInputItem::Text {
        text: prompt.clone(),
    }];
    input.extend(
        visual_data
            .iter()
            .cloned()
            .map(|url| TurnInputItem::Image { url }),
    );
    let turn_fields = serde_json::to_value(TurnStartParams {
        environments: None,
        thread_id: "synthetic-thread".into(),
        input,
        approval_policy: None,
        approvals_reviewer: None,
        sandbox_policy: None,
        permissions: None,
        runtime_workspace_roots: None,
        model: request.model,
        effort: Some(request.reasoning_effort.as_str().into()),
        service_tier: None,
        collaboration_mode: None,
        output_schema: Some(schema),
    })?;
    ensure!(
        turn_fields["input"][0]["text"] == prompt,
        "baseline_wire_prompt_mismatch"
    );
    let dynamic_tools = serde_json::to_string(&thread_fields["dynamicTools"])?;
    let output_schema = serde_json::to_string(&turn_fields["outputSchema"])?;
    let exact_text = format!("{prompt}{dynamic_tools}{output_schema}");
    let features = social::prompt_features::detect(&state, 1, &config)?;
    let report = json!({
        "scenario":name,
        "conditional":conditional,
        "documents_bound":config.documents_bound,
        "features":{"documents":features.documents,"images":features.images,"voice":features.voice,"quotes":features.quotes,"mentions":features.mentions,"native_faces":features.native_faces},
        "prompt":Measure::of(&prompt),
        "dynamic_tools_wire":Measure::of(&dynamic_tools),
        "output_schema":Measure::of(&output_schema),
        "application_text_total":Measure::of(&exact_text),
        "wire_tool_names":tools,
        "images":{"count":visual_data.len(),"pixel_tokens":"not measured","data_url_wire_bytes":visual_data.iter().map(String::len).sum::<usize>()},
        "fixture":{"same_six_scenario_inputs_as_legacy":text_override.is_none() && !documents_bound,"mode":"mode-3","synthetic":true,"native_execution":native_execution,"native_browser":false,"stickers_enabled":config.stickers.enabled,"long_task":name=="long_task","clock_normalization":{"context_snapshot_at":SNAPSHOT_TIME,"staged_image_expires_in_seconds":86400,"staged_image_nonce":"same-length zeroes"}},
    });
    Ok(Sample {
        name,
        prompt,
        thread_fields,
        turn_fields,
        report,
    })
}

const STAGE1_DOC_REQUEST: &str =
    "请创建一个在线文档，整理虚构项目的计划和检查清单，并返回文档链接。";
const STAGE1_REPLAY_SCOPE: &str = "Synthetic three-response replay, not provider usage. The real application prompt, dynamicTools and outputSchema are rendered offline. Two fixed assistant tool calls and fixed tool results precede a fixed final answer. Later requests retain earlier input/output text; a changed application snapshot is appended in full as a synthetic steer, while an unchanged snapshot means a tool continuation without a new application steer. Dynamic tools remain immutable throughout this replay. No provider framing, caching, compaction, hidden native instructions, image tokens or model execution is simulated.";

struct Stage1Replay {
    report: Value,
    requests: Value,
}

fn stage1_output(name: &str, index: usize) -> String {
    if index < 2 {
        return json!({"type":"synthetic_assistant_tool_call","tool":"message_lookup","arguments":{"message_ref":format!("synthetic-message-{}",index+1)}}).to_string();
    }
    let text = match name {
        "image" => "这是离线样本中的一张合成图片。",
        "voice" => "终于忙完了，休息一下吧。",
        "quote" => "一起看电影是个不错的周末安排。",
        "long_task" => "合成成果：明确接口与输入约束，返回结构化错误，并为正常和失败路径编写测试。",
        "documents" => {
            "合成文档结果：已整理计划与检查清单。此文本仅用于离线计量，不代表真实创建或投递。"
        }
        _ => "忙完就放松一下，今天最有意思的事是什么？",
    };
    json!({"outcome":"answer","bubbles":[text],"images":[],"files":[],"image_request":null,"quote":null,"mentions":[],"sticker":null}).to_string()
}

fn stage1_tool_result(index: usize) -> String {
    json!({"type":"synthetic_tool_result","tool":"message_lookup","ok":true,"message_ref":format!("synthetic-message-{}",index+1),"text":"固定的合成原文；仅供离线输入量比较，不代表真实工具调用。"}).to_string()
}

fn stage1_replay(name: &str, frames: [&Sample; 3]) -> Result<Stage1Replay> {
    let dynamic_tools = serde_json::to_string(&frames[0].thread_fields["dynamicTools"])?;
    let output_schema = serde_json::to_string(&frames[0].turn_fields["outputSchema"])?;
    let mut retained = String::new();
    let mut rows = Vec::new();
    let mut requests = Vec::new();
    let mut whole_input = 0;
    let mut whole_output = 0;
    for (index, sample) in frames.iter().enumerate() {
        ensure!(
            sample.thread_fields["dynamicTools"] == frames[0].thread_fields["dynamicTools"],
            "stage1_replay_dynamic_tools_changed"
        );
        ensure!(
            sample.turn_fields["outputSchema"] == frames[0].turn_fields["outputSchema"],
            "stage1_replay_output_schema_changed"
        );
        let snapshot_changed = index == 0 || sample.prompt != frames[index - 1].prompt;
        if snapshot_changed {
            retained.push_str(&sample.prompt);
        }
        let application_input = format!("{retained}{dynamic_tools}{output_schema}");
        let input_measure = Measure::of(&application_input);
        let output = stage1_output(name, index);
        let output_measure = Measure::of(&output);
        whole_input += input_measure.estimated_text_tokens;
        whole_output += output_measure.estimated_text_tokens;
        let tool_result = (index < 2).then(|| stage1_tool_result(index));
        rows.push(json!({
            "response_index":index+1,
            "input_application_text":input_measure,
            "synthetic_assistant_output":output_measure,
            "synthetic_tool_result_for_next_response":tool_result.as_deref().map(Measure::of),
            "new_application_snapshot":snapshot_changed,
            "input_event":if index==0 {"initial application snapshot"} else if snapshot_changed {"synthetic steer appends the full changed application snapshot"} else {"synthetic tool continuation; no new application steer"},
        }));
        requests.push(json!({
            "response_index":index+1,
            "application_input_text":application_input,
            "synthetic_assistant_output_text":output,
            "synthetic_tool_result_for_next_response_text":tool_result,
        }));
        retained.push_str(&output);
        if let Some(tool_result) = tool_result {
            retained.push_str(&tool_result);
        }
    }
    Ok(Stage1Replay {
        report: json!({
            "scope":STAGE1_REPLAY_SCOPE,
            "response_count":3,
            "first_request_application_text":rows[0]["input_application_text"],
            "responses":rows,
            "whole_turn":{"input_application_text_estimated_tokens":whole_input,"synthetic_assistant_output_estimated_tokens":whole_output,"meaning":"Sum of three independently estimated requests/outputs; not context-window size, provider usage or billed tokens."},
        }),
        requests: json!(requests),
    })
}

fn stage1_comparison(name: &str, before: &Stage1Replay, after: &Stage1Replay) -> Value {
    let first_before = before.report["first_request_application_text"]["estimated_text_tokens"]
        .as_i64()
        .expect("first estimate");
    let first_after = after.report["first_request_application_text"]["estimated_text_tokens"]
        .as_i64()
        .expect("first estimate");
    let whole_before = before.report["whole_turn"]["input_application_text_estimated_tokens"]
        .as_i64()
        .expect("whole estimate");
    let whole_after = after.report["whole_turn"]["input_application_text_estimated_tokens"]
        .as_i64()
        .expect("whole estimate");
    json!({
        "scenario":name,
        "before":before.report,
        "after":after.report,
        "delta_after_minus_before":{"first_request_estimated_tokens":first_after-first_before,"whole_turn_input_estimated_tokens":whole_after-whole_before},
        "reduction_percent":{"first_request":100.0*(first_before-first_after) as f64/first_before as f64,"whole_turn_input":100.0*(whole_before-whole_after) as f64/whole_before as f64},
    })
}

#[tokio::test]
async fn stage1_comparison_preserves_six_fixtures_and_measures_each_request() -> Result<()> {
    for name in SCENARIOS {
        let legacy = sample(name).await?;
        let before = stage1_sample(name, false, false, None).await?;
        assert_eq!(before.prompt, legacy.prompt, "fixture changed: {name}");
        assert_eq!(
            before.thread_fields, legacy.thread_fields,
            "tools changed: {name}"
        );
        assert_eq!(
            before.turn_fields, legacy.turn_fields,
            "turn changed: {name}"
        );
        let after = stage1_sample(name, true, false, None).await?;
        assert_eq!(
            before.turn_fields["outputSchema"],
            after.turn_fields["outputSchema"]
        );
        assert_eq!(
            before.turn_fields["input"].as_array().unwrap().len(),
            after.turn_fields["input"].as_array().unwrap().len()
        );
        assert_eq!(
            before.turn_fields["input"].as_array().unwrap().get(1),
            after.turn_fields["input"].as_array().unwrap().get(1)
        );
        assert!(
            after.report["application_text_total"]["estimated_text_tokens"].as_u64()
                < before.report["application_text_total"]["estimated_text_tokens"].as_u64(),
            "conditional sample did not shrink: {name}"
        );
        let before_replay = stage1_replay(name, [&before, &before, &before])?;
        let after_replay = stage1_replay(name, [&after, &after, &after])?;
        for replay in [&before_replay, &after_replay] {
            let responses = replay.report["responses"].as_array().unwrap();
            let sum: u64 = responses
                .iter()
                .map(|row| {
                    row["input_application_text"]["estimated_text_tokens"]
                        .as_u64()
                        .unwrap()
                })
                .sum();
            assert_eq!(
                replay.report["whole_turn"]["input_application_text_estimated_tokens"],
                sum
            );
            for request in replay.requests.as_array().unwrap() {
                let index = request["response_index"].as_u64().unwrap() as usize - 1;
                let input = request["application_input_text"].as_str().unwrap();
                assert_eq!(
                    responses[index]["input_application_text"]["estimated_text_tokens"],
                    input_budget::estimate(input)
                );
            }
            assert_eq!(responses[1]["new_application_snapshot"], false);
            assert_eq!(responses[2]["new_application_snapshot"], false);
        }
        for index in 0..3 {
            assert_eq!(
                before_replay.requests[index]["synthetic_assistant_output_text"],
                after_replay.requests[index]["synthetic_assistant_output_text"]
            );
            assert_eq!(
                before_replay.requests[index]["synthetic_tool_result_for_next_response_text"],
                after_replay.requests[index]["synthetic_tool_result_for_next_response_text"]
            );
        }
        assert_eq!(
            after_replay.report["first_request_application_text"],
            after.report["application_text_total"]
        );
    }
    Ok(())
}

#[tokio::test]
async fn stage1_bound_documents_keep_tools_stable_across_relevance_changes() -> Result<()> {
    let unbound = stage1_sample("text", true, false, None).await?;
    let ordinary = stage1_sample("text", true, true, None).await?;
    let document = stage1_sample("text", true, true, Some(STAGE1_DOC_REQUEST)).await?;
    let repeated = stage1_sample("text", true, true, Some(STAGE1_DOC_REQUEST)).await?;
    let has_documents = |sample: &Sample| {
        sample.report["wire_tool_names"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "group_documents")
    };
    assert!(!has_documents(&unbound));
    assert!(has_documents(&ordinary));
    assert!(has_documents(&document));
    assert_eq!(ordinary.thread_fields, document.thread_fields);
    assert_eq!(document.thread_fields, repeated.thread_fields);
    assert_eq!(ordinary.report["features"]["documents"], false);
    assert_eq!(document.report["features"]["documents"], true);
    assert!(document.prompt.len() > ordinary.prompt.len());
    assert_eq!(document.prompt, repeated.prompt);
    let replay = stage1_replay("documents", [&ordinary, &document, &repeated])?;
    assert_eq!(
        replay.report["responses"][1]["new_application_snapshot"],
        true
    );
    assert_eq!(
        replay.report["responses"][2]["new_application_snapshot"],
        false
    );
    Ok(())
}

fn stage1_markdown(report: &Value) -> String {
    let mut text = String::from(
        "# Stage 1 离线输入对照\n\n六个基线样本保持相同。before 关闭 conditional；after 开启。下表是应用 prompt + 实际 dynamicTools + outputSchema 的文本估算，**不是提供商 token、计费量或缓存命中率**。\n\n每个样本采用相同的三次 response 合成回放：两次固定工具调用/结果，随后固定最终回复。原始应用输入与前轮合成文本保留到后轮；没有新增应用 steer 时不人为重发 prompt。整轮数值为三次输入估算之和，不是上下文窗口大小。所有输出也是固定的合成数据，未调用模型。\n\n| 样本 | 首次 before | 首次 after | 首次减少 | 整轮 before | 整轮 after |\n| --- | ---: | ---: | ---: | ---: | ---: |\n",
    );
    for row in report["samples"].as_array().into_iter().flatten() {
        text.push_str(&format!(
            "| {} | {} | {} | {:.1}% | {} | {} |\n",
            row["scenario"].as_str().unwrap_or(""),
            row["before"]["first_request_application_text"]["estimated_text_tokens"],
            row["after"]["first_request_application_text"]["estimated_text_tokens"],
            row["reduction_percent"]["first_request"]
                .as_f64()
                .unwrap_or_default(),
            row["before"]["whole_turn"]["input_application_text_estimated_tokens"],
            row["after"]["whole_turn"]["input_application_text_estimated_tokens"],
        ));
    }
    text.push_str("\n| 样本 | response | before 输入 | after 输入 | 固定输出 |\n| --- | ---: | ---: | ---: | ---: |\n");
    for row in report["samples"].as_array().into_iter().flatten() {
        for index in 0..3 {
            text.push_str(&format!("| {} | {} | {} | {} | {} |\n",
                row["scenario"].as_str().unwrap_or(""), index+1,
                row["before"]["responses"][index]["input_application_text"]["estimated_text_tokens"],
                row["after"]["responses"][index]["input_application_text"]["estimated_text_tokens"],
                row["after"]["responses"][index]["synthetic_assistant_output"]["estimated_text_tokens"],
            ));
        }
    }
    let docs = &report["documents_extension"];
    text.push_str(&format!("\n文档扩展单列，不纳入上述六组：未绑定群不声明 group_documents；已绑定群在普通/文档请求间保留相同简短工具声明，只随请求相关性追加详细文档说明。扩展回放为普通请求 → 文档请求（合成 steer 完整追加新应用输入）→ 相同文档规则的工具续轮。首次估算 before/after：{}/{}；三次整轮估算 before/after：{}/{}。\n",
        docs["comparison"]["before"]["first_request_application_text"]["estimated_text_tokens"],
        docs["comparison"]["after"]["first_request_application_text"]["estimated_text_tokens"],
        docs["comparison"]["before"]["whole_turn"]["input_application_text_estimated_tokens"],
        docs["comparison"]["after"]["whole_turn"]["input_application_text_estimated_tokens"],
    ));
    text.push_str("\n估算公式为 ceil(ASCII 字节数/4) + 非 ASCII 字符数，按每次完整拼接文本重算。图片只记录数量及传输字节，不估算视觉 token；协议 JSON 转义/base64 不重复计入文本估算。Codex 内置指令、原生工具/MCP/Skills、提供商封装、隐藏重试、真实后续轮数、缓存与压缩行为均不在本对照范围。不能据此宣称线上成本、延迟、质量或 429 已改善。\n\n完整 prompt、协议字段与合成回放文本在同目录保存；measurements.json 给出逐样本与逐 response 数值。\n");
    text
}

fn stage1_write_sample(directory: &Path, prefix: &str, sample: &Sample) -> Result<()> {
    write_new(
        directory,
        &format!("{prefix}.prompt.txt"),
        sample.prompt.as_bytes(),
    )?;
    write_new(
        directory,
        &format!("{prefix}.thread-fields.json"),
        &serde_json::to_vec_pretty(&sample.thread_fields)?,
    )?;
    write_new(
        directory,
        &format!("{prefix}.turn-fields.json"),
        &serde_json::to_vec_pretty(&sample.turn_fields)?,
    )
}

fn stage1_output_directory() -> Result<std::path::PathBuf> {
    let path = std::path::PathBuf::from(
        std::env::var_os("CLAWMINGLE_STAGE1_OUTPUT").context("set_CLAWMINGLE_STAGE1_OUTPUT")?,
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize()?;
    ensure!(
        path.is_absolute() && path.starts_with(root.join(".local")),
        "stage1_output_must_be_under_this_worktree_local"
    );
    let relative = path.strip_prefix(&root)?;
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_))),
        "stage1_output_not_normalized"
    );
    let mut parent = root.clone();
    for part in relative.components() {
        parent.push(part);
        match fs::symlink_metadata(&parent) {
            Ok(metadata) => ensure!(!metadata.file_type().is_symlink(), "stage1_output_symlink"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    ensure!(!path.exists(), "stage1_output_must_be_new");
    let ignored = std::process::Command::new("git")
        .args(["check-ignore", "--quiet", "--"])
        .arg(&path)
        .current_dir(&root)
        .status()?;
    ensure!(ignored.success(), "stage1_output_not_ignored");
    social::store::private_directory(&path)?;
    ensure!(
        path.canonicalize()?
            .starts_with(root.join(".local").canonicalize()?),
        "stage1_output_escaped_local"
    );
    Ok(path)
}

#[tokio::test]
#[ignore = "offline stage1 export; requires CLAWMINGLE_STAGE1_OUTPUT pointing to a fresh ignored .local directory"]
async fn export_stage1_prompt_comparison() -> Result<()> {
    let path = stage1_output_directory()?;
    let mut reports = Vec::new();
    for name in SCENARIOS {
        let before = stage1_sample(name, false, false, None).await?;
        let after = stage1_sample(name, true, false, None).await?;
        let before_replay = stage1_replay(name, [&before, &before, &before])?;
        let after_replay = stage1_replay(name, [&after, &after, &after])?;
        for (variant, sample, replay) in [
            ("before", &before, &before_replay),
            ("after", &after, &after_replay),
        ] {
            stage1_write_sample(&path, &format!("{name}.{variant}"), sample)?;
            write_new(
                &path,
                &format!("{name}.{variant}.synthetic-replay.json"),
                &serde_json::to_vec_pretty(&replay.requests)?,
            )?;
        }
        let mut comparison = stage1_comparison(name, &before_replay, &after_replay);
        comparison["rendered_samples"] = json!({"before":before.report,"after":after.report});
        reports.push(comparison);
    }
    let unbound = stage1_sample("text", true, false, None).await?;
    let before_plain = stage1_sample("text", false, true, None).await?;
    let before_document = stage1_sample("text", false, true, Some(STAGE1_DOC_REQUEST)).await?;
    let after_plain = stage1_sample("text", true, true, None).await?;
    let after_document = stage1_sample("text", true, true, Some(STAGE1_DOC_REQUEST)).await?;
    let before_replay = stage1_replay(
        "documents",
        [&before_plain, &before_document, &before_document],
    )?;
    let after_replay = stage1_replay(
        "documents",
        [&after_plain, &after_document, &after_document],
    )?;
    for (name, sample) in [
        ("documents.unbound.after", &unbound),
        ("documents.bound-nondoc.before", &before_plain),
        ("documents.bound-doc.before", &before_document),
        ("documents.bound-nondoc.after", &after_plain),
        ("documents.bound-doc.after", &after_document),
    ] {
        stage1_write_sample(&path, name, sample)?;
    }
    for (variant, replay) in [("before", &before_replay), ("after", &after_replay)] {
        write_new(
            &path,
            &format!("documents.{variant}.synthetic-replay.json"),
            &serde_json::to_vec_pretty(&replay.requests)?,
        )?;
    }
    let report = json!({
        "format_version":1,
        "scope":STAGE1_REPLAY_SCOPE,
        "baseline_scenarios_unchanged":SCENARIOS,
        "token_estimator":"input_budget::estimate: ceil(ASCII bytes/4)+non-ASCII scalar count; recomputed from full text per request.",
        "samples":reports,
        "documents_extension":{
            "comparison":stage1_comparison("bound_documents_transition", &before_replay, &after_replay),
            "unbound_after":unbound.report,
            "bound_nondoc_before":before_plain.report,
            "bound_doc_before":before_document.report,
            "bound_nondoc_after":after_plain.report,
            "bound_doc_after":after_document.report,
        },
    });
    write_new(
        &path,
        "measurements.json",
        &serde_json::to_vec_pretty(&report)?,
    )?;
    write_new(&path, "comparison.md", stage1_markdown(&report).as_bytes())?;
    println!(
        "Exported six stage1 before/after samples plus the separate document transition; all usage figures are synthetic offline estimates."
    );
    Ok(())
}
