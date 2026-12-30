//! Generate or edit images with the provider's image API.

#[cfg(test)]
mod image_gen_tests;

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use llm_rs::image::{ImageInput, ImageParams, ImageRequest, ImageResponse};
use llm_rs::media::ContentPart;
use llm_rs::tool::{MediaSink, Tool, ToolContext};
use tcode_encoding::path_to_str;

use crate::file_permission::{check_file_read_permission, check_resolved_write_permission};
use crate::file_write_util::locked_write_no_follow;
use crate::media_util;

pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
const MAX_EDIT_IMAGES: usize = 5;
const MAX_EDIT_IMAGE_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageGenerationMode {
    Normal,
    Container,
    WebOnly,
}

pub const CONTAINER_IMAGE_GUIDANCE: &str = "IMPORTANT: In container mode, set `output_path` \
    inside the mounted project whenever you need the file in the container. Without \
    `output_path`, the image stays in the host session directory. The `bash` tool cannot \
    access that directory in the default container. Do not use `bash` to copy or move the \
    image from there.";

const DESCRIPTION: &str = "Generate a new image from a text prompt. To edit existing images, \
    specify local files in `referenced_image_paths`. Images uploaded through the web UI do \
    not have available file paths.\n\n\
    The provider can ignore `n` and `output_format`. The tool returns the actual paths and \
    media types. The user sees each image automatically. Do not add Markdown images or links.";

const PROJECT_GUIDANCE: &str = "For project assets, always set `output_path` on the first call. \
    Examples include game assets, icons, textures, illustrations, and website images. Use an \
    absolute file path in the project. This saves disk space because the tool does not keep \
    a session copy. Use the returned paths in the project. Omit `output_path` for a \
    conversation preview or when you do not know the destination.\n\n\
    The tool corrects the extension and adds _1, _2, etc. for multiple images. Write \
    permission applies to each final path after generation.";

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct GenerateImageParams {
    /// Describe the image or the change to make.
    prompt: String,
    /// Supply up to 5 local PNG, JPEG, or WebP file paths for an edit. Omit to generate a new image.
    referenced_image_paths: Option<Vec<String>>,
    /// For project assets, set an absolute host file path in the project on the first call.
    /// The parent directory must exist.
    output_path: Option<String>,
    /// Number of images to request (1-10). Omit to use the provider default.
    n: Option<u32>,
    /// Requested image size, for example "1024x1024" or "auto". The default is "auto".
    size: Option<String>,
    /// Requested quality: "low", "medium", "high", or "auto". The default is "auto".
    quality: Option<String>,
    /// Set true for a transparent background. The default is opaque.
    transparent_background: Option<bool>,
    /// Requested output format: "png", "jpeg", or "webp". Omit to use the provider default.
    output_format: Option<String>,
    /// Timeout in seconds for the image API call only (default 300).
    timeout_seconds: Option<u64>,
}

pub fn generate_image_tool(mode: ImageGenerationMode) -> Tool {
    let description = match mode {
        ImageGenerationMode::Normal => format!("{DESCRIPTION}\n\n{PROJECT_GUIDANCE}"),
        ImageGenerationMode::Container => {
            format!("{DESCRIPTION}\n\n{PROJECT_GUIDANCE}\n\n{CONTAINER_IMAGE_GUIDANCE}")
        }
        ImageGenerationMode::WebOnly => {
            format!("{DESCRIPTION}\n\nThe tool saves images in the session media directory.")
        }
    };
    let mut tool = Tool::new("generate_image", description, None, move |ctx, params| {
        generate_image(ctx, params, mode)
    })
    .with_self_managed_cancellation();
    if mode == ImageGenerationMode::WebOnly
        && let Some(properties) = tool
            .param_schema
            .as_object_mut()
            .and_then(|schema| schema.get_mut("properties"))
            .and_then(serde_json::Value::as_object_mut)
    {
        properties.remove("output_path");
    }
    tool
}

fn generate_image(
    ctx: ToolContext,
    params: GenerateImageParams,
    mode: ImageGenerationMode,
) -> impl tokio_stream::Stream<Item = Result<ContentPart, String>> {
    async_stream::stream! {
        let result = tokio::select! {
            biased;
            result = run(&ctx, params, mode) => result.map_err(|error| format!("{error:#}")),
            _ = ctx.cancel_token.cancelled() => {
                Err("Image generation was cancelled. Do not retry this call.".to_string())
            }
        };
        yield result;
    }
}

enum Destination {
    Session(PathBuf),
    Project(PathBuf),
}

