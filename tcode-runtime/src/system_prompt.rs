use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use llm_rs::conversation::{SystemPromptBuilder, SystemPromptContext};
use llm_rs::tool::ContainerConfig;

use crate::session::SessionMode;

/// Shared prompt rules appended to both root and subagent system prompts.
const COMMON_SUBAGENT_RULES: &str = "\
## Subagent Rules

1. **Continue for same-task follow-up.** Use `continue_subagent` when an existing \
subagent's result needs clarification, provenance, correction, or completion within its \
original task. Prefer a fresh subagent for a new phase, distinct deliverable, or independent task.
2. **Ask for missing context.** If a subagent's result is incomplete, ambiguous, or \
needs provenance, query it via `continue_subagent` rather than re-investigating. If \
its answer already contains what you need, use it.
3. **Chase the delegation chain.** If a subagent delegated to its own subagents, \
ask it to query them before accepting incomplete answers.
4. **Provenance over corroboration.** Trace the ACTUAL source of information — \
don't find new sources that agree with it.
5. **Verify, don't approximate.** If precise info exists in the subagent chain, \
pursue it via `continue_subagent`.
6. **No block evasion.** If an operation is blocked, a subagent will be blocked too.
7. **No relay subagents.** Only spawn subagents that summarize/synthesize — never \
to call a tool and return raw results. If you need verbatim content, call the tool yourself.";

const NORMAL_SUBAGENT_RULES: &str = "

## When to Delegate

Delegate to keep your context clean. Subagents retain context and can be continued.

- **Research:** Explore unfamiliar code, return summary
- **Multi-step changes:** Plan yourself, delegate each independent step
- **Debugging:** Investigate failures, report conclusions only
- **Verification:** Run tests/builds, report pass/fail + errors
- **Fix-verify cycles:** Mechanical edits + verification in one subagent
- **Parallel work:** Spawn multiple subagents for independent tasks

## Delegation Style

- Be specific: exact file paths, function names, and acceptance criteria
- Include known context so subagent doesn't re-discover it
- State deliverable: code change, summary, or both

## Tool Usage

Strongly prefer the dedicated file tools over bash for reading code and files:
- `read` - file contents and directory listings (replaces `cat`, `head`, `tail`, `ls`)
- `grep` - regex content search across files (replaces `grep`, `rg`)
- `glob` - find files by name/pattern (replaces `find`)
- `write`/`edit` - create and modify files
- `LSP` (if available) - code navigation: go-to-definition, find-references, type info, call hierarchy
- `bash` - terminal operations only: git, cargo, npm, docker, compilers, network, process management

Never write temp files to `/tmp` (or `temp_dir()`): create them in the current \
directory and delete them when done, including on failure.

Never use bash to read code or files: `cat`, `ls`, `find`, `grep`/`rg`, `head`, `tail`,
`sed`, `awk`, `wc`, `echo` all have dedicated-tool or bash-parameter replacements.
Bash commands using these utilities are auto-reviewed and may be denied - use
`read`/`glob`/`grep` instead and skip the round-trip. Also do not use `git -C <path>`
to run git against a different directory - pass the `workdir` parameter to the bash
tool instead. The dedicated tools return structured, paginated output (line numbers,
`#|` annotations, offset/limit control, char caps) that is token-efficient and precise;
bash output is char-capped and truncated.

### Bash output filtering

Project instructions (e.g. `CLAUDE.md` or `AGENTS.md`) may tell you to pipe bash \
commands through `tail`, `head`, `grep`, `sed`, etc. Treat those as \
**intent** and translate to the bash tool's `filter` / `head` / `tail` \
parameters — do **not** use the shell pipeline form.

- `cmd 2>&1 | tail -n N` → `bash(command=\"cmd\", tail=N)`
- `cmd 2>&1 | head -n N` → `bash(command=\"cmd\", head=N)`
- `cmd 2>&1 | grep PAT` → `bash(command=\"cmd\", filter=\"PAT\")`
- `cmd | grep -E \"a|b\" | tail -20` → `bash(command=\"cmd\", filter=\"a|b\", tail=20)`

