#[cfg(test)]
mod tests {
    use crate::conversation::{
        Conversation, ConversationClient, ConversationEnv, ConversationManager,
        ConversationOptions, ConversationState, ConversationSummary, MessageEndStatus,
        SystemPromptContext, UniqueIdGenerator, child_web_fetch_budget, create_subagent_tool,
        fill_cancelled_tool_results, first_user_description, format_cancelled_subagent_result,
        format_subagent_result, load_web_fetch_budget, preview_text, truncate_preview,
        web_fetch_budget_note,
    };
    use crate::fetch_budget::{DEFAULT_WEB_FETCH_CHAR_BUDGET, WebFetchBudget, WebFetchBudgetFile};
    use crate::llm::{
        ChatOptions, LLM, LLMEvent, LLMMessage, ModelInfo, ReasoningEffort, StopReason, ToolCall,
        UsageLimitWait,
    };
    use crate::media::{ContentPart, MediaData};
    use crate::permission::{
        KEY_PATH, PermissionKey, PermissionManager, PermissionScope, SCOPE_FILE_READ,
    };
    use crate::tool::{CancellationToken, Tool, ToolContext};
    use parking_lot::Mutex;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::sync::{broadcast, mpsc};
    use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
    use tokio_stream::{Stream, StreamExt};