async fn run(
    ctx: &ToolContext,
    params: GenerateImageParams,
    mode: ImageGenerationMode,
) -> Result<ContentPart> {
    let destination = match params.output_path {
        Some(path) => {
            ensure!(
                mode != ImageGenerationMode::WebOnly,
                "Web-only sessions cannot save images to a project."
            );
            Destination::Project(project_path(&path)?)
        }
        None => Destination::Session(
            ctx.session_dir
                .as_ref()
                .context("Cannot generate image: no session directory is configured.")?
                .media_dir(),
        ),
    };
    let llm = ctx
        .llm
        .as_ref()
        .context("Image generation is unavailable: no LLM provider is configured.")?;
    ensure!(
        llm.supports_image_generation(),
        "Image generation is not supported by the current provider."
    );
    let image_params = ImageParams {
        prompt: params.prompt,
        n: params.n,
        size: params.size,
        quality: params.quality,
        background: if params.transparent_background.unwrap_or(false) {
            "transparent"
        } else {
            "opaque"
        }
        .to_string(),
        output_format: params.output_format,
    };
    let paths = params.referenced_image_paths.unwrap_or_default();
    let request = if paths.is_empty() {
        ImageRequest::Generate(image_params)
    } else {
        ImageRequest::Edit {
            params: image_params,
            images: read_inputs(ctx, paths).await?,
        }
    };

    ensure!(
        !ctx.cancel_token.is_cancelled(),
        "Image generation was cancelled."
    );
    let mut pending = PendingMedia::new(ctx);
    let timeout_secs = params.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECS);
    let response = tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        llm.generate_image(request),
    )
    .await
    .map_err(|_| anyhow::anyhow!("Image generation timed out after {timeout_secs} seconds."))?
    .map_err(|error| anyhow::anyhow!("Image generation failed: {error}"))?;
    let count = response.images.len();
    ensure!(count > 0, "Image generation returned no images.");

    let (mut lines, hint) = match destination {
        Destination::Project(path) => (
            save_project_images(ctx, &path, response, pending).await?,
            "Use the returned paths directly.",
        ),
        Destination::Session(dir) => {
            let mut lines = Vec::with_capacity(count);
            for (index, encoded) in response.images.into_iter().enumerate() {
                if index > 0 {
                    pending = PendingMedia::new(ctx);
                }
                let image = decode_image(index, &encoded, response.output_format.as_deref())?;
                let (media, annotation) = media_util::save_raw_image_to_media(
                    image.bytes,
                    image.media_type,
                    image.extension,
                    &dir,
                )
                .await
                .context("Failed to save generated image")?;
                pending.finish(|sink, id| sink.media_output(id, media));
                lines.push(annotation);
            }
            let hint = if mode == ImageGenerationMode::Container {
                CONTAINER_IMAGE_GUIDANCE
            } else {
                ""
            };
            (lines, hint)
        }
    };
    let noun = if count == 1 { "image" } else { "images" };
    lines.push(format!(
        "Generated {count} {noun}. To edit an image, pass its path in `referenced_image_paths`. \
         The user can already see the result. Do not add Markdown images or links."
    ));
    if !hint.is_empty() {
        lines.push(hint.to_owned());
    }
    Ok(ContentPart::Text(lines.join("\n")))
}

async fn read_inputs(ctx: &ToolContext, paths: Vec<String>) -> Result<Vec<ImageInput>> {
    ensure!(
        paths.len() <= MAX_EDIT_IMAGES,
        "referenced_image_paths accepts at most {MAX_EDIT_IMAGES} paths, got {}.",
        paths.len()
    );
    let mut images = Vec::with_capacity(paths.len());
    for raw in paths {
        let path = tokio::fs::canonicalize(&raw)
            .await
            .with_context(|| format!("Failed to resolve referenced image {raw}"))?;
        check_file_read_permission(&ctx.permission, &path, false).await?;
        let name = path_to_str(&path)?;
        let metadata = tokio::fs::metadata(&path)
            .await
            .with_context(|| format!("Failed to read referenced image {name}"))?;
        ensure!(
            metadata.len() <= MAX_EDIT_IMAGE_BYTES,
            "Referenced image {name} is too large ({} bytes, max {MAX_EDIT_IMAGE_BYTES} bytes).",
            metadata.len()
        );
        let media_type = edit_media_type(&path).with_context(|| {
            format!("referenced_image_paths must be png, jpg, jpeg, or webp files: {name}")
        })?;
        let data = tokio::fs::read(&path)
            .await
            .with_context(|| format!("Failed to read referenced image {name}"))?;
        images.push(ImageInput {
            media_type: media_type.to_string(),
            data,
        });
    }
    Ok(images)
}

fn project_path(raw: &str) -> Result<PathBuf> {
    let path = Path::new(raw);
    ensure!(
        path.is_absolute() && !raw.ends_with('/') && !raw.ends_with("/."),
        "output_path must be an absolute file path: {raw}"
    );
    let name = path
        .file_name()
        .context("output_path must include a file name.")?;
    let parent = path
        .parent()
        .context("output_path must have a parent directory.")?
        .canonicalize()
        .with_context(|| format!("Cannot resolve the parent directory for {raw}"))?;
    ensure!(parent.is_dir(), "The parent of {raw} must be a directory.");
    let path = parent.join(name);
    target_metadata(&path)?;
    Ok(path)
}

