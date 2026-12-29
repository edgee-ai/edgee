# AGENTS.md

Context for coding agents working in this repository. `CLAUDE.md` is a symlink to this file.

## What Edgee is

Edgee builds AI models that supervise AI agents, starting with coding agents.
Edgee Cloud SAS is based in Paris and has a US subsidiary, Edgee Corporation (Delaware).

### Brand signatures

Use the wording, capitalization and punctuation for the relevant context.

| Usage | Signature |
| --- | --- |
| Corporate baseline | Reflex Models for AI agents. |
| Homepage | AI agents can reason. Now they need reflexes. |
| Elevator pitch | We give AI agents reflexes. |
| Mission | We build AI models that supervise AI agents. |
| Vision | Every intelligence needs reflexes. |
| Gateway | Own Your Intelligence. |

Use the corporate baseline in the [README](README.md). In command help, prompts and errors,
lead with the action the developer can take. Keep marketing copy out of terminal output.

### Reflex Models

**Reflex** is the model family. **Reflex Code** is our first Reflex Model for coding agents.
Use initial capitals for both names. A Reflex Model is designed to evaluate an agent’s progress
while it works and help decide when to intervene.

- **Research preview.** Reflex Code runs locally, classifies a developer’s request by task type
  and complexity, and interprets feedback in context. It can pass labels and a confidence score
  to a decision system such as Edgee Gateway. With `edgee launch`, local classification does not
  determine where the coding agent sends its model requests. With `edgee reflex claude`, the
  bundled mod uses it to pick the Claude model and effort of each turn, without the Gateway.
- **Research goals.** We’re evaluating when to recommend a model switch or a change of plan.
  The Learning Center is in development for teams that want to fine-tune Reflex Code with
  feedback from their own workflows. Label examples of these capabilities as simulations.
