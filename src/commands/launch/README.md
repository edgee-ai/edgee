# Launch targets — naming rules

This document defines how `edgee launch <target>` names are chosen and how they
relate to credentials, transport, and the hidden `edgee relay` command.

Read this before adding a new agent.

## Why the catalogue matters

A launch target tells the Edgee CLI how to start an installed agent and connect it to
Edgee Gateway without changing the user’s project. For example, `edgee launch claude`
starts Claude Code even when the Gateway routes a request to another model.
[Reflex Code](../../../README.md#how-reflex-code-reads-a-session) runs alongside the agent
in the research preview. It has no launch target of its own.

Target names are long-lived public API. Renaming one can break user aliases,
desktop wrappers, scripts and documentation. Choose a name that will still make
sense if the agent changes transport or the team switches model providers.

## Three layers (do not conflate them)

| Layer | What it is | Examples |
|---|---|---|
| **Launch target** | Public CLI name (`edgee launch …`) | `claude`, `cursor`, `copilot-vscode`, `claude-desktop`, later `copilot` |
| **Provider key** | Edgee credentials / console API key slot | `claude`, `claude_desktop`, `cursor`, `copilot` |
| **Transport** | How traffic reaches the gateway | CLI env-injection, MITM relay, … |

Users only see **launch targets**. Transport stays an implementation detail
(`edgee relay` remains `hide = true`). Several targets may share one provider
key (e.g. `copilot-vscode` today and future `copilot` CLI → provider `copilot`).
Surfaces may instead be split into their own backend agent when their usage
should be metered separately: `claude-desktop` is a dedicated `claude_desktop`
agent (own key), distinct from `claude` (Claude Code).

## Naming convention

### 1. Bare name = primary surface

Usually the official CLI of that product:

```text
claude | codex | opencode | codebuddy | crush | pi | omp | kimi | kilo | copilot | …
```

Reserve the bare product name for the CLI even if the CLI ships later. If only
an IDE/app surface exists today, use a suffixed name (see below) so the bare
name stays free.

Exception: `copilot-cli` deliberately breaks this rule — see
[its section](#copilot-cli--relay-not-env-injection-the-byok-lever-costs-the-user-their-plan)
for why. Bare `copilot` stays unclaimed rather than pointing at it.

### 2. Suffixed name = another surface of the same product

Pattern: `<product>-<surface>`

```text
copilot-vscode
claude-desktop
claude-vscode
codex-desktop
```

Do **not** overload the bare name with flags (`edgee launch claude --desktop`).
Each surface gets its own subcommand so help, scripts, and aliases stay obvious.

### 3. Distinct product = distinct bare name

When the product is not “another skin” of an existing CLI:

```text
cursor     # Cursor IDE (no separate CLI target yet)
```

Avoid ambiguous host-only names like bare `vscode` as a **canonical** target —
VS Code can host Copilot, Claude Code, etc. Prefer `copilot-vscode`, and later
`claude-vscode`, not a single `vscode` catch-all.

Exception: `intellij`, `phpstorm` and `android-studio` are the chosen public targets
for IntelliJ IDEA, PHPStorm and Android Studio. Each currently
routes the GitHub Copilot plugin, shares the `copilot` provider key, and does not
imply support for other AI plugins in the IDE.

### 4. Aliases are optional discoverability only

Aliases may exist for muscle memory (`vscode-copilot` → `copilot-vscode`,
`chatgpt-desktop` / `chatgpt` → `codex-desktop`, since users know that app as ChatGPT) but the
canonical name in docs, README tables, and new code is the one above.

Do **not** alias a reserved bare CLI name (`copilot`) to a suffixed surface.

## Current catalogue

### CLI agents (env → gateway)

| Target | Product | Provider key |
|---|---|---|
| `claude` | Claude Code CLI | `claude` |
| `codex` | Codex CLI | `codex` |
| `opencode` | OpenCode CLI | `opencode` |
| `codebuddy` | CodeBuddy CLI | `codebuddy` |
| `crush` | Crush CLI | `crush` |
| `pi` | Pi CLI (loads the `pi-edgee` extension) | `pi` |
| `omp` | Oh My Pi CLI | `pi` |
| `deepseek` | DeepSeek Harness (`dsh`) | `deepseek` |
| `kimi` | Kimi Code CLI | `kimi` |
| `kilo` | Kilo Code CLI | `kilo` |
| `agy` | Antigravity CLI (successor of Gemini CLI); `edgee relay agy` keeps the Google plan | `antigravity` |

### Apps & editors

| Target | Product | Provider key | Notes |
|---|---|---|---|
| `cursor` | Cursor IDE | `cursor` | Writes Edgee as Cursor's OpenAI-compatible BYOK provider and adds each model's catalog reasoning efforts to Cursor's picker metadata; `edgee relay cursor` restores prior settings and retains the Plan relay |
| `intellij` | GitHub Copilot in IntelliJ IDEA | `copilot` | Direct IDE launch with proxy env + Node CA; live-session validation pending |
| `phpstorm` | GitHub Copilot in PHPStorm | `copilot` | Same relay and lifecycle as IntelliJ; live-session validation pending |
| `android-studio` | GitHub Copilot in Android Studio | `copilot` | Same relay and lifecycle as IntelliJ; live-session validation pending |
| `copilot-vscode` | GitHub Copilot in VS Code | `copilot` | Relays `code`; aliases: `vscode-copilot`, `vscode`, `code` |
| `copilot-desktop` | GitHub Copilot app (macOS, local sessions) | `copilot` | Direct app-bundle launch; proxy env + dedicated system-trusted Copilot CA |
| `agy-desktop` | Antigravity desktop app (macOS, Linux) | `antigravity` | Uses the same Edgee key and gateway model list as `launch agy`; `edgee relay agy-desktop` keeps the Google plan |
| `copilot-xcode` | GitHub Copilot in Xcode's coding assistant (macOS, Xcode 27.3+) | `copilot` | Same transport and lifecycle as `copilot-desktop`; alias: `xcode-copilot` |
| `copilot-cli` | GitHub Copilot CLI | `copilot` | Relays the `copilot` binary directly (TUI, no `--wait`) — deliberately not env-injected; see below |
| `claude-desktop` | Claude Desktop (**Claude Code only**) | `claude_desktop` | Launches the Claude app bundle behind the relay; dedicated agent (own key), **not** shared with `claude` (Claude Code). Routes `api.anthropic.com/v1/messages`; the app's own chat goes to `claude.ai` and is not covered — see below |
| `codex-desktop` | ChatGPT desktop app (**Codex tab only**) | `codex` | **No relay.** Its backend is a bundled `codex app-server` reading `$CODEX_HOME/config.toml`; the Edgee provider is written there, the app is launched, and the file is restored when the app quits. See below. |

### Desktop chat apps route the coding surface, not the chat surface

Both vendor desktop apps ship two things: a coding agent that speaks the public API,
and a chat client that speaks the vendor's *consumer web* backend. Edgee routes the
first and cannot see the second. This is one pattern, not two bugs, and it is worth
checking for on any future app target.

| Target | Routed | Not routed | Why |
|---|---|---|---|
| `claude-desktop` | Claude Code → `api.anthropic.com/v1/messages` | the app's chat → `claude.ai/api/organizations/{org}/chat_conversations/{uuid}/completion` | `claude.ai` is absent from `INFERENCE_HOSTS`, and the System-keychain CA is name-constrained to `anthropic.com` |
| `codex-desktop` | Codex tab → `config.toml` `model_provider` | ChatGPT tab → `chatgpt.com/backend-api/f/conversation` | the ChatGPT tab never enters `codex app-server`, so no config surface reaches it |

Both verified by packet capture on 2026-08-26. In each case a full chat exchange
produced **zero** requests on the routed path.

Neither is a host-list edit away from working:

- **`claude-desktop`** would need the CA widened from `anthropic.com` to cover
  `claude.ai`. That CA is a *persistent, machine-wide* trust root, deliberately
  constrained so that a leak could vouch for nothing else. `claude.ai` hosts the user's
  entire Claude web session. Security decision, not configuration.
- **`codex-desktop`** would need a relay plus gateway support for the ChatGPT thread
  protocol, and re-originates a session guarded by `sentinel/heartbeat` and device
  attestation.

What the two chat surfaces report differs, and it matters for what is even worth
building. Neither reports token counts — Claude Desktop uses the standard Anthropic SSE
envelope with `usage` stripped out. But Claude's `message_limit` event carries
authoritative quota `utilization` per 5-hour and 7-day window on every turn, whereas the
ChatGPT tab exposes only feature quotas (`deep_research`, `image_gen`). If chat routing
is ever revisited, Claude Desktop is the stronger candidate.

Keep the surface limit in the launch hints (`print_claude_desktop_hint`,
`codex_desktop::print_launch_hint`). Without it, "launching the app through Edgee" reads
as covering the whole app — which is exactly how this was first reported as a bug.

### `codex-desktop` — config patch, not relay

The ChatGPT desktop app embeds Codex (`ChatGPT.app/Contents/Resources/codex`,
launched as `app-server` over stdio) and honors `base_url` + `http_headers` from a
`model_providers` entry — the very settings `launch codex` passes as `-c` overrides.
So this target needs no proxy, no MITM CA and no system-keychain trust.

#### Scope: the Codex tab, not the whole app

The app's **ChatGPT tab is out of reach of this mechanism** and always will be. It is
the ChatGPT web client running in the app's bundled Chromium: it POSTs
`chatgpt.com/backend-api/f/conversation` from Chromium's own network stack and never
enters `codex app-server`, so it never reads `config.toml` and `model_provider` cannot
route it. Those turns bill OpenAI directly and are invisible to Edgee.

Established by packet capture (2026-08-26, codex 0.147.0 / Codex Desktop
0.149.0-alpha.4.3). Over 37 minutes spanning a complete ChatGPT-tab exchange, the
app-server sent the gateway nothing but its 3-minute `GET /v1/models` poll — no
`POST /v1/responses` — and wrote no `sessions/**/rollout-*.jsonl`, which it does for
every conversation it actually runs. A Codex-tab turn in the same session produced both,
with `model_provider = edgee-cli`.

Do not try to fix this with a wider config patch; there is no config surface to patch.
Routing it would take a relay MITM'ing `chatgpt.com`, and two things make that a
product decision rather than a port of `claude-desktop`:

- **Different wire format.** `f/conversation` is the ChatGPT thread protocol
  (`conversation_id` / `parent_message_id`, server-held state), not the Responses API,
  so it cannot simply be added to `REROUTE_MAP` in `relay/handler.rs` — the gateway
  would have to speak it and translate both directions.
- **Anti-automation.** A single ChatGPT-tab turn carries
  `POST /backend-api/sentinel/heartbeat` and `GET /backend-api/ios/attestation_challenge`.
  The Codex tab's `/backend-api/codex/responses` path carries neither. Rewriting or
  re-originating those requests is what that machinery exists to detect, and the
  exposure lands on the user's ChatGPT account.

A **Codex conversation without a project** is not the ChatGPT tab, even though it
reads like a chat: the app runs it on `codex app-server` with
`"workspace_kind":"projectless"` in `x-codex-turn-metadata` and a working directory
under `~/Documents/Codex/<date>/`, so it **is** routed. Seen on 2026-10-12 (app
26.1007), where such a "bonjour" was first mistaken for a routed ChatGPT-tab chat.
Tell the two apart by `originator`/`x-codex-turn-metadata` in a debug log, never by
how the conversation looks.

`print_launch_hint` states the limitation at launch. Keep it there: without it, "launching
the ChatGPT desktop app through Edgee" reads as covering the whole app, which is exactly
how this got reported as a bug.

Three constraints are load-bearing, each established empirically:

- **The config file is the only lever.** The app supplies its own argv
  (`-c features.code_mode_host=true app-server`), so `-c` injection is impossible.
  `--profile <name>` is the design you'd want — it layers
  `$CODEX_HOME/<name>.config.toml` and never touches the user's `config.toml` — but
  it is **argv-only**: no `CODEX_PROFILE` env var exists, and the legacy
  `profile = "…"` config key is a fatal startup error in 0.147 (*"no longer
  supported; use `--profile`"*). If a future codex honors an env var for this, switch
  to it — it removes the only invasive part of this integration.
- **Never point `CODEX_HOME` at a private copy.** It *does* propagate into the spawned
  child, but a second home means a second `auth.json`, and the ChatGPT OAuth refresh
  token is single-use/rotating — whichever copy refreshes first invalidates the other
  and the user must sign in again. Symlink/hardlink does not help either: codex
  removes and atomically replaces the file. And auth cannot come from the
  environment — `CODEX_ACCESS_TOKEN` is an agent-identity slot, so it would force
  API-key billing instead of the user's ChatGPT plan.
- **The app re-reads `config.toml` on every new conversation.** The app-server builds
  a fresh `Config` per conversation rather than caching one at startup, so the patch
  has to stay in place for as long as the app runs. This was originally implemented
  the other way — patch, wait ~10s, revert — and only the first auto-opened
  conversation went through Edgee while every later tab silently billed OpenAI
  directly. `~/.codex/sessions/**/rollout-*.jsonl` is the ground truth: each file's
  `session_meta.model_provider` is `edgee-cli` or `openai`, per conversation. Check it
  before changing this lifecycle again.

So the lifecycle is patch → spawn → supervise until the app quits → restore. Three
consequences fall out of holding the patch that long:

- **The command runs as long as the app does.** The terminal must stay open; the
  launch hint says so.
- **Ctrl-C restores and exits without killing the app.** Killing an app the user is
  working in would be worse than degrading to direct OpenAI, so it warns instead that
  new tabs are no longer routed.
- **A bare `codex` CLI run is routed too**, on the desktop key. `edgee launch codex`
  is unaffected — its `-c` overrides win over the config file.

A stranded patch (terminal closed, crash) is undone by the leftover-backup recovery at
the top of `run()` on the next launch, so the invasive window is bounded even though it
is no longer short.

The grace period is a timer, not a signal — we cannot observe codex reading the file.
It polls so the single-instance handoff is caught early. If a cold start ever exceeded
it, the app would read the reverted config and talk to OpenAI directly: no metering, nothing broken, but also no warning.

Restore is **surgical**, not a rollback: codex rewrites `config.toml` at runtime
(project `trust_level`s, plugin state, `[desktop]` prefs), so the managed block is
stripped from the *current* file rather than restoring the backup snapshot, which
would discard the user's session. The backup remains for crash recovery and for the
case where codex reserializes the file and drops our marker comments.

The gateway must match the app's `User-Agent` (`Codex Desktop/…`) case-insensitively
for the Responses passthrough to fire; a case-sensitive `starts_with("codex")` sent
every desktop request down the keyed pipeline, which authenticates from
`Authorization` — the app's ChatGPT OAuth JWT — and 401'd.

## `claude` — the `/model` picker

Launch adds the org's models to Claude Code's `/model` picker through a per-launch
`--settings=<file>` carrying `modelPicker` (skipped when the user passes `--settings`). The ids
come from the gateway's `GET /v1/models?agent=claude`, metadata (display name, context window)
from the console catalog.
Deploy the gateway's canonical-ID translation before updating the CLI: older gateways
forward a qualified Anthropic ID unchanged to the user's subscription.

- **Automatic list** (no `edgee_selection` in the response, or an older gateway that ignores
  `?agent=`): one row per org-enabled catalog model the key's listing serves, alphabetical. 1M+
  windows get `[1m]`, sub-200K windows an `autoCompactWindow`, sub-100K models are left out.
  Without a Claude login, Claude Code's built-in rows are replaced and the first row is the
  default. With or without a login, picker rows send the gateway's canonical `author/model`
  ID; only the gateway translates it to an Anthropic-native ID for subscription requests.
- **Curated list** (org setting `claude_models`; the response carries
  `"edgee_selection": "manual"`): rows are exactly the served ids, in the admin's order, with
  `replaceBuiltInOptions: true` and the first row as `model` (the default), login or not. A
  provider-pinned id (`author/model:provider`) takes its metadata from the bare `author/model`
  (and that provider's own window when declared) but stays pinned as the row's model, never
  shortened to a bare Claude id. An id the catalog doesn't know still gets a row (label = id,
  "Via Edgee"). The curated list stands even if the catalog fetch fails.
  If the gateway returns an empty curated list, or Claude Code cannot use any of its
  models, launch stops rather than falling back to built-in rows. Ask an organization
  admin to add a compatible model the key can use or switch the list to automatic.

## `opencode` — Edgee provider or existing subscription

`edgee launch opencode` adds Edgee as a provider in a temporary merged config.
OpenCode sends those requests directly to the gateway using the Edgee key.

OpenCode 2.x reshaped its config (`providers`/`package`/`settings`,
`mcp.servers` with `disabled`, `agents` with `system`, top-level `skills`,
`cost.cache.{read,write}`), so the launcher reads `opencode --version` and
emits the matching shape. v2 clients also attach to a shared background
service that keeps the config it started with, so the launcher passes
`--standalone` to the TUI, `run` and `mini`. v2 ignores `instructions`, so the
MCP session-tracking prompt goes in the `description` of a `references.edgee`
entry instead, which v2 copies verbatim into the system prompt.

The hidden `edgee relay opencode` path serves a different use case: it launches
OpenCode with the user's config unchanged and proxies supported inference traffic
through Edgee in passthrough mode. Existing provider credentials remain attached
to the request, including a GitHub Copilot token selected through OpenCode. The
relay uses the `opencode` Edgee key for agent attribution and also intercepts the
Copilot inference and token-discovery hosts.

## `pi` - the `pi-edgee` extension, loaded per launch

`pi` no longer writes provider blocks. `pi.rs` passes `-e npm:pi-edgee@<pinned>` (Pi's
temporary extension scope: cached under `<agent dir>/tmp/extensions`, nothing written to
`settings.json`) and hands the extension its identity in the child-only `EDGEE_PI_CONTEXT` JSON
variable. The extension owns the `edgee` provider, model discovery, footer and session metadata.

- **Pi's `-e` takes its value as a separate argument and is repeatable.** It has no
  `--extension=value` form (that spelling is parsed as an unknown flag), so it is passed as
  `-e <spec>`, ahead of the user's own args.
- **Credentials never touch argv, Pi settings or `auth.json`.** The context carries the gateway
  key, console token, org, endpoints, session id and debug-log headers. The extension scrubs it
  from its environment after reading, so the agent's own shell commands cannot see it.
  `EDGEE_API_KEY` / `EDGEE_SESSION_ID` / `EDGEE_ORG_SLUG` are still exported for a `pi-edgee`
  that predates the contract.
- **A user-level install is reused, not duplicated.** Pi dedupes extensions by canonical path
  only, so a second copy would register `edgee` twice. `extension_plan` looks at the agent dir's
  `settings.json` `packages` and `extensions/`, and at the user's own `-e`. It skips `-e` for those
  (warning when the install's `package.json` lacks `edgee.cliContract`) and injects anyway under
  `-ne`. Project `.pi/settings.json` is deliberately ignored: Pi only reads it for trusted
  projects, and skipping injection because of an unread file would leave a run with no Edgee
  provider at all.
- **Old `models.json` blocks are cleaned up.** Pi layers `models.json` over extension providers.
  `edgee` / `edgee-anthropic` entries matching the generated shape are removed after a one-time
  `models.json.edgee-bak`; anything customised, commented or unparseable is left with a warning.
- **`EDGEE_PI_EXTENSION`** overrides the pinned spec (a local checkout or another npm spec). The
  pinned version must already be published when a CLI release is cut.

The rest of this section describes the provider-file launcher that `omp` still uses.

## `omp` - additive provider in OMP's own config

OMP still uses the provider-file approach that `pi` moved away from, with `pi-edgee` loaded on top
as a companion (below). `opencode` and `crush` build
a merged config in `$TMPDIR` and point the agent at it (`OPENCODE_CONFIG`, `CRUSH_GLOBAL_CONFIG`),
so the user's files are never touched. OMP has no such lever and no override for its agent
directory, so `omp` writes into `~/.omp/agent/models.yml`. It uses two managed keys:
`providers.edgee` for Chat Completions and `providers.edgee-anthropic` for Anthropic Messages.
Custom providers merge into OMP's built-in catalog by `provider + id`, so the block is purely
**additive**: nothing the user already had is overridden. That is what makes it safe to leave in
place, and why there is no patch-and-revert dance like `codex-desktop`: this adds a provider
rather than hijacking one the user depends on.

OMP is Pi-compatible and reuses the `pi` coding-agent key. Sessions therefore share Pi's backend
attribution and settings rather than provisioning another key.

**Statusline and session tracking: the `pi-edgee` companion.** OMP loads Pi extensions, so the
footer status and session metadata (name, repository, pull requests, commits) come from the same
`pi-edgee` package `pi` uses, loaded for the run with `--extension=<dir>`. The launch context carries
`"agent": "omp"`, which switches the extension to companion mode: no provider, no `/login` (this
launcher owns the provider), and `EDGEE_API_KEY` stays in the environment for `models.yml` to
resolve. Metadata goes straight to the Edgee MCP endpoint, so nothing is written to
`~/.omp/agent/mcp.json` and no prompt is appended. MCP follows the same gates as the other agents
(org setting, `EDGEE_MCP_INJECTION_DISABLED`, the user's `enable_mcp` preference).

- OMP's `-e` takes paths, not `npm:` specs, so the pinned release is downloaded from the npm
  registry into `~/.edgee/extensions/pi-edgee/<version>/` (sha512 checked, reused afterwards).
  Nothing is written to OMP's own directories.
- A failed fetch warns and launches without the extras; it never blocks the launch.
- A pi-edgee the user passes with `-e` or keeps in `~/.omp/agent/extensions/` is left alone and gets
  no context, since an older copy does not know companion mode and would register a second provider.
- `EDGEE_PI_EXTENSION=<dir>` loads a local checkout instead. The pinned version must already be
  published when a CLI release is cut; until then the launch degrades to no extension.
- Known gaps: OMP strips colours from the status row, has no model-switch event (the row refreshes
  on turn end instead), omp titles the session itself (the extension only falls back to the first
  prompt if omp has not named it shortly after the first turn).

Four details are load-bearing:

- **Env references are bare names.** OMP looks up the complete value as an environment variable
  name, so the blocks store `EDGEE_API_KEY` / `EDGEE_SESSION_ID` (Pi itself needs `$NAME` since
  0.79.4, which is irrelevant here now that `pi` no longer writes provider blocks).
- **The Edgee key is therefore never written to disk.** The config stores the names and launch
  supplies the values. This is strictly better than the OpenCode and Crush temp configs, which
  embed the key. The trade-off: a bare `omp` run sees the Edgee models but cannot authenticate them.
- **An empty gateway model list is fatal here, unlike for OpenCode.** A custom provider is defined
  by its models, so registering one with none opens the session on "No models available".
  `fetch_gateway_models` is best-effort and returns empty on any failure (an unreachable gateway,
  e.g. a dev profile pointing at a `localhost` port with nothing on it), so launch bails before
  writing rather than leaving a dead provider in the user's config.
- **The catalog is split by ingress protocol.** Models whose IDs start with `anthropic/` use
  `api = "anthropic-messages"` with the gateway root as their base URL, so OMP appends
  `/v1/messages` and applies its native prompt caching. Every other model uses
  `api = "openai-completions"` with a `/v1` base URL, so OMP appends `/chat/completions`. Gateway
  reroutes still work from either ingress.

Reasoning-capable models use OMP's `thinking` schema (verified with OMP 18.18.6), not
the obsolete `thinkingLevelMap` or `compat.forceAdaptiveThinking` fields. `thinking.efforts`
contains only supported catalog efforts, in picker order; catalog `none` is excluded from that
ladder and sets `thinking.requiresEffort: false`. Without `none`, `requiresEffort: true` keeps
thinking enabled. A `none`-only catalog entry has `reasoning: false` and no thinking ladder.
Chat Completions uses `thinking.mode: effort`; Anthropic Messages uses
`thinking.mode: anthropic-adaptive`, so OMP sends `thinking.type=adaptive` plus the selected
effort. The gateway translates that canonical control for whichever provider ultimately serves
the request. Relaunch replaces both managed providers, removing obsolete fields from existing
configs. OMP's Anthropic transport keeps its own identity (`User-Agent: omp` and the remaining
`compat` overrides) so the gateway uses the normal Messages path.

## `deepseek` — DeepSeek Harness (`dsh`)

Install with `npm install -g @deepseek-ai/dsh`. `edgee launch deepseek` boots
`web`; pass `headless "task"`, a profile name, or `--profile <name>` to select
another harness surface. Arguments otherwise pass through unchanged, including
`plugin --profile web add <package>`.

A private temporary `--patch` YAML overlay configures `llm-pi-ai` with an
`edgee` OpenAI Chat Completions provider and selects it through
`agent-default-model`. Requests use the gateway's `/v1` root, Edgee API key,
session/repo attribution, and optional encrypted debug headers. The API key is
also supplied through child-only `EDGEE_API_KEY`; the overlay is removed when
`dsh` exits. Harness profiles and credentials are not edited by Edgee.

Default model: `deepseek/deepseek-v4-pro`. Override with
`EDGEE_DEEPSEEK_MODEL`. At launch, Edgee fetches the gateway's `/v1/models` and
console catalog concurrently. The picker lists gateway models except known
app-subscription-only models, with context windows, text/image capabilities,
and supported reasoning efforts from the catalog. The selected default is
always included, including when discovery fails. DeepSeek thinking wire format
is scoped to DeepSeek models, not applied to other providers' models. Restart
the harness to refresh the list. Existing
sessions retain their saved provider/model, and selecting another configured
provider bypasses Edgee. Start a new session with the Edgee provider to route
through the gateway. Plugin management runs unchanged without an overlay.

Launch provisions and validates a dedicated `deepseek` key using the standard
Edgee authentication and onboarding flow. Configure it with
`edgee settings deepseek`. The console backend must support the `deepseek`
coding-assistant identifier. `edgee alias deepseek` wraps `dsh`, not a binary
named `deepseek`.

## `kimi` — the env-only channel Kimi Code leaves open

Kimi Code refuses to read provider credentials from the shell on purpose:
`api_key` / `base_url` come from `config.toml` (or its `[providers.<n>.env]`
sub-table), and `export KIMI_API_KEY=…` does nothing. So the lever every other
CLI target uses is closed here — except for one documented exception, the
`KIMI_MODEL_*` family, "an explicit channel that *does* read credentials from
the shell".

Setting `KIMI_MODEL_NAME` makes kimi synthesize a provider **and** a model alias
in memory, outranking `default_model` in `config.toml` and evaporating with the
process. Four variables are all this target needs:

```sh
KIMI_MODEL_NAME=moonshotai/kimi-k2.7-code   # also the enable switch
KIMI_MODEL_API_KEY=<edgee key>
KIMI_MODEL_BASE_URL=https://api.edgee.ai    # no /v1 — the SDK appends it
KIMI_MODEL_PROVIDER_TYPE=anthropic
```

That makes `kimi` the cleanest CLI target after `claude`: nothing is written to
the user's files, so there is no additive block to maintain (`pi`) and no
patch-and-revert dance (`codex-desktop`), and a bare `kimi` run afterwards is
completely unaffected.

Three details are load-bearing:

- **`base_url` takes no `/v1`.** `KIMI_MODEL_PROVIDER_TYPE=anthropic` selects
  Kimi's Anthropic Messages implementation, which appends `/v1/messages` itself
   — the same rule as `ANTHROPIC_BASE_URL` for Claude Code and `baseUrl` for pi.
- **The Edgee key travels as the provider credential, not as `x-edgee-api-key`.**
  The gateway resolves a key from `x-api-key` or `Authorization: Bearer`, and
  answers 401 to `x-edgee-api-key` on its own. `KIMI_MODEL_API_KEY` lands in the
  former, so it authenticates; there is nothing to add.
- **`KIMI_MODEL_NAME` is the enable switch, and a missing required variable is
  fatal.** Kimi fails at startup rather than quietly falling back to Moonshot, so
  a half-configured launch is loud instead of silently unmetered.

### Session attribution rides `KIMI_CODE_CUSTOM_HEADERS`

`KIMI_MODEL_*` carries no headers of its own, but Kimi Code 0.20.2 added
`KIMI_CODE_CUSTOM_HEADERS` — one `Name: Value` per line, applied to outbound LLM requests. Same
shape as `ANTHROPIC_CUSTOM_HEADERS`, so this target sends the full Edgee header set and sessions
group in the console exactly as they do for Claude Code.

The variable was **not** in the docs site's environment-variables reference at the time of writing —
only in the 0.20.2 release notes. Verified on the wire against a loopback server: `x-edgee-api-key`,
`x-edgee-session-id` and `x-edgee-repo` all arrive on `POST /v1/messages?beta=true`, alongside the
`x-api-key` that `KIMI_MODEL_API_KEY` produces. If a future release drops the variable, the fallback
is an additive `[providers.edgee]` block with `custom_headers` in the user's `config.toml`, the way
`pi.rs` writes `models.json` — but note `custom_headers` values take no `$NAME` env references, so
the key would then sit on disk, and a per-launch session id in a shared file races between
concurrent launches.

## `kilo` — inline config, nothing written anywhere

The Kilo Code CLI is an OpenCode fork: same config schema, same lowercase tool
names, same 32k `OUTPUT_TOKEN_MAX` clamp. So the obvious implementation is
`opencode.rs` with `KILO_CONFIG` swapped in for `OPENCODE_CONFIG`.

Kilo has a better lever. `KILO_CONFIG_CONTENT` takes the config as an **inline
JSON string** and sits near the top of the precedence chain:

```text
remote well-known → ~/.config/kilo/kilo.json → KILO_CONFIG → ./kilo.json
  → .kilo/kilo.json → KILO_CONFIG_CONTENT → managed      (deep-merged, later wins)
```

Two things follow, neither available to the `$TMPDIR` targets:

- **The key never touches disk.** `opencode` and `crush` write the Edgee key into
  a temp config and unlink it on exit; a crash in between leaves it on disk. Here
  it exists only in the child's environment.
- **Kilo does the merge.** `opencode.rs` has to find and parse the user's
  `opencode.json`/`.jsonc` itself — that is what its JSONC stripper is for — so it
  can re-emit their settings alongside ours. `KILO_CONFIG_CONTENT` is merged over
  whatever the user already has, so this target emits one `provider.edgee` key and
  reads nothing. Sitting above the project layer also means a repo-local
  `kilo.json` cannot shadow the Edgee provider.

**`KILO_CONFIG_DIR` is a trap**, and an unusually well-disguised one: the
configuration reference embedded in the binary calls it "appended to the search
list", which would make it the natural home for delivered skills and agents. The
binary resolves `config: KILO_CONFIG_DIR ?? Hc.config` — it **replaces** the
global config root, hiding the user's own commands, agents and skills. Where the
docs and the binary disagree, the binary wins.

Like `opencode` and `crush`, and unlike `claude` and `codex`, this target runs
**entirely on Edgee-supplied credentials** — it does not redirect an agent the
user already authenticated. `kilo auth` is left alone and unused on this path.

## `agy`: Antigravity's enterprise gateway mode, genai wire

`agy` (Antigravity CLI, closed source, replaced Gemini CLI on 2026-05-19) has a documented
[enterprise gateway mode](https://docs.cloud.google.com/gemini/enterprise/docs/ai-developer-tools/connect-enterprise-gateway)
driven entirely by environment variables, so this target writes nothing for routing:

```sh
AGY_LLM_GATEWAY_URL=https://api.edgee.ai        # gateway root, agy appends /v1beta/models/<model>:streamGenerateContent
AGY_LLM_GATEWAY_API_KEY=<edgee key>             # sent as Authorization: Bearer
AGY_LLM_GATEWAY_HEADERS=<Name: Value per line>  # x-edgee-session-id, x-edgee-repo, ...
AGY_LLM_GATEWAY_MODELS=<id,id,...>              # no model discovery in gateway mode
AGY_ACP_ENABLE_GATEWAY_AUTH=1                   # lets `agy acp` use the same gateway
```

The wire protocol is agy's default, `genai` (native Gemini `streamGenerateContent`, served by the
gateway's Gemini ingress), so `AGY_LLM_GATEWAY_WIRE_PROTOCOL` is left unset.

Verified on 2026-11-27 with agy 1.5.15 against a loopback mock: one streaming
`POST /v1beta/models/<model>:streamGenerateContent?alt=sse` per turn (14 tools, `systemInstruction`,
`labels`), a `functionCall` / `functionResponse` round trip, Bearer key and custom headers arriving,
no model-list, `countTokens` or `/v1beta:*` calls, and `agy acp` driven over JSON-RPC reaching the
mock with the same request shape. Not verified against the real gateway or a real model turn.

Load-bearing details:

- **The model list comes from us, as bare ids.** agy never calls `/v1/models`, so launch fetches it
  (filtered like `deepseek`) and passes it through `_MODELS`, default first. agy only raises the
  output limit (65536 instead of 4096) and turns thinking on for the bare ids in its own registry
  (`gemini-3.1-pro`, `gemini-3.8-flash`, ...), so `google/<id>` is sent as `<id>` and the gateway
  resolves a bare path model through its aliases (`gemini-3.1-pro` to
  `google/gemini-3.1-pro-preview`), falling back to `google/<id>`. Other authors keep their prefix
  and run at agy's conservative defaults. The default is `EDGEE_AGY_MODEL`, else
  `google/gemini-3.1-pro-preview` when the gateway lists it, else its first `google/` model; agy
  sees it as `gemini-3.1-pro`, and the OpenAI wire sends the canonical id.
- **An org can curate the list** (org setting `antigravity_models`). Launch asks the gateway for
  `GET /v1/models?agent=antigravity`; a curated response carries `"edgee_selection": "manual"`
  and its `data` is exactly the admin's ids, in order (possibly provider-pinned
  `author/model:provider`). That list is passed as served (still minus app-subscription-only
  models, then through the same bare-id mapping): no `google/gemini-3.1-pro-preview` injection,
  and the default is `EDGEE_AGY_MODEL` when the list contains it, else the admin's first model.
  If no usable curated models remain, launch stops even when `EDGEE_AGY_MODEL` is set.
  Ask an organization admin to add a model the key can use or switch the list to automatic.
  Without the field (automatic list, or a gateway that ignores `?agent=`) the rules above apply.
- **`EDGEE_AGY_WIRE=openai` is the escape hatch.** It restores the old OpenAI wire
  (`POST /v1/chat/completions`, prefixed ids). Any other value means `genai`.
- **`agy acp` is supported** (Zed, JetBrains) on agy 1.3.0 or newer and the `genai` wire; it reads
  only the environment, so no file is written. Older agy and `EDGEE_AGY_WIRE=openai` are refused
  with an explanation. stdout belongs to the JSON-RPC stream, so ACP launches never prompt (an
  unset MCP preference means no MCP; a profile needing login or an org asks for one terminal
  `edgee launch agy` first), skip onboarding and print no session stats.
- **Runs on the Edgee key, not the user's Google plan.** Google sign-in is skipped in gateway mode
  and the two cannot be combined. Same shape as `kimi` and `kilo`. To keep the Google plan, use
  `edgee relay agy` (below).
- **Admin settings outrank the environment.** A machine-level `admin_settings.json`
  (`/etc/antigravity`, `/Library/Application Support/Antigravity`, `%ProgramData%\Antigravity`)
  silently overrides the variables above, so launch refuses when its `gateway.url` differs from
  the configured Edgee Gateway URL or the file is not valid JSON. An unreadable file does not block the launch.
- **Minimum agy 1.2.15**, the first release documenting gateway mode, checked with
  `agy --version`. Documented platforms are macOS arm64 and Linux x86_64.
- **Tier variables are not set.** `AGY_LLM_GATEWAY_TIER_PRO/_FLASH/_FLASH_LITE` are undocumented and
  their effect is unverified.
- **MCP is a temporary entry in the global config.** agy has no per-launch MCP flag and does not
  document env expansion in `headers`, so `mcpServers.edgee` (`serverUrl` + bearer token +
  `X-Edgee-Launch-Id`) is written to `~/.gemini/config/mcp_config.json` (forced to owner-only,
  since it holds the token) and removed on exit only while it still carries this launch's id; other
  servers and keys are untouched, and an invalid file aborts the launch. An `edgee` entry without
  a launch id is the user's own: it is left alone and the session tools are off for that run. A
  killed launch leaves the entry until the next one. Two concurrent launches share the one entry
  (last writer wins), so the earlier launch's tools use the later launch's session.
- **No session-naming nudge.** agy's per-session `--settings` rejects unknown keys and has no
  instructions or rules key, so the model has the Edgee tools but is not told to call them.
- Not routed: Google telemetry, the auto-updater and Sentry. Web fetch runs locally in gateway mode.

### `edgee relay agy`: the user's own Google plan

The relay keeps agy signed in to Google and meters the plan's traffic under the same
`antigravity` key. agy (Go) honours `HTTPS_PROXY`; nothing in it pins certificates.
Arguments after `--` reach agy (`edgee relay agy -- -c`).

Captured on 2026-12-02 with agy 1.5.22 through mitmproxy. Everything goes to
`daily-cloudcode-pa.googleapis.com` over HTTP/1.1 JSON with the user's `Authorization: Bearer ya29.…`:

- **Inference** is `POST /v1internal:streamGenerateContent?alt=sse`. The body is the Code Assist envelope
  `{project, requestId, model, userAgent: "antigravity", requestType: "agent"|"checkpoint", request:
  <Gemini GenerateContentRequest + labels + sessionId>}`. The SSE response is `data: {"response":
  <GenerateContentResponse>, "traceId", "metadata"}`, and every chunk repeats the cumulative
  `usageMetadata`. `functionCall` carries an `id`, and `functionResponse` is sent back under
  `role: "model"`. The command-safety classifier and title generator are calls of their own on this
  same endpoint.
- **The control plane** (`loadCodeAssist`, `fetchAvailableModels`, `fetchUserInfo`,
  `retrieveUserQuotaSummary`, `listExperiments`, …) sits on the same host and goes straight upstream.

Load-bearing details:

- **Only `cloudcode-pa.googleapis.com` and `daily-cloudcode-pa.googleapis.com` are decrypted**
  (`CODE_ASSIST_HOSTS`), host by host, because `daily-` is not a subdomain. Google OAuth,
  `www.googleapis.com`, and telemetry stay blind-tunnelled. Only `/v1internal:streamGenerateContent`
  is rerouted, with `x-edgee-upstream-url`. The gateway forwards it verbatim on the user's token
  (`relay_upstream`, provider `antigravity`) and reads usage from `response.usageMetadata`.
- **Its own CA, `Edgee Antigravity CA`, name-constrained to those two hosts.** Go reads neither
  `NODE_EXTRA_CA_CERTS` nor `CODEX_CA_CERTIFICATE`:
  - **Linux:** the CA is copied alone into `<relay CA dir>/antigravity-trust/`, and that directory is
    prepended to `SSL_CERT_DIR` (else Go's defaults `/etc/ssl/certs:/etc/pki/tls/certs`). Go adds
    every file there to the system bundle, so blind-tunnelled hosts keep their real roots. Verified
    with agy 1.5.22: trusted with the directory, `x509: certificate signed by unknown authority`
    without it, and direct Google TLS unaffected.
  - **macOS:** Go uses the platform verifier, so the CA is trusted once in the System keychain,
    like the Copilot CA. `edgee relay agy --untrust` removes it.
  - **Windows:** refused with a pointer to `edgee launch agy`, since the relay has no trust-store
    path there.

### `agy-desktop`: Edgee models in the desktop app

`edgee launch agy-desktop` starts Antigravity 2.15+ in [enterprise gateway mode](https://docs.cloud.google.com/gemini/enterprise/docs/ai-developer-tools/connect-enterprise-gateway).
It fetches the same model list as `edgee launch agy` (including an org-curated
`antigravity_models` list, same order and default) and passes it, the gateway URL, the
Antigravity key and session headers in the child environment. It does not modify desktop
settings or start a proxy. Quit the app completely before switching modes: an existing
process keeps the environment it started with.

### `edgee relay agy-desktop`: the desktop app on the Google plan

The Antigravity desktop app (Electron) never calls the model itself. It spawns its bundled
`resources/bin/language_server`, the same Go Code Assist client as the CLI, with
`{...process.env, ...loginShellEnv}`. The login shell inherits the app's environment and only
drops shell state (`PWD`, `TERM`, …), so `HTTPS_PROXY` and `SSL_CERT_DIR` reach the language
server and nothing in the app is patched. Verified on 2026-12-03 with Antigravity 2.37.0 on Linux:
control-plane calls passed through, and `v1internal:streamGenerateContent` was rerouted to the
gateway and streamed back.

- **Same relay, desktop lifecycle.** Hosts, CA, key and env are shared with `relay agy`. Like
  `copilot-desktop`, the app is spawned directly and killed before the proxy stops; an existing
  instance takes over a second launch, which is reported instead of running unrouted.
- **Binary.** macOS: `/Applications/Antigravity.app` or `~/Applications` (the executable name,
  `Contents/MacOS/Antigravity`, is assumed, not verified). Linux: `antigravity` on `PATH`; the
  tarball has no installer, so link its `antigravity` binary into `PATH`.
- **Its own browser traffic is not routed.** Chromium may follow the proxy variables, but the relay
  blind-tunnels everything except the two Code Assist hosts, which only the language server calls.

## `copilot-cli` — relay, not env injection: the BYOK lever costs the user their plan

The obvious lever, `COPILOT_PROVIDER_BASE_URL` (+ `COPILOT_PROVIDER_TYPE` /
`COPILOT_PROVIDER_API_KEY` / `COPILOT_PROVIDER_HEADERS`), is real and works —
verified end to end against a loopback mock: it POSTs standard `/v1/messages`
Anthropic-shaped requests carrying whatever headers `COPILOT_PROVIDER_HEADERS`
sets. But per `copilot help environment`, setting it **"uses this provider
instead of GitHub Copilot's model routing. GitHub authentication is not
required."** That's the same trap as `codex-desktop`'s ChatGPT tab, just in CLI
form: the env-injection path doesn't meter the user's *paid Copilot seat*, it
replaces it with a bare BYOK shell pointed at Edgee — architecturally identical
to `kimi`/`pi`, not to `claude`/`codex`.

So this target relays instead, following `copilot-vscode` (they share the
`copilot` provider key and both MITM [`COPILOT_ONLY_HOSTS`](../relay/handler.rs),
i.e. `githubcopilot.com`; `api.github.com` stays blind-tunnelled). That's also why it's named
`copilot-cli` rather than bare `copilot`, breaking rule 1's "reserve the bare
name for the primary CLI": its transport and passthrough semantics pair it with
`copilot-vscode` as another surface of the same product, not with the
direct-env-injection CLIs (`claude`, `codex`, `kimi`, …). Bare `copilot` stays
unclaimed.

Two things made relay viable here, verified directly against the installed
`@github/copilot` 1.0.83 binary (no real GitHub account available, so the
verification stops at the transport layer — TLS trust and proxying — not the
full authenticated request/response cycle):

- **Native (non-BYOK) traffic honors `HTTPS_PROXY`.** With a well-formed but
  invalid fine-grained PAT (`GITHUB_TOKEN=github_pat_…`), the CLI issued
  `CONNECT api.github.com:443` straight through a logging proxy before failing
  on the token check — confirming the standard proxy env is read before GitHub
  auth is attempted, not bypassed by some hardcoded transport.
- **It honors `NODE_EXTRA_CA_CERTS`.** A BYOK request pointed at a local HTTPS
  mock signed by a throwaway CA failed TLS verification until
  `NODE_EXTRA_CA_CERTS` was set to that CA's cert, then succeeded — the same
  mechanism `claude`, `copilot-vscode`, and explicit Cursor Plan launches rely on for relay
  MITM trust (see `spawn_agent`). Native model requests use a stricter platform
  verifier, so the dedicated, name-constrained Copilot CA is also installed in
  the macOS system keychain on first launch.

Net effect: `edgee launch copilot-cli` spawns `copilot` directly (TUI-style, no
`--wait`, same as `claude`/`codex`) with the relay's proxy env and CA, and its
real Copilot-billed traffic to `githubcopilot.com` reroutes through the
gateway, preserving the user's actual GitHub Copilot subscription, which the
BYOK lever cannot do.

Every relay reserves its own OS-assigned loopback port, so concurrent sessions
do not share a relay or session attribution. The Copilot CLI relay stops when
its Copilot process exits. Proxy-only mode also chooses an available port and
prints the address for external clients; use `edgee relay <target> --no-launch
--port <port>` when a client needs a stable address. Explicit `--port` values
always take precedence.

Launch sets `COPILOT_CLI_DISABLE_WEBSOCKET_RESPONSES=true` because the gateway
relay supports HTTP Responses, not WebSocket upgrades. Model catalogs pass
through unchanged; GitHub subscription credentials remain intact.

### What the launch injects

Prepared in `copilot_cli::prepare`, after the relay has created the session,
and placed before the user's args. Verified against Copilot CLI 1.0.90:

- **Edgee MCP**, gated like `claude`: `--additional-mcp-config=@<file>` (a temp
  file, so the token stays out of argv) plus `--allow-tool=edgee-session`. The
  server is named `edgee-session`, not `edgee`: Copilot's MCP namespace is flat,
  and an injected server silently shadows an org plugin's server of the same
  name.
  Edgee MCP transports share `mcp::edgee_http_headers`: user bearer token plus
  `X-Edgee-Launch-Id` set to the actual launcher ID. Claude, Codex, Copilot CLI
  and OpenCode all require this context; native session tool arguments stay native.
- **Session instructions** via `COPILOT_CUSTOM_INSTRUCTIONS_DIRS`. Copilot only
  reads `.github/instructions/*.instructions.md` from those directories.
- **Org plugins**: the Claude bundle, one `--plugin-dir=` per plugin. Copilot
  reads `.claude-plugin/plugin.json` and Claude-format hooks.
- **Statusline**: checked on every launch in `~/.copilot/settings.json`, and
  pointed at this binary through `EDGEE_BIN`. See `statusline/copilot.rs`.

## `edgee-mcp-gateway` — the org's MCP tools on `claude` and `codex`

When the org reports `mcp_tools_available`, `claude` and `codex` launches also
register an HTTP MCP server named `edgee-mcp-gateway` at `<gateway_url>/mcp` (the
same gateway URL the launch routes model traffic to), authenticated with the
agent's own `x-edgee-api-key`. It is independent of the session-tracking `edgee`
server: the member's MCP preference and `EDGEE_MCP_INJECTION_DISABLED` do not
affect it; `EDGEE_MCP_TOOLS_DISABLED=1` turns it off locally.

The first eligible launch with an older key requests an owner-signed key for
private MCP tools. This keeps the selected model key and connection preference.
If the refresh fails, shared tools and model requests can still use the cached
key. `edgee print-config` never refreshes keys.

- **Claude**: `--mcp-config=` points to a private per-launch file in `mcp-configs/`
  when either server is present. Edgee removes it when Claude exits. Gateway
  tools are not listed in `--allowedTools`: the user approves each call.
- **Codex**: `-c mcp_servers.edgee-mcp-gateway.url=…` and
  `-c mcp_servers.edgee-mcp-gateway.http_headers={"x-edgee-api-key"=…}`, with no
  `enabled_tools` restriction.

## Planned targets (same rules)

| Target | Product | Likely provider | Likely transport |
|---|---|---|---|
| `claude-vscode` | Claude Code in VS Code | `claude` | Relay or native config |

## Checklist for a new target

1. Pick the **canonical launch name** with the rules above.
2. Add `src/commands/launch/<name>.rs` (use underscores in the
   module file, hyphens in the clap `name` when needed — e.g. `copilot_vscode.rs`
   → `copilot-vscode`).
3. Register it under `launch/mod.rs`:
   - CLI targets first, then Apps & editors.
   - Set `next_help_heading` on the first variant of each group.
   - Keep `about` text product-clear (`… CLI`, `… IDE`, …).
4. Map to the correct **provider key** in auth / credentials (may already exist).
5. Choose transport:
   - CLI with base URL / headers → follow `claude.rs` / `codex.rs`.
   - App that cannot be pointed at the gateway → thin wrapper calling
     `relay::run_for_agent("<canonical>")` (see `copilot_vscode.rs`).
6. If relay: accept only the canonical name from launch; put legacy spellings in
   `relay::canonicalize_target` as aliases, not as new public targets. Never
   alias a reserved bare CLI name to an app surface.
7. Support `edgee print-config <target>` (see below): route every
   file the launch writes through `preview::write_file`, skip edits to the
   agent's own config in preview, and call `preview::emit(&cmd)` (or
   `emit_tokio`) right before spawning. Relay targets get this for free.
8. Update the root `README.md` supported-setups table.
9. `edgee alias` covers both CLI and apps under one command:
   - CLI → PATH shims / shell aliases
   - Apps → desktop wrappers (macOS `.app`, Linux `.desktop`, Windows `.lnk`),
     **only if the host app is already installed**
   Register new app targets in `commands/alias/desktop.rs` (`AppSpec` + detection).

## `edgee print-config`: what a launch injects, without launching

`edgee print-config <target>` takes the same targets and agent args as
`edgee launch`, runs the target's launch code with preview mode on and prints the command, the env
it sets or removes, every file it would write and notes on the rest, then exits
without starting anything. It is a local debugging aid: keys and tokens print
in full, as the agent receives them. `--copy` also puts the printout on the
clipboard. Lives in [`preview.rs`](preview.rs).

The preview must leave no trace. Shared code already enforces it: credentials
are never written, login/org/MCP prompts and key creation bail or are skipped,
the session id is the placeholder `<session-id>`, plugins are not synced, and
the relay creates, trusts and binds nothing (`<port>` stands for the proxy port).
A target's own side effects (its config edits, installs, temp files, backups)
are its job to gate on `preview::enabled()`. A target the user never launched
has no Edgee key yet, so its preview stops and says to launch it once.

## Anti-patterns

- Exposing transport in the public UX (`edgee launch foo --relay` as the main path for apps that *only* work via relay — prefer a dedicated target that always relays).
- Using the IDE host name as the only public target when multiple products share that host (`vscode` alone).
- One subcommand with many surface flags (`--desktop`, `--vscode`, `--cli`).
- Forcing launch target name == provider key when multiple surfaces share billing/pipeline.
- Taking the bare product name for a non-CLI surface when a CLI is planned (`copilot` for VS Code).

## `copilot-desktop` — local app sessions through the Copilot relay

macOS app 1.1.20 ships Copilot CLI 1.0.84-5. Launch
`GitHub Copilot.app/Contents/MacOS/github` directly so proxy env and
`NODE_EXTRA_CA_CERTS` reach that runtime. Native `/responses` traffic and a `bash`
tool round trip were verified on 2026-09-14. The released app explicitly ignores
`COPILOT_CLI_PATH`; BYOK replaces the user's subscription, so neither is used.
The bundled CLI's native model client also uses the dedicated, name-constrained
Copilot CA in the macOS system keychain.

This surface shares the established `copilot` key, settings and metering, as do
`copilot-cli` and `copilot-vscode`. No new backend slug or gateway strategy is needed
for this launcher. App exit stops the relay; Ctrl-C closes the app before stopping
the relay. Quit an existing app first to avoid singleton handoff.

Remote/cloud runtimes do not inherit local proxy settings. Plugin delivery remains
unverified for all four component kinds and is reported as unsupported. Windows/Linux
app paths and transport remain unverified; this launch target currently supports macOS only.

## `copilot-xcode` — Copilot in Xcode's coding assistant

Named like `copilot-vscode`, not bare `xcode`: Xcode also hosts Claude Agent and Codex,
which this target does not route, and `claude-xcode` / `codex-xcode` stay free.

Xcode 27.3 beta (27C5020n) downloads Copilot CLI into
`~/Library/Developer/Xcode/CodingAssistant/Agents/` and spawns it as its own child:
`copilot --acp --disable-client-telemetry --plugin-dir …/xcode-integration`, with
`COPILOT_HOME` under `CodingAssistant/copilot/`. ACP is the stdio protocol between Xcode
and that child, not the network path — the child calls `githubcopilot.com` with the
user's GitHub token like `copilot-cli` does. So the transport is `copilot-cli`'s, for the
same reason: `COPILOT_PROVIDER_*` is BYOK and drops the subscription. Edgee launches
`Xcode-beta.app/Contents/MacOS/Xcode` directly (not `open -a`, which can reuse an instance
started without the env); the child inherits proxy env, `NODE_EXTRA_CA_CERTS` and
`COPILOT_CLI_DISABLE_WEBSOCKET_RESPONSES=true`. Verified on 2026-11-12 with bundled Copilot
CLI 1.0.100: the env reached both `copilot --acp` children, and a chat turn's
`POST api.business.githubcopilot.com/v1/messages` was rerouted to the gateway (200, SSE),
with `user-agent: … client/Xcode`. `/models` and `/mcp/readonly` pass through unchanged.
A file-read turn completed a `tool_use` → `tool_result` → answer round trip through the
gateway. Xcode exposes its tools over MCP (`mcpbridge`) as `xcode-tools-Xcode*`
(`XcodeRead`, `XcodeWrite`, `XcodeLS`, …), names no gateway trimming strategy knows yet.

Xcode exit stops the relay; Ctrl-C closes Xcode first. The beta bundle
is preferred over `Xcode.app`; `EDGEE_XCODE_BINARY` overrides. Plugin delivery is
structurally unsupported — Xcode owns the child's argv and `COPILOT_HOME`.

The relay reserves an available port before launching Xcode and passes that same
listener to the proxy, avoiding collisions with other relays.

## `intellij` — GitHub Copilot in IntelliJ IDEA

Quit IntelliJ IDEA completely, then run `edgee launch intellij /path/to/project`.
The GitHub Copilot plugin must be installed and signed in. The launch shares
Copilot credentials, settings and usage attribution with the other Copilot targets.
It reserves an available local port so it can run alongside them.

The IDE executable inherits proxy environment variables and `NODE_EXTRA_CA_CERTS`,
which [GitHub documents for Copilot](https://docs.github.com/en/copilot/concepts/network-settings).
An explicit IDE HTTP Proxy setting takes precedence; select **No proxy** in the
IDE to let Copilot use the launch environment. Certificate verification remains
enabled. No IDE configuration files or system trust stores are changed.

Standard macOS application bundles are detected in `/Applications` and
`~/Applications`; elsewhere the launcher must be on PATH (`idea` / `idea.sh` on
Linux, `idea64.exe` / `idea.exe` on Windows). For Toolbox or custom installations,
set `EDGEE_INTELLIJ_BINARY` to the executable path (on macOS, the app bundle's
`Contents/MacOS/idea`, not the `.app` directory).

`edgee alias intellij` installs a desktop wrapper when the IDE is detected.
Keep the launch command running for the session and quit the IDE before stopping
Edgee. A launcher can hand off to an existing IDE and exit, so Edgee keeps serving
until Ctrl-C. Live Copilot traffic still needs validation with an installed IDE;
this target is experimental until then. Other AI plugins and remote/cloud agent
sessions are outside this target's supported scope.

## `phpstorm` — GitHub Copilot in PHPStorm

Quit PHPStorm completely, then run `edgee launch phpstorm /path/to/project`.
It uses the same Copilot relay, proxy environment, Node CA and editor lifecycle
as IntelliJ. Install and sign in to the GitHub Copilot plugin, and use **No proxy**
in the IDE's HTTP Proxy settings so the launch environment applies.

The launcher detects `PhpStorm.app` or `PHPStorm.app` in system/user Applications
on macOS, or `phpstorm` / `phpstorm.sh` (`phpstorm64.exe` / `phpstorm.exe` on
Windows) on PATH. Set `EDGEE_PHPSTORM_BINARY` for another executable location.
`edgee alias phpstorm` installs a desktop wrapper when the IDE is detected.
Keep the terminal running until the IDE quits. Live Copilot validation is pending.

## `android-studio` — GitHub Copilot in Android Studio

Quit Android Studio completely, then run `edgee launch android-studio /path/to/project`.
Android Studio is built on the IntelliJ Platform, so it uses the same Copilot relay,
proxy environment, Node CA and editor lifecycle as IntelliJ, on an OS-assigned local port.
Install and sign in to the GitHub Copilot plugin, and use **No proxy** in the IDE's
HTTP Proxy settings so the launch environment applies. Only the GitHub Copilot
plugin is routed; Gemini in Android Studio is out of scope.

The launcher detects `Android Studio.app` or `Android Studio Preview.app` in
system/user Applications on macOS, or `studio` / `studio.sh` (`studio64.exe` /
`studio.exe` on Windows) on PATH. Set `EDGEE_ANDROID_STUDIO_BINARY` for another
executable location (on macOS, `Contents/MacOS/studio` inside the bundle).
`edgee alias android-studio` installs a desktop wrapper when the IDE is detected.
Keep the terminal running until the IDE quits. Live Copilot validation is pending.

## Pi and OMP with existing provider logins

`edgee relay pi` and `edgee relay omp` run the original CLI behind the relay,
using its existing configuration and provider credentials, including GitHub
Copilot. Both use the `pi` Edgee key for passthrough and intercept the Copilot hosts in addition
to the standard inference hosts. They write no provider blocks. They load the
`pi-edgee` extension (the same pinned release and override as `edgee launch pi|omp`)
with a launch context listing the intercepted hosts in `relayHosts`: it registers
no provider and shows the Edgee statusline and session metadata for the agent's
models served from those hosts. A pi-edgee the user loads themselves is left alone
and gets no context. Select and sign in to GitHub Copilot in the agent.

Pi and OMP each reserve an available port; `--port` overrides either.
`--no-launch` runs just the proxy and prints its address for an externally started client.
Pi enables `NODE_USE_ENV_PROXY`; use a Node runtime that supports this flag for
native fetch traffic. OMP receives `PI_PROXY` and `PI_PROXY_GITHUB_COPILOT`
([upstream proxy documentation](https://github.com/can1357/oh-my-pi/blob/main/docs/environment-variables.md)).
These relay paths still need live Copilot validation.

Provider relays (`pi`, `omp`, `opencode`) route ChatGPT Codex subscription calls
through the Codex pipeline using the `codex` Edgee key. The subscription bearer
token is preserved. These requests receive a `codex/edgee-relay` User-Agent
prefix so the gateway selects subscription handling, with the original agent
identity retained as a suffix. Copilot calls continue to use upstream passthrough.

Pi's OpenAI provider with "Sign in with ChatGPT" (or an OpenAI API key) calls
`api.openai.com/v1/responses`. That is not the Codex endpoint: it uses upstream
passthrough on the `pi` key, and the gateway records ChatGPT tokens as plan usage.