    fn make_tool_call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: "{}".to_string(),
        }
    }

    /// Per-test temp dir under the workspace target dir; removed on drop
    /// (cleanup runs on success and on panic).
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(module: &str) -> Self {
            let root =
                Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../target/test-tmp/{module}"));
            std::fs::create_dir_all(&root).expect("failed to create test root");
            let dir = root.join(uuid::Uuid::new_v4().to_string());
            // Cleanup before: remove any stale leftover at this exact path.
            if let Err(e) = std::fs::remove_dir_all(&dir)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("Failed to clean stale test directory {dir:?}: {e}");
            }
            std::fs::create_dir_all(&dir).expect("failed to create test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            if let Err(e) = std::fs::remove_dir_all(&self.0) {
                tracing::warn!("Failed to remove test directory {:?}: {e}", self.0);
            }
        }
    }

    /// Options for tests: max depth 10, no media support, no budget.
    fn options(state_dir: Option<PathBuf>) -> ConversationOptions {
        options_at(0, state_dir)
    }

    /// Options for tests with an explicit subagent depth.
    fn options_at(subagent_depth: usize, state_dir: Option<PathBuf>) -> ConversationOptions {
        ConversationOptions {
            max_subagent_depth: 10,
            state_dir,
            supports_media: false,
            web_fetch_budget: None,
            subagent_depth,
            single_turn: true,
        }
    }

    /// Test-only Conversation wired to the given manager, with the given
    /// pending-tool state and no state dir (so `save_state` is a no-op for the
    /// filesystem). Lets tests exercise `fill_remaining_cancelled` directly
    /// after registering the subagent parent mapping.
    fn conversation_for_test(
        manager: Arc<ConversationManager>,
        conversation_id: &str,
        llm: Box<dyn LLM>,
        pending_tools: HashSet<String>,
        accumulated_tool_content: HashMap<String, Vec<ContentPart>>,
    ) -> Conversation {
        let (_, input_rx) = mpsc::channel(10);
        let client = Arc::new(conversation_client_for_test());
        Conversation {
            id: conversation_id.to_string(),
            llm,
            model: "test-model".to_string(),
            llm_msgs: Vec::new(),
            input_channel_rx: input_rx,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cache_creation_tokens: 0,
            total_cache_read_tokens: 0,
            aggregate_input_tokens: 0,
            aggregate_output_tokens: 0,
            aggregate_cache_creation_tokens: 0,
            aggregate_cache_read_tokens: 0,
            single_turn: true,
            pending_tools,
            cancelled_tools: HashSet::new(),
            accumulated_tool_content,
            description: None,
            created_at: None,
            env: ConversationEnv {
                conversation_id: conversation_id.to_string(),
                client,
                conversation_manager: Arc::clone(&manager),
                tools: HashMap::new(),
                chat_options: ChatOptions::default(),
                subagent_depth: 0,
                max_subagent_depth: 10,
                state_dir: None,
                session_dir: None,
                supports_media: false,
                web_fetch_budget: None,
                permission_manager: Arc::clone(manager.permission_manager()),
                container_config: None,
                llm: None,
                model: "test-model".to_string(),
            },
        }
    }

    /// Test-only ConversationClient with dummy channels.
    fn conversation_client_for_test() -> ConversationClient {
        let (input_tx, _input_rx) = mpsc::channel(10);
        // Keep this in sync with the production broadcast capacity in
        // conversation.rs (10_000) so tests exercise the same lag tolerance
        // for streamed tool output.
        let (notify_tx, _) = broadcast::channel(10_000);
        ConversationClient {
            ids: Arc::new(
                UniqueIdGenerator::new(None)
                    .expect("UniqueIdGenerator::new(None) never fails (no state dir)"),
            ),
            order_lock: parking_lot::Mutex::new(()),
            msgs: parking_lot::RwLock::new(Vec::new()),
            summary: parking_lot::RwLock::new(ConversationSummary::default()),
            input_channel_tx: input_tx,
            new_msg_notify_tx: notify_tx,
            tool_cancel_tokens: parking_lot::Mutex::new(HashMap::new()),
            cancel_token: parking_lot::Mutex::new(CancellationToken::new()),
            children: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    // ======== Session metadata and mode ========

    // ======== Conversation summary ========

    #[test]
    fn conversation_summary_serde_roundtrip() -> anyhow::Result<()> {
        let summary = ConversationSummary {
            description: Some("hello".to_string()),
            created_at: Some(123),
            last_active_at: Some(456),
        };

        let json = serde_json::to_string_pretty(&summary)?;
        let deserialized: ConversationSummary = serde_json::from_str(&json)?;

        assert_eq!(deserialized, summary);
        Ok(())
    }

    #[test]
    fn conversation_state_summary_uses_first_user_message() {
        let state = ConversationState {
            id: "test-conv-1".to_string(),
            model: "claude-opus-4-6".to_string(),
            llm_msgs: vec![
                LLMMessage::System("You are helpful.".to_string()),
                LLMMessage::User(vec![ContentPart::Text(
                    "Hello from an old state".to_string(),
                )]),
            ],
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
        };

        let summary = state.summary();

        assert_eq!(
            summary.description.as_deref(),
            Some("Hello from an old state")
        );
        assert_eq!(summary.created_at, None);
        assert_eq!(summary.last_active_at, None);
    }

    // ======== System prompt builder ========

    #[test]
    fn conversation_manager_uses_provided_system_prompt_builder() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = ConversationManager::new_with_system_prompt_builder(
            dir.path().join("permissions.json"),
            None,
            std::sync::Arc::new(|context: SystemPromptContext| {
                Ok(format!("custom prompt depth {}", context.subagent_depth))
            }),
        );

        assert_eq!(manager.build_system_prompt(2)?, "custom prompt depth 2");
        Ok(())
    }

    #[test]
    fn subagent_tool_description_is_mode_neutral() {
        let tool = create_subagent_tool(&[ModelInfo {
            id: "model-a".to_string(),
            description: "general model".to_string(),
        }]);

        assert!(tool.description.contains("self-contained task"));
        assert!(tool.description.contains("model-a"));
        for local_phrase in [
            "implementation subtasks",
            "debugging",
            "verification",
            "fix-and-verify",
            "file paths",
            "function names",
            "code change",
        ] {
            assert!(
                !tool.description.contains(local_phrase),
                "subagent description should not include local/code-specific phrase: {local_phrase}"
            );
        }
    }

    // ======== ConversationState serde round-trip ========

    #[test]
    fn conversation_state_serde_roundtrip() -> anyhow::Result<()> {
        let state = ConversationState {
            id: "test-conv-1".to_string(),
            model: "claude-opus-4-6".to_string(),
            llm_msgs: vec![
                LLMMessage::System("You are helpful.".to_string()),
                LLMMessage::User(vec![ContentPart::Text("Hello".to_string())]),
                LLMMessage::Assistant {
                    content: "Hi there!".to_string(),
                    tool_calls: vec![make_tool_call("tc1", "web_search")],
                    raw: Some(serde_json::json!({"type": "message", "thinking": [1, 2, 3]})),
                },
                LLMMessage::ToolResult {
                    tool_call_id: "tc1".to_string(),
                    content: vec![ContentPart::Text("Search results...".to_string())],
                },
                LLMMessage::Assistant {
                    content: "Based on the search...".to_string(),
                    tool_calls: vec![],
                    raw: None,
                },
            ],
            chat_options: ChatOptions {
                max_tokens: Some(4096),
                reasoning_effort: Some(ReasoningEffort::Medium),
                reasoning_budget: None,
                exclude_reasoning: false,
                connect_timeout_secs: None,
                request_timeout_secs: None,
                max_retries: None,
            },
            total_input_tokens: 1000,
            total_output_tokens: 500,
            total_cache_creation_tokens: 0,
            total_cache_read_tokens: 0,
            single_turn: false,
            subagent_depth: 0,
            aggregate_input_tokens: 0,
            aggregate_output_tokens: 0,
            aggregate_cache_creation_tokens: 0,
            aggregate_cache_read_tokens: 0,
            web_fetch_budget_id: None,
        };

        let json = serde_json::to_string_pretty(&state)?;
        let deserialized: ConversationState = serde_json::from_str(&json)?;

        assert_eq!(deserialized.id, state.id);
        assert_eq!(deserialized.model, state.model);
        assert_eq!(deserialized.llm_msgs.len(), state.llm_msgs.len());
        assert_eq!(deserialized.total_input_tokens, 1000);
        assert_eq!(deserialized.total_output_tokens, 500);
        assert!(!deserialized.single_turn);
        assert_eq!(deserialized.subagent_depth, 0);

        // Verify chat_options
        assert_eq!(deserialized.chat_options.max_tokens, Some(4096));
        assert_eq!(
            deserialized.chat_options.reasoning_effort,
            Some(ReasoningEffort::Medium)
        );
        Ok(())
    }

    // ======== fill_cancelled_tool_results ========

    #[test]
    fn fill_cancelled_empty_vec() {
        let mut msgs: Vec<LLMMessage> = vec![];
        fill_cancelled_tool_results(&mut msgs);
        assert!(msgs.is_empty());
    }

    #[test]
    fn fill_cancelled_no_assistant() {
        let mut msgs = vec![
            LLMMessage::System("sys".to_string()),
            LLMMessage::User(vec![ContentPart::Text("hello".to_string())]),
        ];
        fill_cancelled_tool_results(&mut msgs);
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn fill_cancelled_no_tool_calls_in_last_assistant() {
        let mut msgs = vec![
            LLMMessage::User(vec![ContentPart::Text("hello".to_string())]),
            LLMMessage::Assistant {
                content: "hi".to_string(),
                tool_calls: vec![],
                raw: None,
            },
        ];
        fill_cancelled_tool_results(&mut msgs);
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn fill_cancelled_all_results_present() {
        let mut msgs = vec![
            LLMMessage::User(vec![ContentPart::Text("hello".to_string())]),
            LLMMessage::Assistant {
                content: "".to_string(),
                tool_calls: vec![make_tool_call("a", "tool_a"), make_tool_call("b", "tool_b")],
                raw: None,
            },
            LLMMessage::ToolResult {
                tool_call_id: "a".to_string(),
                content: vec![ContentPart::Text("result a".to_string())],
            },
            LLMMessage::ToolResult {
                tool_call_id: "b".to_string(),
                content: vec![ContentPart::Text("result b".to_string())],
            },
        ];
        fill_cancelled_tool_results(&mut msgs);
        assert_eq!(msgs.len(), 4); // No change
    }

    #[test]
    fn fill_cancelled_partial_results() {
        let mut msgs = vec![
            LLMMessage::User(vec![ContentPart::Text("hello".to_string())]),
            LLMMessage::Assistant {
                content: "".to_string(),
                tool_calls: vec![
                    make_tool_call("a", "tool_a"),
                    make_tool_call("b", "tool_b"),
                    make_tool_call("c", "tool_c"),
                ],
                raw: None,
            },
            LLMMessage::ToolResult {
                tool_call_id: "a".to_string(),
                content: vec![ContentPart::Text("result a".to_string())],
            },
        ];
        fill_cancelled_tool_results(&mut msgs);
        assert_eq!(msgs.len(), 5); // Added 2 cancelled results for b and c
        match &msgs[3] {
            LLMMessage::ToolResult {
                tool_call_id,
                content,
            } => {
                assert_eq!(tool_call_id, "b");
                let has_cancelled = content
                    .iter()
                    .any(|p| matches!(p, ContentPart::Text(t) if t.contains("cancelled")));
                assert!(has_cancelled);
            }
            _ => panic!("Expected ToolResult"),
        }
        match &msgs[4] {
            LLMMessage::ToolResult {
                tool_call_id,
                content,
            } => {
                assert_eq!(tool_call_id, "c");
                let has_cancelled = content
                    .iter()
                    .any(|p| matches!(p, ContentPart::Text(t) if t.contains("cancelled")));
                assert!(has_cancelled);
            }
            _ => panic!("Expected ToolResult"),
        }
    }

    #[test]
    fn fill_cancelled_no_results_at_all() {
        let mut msgs = vec![
            LLMMessage::User(vec![ContentPart::Text("hello".to_string())]),
            LLMMessage::Assistant {
                content: "".to_string(),
                tool_calls: vec![make_tool_call("a", "tool_a"), make_tool_call("b", "tool_b")],
                raw: None,
            },
        ];
        fill_cancelled_tool_results(&mut msgs);
        assert_eq!(msgs.len(), 4); // Added 2 cancelled results
        match &msgs[2] {
            LLMMessage::ToolResult { tool_call_id, .. } => assert_eq!(tool_call_id, "a"),
            _ => panic!("Expected ToolResult"),
        }
        match &msgs[3] {
            LLMMessage::ToolResult { tool_call_id, .. } => assert_eq!(tool_call_id, "b"),
            _ => panic!("Expected ToolResult"),
        }
    }

    // ======== Per-tool cancellation ========

    #[test]
    fn cancel_tool_unknown_returns_false() {
        let client = conversation_client_for_test();
        assert!(!client.cancel_tool("nonexistent"));
    }

    #[test]
    fn register_cancel_unregister_workflow() {
        let client = conversation_client_for_test();

        // Register a token
        let token = client.register_tool_token("tc1");
        assert!(!token.is_cancelled());

        // Cancel it
        assert!(client.cancel_tool("tc1"));
        assert!(token.is_cancelled());

        // Unregister it
        client.unregister_tool_token("tc1");

        // Now cancel_tool returns false since it's unregistered
        assert!(!client.cancel_tool("tc1"));
    }

    #[test]
    fn cancel_one_tool_leaves_others_running() {
        let client = conversation_client_for_test();

        let token_a = client.register_tool_token("a");
        let token_b = client.register_tool_token("b");

        // Cancel only tool "a"
        assert!(client.cancel_tool("a"));
        assert!(token_a.is_cancelled());
        assert!(!token_b.is_cancelled());

        // Tool "b" is still cancellable
        assert!(client.cancel_tool("b"));
        assert!(token_b.is_cancelled());
    }

    // ======== Conversation-level cancellation ========

    #[test]
    fn cancel_conversation_cancels_all_tools() {
        let client = conversation_client_for_test();

        let tool_a = client.register_tool_token("a");
        let tool_b = client.register_tool_token("b");
        let tool_c = client.register_tool_token("c");

        assert!(!tool_a.is_cancelled());
        assert!(!tool_b.is_cancelled());
        assert!(!tool_c.is_cancelled());

        // Cancelling the conversation cancels all child tool tokens
        client.cancel();

        assert!(tool_a.is_cancelled());
        assert!(tool_b.is_cancelled());
        assert!(tool_c.is_cancelled());
    }

    #[test]
    fn cancel_tool_does_not_cancel_conversation() {
        let client = conversation_client_for_test();

        let tool_a = client.register_tool_token("a");
        let tool_b = client.register_tool_token("b");

        // Cancel individual tool "a"
        client.cancel_tool("a");
        assert!(tool_a.is_cancelled());

        // Conversation cancel token and other tools are NOT cancelled
        let conv_token = client.current_cancel_token();
        assert!(!conv_token.is_cancelled());
        assert!(!tool_b.is_cancelled());
    }

    #[test]
    fn cancel_cascades_to_children() {
        use std::sync::Arc;

        let parent = conversation_client_for_test();
        let child = Arc::new(conversation_client_for_test());
        let grandchild = Arc::new(conversation_client_for_test());

        // Build parent -> child -> grandchild
        child.register_child("grandchild-1".to_string(), Arc::clone(&grandchild));
        parent.register_child("child-1".to_string(), Arc::clone(&child));

        // Register tool tokens at each level
        let parent_tool = parent.register_tool_token("pt");
        let child_tool = child.register_tool_token("ct");
        let grandchild_tool = grandchild.register_tool_token("gt");

        // Nothing cancelled yet
        assert!(!parent_tool.is_cancelled());
        assert!(!child_tool.is_cancelled());
        assert!(!grandchild_tool.is_cancelled());

        // Cancel parent — should cascade to child and grandchild
        parent.cancel();

        assert!(parent_tool.is_cancelled());
        assert!(child.current_cancel_token().is_cancelled());
        assert!(child_tool.is_cancelled());
        assert!(grandchild.current_cancel_token().is_cancelled());
        assert!(grandchild_tool.is_cancelled());
    }

    #[test]
    fn cancel_and_resume() {
        let client = conversation_client_for_test();

        let tool_before = client.register_tool_token("before");

        // Cancel the conversation
        client.cancel();
        assert!(tool_before.is_cancelled());
        assert!(client.current_cancel_token().is_cancelled());

        // Reset the cancel token (simulating what start() does after cancellation)
        client.reset_cancel_token();

        // New cancel token is fresh
        assert!(!client.current_cancel_token().is_cancelled());

        // New tool tokens created after reset are healthy
        let tool_after = client.register_tool_token("after");
        assert!(!tool_after.is_cancelled());

        // Can still cancel individual tools
        assert!(client.cancel_tool("after"));
        assert!(tool_after.is_cancelled());
    }

    #[test]
    fn cancel_is_idempotent() {
        let client = conversation_client_for_test();
        let tool = client.register_tool_token("t1");

        // Multiple cancels should not panic
        client.cancel();
        client.cancel();
        client.cancel();

        assert!(tool.is_cancelled());
    }

    // ======== cancel_silent ========

    #[test]
    fn cancel_silent_cancels_tools_without_system_message() {
        let client = conversation_client_for_test();

        let tool_a = client.register_tool_token("a");
        let tool_b = client.register_tool_token("b");

        assert!(!tool_a.is_cancelled());
        assert!(!tool_b.is_cancelled());

        // cancel_silent cancels all tools
        client.cancel_silent();

        assert!(tool_a.is_cancelled());
        assert!(tool_b.is_cancelled());
        assert!(client.current_cancel_token().is_cancelled());

        // No system message was broadcast (no subscribers would see one,
        // but importantly it doesn't panic on the broadcast channel)
    }

    #[test]
    fn cancel_silent_cascades_to_children() {
        use std::sync::Arc;

        let parent = conversation_client_for_test();
        let child = Arc::new(conversation_client_for_test());

        parent.register_child("child-1".to_string(), Arc::clone(&child));

        let parent_tool = parent.register_tool_token("pt");
        let child_tool = child.register_tool_token("ct");

        parent.cancel_silent();

        assert!(parent_tool.is_cancelled());
        assert!(child.current_cancel_token().is_cancelled());
        assert!(child_tool.is_cancelled());
    }

    // ======== tool denial wrapper text (build_tool_result_content) ========

    #[test]
    fn tool_denial_wrapper_matches_no_reason_text() {
        use crate::conversation::{MessageEndStatus, build_tool_result_content};

        let wrapped = build_tool_result_content(
            &MessageEndStatus::UserDenied,
            vec![ContentPart::Text("raw tool output".to_string())],
        );

        let text: String = wrapped
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");

        // Exact byte-equal text we send on the denial path. The reason (if
        // any) is already baked into the raw_content by ask_permission_inner,
        // so the wrapper itself is reason-agnostic. Uses the em-dash (U+2014)
        // and a single newline between the boilerplate and the original output.
        let expected = "The user denied permission for this tool call. This is not a technical error — \
                        the human operator chose not to allow this action. Do not retry this tool call. \
                        Instead, ask the user what they would like to do.\n\
                        Original tool output: raw tool output";
        assert_eq!(text, expected);
    }

    #[test]
    fn tool_denial_non_denied_status_passes_raw_content_through() {
        use crate::conversation::{MessageEndStatus, build_tool_result_content};

        for status in [
            MessageEndStatus::Succeeded,
            MessageEndStatus::Failed,
            MessageEndStatus::Cancelled,
            MessageEndStatus::Timeout,
        ] {
            let wrapped =
                build_tool_result_content(&status, vec![ContentPart::Text("hello".to_string())]);
            let text: String = wrapped
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            assert_eq!(text, "hello", "status {status:?} should be pass-through");
        }
    }

    // ======== LLM Retry + Timeout Tests ========

    enum MockResponse {
        /// Yield these events in order, then end.
        Events(Vec<LLMEvent>),
        /// Yield these events in order, then stall forever (never return None).
        EventsThenStall(Vec<LLMEvent>),
        /// Never yield (simulates a stalled stream -> timeout).
        Stall,
    }

    #[derive(Clone)]
    struct MockLlm {
        inner: Arc<Mutex<MockLlmInner>>,
    }

    struct MockLlmInner {
        responses: Vec<MockResponse>,
        required_session_read: Option<(Arc<PermissionManager>, PermissionKey)>,
        supports_rate_limit_wait: bool,
        /// Scripted answers of `usage_limit_wait`; `None` once exhausted.
        usage_limit_waits: VecDeque<Option<UsageLimitWait>>,
        /// Whether `usage_limit_wait` never answers.
        stalled_usage_limit_wait: bool,
        /// The `fresh` flag of each `usage_limit_wait` call, in call order.
        limit_checks: Vec<bool>,
        /// Fires the `limit_changed` future of the conversation.
        limit_changes: Arc<tokio::sync::Notify>,
        /// Number of `chat` calls.
        chat_calls: usize,
    }

    impl MockLlm {
        fn new(responses: Vec<MockResponse>) -> Self {
            Self {
                inner: Arc::new(Mutex::new(MockLlmInner {
                    responses,
                    required_session_read: None,
                    supports_rate_limit_wait: true,
                    usage_limit_waits: VecDeque::new(),
                    stalled_usage_limit_wait: false,
                    limit_checks: Vec::new(),
                    limit_changes: Arc::new(tokio::sync::Notify::new()),
                    chat_calls: 0,
                })),
            }
        }

        /// End the running limit wait of the conversation as a limit change
        /// does. A call that lands before the conversation waits is kept, so
        /// the wait still ends at once.
        fn notify_limit_change(&self) {
            self.inner.lock().limit_changes.notify_one();
        }

        /// Script the answers of `usage_limit_wait`. The mock answers `None`
        /// when the script is exhausted.
        fn with_usage_limit_waits(self, waits: Vec<Option<UsageLimitWait>>) -> Self {
            self.inner.lock().usage_limit_waits = waits.into();
            self
        }

        /// Make `usage_limit_wait` never answer.
        fn with_stalled_usage_limit_wait(self) -> Self {
            self.inner.lock().stalled_usage_limit_wait = true;
            self
        }

        /// The `fresh` flag of each `usage_limit_wait` call, in call order.
        fn limit_checks(&self) -> Vec<bool> {
            self.inner.lock().limit_checks.clone()
        }

        /// Number of `chat` calls.
        fn chat_calls(&self) -> usize {
            self.inner.lock().chat_calls
        }

        fn requiring_session_read(
            self,
            permissions: Arc<PermissionManager>,
            key: PermissionKey,
        ) -> Self {
            self.inner.lock().required_session_read = Some((permissions, key));
            self
        }

        /// A client without a subscription: it reports no reset schedule.
        fn without_rate_limit_wait(self) -> Self {
            self.inner.lock().supports_rate_limit_wait = false;
            self
        }
    }

    impl crate::llm::LLM for MockLlm {
        fn register_tools(&mut self, _tools: Vec<Arc<Tool>>) {
            let inner = self.inner.lock();
            if let Some((permissions, key)) = &inner.required_session_read {
                assert!(permissions.snapshot().session.contains(key));
            }
        }

        fn chat(
            &self,
            _model: &str,
            _msgs: &[LLMMessage],
            _options: &ChatOptions,
        ) -> Pin<Box<dyn Stream<Item = LLMEvent> + Send>> {
            let mut inner = self.inner.lock();
            inner.chat_calls += 1;
            let response = inner.responses.remove(0);
            match response {
                MockResponse::Events(events) => Box::pin(tokio_stream::iter(events)),
                MockResponse::EventsThenStall(events) => {
                    Box::pin(tokio_stream::iter(events).chain(tokio_stream::pending()))
                }
                MockResponse::Stall => Box::pin(tokio_stream::pending()),
            }
        }

        fn clone_box(&self) -> Box<dyn crate::llm::LLM> {
            Box::new(self.clone())
        }

        fn set_media_dir(&mut self, _dir: Option<PathBuf>) {}

        fn supports_rate_limit_wait(&self) -> bool {
            self.inner.lock().supports_rate_limit_wait
        }

        fn usage_limit_wait(
            &self,
            fresh: bool,
        ) -> Pin<Box<dyn Future<Output = Option<UsageLimitWait>> + Send>> {
            let mut inner = self.inner.lock();
            inner.limit_checks.push(fresh);
            if inner.stalled_usage_limit_wait {
                return Box::pin(std::future::pending());
            }
            let wait = inner.usage_limit_waits.pop_front().unwrap_or(None);
            Box::pin(async move { wait })
        }

        fn limit_changed(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            let limit_changes = Arc::clone(&self.inner.lock().limit_changes);
            Box::pin(async move {
                limit_changes.notified().await;
            })
        }

        fn available_models(&self) -> Vec<ModelInfo> {
            vec![]
        }
    }

    /// A response that streams one text chunk and ends the turn.
    fn successful_response(text: &str) -> MockResponse {
        MockResponse::Events(vec![
            LLMEvent::TextDelta(text.to_string()),
            LLMEvent::MessageEnd {
                stop_reason: StopReason::EndTurn,
                input_tokens: 5,
                output_tokens: 3,
                reasoning_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                raw: None,
            },
        ])
    }

    /// A response that reports a rate limit and then ends.
    fn rate_limited_response(message: &str, reset_at: Option<SystemTime>) -> MockResponse {
        MockResponse::Events(vec![LLMEvent::RateLimited {
            message: message.to_string(),
            reset_at,
        }])
    }

    /// Seconds since the epoch for a `SystemTime` the test created or the
    /// conversation reported.
    fn epoch_secs(time: SystemTime) -> i64 {
        time.duration_since(UNIX_EPOCH)
            .expect("test times are after the epoch")
            .as_secs() as i64
    }

    /// Drive a conversation with a MockLlm: send "Hello" and collect broadcast
    /// messages until AssistantMessageEnd (or 30s deadline).
    async fn drive_conversation(
        mock: MockLlm,
        chat_options: ChatOptions,
        dir: &Path,
    ) -> anyhow::Result<Vec<Arc<crate::conversation::BroadcastMessage>>> {
        use crate::conversation::{BroadcastMessage, Message};
        let permissions_file = dir.join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);

        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(mock),
            "test-model",
            vec![],
            chat_options,
            options(Some(dir.to_path_buf())),
        )?;

        let mut stream = client.subscribe();
        client.send_chat("Hello").await?;

        let mut messages: Vec<Arc<BroadcastMessage>> = Vec::new();
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(30));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                msg = stream.next() => {
                    match msg {
                        Some(Ok(m)) => {
                            let is_end = matches!(&m.msg, Message::AssistantMessageEnd { .. });
                            messages.push(m);
                            if is_end {
                                break;
                            }
                        }
                        Some(Err(BroadcastStreamRecvError::Lagged(_))) => continue,
                        None => break,
                    }
                }
                _ = &mut deadline => {
                    break;
                }
            }
        }

        Ok(messages)
    }

    /// Drive `turns` chat turns on one conversation started with the given
    /// options, collecting every message until each assistant turn ends. The
    /// deadline is long in virtual time so hours-long rate-limit waits elapse
    /// before it fires while a stalled conversation still terminates.
    async fn drive_conversation_paused(
        mock: MockLlm,
        chat_options: ChatOptions,
        dir: &Path,
        turns: usize,
    ) -> anyhow::Result<Vec<Arc<crate::conversation::BroadcastMessage>>> {
        use crate::conversation::{BroadcastMessage, Message};
        let permissions_file = dir.join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);

        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(mock),
            "test-model",
            vec![],
            chat_options,
            options(Some(dir.to_path_buf())),
        )?;

        let mut stream = client.subscribe();
        let mut messages: Vec<Arc<BroadcastMessage>> = Vec::new();

        for _ in 0..turns {
            client.send_chat("Hello").await?;
            let deadline = tokio::time::sleep(std::time::Duration::from_secs(30 * 24 * 3600));
            tokio::pin!(deadline);

            loop {
                tokio::select! {
                    msg = stream.next() => {
                        match msg {
                            Some(Ok(m)) => {
                                let is_end = matches!(&m.msg, Message::AssistantMessageEnd { .. });
                                messages.push(m);
                                if is_end {
                                    break;
                                }
                            }
                            Some(Err(BroadcastStreamRecvError::Lagged(_))) => continue,
                            None => return Ok(messages),
                        }
                    }
                    _ = &mut deadline => break,
                }
            }
        }

        Ok(messages)
    }

    /// Drive one chat turn on one conversation started with the given
    /// options, call `react` for every message the conversation broadcasts,
    /// and collect every message until the assistant turn ends. The deadline
    /// is long in virtual time so hours-long waits elapse before it fires
    /// while a stalled conversation still terminates.
    async fn drive_conversation_reacting(
        mock: MockLlm,
        chat_options: ChatOptions,
        dir: &Path,
        react: impl Fn(&crate::conversation::Message),
    ) -> anyhow::Result<Vec<Arc<crate::conversation::BroadcastMessage>>> {
        use crate::conversation::{BroadcastMessage, Message};
        let permissions_file = dir.join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);

        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(mock),
            "test-model",
            vec![],
            chat_options,
            options(Some(dir.to_path_buf())),
        )?;

        let mut stream = client.subscribe();
        let mut messages: Vec<Arc<BroadcastMessage>> = Vec::new();
        client.send_chat("Hello").await?;
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(30 * 24 * 3600));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                msg = stream.next() => {
                    match msg {
                        Some(Ok(m)) => {
                            let is_end = matches!(&m.msg, Message::AssistantMessageEnd { .. });
                            react(&m.msg);
                            messages.push(m);
                            if is_end {
                                break;
                            }
                        }
                        Some(Err(BroadcastStreamRecvError::Lagged(_))) => continue,
                        None => break,
                    }
                }
                _ = &mut deadline => break,
            }
        }

        Ok(messages)
    }

    /// Extract a sorted, de-duplicated list of Message variant names for
    /// asserting the presence of expected variants.
    fn msg_variants(msgs: &[Arc<crate::conversation::BroadcastMessage>]) -> Vec<String> {
        let mut names: Vec<String> = msgs
            .iter()
            .map(|m| {
                let s = format!("{:?}", m.msg);
                s.split('{').next().unwrap_or(&s).trim().to_string()
            })
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Count occurrences of a specific Message variant in the collected messages.
    fn count_msg<T: Fn(&crate::conversation::Message) -> bool>(
        msgs: &[Arc<crate::conversation::BroadcastMessage>],
        pred: T,
    ) -> usize {
        msgs.iter().filter(|m| pred(&m.msg)).count()
    }

    /// A tool named `emit_media` whose handler starts one media item through the
    /// sink and then either publishes it (`succeed = true`) or fails it, before
    /// yielding a normal text result.
    fn media_emitting_tool(succeed: bool) -> Arc<Tool> {
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct Empty {}

        Arc::new(Tool::new(
            "emit_media",
            "Emits one media item",
            None,
            move |ctx: ToolContext, _params: Empty| {
                let sink = ctx.media_sink.clone();
                async_stream::stream! {
                    if let Some(sink) = &sink {
                        let id = sink.media_started();
                        if succeed {
                            sink.media_output(
                                &id,
                                MediaData::new("out.png".to_string(), "image/png".to_string()),
                            );
                        } else {
                            sink.media_failed(&id);
                        }
                    }
                    yield Ok::<_, String>("emitted".to_string());
                }
            },
        ))
    }

    /// Drive a conversation in which the model calls the `emit_media` tool once,
    /// collecting broadcast messages until both assistant turns have ended (the
    /// tool-use turn and the final text turn).
    async fn drive_with_media_tool(
        tool: Arc<Tool>,
        dir: &Path,
    ) -> anyhow::Result<Vec<Arc<crate::conversation::BroadcastMessage>>> {
        use crate::conversation::{BroadcastMessage, Message};

        fn message_end(stop_reason: StopReason) -> LLMEvent {
            LLMEvent::MessageEnd {
                stop_reason,
                input_tokens: 1,
                output_tokens: 1,
                reasoning_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                raw: None,
            }
        }

        let tool_call = ToolCall {
            id: "tc-media".to_string(),
            name: "emit_media".to_string(),
            arguments: "{}".to_string(),
        };
        let mock = MockLlm::new(vec![
            MockResponse::Events(vec![
                LLMEvent::ToolCall(tool_call),
                message_end(StopReason::ToolUse),
            ]),
            MockResponse::Events(vec![
                LLMEvent::TextDelta("done".to_string()),
                message_end(StopReason::EndTurn),
            ]),
        ]);

        let permissions_file = dir.join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);
        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(mock),
            "test-model",
            vec![tool],
            ChatOptions::default(),
            options(Some(dir.to_path_buf())),
        )?;

        let mut stream = client.subscribe();
        client.send_chat("Hello").await?;

        let mut messages: Vec<Arc<BroadcastMessage>> = Vec::new();
        let mut ends = 0usize;
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(30));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                msg = stream.next() => {
                    match msg {
                        Some(Ok(m)) => {
                            if matches!(&m.msg, Message::AssistantMessageEnd { .. }) {
                                ends += 1;
                            }
                            messages.push(m);
                            if ends >= 2 {
                                break;
                            }
                        }
                        Some(Err(BroadcastStreamRecvError::Lagged(_))) => continue,
                        None => break,
                    }
                }
                _ = &mut deadline => break,
            }
        }

        Ok(messages)
    }

    #[tokio::test]
    async fn tool_media_sink_emits_generating_then_output() -> anyhow::Result<()> {
        use crate::conversation::Message;
        let dir = TestDir::new("conversation");
        let msgs = drive_with_media_tool(media_emitting_tool(true), dir.path()).await?;

        let gen_idx = msgs
            .iter()
            .position(|m| matches!(&m.msg, Message::AssistantMediaGenerating { .. }))
            .expect("expected AssistantMediaGenerating");
        let out_idx = msgs
            .iter()
            .position(|m| matches!(&m.msg, Message::AssistantMediaOutput { .. }))
            .expect("expected AssistantMediaOutput");
        assert!(
            gen_idx < out_idx,
            "AssistantMediaGenerating must precede AssistantMediaOutput"
        );

        let gen_id = match &msgs[gen_idx].msg {
            Message::AssistantMediaGenerating { media_id } => media_id.clone(),
            _ => unreachable!(),
        };
        match &msgs[out_idx].msg {
            Message::AssistantMediaOutput {
                media_id,
                end_status,
                media,
            } => {
                assert_eq!(media_id, &gen_id, "output id must match generating id");
                assert_eq!(*end_status, MessageEndStatus::Succeeded);
                assert!(media.is_some(), "successful output must carry the media");
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[tokio::test]
    async fn tool_media_sink_failure_emits_failed_output() -> anyhow::Result<()> {
        use crate::conversation::Message;
        let dir = TestDir::new("conversation");
        let msgs = drive_with_media_tool(media_emitting_tool(false), dir.path()).await?;

        let out = msgs.iter().find_map(|m| match &m.msg {
            Message::AssistantMediaOutput {
                end_status, media, ..
            } => Some((end_status, media.is_some())),
            _ => None,
        });
        let (end_status, has_media) = out.expect("expected AssistantMediaOutput");
        assert_eq!(*end_status, MessageEndStatus::Failed);
        assert!(!has_media, "failed output must not carry media");
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: timeout with no content -> retries then succeeds
    // ----------------------------------------------------------------
    #[tokio::test]
    async fn retry_timeout_no_content_then_succeeds() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        let mock = MockLlm::new(vec![
            MockResponse::Stall, // attempt 0: timeout
            MockResponse::Stall, // attempt 1: timeout
            MockResponse::Events(vec![
                LLMEvent::TextDelta("Hello".to_string()),
                LLMEvent::MessageEnd {
                    stop_reason: StopReason::EndTurn,
                    input_tokens: 10,
                    output_tokens: 5,
                    reasoning_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    raw: None,
                },
            ]),
        ]);

        let chat_options = ChatOptions {
            request_timeout_secs: Some(1),
            max_retries: Some(2),
            ..Default::default()
        };

        let msgs = drive_conversation(mock, chat_options, dir.path()).await?;
        let variants = msg_variants(&msgs);

        assert!(
            variants.contains(&"AssistantMessageStart".to_string()),
            "Expected AssistantMessageStart in {variants:?}"
        );

        // Exactly 2 LLMRetry messages (attempts 1 and 2, both before backoff)
        let retry_count = count_msg(&msgs, |m| matches!(m, Message::LLMRetry { .. }));
        assert_eq!(
            retry_count, 2,
            "Expected 2 LLMRetry messages, got {retry_count}"
        );

        // Verify specific retry attempts
        let retry_attempts: Vec<u32> = msgs
            .iter()
            .filter_map(|m| match &m.msg {
                Message::LLMRetry { attempt, .. } => Some(*attempt),
                _ => None,
            })
            .collect();
        assert_eq!(retry_attempts, vec![1, 2], "Expected attempts 1 and 2");

        // Chunk with "Hello" content arrived on retry
        let has_hello = msgs.iter().any(|m| {
            matches!(&m.msg, Message::AssistantMessageChunk { content, .. } if content.as_ref() == "Hello")
        });
        assert!(has_hello, "Expected AssistantMessageChunk with 'Hello'");

        // Final status is Succeeded
        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }));
        assert!(end.is_some(), "Expected AssistantMessageEnd");
        if let Some(m) = end {
            match &m.msg {
                Message::AssistantMessageEnd { end_status, .. } => {
                    assert_eq!(*end_status, MessageEndStatus::Succeeded);
                }
                _ => unreachable!(),
            }
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: timeout with no content -> all retries exhausted
    // ----------------------------------------------------------------
    #[tokio::test]
    async fn retry_timeout_no_content_all_exhausted() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        // Always stalls -> timeout on every attempt
        let mock = MockLlm::new(vec![
            MockResponse::Stall,
            MockResponse::Stall,
            MockResponse::Stall,
        ]);

        let chat_options = ChatOptions {
            request_timeout_secs: Some(1),
            max_retries: Some(2),
            ..Default::default()
        };

        let msgs = drive_conversation(mock, chat_options, dir.path()).await?;
        let variants = msg_variants(&msgs);

        assert!(variants.contains(&"AssistantMessageStart".to_string()));

        // 2 LLMRetry messages (attempt 1 and 2)
        let retry_count = count_msg(&msgs, |m| matches!(m, Message::LLMRetry { .. }));
        assert_eq!(retry_count, 2, "Expected 2 LLMRetry messages");

        // No text chunks arrived
        let chunk_count = count_msg(&msgs, |m| {
            matches!(m, Message::AssistantMessageChunk { .. })
        });
        assert_eq!(chunk_count, 0, "Expected no AssistantMessageChunk");

        // Final status is Timeout
        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }));
        assert!(end.is_some(), "Expected AssistantMessageEnd");
        if let Some(m) = end {
            match &m.msg {
                Message::AssistantMessageEnd { end_status, .. } => {
                    assert_eq!(*end_status, MessageEndStatus::Timeout);
                }
                _ => unreachable!(),
            }
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: timeout after partial content -> no retry
    // ----------------------------------------------------------------
    #[tokio::test]
    async fn retry_timeout_after_partial_content_no_retry() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        // First call: yields one chunk then stalls (never ends)
        let mock = MockLlm::new(vec![MockResponse::EventsThenStall(vec![
            LLMEvent::TextDelta("Partial".to_string()),
            // Stream stalls after partial content (no MessageEnd, never returns None)
        ])]);

        let chat_options = ChatOptions {
            request_timeout_secs: Some(1),
            max_retries: Some(2),
            ..Default::default()
        };

        let msgs = drive_conversation(mock, chat_options, dir.path()).await?;
        let variants = msg_variants(&msgs);

        assert!(variants.contains(&"AssistantMessageStart".to_string()));

        // Chunk with "Partial" arrived
        let has_partial = msgs.iter().any(|m| {
            matches!(&m.msg, Message::AssistantMessageChunk { content, .. } if content.as_ref() == "Partial")
        });
        assert!(has_partial, "Expected chunk with 'Partial'");

        // No LLMRetry because content was already received
        let retry_count = count_msg(&msgs, |m| matches!(m, Message::LLMRetry { .. }));
        assert_eq!(retry_count, 0, "Expected no LLMRetry after partial content");

        // Final status is Timeout (no retry after content was seen)
        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }));
        assert!(end.is_some(), "Expected AssistantMessageEnd");
        if let Some(m) = end {
            match &m.msg {
                Message::AssistantMessageEnd { end_status, .. } => {
                    assert_eq!(*end_status, MessageEndStatus::Timeout);
                }
                _ => unreachable!(),
            }
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: error with no content -> retries
    // ----------------------------------------------------------------
    #[tokio::test]
    async fn retry_error_no_content_retries() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        let mock = MockLlm::new(vec![
            MockResponse::Events(vec![LLMEvent::Error(
                "500 Internal Server Error".to_string(),
            )]),
            MockResponse::Events(vec![
                LLMEvent::TextDelta("Recovered".to_string()),
                LLMEvent::MessageEnd {
                    stop_reason: StopReason::EndTurn,
                    input_tokens: 5,
                    output_tokens: 3,
                    reasoning_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    raw: None,
                },
            ]),
        ]);

        let chat_options = ChatOptions {
            request_timeout_secs: Some(5),
            max_retries: Some(1),
            ..Default::default()
        };

        let msgs = drive_conversation(mock, chat_options, dir.path()).await?;
        let variants = msg_variants(&msgs);

        assert!(variants.contains(&"AssistantMessageStart".to_string()));

        // One LLMRetry with the error reason
        let retry_count = count_msg(&msgs, |m| matches!(m, Message::LLMRetry { .. }));
        assert_eq!(retry_count, 1, "Expected 1 LLMRetry message");

        // Verify retry reason contains the error
        let has_error_reason = msgs.iter().any(|m| {
            matches!(&m.msg, Message::LLMRetry { reason, .. } if reason.contains("500 Internal Server Error"))
        });
        assert!(
            has_error_reason,
            "LLMRetry reason should contain the error message"
        );

        // Recovered on retry
        let has_recovered = msgs.iter().any(|m| {
            matches!(&m.msg, Message::AssistantMessageChunk { content, .. } if content.as_ref() == "Recovered")
        });
        assert!(has_recovered, "Expected chunk with 'Recovered'");

        // Final status is Succeeded
        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }));
        if let Some(m) = end {
            match &m.msg {
                Message::AssistantMessageEnd { end_status, .. } => {
                    assert_eq!(*end_status, MessageEndStatus::Succeeded);
                }
                _ => unreachable!(),
            }
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: cancellation during backoff sleep
    // ----------------------------------------------------------------
    #[tokio::test]
    async fn retry_cancellation_during_backoff() -> anyhow::Result<()> {
        use crate::conversation::{BroadcastMessage, Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        // First call stalls, then the mock will be cancelled
        let mock = MockLlm::new(vec![
            MockResponse::Stall, // attempt 0: timeout
            MockResponse::Stall, // attempt 1: would stall again
        ]);

        let chat_options = ChatOptions {
            request_timeout_secs: Some(1),
            max_retries: Some(2),
            ..Default::default()
        };

        let permissions_file = dir.path().join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);

        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(mock),
            "test-model",
            vec![],
            chat_options,
            options(Some(dir.path().to_path_buf())),
        )?;

        let mut stream = client.subscribe();
        client.send_chat("Hello").await?;

        let mut messages: Vec<Arc<BroadcastMessage>> = Vec::new();
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(30));
        tokio::pin!(deadline);

        // Collect until we see the first LLMRetry, then cancel
        let mut saw_retry = false;
        loop {
            tokio::select! {
                msg = stream.next() => {
                    match msg {
                        Some(Ok(m)) => {
                            let is_retry = matches!(&m.msg, Message::LLMRetry { .. });
                            let is_end = matches!(&m.msg, Message::AssistantMessageEnd { .. });
                            messages.push(m);
                            if is_retry && !saw_retry {
                                saw_retry = true;
                                // Cancel the conversation during backoff sleep
                                client.cancel();
                            }
                            if is_end {
                                break;
                            }
                        }
                        Some(Err(BroadcastStreamRecvError::Lagged(_))) => continue,
                        None => break,
                    }
                }
                _ = &mut deadline => {
                    break;
                }
            }
        }

        // Should have seen LLMRetry
        let retry_count = count_msg(&messages, |m| matches!(m, Message::LLMRetry { .. }));
        assert!(
            retry_count >= 1,
            "Expected at least 1 LLMRetry, got {retry_count}"
        );

        // Final status should be Cancelled (not Timeout)
        let end = messages
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }));
        assert!(end.is_some(), "Expected AssistantMessageEnd");
        if let Some(m) = end {
            match &m.msg {
                Message::AssistantMessageEnd { end_status, .. } => {
                    assert_eq!(*end_status, MessageEndStatus::Cancelled);
                }
                _ => unreachable!(),
            }
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: max_retries = 0 disables retry entirely
    // ----------------------------------------------------------------
    #[tokio::test]
    async fn retry_max_retries_zero_disables_retry() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        let mock = MockLlm::new(vec![MockResponse::Stall]);

        let chat_options = ChatOptions {
            request_timeout_secs: Some(1),
            max_retries: Some(0),
            ..Default::default()
        };

        let msgs = drive_conversation(mock, chat_options, dir.path()).await?;
        let variants = msg_variants(&msgs);

        assert!(variants.contains(&"AssistantMessageStart".to_string()));

        // No LLMRetry messages
        let retry_count = count_msg(&msgs, |m| matches!(m, Message::LLMRetry { .. }));
        assert_eq!(retry_count, 0, "Expected no LLMRetry with max_retries=0");

        // Immediate AssistantMessageEnd with Timeout
        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }));
        assert!(end.is_some(), "Expected AssistantMessageEnd");
        if let Some(m) = end {
            match &m.msg {
                Message::AssistantMessageEnd { end_status, .. } => {
                    assert_eq!(*end_status, MessageEndStatus::Timeout);
                }
                _ => unreachable!(),
            }
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Rate-limit waits
    // ----------------------------------------------------------------

    use crate::conversation::rate_limit_wait;

    /// Options with the given retry budget.
    fn rate_limit_options(max_retries: u32) -> ChatOptions {
        ChatOptions {
            max_retries: Some(max_retries),
            ..Default::default()
        }
    }

    /// Exact wait arithmetic. Integration tests can only bracket the result
    /// because the conversation samples `SystemTime::now()` again after the
    /// stream ends, and that clock keeps running under `start_paused`.
    #[test]
    fn rate_limit_wait_future_reset_adds_margin_and_jitter() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let reset_at = now + Duration::from_secs(3600);
        let jitter = Duration::from_millis(1500);
        assert_eq!(
            rate_limit_wait(reset_at, now, jitter),
            Duration::from_secs(3600) + Duration::from_secs(2) + jitter
        );
    }

    #[test]
    fn rate_limit_wait_past_or_zero_reset_uses_floor() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let jitter = Duration::from_millis(1999);
        for reset_at in [now - Duration::from_secs(60), now] {
            assert_eq!(
                rate_limit_wait(reset_at, now, jitter),
                Duration::from_secs(1) + Duration::from_secs(2) + jitter
            );
        }
    }

    /// `(reason, reset_at_epoch_secs, wait_secs)` of the first `LLMRateLimited`
    /// message.
    fn first_rate_limited(
        msgs: &[Arc<crate::conversation::BroadcastMessage>],
    ) -> Option<(String, i64, u64)> {
        use crate::conversation::Message;
        msgs.iter().find_map(|m| match &m.msg {
            Message::LLMRateLimited {
                reason,
                reset_at_epoch_secs,
                wait_secs,
                ..
            } => Some((reason.clone(), *reset_at_epoch_secs, *wait_secs)),
            _ => None,
        })
    }

    /// `(kind, limit_percent, usage_percent)` of each `LLMRateLimited` message.
    fn rate_limit_kinds(
        msgs: &[Arc<crate::conversation::BroadcastMessage>],
    ) -> Vec<(crate::conversation::RateLimitKind, Option<u8>, Option<u8>)> {
        use crate::conversation::Message;
        msgs.iter()
            .filter_map(|m| match &m.msg {
                Message::LLMRateLimited {
                    kind,
                    limit_percent,
                    usage_percent,
                    ..
                } => Some((*kind, *limit_percent, *usage_percent)),
                _ => None,
            })
            .collect()
    }

    /// A token usage limit wait for a reset `in_secs` seconds ahead.
    fn token_limit_wait(limit_percent: u8, usage_percent: u8, in_secs: u64) -> UsageLimitWait {
        UsageLimitWait {
            limit_percent,
            usage_percent,
            reset_at: SystemTime::now() + Duration::from_secs(in_secs),
        }
    }

    fn count_rate_limited(msgs: &[Arc<crate::conversation::BroadcastMessage>]) -> usize {
        use crate::conversation::Message;
        count_msg(msgs, |m| matches!(m, Message::LLMRateLimited { .. }))
    }

    fn count_rate_limit_resumed(msgs: &[Arc<crate::conversation::BroadcastMessage>]) -> usize {
        use crate::conversation::Message;
        count_msg(msgs, |m| matches!(m, Message::LLMRateLimitResumed {}))
    }

    fn count_retry(msgs: &[Arc<crate::conversation::BroadcastMessage>]) -> usize {
        use crate::conversation::Message;
        count_msg(msgs, |m| matches!(m, Message::LLMRetry { .. }))
    }

    /// Index of the single text chunk carrying `text`.
    fn chunk_index(
        msgs: &[Arc<crate::conversation::BroadcastMessage>],
        text: &str,
    ) -> Option<usize> {
        use crate::conversation::Message;
        msgs.iter().position(|m| {
            matches!(&m.msg, Message::AssistantMessageChunk { content } if content.as_ref() == text)
        })
    }

    // ----------------------------------------------------------------
    // Test: rate limit with a future reset waits, then succeeds
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn rate_limited_future_reset_waits_then_succeeds() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        let reset_at = SystemTime::now() + Duration::from_secs(3600);
        let mock = MockLlm::new(vec![
            rate_limited_response("rate limited by provider", Some(reset_at)),
            successful_response("Recovered"),
        ]);

        let msgs = drive_conversation_paused(mock, rate_limit_options(2), dir.path(), 1).await?;

        let (reason, reset_secs, wait_secs) =
            first_rate_limited(&msgs).expect("expected LLMRateLimited");
        assert_eq!(reason, "rate limited by provider");
        assert_eq!(reset_secs, epoch_secs(reset_at));
        // A whole second may elapse between building `reset_at` and the wait
        // computation, which shaves up to one second off the observed value.
        assert!(
            (3601..=3603).contains(&wait_secs),
            "unexpected wait_secs {wait_secs}"
        );

        assert_eq!(count_rate_limited(&msgs), 1);
        assert_eq!(count_rate_limit_resumed(&msgs), 1);
        assert_eq!(count_retry(&msgs), 0, "a wait is not a backoff retry");

        let limited_idx = msgs
            .iter()
            .position(|m| matches!(&m.msg, Message::LLMRateLimited { .. }))
            .expect("expected LLMRateLimited");
        let resumed_idx = msgs
            .iter()
            .position(|m| matches!(&m.msg, Message::LLMRateLimitResumed {}))
            .expect("expected LLMRateLimitResumed");
        let recovered_idx = chunk_index(&msgs, "Recovered").expect("expected 'Recovered' chunk");
        assert!(
            limited_idx < resumed_idx && resumed_idx < recovered_idx,
            "expected rate-limited -> resumed -> recovered, got {limited_idx}, {resumed_idx}, {recovered_idx}"
        );

        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }))
            .expect("expected AssistantMessageEnd");
        match &end.msg {
            Message::AssistantMessageEnd { end_status, .. } => {
                assert_eq!(*end_status, MessageEndStatus::Succeeded);
            }
            _ => unreachable!(),
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: rate limit whose reset already passed waits the floor only
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn rate_limited_past_reset_waits_minimum_then_succeeds() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let reset_at = SystemTime::now() - Duration::from_secs(60);
        let mock = MockLlm::new(vec![
            rate_limited_response("limit already reset", Some(reset_at)),
            successful_response("Recovered"),
        ]);

        let msgs = drive_conversation_paused(mock, rate_limit_options(2), dir.path(), 1).await?;

        let (reason, reset_secs, wait_secs) =
            first_rate_limited(&msgs).expect("expected LLMRateLimited");
        assert_eq!(reason, "limit already reset");
        assert_eq!(reset_secs, epoch_secs(reset_at));
        // Floor 1s + margin 2s + jitter < 2s, truncated to whole seconds.
        assert!(
            (3..=4).contains(&wait_secs),
            "unexpected wait_secs {wait_secs}"
        );

        assert_eq!(count_rate_limit_resumed(&msgs), 1);
        assert_eq!(count_retry(&msgs), 0);
        assert!(
            chunk_index(&msgs, "Recovered").is_some(),
            "the retry after the wait must succeed"
        );

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: a wait spends exactly one retry attempt
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn rate_limited_wait_spends_one_attempt() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        let reset_at = SystemTime::now() + Duration::from_secs(3600);
        let mock = MockLlm::new(vec![
            rate_limited_response("first limit", Some(reset_at)),
            rate_limited_response("second limit", Some(reset_at)),
        ]);

        let msgs = drive_conversation_paused(mock, rate_limit_options(1), dir.path(), 1).await?;

        assert_eq!(
            count_rate_limited(&msgs),
            1,
            "the second limit must not wait again: the budget is spent"
        );
        assert_eq!(count_rate_limit_resumed(&msgs), 1);
        assert_eq!(count_retry(&msgs), 0);

        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }))
            .expect("expected AssistantMessageEnd");
        match &end.msg {
            Message::AssistantMessageEnd {
                end_status, error, ..
            } => {
                assert_eq!(*end_status, MessageEndStatus::Failed);
                assert_eq!(error.as_deref(), Some("second limit"));
            }
            _ => unreachable!(),
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: client without a reset schedule -> normal backoff retry
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn rate_limited_client_without_a_reset_schedule_uses_backoff_retry() -> anyhow::Result<()>
    {
        use crate::conversation::Message;
        let dir = TestDir::new("conversation");
        let reset_at = SystemTime::now() + Duration::from_secs(3600);
        let mock = MockLlm::new(vec![
            rate_limited_response("rate limited by provider", Some(reset_at)),
            successful_response("Recovered"),
        ])
        .without_rate_limit_wait();

        let msgs = drive_conversation_paused(mock, rate_limit_options(1), dir.path(), 1).await?;

        assert_eq!(
            count_rate_limited(&msgs),
            0,
            "an API-key client must not block for hours"
        );
        assert_eq!(count_rate_limit_resumed(&msgs), 0);
        assert_eq!(count_retry(&msgs), 1);
        assert!(chunk_index(&msgs, "Recovered").is_some());

        let has_reason = msgs.iter().any(|m| {
            matches!(&m.msg, Message::LLMRetry { reason, .. } if reason == "rate limited by provider")
        });
        assert!(has_reason, "LLMRetry must carry the provider reason");

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: max_retries = 0 -> no wait, immediate failure
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn rate_limited_max_retries_zero_fails_immediately() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        let reset_at = SystemTime::now() + Duration::from_secs(3600);
        let mock = MockLlm::new(vec![rate_limited_response(
            "too many requests",
            Some(reset_at),
        )]);

        let msgs = drive_conversation_paused(mock, rate_limit_options(0), dir.path(), 1).await?;

        assert_eq!(count_rate_limited(&msgs), 0);
        assert_eq!(count_rate_limit_resumed(&msgs), 0);
        assert_eq!(count_retry(&msgs), 0);

        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }))
            .expect("expected AssistantMessageEnd");
        match &end.msg {
            Message::AssistantMessageEnd {
                end_status, error, ..
            } => {
                assert_eq!(*end_status, MessageEndStatus::Failed);
                assert_eq!(error.as_deref(), Some("too many requests"));
            }
            _ => unreachable!(),
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: partial content then rate limit -> failure, no wait
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn rate_limited_after_partial_content_fails_without_wait() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        let reset_at = SystemTime::now() + Duration::from_secs(3600);
        let mock = MockLlm::new(vec![MockResponse::Events(vec![
            LLMEvent::TextDelta("Partial".to_string()),
            LLMEvent::RateLimited {
                message: "rate limited".to_string(),
                reset_at: Some(reset_at),
            },
        ])]);

        let msgs = drive_conversation_paused(mock, rate_limit_options(2), dir.path(), 1).await?;

        assert!(
            chunk_index(&msgs, "Partial").is_some(),
            "expected the 'Partial' chunk"
        );
        assert_eq!(
            count_rate_limited(&msgs),
            0,
            "retrying would duplicate output"
        );
        assert_eq!(count_rate_limit_resumed(&msgs), 0);
        assert_eq!(count_retry(&msgs), 0);

        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }))
            .expect("expected AssistantMessageEnd");
        match &end.msg {
            Message::AssistantMessageEnd {
                end_status, error, ..
            } => {
                assert_eq!(*end_status, MessageEndStatus::Failed);
                assert_eq!(error.as_deref(), Some("rate limited"));
            }
            _ => unreachable!(),
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: unknown reset -> normal backoff retry
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn rate_limited_unknown_reset_uses_backoff_retry() -> anyhow::Result<()> {
        use crate::conversation::Message;
        let dir = TestDir::new("conversation");
        let mock = MockLlm::new(vec![
            rate_limited_response("rate limited, reset unknown", None),
            successful_response("Recovered"),
        ]);

        let msgs = drive_conversation_paused(mock, rate_limit_options(2), dir.path(), 1).await?;

        assert_eq!(count_rate_limited(&msgs), 0, "no reset, so no wait");
        assert_eq!(count_rate_limit_resumed(&msgs), 0);
        assert_eq!(count_retry(&msgs), 1);

        let has_reason = msgs.iter().any(|m| {
            matches!(&m.msg, Message::LLMRetry { attempt, reason, .. }
                if *attempt == 1 && reason == "rate limited, reset unknown")
        });
        assert!(has_reason, "LLMRetry must carry the provider reason");
        assert!(chunk_index(&msgs, "Recovered").is_some());

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: cancellation during the wait
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn rate_limited_cancel_during_wait_ends_cancelled() -> anyhow::Result<()> {
        use crate::conversation::{BroadcastMessage, Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        let reset_at = SystemTime::now() + Duration::from_secs(3600);
        let mock = MockLlm::new(vec![
            rate_limited_response("rate limited by provider", Some(reset_at)),
            successful_response("Recovered"),
        ]);

        let permissions_file = dir.path().join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);
        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(mock),
            "test-model",
            vec![],
            rate_limit_options(2),
            options(Some(dir.path().to_path_buf())),
        )?;

        let mut stream = client.subscribe();
        client.send_chat("Hello").await?;

        let mut messages: Vec<Arc<BroadcastMessage>> = Vec::new();
        let deadline = tokio::time::sleep(Duration::from_secs(30 * 24 * 3600));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                msg = stream.next() => {
                    match msg {
                        Some(Ok(m)) => {
                            let is_limited =
                                matches!(&m.msg, Message::LLMRateLimited { .. });
                            let is_end =
                                matches!(&m.msg, Message::AssistantMessageEnd { .. });
                            messages.push(m);
                            if is_limited {
                                client.cancel();
                            }
                            if is_end {
                                break;
                            }
                        }
                        Some(Err(BroadcastStreamRecvError::Lagged(_))) => continue,
                        None => break,
                    }
                }
                _ = &mut deadline => break,
            }
        }

        assert_eq!(count_rate_limited(&messages), 1);
        assert_eq!(
            count_rate_limit_resumed(&messages),
            0,
            "a cancelled wait must not broadcast LLMRateLimitResumed"
        );
        assert_eq!(count_retry(&messages), 0);
        assert_eq!(
            chunk_index(&messages, "Recovered"),
            None,
            "no request may be issued after the cancel"
        );

        let end = messages
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }))
            .expect("expected AssistantMessageEnd");
        match &end.msg {
            Message::AssistantMessageEnd { end_status, .. } => {
                assert_eq!(*end_status, MessageEndStatus::Cancelled);
            }
            _ => unreachable!(),
        }

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: a successful turn restores the retry budget for the next turn
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn rate_limited_wait_does_not_consume_next_turn_budget() -> anyhow::Result<()> {
        use crate::conversation::Message;
        let dir = TestDir::new("conversation");
        let reset_soon = || SystemTime::now() + Duration::from_secs(600);
        let mock = MockLlm::new(vec![
            rate_limited_response("first", Some(reset_soon())),
            successful_response("first answer"),
            rate_limited_response("second", Some(reset_soon())),
            successful_response("second answer"),
        ]);

        let msgs = drive_conversation_paused(mock, rate_limit_options(1), dir.path(), 2).await?;

        // `(waits, resumed)` per assistant turn: both turns get to wait, so the
        // retry budget of the second turn cannot have been spent by the first.
        let mut per_turn: Vec<(usize, usize)> = Vec::new();
        let (mut waits, mut resumed) = (0usize, 0usize);
        for m in &msgs {
            match &m.msg {
                Message::LLMRateLimited { .. } => waits += 1,
                Message::LLMRateLimitResumed {} => resumed += 1,
                Message::AssistantMessageEnd { .. } => {
                    per_turn.push((waits, resumed));
                    (waits, resumed) = (0, 0);
                }
                _ => {}
            }
        }
        assert_eq!(per_turn, vec![(1, 1), (1, 1)]);

        let texts: Vec<&str> = msgs
            .iter()
            .filter_map(|m| match &m.msg {
                Message::AssistantMessageChunk { content } => Some(content.as_ref().as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["first answer", "second answer"]);

        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: no limit wait -> the request goes out, one cached check
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn token_limit_absent_wait_sends_request() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let mock = MockLlm::new(vec![successful_response("Sent")]);
        let handle = mock.clone();

        let msgs = drive_conversation_paused(mock, rate_limit_options(2), dir.path(), 1).await?;

        assert_eq!(count_rate_limited(&msgs), 0);
        assert_eq!(count_rate_limit_resumed(&msgs), 0);
        assert!(
            chunk_index(&msgs, "Sent").is_some(),
            "the request must go out"
        );
        assert_eq!(
            handle.limit_checks(),
            vec![false],
            "the first check reads the cached usage"
        );
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: usage at the limit waits, then the request goes out
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn token_limit_usage_at_the_limit_waits_then_succeeds() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus, RateLimitKind};
        let dir = TestDir::new("conversation");
        let wait = token_limit_wait(80, 80, 3600);
        let reset_at = wait.reset_at;
        // A limit wait is not gated by the retry budget.
        let mock = MockLlm::new(vec![successful_response("Recovered")])
            .with_usage_limit_waits(vec![Some(wait)]);
        let handle = mock.clone();

        let msgs = drive_conversation_paused(mock, rate_limit_options(0), dir.path(), 1).await?;

        let (reason, reset_secs, wait_secs) =
            first_rate_limited(&msgs).expect("expected LLMRateLimited");
        assert_eq!(reason, "token usage 80% is at or above the limit 80%");
        assert_eq!(reset_secs, epoch_secs(reset_at));
        assert!(
            (3601..=3603).contains(&wait_secs),
            "unexpected wait_secs {wait_secs}"
        );
        assert_eq!(
            rate_limit_kinds(&msgs),
            vec![(RateLimitKind::TokenLimit, Some(80), Some(80))]
        );
        assert_eq!(count_rate_limited(&msgs), 1);
        assert_eq!(count_rate_limit_resumed(&msgs), 1);
        assert_eq!(count_retry(&msgs), 0, "a wait is not a backoff retry");
        assert_eq!(
            handle.limit_checks(),
            vec![false, true],
            "the re-check after the wait reads new usage"
        );

        let limited_idx = msgs
            .iter()
            .position(|m| matches!(&m.msg, Message::LLMRateLimited { .. }))
            .expect("expected LLMRateLimited");
        let resumed_idx = msgs
            .iter()
            .position(|m| matches!(&m.msg, Message::LLMRateLimitResumed {}))
            .expect("expected LLMRateLimitResumed");
        let recovered_idx = chunk_index(&msgs, "Recovered").expect("expected 'Recovered' chunk");
        assert!(
            limited_idx < resumed_idx && resumed_idx < recovered_idx,
            "expected limited -> resumed -> recovered, got {limited_idx}, {resumed_idx}, {recovered_idx}"
        );

        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }))
            .expect("expected AssistantMessageEnd");
        match &end.msg {
            Message::AssistantMessageEnd { end_status, .. } => {
                assert_eq!(*end_status, MessageEndStatus::Succeeded);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: usage above the limit waits
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn token_limit_usage_above_the_limit_waits() -> anyhow::Result<()> {
        use crate::conversation::RateLimitKind;
        let dir = TestDir::new("conversation");
        let wait = token_limit_wait(80, 85, 600);
        let reset_at = wait.reset_at;
        let mock = MockLlm::new(vec![successful_response("Recovered")])
            .with_usage_limit_waits(vec![Some(wait)]);

        let msgs = drive_conversation_paused(mock, rate_limit_options(2), dir.path(), 1).await?;

        let (reason, reset_secs, _) = first_rate_limited(&msgs).expect("expected LLMRateLimited");
        assert_eq!(reason, "token usage 85% is at or above the limit 80%");
        assert_eq!(reset_secs, epoch_secs(reset_at));
        assert_eq!(
            rate_limit_kinds(&msgs),
            vec![(RateLimitKind::TokenLimit, Some(80), Some(85))]
        );
        assert!(chunk_index(&msgs, "Recovered").is_some());
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: a re-check that is still over the limit waits again
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn token_limit_recheck_still_over_the_limit_waits_again() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let mock =
            MockLlm::new(vec![successful_response("Recovered")]).with_usage_limit_waits(vec![
                Some(token_limit_wait(80, 85, 600)),
                Some(token_limit_wait(80, 90, 1200)),
                None,
            ]);
        let handle = mock.clone();

        let msgs = drive_conversation_paused(mock, rate_limit_options(2), dir.path(), 1).await?;

        let reasons: Vec<String> = msgs
            .iter()
            .filter_map(|m| match &m.msg {
                crate::conversation::Message::LLMRateLimited { reason, .. } => Some(reason.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasons,
            vec![
                "token usage 85% is at or above the limit 80%".to_string(),
                "token usage 90% is at or above the limit 80%".to_string(),
            ]
        );
        assert_eq!(count_rate_limited(&msgs), 2);
        assert_eq!(count_rate_limit_resumed(&msgs), 2);
        assert_eq!(
            handle.limit_checks(),
            vec![false, true, true],
            "every check after a wait reads new usage"
        );
        assert!(chunk_index(&msgs, "Recovered").is_some());
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: a limit wait spends no retry attempt
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn token_limit_wait_spends_no_attempt() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        let mock = MockLlm::new(vec![
            MockResponse::Events(vec![LLMEvent::Error("transient failure".to_string())]),
            successful_response("Recovered"),
        ])
        .with_usage_limit_waits(vec![Some(token_limit_wait(80, 85, 60))]);
        let handle = mock.clone();

        let msgs = drive_conversation_paused(mock, rate_limit_options(1), dir.path(), 1).await?;

        assert_eq!(count_rate_limited(&msgs), 1);
        assert_eq!(count_rate_limit_resumed(&msgs), 1);
        assert_eq!(
            count_retry(&msgs),
            1,
            "the later transient failure still gets the retry budget"
        );
        assert!(
            msgs.iter().any(|m| matches!(
                &m.msg,
                Message::LLMRetry {
                    attempt: 1,
                    max_retries: 1,
                    ..
                }
            )),
            "expected the only retry attempt"
        );
        assert_eq!(
            handle.limit_checks(),
            vec![false, true, false],
            "each attempt checks the limit, and only the re-check is fresh"
        );
        assert!(chunk_index(&msgs, "Recovered").is_some());

        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }))
            .expect("expected AssistantMessageEnd");
        match &end.msg {
            Message::AssistantMessageEnd { end_status, .. } => {
                assert_eq!(*end_status, MessageEndStatus::Succeeded);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: cancellation during a limit wait
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn token_limit_cancel_during_wait_ends_cancelled() -> anyhow::Result<()> {
        use crate::conversation::{BroadcastMessage, Message, MessageEndStatus, RateLimitKind};
        let dir = TestDir::new("conversation");
        let mock = MockLlm::new(vec![successful_response("Recovered")])
            .with_usage_limit_waits(vec![Some(token_limit_wait(80, 85, 3600))]);

        let permissions_file = dir.path().join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);
        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(mock),
            "test-model",
            vec![],
            rate_limit_options(2),
            options(Some(dir.path().to_path_buf())),
        )?;

        let mut stream = client.subscribe();
        client.send_chat("Hello").await?;

        let mut messages: Vec<Arc<BroadcastMessage>> = Vec::new();
        let deadline = tokio::time::sleep(Duration::from_secs(30 * 24 * 3600));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                msg = stream.next() => {
                    match msg {
                        Some(Ok(m)) => {
                            let is_limited = matches!(&m.msg, Message::LLMRateLimited { .. });
                            let is_end = matches!(&m.msg, Message::AssistantMessageEnd { .. });
                            messages.push(m);
                            if is_limited {
                                client.cancel();
                            }
                            if is_end {
                                break;
                            }
                        }
                        Some(Err(BroadcastStreamRecvError::Lagged(_))) => continue,
                        None => break,
                    }
                }
                _ = &mut deadline => break,
            }
        }

        assert_eq!(
            rate_limit_kinds(&messages),
            vec![(RateLimitKind::TokenLimit, Some(80), Some(85))]
        );
        assert_eq!(
            count_rate_limit_resumed(&messages),
            0,
            "a cancelled wait must not broadcast LLMRateLimitResumed"
        );
        assert_eq!(count_retry(&messages), 0);
        assert_eq!(
            chunk_index(&messages, "Recovered"),
            None,
            "no request may be issued after the cancel"
        );

        let end = messages
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }))
            .expect("expected AssistantMessageEnd");
        match &end.msg {
            Message::AssistantMessageEnd { end_status, .. } => {
                assert_eq!(*end_status, MessageEndStatus::Cancelled);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: cancellation during the usage limit lookup
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn token_limit_cancel_during_lookup_ends_cancelled() -> anyhow::Result<()> {
        use crate::conversation::{BroadcastMessage, Message, MessageEndStatus};
        let dir = TestDir::new("conversation");
        let mock =
            MockLlm::new(vec![successful_response("Recovered")]).with_stalled_usage_limit_wait();
        let handle = mock.clone();

        let permissions_file = dir.path().join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);
        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(mock),
            "test-model",
            vec![],
            rate_limit_options(2),
            options(Some(dir.path().to_path_buf())),
        )?;

        let mut stream = client.subscribe();
        client.send_chat("Hello").await?;

        let mut messages: Vec<Arc<BroadcastMessage>> = Vec::new();
        let deadline = tokio::time::sleep(Duration::from_secs(30 * 24 * 3600));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                msg = stream.next() => {
                    match msg {
                        Some(Ok(m)) => {
                            let is_start = matches!(&m.msg, Message::AssistantMessageStart { .. });
                            let is_end = matches!(&m.msg, Message::AssistantMessageEnd { .. });
                            messages.push(m);
                            if is_start {
                                client.cancel();
                            }
                            if is_end {
                                break;
                            }
                        }
                        Some(Err(BroadcastStreamRecvError::Lagged(_))) => continue,
                        None => break,
                    }
                }
                _ = &mut deadline => break,
            }
        }

        assert_eq!(
            handle.chat_calls(),
            0,
            "no request may be issued while the usage lookup is pending"
        );
        assert_eq!(
            handle.limit_checks(),
            vec![false],
            "the first check reads the cached usage"
        );

        let end = messages
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }))
            .expect("expected AssistantMessageEnd");
        match &end.msg {
            Message::AssistantMessageEnd { end_status, .. } => {
                assert_eq!(*end_status, MessageEndStatus::Cancelled);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: a limit change ends the wait and the new limit allows the request
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn token_limit_wait_ends_when_the_limit_changes() -> anyhow::Result<()> {
        use crate::conversation::{Message, MessageEndStatus, RateLimitKind};
        let dir = TestDir::new("conversation");
        let mock = MockLlm::new(vec![successful_response("Recovered")])
            .with_usage_limit_waits(vec![Some(token_limit_wait(80, 85, 3600)), None]);
        let handle = mock.clone();
        let react_handle = mock.clone();

        let msgs = drive_conversation_reacting(mock, rate_limit_options(2), dir.path(), |msg| {
            if matches!(msg, Message::LLMRateLimited { .. }) {
                react_handle.notify_limit_change();
            }
        })
        .await?;

        assert_eq!(
            rate_limit_kinds(&msgs),
            vec![(RateLimitKind::TokenLimit, Some(80), Some(85))],
            "the wait starts with the scripted limit"
        );
        assert_eq!(
            count_rate_limit_resumed(&msgs),
            1,
            "the limit change ends the wait and broadcasts the resumed event once"
        );
        assert!(
            chunk_index(&msgs, "Recovered").is_some(),
            "the request goes out once the new limit allows it"
        );
        assert_eq!(
            handle.limit_checks(),
            vec![false, false],
            "the re-check after a limit change reuses the cached usage snapshot"
        );

        let end = msgs
            .iter()
            .find(|m| matches!(&m.msg, Message::AssistantMessageEnd { .. }))
            .expect("expected AssistantMessageEnd");
        match &end.msg {
            Message::AssistantMessageEnd { end_status, .. } => {
                assert_eq!(*end_status, MessageEndStatus::Succeeded);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: a limit change to a limit that still blocks waits again
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn token_limit_new_limit_that_still_blocks_waits_again() -> anyhow::Result<()> {
        use crate::conversation::{Message, RateLimitKind};
        let dir = TestDir::new("conversation");
        let mock =
            MockLlm::new(vec![successful_response("Recovered")]).with_usage_limit_waits(vec![
                Some(token_limit_wait(80, 85, 3600)),
                Some(token_limit_wait(90, 95, 7200)),
                None,
            ]);
        let handle = mock.clone();
        let react_handle = mock.clone();

        let msgs = drive_conversation_reacting(mock, rate_limit_options(2), dir.path(), |msg| {
            if matches!(msg, Message::LLMRateLimited { .. }) {
                react_handle.notify_limit_change();
            }
        })
        .await?;

        let reasons: Vec<String> = msgs
            .iter()
            .filter_map(|m| match &m.msg {
                Message::LLMRateLimited { reason, .. } => Some(reason.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasons,
            vec![
                "token usage 85% is at or above the limit 80%".to_string(),
                "token usage 95% is at or above the limit 90%".to_string(),
            ]
        );
        assert_eq!(
            rate_limit_kinds(&msgs),
            vec![
                (RateLimitKind::TokenLimit, Some(80), Some(85)),
                (RateLimitKind::TokenLimit, Some(90), Some(95)),
            ]
        );
        assert_eq!(count_rate_limited(&msgs), 2);
        assert_eq!(count_rate_limit_resumed(&msgs), 2);
        assert_eq!(
            handle.limit_checks(),
            vec![false, false, false],
            "the re-check of each new limit reuses the cached usage snapshot"
        );
        assert!(chunk_index(&msgs, "Recovered").is_some());
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: a limit change does not shorten a provider rate-limit wait
    // ----------------------------------------------------------------
    #[tokio::test(start_paused = true)]
    async fn provider_rate_limit_wait_ignores_a_limit_change() -> anyhow::Result<()> {
        use crate::conversation::{Message, RateLimitKind};
        let dir = TestDir::new("conversation");
        let reset_at = SystemTime::now() + Duration::from_secs(3);
        let mock = MockLlm::new(vec![
            rate_limited_response("rate limited by provider", Some(reset_at)),
            successful_response("Recovered"),
        ]);
        let react_handle = mock.clone();
        let started = tokio::time::Instant::now();

        let msgs = drive_conversation_reacting(mock, rate_limit_options(2), dir.path(), |msg| {
            if matches!(msg, Message::LLMRateLimited { .. }) {
                react_handle.notify_limit_change();
            }
        })
        .await?;

        assert_eq!(
            rate_limit_kinds(&msgs),
            vec![(RateLimitKind::Provider, None, None)],
            "a limit change adds no token-limit wait"
        );
        assert_eq!(count_rate_limited(&msgs), 1);
        assert_eq!(count_rate_limit_resumed(&msgs), 1);
        assert!(chunk_index(&msgs, "Recovered").is_some());
        assert!(
            started.elapsed() >= Duration::from_secs(3),
            "the provider wait ends at its reset, not at the limit change"
        );
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: BroadcastMessage envelope serde round-trip
    // ----------------------------------------------------------------
    #[test]
    fn broadcast_message_serde_roundtrip() -> anyhow::Result<()> {
        use crate::conversation::{BroadcastMessage, Message, MessageEndStatus, UniqueId};
        // UniqueId has no public constructor by design; serde deserialization
        // (reading persisted events) is the sanctioned way to obtain one.
        let uid = |n: i64| -> anyhow::Result<UniqueId> {
            Ok(serde_json::from_value::<UniqueId>(serde_json::json!(n))?)
        };
        let envelopes = vec![
            BroadcastMessage {
                id: uid(7)?,
                msg: Message::UserMessage {
                    created_at: 123,
                    content: Arc::new("hello".to_string()),
                    media_filenames: vec!["uuid.png".to_string()],
                },
            },
            // Empty struct variants must survive the envelope round trip too.
            BroadcastMessage {
                id: uid(8)?,
                msg: Message::ConversationSaved {},
            },
            BroadcastMessage {
                id: uid(9)?,
                msg: Message::PermissionUpdated {},
            },
            // A large epoch-prefixed id round-trips exactly (i64).
            BroadcastMessage {
                id: uid((1i64 << 32) | 10)?,
                msg: Message::AssistantMessageEnd {
                    end_status: MessageEndStatus::Succeeded,
                    error: None,
                    input_tokens: 1,
                    output_tokens: 2,
                    reasoning_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    aggregate_input_tokens: 1,
                    aggregate_output_tokens: 2,
                    aggregate_cache_creation_tokens: 0,
                    aggregate_cache_read_tokens: 0,
                    tool_call_count: 0,
                },
            },
        ];
        for envelope in envelopes {
            let json = serde_json::to_string(&envelope)?;
            let parsed: BroadcastMessage = serde_json::from_str(&json)?;
            let json2 = serde_json::to_string(&parsed)?;
            assert_eq!(json, json2);
        }
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: legacy Message JSON (with msg_id) still parses as Message
    // ----------------------------------------------------------------
    #[test]
    fn legacy_message_json_still_parses() -> anyhow::Result<()> {
        use crate::conversation::Message;
        let legacy = r#"{"UserMessage": {"msg_id": 7, "created_at": 123, "content": "hi", "media_filenames": ["uuid.png"]}}"#;
        let msg: Message = serde_json::from_str(legacy)?;
        match msg {
            Message::UserMessage {
                created_at,
                content,
                media_filenames,
            } => {
                assert_eq!(created_at, 123);
                assert_eq!(content.as_str(), "hi");
                assert_eq!(media_filenames, vec!["uuid.png".to_string()]);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    // ----------------------------------------------------------------
    // Test: broadcast ids are unique (never repeated), stream order matches
    // the replay order from get_messages()
    //
    // Ids are NOT contiguous and NOT ordered: they are minted with a Relaxed
    // atomic under concurrent workers, so the order in the stream may differ
    // from minting order. Only uniqueness is guaranteed (plan section 2.1).
    // ----------------------------------------------------------------
    #[tokio::test]
    async fn broadcast_ids_are_unique_and_match_replay_order() -> anyhow::Result<()> {
        use crate::conversation::{BroadcastMessage, Message, SystemMessageLevel};
        use std::collections::HashSet;
        let client = Arc::new(conversation_client_for_test());
        let mut stream = client.subscribe();

        let tasks_per_worker = 25usize;
        let workers = 4usize;
        let total = tasks_per_worker * workers;

        // Spawn several workers broadcasting concurrently.
        let mut tasks = Vec::new();
        for w in 0..workers {
            let client = Arc::clone(&client);
            tasks.push(tokio::spawn(async move {
                for i in 0..tasks_per_worker {
                    let n = (w * tasks_per_worker + i) as u64;
                    client.notify_msg(Message::SystemMessage {
                        created_at: n,
                        level: SystemMessageLevel::Info,
                        message: format!("worker-{w}-msg-{n}"),
                    })?;
                }
                anyhow::Ok(())
            }));
        }

        // Collect everything the stream yields while the workers broadcast.
        let mut received: Vec<Arc<BroadcastMessage>> = Vec::new();
        while received.len() < total {
            match stream.next().await {
                Some(Ok(env)) => received.push(env),
                Some(Err(_)) => continue,
                None => break,
            }
        }
        for task in tasks {
            task.await??;
        }

        assert_eq!(
            received.len(),
            total,
            "stream should yield exactly {total} messages"
        );

        // (a) ids are unique, all in epoch 0 (< 2^32 for conversation_client_for_test), and
        // each envelope's payload matches its created_at (distinct payloads).
        let mut seen: HashSet<i64> = HashSet::new();
        for env in &received {
            let id = env.id.as_i64();
            assert!(
                (0..(1 << 32)).contains(&id),
                "conversation_client_for_test uses epoch 0, so ids must be in [0, 2^32), got {id}"
            );
            assert!(seen.insert(id), "id {id} minted twice");
            match &env.msg {
                Message::SystemMessage {
                    created_at,
                    message,
                    ..
                } => {
                    assert_eq!(
                        message,
                        &format!(
                            "worker-{}-msg-{created_at}",
                            created_at / tasks_per_worker as u64
                        )
                    );
                }
                _ => unreachable!(),
            }
        }

        // (b) get_messages() afterwards yields the same ids in the same order
        let replay = client.get_messages();
        assert_eq!(replay.len(), total);
        let received_ids: Vec<i64> = received.iter().map(|env| env.id.as_i64()).collect();
        let replay_ids: Vec<i64> = replay.iter().map(|env| env.id.as_i64()).collect();
        assert_eq!(
            received_ids, replay_ids,
            "replay order must match stream order"
        );

        Ok(())
    }

    // ======== UniqueId / UniqueIdGenerator (epoch-prefixed ids) ========

    #[test]
    fn unique_id_serde_roundtrip_as_json_number() -> anyhow::Result<()> {
        use crate::conversation::UniqueId;
        // UniqueId serializes as a plain JSON number (wire shape unchanged).
        let id: UniqueId = serde_json::from_str("7")?;
        assert_eq!(id.as_i64(), 7);
        assert_eq!(id.to_string(), "7");
        assert_eq!(serde_json::to_string(&id)?, "7");

        // A large epoch-prefixed id round-trips exactly (i64).
        let big: UniqueId = serde_json::from_str("4294967298")?; // epoch 1, counter 2
        assert_eq!(big.as_i64(), (1i64 << 32) | 2);
        assert_eq!(serde_json::to_string(&big)?, "4294967298");

        // Comparisons are on the raw value.
        assert!(id < big);
        assert_ne!(id, big);
        Ok(())
    }

    #[test]
    fn unique_id_generator_none_dir_is_epoch_zero() -> anyhow::Result<()> {
        use crate::conversation::UniqueIdGenerator;
        let generator = UniqueIdGenerator::new(None)?;
        assert_eq!(generator.epoch(), 0);
        for _ in 0..5 {
            let id = generator.get_unique_id();
            assert!(id.as_i64() < (1 << 32), "epoch 0 ids must be < 2^32");
        }
        Ok(())
    }

    #[test]
    fn unique_id_generator_creates_epoch_file_on_first_run() -> anyhow::Result<()> {
        use crate::conversation::UniqueIdGenerator;
        let dir = TestDir::new("conversation");

        let generator = UniqueIdGenerator::new(Some(dir.path()))?;
        assert_eq!(
            generator.epoch(),
            1,
            "new conversation (no epoch file) starts at epoch 1"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("msg-id-epoch"))?,
            "1\n"
        );
        // No leftover tmp file after the tmp+rename protocol.
        assert!(!dir.path().join("msg-id-epoch.tmp").exists());

        let ids: Vec<i64> = (0..3).map(|_| generator.get_unique_id().as_i64()).collect();
        assert!(
            ids.iter().all(|&id| id >= (1 << 32)),
            "epoch 1 ids must be >= 2^32"
        );
        Ok(())
    }

    #[test]
    fn resume_twice_bumps_epochs_and_never_repeats_ids() -> anyhow::Result<()> {
        use crate::conversation::UniqueIdGenerator;
        let dir = TestDir::new("conversation");

        // Run 1: new conversation -> epoch 1.
        let gen1 = UniqueIdGenerator::new(Some(dir.path()))?;
        assert_eq!(gen1.epoch(), 1);
        let ids1: Vec<i64> = (0..3).map(|_| gen1.get_unique_id().as_i64()).collect();

        // Run 2: first resume -> epoch 2.
        let gen2 = UniqueIdGenerator::new(Some(dir.path()))?;
        assert_eq!(gen2.epoch(), 2);
        let ids2: Vec<i64> = (0..3).map(|_| gen2.get_unique_id().as_i64()).collect();

        // Run 3: second resume -> epoch 3.
        let gen3 = UniqueIdGenerator::new(Some(dir.path()))?;
        assert_eq!(gen3.epoch(), 3);
        let ids3: Vec<i64> = (0..3).map(|_| gen3.get_unique_id().as_i64()).collect();

        // The epoch file now durably reads 3.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("msg-id-epoch"))?,
            "3\n"
        );

        let mut all = ids1.clone();
        all.extend(ids2.iter().copied());
        all.extend(ids3.iter().copied());
        let unique: std::collections::HashSet<i64> = all.iter().copied().collect();
        assert_eq!(
            unique.len(),
            all.len(),
            "ids must never repeat across epochs"
        );
        assert!(
            all.iter().all(|&id| id >= (1 << 32)),
            "every minted id must be in epoch 1+"
        );
        Ok(())
    }

    #[test]
    fn legacy_session_without_epoch_file_resumes_to_epoch_1() -> anyhow::Result<()> {
        use crate::conversation::UniqueIdGenerator;
        let dir = TestDir::new("conversation");
        // Legacy session: old i32 ids persisted, no msg-id-epoch file.
        let old_ids: Vec<i64> = vec![0, 1, 2, 1_000_000]; // all < 2^32

        let generator = UniqueIdGenerator::new(Some(dir.path()))?;
        assert_eq!(
            generator.epoch(),
            1,
            "legacy (no epoch file) resumes to epoch 1"
        );

        let new_ids: Vec<i64> = (0..4).map(|_| generator.get_unique_id().as_i64()).collect();
        for &id in &new_ids {
            assert!(id >= (1 << 32), "new id {id} must be in epoch 1+");
            assert!(
                old_ids.iter().all(|&old| id > old),
                "new id {id} must exceed every legacy id {old_ids:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn synthetic_stale_close_ids_never_collide_with_later_broadcasts() -> anyhow::Result<()> {
        use crate::conversation::{Message, SystemMessageLevel};
        let dir = TestDir::new("conversation");
        // Pre-bump the epoch file to simulate a session that has already
        // resumed several times (the file is the only thing that matters).
        std::fs::write(dir.path().join("msg-id-epoch"), "5\n")?;

        let permissions_file = dir.path().join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);
        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(MockLlm::new(vec![])),
            "test-model",
            vec![],
            ChatOptions::default(),
            options(Some(dir.path().to_path_buf())),
        )?;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("msg-id-epoch"))?,
            "6\n",
            "conversation start bumps the pre-written epoch 5 -> 6"
        );

        // Keep a live subscriber so notify_msg's broadcast send doesn't fail.
        let _stream = client.subscribe();

        // Synthetic stale-close events reserve ids directly from the
        // generator (the server's close_stale path) without broadcasting.
        let synthetic: Vec<i64> = (0..5).map(|_| client.get_unique_id().as_i64()).collect();

        // Later live broadcasts continue from the same counter.
        for i in 0..5 {
            client.notify_msg(Message::SystemMessage {
                created_at: i,
                level: SystemMessageLevel::Info,
                message: format!("live-{i}"),
            })?;
        }
        let live: Vec<i64> = client
            .get_messages()
            .iter()
            .map(|env| env.id.as_i64())
            .collect();

        let mut all = synthetic.clone();
        all.extend(live.iter().copied());
        let unique: std::collections::HashSet<i64> = all.iter().copied().collect();
        assert_eq!(
            unique.len(),
            all.len(),
            "no id may repeat, synthetic or live"
        );
        assert!(
            all.iter().all(|&id| id >= (6 << 32)),
            "every minted id must be in epoch 6"
        );
        Ok(())
    }

    #[test]
    fn crash_epoch_file_ahead_of_disk_skips_epoch_without_collision() -> anyhow::Result<()> {
        use crate::conversation::UniqueIdGenerator;
        let dir = TestDir::new("conversation");

        // Run 1: epoch 1, some ids are "written to disk".
        let gen1 = UniqueIdGenerator::new(Some(dir.path()))?;
        assert_eq!(gen1.epoch(), 1);
        let ids1: Vec<i64> = (0..3).map(|_| gen1.get_unique_id().as_i64()).collect();

        // Crash mid-run-2: the epoch file was durably bumped to 2 (step 3 of
        // the ordering protocol completed) but no epoch-2 events reached disk
        // (crash before the synthetic appends). Simulate by writing the epoch
        // file without appending any events.
        std::fs::write(dir.path().join("msg-id-epoch"), "2\n")?;

        // Next resume reads 2 -> uses epoch 3; epoch 2 is skipped, never
        // reused, so no id from run 1 can collide.
        let gen2 = UniqueIdGenerator::new(Some(dir.path()))?;
        assert_eq!(gen2.epoch(), 3, "epoch 2 must be skipped after the crash");
        let ids2: Vec<i64> = (0..3).map(|_| gen2.get_unique_id().as_i64()).collect();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("msg-id-epoch"))?,
            "3\n"
        );

        let mut all = ids1.clone();
        all.extend(ids2.iter().copied());
        let unique: std::collections::HashSet<i64> = all.iter().copied().collect();
        assert_eq!(unique.len(), all.len(), "no id may repeat across the crash");
        assert!(
            all.iter().all(|&id| id >= (1 << 32)),
            "all ids must be epoch-prefixed"
        );
        Ok(())
    }

    fn make_manager(dir: &Path) -> anyhow::Result<Arc<ConversationManager>> {
        let permissions_file = dir.join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        Ok(ConversationManager::new(permissions_file, None))
    }

    fn session_root_read_key(root: &Path) -> anyhow::Result<PermissionKey> {
        Ok(PermissionKey {
            tool: SCOPE_FILE_READ.to_string(),
            key: KEY_PATH.to_string(),
            value: tcode_encoding::path_to_str(&std::fs::canonicalize(root)?)?.to_string(),
        })
    }

    fn assert_session_root_read_only(
        manager: &ConversationManager,
        root: &Path,
    ) -> anyhow::Result<()> {
        let snapshot = manager.permission_manager().snapshot();
        assert_eq!(snapshot.session, vec![session_root_read_key(root)?]);
        assert!(snapshot.project.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn session_root_read_fresh_and_nested_creation_register_only_root() -> anyhow::Result<()>
    {
        let dir = TestDir::new("conversation");
        let session_dir = dir.path().join("custom-base/session");
        std::fs::create_dir_all(&session_dir)?;
        let manager = make_manager(dir.path())?;
        let (_, root_client) = manager.new_conversation_with_id(
            "root".to_string(),
            Box::new(MockLlm::new(vec![])),
            "test-model",
            vec![],
            ChatOptions::default(),
            options(Some(session_dir.clone())),
        )?;

        assert_session_root_read_only(&manager, &session_dir)?;
        assert!(session_dir.join("tool-logs").is_dir());
        assert_eq!(root_client.ids.epoch(), 1);
        let mut ids = HashSet::from([root_client.get_unique_id().as_i64()]);
        for (id, depth, child_dir) in [
            ("A", 1, session_dir.join("subagent-A")),
            ("B", 2, session_dir.join("subagent-A/subagent-B")),
            ("C", 1, session_dir.join("subagent-C")),
        ] {
            std::fs::create_dir_all(&child_dir)?;
            let (_, child_client) = manager.new_conversation_with_id(
                id.to_string(),
                Box::new(MockLlm::new(vec![])),
                "test-model",
                vec![],
                ChatOptions::default(),
                options_at(depth, Some(child_dir.clone())),
            )?;
            assert!(child_dir.join("tool-logs").is_dir());
            assert!(!child_dir.join("msg-id-epoch").exists());
            assert!(Arc::ptr_eq(&root_client.ids, &child_client.ids));
            assert!(ids.insert(child_client.get_unique_id().as_i64()));
            assert_session_root_read_only(&manager, &session_dir)?;
        }
        assert_eq!(
            std::fs::read_to_string(session_dir.join("msg-id-epoch"))?,
            "1\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("permissions.json"))?,
            "[]"
        );
        Ok(())
    }

    #[tokio::test]
    async fn session_root_read_resume_revocation_and_restart() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let session_dir = dir.path().join("session");
        let child_dir = session_dir.join("subagent-A");
        let nested_dir = child_dir.join("subagent-B");
        std::fs::create_dir_all(&nested_dir)?;
        let manager = make_manager(dir.path())?;
        let (_, root_client) = manager.resume_conversation(
            make_resume_state("root", 0, vec![]),
            Box::new(MockLlm::new(vec![])),
            vec![],
            options(Some(session_dir.clone())),
        )?;
        assert_session_root_read_only(&manager, &session_dir)?;
        manager.resume_conversation(
            make_resume_state("A", 1, vec![]),
            Box::new(MockLlm::new(vec![])),
            vec![],
            options(Some(child_dir)),
        )?;
        assert_session_root_read_only(&manager, &session_dir)?;

        manager
            .permission_manager()
            .revoke(&session_root_read_key(&session_dir)?)?;
        let (_, nested_client) = manager.new_conversation_with_id(
            "B".to_string(),
            Box::new(MockLlm::new(vec![])),
            "test-model",
            vec![],
            ChatOptions::default(),
            options_at(2, Some(nested_dir.clone())),
        )?;
        manager.resume_conversation(
            make_resume_state("B-resumed", 2, vec![]),
            Box::new(MockLlm::new(vec![])),
            vec![],
            options(Some(nested_dir)),
        )?;
        assert!(manager.permission_manager().snapshot().session.is_empty());
        assert!(Arc::ptr_eq(&root_client.ids, &nested_client.ids));
        assert_eq!(
            std::fs::read_to_string(session_dir.join("msg-id-epoch"))?,
            "1\n"
        );

        let restarted = ConversationManager::new(dir.path().join("permissions.json"), None);
        let (_, restarted_client) = restarted.resume_conversation(
            make_resume_state("root", 0, vec![]),
            Box::new(MockLlm::new(vec![])),
            vec![],
            options(Some(session_dir.clone())),
        )?;
        assert_session_root_read_only(&restarted, &session_dir)?;
        assert_eq!(restarted_client.ids.epoch(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn session_root_read_no_state_directory_initializes_without_grant() -> anyhow::Result<()>
    {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        let (_, root_client) = manager.new_conversation_with_id(
            "root".to_string(),
            Box::new(MockLlm::new(vec![])),
            "test-model",
            vec![],
            ChatOptions::default(),
            options(None),
        )?;
        manager.resume_conversation(
            make_resume_state("resumed", 0, vec![]),
            Box::new(MockLlm::new(vec![])),
            vec![],
            options(None),
        )?;
        assert!(manager.permission_manager().snapshot().session.is_empty());
        assert_eq!(root_client.ids.epoch(), 0);
        assert!(ConversationManager::make_session_dir(&None).is_none());

        let later_dir = dir.path().join("later-state");
        std::fs::create_dir_all(&later_dir)?;
        let (_, later_client) = manager.resume_conversation(
            make_resume_state("later", 1, vec![]),
            Box::new(MockLlm::new(vec![])),
            vec![],
            options(Some(later_dir.clone())),
        )?;
        assert!(manager.permission_manager().snapshot().session.is_empty());
        assert!(Arc::ptr_eq(&root_client.ids, &later_client.ids));
        assert!(!later_dir.join("msg-id-epoch").exists());
        assert!(later_dir.join("tool-logs").is_dir());
        Ok(())
    }

    #[tokio::test]
    async fn session_root_read_preserves_existing_session_and_project_grants() -> anyhow::Result<()>
    {
        let dir = TestDir::new("conversation");
        let session_dir = dir.path().join("session");
        let child_dir = session_dir.join("subagent-approved");
        std::fs::create_dir_all(&child_dir)?;
        let manager = make_manager(dir.path())?;
        let approved_child = session_root_read_key(&child_dir)?;
        let project_key = session_root_read_key(dir.path())?;
        manager
            .permission_manager()
            .add_permission(approved_child.clone(), PermissionScope::Session)?;
        manager
            .permission_manager()
            .add_permission(project_key.clone(), PermissionScope::Project)?;
        let project_file = dir.path().join("permissions.json");
        let persisted = std::fs::read(&project_file)?;

        manager.resume_conversation(
            make_resume_state("root", 0, vec![]),
            Box::new(MockLlm::new(vec![])),
            vec![],
            options(Some(session_dir.clone())),
        )?;
        let snapshot = manager.permission_manager().snapshot();
        assert_eq!(
            snapshot.session.into_iter().collect::<HashSet<_>>(),
            HashSet::from([approved_child, session_root_read_key(&session_dir)?])
        );
        assert_eq!(snapshot.project, vec![project_key]);
        assert_eq!(std::fs::read(project_file)?, persisted);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_root_read_symlinked_logs_do_not_grant_outside_targets() -> anyhow::Result<()> {
        use anyhow::Context;
        use std::os::unix::fs::symlink;

        let dir = TestDir::new("conversation");
        let actual_root = dir.path().join("actual-session");
        let session_dir = dir.path().join("session-alias");
        let actual_child = actual_root.join("subagent-A");
        let outside_root_logs = dir.path().join("outside/root-logs");
        let outside_child_logs = dir.path().join("outside/child-logs");
        std::fs::create_dir_all(&actual_child)?;
        std::fs::create_dir_all(&outside_root_logs)?;
        std::fs::create_dir_all(&outside_child_logs)?;
        symlink(&actual_root, &session_dir)?;
        symlink(&outside_root_logs, actual_root.join("tool-logs"))?;
        symlink(&outside_child_logs, actual_child.join("tool-logs"))?;
        let manager = make_manager(dir.path())?;
        for (id, depth, state_dir) in [
            ("root", 0, session_dir.clone()),
            ("A", 1, session_dir.join("subagent-A")),
        ] {
            manager.resume_conversation(
                make_resume_state(id, depth, vec![]),
                Box::new(MockLlm::new(vec![])),
                vec![],
                options(Some(state_dir.clone())),
            )?;
            let session = ConversationManager::make_session_dir(&Some(state_dir.clone()))
                .context("persisted conversation must keep its session directory")?;
            assert_eq!(session.tool_log_dir(), state_dir.join("tool-logs"));
            assert_eq!(session.media_dir(), state_dir.join("media"));
            assert!(session.tool_log_dir().is_dir());
            assert_session_root_read_only(&manager, &actual_root)?;
        }
        assert_ne!(
            session_root_read_key(&actual_root)?,
            session_root_read_key(&outside_root_logs)?
        );
        assert_ne!(
            session_root_read_key(&actual_root)?,
            session_root_read_key(&outside_child_logs)?
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_root_read_invalid_utf8_does_not_retry_or_bump_epoch() -> anyhow::Result<()> {
        use anyhow::Context;
        use std::os::unix::ffi::OsStringExt;

        let dir = TestDir::new("conversation");
        let session_dir = dir
            .path()
            .join(std::ffi::OsString::from_vec(b"session-\xff".to_vec()));
        std::fs::create_dir_all(&session_dir)?;
        let manager = make_manager(dir.path())?;
        let error = manager
            .resume_conversation(
                make_resume_state("root", 0, vec![]),
                Box::new(MockLlm::new(vec![])),
                vec![],
                options(Some(session_dir.clone())),
            )
            .err()
            .context("invalid UTF-8 root must fail explicitly")?;
        assert!(error.to_string().contains("path is not valid UTF-8"));
        assert_eq!(
            std::fs::read_to_string(session_dir.join("msg-id-epoch"))?,
            "1\n"
        );
        assert!(manager.permission_manager().snapshot().session.is_empty());

        let (_, client) = manager.resume_conversation(
            make_resume_state("root-retried", 0, vec![]),
            Box::new(MockLlm::new(vec![])),
            vec![],
            options(Some(session_dir.clone())),
        )?;
        let child_dir = session_dir.join("subagent-A");
        std::fs::create_dir_all(&child_dir)?;
        manager.resume_conversation(
            make_resume_state("A", 1, vec![]),
            Box::new(MockLlm::new(vec![])),
            vec![],
            options(Some(child_dir)),
        )?;
        assert_eq!(client.ids.epoch(), 1);
        assert_eq!(
            std::fs::read_to_string(session_dir.join("msg-id-epoch"))?,
            "1\n"
        );
        assert!(session_dir.join("tool-logs").is_dir());
        assert!(manager.permission_manager().snapshot().session.is_empty());
        Ok(())
    }

    #[test]
    fn session_root_read_canonicalization_failure_is_best_effort() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        manager.grant_session_root_read(&dir.path().join("missing-session"))?;
        assert!(manager.permission_manager().snapshot().session.is_empty());
        assert!(manager.permission_manager().snapshot().project.is_empty());
        Ok(())
    }

    // ======== get_subagent_conversation_id (reverse lookup) ========

    #[test]
    fn get_subagent_conversation_id_resolves_registered_parent() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        manager.register_subagent_parent("sub-1", "parent-1", "tc-1");

        assert_eq!(
            manager
                .get_subagent_conversation_id("parent-1", "tc-1")
                .as_deref(),
            Some("sub-1")
        );
        Ok(())
    }

    #[test]
    fn get_subagent_conversation_id_unknown_returns_none() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        manager.register_subagent_parent("sub-1", "parent-1", "tc-1");

        assert_eq!(
            manager.get_subagent_conversation_id("parent-x", "tc-1"),
            None
        );
        assert_eq!(
            manager.get_subagent_conversation_id("parent-1", "tc-x"),
            None
        );
        Ok(())
    }

    #[test]
    fn get_subagent_conversation_id_two_subagents_same_parent() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        manager.register_subagent_parent("sub-1", "parent-1", "tc-1");
        manager.register_subagent_parent("sub-2", "parent-1", "tc-2");

        assert_eq!(
            manager
                .get_subagent_conversation_id("parent-1", "tc-1")
                .as_deref(),
            Some("sub-1")
        );
        assert_eq!(
            manager
                .get_subagent_conversation_id("parent-1", "tc-2")
                .as_deref(),
            Some("sub-2")
        );
        Ok(())
    }

    #[test]
    fn get_subagent_conversation_id_same_tool_call_different_parents() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        // Same tool_call_id `tc-x` spawned by two different parents: the
        // reverse lookup is disambiguated by the parent conversation id.
        manager.register_subagent_parent("sub-1", "parent-1", "tc-x");
        manager.register_subagent_parent("sub-2", "parent-2", "tc-x");

        assert_eq!(
            manager
                .get_subagent_conversation_id("parent-1", "tc-x")
                .as_deref(),
            Some("sub-1")
        );
        assert_eq!(
            manager
                .get_subagent_conversation_id("parent-2", "tc-x")
                .as_deref(),
            Some("sub-2")
        );
        Ok(())
    }

    #[test]
    fn get_subagent_conversation_id_continued_subagent_both_tool_calls_resolve()
    -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        // A `continue_subagent` call registers its own tool_call_id for the
        // SAME subagent id, so both the original spawn tool call and the
        // continue tool call must resolve to the same subagent.
        manager.register_subagent_parent("sub-1", "parent-1", "tc-1");
        manager.register_subagent_parent("sub-1", "parent-1", "tc-2");

        assert_eq!(
            manager
                .get_subagent_conversation_id("parent-1", "tc-1")
                .as_deref(),
            Some("sub-1")
        );
        assert_eq!(
            manager
                .get_subagent_conversation_id("parent-1", "tc-2")
                .as_deref(),
            Some("sub-1")
        );
        Ok(())
    }

    // ======== format_cancelled_subagent_result / format_subagent_result ========

    #[test]
    fn format_cancelled_subagent_result_exact_strings() {
        assert_eq!(
            format_cancelled_subagent_result("X", false),
            "[subagent_id: X]\nSubagent was cancelled mid-task. \
             It can be continued with `continue_subagent` (same id) if needed."
        );
        assert_eq!(
            format_cancelled_subagent_result("X", true),
            "[subagent_id: X]\nSubagent was interrupted because the user sent a new message. \
             It can be continued with `continue_subagent` (same id) if needed."
        );
    }

    #[test]
    fn format_subagent_result_cancelled_uses_uniform_wording() {
        let result = format_subagent_result("X", "", &MessageEndStatus::Cancelled);
        assert!(result.starts_with("[subagent_id: X]"));
        assert!(result.contains("Subagent was cancelled mid-task"));
        assert!(result.contains("`continue_subagent`"));
        assert!(!result.contains("Do not retry or continue this subagent"));
    }

    #[test]
    fn format_subagent_result_non_cancelled_branches_unchanged() {
        assert_eq!(
            format_subagent_result("X", "", &MessageEndStatus::Succeeded),
            "[subagent_id: X]\nSubagent completed but produced no output."
        );
        assert_eq!(
            format_subagent_result("X", "hello", &MessageEndStatus::Succeeded),
            "[subagent_id: X]\nhello"
        );
        assert_eq!(
            format_subagent_result("X", "oops", &MessageEndStatus::Failed),
            "[subagent_id: X]\noops"
        );
    }

    // ======== fill_remaining_cancelled (subagent prefix) ========

    /// Join all Text parts of a ToolResult into a single string.
    fn tool_result_text(msgs: &[LLMMessage], expected_id: &str) -> String {
        for m in msgs {
            if let LLMMessage::ToolResult {
                tool_call_id,
                content,
            } = m
                && tool_call_id == expected_id
            {
                return content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
            }
        }
        panic!("no ToolResult with id {expected_id} in {msgs:?}");
    }

    #[test]
    fn fill_remaining_cancelled_subagent_not_interrupted() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        manager.register_subagent_parent("sub-1", "test-conv", "tc-1");

        let mut conv = conversation_for_test(
            Arc::clone(&manager),
            "test-conv",
            Box::new(MockLlm::new(vec![])),
            HashSet::from(["tc-1".to_string()]),
            HashMap::new(),
        );
        conv.fill_remaining_cancelled(false)?;

        let msgs = &conv.llm_msgs;
        assert_eq!(msgs.len(), 1);
        let text = tool_result_text(msgs, "tc-1");
        assert!(text.starts_with("[subagent_id: sub-1]"));
        assert!(text.contains("Subagent was cancelled mid-task"));
        assert!(text.contains("`continue_subagent`"));
        assert!(!text.contains("Tool call was cancelled due to conversation interruption"));
        Ok(())
    }

    #[test]
    fn fill_remaining_cancelled_subagent_interrupted() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        manager.register_subagent_parent("sub-1", "test-conv", "tc-1");

        let mut conv = conversation_for_test(
            Arc::clone(&manager),
            "test-conv",
            Box::new(MockLlm::new(vec![])),
            HashSet::from(["tc-1".to_string()]),
            HashMap::new(),
        );
        conv.fill_remaining_cancelled(true)?;

        let msgs = &conv.llm_msgs;
        assert_eq!(msgs.len(), 1);
        let text = tool_result_text(msgs, "tc-1");
        assert!(text.starts_with("[subagent_id: sub-1]"));
        assert!(text.contains("Subagent was interrupted because the user sent a new message"));
        assert!(text.contains("`continue_subagent`"));
        Ok(())
    }

    #[test]
    fn fill_remaining_cancelled_regular_tool_unchanged() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        // No subagent registration for tc-2.
        let mut conv = conversation_for_test(
            Arc::clone(&manager),
            "test-conv",
            Box::new(MockLlm::new(vec![])),
            HashSet::from(["tc-2".to_string()]),
            HashMap::new(),
        );
        conv.fill_remaining_cancelled(false)?;

        let msgs = &conv.llm_msgs;
        assert_eq!(msgs.len(), 1);
        let text = tool_result_text(msgs, "tc-2");
        assert_eq!(
            text,
            "Tool call was cancelled due to conversation interruption."
        );
        Ok(())
    }

    #[test]
    fn fill_remaining_cancelled_partial_content_appended() -> anyhow::Result<()> {
        // Cover both the plain-cancel wording (false) and the user-message
        // interruption wording (true); the partial content path is shared.
        for user_interrupted in [false, true] {
            let dir = TestDir::new("conversation");
            let manager = make_manager(dir.path())?;
            manager.register_subagent_parent("sub-1", "test-conv", "tc-1");

            let mut accumulated = HashMap::new();
            accumulated.insert(
                "tc-1".to_string(),
                vec![ContentPart::Text("partial output".to_string())],
            );
            let mut conv = conversation_for_test(
                Arc::clone(&manager),
                "test-conv",
                Box::new(MockLlm::new(vec![])),
                HashSet::from(["tc-1".to_string()]),
                accumulated,
            );
            conv.fill_remaining_cancelled(user_interrupted)?;

            let msgs = &conv.llm_msgs;
            assert_eq!(msgs.len(), 1);
            let text = tool_result_text(msgs, "tc-1");
            assert!(text.starts_with("[subagent_id: sub-1]"));
            assert!(text.contains("Partial result:"));
            assert!(text.ends_with("partial output"));
            let expected_wording = if user_interrupted {
                "Subagent was interrupted because the user sent a new message"
            } else {
                "Subagent was cancelled mid-task"
            };
            assert!(text.contains(expected_wording));
        }
        Ok(())
    }

    #[test]
    fn fill_remaining_cancelled_unregistered_tool_no_prefix() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        // Register sub-1 for tc-1 but not for tc-3.
        manager.register_subagent_parent("sub-1", "test-conv", "tc-1");
        let mut conv = conversation_for_test(
            Arc::clone(&manager),
            "test-conv",
            Box::new(MockLlm::new(vec![])),
            HashSet::from(["tc-3".to_string()]),
            HashMap::new(),
        );
        conv.fill_remaining_cancelled(true)?;

        let msgs = &conv.llm_msgs;
        assert_eq!(msgs.len(), 1);
        let text = tool_result_text(msgs, "tc-3");
        assert!(!text.contains("[subagent_id:"));
        assert!(text.contains("interrupted because the user sent a new message"));
        Ok(())
    }

    // ======== Cancel -> resume integration ========

    /// Persist a `ConversationState` as `conversation-state.json` in `dir`.
    fn write_state_file(dir: &Path, state: &ConversationState) -> anyhow::Result<()> {
        let json = serde_json::to_string_pretty(state)?;
        std::fs::write(dir.join("conversation-state.json"), json)?;
        Ok(())
    }

    /// Build a `ConversationState` with the given messages and depth; all
    /// token counters zeroed.
    fn make_resume_state(
        id: &str,
        subagent_depth: usize,
        llm_msgs: Vec<LLMMessage>,
    ) -> ConversationState {
        ConversationState {
            id: id.to_string(),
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
            single_turn: true,
            subagent_depth,
            web_fetch_budget_id: None,
        }
    }

    /// Full path: the root LLM emits a `subagent` tool call, the subagent
    /// stalls, the root is cancelled, and the persisted root state must
    /// contain the prefixed cancelled ToolResult.
    #[tokio::test]
    async fn cancel_root_with_stalled_subagent_persists_prefixed_result() -> anyhow::Result<()> {
        use crate::conversation::Message;
        use anyhow::Context;
        let dir = TestDir::new("conversation");

        // The mock serves both streams FIFO: response #1 (the `subagent`
        // tool call) goes to the root; response #2 (a permanent stall) goes
        // to the subagent until the cascading cancel cuts it short.
        let tool_call = ToolCall {
            id: "sa-tc-1".to_string(),
            name: "subagent".to_string(),
            arguments: serde_json::json!({
                "task": "You are a subagent.\nComplete the subtask.",
                "model": "test-model",
            })
            .to_string(),
        };
        let mock = MockLlm::new(vec![
            MockResponse::Events(vec![
                LLMEvent::ToolCall(tool_call.clone()),
                LLMEvent::MessageEnd {
                    stop_reason: StopReason::ToolUse,
                    input_tokens: 10,
                    output_tokens: 5,
                    reasoning_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    raw: None,
                },
            ]),
            MockResponse::Stall,
        ]);

        let permissions_file = dir.path().join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);

        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(mock),
            "test-model",
            vec![],
            ChatOptions {
                max_retries: Some(0),
                request_timeout_secs: Some(300),
                ..Default::default()
            },
            options(Some(dir.path().to_path_buf())),
        )?;

        let mut stream = client.subscribe();
        client.send_chat("Hello").await?;

        // Wait for SubAgentStart (broadcast after the parent mapping is
        // registered), then cancel the root. The first AssistantMessageEnd
        // (tool-use turn) precedes SubAgentStart, so the end we break on is
        // the one broadcast after the cancel.
        let mut subagent_id: Option<String> = None;
        let mut spawned_tool_call_id: Option<String> = None;
        let mut cancelled = false;
        let mut saw_cancel_end = false;

        let deadline = tokio::time::sleep(std::time::Duration::from_secs(30));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                msg = stream.next() => {
                    match msg {
                        Some(Ok(m)) => {
                            if let Message::SubAgentStart {
                                conversation_id,
                                tool_call_id,
                                ..
                            } = &m.msg
                            {
                                assert_session_root_read_only(&manager, dir.path())?;
                                subagent_id = Some(conversation_id.clone());
                                spawned_tool_call_id = Some(tool_call_id.clone());
                                if !cancelled {
                                    cancelled = true;
                                    client.cancel();
                                }
                                continue;
                            }
                            if cancelled && matches!(&m.msg, Message::AssistantMessageEnd { .. }) {
                                saw_cancel_end = true;
                                break;
                            }
                        }
                        Some(Err(BroadcastStreamRecvError::Lagged(_))) => continue,
                        None => break,
                    }
                }
                _ = &mut deadline => break,
            }
        }

        let subagent_id = subagent_id.expect("no SubAgentStart observed before deadline");
        let tool_call_id = spawned_tool_call_id.expect("no SubAgentStart observed before deadline");
        assert!(
            saw_cancel_end,
            "expected AssistantMessageEnd after cancelling the root"
        );

        // The cancelled ToolResult (with the [subagent_id: ...] prefix) must
        // be persisted in the root's conversation-state.json.
        let state_json = std::fs::read_to_string(dir.path().join("conversation-state.json"))
            .with_context(|| format!("missing root state at {:?}", dir.path()))?;
        let state: ConversationState = serde_json::from_str(&state_json)?;

        let expected_prefix = format!("[subagent_id: {subagent_id}]");
        // `tool_result_text` joins all Text parts of the matching ToolResult
        // and panics with a clear message if the ToolResult is absent.
        let text = tool_result_text(&state.llm_msgs, &tool_call_id);
        assert!(
            text.starts_with(&expected_prefix),
            "ToolResult should start with {expected_prefix:?}, got {text:?}"
        );
        assert!(
            text.contains("Subagent was cancelled mid-task"),
            "missing cancel wording in {text:?}"
        );
        assert!(
            text.contains("`continue_subagent`"),
            "missing continue hint in {text:?}"
        );
        assert!(
            !text.contains("Tool call was cancelled due to conversation interruption"),
            "generic cancel text must not replace the subagent wording: {text:?}"
        );

        Ok(())
    }

    /// Resume mapping reconstruction: hand-crafted state matching what the
    /// live cancel persists. The `[subagent_id: X]` prefix must feed the
    /// resume-time parent mapping reconstruction and the reverse lookup.
    #[tokio::test]
    async fn resume_tree_reconstructs_subagent_mapping() -> anyhow::Result<()> {
        use anyhow::Context;
        let dir = TestDir::new("conversation");
        let session_dir = dir.path().join("session");
        std::fs::create_dir_all(&session_dir)?;

        let root_id = "root-1".to_string();
        let sub_id = "sub-x".to_string();
        let tool_call_id = "tc-1".to_string();

        // Root state: an Assistant message with a `subagent` tool call and a
        // ToolResult whose content starts with the [subagent_id: ...] prefix.
        write_state_file(
            &session_dir,
            &make_resume_state(
                &root_id,
                0,
                vec![
                    LLMMessage::User(vec![ContentPart::Text("Hello".to_string())]),
                    LLMMessage::Assistant {
                        content: String::new(),
                        tool_calls: vec![make_tool_call(&tool_call_id, "subagent")],
                        raw: None,
                    },
                    LLMMessage::ToolResult {
                        tool_call_id: tool_call_id.clone(),
                        content: vec![ContentPart::Text(format_cancelled_subagent_result(
                            &sub_id, false,
                        ))],
                    },
                ],
            ),
        )?;

        // Subagent state under `subagent-{id}/`.
        let sub_dir = session_dir.join(format!("subagent-{sub_id}"));
        std::fs::create_dir_all(&sub_dir)?;
        write_state_file(
            &sub_dir,
            &make_resume_state(
                &sub_id,
                1,
                vec![LLMMessage::User(vec![ContentPart::Text(
                    "You are a subagent.\nDo the task.".to_string(),
                )])],
            ),
        )?;

        let manager = make_manager(dir.path())?;
        let root_state: ConversationState = serde_json::from_str(
            &std::fs::read_to_string(session_dir.join("conversation-state.json"))
                .with_context(|| "failed to read root state")?,
        )?;

        let (resumed_root_id, _root_client, resumed_subagents) = manager.resume_conversation_tree(
            root_state,
            Box::new(MockLlm::new(vec![])),
            vec![],
            options(Some(session_dir.clone())),
        )?;

        assert_eq!(resumed_root_id, root_id);
        assert_session_root_read_only(&manager, &session_dir)?;
        assert_eq!(resumed_subagents.len(), 1);
        assert_eq!(resumed_subagents[0].conversation_id, sub_id);
        assert_eq!(
            resumed_subagents[0].state_dir,
            session_dir.join(format!("subagent-{sub_id}"))
        );

        // The subagent is registered in the manager (needed by
        // `continue_subagent` and `/done` recovery).
        assert!(
            manager.get_conversation(&sub_id)?.is_some(),
            "subagent {sub_id} not registered after resume"
        );

        // The parent mapping is reconstructed from the [subagent_id: ...]
        // prefix in the root's llm_msgs.
        assert_eq!(
            manager.get_subagent_parent(&sub_id),
            Some((root_id.clone(), tool_call_id.clone()))
        );

        // `continue_subagent` can resolve the subagent id from the parent's
        // tool_call_id.
        assert_eq!(
            manager
                .get_subagent_conversation_id(&root_id, &tool_call_id)
                .as_deref(),
            Some(sub_id.as_str())
        );

        Ok(())
    }

    /// Nested variant: three-level chain root -> A -> B. Both parent
    /// mappings must reconstruct, each from the level that spawned it.
    #[tokio::test]
    async fn resume_tree_reconstructs_nested_subagent_mapping() -> anyhow::Result<()> {
        use anyhow::Context;
        let dir = TestDir::new("conversation");
        let session_dir = dir.path().join("session");
        let sub_a_dir = session_dir.join("subagent-A");
        let sub_b_dir = sub_a_dir.join("subagent-B");
        std::fs::create_dir_all(&sub_b_dir)?;

        let root_id = "root-1".to_string();
        let tool_call_a = "tc-a".to_string();
        let tool_call_b = "tc-b".to_string();

        // root -> A: root's llm_msgs carries the [subagent_id: A] result.
        write_state_file(
            &session_dir,
            &make_resume_state(
                &root_id,
                0,
                vec![
                    LLMMessage::User(vec![ContentPart::Text("Hello".to_string())]),
                    LLMMessage::Assistant {
                        content: String::new(),
                        tool_calls: vec![make_tool_call(&tool_call_a, "subagent")],
                        raw: None,
                    },
                    LLMMessage::ToolResult {
                        tool_call_id: tool_call_a.clone(),
                        content: vec![ContentPart::Text(format_cancelled_subagent_result(
                            "A", false,
                        ))],
                    },
                ],
            ),
        )?;

        // A -> B: A's state carries the [subagent_id: B] result.
        write_state_file(
            &sub_a_dir,
            &make_resume_state(
                "A",
                1,
                vec![
                    LLMMessage::User(vec![ContentPart::Text(
                        "You are a subagent.\nDo the task.".to_string(),
                    )]),
                    LLMMessage::Assistant {
                        content: String::new(),
                        tool_calls: vec![make_tool_call(&tool_call_b, "subagent")],
                        raw: None,
                    },
                    LLMMessage::ToolResult {
                        tool_call_id: tool_call_b.clone(),
                        content: vec![ContentPart::Text(format_cancelled_subagent_result(
                            "B", false,
                        ))],
                    },
                ],
            ),
        )?;

        write_state_file(
            &sub_b_dir,
            &make_resume_state(
                "B",
                2,
                vec![LLMMessage::User(vec![ContentPart::Text(
                    "You are a subagent.\nDo the subtask.".to_string(),
                )])],
            ),
        )?;

        let manager = make_manager(dir.path())?;
        let root_state: ConversationState = serde_json::from_str(
            &std::fs::read_to_string(session_dir.join("conversation-state.json"))
                .with_context(|| "failed to read root state")?,
        )?;

        let mock = MockLlm::new(vec![]).requiring_session_read(
            Arc::clone(manager.permission_manager()),
            session_root_read_key(&session_dir)?,
        );
        let (_resumed_root_id, root_client, resumed_subagents) = manager.resume_conversation_tree(
            root_state,
            Box::new(mock),
            vec![],
            options(Some(session_dir.clone())),
        )?;

        assert_session_root_read_only(&manager, &session_dir)?;
        assert_eq!(
            std::fs::read_to_string(session_dir.join("msg-id-epoch"))?,
            "1\n"
        );
        for subagent in &resumed_subagents {
            assert!(Arc::ptr_eq(&root_client.ids, &subagent.client.ids));
            assert!(subagent.state_dir.join("tool-logs").is_dir());
            assert!(!subagent.state_dir.join("msg-id-epoch").exists());
        }
        assert_eq!(resumed_subagents.len(), 2);
        assert_eq!(resumed_subagents[0].state_dir, sub_b_dir);
        assert_eq!(resumed_subagents[1].state_dir, sub_a_dir);
        let resumed_ids: HashSet<String> = resumed_subagents
            .iter()
            .map(|sa| sa.conversation_id.clone())
            .collect();
        assert_eq!(
            resumed_ids,
            HashSet::from(["A".to_string(), "B".to_string()])
        );

        // Each level's mapping reconstructs from its own parent's llm_msgs.
        assert_eq!(
            manager.get_subagent_parent("A"),
            Some((root_id.clone(), tool_call_a.clone()))
        );
        assert_eq!(
            manager.get_subagent_parent("B"),
            Some(("A".to_string(), tool_call_b.clone()))
        );

        // Reverse lookups resolve at both levels (distinct (parent, tool_call_id) keys).
        assert_eq!(
            manager
                .get_subagent_conversation_id(&root_id, &tool_call_a)
                .as_deref(),
            Some("A")
        );
        assert_eq!(
            manager
                .get_subagent_conversation_id("A", &tool_call_b)
                .as_deref(),
            Some("B")
        );

        Ok(())
    }

    // ======== Web fetch budget ========

    const SUBAGENT_TASK: &str = "You are a subagent.\nDo the task.";

    fn write_budget_file(dir: &Path, parent: Option<&str>, remaining: u32) -> anyhow::Result<()> {
        let file = WebFetchBudgetFile {
            parent: parent.map(str::to_string),
            remaining,
        };
        std::fs::write(
            dir.join("web-fetch-budget.json"),
            serde_json::to_string(&file)?,
        )?;
        Ok(())
    }

    fn read_budget_file(dir: &Path) -> anyhow::Result<WebFetchBudgetFile> {
        use anyhow::Context;
        WebFetchBudgetFile::read(dir).context("web fetch budget file missing or invalid")
    }

    /// A subagent task message with a budget note appended.
    fn task_with_note(remaining: u32) -> String {
        let budget = WebFetchBudget::new(remaining, "node".to_string(), None, None);
        format!("{SUBAGENT_TASK}{}", web_fetch_budget_note(&budget))
    }

    #[test]
    fn child_web_fetch_budget_without_parent_owns_node() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let path = dir.path().join("web-fetch-budget.json");
        let budget = child_web_fetch_budget(None, None, "child-1".to_string(), Some(path));

        assert_eq!(budget.id(), "child-1");
        assert_eq!(budget.get(), DEFAULT_WEB_FETCH_CHAR_BUDGET);
        let file = read_budget_file(dir.path())?;
        assert_eq!(file.remaining, DEFAULT_WEB_FETCH_CHAR_BUDGET);
        assert_eq!(file.parent, None);
        Ok(())
    }

    #[test]
    fn child_web_fetch_budget_without_parent_uses_requested_value() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let path = dir.path().join("web-fetch-budget.json");
        let budget = child_web_fetch_budget(None, Some(500), "child-2".to_string(), Some(path));

        assert_eq!(budget.id(), "child-2");
        assert_eq!(budget.get(), 500);
        assert_eq!(read_budget_file(dir.path())?.remaining, 500);
        Ok(())
    }

    #[test]
    fn child_web_fetch_budget_shares_parent_without_request() {
        let dir = TestDir::new("conversation");
        let parent = WebFetchBudget::new(1000, "parent".to_string(), None, None);
        let child_path = dir.path().join("web-fetch-budget.json");

        let child = child_web_fetch_budget(
            Some(&parent),
            None,
            "child-3".to_string(),
            Some(child_path.clone()),
        );

        assert!(Arc::ptr_eq(&child, &parent));
        assert_eq!(child.get(), 1000);
        assert!(
            !child_path.exists(),
            "a shared node must not write a child file"
        );
    }

    #[test]
    fn child_web_fetch_budget_request_is_clamped_by_parent() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let parent = WebFetchBudget::new(100, "parent".to_string(), None, None);
        let path = dir.path().join("web-fetch-budget.json");

        let child =
            child_web_fetch_budget(Some(&parent), Some(5000), "child-4".to_string(), Some(path));

        assert!(!Arc::ptr_eq(&child, &parent));
        assert_eq!(child.id(), "child-4");
        assert_eq!(child.get(), 100);
        let file = read_budget_file(dir.path())?;
        assert_eq!(file.remaining, 100);
        assert_eq!(file.parent.as_deref(), Some("parent"));
        Ok(())
    }

    #[test]
    fn child_web_fetch_budget_explicit_default_creates_node() {
        let parent = WebFetchBudget::new(
            DEFAULT_WEB_FETCH_CHAR_BUDGET,
            "parent".to_string(),
            None,
            None,
        );

        let child = child_web_fetch_budget(
            Some(&parent),
            Some(DEFAULT_WEB_FETCH_CHAR_BUDGET),
            "child-5".to_string(),
            None,
        );

        assert!(!Arc::ptr_eq(&child, &parent));
        assert_eq!(child.id(), "child-5");
        assert_eq!(child.get(), DEFAULT_WEB_FETCH_CHAR_BUDGET);
    }

    #[test]
    fn snapshot_state_records_web_fetch_budget_id() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let manager = make_manager(dir.path())?;
        let mut conversation = conversation_for_test(
            manager,
            "conv-budget",
            Box::new(MockLlm::new(vec![])),
            HashSet::new(),
            HashMap::new(),
        );
        assert_eq!(conversation.snapshot_state().web_fetch_budget_id, None);

        conversation.env.web_fetch_budget =
            Some(WebFetchBudget::new(10, "node-a".to_string(), None, None));
        assert_eq!(
            conversation.snapshot_state().web_fetch_budget_id.as_deref(),
            Some("node-a")
        );
        Ok(())
    }

    #[test]
    fn web_fetch_budget_note_reports_remaining() {
        let note =
            web_fetch_budget_note(&WebFetchBudget::new(1234, "node".to_string(), None, None));
        let message = format!("{SUBAGENT_TASK}{note}");

        assert!(message.starts_with("You are a subagent."));
        let lines: Vec<&str> = note.lines().collect();
        assert_eq!(
            lines.len(),
            4,
            "the note is a marker line plus one paragraph: {note:?}"
        );
        assert_eq!(lines[2], "---");
        assert!(lines[3].starts_with("Web fetch budget: this subagent tree has 1234 chars"));
        assert!(lines[3].contains("shared with every subagent in the tree."));
        assert!(lines[3].contains("prefer targeted pages over broad crawling."));
    }

    #[test]
    fn web_fetch_budget_note_reports_disabled_at_zero() {
        let note = web_fetch_budget_note(&WebFetchBudget::new(0, "node".to_string(), None, None));

        let lines: Vec<&str> = note.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[3],
            "Web fetch budget: `web_fetch` is disabled for this subagent and its descendants \
             (0 chars)."
        );
    }

    #[test]
    fn web_fetch_budget_note_uses_child_budget() {
        let parent = WebFetchBudget::new(1000, "parent".to_string(), None, None);
        let child = child_web_fetch_budget(Some(&parent), Some(10), "child".to_string(), None);

        let note = web_fetch_budget_note(&child);

        assert!(note.contains(" this subagent tree has 10 chars"));
        assert!(!note.contains("1000"));
    }

    #[test]
    fn preview_text_drops_budget_note() {
        let message = task_with_note(500);

        assert_eq!(preview_text(&message), SUBAGENT_TASK);
        assert_eq!(preview_text(SUBAGENT_TASK), SUBAGENT_TASK);

        let description =
            first_user_description(&[LLMMessage::User(vec![ContentPart::Text(message)])]);
        assert_eq!(description.as_deref(), Some(SUBAGENT_TASK));
    }

    #[test]
    fn update_summary_for_message_drops_budget_note() {
        use crate::conversation::Message;
        let client = conversation_client_for_test();

        client.update_summary_for_message(&Message::UserMessage {
            created_at: 1,
            content: Arc::new(task_with_note(500)),
            media_filenames: vec![],
        });

        assert_eq!(
            client.conversation_summary().description.as_deref(),
            Some(SUBAGENT_TASK)
        );
    }

    #[test]
    fn preview_text_truncates_long_task() -> anyhow::Result<()> {
        let long_task = format!("You are a subagent.{}", "x".repeat(120));
        let message = format!("{long_task}{}", {
            let budget = WebFetchBudget::new(500, "node".to_string(), None, None);
            web_fetch_budget_note(&budget)
        });

        let description =
            first_user_description(&[LLMMessage::User(vec![ContentPart::Text(message)])]);
        let Some(description) = description else {
            anyhow::bail!("a user message must yield a description");
        };

        assert!(description.ends_with("..."));
        assert!(!description.contains("Web fetch budget"));
        assert_eq!(description, truncate_preview(&long_task, 80));
        Ok(())
    }

    #[test]
    fn load_web_fetch_budget_shares_resolved_node() -> anyhow::Result<()> {
        use anyhow::Context;
        let dir = TestDir::new("conversation");
        let owner = dir.path().join("subagent-a");
        std::fs::create_dir_all(&owner)?;
        write_budget_file(&owner, None, 100)?;

        let dirs = HashMap::from([("a".to_string(), owner)]);
        let mut memo = HashMap::new();
        let mut visiting = HashSet::new();
        let first = load_web_fetch_budget("a", &dirs, &mut memo, &mut visiting)
            .context("budget node must be restored")?;
        let second = load_web_fetch_budget("a", &dirs, &mut memo, &mut visiting)
            .context("budget node must be restored")?;

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.id(), "a");
        assert_eq!(first.get(), 100);
        assert!(visiting.is_empty());
        Ok(())
    }

    #[test]
    fn load_web_fetch_budget_links_parent_chain() -> anyhow::Result<()> {
        use anyhow::Context;
        let dir = TestDir::new("conversation");
        let parent_dir = dir.path().join("subagent-parent");
        let child_dir = dir.path().join("subagent-child");
        std::fs::create_dir_all(&parent_dir)?;
        std::fs::create_dir_all(&child_dir)?;
        write_budget_file(&parent_dir, None, 1000)?;
        write_budget_file(&child_dir, Some("parent"), 300)?;

        let dirs = HashMap::from([
            ("parent".to_string(), parent_dir.clone()),
            ("child".to_string(), child_dir.clone()),
        ]);
        let mut memo = HashMap::new();
        let mut visiting = HashSet::new();
        let child = load_web_fetch_budget("child", &dirs, &mut memo, &mut visiting)
            .context("child node must be restored")?;

        assert_eq!(child.get(), 300);
        assert_eq!(child.charge(400), 300, "the grant is capped by the chain");
        assert_eq!(child.get(), 0);
        assert_eq!(read_budget_file(&parent_dir)?.remaining, 700);
        assert_eq!(read_budget_file(&child_dir)?.remaining, 0);
        Ok(())
    }

    #[test]
    fn load_web_fetch_budget_missing_parent_keeps_link() -> anyhow::Result<()> {
        use anyhow::Context;
        let dir = TestDir::new("conversation");
        let child_dir = dir.path().join("subagent-orphan");
        std::fs::create_dir_all(&child_dir)?;
        write_budget_file(&child_dir, Some("gone"), 50)?;
        let path = child_dir.join("web-fetch-budget.json");
        let before = std::fs::read(&path)?;

        let dirs = HashMap::from([("orphan".to_string(), child_dir.clone())]);
        let mut memo = HashMap::new();
        let mut visiting = HashSet::new();
        let node = load_web_fetch_budget("orphan", &dirs, &mut memo, &mut visiting)
            .context("an orphaned node must still load as a tree root")?;

        assert_eq!(node.get(), 50);
        assert_eq!(
            std::fs::read(&path)?,
            before,
            "loading must not rewrite the file"
        );
        assert_eq!(
            read_budget_file(&child_dir)?.parent.as_deref(),
            Some("gone")
        );
        assert_eq!(node.charge(20), 20);
        assert_eq!(read_budget_file(&child_dir)?.remaining, 30);
        Ok(())
    }

    #[test]
    fn load_web_fetch_budget_cycle_yields_root() -> anyhow::Result<()> {
        use anyhow::Context;
        let dir = TestDir::new("conversation");
        let self_dir = dir.path().join("subagent-self");
        let a_dir = dir.path().join("subagent-a");
        let b_dir = dir.path().join("subagent-b");
        std::fs::create_dir_all(&self_dir)?;
        std::fs::create_dir_all(&a_dir)?;
        std::fs::create_dir_all(&b_dir)?;
        write_budget_file(&self_dir, Some("self"), 70)?;
        write_budget_file(&a_dir, Some("b"), 100)?;
        write_budget_file(&b_dir, Some("a"), 200)?;

        let dirs = HashMap::from([
            ("self".to_string(), self_dir),
            ("a".to_string(), a_dir),
            ("b".to_string(), b_dir),
        ]);
        let mut memo = HashMap::new();
        let mut visiting = HashSet::new();

        let self_node = load_web_fetch_budget("self", &dirs, &mut memo, &mut visiting)
            .context("a self-referencing node must load")?;
        assert_eq!(self_node.get(), 70);

        let a_node = load_web_fetch_budget("a", &dirs, &mut memo, &mut visiting)
            .context("a cyclic node must load")?;
        assert_eq!(a_node.get(), 100);
        assert!(visiting.is_empty(), "the cycle guard must release every id");
        Ok(())
    }

    #[test]
    fn load_web_fetch_budget_unknown_id_is_memoized() -> anyhow::Result<()> {
        let dir = TestDir::new("conversation");
        let dirs: HashMap<String, PathBuf> = HashMap::new();
        let mut memo = HashMap::new();
        let mut visiting = HashSet::new();

        assert!(load_web_fetch_budget("missing", &dirs, &mut memo, &mut visiting).is_none());
        assert!(memo.contains_key("missing"));
        assert!(load_web_fetch_budget("missing", &dirs, &mut memo, &mut visiting).is_none());
        assert!(visiting.is_empty());
        assert_eq!(
            std::fs::read_dir(dir.path())?.count(),
            0,
            "resolving must not write"
        );
        Ok(())
    }

    /// A tool that yields the id of the budget node its context carries.
    fn budget_reading_tool() -> Arc<Tool> {
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct Empty {}

        Arc::new(Tool::new(
            "read_budget",
            "Yields the id of the web fetch budget node it was given",
            None,
            |ctx: ToolContext, _params: Empty| {
                let id = match &ctx.web_fetch_budget {
                    Some(budget) => budget.id().to_string(),
                    None => "unbounded".to_string(),
                };
                tokio_stream::once(Ok::<_, String>(id))
            },
        ))
    }

    /// Broadcast messages of a conversation whose model calls `tool_name` once
    /// and then ends the turn.
    async fn drive_with_tool_call(
        tool: Arc<Tool>,
        tool_name: &str,
        options: ConversationOptions,
        dir: &Path,
    ) -> anyhow::Result<Vec<Arc<crate::conversation::BroadcastMessage>>> {
        use crate::conversation::{BroadcastMessage, Message};

        let mock = MockLlm::new(vec![
            MockResponse::Events(vec![
                LLMEvent::ToolCall(ToolCall {
                    id: "tc-budget".to_string(),
                    name: tool_name.to_string(),
                    arguments: "{}".to_string(),
                }),
                LLMEvent::MessageEnd {
                    stop_reason: StopReason::ToolUse,
                    input_tokens: 1,
                    output_tokens: 1,
                    reasoning_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    raw: None,
                },
            ]),
            MockResponse::Events(vec![
                LLMEvent::TextDelta("done".to_string()),
                LLMEvent::MessageEnd {
                    stop_reason: StopReason::EndTurn,
                    input_tokens: 1,
                    output_tokens: 1,
                    reasoning_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    raw: None,
                },
            ]),
        ]);

        let permissions_file = dir.join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);
        let (_conv_id, client) = manager.new_conversation_with_id(
            "test-conv".to_string(),
            Box::new(mock),
            "test-model",
            vec![tool],
            ChatOptions::default(),
            options,
        )?;

        let mut stream = client.subscribe();
        client.send_chat("Hello").await?;

        let mut messages: Vec<Arc<BroadcastMessage>> = Vec::new();
        let mut ends = 0usize;
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(30));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                msg = stream.next() => {
                    match msg {
                        Some(Ok(m)) => {
                            if matches!(&m.msg, Message::AssistantMessageEnd { .. }) {
                                ends += 1;
                            }
                            messages.push(m);
                            if ends >= 2 {
                                break;
                            }
                        }
                        Some(Err(BroadcastStreamRecvError::Lagged(_))) => continue,
                        None => break,
                    }
                }
                _ = &mut deadline => break,
            }
        }

        Ok(messages)
    }

    #[tokio::test]
    async fn tool_context_carries_the_conversation_budget() -> anyhow::Result<()> {
        use crate::conversation::Message;

        let dir = TestDir::new("conversation");
        let budget = WebFetchBudget::new(1000, "node-wired".to_string(), None, None);
        let msgs = drive_with_tool_call(
            budget_reading_tool(),
            "read_budget",
            ConversationOptions {
                web_fetch_budget: Some(budget),
                ..options(Some(dir.path().to_path_buf()))
            },
            dir.path(),
        )
        .await?;

        let reported = msgs.iter().find_map(|m| match &m.msg {
            Message::ToolOutputChunk {
                tool_name, content, ..
            } if tool_name == "read_budget" => match content.as_ref() {
                ContentPart::Text(text) => Some(text.as_str()),
                _ => None,
            },
            _ => None,
        });
        assert_eq!(reported, Some("node-wired"));
        Ok(())
    }

    #[tokio::test]
    async fn failed_continue_subagent_broadcasts_tool_end() -> anyhow::Result<()> {
        use crate::conversation::Message;

        let dir = TestDir::new("conversation");
        let msgs = drive_with_tool_call(
            budget_reading_tool(),
            "continue_subagent",
            options(Some(dir.path().to_path_buf())),
            dir.path(),
        )
        .await?;

        let ended = msgs.iter().any(|m| match &m.msg {
            Message::ToolMessageEnd {
                tool_call_id,
                end_status,
                ..
            } => tool_call_id == "tc-budget" && *end_status == MessageEndStatus::Failed,
            _ => false,
        });
        assert!(
            ended,
            "failed continue_subagent must broadcast ToolMessageEnd"
        );
        Ok(())
    }

    #[tokio::test]
    async fn conversation_description_drops_budget_note() -> anyhow::Result<()> {
        use crate::conversation::Message;

        let dir = TestDir::new("conversation");
        let permissions_file = dir.path().join("permissions.json");
        std::fs::write(&permissions_file, "[]")?;
        let manager = ConversationManager::new(permissions_file, None);
        let mock = MockLlm::new(vec![MockResponse::Events(vec![
            LLMEvent::TextDelta("done".to_string()),
            LLMEvent::MessageEnd {
                stop_reason: StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
                reasoning_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                raw: None,
            },
        ])]);
        let (_conv_id, client) = manager.new_conversation_with_id(
            "conv-note".to_string(),
            Box::new(mock),
            "test-model",
            vec![],
            ChatOptions::default(),
            options(Some(dir.path().to_path_buf())),
        )?;

        let mut stream = client.subscribe();
        client.send_chat(&task_with_note(500)).await?;

        let deadline = tokio::time::sleep(std::time::Duration::from_secs(30));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                msg = stream.next() => match msg {
                    Some(Ok(m)) if matches!(&m.msg, Message::AssistantMessageEnd { .. }) => break,
                    Some(_) => continue,
                    None => anyhow::bail!("conversation stream ended before the turn finished"),
                },
                _ = &mut deadline => anyhow::bail!("conversation did not finish in time"),
            }
        }

        assert_eq!(
            client.conversation_summary().description.as_deref(),
            Some(SUBAGENT_TASK)
        );
        Ok(())
    }
}