fn target_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    let name = path_to_str(path)?;
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => bail!(
            "The image destination must be a regular file. Directories and symbolic links are invalid: {name}"
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Cannot check image destination {name}")),
    }
}

struct DecodedImage {
    bytes: Vec<u8>,
    media_type: &'static str,
    extension: &'static str,
}

fn decode_image(index: usize, encoded: &str, format: Option<&str>) -> Result<DecodedImage> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .with_context(|| format!("Failed to decode image {} from the provider", index + 1))?;
    ensure!(!bytes.is_empty(), "The provider returned an empty image.");
    let (media_type, extension) =
        media_util::sniff_image_type(&bytes).unwrap_or_else(|| format_to_media_type(format));
    Ok(DecodedImage {
        bytes,
        media_type,
        extension,
    })
}

fn final_path(path: &Path, image: &DecodedImage, index: usize, count: usize) -> Result<PathBuf> {
    let mut name = path
        .file_stem()
        .context("Missing image file name")?
        .to_owned();
    if count > 1 {
        name.push(format!("_{}", index + 1));
    }
    name.push(".");
    if edit_media_type(path) == Some(image.media_type) {
        name.push(path.extension().context("Missing image extension")?);
    } else {
        name.push(image.extension);
    }
    Ok(path.with_file_name(name))
}

struct ProjectImage {
    image: DecodedImage,
    path: String,
    mtime: Option<SystemTime>,
}

async fn save_project_images<'a>(
    ctx: &'a ToolContext,
    path: &Path,
    response: ImageResponse,
    mut pending: PendingMedia<'a>,
) -> Result<Vec<String>> {
    let count = response.images.len();
    let mut outputs = Vec::with_capacity(count);
    let mut existing = HashSet::new();
    for (index, encoded) in response.images.into_iter().enumerate() {
        let image = decode_image(index, &encoded, response.output_format.as_deref())?;
        let target = final_path(path, &image, index, count)?;
        let path = path_to_str(&target)?.to_owned();
        let mtime = match target_metadata(&target)? {
            Some(metadata) => {
                ensure!(
                    existing.insert((metadata.dev(), metadata.ino())),
                    "Duplicate image destination: {path}"
                );
                Some(
                    metadata
                        .modified()
                        .with_context(|| format!("Cannot read the modification time for {path}"))?,
                )
            }
            None => None,
        };
        outputs.push(ProjectImage { image, path, mtime });
    }
    for output in &outputs {
        let action = if output.mtime.is_some() {
            "Overwrite"
        } else {
            "Create"
        };
        let summary = format!(
            "{action} {} ({}; {} bytes)",
            output.path,
            output.image.media_type,
            output.image.bytes.len()
        );
        check_resolved_write_permission(
            &ctx.permission,
            Path::new(&output.path),
            &format!("{summary}?"),
            &summary,
            "txt",
        )
        .await?;
    }
    let mut lines = Vec::with_capacity(count);
    for ProjectImage { image, path, mtime } in outputs {
        if !lines.is_empty() {
            pending = PendingMedia::new(ctx);
        }
        let result =
            locked_write_no_follow(Path::new(&path), &image.bytes, mtime, &ctx.cancel_token).await;
        if let Err(error) = result {
            lines.push(format!("Failed to save {path}: {error:#}"));
            bail!("{}", lines.join("\n"));
        }
        lines.push(format!("[Image: {path} ({})]", image.media_type));
        pending.finish(|sink, id| sink.media_project_output(id, path));
    }
    Ok(lines)
}

fn format_to_media_type(output_format: Option<&str>) -> (&'static str, &'static str) {
    match output_format {
        Some("jpeg") | Some("jpg") => ("image/jpeg", "jpg"),
        Some("webp") => ("image/webp", "webp"),
        _ => ("image/png", "png"),
    }
}

fn edit_media_type(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

struct PendingMedia<'a>(Option<(&'a dyn MediaSink, String)>);

impl<'a> PendingMedia<'a> {
    fn new(ctx: &'a ToolContext) -> Self {
        Self(
            ctx.media_sink
                .as_deref()
                .map(|sink| (sink, sink.media_started())),
        )
    }

    fn finish(&mut self, emit: impl FnOnce(&dyn MediaSink, &str)) {
        if let Some((sink, id)) = self.0.take() {
            emit(sink, &id);
        }
    }
}

impl Drop for PendingMedia<'_> {
    fn drop(&mut self) {
        self.finish(|sink, id| sink.media_failed(id));
    }
}
