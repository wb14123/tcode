use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use llm_rs::conversation::{BroadcastMessage, ConversationState, Message, MessageEndStatus};
use llm_rs::llm::{ChatOptions, LLMMessage};
use llm_rs::media::{ContentPart, MediaData};

use super::branch::{
    DisplayCut, branch_dir_check, build_branch_content, collect_media_refs_from_display,
    collect_media_refs_from_state, collect_subagent_ids, collect_tool_call_ids,
    commit_branch_staging, copy_dir_recursive, shell_quote, truncate_display_at_msg_id,
    truncate_state_at_user, validate_branch,
};
use super::test_support::TestDir;

// ---------------------------------------------------------------------------
// Fixture builders
// ---------------------------------------------------------------------------

/// Build a `BroadcastMessage` with the given id via serde deserialization:
/// `UniqueId` has no public constructor by design (reading persisted events is
/// the sanctioned way to obtain one), so the id is round-tripped through JSON.
fn envelope(id: i64, msg: Message) -> BroadcastMessage {
    serde_json::from_value(serde_json::json!({ "id": id, "msg": msg }))
        .expect("envelope with id deserializes")
}

fn user_envelope(id: i64, content: &str, media: &[&str]) -> BroadcastMessage {
    envelope(
        id,
        Message::UserMessage {
            created_at: 1,
            content: Arc::new(content.to_string()),
            media_filenames: media.iter().map(|s| s.to_string()).collect(),
        },
    )
}

fn assistant_start_envelope(id: i64) -> BroadcastMessage {
    envelope(id, Message::AssistantMessageStart { created_at: 1 })
}

/// Write `envelopes` followed by `extra_lines` (raw, one per element) as a
/// fixture `display.jsonl` in `dir`. Returns the file path.
fn write_display(dir: &Path, envelopes: &[BroadcastMessage], extra_lines: &[&str]) -> PathBuf {
    let path = dir.join("display.jsonl");
    let mut content = String::new();
    for env in envelopes {
        content.push_str(&serde_json::to_string(env).expect("envelope serializes to JSON"));
        content.push('\n');
    }
    for line in extra_lines {
        content.push_str(line);
        content.push('\n');
    }
    std::fs::write(&path, content).expect("failed to write fixture display.jsonl");
    path
}

fn read_lines(path: &Path) -> Result<Vec<String>> {
    let content = std::fs::read_to_string(path)?;
    Ok(content.lines().map(str::to_string).collect())
}

fn make_state(llm_msgs: Vec<LLMMessage>) -> ConversationState {
    ConversationState {
        id: "conv-1".to_string(),
        model: "test-model".to_string(),
        llm_msgs,
        chat_options: ChatOptions::default(),
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cache_creation_tokens: 0,
        total_cache_read_tokens: 0,
        aggregate_input_tokens: 0,
        aggregate_output_tokens: 0,
        aggregate_cache_creation_tokens: 0,
        aggregate_cache_read_tokens: 0,
        single_turn: false,
        subagent_depth: 0,
        web_fetch_budget_id: None,
    }
}

fn user_msg(text: &str, media: &[&str]) -> LLMMessage {
    let mut parts = vec![ContentPart::Text(text.to_string())];
    for rel in media {
        parts.push(ContentPart::Media(MediaData::new(
            rel.to_string(),
            "image/png".to_string(),
        )));
    }
    LLMMessage::User(parts)
}

fn assistant_msg(content: &str) -> LLMMessage {
    LLMMessage::Assistant {
        content: content.to_string(),
        tool_calls: vec![],
        raw: None,
    }
}

fn make_cut(
    ordinal: usize,
    content: &str,
    media: &[&str],
    retained_ids: Vec<i64>,
    target_id: i64,
) -> DisplayCut {
    DisplayCut {
        retained_lines: vec![],
        retained_envelopes: vec![],
        retained_ids,
        target_ordinal: ordinal,
        target: Message::UserMessage {
            created_at: 1,
            content: Arc::new(content.to_string()),
            media_filenames: media.iter().map(|s| s.to_string()).collect(),
        },
        target_id,
    }
}

// ---------------------------------------------------------------------------
// truncate_state_at_user
// ---------------------------------------------------------------------------

fn state_with_three_users() -> ConversationState {
    make_state(vec![
        LLMMessage::System("system".to_string()),
        user_msg("one", &[]),
        assistant_msg("a1"),
        user_msg("two", &[]),
        user_msg("three", &[]),
    ])
}