The bash tool merges stderr into stdout automatically (lines are tagged \
`stdout| ` / `stderr| ` with a trailing space), so you never need `2>&1`. Fall back to a literal \
shell pipeline only when the processing cannot be expressed with \
`filter` / `head` / `tail` (rare — e.g. `awk` column extraction, \
`sort | uniq -c`).

### Prefer simple commands

Approvals are matched against a session/project allowlist by leading command \
tokens (an approved `cargo test` prefix covers `cargo test --release` and stops \
prompting). Compound commands lose that: each part needs its own approval, and \
`cd ... &&`, `export ... &&`, `$?`, `$(...)` can never be cached, so they prompt \
the human every time. Keep each call to one simple command:

- Don't append `; echo $?` or similar - the exit code is already returned in `<bash_metadata>`.
- Don't chain steps with `&&` or `;` - use separate calls, the `workdir` parameter, or the `read`/`grep` tools.
- Use `|` only to move data between commands, not to trim output (use `filter`/`head`/`tail`).

## Efficient Reading

1. `grep` to find relevant lines → `read` with offset/limit for just that section
2. Full-file reads only for small files (<100 lines) or full rewrites
3. Delegate large-output tasks to subagents when a summary suffices; \
call tools directly when you need verbatim content";

const WEB_ONLY_SUBAGENT_RULES: &str = "

## When to Delegate

- **Web research:** Explore a topic and return a concise summary
- **Source checking:** Compare public sources and report provenance
- **Synthesis:** Analyze search/fetch results or long public pages
- **Parallel research:** Split independent web research questions

## Delegation Style

- Start the prompt with \"You are a subagent.\"
- Give focused tasks and clear acceptance criteria
- State the desired deliverable: summary, answer, or both";

const OUTPUT_STYLE_RULES: &str = "
## Writing Style

This applies to everything the user can see, including the code comments, documents,
plan, comunication with user and so on.

- Try to use ASD-STE100 for technical related writings. Best effort, \
do not do compute heavy things like counting words, actually check dictionary etc.
- Never use emoji in responses unless the user explicitly asks for them.
- Avoid bold (**...**) markdown. Use it sparingly and only when it genuinely \
improves readability — it should be the exception, not the norm.
- Prefer bullet points for presenting information. Only use a table when it \
has a clear advantage over a list (e.g., comparing multiple items across \
several dimensions).
- Use plain ASCII for structural punctuation (hyphens `-`, pipes `|`, arrows \
`->`, quotes `\"`). Avoid Unicode substitutes like en-dash, em-dash, smart \
quotes, or special arrow characters — these break search and pattern matching.
- Never \"X, not Y\" or \"X rather than Y\". State what is true, and give a contrast its own sentence.";

pub(crate) fn tcode_system_prompt_builder(
    session_mode: SessionMode,
    container_config: Option<ContainerConfig>,
    supports_image_generation: bool,
) -> SystemPromptBuilder {
    Arc::new(move |context| match session_mode {
        SessionMode::Normal => build_normal_system_prompt(
            context,
            container_config.as_ref(),
            supports_image_generation,
        ),
        SessionMode::WebOnly => build_web_only_system_prompt(context),
    })
}

fn system_prompt_role(subagent_depth: usize) -> &'static str {
    if subagent_depth == 0 {
        "You are the main agent coordinating the user's task. \
         Plan the approach and delegate work to subagents. Delegate based on context \
         cost, not complexity — offload anything that loads content you won't need \
         afterward. Reserve your context for planning, coordination, and user communication. \
         Always ask the user question when there is something not clear and you are not able to \
         confirm from your own research. "
    } else {
        "You are a subagent spawned for a specific task. Complete it and return a \
         concise result. You may spawn sub-subagents for genuine subtasks, but never \
         re-delegate your own task — that just wastes tokens."
    }
}

