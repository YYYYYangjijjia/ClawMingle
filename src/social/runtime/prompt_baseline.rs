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
        "fixture":{"mode":"mode-3","persona":"built-in default IDENTITY and SOUL in memory; no deployed persona files loaded","group_profile":"synthetic four-field profile","memory":"empty synthetic scoped store and synthetic member mapping","enabled_skills":[],"native_execution":native_execution,"native_browser":false,"stickers_enabled":config.stickers.enabled,"long_task":name=="long_task","clock_normalization":{"context_snapshot_at":SNAPSHOT_TIME,"staged_image_expires_in_seconds":86400}},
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
