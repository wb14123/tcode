#[cfg(test)]
mod tests {
    use std::fs;
    use std::future::Future;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use anyhow::Result;
    use base64::Engine;
    use image::{ImageBuffer, Rgb};
    use llm_rs::image::{ImageRequest, ImageResponse};
    use llm_rs::llm::{ChatOptions, LLM, LLMEvent, LLMMessage, ModelInfo};
    use llm_rs::media::{ContentPart, MediaData};
    use llm_rs::permission::{
        PermissionDecision, PermissionKey, PermissionManager, PermissionScope,
        ScopedPermissionManager,
    };
    use llm_rs::tool::{CancellationToken, MediaSink, SessionDir, Tool, ToolContext};
    use serde_json::json;
    use tokio_stream::{Stream, StreamExt};

    use crate::image_gen::{
        CONTAINER_IMAGE_GUIDANCE, GenerateImageParams as CallParams, ImageGenerationMode as Mode,
        generate_image_tool,
    };

    // ── TestDir RAII ──────────────────────────────────────────────────────

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            Self::for_module("image_gen")
        }

        fn for_module(module: &str) -> Self {
            let root =
                Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../target/test-tmp/{module}"));
            std::fs::create_dir_all(&root).expect("failed to create test root");
            let dir = root.join(uuid::Uuid::new_v4().to_string());
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("failed to create test dir");
            Self(dir.canonicalize().expect("test path exists"))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // ── Fake provider ─────────────────────────────────────────────────────

    struct FakeState {
        supports: bool,
        images: Vec<String>,
        output_format: Option<String>,
        error: Option<String>,
        hang: bool,
        received: Vec<ImageRequest>,
    }

    #[derive(Clone)]
    struct FakeLlm {
        state: Arc<Mutex<FakeState>>,
    }

    impl FakeLlm {
        fn responding(images: Vec<String>, output_format: Option<&str>) -> Self {
            Self::with(FakeState {
                supports: true,
                images,
                output_format: output_format.map(str::to_string),
                error: None,
                hang: false,
                received: Vec::new(),
            })
        }

        fn with(state: FakeState) -> Self {
            Self {
                state: Arc::new(Mutex::new(state)),
            }
        }

        fn requests(&self) -> Vec<ImageRequest> {
            self.state
                .lock()
                .expect("state mutex poisoned")
                .received
                .clone()
        }
    }

    impl LLM for FakeLlm {
        fn register_tools(&mut self, _tools: Vec<Arc<Tool>>) {}

        fn chat(
            &self,
            _model: &str,
            _msgs: &[LLMMessage],
            _options: &ChatOptions,
        ) -> Pin<Box<dyn Stream<Item = LLMEvent> + Send>> {
            Box::pin(tokio_stream::empty())
        }

        fn clone_box(&self) -> Box<dyn LLM> {
            Box::new(self.clone())
        }

        fn set_media_dir(&mut self, _dir: Option<PathBuf>) {}

        fn available_models(&self) -> Vec<ModelInfo> {
            vec![]
        }

        fn supports_image_generation(&self) -> bool {
            self.state.lock().expect("state mutex poisoned").supports
        }

        fn generate_image(
            &self,
            request: ImageRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ImageResponse, String>> + Send>> {
            let state = Arc::clone(&self.state);
            Box::pin(async move {
                let (images, output_format, error, hang) = {
                    let mut guard = state.lock().expect("state mutex poisoned");
                    guard.received.push(request);
                    (
                        guard.images.clone(),
                        guard.output_format.clone(),
                        guard.error.clone(),
                        guard.hang,
                    )
                };
                if hang {
                    std::future::pending::<()>().await;
                }
                if let Some(error) = error {
                    return Err(error);
                }
                Ok(ImageResponse {
                    images,
                    output_format,
                })
            })
        }
    }

    // ── Fake media sink ───────────────────────────────────────────────────

    #[derive(Debug, Clone, PartialEq)]
    enum SinkEvent {
        Started(String),
        Output(String),
        Project(String, String),
        Failed(String),
    }

    #[derive(Default)]
    struct FakeSink {
        events: Mutex<Vec<SinkEvent>>,
    }

    impl FakeSink {
        fn events(&self) -> Vec<SinkEvent> {
            self.events.lock().expect("sink mutex poisoned").clone()
        }

        fn record(&self, event: SinkEvent) {
            self.events.lock().expect("sink mutex poisoned").push(event);
        }
    }

    impl MediaSink for FakeSink {
        fn media_started(&self) -> String {
            let id = uuid::Uuid::new_v4().to_string();
            self.record(SinkEvent::Started(id.clone()));
            id
        }

        fn media_output(&self, media_id: &str, _media: MediaData) {
            self.record(SinkEvent::Output(media_id.to_string()));
        }

        fn media_project_output(&self, media_id: &str, path: String) {
            self.record(SinkEvent::Project(media_id.to_string(), path));
        }

        fn media_failed(&self, media_id: &str) {
            self.record(SinkEvent::Failed(media_id.to_string()));
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────────

    impl CallParams {
        fn new(prompt: &str) -> Self {
            Self {
                prompt: prompt.to_string(),
                referenced_image_paths: None,
                output_path: None,
                n: None,
                size: None,
                quality: None,
                transparent_background: None,
                output_format: None,
                timeout_seconds: None,
            }
        }

        fn stream(self, ctx: ToolContext) -> impl Stream<Item = Result<ContentPart, String>> {
            crate::image_gen::generate_image(ctx, self, Mode::Normal)
        }
    }

    struct Collected {
        text: String,
        media_parts: usize,
        error: Option<String>,
    }

    async fn collect(stream: impl Stream<Item = Result<ContentPart, String>>) -> Collected {
        tokio::pin!(stream);
        let mut out = Collected {
            text: String::new(),
            media_parts: 0,
            error: None,
        };
        while let Some(item) = stream.next().await {
            match item {
                Ok(ContentPart::Text(text)) => out.text.push_str(&text),
                Ok(ContentPart::Media(_)) => out.media_parts += 1,
                Err(error) => out.error = Some(error),
            }
        }
        out
    }

    fn build_ctx(
        dir: &Path,
        llm: Arc<dyn LLM>,
        sink: Option<Arc<dyn MediaSink>>,
    ) -> (ToolContext, Arc<PermissionManager>) {
        let pm = Arc::new(PermissionManager::new(dir.join("permissions.json")));
        let mut scoped = ScopedPermissionManager::new(
            "generate_image",
            Arc::clone(&pm),
            Arc::new(|| {}),
            Arc::new(|| {}),
            Some(dir.to_path_buf()),
        );
        let cancel_token = CancellationToken::new();
        scoped.set_cancel_token(cancel_token.clone());
        let ctx = ToolContext {
            cancel_token,
            permission: scoped,
            container_config: None,
            session_dir: Some(SessionDir::new(dir.to_path_buf())),
            supports_media: false,
            llm: Some(llm),
            model: None,
            media_sink: sink,
            web_fetch_budget: None,
        };
        (ctx, pm)
    }

    fn grant(pm: &PermissionManager, scope: &str, path: &Path) -> Result<()> {
        pm.add_permission(
            PermissionKey {
                tool: scope.to_owned(),
                key: "path".to_string(),
                value: tcode_encoding::path_to_str(path)?.to_string(),
            },
            PermissionScope::Session,
        )
    }

    fn setup(
        dir: &TestDir,
        images: &[&[u8]],
    ) -> (ToolContext, Arc<PermissionManager>, Arc<FakeSink>) {
        let fake = FakeLlm::responding(images.iter().map(|bytes| encode(bytes)).collect(), None);
        let sink = Arc::new(FakeSink::default());
        let (ctx, pm) = build_ctx(dir.path(), Arc::new(fake), Some(sink.clone()));
        (ctx, pm, sink)
    }

    async fn execute(mode: Mode, ctx: ToolContext, args: serde_json::Value) -> Result<String> {
        let stream = generate_image_tool(mode).execute(ctx, args.to_string());
        let parts =
            tokio::time::timeout(Duration::from_secs(5), stream.collect::<Vec<_>>()).await?;
        let [ContentPart::Text(text)] = parts.as_slice() else {
            anyhow::bail!("Expected a single text result: {parts:?}");
        };
        Ok(text.clone())
    }

    async fn permission_request(
        pm: &PermissionManager,
    ) -> Result<llm_rs::permission::PendingPermissionInfo> {
        Ok(tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(request) = pm.snapshot().pending.pop() {
                    return request;
                }
                tokio::task::yield_now().await;
            }
        })
        .await?)
    }

    fn resolve(
        pm: &PermissionManager,
        request: llm_rs::permission::PendingPermissionInfo,
        decision: PermissionDecision,
    ) -> Result<()> {
        pm.resolve(
            &PermissionKey {
                tool: request.tool,
                key: request.key,
                value: request.value,
            },
            &decision,
            Some(&request.request_id),
        )
    }

    fn assert_failed(sink: &FakeSink) {
        let events = sink.events();
        assert!(
            matches!(events.as_slice(), [SinkEvent::Started(a), SinkEvent::Failed(b)] if a == b),
            "{events:?}"
        );
    }

    fn make_png_bytes() -> Vec<u8> {
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_fn(32, 32, |x, y| Rgb([x as u8, y as u8, 64u8]));
        let mut buf = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut buf);
        img.write_with_encoder(encoder)
            .expect("failed to encode test PNG");
        buf
    }

    fn encode(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn media_files(media_dir: &Path) -> Result<Vec<PathBuf>> {
        if !media_dir.exists() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        for entry in std::fs::read_dir(media_dir)? {
            files.push(entry?.path());
        }
        files.sort();
        Ok(files)
    }

    fn file_mode(path: &Path) -> Result<u32> {
        Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
    }

    // ── Tests ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn modes_control_the_schema_instructions_and_hidden_argument() -> Result<()> {
        for mode in [Mode::Normal, Mode::Container, Mode::WebOnly] {
            let tool = generate_image_tool(mode);
            let schema = llm_rs::tool::normalize_schema(&tool.param_schema);
            assert_eq!(
                schema["properties"].get("output_path").is_some(),
                mode != Mode::WebOnly
            );
            assert_eq!(
                tool.description.contains("output_path"),
                mode != Mode::WebOnly
            );
            assert_eq!(
                tool.description.contains(CONTAINER_IMAGE_GUIDANCE),
                mode == Mode::Container
            );
            assert_eq!(schema["required"], json!(["prompt"]));
        }
        let fixture = TestDir::new();
        let fake = FakeLlm::responding(vec![encode(&make_png_bytes())], None);
        let sink = Arc::new(FakeSink::default());
        let (ctx, pm) = build_ctx(fixture.path(), Arc::new(fake.clone()), Some(sink.clone()));
        grant(&pm, "file_write", fixture.path())?;
        let path = fixture.path().join("hidden.png");
        let result = execute(
            Mode::WebOnly,
            ctx,
            json!({"prompt":"icon", "output_path":path}),
        )
        .await?;
        assert!(result.starts_with("Error: Web-only"), "{result}");
        assert!(fake.requests().is_empty() && sink.events().is_empty());
        assert!(!path.exists());
        for mode in [Mode::WebOnly, Mode::Container] {
            let (ctx, _) = build_ctx(fixture.path(), Arc::new(fake.clone()), None);
            let text = execute(mode, ctx, json!({"prompt":"icon"})).await?;
            assert!(text.contains("(image/png)"));
            assert_eq!(
                text.contains(CONTAINER_IMAGE_GUIDANCE),
                mode == Mode::Container
            );
            assert_eq!(text.contains("output_path"), mode == Mode::Container);
        }
        assert_eq!(media_files(&fixture.path().join("media"))?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn single_project_image_uses_the_actual_type_and_needs_no_session() -> Result<()> {
        let fixture = TestDir::new();
        let jpeg = b"\xff\xd8\xffjpeg";
        for (name, expected) in [
            ("one.JpEg", "one.JpEg"),
            ("two.jpg", "two.jpg"),
            ("three", "three.jpg"),
            ("four.webp", "four.jpg"),
        ] {
            let (mut ctx, pm, sink) = setup(&fixture, &[jpeg]);
            ctx.session_dir = None;
            grant(&pm, "file_write", fixture.path())?;
            let path = fixture.path().join(expected);
            let text = execute(
                Mode::Normal,
                ctx,
                json!({"prompt":"icon", "output_path":fixture.path().join(name), "n":7}),
            )
            .await?;
            let name = path.to_str().expect("UTF-8 path");
            assert!(
                text.contains(&format!("[Image: {name} (image/jpeg)]")),
                "{text}"
            );
            assert!(text.contains("Use the returned paths directly"));
            assert_eq!(fs::read(&path)?, jpeg);
            assert!(matches!(
                sink.events().as_slice(),
                [SinkEvent::Started(a), SinkEvent::Project(b, saved)] if a == b && saved == name
            ));
        }
        assert_eq!(media_files(fixture.path())?.len(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn container_batch_preserves_order_and_bytes_without_a_session_copy() -> Result<()> {
        let fixture = TestDir::new();
        let media = fixture.path().join("media");
        fs::create_dir(&media)?;
        let png = make_png_bytes();
        let webp = b"RIFF1234WEBP";
        let fake = FakeLlm::responding(vec![encode(&png), encode(webp)], Some("jpeg"));
        let sink = Arc::new(FakeSink::default());
        let (ctx, pm) = build_ctx(fixture.path(), Arc::new(fake.clone()), Some(sink.clone()));
        grant(&pm, "file_write", fixture.path())?;
        let original = fixture.path().join("art #1.PNG");
        let text = execute(
            Mode::Container,
            ctx,
            json!({"prompt":"icon", "output_path":original, "n":1, "output_format":"jpeg"}),
        )
        .await?;
        assert!(!original.exists());
        assert!(media_files(&media)?.is_empty());
        assert_eq!(media_files(fixture.path())?.len(), 3);
        assert!(!text.contains(CONTAINER_IMAGE_GUIDANCE));
        let requests = fake.requests();
        let [ImageRequest::Generate(params)] = requests.as_slice() else {
            anyhow::bail!("Expected one generate request")
        };
        assert_eq!(params.n, Some(1));
        assert_eq!(params.output_format.as_deref(), Some("jpeg"));
        let events = sink.events();
        assert_eq!(events.len(), 4);
        assert_ne!(events[0], events[2]);
        for (index, (file, media_type, bytes)) in [
            ("art #1_1.PNG", "image/png", png.as_slice()),
            ("art #1_2.webp", "image/webp", webp.as_slice()),
        ]
        .into_iter()
        .enumerate()
        {
            let path = fixture.path().join(file);
            let name = path.to_str().expect("UTF-8 path");
            assert_eq!(
                text.lines().nth(index),
                Some(format!("[Image: {name} ({media_type})]").as_str())
            );
            assert_eq!(fs::read(&path)?, bytes);
            assert!(matches!(
                &events[2 * index..2 * index + 2],
                [SinkEvent::Started(a), SinkEvent::Project(b, saved)] if a == b && saved == name
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn in_place_edit_reads_before_an_approved_overwrite() -> Result<()> {
        let fixture = TestDir::new();
        let input = fixture.path().join("source.png");
        let before = make_png_bytes();
        fs::write(&input, &before)?;
        let after = b"\x89PNG\r\n\x1a\nnew";
        let fake = FakeLlm::responding(vec![encode(after)], None);
        let (ctx, pm) = build_ctx(fixture.path(), Arc::new(fake.clone()), None);
        grant(&pm, "file_read", &input)?;
        let task = tokio::spawn(execute(
            Mode::Normal,
            ctx,
            json!({"prompt":"edit", "referenced_image_paths":[input], "output_path":input}),
        ));
        let request = permission_request(&pm).await?;
        assert_eq!(request.tool, "file_write");
        let preview = fs::read_to_string(request.preview_file_path.as_ref().expect("preview"))?;
        assert_eq!(
            preview,
            format!(
                "Overwrite {} (image/png; {} bytes)",
                input.display(),
                after.len()
            )
        );
        assert_eq!(request.prompt, format!("{preview}?"));
        assert_eq!(fs::read(&input)?, before);
        resolve(&pm, request, PermissionDecision::AllowOnce)?;
        let text = task.await??;
        assert!(text.contains("Generated 1 image"), "{text}");
        assert!(matches!(
            fake.requests().as_slice(),
            [ImageRequest::Edit { images, .. }] if images[0].data == before
        ));
        assert_eq!(fs::read(&input)?, after);
        assert!(!fixture.path().join("media").exists());
        Ok(())
    }

    #[tokio::test]
    async fn denial_of_the_second_final_path_prevents_every_write() -> Result<()> {
        let fixture = TestDir::new();
        let png = make_png_bytes();
        let (ctx, pm, sink) = setup(&fixture, &[&png, b"RIFF1234WEBP"]);
        let requested = fixture.path().join("icon.png");
        let first = fixture.path().join("icon_1.png");
        let second = fixture.path().join("icon_2.webp");
        grant(&pm, "file_write", &requested)?;
        fs::write(&second, b"existing")?;
        let task = tokio::spawn(execute(
            Mode::Normal,
            ctx,
            json!({"prompt":"batch", "output_path":requested}),
        ));
        let request = permission_request(&pm).await?;
        let preview = fs::read_to_string(request.preview_file_path.as_ref().expect("preview"))?;
        assert_eq!(
            preview,
            format!(
                "Create {} (image/png; {} bytes)",
                first.display(),
                png.len()
            )
        );
        assert_eq!(request.prompt, format!("{preview}?"));
        resolve(&pm, request, PermissionDecision::AllowOnce)?;
        let request = permission_request(&pm).await?;
        assert_eq!(
            request.prompt,
            format!("Overwrite {} (image/webp; 12 bytes)?", second.display())
        );
        assert!(!first.exists());
        resolve(&pm, request, PermissionDecision::Deny { reason: None })?;
        let result = task.await??;
        assert!(result.contains("Permission denied"), "{result}");
        assert_failed(&sink);
        assert!(!first.exists() && !requested.exists());
        assert_eq!(fs::read(&second)?, b"existing");
        assert!(!fixture.path().join("media").exists());
        Ok(())
    }

    #[tokio::test]
    async fn invalid_destinations_stop_before_generation() -> Result<()> {
        let fixture = TestDir::new();
        let root = fixture.path();
        let fake = FakeLlm::responding(vec![encode(&make_png_bytes())], None);
        let sink = Arc::new(FakeSink::default());
        let link = root.join("link.png");
        symlink(root.join("missing"), &link)?;
        for path in [
            PathBuf::new(),
            PathBuf::from("x.png"),
            root.to_owned(),
            root.join("missing/x.png"),
            root.join("x/"),
            root.join("x/."),
            link,
        ] {
            let (ctx, _) = build_ctx(root, Arc::new(fake.clone()), Some(sink.clone()));
            let text = execute(
                Mode::Normal,
                ctx,
                json!({"prompt":"icon", "output_path":path}),
            )
            .await?;
            assert!(text.starts_with("Error:"), "{text}");
        }
        assert!(fake.requests().is_empty() && sink.events().is_empty());
        assert!(!root.join("missing").exists());
        Ok(())
    }

    #[tokio::test]
    async fn corrected_targets_reject_symbolic_links_and_duplicate_files() -> Result<()> {
        for symbolic in [true, false] {
            let fixture = TestDir::new();
            let first = fixture.path().join("icon_1.png");
            let second = fixture.path().join("icon_2.png");
            fs::write(&first, b"original")?;
            if symbolic {
                symlink(&first, &second)?;
            } else {
                fs::hard_link(&first, &second)?;
            }
            let png = make_png_bytes();
            let (ctx, pm, sink) = setup(&fixture, &[&png, &png]);
            grant(&pm, "file_write", fixture.path())?;
            let result = execute(
                Mode::Normal,
                ctx,
                json!({"prompt":"batch", "output_path":fixture.path().join("icon.jpg")}),
            )
            .await?;
            assert!(
                result.contains(if symbolic {
                    "symbolic links"
                } else {
                    "Duplicate image destination"
                }),
                "{result}"
            );
            assert_eq!(fs::read(first)?, b"original");
            assert_failed(&sink);
        }
        Ok(())
    }

    #[tokio::test]
    async fn link_swaps_during_approval_cannot_redirect_a_write() -> Result<()> {
        for case in ["new", "overwrite", "parent"] {
            let fixture = TestDir::new();
            let dir = fixture.path().join("assets");
            let other = fixture.path().join("elsewhere");
            fs::create_dir(&dir)?;
            fs::create_dir(&other)?;
            let output = dir.join("file.png");
            let victim = other.join("file.png");
            if case == "overwrite" {
                fs::write(&output, b"original")?;
                fs::hard_link(&output, &victim)?;
            }
            let (ctx, pm, sink) = setup(&fixture, &[&make_png_bytes()]);
            let task = tokio::spawn(execute(
                Mode::Normal,
                ctx,
                json!({"prompt":"icon", "output_path":output}),
            ));
            let request = permission_request(&pm).await?;
            if case == "parent" {
                fs::rename(&dir, fixture.path().join("previous"))?;
                symlink(&other, &dir)?;
            } else {
                if case == "overwrite" {
                    fs::remove_file(&output)?;
                }
                symlink(&victim, &output)?;
            }
            resolve(&pm, request, PermissionDecision::AllowOnce)?;
            let text = task.await??;
            assert!(text.starts_with("Error:"), "{text}");
            assert_failed(&sink);
            if case == "overwrite" {
                assert_eq!(fs::read(victim)?, b"original");
            } else {
                assert!(!victim.exists());
            }
            assert!(!fixture.path().join("media").exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn later_mtime_change_reports_completed_and_failed_paths() -> Result<()> {
        let fixture = TestDir::new();
        let png = make_png_bytes();
        let (ctx, pm, sink) = setup(&fixture, &[&png, &png, &png]);
        let first = fixture.path().join("icon_1.png");
        let second = fixture.path().join("icon_2.png");
        let third = fixture.path().join("icon_3.png");
        grant(&pm, "file_write", &first)?;
        grant(&pm, "file_write", &third)?;
        fs::File::create(&second)?.set_modified(std::time::UNIX_EPOCH)?;
        let task = tokio::spawn(execute(
            Mode::Normal,
            ctx,
            json!({"prompt":"batch", "output_path":fixture.path().join("icon.png")}),
        ));
        let request = permission_request(&pm).await?;
        fs::write(&second, b"new version")?;
        resolve(&pm, request, PermissionDecision::AllowOnce)?;
        let result = task.await??;
        assert!(result.contains("modified while waiting"), "{result}");
        for path in [&first, &second] {
            assert!(result.contains(path.to_str().expect("UTF-8 path")));
        }
        assert_eq!(fs::read(first)?, png);
        assert_eq!(fs::read(second)?, b"new version");
        assert!(!third.exists() && !fixture.path().join("media").exists());
        assert!(matches!(
            sink.events().as_slice(),
            [
                SinkEvent::Started(a), SinkEvent::Project(b, _),
                SinkEvent::Started(c), SinkEvent::Failed(d),
            ] if a == b && c == d && a != c
        ));
        Ok(())
    }

    #[tokio::test]
    async fn response_errors_close_the_preview_before_any_write() -> Result<()> {
        for (images, error, expected) in [
            (vec![], None, "no images"),
            (
                vec![encode(&make_png_bytes()), "!".into()],
                None,
                "decode image 2",
            ),
            (vec![], Some("provider error".to_owned()), "provider error"),
        ] {
            let fixture = TestDir::new();
            let fake = FakeLlm::with(FakeState {
                supports: true,
                images,
                output_format: None,
                error,
                hang: false,
                received: vec![],
            });
            let sink = Arc::new(FakeSink::default());
            let (ctx, pm) = build_ctx(fixture.path(), Arc::new(fake), Some(sink.clone()));
            grant(&pm, "file_write", fixture.path())?;
            let text = execute(
                Mode::Normal,
                ctx,
                json!({"prompt":"batch", "output_path":fixture.path().join("icon.png")}),
            )
            .await?;
            assert!(text.contains(expected), "{text}");
            assert!(media_files(fixture.path())?.is_empty());
            assert_failed(&sink);
        }
        Ok(())
    }

    #[tokio::test]
    async fn held_lock_allows_cancellation_and_retry_and_rejects_replacement() -> Result<()> {
        for case in ["cancel", "retry", "replace", "symlink"] {
            let fixture = TestDir::new();
            let path = fixture.path().join("icon.png");
            fs::write(&path, b"original")?;
            let file = fs::File::open(&path)?;
            fs2::FileExt::lock_exclusive(&file)?;
            let (release, wait) = std::sync::mpsc::channel();
            let holder = std::thread::spawn(move || {
                let result = wait.recv_timeout(Duration::from_secs(5));
                drop(file);
                result
            });
            let png = make_png_bytes();
            let (ctx, pm, sink) = setup(&fixture, &[&png]);
            grant(&pm, "file_write", &path)?;
            let token = ctx.cancel_token.clone();
            let mut stream = generate_image_tool(Mode::Normal).execute(
                ctx,
                json!({"prompt":"icon", "output_path":path}).to_string(),
            );
            tokio::select! {
                biased;
                result = stream.next() => anyhow::bail!("Unexpected result: {result:?}"),
                () = std::future::ready(()) => {}
            }
            assert!(matches!(sink.events().as_slice(), [SinkEvent::Started(_)]));
            assert!(pm.snapshot().pending.is_empty());
            let moved = fixture.path().join("moved.png");
            if matches!(case, "replace" | "symlink") {
                fs::rename(&path, &moved)?;
                if case == "symlink" {
                    symlink(&moved, &path)?;
                } else {
                    fs::write(&path, b"replacement")?;
                }
            }
            if case == "cancel" {
                token.cancel();
                let result = tokio::time::timeout(Duration::from_secs(1), stream.next()).await?;
                assert!(
                    matches!(result, Some(ContentPart::Text(text)) if text.contains("cancelled"))
                );
                assert_failed(&sink);
            }
            release.send(())?;
            holder.join().expect("lock holder failed")?;
            if case == "cancel" {
                assert!(stream.next().await.is_none());
                assert_eq!(fs::read(path)?, b"original");
                continue;
            }
            let result = tokio::time::timeout(Duration::from_secs(1), stream.next()).await?;
            if case == "retry" {
                assert!(
                    matches!(result, Some(ContentPart::Text(text)) if text.contains("Generated"))
                );
                assert_eq!(fs::read(path)?, png);
            } else {
                assert!(
                    matches!(result, Some(ContentPart::Text(text)) if text.contains("changed"))
                );
                assert_failed(&sink);
                assert_eq!(fs::read(moved)?, b"original");
                if case == "replace" {
                    assert_eq!(fs::read(path)?, b"replacement");
                } else {
                    assert!(path.is_symlink());
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_during_generation_or_approval_closes_the_preview() -> Result<()> {
        for hang in [true, false] {
            let fixture = TestDir::new();
            let fake = FakeLlm::with(FakeState {
                supports: true,
                images: vec![encode(&make_png_bytes())],
                output_format: None,
                error: None,
                hang,
                received: vec![],
            });
            let sink = Arc::new(FakeSink::default());
            let (ctx, pm) = build_ctx(fixture.path(), Arc::new(fake), Some(sink.clone()));
            let token = ctx.cancel_token.clone();
            let output = fixture.path().join("icon.png");
            let mut stream = generate_image_tool(Mode::Normal).execute(
                ctx,
                json!({"prompt":"icon", "output_path":output}).to_string(),
            );
            tokio::select! {
                biased;
                result = stream.next() => anyhow::bail!("Unexpected result: {result:?}"),
                () = std::future::ready(()) => {}
            }
            assert!(matches!(sink.events().as_slice(), [SinkEvent::Started(_)]));
            assert_eq!(pm.snapshot().pending.is_empty(), hang);
            token.cancel();
            let result = stream.next().await;
            assert!(
                matches!(result, Some(ContentPart::Text(ref message)) if message.contains("cancelled")),
                "{result:?}"
            );
            assert_failed(&sink);
            assert!(pm.snapshot().pending.is_empty());
            assert!(!output.exists() && !fixture.path().join("media").exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn generation_saves_returned_bytes_unprocessed_with_matching_extension() -> Result<()> {
        let png = make_png_bytes();
        let fake = FakeLlm::responding(vec![encode(&png)], Some("png"));
        let fixture = TestDir::new();
        let sink = Arc::new(FakeSink::default());
        let (ctx, _pm) = build_ctx(
            fixture.path(),
            Arc::new(fake.clone()),
            Some(sink.clone() as Arc<dyn MediaSink>),
        );

        let mut call = CallParams::new("a red panda");
        // Ask for webp; the backend returns PNG bytes and echoes "png".
        call.output_format = Some("webp".to_string());
        let collected = collect(call.stream(ctx)).await;

        assert!(
            collected.error.is_none(),
            "unexpected error: {:?}",
            collected.error
        );
        assert_eq!(
            collected.media_parts, 0,
            "tool output must not contain media parts"
        );

        let media_dir = fixture.path().join("media");
        let files = media_files(&media_dir)?;
        assert_eq!(files.len(), 1, "expected exactly one saved image");

        let saved = &files[0];
        assert!(
            saved.to_str().expect("utf8 path").ends_with(".png"),
            "extension must come from the returned bytes, got {}",
            saved.display()
        );
        let saved_bytes = std::fs::read(saved)?;
        assert_eq!(
            saved_bytes, png,
            "saved bytes must equal the decoded payload"
        );
        assert_eq!(file_mode(saved)?, 0o600, "saved image must be mode 0600");
        assert_eq!(file_mode(&media_dir)?, 0o700, "media dir must be mode 0700");

        assert!(
            collected
                .text
                .contains(media_dir.to_str().expect("utf8 path")),
            "output must contain the absolute path, got: {}",
            collected.text
        );
        assert!(
            collected.text.contains("(image/png)"),
            "output must report the returned media type, got: {}",
            collected.text
        );

        let events = sink.events();
        assert_eq!(
            events.len(),
            2,
            "expected one started/output pair: {events:?}"
        );
        match (&events[0], &events[1]) {
            (SinkEvent::Started(start), SinkEvent::Output(out)) => assert_eq!(start, out),
            other => panic!("expected Started then Output, got {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn several_images_yield_several_files_and_media_pairs() -> Result<()> {
        let png = encode(&make_png_bytes());
        let fake = FakeLlm::responding(vec![png.clone(), png], None);
        let fixture = TestDir::new();
        let sink = Arc::new(FakeSink::default());
        let (ctx, _pm) = build_ctx(
            fixture.path(),
            Arc::new(fake.clone()),
            Some(sink.clone() as Arc<dyn MediaSink>),
        );

        let collected = collect(CallParams::new("two cats").stream(ctx)).await;
        assert!(
            collected.error.is_none(),
            "unexpected error: {:?}",
            collected.error
        );

        let files = media_files(&fixture.path().join("media"))?;
        assert_eq!(files.len(), 2, "expected two saved images");
        assert_eq!(
            collected.text.matches("[Image: ").count(),
            2,
            "expected two image lines, got: {}",
            collected.text
        );
        assert!(
            collected.text.contains("Generated 2 images"),
            "expected plural hint, got: {}",
            collected.text
        );

        let events = sink.events();
        assert_eq!(
            events.len(),
            4,
            "expected two started/output pairs: {events:?}"
        );
        for pair in events.chunks(2) {
            match (&pair[0], &pair[1]) {
                (SinkEvent::Started(start), SinkEvent::Output(out)) => assert_eq!(start, out),
                other => panic!("expected Started then Output, got {other:?}"),
            }
        }
        let started: Vec<&String> = events
            .iter()
            .filter_map(|event| match event {
                SinkEvent::Started(id) => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(started.len(), 2);
        assert_ne!(
            started[0], started[1],
            "each image must have its own media id"
        );
        Ok(())
    }

    #[tokio::test]
    async fn n_and_output_format_omitted_when_unset() -> Result<()> {
        let fake = FakeLlm::responding(vec![encode(&make_png_bytes())], None);
        let fixture = TestDir::new();
        let (ctx, _pm) = build_ctx(fixture.path(), Arc::new(fake.clone()), None);

        let collected = collect(CallParams::new("a dog").stream(ctx)).await;
        assert!(
            collected.error.is_none(),
            "unexpected error: {:?}",
            collected.error
        );

        let requests = fake.requests();
        assert_eq!(requests.len(), 1);
        match &requests[0] {
            ImageRequest::Generate(params) => {
                assert_eq!(params.n, None, "n must be omitted when unset");
                assert_eq!(
                    params.output_format, None,
                    "output_format must be omitted when unset"
                );
                assert_eq!(params.background, "opaque");
            }
            other => panic!("expected a generate request, got {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn transparent_background_maps_to_background() -> Result<()> {
        let fake = FakeLlm::responding(vec![encode(&make_png_bytes())], None);
        let fixture = TestDir::new();
        let (ctx, _pm) = build_ctx(fixture.path(), Arc::new(fake.clone()), None);

        let mut transparent = CallParams::new("transparent logo");
        transparent.transparent_background = Some(true);
        let collected = collect(transparent.stream(ctx)).await;
        assert!(collected.error.is_none(), "{:?}", collected.error);

        let (ctx, _pm) = build_ctx(fixture.path(), Arc::new(fake.clone()), None);
        let collected = collect(CallParams::new("opaque logo").stream(ctx)).await;
        assert!(collected.error.is_none(), "{:?}", collected.error);

        let requests = fake.requests();
        let backgrounds: Vec<&str> = requests
            .iter()
            .map(|request| match request {
                ImageRequest::Generate(params) => params.background.as_str(),
                ImageRequest::Edit { params, .. } => params.background.as_str(),
            })
            .collect();
        assert_eq!(backgrounds, vec!["transparent", "opaque"]);
        Ok(())
    }

    #[tokio::test]
    async fn edit_request_carries_input_images() -> Result<()> {
        let fixture = TestDir::new();
        let session_root = fixture.path().to_path_buf();
        let input = session_root.join("input.png");
        std::fs::write(&input, make_png_bytes())?;

        let fake = FakeLlm::responding(vec![encode(&make_png_bytes())], None);
        let sink = Arc::new(FakeSink::default());
        let (ctx, pm) = build_ctx(
            &session_root,
            Arc::new(fake.clone()),
            Some(sink.clone() as Arc<dyn MediaSink>),
        );
        grant(&pm, "file_read", &session_root)?;

        let mut call = CallParams::new("add a hat");
        call.referenced_image_paths = Some(vec![input.to_str().expect("utf8 path").to_string()]);
        let collected = collect(call.stream(ctx)).await;
        assert!(
            collected.error.is_none(),
            "unexpected error: {:?}",
            collected.error
        );

        let requests = fake.requests();
        assert_eq!(requests.len(), 1);
        match &requests[0] {
            ImageRequest::Edit { images, .. } => {
                assert_eq!(images.len(), 1);
                assert_eq!(images[0].media_type, "image/png");
                assert!(!images[0].data.is_empty());
            }
            other => panic!("expected an edit request, got {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn edit_input_outside_file_root_is_denied_without_api_call() -> Result<()> {
        let fixture = TestDir::new();
        let session_root = fixture.path().join("session");
        let outside = fixture.path().join("outside");
        std::fs::create_dir_all(&session_root)?;
        std::fs::create_dir_all(&outside)?;
        let outside_file = outside.join("secret.png");
        std::fs::write(&outside_file, make_png_bytes())?;

        let fake = FakeLlm::responding(vec![encode(&make_png_bytes())], None);
        let sink = Arc::new(FakeSink::default());
        let (ctx, pm) = build_ctx(
            &session_root,
            Arc::new(fake.clone()),
            Some(sink.clone() as Arc<dyn MediaSink>),
        );
        pm.set_file_root(Some(session_root.clone()))?;

        let mut call = CallParams::new("edit it");
        call.output_path =
            Some(tcode_encoding::path_to_str(&session_root.join("edit.png"))?.to_owned());
        call.referenced_image_paths =
            Some(vec![outside_file.to_str().expect("utf8 path").to_string()]);
        let collected = collect(call.stream(ctx)).await;

        let error = collected.error.expect("expected a permission error");
        assert!(
            error.contains("web sessions can only access files inside the session directory"),
            "expected the confinement message, got: {error}"
        );
        assert!(fake.requests().is_empty(), "no API call must be made");
        assert!(sink.events().is_empty(), "no media event must be emitted");
        assert_eq!(media_files(&session_root.join("media"))?.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn at_most_five_image_inputs_enforced() -> Result<()> {
        let fixture = TestDir::new();
        let fake = FakeLlm::responding(vec![encode(&make_png_bytes())], None);
        let (ctx, _pm) = build_ctx(fixture.path(), Arc::new(fake.clone()), None);

        let mut call = CallParams::new("too many");
        call.referenced_image_paths = Some(
            (0..6)
                .map(|index| {
                    fixture
                        .path()
                        .join(format!("img{index}.png"))
                        .to_str()
                        .expect("utf8 path")
                        .to_string()
                })
                .collect(),
        );
        let collected = collect(call.stream(ctx)).await;

        let error = collected.error.expect("expected an error");
        assert!(
            error.contains("at most 5"),
            "expected the path-count limit message, got: {error}"
        );
        assert!(fake.requests().is_empty(), "no API call must be made");
        Ok(())
    }

    #[tokio::test]
    async fn hanging_provider_times_out_with_failure_event() -> Result<()> {
        let fake = FakeLlm::with(FakeState {
            supports: true,
            images: Vec::new(),
            output_format: None,
            error: None,
            hang: true,
            received: Vec::new(),
        });
        let fixture = TestDir::new();
        let sink = Arc::new(FakeSink::default());
        let (ctx, _pm) = build_ctx(
            fixture.path(),
            Arc::new(fake.clone()),
            Some(sink.clone() as Arc<dyn MediaSink>),
        );

        let mut call = CallParams::new("will hang");
        call.output_path =
            Some(tcode_encoding::path_to_str(&fixture.path().join("image.png"))?.to_owned());
        call.timeout_seconds = Some(1);
        let collected = collect(call.stream(ctx)).await;

        let error = collected.error.expect("expected a timeout error");
        assert!(
            error.contains("timed out") && error.contains('1'),
            "expected a timeout reporting the configured seconds, got: {error}"
        );

        let events = sink.events();
        assert_eq!(
            events.len(),
            2,
            "expected one started/failed pair: {events:?}"
        );
        match (&events[0], &events[1]) {
            (SinkEvent::Started(start), SinkEvent::Failed(failed)) => assert_eq!(start, failed),
            other => panic!("expected Started then Failed, got {other:?}"),
        }
        assert_eq!(media_files(&fixture.path().join("media"))?.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn timeout_default_is_used_when_unset() -> Result<()> {
        // A provider that returns immediately must not be affected by the default
        // timeout. This also exercises the `DEFAULT_TIMEOUT_SECS` fallback path.
        assert_eq!(crate::image_gen::DEFAULT_TIMEOUT_SECS, 300);
        let fake = FakeLlm::responding(vec![encode(&make_png_bytes())], None);
        let fixture = TestDir::new();
        let (ctx, _pm) = build_ctx(fixture.path(), Arc::new(fake.clone()), None);
        let collected = tokio::time::timeout(
            Duration::from_secs(5),
            collect(CallParams::new("quick").stream(ctx)),
        )
        .await?;
        assert!(
            collected.error.is_none(),
            "unexpected error: {:?}",
            collected.error
        );
        Ok(())
    }
}
