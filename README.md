<div align="center">

<p align="center">
  <a href="https://www.edgee.ai">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://cdn.edgee.ai/img/logo-white.svg">
      <img src="https://cdn.edgee.ai/img/logo-black.svg" height="50" alt="Edgee">
    </picture>
  </a>
</p>

**Reflex Models for AI agents.**

[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)
[![Edgee](https://img.shields.io/badge/discord-edgee-blueviolet.svg?logo=discord)](https://www.edgee.ai/discord)
[![Docs](https://img.shields.io/badge/docs-published-blue)](https://www.edgee.ai/docs/introduction)
[![Twitter](https://img.shields.io/twitter/follow/edgee_ai)](https://twitter.com/edgee_ai)
</div>

<img width="1584" height="396" alt="Edgee-Reflex-Models-1584x396" src="https://github.com/user-attachments/assets/27a39fed-167a-4d23-98f2-725ff1076804" />



---

# Edgee CLI

We build AI models that supervise AI agents. Our first model, [**Reflex Code**](https://www.edgee.ai/reflex-code),
runs locally alongside coding agents. It classifies tasks, estimates their complexity, and
interprets developer feedback. Reflex Code is in **research preview**.

The **`edgee` CLI** launches the coding agents you already use and connects them to Reflex Code. Then, requests are sent to [Edgee Gateway](https://www.edgee.ai/gateway) so it can interpret Reflex instructions.

Keep your tools and provider plans, apply your team’s routing rules, and see what each session costs.
You can start using the CLI and Gateway today. To try Reflex Code on its own, with no account and no Gateway,
run [`edgee reflex claude`](#reflex-code-with-claude-code-on-your-machine).

[Install](#install) · [Quickstart](#quickstart) · [Supported agents](#supported-agents) · [Request Reflex Code access](https://www.edgee.ai/contact?topic=reflex)

## How Reflex Code reads a session

In this example, a developer asks for a button and then reports a payment bug.

| Developer message | What Reflex Code detects |
| --- | --- |
| “Add a ‘Pay now’ button to the invoice page.” | A small frontend change. |
| “That still charges the customer twice if the network retries.” | A correction. The task now involves a more complex bug in the payment handler. |
| “That works. Now show ‘Payment received’ on the invoice.” | The developer confirms the fix and asks for a small UI change. |

Reflex Code can send task labels and a confidence score to Edgee Gateway. We’re testing when
those signals should trigger a switch to a stronger model for a difficult fix or back to a
less expensive one for a simple edit.

[Explore the session](https://www.edgee.ai/reflex-code#session) · [Read the research](https://www.edgee.ai/research)

## Edgee Gateway

**Own Your Intelligence.**

Edgee Gateway routes requests from coding agents to model providers. Developers keep the tools they love.
Platform teams choose the models, set the rules, and control the bill.

Combining Reflex + routing in Edgee Gateway can reduce token costs by **up to 50%**.
You can use existing provider subscriptions, including Claude Team and Enterprise, bring your own
API keys, or use Edgee credits.

---

## Install

The Edgee CLI is a single Rust binary for macOS, Linux, and Windows. You can connect an installed
coding agent to Edgee Gateway without changing your project’s code.

**Coding Agent**

```
Install the Edgee CLI using edgee.ai/install.md
```

**macOS / Linux (curl)**

```bash
curl -fsSL https://edgee.ai/install.sh | bash
```

**Homebrew (macOS)**

```bash
brew install edgee-ai/tap/edgee
```

**Windows (PowerShell)**

```powershell
irm https://edgee.ai/install.ps1 | iex
```

Installs to `%LOCALAPPDATA%\Programs\edgee\`. You can override the directory with `$env:INSTALL_DIR`
before running.

Sign in after install:

```bash
edgee auth login
```

Interactive login lets you choose between opening a browser on this machine and using
a browser on another device. To select the latter directly:

```bash
edgee auth login --device
```

Open the displayed URL, enter the code from your terminal, and authorize the CLI.
The code expires after 10 minutes. SSH sessions use this flow automatically,
including when authentication starts during `edgee launch`. No port forwarding is needed.

With Claude Code installed, open a project and start your first session through Edgee Gateway.

```bash
edgee launch claude
```

When you finish, run `edgee stats` to check usage. For Codex, Cursor, Copilot, and other tools,
see [Supported agents](#supported-agents).

---

## Quickstart

### Launch a coding agent

```bash
# Claude Code
edgee launch claude

# Codex
edgee launch codex

# OpenCode
edgee launch opencode

# CodeBuddy
edgee launch codebuddy

# Crush
edgee launch crush

# Pi
edgee launch pi

# Oh My Pi
edgee launch omp

# DeepSeek Harness (dsh)
edgee launch deepseek                 # Web UI
edgee launch deepseek headless "run tests"

# Kimi Code
edgee launch kimi

# Kilo Code
edgee launch kilo

# Antigravity
edgee launch agy
edgee launch agy-desktop      # Desktop app with Edgee models (macOS, Linux)
edgee relay agy-desktop       # Desktop app with your Google plan instead

# Cursor (desktop app)
edgee launch cursor

# GitHub Copilot in VS Code
edgee launch copilot-vscode
edgee launch intellij       # GitHub Copilot in IntelliJ IDEA
edgee launch phpstorm       # GitHub Copilot in PHPStorm
edgee launch android-studio # GitHub Copilot in Android Studio

# GitHub Copilot CLI
edgee launch copilot-cli
edgee launch copilot-desktop  # GitHub Copilot app (macOS)
edgee launch copilot-xcode    # GitHub Copilot in Xcode (macOS, Xcode 27.3+)

# Claude Desktop (app)
edgee launch claude-desktop

# ChatGPT desktop app
edgee launch codex-desktop   # aliases: chatgpt-desktop, chatgpt
```

> **Cursor.** Fully quit Cursor before launching. Edgee configures Cursor's
> OpenAI-compatible BYOK provider in `state.vscdb`, registers gateway models,
> then opens the app. To use your Cursor subscription instead, fully quit Cursor
> and run `edgee relay cursor`; this restores your previous provider settings and
> starts the Plan relay.

> **ChatGPT desktop app.** Quit any running instance first — the app only picks up
> the Edgee settings on a fresh start, and an already-running one keeps talking
> straight to OpenAI (the command tells you when this happens).
>
> Edgee writes its provider into `~/.codex/config.toml`, launches the app, and
> **keeps the file patched until you quit the app**, then restores it. The app
> re-reads that config every time you open a tab, so **leave the terminal open** —
> closing it (or Ctrl-C) restores the config, and tabs opened after that talk
> straight to OpenAI. While it runs, a bare `codex` on the CLI also routes through
> Edgee but is billed to your desktop key; use `edgee launch codex` to meter it as
> the CLI. Your `auth.json` is never read or modified.

> **Codex model picker.** `edgee launch codex` and `edgee launch codex-desktop` give
> Codex your org's Edgee model catalog, so models routed through Edgee (Claude,
> Kimi, GLM…) show up in the picker with their real context window and reasoning
> levels. Signed in to ChatGPT, your plan's OpenAI models stay listed first with
> OpenAI's own metadata.

> **Resuming Codex threads without Edgee.** Codex saves the provider ID with each
> thread. Edgee keeps a compatibility definition for `edgee-cli` in your Codex
> config so those threads can reopen after removing the alias or quitting the
> desktop app. It contains no Edgee URL or credentials: outside an Edgee launch,
> it uses normal OpenAI authentication. Removing the Codex alias also adds this
> definition for threads created with older Edgee versions.

> **GitHub Copilot CLI, one-time trust (macOS).** Unlike the other CLI agents, this one relays rather than
> injects env vars: Copilot CLI's only BYOK lever (`COPILOT_PROVIDER_BASE_URL`)
> replaces GitHub's own model routing and skips GitHub auth entirely, so it can't
> meter your actual paid Copilot seat. `edgee launch copilot-cli` instead spawns
> `copilot` behind the same relay `copilot-vscode` uses, keeping your real GitHub
> OAuth session and rerouting its billed traffic through the gateway. Its native
> TLS client requires the dedicated Copilot CA in the macOS system keychain, so
> the first launch asks for your admin password once.

> **Claude Desktop, one-time trust (macOS).** Claude Desktop (Chromium) checks TLS
> against the macOS **system** keychain, so the first `edgee launch claude-desktop`
> asks for your admin password once to trust a dedicated Edgee CA. That CA is
> name-constrained to `anthropic.com` (SSL policy only), so it can vouch for nothing
> else — but it persists after uninstalling Edgee. Remove it anytime with:
>
> ```bash
> edgee relay claude-desktop --untrust
> ```

> **Copilot surfaces, one-time trust (macOS).** Copilot CLI's native TLS client,
> the desktop app's bundled CLI, and VS Code's Electron network stack check the
> Copilot inference host against the macOS **system** keychain. The first launch
> through any of these surfaces asks for your admin password once to trust a shared,
> name-constrained Edgee Copilot CA. Remove it anytime with any matching target:
>
> ```bash
> edgee relay copilot-cli --untrust
> ```

Any extra flags after the subcommand are forwarded to the underlying agent:

```bash
edgee launch claude --resume abcd          # continue a Claude Code session
edgee launch codex resume                  # resume the last Codex session
edgee launch opencode -c                   # continue the last OpenCode session
edgee launch codebuddy --resume <id>       # resume a CodeBuddy session
```

### Pass-through mode without bypassing Edgee

```bash
edgee launch --passthrough claude
edgee launch --passthrough --passthrough-duration 120 codex
edgee relay --passthrough --passthrough-duration 60 cursor
```

Place these options **before the agent name**. Pass-through mode is On for 60 minutes by default;
`--passthrough-duration` accepts 1–1440 minutes, with no automatic renewal. It cannot be
combined with `--reroute`.

With Pass-through mode On, traffic stays through Edgee, but model reroutes and alternate-provider fallback stop. Authentication,
security, budgets and usage accounting remain active. Existing bounded retries
to the same destination remain possible. Stored settings and reroutes are retained
and take effect again after expiry or when Pass-through mode is turned off.

The CLI creates a normal launch session and saves Pass-through mode as an option
on its existing session reroute override for each installed key before starting the agent.
An API authentication, validation or write error
prevents launch. Success confirms persistence, not acknowledgement from every gateway;
no special request headers or gateway capability negotiation are required.
Direct Cursor launch has no per-launch session ID: use its relay mode or organization
Pass-through mode.
Session overrides require Kimi Code 0.20.2 or newer for session-header support.
OpenCode must start standalone: attaching to an existing server cannot install the
new launch's session identity.

Organization admins can also use **Settings → Gateway → Pass-through mode**.
Choose **Turn on** to set it to **On**; it persists until an admin chooses **Turn off**
to set it to **Off**. Organization settings override session controls.
The session page provides a switch under session rerouting with a 24-hour expiry;
its status shows saved configuration, not acknowledgement from every gateway. Turning session
Pass-through mode Off does not override organization On or delete stored reroutes.
Local MCP integrations, plugins and mods are not disabled.

### Reroute a session at launch

Put Edgee reroute options **before the agent name**:

```bash
edgee launch --reroute openai/gpt-5 claude
edgee launch --reroute openai/gpt-5 --reroute-effort low --reroute-duration 120 codex
```

Edgee validates the target against your organization's model catalog, including
any provider and effort selection, then creates the session reroute before starting
the agent. Model aliases are accepted. If the API rejects
the reroute or cannot be reached, the agent does not start. This requires an API
deployment that accepts reroutes before session traffic exists.

By default, all source models reroute for 60 minutes. Use `--reroute-from MODEL`
to restrict the source model, `--reroute-provider PROVIDER` to pin a catalog
provider, and `--reroute-duration MINUTES` to set a lifetime from 1 to 1440 minutes.
After expiry, normal routing resumes, even if the agent is still running.
The override is scoped to this launch's session and agent API key. Desktop targets
only cover traffic they already route through Edgee; Cursor's current launcher
does not support session reroutes.

### Route plain `claude` / desktop apps through Edgee (`edgee alias`)

```bash
edgee alias                 # CLI shims + desktop wrappers (when the app is installed)
edgee alias claude          # one CLI agent
edgee alias copilot-cli     # GitHub Copilot CLI (installs a `copilot` shim)
edgee alias cursor          # Cursor.app wrapper (skipped if Cursor is not installed)
edgee alias copilot-vscode  # VS Code wrapper (skipped if VS Code is not installed)
edgee alias intellij        # IntelliJ IDEA Copilot wrapper (requires the IDE installed)
edgee alias phpstorm        # PHPStorm Copilot wrapper (requires the IDE installed)
edgee alias android-studio  # Android Studio Copilot wrapper (requires the IDE installed)
edgee alias copilot-desktop # GitHub Copilot app wrapper (macOS)
edgee alias copilot-xcode   # Xcode Copilot wrapper (macOS)
edgee alias claude-desktop  # Claude Desktop wrapper (skipped if Claude Desktop is not installed)
edgee alias codex-desktop   # ChatGPT desktop app wrapper (skipped if the app is not installed)
edgee alias remove          # undo
```

This covers two kinds of targets:

1. **CLI agents** (`claude`, `codebuddy`, `codex`, `opencode`, `crush`, `pi`, `omp`, `deepseek`, `kimi`, `kilo`, `agy`) — shell aliases plus `~/.edgee/bin` PATH shims (Unix), so interactive and non-interactive shells route through Edgee. Reopen your terminal (or `exec $SHELL -l`) once after install.
2. **Apps** (`cursor`, `copilot-vscode`, `copilot-desktop`, `copilot-xcode`, `claude-desktop`, `codex-desktop`) — desktop launchers only when the host app is already installed: `~/Applications/* (Edgee).app` on macOS, `.desktop` files on Linux, Start Menu shortcuts on Windows. They run `edgee launch …` under the hood.

All CLI aliases are installed, including for agents you may install later. The
command output only lists agents whose real executable is available on your
machine. `edgee launch` checks for that executable before login or first-run
settings and provides installation instructions if it is missing.

### Check savings

```bash
edgee stats
```

---

## Features

<img width="1205" height="486" alt="Capture d’écran 2026-12-17 à 15 04 32" src="https://github.com/user-attachments/assets/309644b5-a69d-4138-a344-37cbecd0b0d8" />


### Routing: fallbacks and reroutes

Use **Strategies** in the [Edgee console](https://www.edgee.ai) to route matching requests
to another model or choose fallback models for provider errors and rate limits. Assign
the strategy to the people, squads, organization, or keys it should cover.

### Usage tracking

Real-time visibility into token consumption and routing savings per session, via `edgee stats`
and the Claude Code mod. Team-wide cost and usage reporting lives in the
[Edgee console](https://www.edgee.ai).

### Session identity and MCP

Session listings, history, session links and Edgee MCP use the coding agent's
native session ID when available. The CLI reserves an Edgee launch ID before the
agent starts; startup links use explicit `/launch-sessions/{id}` aliases once usage
associates them with native IDs. Later `/sessions/{id}` links use the API-returned
`session_id`. Resuming the same native ID groups launches; resetting to a new native ID starts a separate visible
session. Native IDs are opaque and encoded as one URL path segment.

Usage arrives asynchronously. If Edgee MCP reports that a native session is not
available yet, retry after usage arrives; never replace a known native ID with the
launch ID. Only agents without a native ID use the Edgee ID as their visible
session identity. Internal gateway routing and budgets still use the launch ID when
present; native-only traffic routes by its native ID. Every injected Edgee MCP
transport preserves user-token authentication and sends `X-Edgee-Launch-Id` with
the actual launch ID, allowing resumed-session controls to target the current run.

The injected MCP prompt asks agents to update the session name as the task becomes
clearer or changes, but skip the call if the proposed name matches the last name
successfully set for that conversation.

---

## Roadmap

- **Reflex Code** — Explore when a change in task complexity or developer feedback should
  trigger a model recommendation within the team’s routing rules.
- **[Edgee Learning Center](https://www.edgee.ai/learning-center)** — Give teams a way to fine-tune
  Reflex Code for their codebase using feedback, test results, and code reviews they choose to share.
- **Routing strategies** — Extend budget controls so teams can change which models handle requests
  as a weekly budget fills up.
- **Desktop app** — Launch and monitor terminal agents and desktop apps from one place.
- **Skills and MCP management** — Deploy and manage skills and MCP servers across an organization.

---

## Reflex Code with Claude Code, on your machine

```bash
edgee reflex claude
```

Reflex Code reads each message you send and picks the Claude model and effort for that turn. You need
Claude Code 2.1.287 or newer on macOS or Linux, signed in as usual. You don't need an Edgee account.

- **Local.** Reflex Code runs on your machine. Claude Code sends its requests straight to Anthropic, on
  your own plan or key. This command makes no call to Edgee.
- **First run.** It asks before downloading the model from Hugging Face (1.2 GB).

| Complexity | Model | Effort |
| --- | --- | --- |
| low | Sonnet | low |
| medium | Sonnet | high |
| high | Opus | high |
| max | Opus | max |

Moving up to Opus is immediate. Moving down to Sonnet waits when the conversation is long: each model has its own
prompt cache, so Sonnet would have to read everything again. Meanwhile Opus answers at the lower effort.
When Reflex Code isn't sure, your model stays. Subagents keep theirs.

A line above the prompt shows each decision. In the session:

| Command | What it does |
| --- | --- |
| `/reflex` | Turns per model and model switches |
| `/reflex why` | Explains the last decision |
| `/reflex savings` | Estimates what the picks saved or cost, and shows which model answered each turn |
| `/reflex suggest` | Shows the pick, changes nothing |
| `/reflex off`, `/reflex on` | Stops or resumes. Picking a model with `/model` also pauses it |

Arguments go to Claude Code: `edgee reflex claude --resume`. The rules are in
[`mods/reflex`](mods/reflex/README.md). For team rules, other providers and usage reporting, use
[Edgee Gateway](#edgee-gateway).

---

## Claude Code mod

`edgee launch claude` loads Edgee's bundled mod on Claude Code 2.1.287 or newer
when Edgee MCP is enabled. Its pane shows observed requests, served models, and
token counts, and lets you reroute the session. Sessions start with a compact line
above the prompt by default. Use `/edgee panel` to expand or `/edgee minimize` to
collapse; subsequent sessions remember your choice.

The mod replaces Edgee's old statusline integration. Launching Claude removes old
Edgee statusline settings and hooks from user settings and project-local settings,
restoring commands wrapped by Edgee. Shared project settings are not modified;
remove legacy Edgee entries there manually if warned.

Mod totals cover observed turn requests only; they do not include all gateway
traffic, gateway cost, or fallback alerts. Use the [Edgee console](https://www.edgee.ai)
for gateway reporting. When mods or MCP are disabled, or Claude Code is older,
there is no Edgee inline display; an older Claude Code gets a hint to run `claude update`. Custom statuslines remain supported by Claude Code.

See [mod commands and limits](mods/edgee/README.md). Set `EDGEE_MODS_DISABLED=1`
to disable the mod, or `EDGEE_NO_UPDATE_CHECK=1` to skip CLI update checks.

Set `EDGEE_SKIP_AGENT_LOGIN=1` to run Claude Code and Codex on your Edgee key
alone, with no Claude or ChatGPT login. Your own subscription is then not used.
An org admin can do the same per member and per agent from the console (Team →
Members → **Claude: Edgee only** / **Codex: Edgee only**). When set, the env var
wins either way for both agents: `EDGEE_SKIP_AGENT_LOGIN=0` restores the normal
login for a flagged member.

When Claude Code runs on your own subscription, each launch reports which Claude
plan the login is on (for example Max 5x, or a Team seat tier) to your org's
plan-usage page. The CLI reads the `oauthAccount` block Claude Code keeps in
`~/.claude.json` (plan, rate-limit tier, seat, organization) and sends it to your
Edgee organization, without your name or email. It never reads or sends a token,
and makes no request to Anthropic. Set `EDGEE_NO_CLAUDE_PLAN=1` to turn this off.

---

## GitHub Copilot CLI statusline

`edgee launch copilot-cli` shows the session in Copilot CLI's statusline: the last model served,
requests, tokens, cache hit, cost and what Edgee saved, plus a warning when a request fell back to
another model.

```
◆ Edgee  claude-sonnet-4.6 · 142 req · 4.1M↑ 197k↓ · 92% cache · $1.24 · $0.31 saved
```

Each launch makes sure `~/.copilot/settings.json` (or `$COPILOT_HOME/settings.json`) has
`statusLine.command = "\"${EDGEE_BIN:-edgee}\" statusline"`. `EDGEE_BIN` is the `edgee` that launched the
session, so it works whichever `edgee` is on Copilot's `PATH`. A statusLine of your own is never
replaced. Outside `edgee launch` the segment renders nothing.

```bash
edgee statusline copilot install          # set it up now (also undoes `uninstall`)
edgee statusline copilot install --wrap   # show Edgee next to your own statusLine
edgee statusline copilot uninstall        # remove it, and stop launch from adding it again
```

`uninstall` leaves a `statusline-copilot.disabled` marker in Edgee's config directory, and gives you
back your own command if `--wrap` had merged the two.

---

## Supported agents

| Tool | Setup command | Status |
|---|---|---|
| Claude Code (CLI) | `edgee launch claude` | ✅ Supported |
| Codex (CLI) | `edgee launch codex` | ✅ Supported |
| OpenCode (CLI) | `edgee launch opencode` | ✅ Supported |
| CodeBuddy (CLI) | `edgee launch codebuddy` | ✅ Supported |
| Crush (CLI) | `edgee launch crush` | ✅ Supported |
| Pi (CLI) | `edgee launch pi` | ✅ Supported |
| Oh My Pi (CLI) | `edgee launch omp` | ✅ Supported |
| DeepSeek Harness (`dsh`) | `edgee launch deepseek` | ✅ Supported |
| Kimi Code (CLI) | `edgee launch kimi` | ✅ Supported |
| Kilo Code (CLI) | `edgee launch kilo` | ✅ Supported |
| Antigravity (`agy` CLI) | `edgee launch agy` | Experimental; runs on the Edgee key, not a Google account |
| Antigravity desktop app | `edgee launch agy-desktop` | Experimental; uses the Edgee key (Antigravity 2.15+ on macOS and Linux) |
| Cursor (app) | `edgee launch cursor` | ✅ Supported |
| GitHub Copilot in VS Code | `edgee launch copilot-vscode` | ✅ Supported |
| GitHub Copilot in IntelliJ IDEA | `edgee launch intellij` | Experimental; live validation pending |
| GitHub Copilot in PHPStorm | `edgee launch phpstorm` | Experimental; live validation pending |
| GitHub Copilot in Android Studio | `edgee launch android-studio` | Experimental; live validation pending |
| GitHub Copilot app (macOS, local sessions) | `edgee launch copilot-desktop` | ✅ Supported |
| GitHub Copilot in Xcode (macOS, Xcode 27.3+) | `edgee launch copilot-xcode` | Experimental |
| GitHub Copilot CLI | `edgee launch copilot-cli` | ✅ Supported |
| Claude Desktop (Claude Code) | `edgee launch claude-desktop` | ✅ Supported |
| ChatGPT desktop app (Codex tab) | `edgee launch codex-desktop` | ✅ Supported |

**The two desktop chat apps route their coding surface, not their chat surface.**
Each ships a coding agent that speaks the vendor's public API — which Edgee routes — and
a chat client that speaks the vendor's consumer web backend, which it does not:

- `edgee launch claude-desktop` routes **Claude Code**. The app's own chat talks to
  `claude.ai` directly.
- `edgee launch codex-desktop` routes the **Codex tab**. The ChatGPT tab is the ChatGPT
  web client in the app's bundled Chromium and never reaches the embedded Codex backend
  Edgee configures.

In both cases those chat conversations bill your Claude or ChatGPT plan directly and do
not appear in your Edgee stats. In the ChatGPT app, a Codex conversation opened without a
project still counts as the Codex tab and is routed, even though it looks like a chat.

Launch target naming rules (CLI vs apps, suffixes, provider keys) are documented in
[`src/commands/launch/README.md`](src/commands/launch/README.md).

---

## Repository layout

This repo is a single Rust binary crate (`edgee-cli`, binary name `edgee`).

| Path | Purpose |
|---|---|
| `src/main.rs` | clap entry point: argument parsing, profile resolution, subcommand dispatch |
| `src/api.rs` | Edgee console API client (auth, keys, settings, stats) |
| `src/config.rs` | `credentials.toml` handling and named profiles |
| `src/crypto.rs` | X25519 + Argon2 key derivation for E2EE debug logs |
| `src/git.rs` | Repo/branch detection used to attribute sessions |
| `src/version_check.rs` | Background check for a newer CLI release |
| `src/commands/launch/` | One module per launch target, plus [naming rules](src/commands/launch/README.md) |
| `src/commands/auth/` | `login`, `status`, `list`, `switch` |
| `src/commands/settings/` | Per-key agent settings |
| `mods/edgee/` | Claude Code model selector and request pane |
| `mods/reflex/` | Claude Code mod behind `edgee reflex claude`: picks each turn's model and effort locally |
| `src/commands/alias/` | Shell aliases, PATH shims, desktop app wrappers |
| `src/commands/relay/` | Local MITM relay powering the app launch targets |

The Apache 2.0 license covers the CLI in this repository. Edgee Gateway is a separate proprietary
service available in Edgee’s cloud or as a licensed [on-premise deployment](https://www.edgee.ai/on-premise).
Reflex Code is a research preview. Its weights are published on
[Hugging Face](https://huggingface.co/edgee/reflex-code), and this license does not cover them.

---

## Contributing

This CLI is Apache 2.0 licensed and open source, and we genuinely want your contributions.

```bash
git clone https://github.com/edgee-ai/edgee
cd edgee
cargo build
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the full guide and [LICENSE](LICENSE) for the license
text. For bigger changes, open an issue first so we can align before you build.

### Dependency security

[Dependabot](.github/dependabot.yml) is configured for security-only Cargo dependency
PRs; routine version bumps are disabled. Keep the dependency graph, Dependabot
alerts, and security updates enabled in GitHub repository settings. The config
must be merged into the default branch (`main`) to apply.
See [GitHub's setup guide](https://docs.github.com/en/code-security/how-tos/secure-your-supply-chain/secure-your-dependencies/configure-security-updates).

---

## Community

- [Discord](https://www.edgee.ai/discord): fastest way to get help
- [GitHub Issues](https://github.com/edgee-ai/edgee/issues): bugs and feature requests
- [Twitter / X](https://twitter.com/edgee_ai): updates and releases

---

Edgee is built by Edgee Cloud SAS (Paris) and Edgee Corporation (Delaware).
Edgee is SOC 2 and GDPR compliant. [Talk to an engineer](https://www.edgee.ai/contact) about
deploying Edgee Gateway in your organization.

### GitHub Copilot app

Quit GitHub Copilot completely, then run `edgee launch copilot-desktop` on macOS.
Edgee launches the installed app with its connection configured and keeps that connection
alive until the app quits. Ctrl-C closes the launched app before stopping the connection.
`edgee alias copilot-desktop` installs a **GitHub Copilot (Edgee)** desktop wrapper.

Local sessions retain your GitHub Copilot subscription and are metered under **Copilot**,
sharing `edgee settings copilot` with the CLI and VS Code. Remote/cloud sessions are not
covered. Edgee plugin delivery and Windows/Linux desktop launch are not yet supported.
Install the app from https://github.com/features/ai/github-app into `/Applications` or
`~/Applications`. Verified with app 1.1.20, including a tool call and follow-up response.

### GitHub Copilot in Xcode

Quit Xcode completely, then run `edgee launch copilot-xcode` on macOS (Xcode 27.3 beta or
later). Set up Copilot in **Xcode > Settings > Intelligence**. Xcode runs Copilot as a child
process that inherits the connection Edgee configures, so your Copilot subscription is kept
and usage is metered under **Copilot**. Ctrl-C closes Xcode before stopping the connection.
`edgee alias copilot-xcode` installs an **Xcode Copilot (Edgee)** desktop wrapper.

`Xcode-beta.app` is preferred over `Xcode.app` in `/Applications` or `~/Applications`; set
`EDGEE_XCODE_BINARY` to `<bundle>/Contents/MacOS/Xcode` for any other location. Other coding
assistant providers in Xcode (Claude Agent, Codex) are not routed by this target, and Edgee
plugin delivery is not supported because Xcode chooses Copilot's arguments itself.