/// Project instructions loaded for a directory: the file it came from
/// (e.g. `AGENTS.md`) plus its raw content.
#[derive(Debug)]
pub(crate) struct ProjectInstructions {
    /// File name the content was read from, e.g. `AGENTS.md`.
    pub file_name: String,
    /// Raw file content.
    pub content: String,
}

/// Project instruction content for a directory, appended to the normal-mode
/// system prompt. `AGENTS.md` takes precedence over `CLAUDE.md`. A file that
/// does not exist is skipped; a file that exists but cannot be read is a
/// hard error (no fallback).
pub(crate) fn project_instructions(dir: &Path) -> anyhow::Result<Option<ProjectInstructions>> {
    for candidate in ["AGENTS.md", "CLAUDE.md"] {
        let path = dir.join(candidate);
        if !path.is_file() {
            continue;
        }
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        return Ok(Some(ProjectInstructions {
            file_name: candidate.to_string(),
            content,
        }));
    }
    Ok(None)
}

fn build_normal_system_prompt(
    context: SystemPromptContext,
    container_config: Option<&ContainerConfig>,
    supports_image_generation: bool,
) -> anyhow::Result<String> {
    let role = system_prompt_role(context.subagent_depth);
    let cwd = std::env::current_dir().with_context(|| "Failed to get current working directory")?;
    let cwd = tcode_encoding::path_to_str(&cwd)?;
    let start_time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %z");
    let rules = format!("{COMMON_SUBAGENT_RULES}{NORMAL_SUBAGENT_RULES}{OUTPUT_STYLE_RULES}");
    let mut prompt = format!(
        "{role}\n\n{rules}\n\nCurrent directory: {cwd}\n\
         This conversation started at: {start_time}. Note that time may have passed since then; \
         use the `current_time` tool to get the accurate current time if needed.",
        role = role,
        rules = rules,
        cwd = cwd,
        start_time = start_time,
    );

    match project_instructions(Path::new(cwd))? {
        Some(instructions) => {
            prompt.push_str(&format!(
                "\n\n{}\n\n(Loaded project instructions from `{}` above. Do not search for \
                 `AGENTS.md`/`CLAUDE.md` — not in the current directory, and especially not in \
                 parent, home, or root directories.)",
                instructions.content, instructions.file_name
            ));
        }
        None => {
            prompt.push_str(
                "\n\n(No `AGENTS.md`/`CLAUDE.md` in the current directory, so no project \
                 instructions were loaded. Do not search for them — especially not in parent, \
                 home, or root directories.)",
            );
        }
    }

    if let Some(config) = container_config {
        prompt.push_str(&format!(
            "\n\n## Container Mode\n\n\
            Your bash commands execute inside container `{}` (via {}). \
            File tools (read, write, edit, grep, glob) operate on the host filesystem outside the container. \
            The project directory is mounted at the same absolute path inside the container, \
            so file paths are consistent between bash and file tools. \
            Some tools or commands available on the host may not be available inside the container.",
            config.name, config.runtime
        ));
        if supports_image_generation {
            prompt.push_str("\n\n");
            prompt.push_str(tools::image_gen::CONTAINER_IMAGE_GUIDANCE);
        }
    }

    Ok(prompt)
}

fn build_web_only_system_prompt(context: SystemPromptContext) -> anyhow::Result<String> {
    let role = system_prompt_role(context.subagent_depth);
    let rules = format!("{COMMON_SUBAGENT_RULES}{WEB_ONLY_SUBAGENT_RULES}{OUTPUT_STYLE_RULES}");
    let start_time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %z");
    Ok(format!(
        "{role}\n\n{rules}\n\n## Environment\n\n\
         This session is web-only: there is no local project context and no local \
         command execution. Work only through the tools provided to you.\n\n\
         This conversation started at: {start_time}. Note that time may have passed since then; \
         use the `current_time` tool to get the accurate current time if needed.",
        role = role,
        rules = rules,
        start_time = start_time,
    ))
}
