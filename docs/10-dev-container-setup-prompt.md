# Dev Container Setup Prompt

Copy the text below into a session opened in the project you want to containerize.

```text
Create a development container for the project in the current directory.

## Deliverables

- Dockerfile.dev installs the required development tools and native dependencies at approved versions.
- build-dev-container.sh builds the approved image with the confirmed engine. It resolves its context from its own location, including when invoked outside the project.
- run-dev-container.sh initializes the container, opens an interactive shell, manages storage and cleanup, and prints host tcode usage and the optional default-configuration hint.

These are the only deliverables. Put them at the confirmed locations.

## Before you change files

Follow the supplied project instructions. Inspect only the project, the requested host configuration files, and exact named resources.

Collect these project details:

- Name, physical absolute path, required external sources, and symlink targets.
- Languages, manifests, lockfiles, declared versions, and commands for build, test, format, lint, and code generation.
- Native dependencies, services, environment variables, ports, secrets, and existing caches, dependencies, and outputs.
- Required development tools, separately from optional or production tools.

Check the host operating system, architecture, and available engines. Check whether the engine is local and rootless.

Summarize the plan. Confirm the engine (Docker or Podman), filenames and locations, project-based image, container, and volume names, versions, optional tools, mounts, storage, and ports. Identify any build output path that makes the host do a full rebuild when the host and container share it. Never switch the engine without approval. Wait for confirmation before you implement. Extra files or application configuration changes require approval.

## Requirements

- Keep the scripts short and executable. Do not add general management. Write discovered paths and names directly in the commands.
- Build and start the container on the host. Mount the live checkout read-write at the same absolute path. Do not mount any other host path outside the project without approval. This includes external sources and symlink targets. Read-only Git configuration files are allowed as specified below. Explicit working directories must exist on both sides. Stop if a remote engine cannot access the checkout.
- Use the declared versions. Do not change manifests or lockfiles. Do not select arbitrary latest versions. Do not bake secrets into the image. Do not copy source code as the workspace. Use only approved services, environment variables, and ports.
- Include Bash, an external test executable, procps-compatible pgrep and ps, grep, sort, head, and tr. Set the required PATH, cache, and output environment variables in the image or container configuration. Do not rely on activation or shell profiles.
- Keep storage as simple as possible. Use one project-named persistent volume for downloads, tool caches, and installed dependencies. Keep build and generated outputs in the checkout so the host can see them. Add a second project-named volume only when a shared build output path makes the host do a full rebuild. The Rust target directory is the example: mixed host and container metadata invalidates the host build. Do not isolate other build outputs without this conflict. Volumes must survive stop, recreation, and image rebuilds, independently of host dependencies and builds. Persist Rust incremental state when you isolate the Rust target directory. Limit reset instructions to these project volumes.
- Use the supported cache and output paths of the tools. Mount volume subdirectories when necessary. Mounts must not hide installed tools. Do not copy host dependencies or builds. Initialize dependencies after you attach the mounts. Make initialization safe to repeat. Complete initialization before the shell opens. Tell the user how to refresh dependencies or rerun initialization after manifests, lockfiles, or toolchains change.
- Limit ownership fixes to container-owned storage. Never recursively change ownership of host storage. Never delete the host checkout or host caches. Do not prune unrelated storage. Tell the user that container commands can write to the checkout. If you isolate a conflicting output path, tell the user that the nested mount hides it from host tools.
- Run in the foreground and open an interactive Bash shell unless the user asks for something else. Remove the container automatically after exit or interruption. Release the container name and preserve the volumes. Before startup, remove only stopped container leftovers of the approved name. A missing name is harmless. Reuse an existing project volume and do not fail when the volume name exists. Do not remove project volumes during startup. Never force-stop a running container without approval.
- Give a writable, isolated HOME at the forwarded absolute path. Do not use a persistent volume for HOME by default. HOME must survive stop and start of the same container, but not recreation. Never mount the entire host HOME. Propose read-only mounts of relevant existing Git configuration files, including .gitconfig and .global_ignore, at identical absolute paths. Check file existence first. Read private contents only when necessary and with approval. Ask about other includes or helpers. Credentials, keys, engine sockets, broad mounts, and privilege require approval.

### Run script output

The run script must print usage and tell the user to keep the foreground shell open. Tell the user to start host tcode from another host terminal at the project root with this command:

    tcode -c <container-name> --container-runtime <confirmed-runtime>

Include the optional default-configuration hint only in the run script output. Do not add it to the README or the handoff.

The hint must tell the user to run tcode project-config-path on the host from the physical project root. Explain that the command prints a directory, not a file path. Tell the user to edit config.toml in that directory. Create the directory and file when necessary. Preserve existing keys and sections. Add these top-level keys before any section headers:

    container = "<container-name>"
    container_runtime = "<confirmed-runtime>"

Then tell the user to start a fresh plain host tcode session from the same root while the container runs. Do not change the configuration automatically.

## tcode behavior

- tcode runs on the host and needs an already running container. It does not build or start the container.
- Each Bash call uses a non-interactive, non-login shell. It runs this command:

      <engine> exec --user <uid>:<gid> -e HOME=<host-home> -w <absolute-host-workdir> <container> bash -c <command>

- Docker uses the host UID and primary GID. Podman forces 0:0 and expects a rootless engine to map this to the host user. Guard against a rootful Podman that writes root-owned files. --userns keep-id can break this mapping.
- The exec arguments override USER and WORKDIR. tcode forwards the host HOME (or /root), but it does not create or mount it. The container must provide HOME.
- File tools stay on the host and do not translate paths. Use the same absolute paths on the host and in the container.
- At startup, tcode checks that the container runs, Bash is available, and a host marker is visible at the same path. It does not check write permission for the execution user.

## Verification

Ask separately before you build, start, or test containers. File approval does not approve these operations. Skip runtime checks when the user already tested the container or declines. Static checks are permitted.

With permission, use the tcode exec arguments to verify identity, working directory, HOME, PATH, writable checkout, HOME and storage, same-path marker visibility, tool versions, dependencies, any isolated build volume, persistence, and the agreed build, lint, and test commands. Verify that startup succeeds when the approved container name and volumes already exist. Remove disposable markers. Protect active containers and host builds. Skip unapproved paid or optional tests.

## Finish

Give a short handoff in plain, complete sentences. Tell the user how to build and run the container with the scripts from the host. Tell the user how to use host tcode and how to exit the shell or rerun the run script. Mention remaining verification limitations, including checks that were not run. Ask if the user wants the handoff usage instructions in the README. Wait for explicit approval before you edit the README.
```