- **Access.** The weights are public on [Hugging Face](https://huggingface.co/edgee/reflex-code):
  `edgee reflex claude` runs them with no account. The CLI and Gateway work independently of the
  preview. Link to the [preview](https://www.edgee.ai/reflex-code) when relevant.

### Edgee Gateway

Use **Edgee** for the company, **Edgee Gateway** for the product, **Gateway** in short labels,
and **AI Gateway** for the category. Use this description verbatim when introducing the Gateway.

> Edgee Gateway routes requests from coding agents to model providers. Developers keep the tools
> they love. Platform teams choose the models, set the rules, and control the bill.

The Gateway serves engineering teams, especially organizations with 150+ developers.
VPs of Engineering, CTOs and platform teams need visibility into usage and control over costs.
Developers can keep existing provider plans, including Claude Team and Enterprise subscriptions,
use their own API keys or use Edgee credits.

Use **up to 50% lower token costs** for routing in a configured Gateway.
Keep “up to” with the number. Do not attribute that figure to Reflex Code alone, the CLI,
or a rerouting strategy.

When comparing Edgee Gateway with OpenRouter or LiteLLM, show how the CLI launches existing
coding agents without changes to project code. Use concrete examples of team policies,
per-developer usage reporting and routing with existing provider plans.

## Repository scope

This repository ships the **Edgee CLI** (`edgee`), an open-source Rust binary under Apache 2.0.
It handles agent launch, authentication, profiles, settings, session stats, aliases, the Claude
Code mod and the local relay for desktop apps. The [contribution guide](CONTRIBUTING.md)
describes which changes belong here.

Edgee Gateway is proprietary. It runs in Edgee’s cloud or as a licensed on-premise deployment.
Its routing, Strategies, metering, billing and observability implementations live
in a separate private repository. Keep the CLI focused on configuration and session controls.
The CLI license covers the code in this repository. It does not grant rights to the Gateway
or Reflex Code model weights.

**Verify the right binary is installed** (there is an unrelated package also named `edgee`):

```bash
edgee --version  # Should show "edgee 0.4.0" (or newer — see Cargo.toml)
edgee stats      # Should print session token stats (NOT "command not found")
```

## CLI surface

Entry point: `src/main.rs`. Subcommands declared in `src/commands/mod.rs`:

- `edgee launch {claude|codex|opencode|codebuddy|crush|cursor|copilot-vscode|claude-desktop|codex-desktop}`
  — launches a coding agent or app through Edgee. CLI agents get gateway env/headers; `cursor`,
  `copilot-vscode`, and `claude-desktop` go through the hidden relay; `codex-desktop` patches
  `$CODEX_HOME/config.toml` instead of relaying. Naming rules:
  [`src/commands/launch/README.md`](src/commands/launch/README.md) — **read it before adding a
  target**. Implementation per target under `src/commands/launch/`.
- `edgee print-config [--copy] <harness>` — prints what `edgee launch <harness>` would inject
  (command, env, generated files, relay wiring) and exits without side effects; every launch
  target must keep supporting it (`src/commands/launch/preview.rs`, launch README section
  `edgee print-config`).
- `edgee auth {login|status|list|switch}` — OAuth-style flow against the Edgee console. See
  `src/api.rs` and `src/commands/auth/`.
- `edgee stats` (visible alias `report`) — session token counts and routing savings.
- `edgee statusline`: the Copilot CLI statusline. Bare it renders the line, `--wrap <cmd>` merges it
  with a statusLine of the user's own, `copilot install|uninstall` manages `~/.copilot/settings.json`
  (README's GitHub Copilot CLI statusline section). Launch re-checks the entry on every run and points
  it at the launching binary through `EDGEE_BIN`.
- Claude Code inline UI lives in `mods/edgee/`. Claude no longer uses `edgee statusline`; Claude
  launch cleans legacy user/project-local settings via `src/commands/claude_settings.rs`.
- `edgee alias` — installs CLI PATH shims/shell aliases and desktop app wrappers (`cursor`,
  `copilot-vscode`, `intellij`, `phpstorm`, `android-studio`, `copilot-desktop`, `copilot-xcode`, `claude-desktop`, `codex-desktop`)
  when the host app is installed.
- `edgee reflex {claude|pull|status|check|rm|stop}`: Reflex Code on this machine. `claude` starts
  Claude Code with `mods/reflex`, which picks each turn's model and effort. It must never call Edgee
  (no login, key, gateway or update check) and is not an `edgee launch` target. Its policy
  (`mods/reflex/hooks/policy.ts`) is public and deliberately simple: do not port the Gateway's
  routing algorithm or its tuning into it.
- `edgee relay` — hidden (`hide = true`). Local MITM proxy powering the app launch targets;
  transport is an implementation detail, not public UX.
- `edgee reset` — clears credentials.
- `edgee update` (visible alias `self-update`) — compiled in only under the `self-update` feature
  (on by default).

Root flag: `-p/--profile` overrides the active profile. It must come **before** the subcommand (`edgee -p dev launch claude`).

**Argv rule for `launch`: everything after the target name belongs to the agent.** A flag declared on the target — or a clap `global` arg — wins against the target's `trailing_var_arg` passthrough whenever the user puts it first, silently swallowing an identically-named agent flag. `-p/--profile` used to do this to Claude Code's `-p/--print`, turning `claude -p "my prompt"` into a switch to a profile named "my prompt", so `profile` is deliberately **not** `global`. Two defenses, both load-bearing:

- Don't add flags to a launch target unless the agent has no flag of that name (`--relay` on `claude` is the one such case), and never make a root arg `global`. Pinned by `edgee_flags_do_not_shadow_agent_flags` in `src/commands/launch/mod.rs`.
- The shims `edgee alias` writes end their launch command with `--` (`edgee launch claude -- "$@"`), so the aliased path is immune regardless. clap consumes that first `--` and forwards any later one.

Injected agent flags have a matching hazard: pass any flag the agent declares **variadic** as `--flag=value`, never `--flag value`, or it consumes the user's trailing args — a space-separated `--allowedTools` ate both `claude mcp add …` and the user's prompt. See `mcp_injection_args` in `src/commands/launch/claude.rs`.

## Repo map

```text
src/
  main.rs              # clap entry point, profile resolution, dispatch
  api.rs               # Edgee console API client
  config.rs            # credentials.toml, profiles
  crypto.rs            # X25519 + argon2 for E2EE debug logs
  git.rs               # repo/branch detection for session attribution
  version_check.rs     # update nag (EDGEE_NO_UPDATE_CHECK to silence)
  commands/
    launch/            # one module per target + README.md naming rules
    auth/              # login, status, list, switch
    settings/          # agent.rs (per-key)
    claude_settings.rs # migration cleanup for the retired Claude statusline integration
    statusline/        # render, wrap, copilot (settings.json install/uninstall)
    alias/             # PATH shims + desktop.rs app wrappers
    relay/             # hidden MITM proxy (hudsucker + rcgen)
    util/session_log/  # session tracking
```

## Development commands

```bash
cargo build                   # debug
cargo build --release         # optimized
cargo run -- <command>        # run directly, e.g. cargo run -- launch claude
cargo install --path .        # install locally

cargo test                    # all tests
cargo test <name>             # a single test
cargo test -- --nocapture     # with stdout

cargo check                   # typecheck only
cargo fmt --all               # format
cargo clippy --all-targets    # lint (CI runs with -D warnings)
```

### Pre-commit gate (mandatory)

```bash
cargo fmt --all && cargo clippy --all-targets && cargo test --all
```

### Releases

Releases are cut by `.github/workflows/release.yml` on tag: it builds seven targets
(x86_64/aarch64 × linux-gnu/linux-musl, x86_64/aarch64 macOS, x86_64 Windows MSVC), publishes the
GitHub release, and updates the Homebrew tap formula. There is **no** DEB/RPM packaging in this
repo — don't add `cargo deb` / `cargo generate-rpm` steps without asking.

`.github/workflows/check.yml` runs `cargo check` (unix + windows), `cargo fmt --check`, and
`cargo clippy --all-targets -- -D warnings`.

## Code conventions

- **Edition**: pinned to Rust edition 2021 in `Cargo.toml` — don't rely on edition-2024-only syntax.
- **MSRV**: Rust stable 1.89 or later (see CONTRIBUTING.md).
- **`use` statement grouping**: blank-line-separated blocks, in this order:
  1. `std::...`
  2. external crates (crates.io dependencies)
  3. internal (`crate::...`, `super::...`)

  Apply the three-block grouping to new and edited code going forward.
- **Naming**: modules `snake_case` (`copilot_vscode.rs`), clap subcommand names hyphenated
  (`copilot-vscode`), structs/enums `PascalCase`, constants `SCREAMING_SNAKE_CASE`.
- **Errors**: `anyhow::Result` throughout the CLI; `?` for early return, `.context()` to add
  meaning at boundaries.
- **User-facing output**: `colored` / `console` for styling. Keep messages short and actionable;
  every error a user can hit should say what to do next.

## Build verification (mandatory)

**CRITICAL**: after ANY Rust file edit, run the full quality pipeline before committing:

```bash
cargo fmt --all && cargo clippy --all-targets && cargo test --all
```

**Rules**:
- Never commit code that hasn't passed all 3 checks.
- Fix ALL clippy warnings before moving on (zero tolerance — CI uses `-D warnings`).
- If the build fails, fix it immediately before continuing to the next task.

## Working directory confirmation

**ALWAYS confirm the working directory before starting any work**:

```bash
pwd         # verify you're in the edgee project root
git branch  # verify the correct branch (main, feat/*, fix/*, chore/*)
```

**Never assume** which project to work in. Always verify before file operations.

## Avoiding rabbit holes

**Stay focused on the task.** Don't burn operations verifying external APIs, documentation, or edge
cases unless explicitly asked.

**Rule**: if verification requires more than 3-4 exploratory commands, STOP and ask the user whether
to continue or trust the available information.

**Examples to avoid**:
- Excessive regex pattern testing (trust the tests, don't hand-verify 20 edge cases).
- Deep dives into external command documentation (use fixtures, don't research git/cargo internals).
- Over-testing cross-platform behaviour (test macOS + Linux, trust CI for Windows).
- Verifying API signatures across multiple crate versions (use docs.rs, don't clone repos).

**When to stop and ask**:
- "Should I research X external API behaviour?" → ASK if it takes >3 commands.
- "Should I test Y edge case?" → ASK if it isn't in the requirements.
- "Should I verify Z across N platforms?" → ASK if N > 2.

## Plan execution protocol

When the user provides a numbered plan (QW1-QW4, Phase 1-5, sprint tasks, …):

1. **Execute sequentially**: follow plan order unless explicitly told otherwise.
2. **Commit after each logical step**: one commit per completed phase/task.
3. **Never skip or reorder**: if a step is blocked, report it and ask before proceeding.
4. **Track progress**: use the task list (TaskCreate/TaskUpdate) for plans with 3+ steps.
5. **Validate assumptions**: before starting, verify referenced paths exist and the working
   directory is correct.