#[test]
fn truncate_state_keeps_prefix_before_middle_ordinal() -> Result<()> {
    let state = state_with_three_users();
    let truncated = truncate_state_at_user(state, 2)?;
    assert_eq!(truncated.llm_msgs.len(), 3);
    assert!(matches!(truncated.llm_msgs[0], LLMMessage::System(_)));
    match &truncated.llm_msgs[1] {
        LLMMessage::User(parts) => {
            assert_eq!(parts[0].as_text(), Some("one"));
        }
        other => panic!("expected User, got {other:?}"),
    }
    Ok(())
}

#[test]
fn truncate_state_ordinal_one_keeps_only_system() -> Result<()> {
    let state = state_with_three_users();
    let truncated = truncate_state_at_user(state, 1)?;
    assert_eq!(truncated.llm_msgs.len(), 1);
    assert!(matches!(truncated.llm_msgs[0], LLMMessage::System(_)));
    Ok(())
}

#[test]
fn truncate_state_ordinal_zero_errors() {
    let state = state_with_three_users();
    let err = truncate_state_at_user(state, 0).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ordinal 0"), "unexpected error: {msg}");
    assert!(msg.contains("user message"), "unexpected error: {msg}");
}

#[test]
fn truncate_state_ordinal_beyond_count_errors() {
    let state = state_with_three_users();
    let err = truncate_state_at_user(state, 4).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ordinal 4"), "unexpected error: {msg}");
    assert!(
        msg.contains("3"),
        "expected the user count in the error: {msg}"
    );
}

// ---------------------------------------------------------------------------
// truncate_display_at_msg_id
// ---------------------------------------------------------------------------

#[test]
fn truncate_display_happy_path() -> Result<()> {
    let dir = TestDir::new("branch");
    let e1 = user_envelope(1, "hello", &[]);
    let e2 = assistant_start_envelope(2);
    let e3 = user_envelope(3, "second", &[]);
    let l1 = serde_json::to_string(&e1).expect("serialize");
    let l2 = serde_json::to_string(&e2).expect("serialize");
    let path = write_display(&dir, &[e1, e2, e3], &[]);
    let lines = read_lines(&path)?;

    let cut = truncate_display_at_msg_id(&lines, 3)?;
    assert_eq!(cut.target_ordinal, 2);
    assert_eq!(cut.retained_lines, vec![l1, l2]);
    assert_eq!(cut.retained_ids, vec![1, 2]);
    assert_eq!(cut.target_id, 3);
    match &cut.target {
        Message::UserMessage { content, .. } => {
            assert_eq!(content.as_str(), "second");
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }
    Ok(())
}

#[test]
fn truncate_display_target_not_found_errors() -> Result<()> {
    let dir = TestDir::new("branch");
    let path = write_display(&dir, &[user_envelope(1, "hello", &[])], &[]);
    let lines = read_lines(&path)?;
    let err = truncate_display_at_msg_id(&lines, 99).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("99"), "unexpected error: {msg}");
    assert!(msg.contains("not found"), "unexpected error: {msg}");
    Ok(())
}

#[test]
fn truncate_display_legacy_line_errors_with_old_format() -> Result<()> {
    let dir = TestDir::new("branch");
    let legacy = r#"{"UserMessage": {"msg_id": 3, "content": "hi", "created_at": 1}}"#;
    let path = write_display(&dir, &[], &[legacy]);
    let lines = read_lines(&path)?;
    let err = truncate_display_at_msg_id(&lines, 3).unwrap_err();
    assert!(
        err.to_string().contains("old format"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn truncate_display_mixed_new_then_legacy_errors() -> Result<()> {
    let dir = TestDir::new("branch");
    let legacy = r#"{"UserMessage": {"msg_id": 2, "content": "legacy", "created_at": 1}}"#;
    let target_line = serde_json::to_string(&user_envelope(3, "third", &[])).expect("serialize");
    let path = write_display(
        &dir,
        &[user_envelope(1, "hello", &[])],
        &[legacy, &target_line],
    );
    let lines = read_lines(&path)?;
    let err = truncate_display_at_msg_id(&lines, 3).unwrap_err();
    assert!(
        err.to_string().contains("old format"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn truncate_display_skips_trailing_partial_line() -> Result<()> {
    let dir = TestDir::new("branch");
    let e1 = user_envelope(1, "hello", &[]);
    let e3 = user_envelope(3, "third", &[]);
    let l1 = serde_json::to_string(&e1).expect("serialize");
    let partial = r#"{"id": 9, "msg": {"Assis"#;
    let target_line = serde_json::to_string(&e3).expect("serialize");
    let path = write_display(&dir, &[e1], &[partial, &target_line]);
    let lines = read_lines(&path)?;

    let cut = truncate_display_at_msg_id(&lines, 3)?;
    assert_eq!(cut.target_ordinal, 2);
    assert_eq!(cut.retained_lines, vec![l1, partial.to_string()]);
    assert_eq!(cut.retained_ids, vec![1]);
    assert_eq!(cut.retained_envelopes.len(), 1);
    Ok(())
}

#[test]
fn truncate_display_empty_prefix_when_target_is_first_line() -> Result<()> {
    let dir = TestDir::new("branch");
    let path = write_display(&dir, &[user_envelope(1, "first", &[])], &[]);
    let lines = read_lines(&path)?;

    let cut = truncate_display_at_msg_id(&lines, 1)?;
    assert_eq!(cut.target_ordinal, 1);
    assert!(cut.retained_lines.is_empty());
    assert!(cut.retained_envelopes.is_empty());
    assert!(cut.retained_ids.is_empty());
    Ok(())
}

#[test]
fn truncate_display_skips_lines_without_any_id() -> Result<()> {
    let dir = TestDir::new("branch");
    let target_line = serde_json::to_string(&user_envelope(2, "second", &[])).expect("serialize");
    let path = write_display(&dir, &[], &[r#"{"foo": {"bar": 1}}"#, &target_line]);
    let lines = read_lines(&path)?;

    let cut = truncate_display_at_msg_id(&lines, 2)?;
    assert_eq!(cut.target_ordinal, 1);
    assert!(cut.retained_ids.is_empty());
    assert_eq!(cut.retained_lines.len(), 1);
    Ok(())
}

// ---------------------------------------------------------------------------
// validate_branch
// ---------------------------------------------------------------------------

#[test]
fn validate_branch_passes_on_consistent_fixture() -> Result<()> {
    let state = make_state(vec![
        LLMMessage::System("system".to_string()),
        user_msg("hello", &["a.png"]),
    ]);
    let cut = make_cut(1, "hello", &["a.png"], vec![], 1);
    validate_branch(
        &state,
        &cut,
        Path::new("state.json"),
        Path::new("display.jsonl"),
    )?;
    Ok(())
}

#[test]
fn validate_branch_fires_on_content_mismatch() {
    let state = make_state(vec![
        LLMMessage::System("system".to_string()),
        user_msg("world", &[]),
    ]);
    let cut = make_cut(1, "hello", &[], vec![], 1);
    let err = validate_branch(
        &state,
        &cut,
        Path::new("state.json"),
        Path::new("display.jsonl"),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("content"),
        "unexpected error: {err}"
    );
}

#[test]
fn validate_branch_fires_on_media_filenames_mismatch() {
    let state = make_state(vec![
        LLMMessage::System("system".to_string()),
        user_msg("hello", &["a.png"]),
    ]);
    let cut = make_cut(1, "hello", &[], vec![], 1);
    let err = validate_branch(
        &state,
        &cut,
        Path::new("state.json"),
        Path::new("display.jsonl"),
    )
    .unwrap_err();
    assert!(err.to_string().contains("media"), "unexpected error: {err}");
}

#[test]
fn validate_branch_fires_on_ordinal_out_of_range() {
    let state = make_state(vec![
        LLMMessage::System("system".to_string()),
        user_msg("hello", &[]),
    ]);
    let cut = make_cut(2, "hello", &[], vec![], 1);
    let err = validate_branch(
        &state,
        &cut,
        Path::new("state.json"),
        Path::new("display.jsonl"),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("out of range"),
        "unexpected error: {err}"
    );
}

// ---------------------------------------------------------------------------
// collect_media_refs_from_state
// ---------------------------------------------------------------------------

#[test]
fn collect_media_refs_from_state_collects_and_dedups() {
    let state = make_state(vec![
        LLMMessage::System("system".to_string()),
        user_msg("one", &["a.png"]),
        LLMMessage::User(vec![
            ContentPart::Text("two".to_string()),
            ContentPart::Media(MediaData::new("a.png".to_string(), "image/png".to_string())),
            ContentPart::Media(MediaData::new("b.png".to_string(), "image/png".to_string())),
        ]),
        LLMMessage::ToolResult {
            tool_call_id: "tc1".to_string(),
            content: vec![
                ContentPart::Media(MediaData::new("c.png".to_string(), "image/png".to_string())),
                ContentPart::Text("done".to_string()),
            ],
        },
    ]);
    let refs = collect_media_refs_from_state(&state.llm_msgs);
    assert_eq!(
        refs,
        vec![
            "a.png".to_string(),
            "b.png".to_string(),
            "c.png".to_string()
        ]
    );
}

// ---------------------------------------------------------------------------
// collect_media_refs_from_display
// ---------------------------------------------------------------------------

#[test]
fn collect_media_refs_from_display_skips_none_and_dedups() {
    let envelopes = vec![
        envelope(
            1,
            Message::AssistantMediaOutput {
                media_id: "m1".to_string(),
                end_status: MessageEndStatus::Succeeded,
                media: Some(MediaData::new("x.png".to_string(), "image/png".to_string())),
                project_path: None,
            },
        ),
        envelope(
            2,
            Message::AssistantMediaOutput {
                media_id: "m2".to_string(),
                end_status: MessageEndStatus::Failed,
                media: None,
                project_path: None,
            },
        ),
        envelope(
            3,
            Message::AssistantMediaOutput {
                media_id: "m3".to_string(),
                end_status: MessageEndStatus::Succeeded,
                media: Some(MediaData::new("x.png".to_string(), "image/png".to_string())),
                project_path: None,
            },
        ),
    ];
    let refs = collect_media_refs_from_display(&envelopes);
    assert_eq!(refs, vec!["x.png".to_string()]);
}

// ---------------------------------------------------------------------------
// collect_subagent_ids / collect_tool_call_ids
// ---------------------------------------------------------------------------

#[test]
fn collect_subagent_ids_covers_start_and_continue_and_dedups() {
    let envelopes = vec![
        envelope(
            1,
            Message::SubAgentStart {
                tool_call_id: "t1".to_string(),
                conversation_id: "sub1".to_string(),
                description: "d".to_string(),
            },
        ),
        envelope(
            2,
            Message::SubAgentContinue {
                tool_call_id: "t2".to_string(),
                conversation_id: "sub1".to_string(),
                description: "d".to_string(),
            },
        ),
        envelope(
            3,
            Message::SubAgentStart {
                tool_call_id: "t3".to_string(),
                conversation_id: "sub2".to_string(),
                description: "d".to_string(),
            },
        ),
    ];
    let ids = collect_subagent_ids(&envelopes);
    assert_eq!(ids, vec!["sub1".to_string(), "sub2".to_string()]);
}

#[test]
fn collect_tool_call_ids_covers_both_start_types_and_dedups() {
    let envelopes = vec![
        envelope(
            1,
            Message::AssistantToolCallStart {
                tool_call_index: 0,
                tool_call_id: "call1".to_string(),
                tool_name: "bash".to_string(),
                created_at: 1,
            },
        ),
        envelope(
            2,
            Message::ToolMessageStart {
                tool_call_id: "call1".to_string(),
                created_at: 1,
                tool_name: "bash".to_string(),
                tool_args: "{}".to_string(),
            },
        ),
        envelope(
            3,
            Message::AssistantToolCallStart {
                tool_call_index: 1,
                tool_call_id: "call2".to_string(),
                tool_name: "grep".to_string(),
                created_at: 1,
            },
        ),
    ];
    let ids = collect_tool_call_ids(&envelopes);
    assert_eq!(ids, vec!["call1".to_string(), "call2".to_string()]);
}

// ---------------------------------------------------------------------------
// copy_dir_recursive
// ---------------------------------------------------------------------------

#[test]
fn copy_dir_recursive_copies_tree_skips_tmp_and_symlinks() -> Result<()> {
    let dir = TestDir::new("branch");
    let src = dir.join("src");
    let dst = dir.join("dst");
    std::fs::create_dir_all(src.join("sub"))?;
    std::fs::write(src.join("a.txt"), "a")?;
    std::fs::write(src.join("sub").join("b.txt"), "b")?;
    std::fs::write(src.join("sub").join("c.tmp"), "tmp")?;
    std::fs::write(src.join("skip.tmp"), "tmp2")?;
    std::os::unix::fs::symlink("a.txt", src.join("link"))?;

    copy_dir_recursive(&src, &dst)?;

    assert!(dst.join("a.txt").is_file());
    assert!(dst.join("sub").join("b.txt").is_file());
    assert!(!dst.join("sub").join("c.tmp").exists());
    assert!(!dst.join("skip.tmp").exists());
    assert!(!dst.join("link").exists());

    let dir_mode = std::fs::metadata(&dst)?.permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    let sub_mode = std::fs::metadata(dst.join("sub"))?.permissions().mode() & 0o777;
    assert_eq!(sub_mode, 0o700);
    let file_mode = std::fs::metadata(dst.join("a.txt"))?.permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);
    let nested_mode = std::fs::metadata(dst.join("sub").join("b.txt"))?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(nested_mode, 0o600);
    Ok(())
}

#[test]
fn copy_dir_recursive_missing_src_is_ok() -> Result<()> {
    let dir = TestDir::new("branch");
    copy_dir_recursive(&dir.join("nope"), &dir.join("dst"))?;
    assert!(!dir.join("dst").exists());
    Ok(())
}

// ---------------------------------------------------------------------------
// build_branch_content (core files, media handling, path safety)
// ---------------------------------------------------------------------------

fn cut_with_envelopes(envelopes: Vec<BroadcastMessage>) -> DisplayCut {
    DisplayCut {
        retained_lines: vec![],
        retained_envelopes: envelopes,
        retained_ids: vec![],
        target_ordinal: 1,
        target: Message::UserMessage {
            created_at: 1,
            content: Arc::new("hello".to_string()),
            media_filenames: vec![],
        },
        target_id: 1,
    }
}

fn empty_source_and_staging(dir: &Path) -> (PathBuf, PathBuf) {
    let source = dir.join("source");
    let staging = dir.join("staging");
    std::fs::create_dir_all(&source).expect("create source dir");
    std::fs::create_dir_all(&staging).expect("create staging dir");
    (source, staging)
}

#[test]
fn build_branch_content_writes_core_files_even_when_empty() -> Result<()> {
    let dir = TestDir::new("branch");
    let (source, staging) = empty_source_and_staging(&dir);
    let state = make_state(vec![LLMMessage::System("system".to_string())]);
    let cut = cut_with_envelopes(vec![]);

    build_branch_content(&source, &staging, &state, &cut)?;

    // conversation-state.json parses back with the truncated msgs.
    let saved: ConversationState = serde_json::from_str(&std::fs::read_to_string(
        staging.join("conversation-state.json"),
    )?)?;
    assert_eq!(saved.llm_msgs.len(), 1);
    assert!(matches!(saved.llm_msgs[0], LLMMessage::System(_)));
    // display.jsonl always created, even with an empty retained prefix.
    assert_eq!(
        std::fs::read(staging.join("display.jsonl"))?,
        b"",
        "display.jsonl must exist and be empty"
    );
    // session-meta.json written.
    assert!(staging.join("session-meta.json").is_file());
    // A legacy source has no msg-id-epoch; none must be created in the staging
    // dir (the branch's first resume treats missing as 0 and bumps to epoch 1).
    assert!(!staging.join("msg-id-epoch").exists());
    Ok(())
}

#[test]
fn build_branch_content_skips_malicious_subagent_and_tool_call_ids() -> Result<()> {
    let dir = TestDir::new("branch");
    let (source, staging) = empty_source_and_staging(&dir);

    // A real subagent dir that must be copied, and an intermediate dir so the
    // crafted id resolves outside the source dir via `..`.
    std::fs::create_dir_all(source.join("subagent-real1"))?;
    std::fs::write(
        source
            .join("subagent-real1")
            .join("conversation-state.json"),
        "{}",
    )?;
    // A post-resume source carries its epoch file (content is opaque here).
    std::fs::write(source.join("msg-id-epoch"), "3\n")?;
    std::fs::create_dir_all(source.join("subagent-x"))?;
    std::fs::create_dir_all(source.join("tool-call-x"))?;
    std::fs::create_dir_all(dir.join("escaped"))?;
    std::fs::write(dir.join("escaped").join("marker.txt"), "trap")?;
    std::fs::write(dir.join("escaped.jsonl"), "trap")?;

    let state = make_state(vec![LLMMessage::System("system".to_string())]);
    let cut = cut_with_envelopes(vec![
        envelope(
            1,
            Message::SubAgentStart {
                tool_call_id: "t1".to_string(),
                conversation_id: "real1".to_string(),
                description: "d".to_string(),
            },
        ),
        // Resolves through source/subagent-x to dir/escaped (outside source).
        envelope(
            2,
            Message::SubAgentStart {
                tool_call_id: "t2".to_string(),
                conversation_id: "x/../../escaped".to_string(),
                description: "d".to_string(),
            },
        ),
        // Does not resolve at all.
        envelope(
            3,
            Message::SubAgentStart {
                tool_call_id: "t3".to_string(),
                conversation_id: "no-such-dir".to_string(),
                description: "d".to_string(),
            },
        ),
        envelope(
            4,
            Message::AssistantToolCallStart {
                tool_call_index: 0,
                tool_call_id: "x/../../escaped".to_string(),
                tool_name: "bash".to_string(),
                created_at: 1,
            },
        ),
    ]);

    build_branch_content(&source, &staging, &state, &cut)?;

    // Real subagent copied; nothing escaped into or out of the staging dir.
    assert!(
        staging
            .join("subagent-real1")
            .join("conversation-state.json")
            .is_file()
    );
    assert!(!staging.join("subagent-no-such-dir").exists());
    assert!(!staging.join("subagent-x").exists());
    assert!(!staging.join("escaped").exists());
    assert!(!staging.join("escaped.jsonl").exists());
    assert!(
        dir.join("escaped").join("marker.txt").is_file(),
        "source-side trap must stay untouched"
    );
    assert!(
        dir.join("escaped.jsonl").is_file(),
        "source-side trap must stay untouched"
    );
    // state, meta, display, media/, subagent-real1, msg-id-epoch
    assert_eq!(std::fs::read_dir(&staging)?.count(), 6);
    Ok(())
}

#[test]
fn build_branch_content_copies_only_real_media_files() -> Result<()> {
    let dir = TestDir::new("branch");
    let (source, staging) = empty_source_and_staging(&dir);
    std::fs::create_dir_all(source.join("media"))?;
    std::fs::write(source.join("media").join("a.png"), "img")?;
    // A file outside the media dir (traversal target) and a directory named
    // like a media file (dir-copy trap).
    std::fs::write(dir.join("b.png"), "trap")?;
    std::fs::create_dir_all(source.join("media").join("c.png"))?;

    let state = make_state(vec![
        LLMMessage::System("system".to_string()),
        LLMMessage::User(vec![
            ContentPart::Media(MediaData::new("a.png".to_string(), "image/png".to_string())),
            // Empty reference (would previously abort the whole branch).
            ContentPart::Media(MediaData::new("".to_string(), "image/png".to_string())),
            // Traversal reference.
            ContentPart::Media(MediaData::new(
                "../b.png".to_string(),
                "image/png".to_string(),
            )),
            // Directory reference.
            ContentPart::Media(MediaData::new("c.png".to_string(), "image/png".to_string())),
            // Missing reference.
            ContentPart::Media(MediaData::new(
                "missing.png".to_string(),
                "image/png".to_string(),
            )),
        ]),
    ]);
    let cut = cut_with_envelopes(vec![]);

    build_branch_content(&source, &staging, &state, &cut)?;

    assert_eq!(std::fs::read(staging.join("media").join("a.png"))?, b"img");
    let copied: Vec<_> = std::fs::read_dir(staging.join("media"))?
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(copied.len(), 1, "only the real file must be copied");
    assert!(!staging.join("media").join("b.png").exists());
    Ok(())
}

#[test]
fn build_branch_content_keeps_project_paths_and_copies_only_session_media() -> Result<()> {
    let dir = TestDir::new("branch");
    let (source, staging) = empty_source_and_staging(&dir);
    let project_file = dir.join("image (猫) #1.png");
    std::fs::write(&project_file, b"project")?;
    std::fs::create_dir(source.join("media"))?;
    std::fs::write(source.join("media/session.png"), b"session")?;
    let events = [
        user_envelope(1, "draw", &[]),
        envelope(
            2,
            Message::AssistantMediaOutput {
                media_id: "m1".to_string(),
                end_status: MessageEndStatus::Succeeded,
                media: Some(MediaData::new(
                    "session.png".to_string(),
                    "image/png".to_string(),
                )),
                project_path: None,
            },
        ),
        envelope(
            3,
            Message::AssistantMediaOutput {
                media_id: "m2".to_string(),
                end_status: MessageEndStatus::Succeeded,
                media: None,
                project_path: Some(project_file.to_str().expect("UTF-8 test path").to_string()),
            },
        ),
        user_envelope(4, "next", &[]),
    ];
    let lines = read_lines(&write_display(&source, &events, &[]))?;
    let cut = truncate_display_at_msg_id(&lines, 4)?;
    assert_eq!(cut.retained_ids, [1, 2, 3]);
    assert_eq!(
        collect_media_refs_from_display(&cut.retained_envelopes),
        ["session.png"]
    );

    let state = make_state(vec![user_msg("draw", &[])]);
    build_branch_content(&source, &staging, &state, &cut)?;

    assert_eq!(read_lines(&staging.join("display.jsonl"))?, lines[..3]);
    assert_eq!(std::fs::read_dir(staging.join("media"))?.count(), 1);
    assert_eq!(
        std::fs::read(staging.join("media/session.png"))?,
        b"session"
    );
    assert_eq!(std::fs::read(project_file)?, b"project");
    Ok(())
}

#[test]
fn build_branch_content_copies_msg_id_epoch_and_retained_prefix() -> Result<()> {
    let dir = TestDir::new("branch");
    let (source, staging) = empty_source_and_staging(&dir);
    let state = make_state(vec![LLMMessage::System("system".to_string())]);

    // A post-resume source: retained ids from an earlier epoch, a current
    // epoch file, and a display file that continues past the cut point.
    let e1 = envelope(
        (1i64 << 32) | 1,
        Message::UserMessage {
            created_at: 1,
            content: Arc::new("hello".to_string()),
            media_filenames: vec![],
        },
    );
    let e2 = envelope(
        (1i64 << 32) | 2,
        Message::AssistantMessageStart { created_at: 1 },
    );
    let l1 = serde_json::to_string(&e1).expect("serialize");
    let l2 = serde_json::to_string(&e2).expect("serialize");
    let post_cut = serde_json::to_string(&user_envelope(2, "after", &[])).expect("serialize");
    let source_display = format!("{l1}\n{l2}\n{post_cut}\n");
    std::fs::write(source.join("display.jsonl"), &source_display)?;
    std::fs::write(source.join("msg-id-epoch"), "3\n")?;

    let cut = DisplayCut {
        retained_lines: vec![l1.clone(), l2.clone()],
        retained_envelopes: vec![e1, e2],
        retained_ids: vec![(1i64 << 32) | 1, (1i64 << 32) | 2],
        target_ordinal: 1,
        target: Message::UserMessage {
            created_at: 1,
            content: Arc::new("hello".to_string()),
            media_filenames: vec![],
        },
        // The cut target is the UserMessage above (retained envelope id 1),
        // not the AssistantMessageStart that follows it.
        target_id: (1i64 << 32) | 1,
    };

    build_branch_content(&source, &staging, &state, &cut)?;

    // msg-id-epoch is copied byte-identically, so the branch's first resume
    // bumps from the source's current epoch (new ids start one epoch above
    // every retained id).
    assert_eq!(
        std::fs::read(staging.join("msg-id-epoch"))?,
        std::fs::read(source.join("msg-id-epoch"))?,
        "msg-id-epoch must be copied byte-identically"
    );
    // The retained prefix is byte-identical to the source's prefix; lines
    // after the cut point are not carried over.
    let expected_prefix = format!("{l1}\n{l2}\n");
    assert_eq!(
        std::fs::read_to_string(staging.join("display.jsonl"))?,
        expected_prefix,
        "retained display prefix must be byte-identical"
    );
    assert!(
        !expected_prefix.contains("after"),
        "post-cut lines must not leak into the branch display"
    );
    Ok(())
}

#[test]
fn build_branch_content_skips_missing_epoch_file() -> Result<()> {
    let dir = TestDir::new("branch");
    let (source, staging) = empty_source_and_staging(&dir);
    let state = make_state(vec![LLMMessage::System("system".to_string())]);
    let cut = cut_with_envelopes(vec![]);

    build_branch_content(&source, &staging, &state, &cut)?;

    assert!(
        !staging.join("msg-id-epoch").exists(),
        "no epoch file must be created for a legacy source"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// commit_branch_staging
// ---------------------------------------------------------------------------

#[test]
fn commit_skips_pre_existing_empty_target_dir() -> Result<()> {
    let dir = TestDir::new("branch");
    let base = dir.join("base");
    std::fs::create_dir_all(&base)?;
    // Linux rename would silently replace an EMPTY target dir; the pre-check
    // must treat it as a collision instead.
    std::fs::create_dir_all(base.join("bbbbbbbb"))?;

    let staging = base.join("branch-tmp-1-1");
    std::fs::create_dir_all(&staging)?;
    std::fs::write(staging.join("display.jsonl"), "")?;

    let committed = commit_branch_staging(&base, &staging, "bbbbbbbb".to_string())?;

    assert_ne!(committed, "bbbbbbbb");
    assert!(base.join(&committed).join("display.jsonl").is_file());
    assert!(
        base.join("bbbbbbbb").is_dir(),
        "pre-existing empty dir must survive"
    );
    assert!(!staging.exists());
    Ok(())
}

#[test]
fn commit_retries_on_non_empty_collision() -> Result<()> {
    let dir = TestDir::new("branch");
    let base = dir.join("base");
    std::fs::create_dir_all(&base)?;
    std::fs::create_dir_all(base.join("aaaaaaaa"))?;
    std::fs::write(base.join("aaaaaaaa").join("marker"), "x")?;

    let staging = base.join("branch-tmp-1-1");
    std::fs::create_dir_all(&staging)?;
    std::fs::write(staging.join("display.jsonl"), "")?;

    let committed = commit_branch_staging(&base, &staging, "aaaaaaaa".to_string())?;

    assert_ne!(committed, "aaaaaaaa");
    assert!(base.join(&committed).join("display.jsonl").is_file());
    assert!(
        base.join("aaaaaaaa").join("marker").is_file(),
        "existing session must be untouched"
    );
    assert!(!staging.exists());
    Ok(())
}

// ---------------------------------------------------------------------------
// shell_quote
// ---------------------------------------------------------------------------

#[test]
fn shell_quote_wraps_and_escapes_single_quotes() {
    assert_eq!(shell_quote("plain"), "'plain'");
    assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    assert_eq!(shell_quote(""), "''");
    assert_eq!(shell_quote("$x `y`"), "'$x `y`'");
}

// ---------------------------------------------------------------------------
// branch_dir_check
// ---------------------------------------------------------------------------

fn utf8_str(path: &Path) -> &str {
    path.to_str().expect("test paths are UTF-8")
}

#[test]
fn branch_dir_check_passes_when_dirs_match() -> Result<()> {
    let dir = TestDir::new("branch");
    branch_dir_check("aaaaaaaa", Some(utf8_str(dir.path())), dir.path())?;
    Ok(())
}

#[test]
fn branch_dir_check_rejects_mismatched_dir() -> Result<()> {
    let dir = TestDir::new("branch");
    let other = TestDir::new("branch");
    let err = branch_dir_check("aaaaaaaa", Some(utf8_str(dir.path())), other.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("Cannot branch: current directory"),
        "unexpected error: {msg}"
    );
    assert!(msg.contains("aaaaaaaa"), "session id missing: {msg}");
    assert!(
        msg.contains("Run `tcode branch` from"),
        "expected the run-from hint: {msg}"
    );
    Ok(())
}

#[test]
fn branch_dir_check_passes_when_parent_has_no_cwd() -> Result<()> {
    let dir = TestDir::new("branch");
    branch_dir_check("aaaaaaaa", None, dir.path())?;
    Ok(())
}

#[test]
fn branch_dir_check_passes_when_recorded_cwd_is_unresolvable() -> Result<()> {
    let dir = TestDir::new("branch");
    let other = TestDir::new("branch");
    branch_dir_check(
        "aaaaaaaa",
        Some(utf8_str(&dir.path().join("gone"))),
        other.path(),
    )?;
    Ok(())
}

#[test]
fn branch_dir_check_passes_when_current_dir_is_unresolvable() -> Result<()> {
    let dir = TestDir::new("branch");
    branch_dir_check(
        "aaaaaaaa",
        Some(utf8_str(dir.path())),
        &dir.path().join("gone"),
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// branch cwd recording
// ---------------------------------------------------------------------------

#[test]
fn branch_meta_records_cwd_at_creation() -> Result<()> {
    let dir = TestDir::new("branch");
    let (source, staging) = empty_source_and_staging(dir.path());
    let state = make_state(vec![LLMMessage::System("system".to_string())]);
    let cut = cut_with_envelopes(vec![]);

    build_branch_content(&source, &staging, &state, &cut)?;
    let recorded = tcode_runtime::session::record_session_cwd_if_missing(&staging, dir.path())?;

    let expected = utf8_str(dir.path());
    assert_eq!(recorded.as_deref(), Some(expected));
    let meta = tcode_runtime::session::read_session_meta(&staging)?.expect("branch meta written");
    assert_eq!(meta.cwd.as_deref(), Some(expected));
    Ok(())
}

// ---------------------------------------------------------------------------
// branch name
// ---------------------------------------------------------------------------

#[test]
fn branch_meta_clones_source_name() -> Result<()> {
    let dir = TestDir::new("branch");
    let (source, staging) = empty_source_and_staging(dir.path());
    tcode_runtime::session::set_session_name(&source, Some("my session"))?;
    let state = make_state(vec![LLMMessage::System("system".to_string())]);
    let cut = cut_with_envelopes(vec![]);

    build_branch_content(&source, &staging, &state, &cut)?;

    let meta = tcode_runtime::session::read_session_meta(&staging)?.expect("branch meta written");
    assert_eq!(meta.name.as_deref(), Some("my session-clone"));
    Ok(())
}

#[test]
fn branch_meta_has_no_name_when_source_has_none() -> Result<()> {
    let dir = TestDir::new("branch");
    let (source, staging) = empty_source_and_staging(dir.path());
    let state = make_state(vec![LLMMessage::System("system".to_string())]);
    let cut = cut_with_envelopes(vec![]);

    build_branch_content(&source, &staging, &state, &cut)?;

    let meta = tcode_runtime::session::read_session_meta(&staging)?.expect("branch meta written");
    assert_eq!(meta.name, None);
    Ok(())
}

#[test]
fn branch_meta_skips_a_source_name_that_fails_validation() -> Result<()> {
    let dir = TestDir::new("branch");
    let (source, staging) = empty_source_and_staging(dir.path());
    // A hand-edited meta can hold a name that the name rules reject.
    let source_meta = tcode_runtime::session::SessionMeta {
        description: None,
        created_at: None,
        last_active_at: None,
        mode: tcode_runtime::session::SessionMode::Normal,
        cwd: None,
        name: Some("bad\nname".to_string()),
    };
    std::fs::write(
        source.join("session-meta.json"),
        serde_json::to_string_pretty(&source_meta)?,
    )?;
    let state = make_state(vec![LLMMessage::System("system".to_string())]);
    let cut = cut_with_envelopes(vec![]);

    build_branch_content(&source, &staging, &state, &cut)?;

    let meta = tcode_runtime::session::read_session_meta(&staging)?.expect("branch meta written");
    assert_eq!(meta.name, None);
    Ok(())
}
