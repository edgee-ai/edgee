# How the Edgee CLI wraps coding agents

**Status:** reference document, kept in sync with `src/commands/launch/` and `src/commands/relay/`.
**Audience:** engineers working on launch targets, and anyone answering technical questions about how interception works.

The CLI connects coding agents to Edgee Gateway, which routes model requests according to
team policies. The transports below work independently of the
[Reflex Code research preview](../README.md#how-reflex-code-reads-a-session).
In the preview, Reflex Code classifies tasks locally. The agent’s requests still travel
through the configured transport.

When an organization runs Reflex Code for a launch (an admin setting in the console: the whole
organization, or selected squads, members and coding-agent keys, the launch naming its key), or
the developer annotates their turns (`EDGEE_ANNOTATE=1`, or `annotate = true` in the profile), the
launch also starts a local proxy on `127.0.0.1` between the agent and the Gateway, for as long as
the agent runs. The agent's model base URL points at it, and it passes every request on unchanged,
adding Reflex Code's label to the first request of each turn the developer starts. It reads the
Messages API, Chat Completions, Responses and Gemini requests. CLI agents and relayed apps use it;
`edgee launch omp`, `edgee launch cursor` and `edgee launch codex-desktop` do not, because they
write a lasting config file rather than a per-launch one. When the proxy cannot start, the agent
talks to the Gateway directly.

While the developer annotates with Reflex Code installed, Reflex Code's local daemon serves one
page in the browser, on `127.0.0.1`, for the user's annotated sessions. It lists their
turns and asks how hard each was, its kind of work and the reaction to the turn before. Each
session's proxy keeps its own turns and saves the answers given to them; the page reads them on the
proxy's private socket. For all agents, including Claude Code, the proxy identifies turns
from model requests and shows the previous reply when a later request includes it. It
cannot tell whether a turn was interrupted. Only sessions with a page send
`x-edgee-annotate: 1` to the Gateway.

To recognize retries, the proxy compares the prompt and a local fingerprint of the
conversation history, including `conversation` and `previous_response_id` when supplied. Repeating
`continue` after another exchange starts a new turn. Resending the same request
reuses the original turn and its gateway request ID.
The proxy attaches a reply to an earlier turn only when exactly one retained turn
matches both the previous prompt and the history leading up to it. Otherwise the
earlier turn's reply stays blank.

Annotation requires Reflex Code and a signed-in organization, not the Claude Code
mod or MCP injection. The browser is the only place to answer. The launch proxy
sends labels and turn metadata, never conversation text, to
`POST /v1/organizations/:orgId/launch-sessions/:sessionId/turn-annotations`
using the CLI's user token. Answers appear as saved only after a `204` response.
To change annotation mode, relaunch with `EDGEE_ANNOTATE=1` or `0`.

Launching an agent does not open a browser. Run `edgee reflex annotate` in another terminal.
The CLI gets one-time links over the daemon's Unix socket. It opens one through a user-only
redirect file, so no code appears in process arguments, and prints another for a browser that
cannot read that file. The page spends the code for the daemon's token, removes it from the
address bar, and sends the token with reads and saves. The daemon issues a new token on
restart. Processes running as the same user can still obtain it.

The browser page is optional in Reflex protocol 1. If other sessions are using an older
daemon without the page, new launches share it rather than interrupt those sessions.
To enable the page, wait for those sessions to finish, run `edgee reflex stop`, then
relaunch the annotated agent with the updated CLI.

Requests that Codex, OpenCode or Claude mark as a subagent's are left out; other agents do not mark
theirs, so a subagent's first message can appear as a turn. Only labels are saved, never text.

[The annotation page](annotation-page.md) diagrams the components, one turn, and the security
model.

This document answers six questions, mechanism by mechanism, with links to each vendor's own
documentation. The [FAQ](#faq) answers them in this order:

1. How does interception actually work?
2. Is it consistent with the providers' terms?
3. Can a vendor update break it?
4. Does it need a local proxy, a certificate, a wrapper, or an endpoint agent?
5. Can a provider block Edgee technically or contractually?
6. Are there official partnerships or integrations?

The short answer is in two parts.

**For most terminal agents, the Edgee CLI sets configuration variables documented by the vendor.**
There is no binary patching, no code injection, no credential extraction, no reverse-engineered API.

For Copilot in VS Code, Claude Desktop, and Cursor Plan mode, the Edgee CLI runs a **local, opt-in, scoped
MITM relay**. `edgee launch cursor` instead uses Cursor's documented OpenAI-compatible BYOK path.
Relay posture is stated plainly in [Transport C](#transport-c-local-relay) and in
[Fragility](#fragility-what-a-vendor-update-can-break).

---

## The three transports

Each launch target uses one of the following transports to connect to Edgee Gateway.

| Transport | What the CLI does | Targets | Vendor-documented? |
| --- | --- | --- | --- |
| **A. Environment / config injection** | Sets documented env vars or CLI config flags on the child process only | `claude`, `codex`, `opencode`, `codebuddy`, `crush`, `kimi`, `kilo`, `pi` | **Yes**, with one caveat. Each variable below links to the vendor's own docs; `KIMI_CODE_CUSTOM_HEADERS` is announced in Kimi's release notes but missing from its reference page |
| **B. Config-file patch** | Writes provider settings into the app's own configuration | `omp`, `cursor`, `codex-desktop` | **Partly.** The config keys are documented; patching another app's storage is our own pattern |
| **C. Local relay (MITM)** | Runs a loopback proxy, decrypts only known inference hosts, reroutes to the gateway | `copilot-vscode`, `copilot-desktop`, `copilot-xcode`, `claude-desktop`; `edgee relay cursor` for Plan mode | **No.** It uses documented proxy and CA plumbing, but the interception itself is outside any published contract |

Transport A covers the products that drive most enterprise coding-agent spend. Transport C is the
compatibility path for GUI apps that expose no configuration surface at all.

**Nothing runs as a daemon, a system extension, a kernel module, or an endpoint agent.** The relay
is a foreground process started by the launch command and bound to loopback; it is never installed
or registered, and it does not survive the terminal. Edgee never modifies the agent's binary, its
installed files, or its stored credentials. Two config files are the exceptions: `codex-desktop`'s,
which is reverted about ten seconds later, and `omp`'s `models.yml`, which gains two namespaced
provider keys and keeps them.

---

## Transport A: environment and config injection

### Claude Code (`edgee launch claude`)

Implementation: [`src/commands/launch/claude.rs`](../src/commands/launch/claude.rs)

```
ANTHROPIC_BASE_URL      = https://<gateway>
ANTHROPIC_CUSTOM_HEADERS= x-edgee-api-key: …
                          x-edgee-session-id: …
                          x-edgee-repo: …            (when in a git repo)
ENABLE_TOOL_SEARCH      = true                        (unless already set: Claude Code before 2.1.304 turns
                                                       MCP tool search off behind a custom base URL)
_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL = 1          (plan connection, unless already set: Claude Code
                                                       keeps its model catalog and current /model rows)
```

Plus, when the user has opted into Edgee's MCP server, three documented CLI flags:
`--mcp-config=<file>`, `--append-system-prompt <text>`, `--allowedTools=<list>`.
With it, on Claude Code 2.1.287 or later, `--plugin-dir <dir>` loads the Claude Code mod the CLI
bundles (`mods/edgee`, written to `~/.edgee/mods/`): a `/edgee` command and side
pane that reroute the session through the Edgee MCP server. `EDGEE_MODS_DISABLED=1` turns it off.

**This is Anthropic's own documented gateway configuration.** Anthropic publishes a four-page
specification for third-party LLM gateways:

- [Other LLM gateways](https://code.claude.com/docs/en/llm-gateway), the overview
- [Connect Claude Code to an LLM gateway](https://code.claude.com/docs/en/llm-gateway-connect)
- [Roll out an LLM gateway for your organization](https://code.claude.com/docs/en/llm-gateway-rollout)
- [Gateway protocol reference](https://code.claude.com/docs/en/llm-gateway-protocol), the wire contract

The protocol reference is explicit that custom headers are part of the contract:

> "If your developers set `ANTHROPIC_CUSTOM_HEADERS`, those headers appear on requests as well."

It also documents `x-claude-code-session-id`, which Anthropic supplies so that a gateway can
"aggregate all requests from one session without parsing request bodies". Per-session attribution is
therefore an intended gateway capability, not something Edgee extracts.

#### Subscriptions: what Anthropic's own documentation says

Anthropic documents two ways of running Claude Code through a gateway, and they differ in exactly
the respect that matters here: whether the gateway also supplies a credential.

> "While a gateway credential variable or `apiKeyHelper` is active, a developer's claude.ai
> subscription isn't used: the credential replaces the subscription login for that session […]
> `ANTHROPIC_BASE_URL` is the variable that points Claude Code at the gateway. **Setting only that
> variable, without a gateway credential, doesn't replace the subscription. Requests still route
> through the gateway, but a saved claude.ai login remains the active credential, so its usage
> limits and billing apply.** Gateways that pass this traffic on to Anthropic must forward the OAuth
> capability in `anthropic-beta`."
>
> — [Other LLM gateways § Subscriptions and gateways](https://code.claude.com/docs/en/llm-gateway#subscriptions-and-gateways)

**Edgee sets `ANTHROPIC_BASE_URL` and `ANTHROPIC_CUSTOM_HEADERS`, and no credential variable at
all** — not `ANTHROPIC_API_KEY`, not `ANTHROPIC_AUTH_TOKEN`, not `apiKeyHelper`. The
`x-edgee-api-key` header is a *custom* header addressed to Edgee Gateway. It is not an Anthropic
credential, and Claude Code does not treat it as one. So the user's own claude.ai OAuth login stays
the active credential, the request is billed to their subscription, and their usage limits apply.
That is precisely the second configuration Anthropic describes above.

"Works with consumer subscriptions" is therefore not a workaround. It is the documented behaviour of
the variable Anthropic publishes for gateways. Anthropic also documents the obligation that comes
with it: forward `anthropic-beta` verbatim, including the OAuth capability, or those requests fail
with `401`. Edgee's gateway meets that obligation.

Two consequences worth stating:

1. Edgee never extracts, stores, or replays the user's Anthropic credential. It transits the gateway
   in the `Authorization` header the client sets, is forwarded upstream unchanged, and is not
   persisted. Edgee's own auth travels in a separate header, and the CLI never reads the user's
   credential at all.
2. Anthropic is aware of this traffic pattern and specifies it. What it does *not* do is endorse
   specific vendors: "Anthropic doesn't endorse, maintain, or audit third-party gateway products,
   and doesn't support routing Claude Code to non-Claude models through any gateway." That second
   clause matters for the routing pillar, and is answered in
   [FAQ 2](#2-is-it-consistent-with-the-providers-terms).

### Codex CLI (`edgee launch codex`)

Implementation: [`src/commands/launch/codex.rs`](../src/commands/launch/codex.rs)

Edgee passes documented `-c` config overrides to the child process:

```
-c model_provider="edgee-cli"
-c model_providers.edgee-cli.name="EDGEE"
-c model_providers.edgee-cli.base_url="https://<gateway>/v1"
-c model_providers.edgee-cli.http_headers={"x-edgee-api-key"=…,"x-edgee-session-id"=…}
-c model_providers.edgee-cli.wire_api="responses"
-c model_providers.edgee-cli.requires_openai_auth=true
```

Every key used here — `model_provider`, `model_providers.<id>`, `name`, `base_url`, `wire_api`,
`http_headers` and `requires_openai_auth` — appears in OpenAI's
[config reference](https://learn.chatgpt.com/docs/config-file/config-reference). The `-c` one-off
override syntax is documented at
[Advanced config § one-off overrides from the CLI](https://learn.chatgpt.com/docs/config-file/config-advanced#one-off-overrides-from-the-cli).
`http_headers` exists precisely so that a custom provider can carry gateway routing headers.

Edgee does not touch `~/.codex/auth.json`, does not set `CODEX_ACCESS_TOKEN`, and does not set
`env_key`. `requires_openai_auth` is what makes Codex attach its own ChatGPT credential to a custom
provider — it is the setting OpenAI documents for reaching OpenAI models through an LLM proxy, and
it changes only *which credential is sent*, never the destination: requests still go to the
configured `base_url`. Without it Codex treats the provider as unauthenticated and sends no
`Authorization` header at all, which the gateway rejects. So Codex forwards its own credential and
Edgee's key rides in a separate header. Same shape as Claude Code: **the agent keeps its identity,
Edgee adds its own.**

### OpenCode (`edgee launch opencode`)

Implementation: [`src/commands/launch/opencode.rs`](../src/commands/launch/opencode.rs)

Edgee reads the user's existing `opencode.json` or `.jsonc`, merges in a `provider.edgee` block,
writes the result to a per-session temp file, and points the child at it with `OPENCODE_CONFIG`. The
user's own file is never modified.

Both mechanisms are documented:

- [`OPENCODE_CONFIG`](https://opencode.ai/docs/config/): "Specify a custom config file path using the
  `OPENCODE_CONFIG` environment variable."
- [Custom / OpenAI-compatible providers](https://opencode.ai/docs/providers/) describes exactly the
  block Edgee writes: `npm: "@ai-sdk/openai-compatible"`, `options.baseURL`, `options.apiKey`,
  `options.headers` ("Custom headers sent with each request"), and the `models` map with
  `limit.context` and `limit.output`.

Edgee fills the `models` map from the gateway's `/v1/models` listing, and the per-model `cost` rates
from the Edgee catalog, so OpenCode's own cost display stays accurate.

On OpenCode 2.x, Claude models (`anthropic/…`) override the provider package with
`@opencode/ai/providers/anthropic-compatible` ([model `package`](https://opencode.ai/docs/providers/)),
so they call the gateway's `/v1/messages` instead of Chat Completions. Their effort levels are declared
as `capabilities.reasoning.effort`, from which OpenCode builds its own Claude variants (adaptive
thinking with a summarized display, plus `output_config.effort`). OpenCode 1.x keeps every model on
Chat Completions, because it ignores per-model package overrides.

OpenCode and Crush work differently from Claude Code and Codex, in a way worth being explicit about.
With Claude Code and Codex, Edgee redirects an agent the user already runs, and their own provider
credential keeps working. With OpenCode and Crush, Edgee instead appears as an **additional provider
named "Edgee"** that the user selects, billed through their Edgee or BYOK credentials. No
subscription is involved on this path.

### CodeBuddy (`edgee launch codebuddy`)

Implementation: [`src/commands/launch/codebuddy.rs`](../src/commands/launch/codebuddy.rs)

```
CODEBUDDY_BASE_URL       = https://<gateway>/v1
CODEBUDDY_CUSTOM_HEADERS = x-edgee-api-key: …\nx-edgee-session-id: …
```

Both are documented in CodeBuddy's
[Environment Variables Reference](https://www.codebuddy.ai/docs/cli/env-vars). `CODEBUDDY_BASE_URL`
is the documented way to point the CLI at "any third-party model service compatible with the
Anthropic protocol", and `CODEBUDDY_CUSTOM_HEADERS` is documented as "useful for gateways/proxies
that require auth or routing headers" — a verbatim description of this use case.

> ⚠️ **Known defect.** `codebuddy.rs:60-62` builds the repo header in TOML syntax
> (`,"x-edgee-repo"="…"`), copied from `codex.rs`, then appends it to a newline-delimited header
> string. Repo attribution is therefore malformed for CodeBuddy sessions. Small fix, not yet made.

### Crush (`edgee launch crush`)

Implementation: [`src/commands/launch/crush.rs`](../src/commands/launch/crush.rs)

Edgee reads the user's global `crush.json`, merges in a `providers.edgee` entry
(`type: "openai-compat"`, `base_url`, `api_key`, `extra_headers`, `models[]`), writes it to a
per-session temp directory, and points the child there with `CRUSH_GLOBAL_CONFIG`. Project-level
config still wins, as Crush intends.

`CRUSH_GLOBAL_CONFIG` and the `openai-compat` provider type are documented in the
[Crush README](https://github.com/charmbracelet/crush). Note, however, that Crush has since
introduced a `crushrc` format and now describes the JSON config as deprecated. That makes this the
least future-proof of the Transport A integrations, and it should be migrated.

### DeepSeek Harness (`edgee launch deepseek`)

Implementation: [`src/commands/launch/deepseek.rs`](../src/commands/launch/deepseek.rs)

Launches `dsh` with a private temporary `--patch` overlay. The
[`llm-pi-ai` provider](https://github.com/deepseek-ai/deepseek-harness/blob/HEAD/packages/llm/llm-pi-ai/README.md)
uses OpenAI Chat Completions, the gateway's `/v1` root, child-only
`EDGEE_API_KEY`, and Edgee session/repo/debug headers. Launch provisions and
validates a dedicated `deepseek` key through Edgee authentication and onboarding;
key settings come from `edgee settings deepseek`. The console backend must
support the `deepseek` coding-assistant identifier. `agent-default-model`
selects the Edgee provider for new sessions; existing sessions keep their saved
selection. Other configured providers remain available and are not routed.

No Edgee edits to harness profiles or credentials; the overlay is deleted on child
exit. Default surface: `web`. Explicit profile names and `--profile` work;
plugin management passes through without an overlay. Default model:
`deepseek/deepseek-v4-pro`, overridden by `EDGEE_DEEPSEEK_MODEL`. Gateway
`/v1/models` populates the picker at launch; catalog metadata supplies context
windows, text/image inputs, and reasoning efforts. Known app-subscription-only
models are filtered out. Discovery failure falls back to the selected default;
the override remains selectable even when absent from the listing.

### Kimi Code (`edgee launch kimi`)

Implementation: [`src/commands/launch/kimi.rs`](../src/commands/launch/kimi.rs)

```
KIMI_MODEL_NAME          = moonshotai/kimi-k2.7-code
KIMI_MODEL_API_KEY       = <edgee key>
KIMI_MODEL_BASE_URL      = https://<gateway>          ← no /v1; the SDK appends it
KIMI_MODEL_PROVIDER_TYPE = anthropic
KIMI_CODE_CUSTOM_HEADERS = x-edgee-api-key: …\nx-edgee-session-id: …\nx-edgee-repo: …
```

Kimi Code is the strictest of the CLI agents about credentials, and deliberately so: provider
`api_key` and `base_url` are read **only** from `config.toml`, and
[the docs state plainly](https://moonshotai.github.io/kimi-code/en/configuration/env-vars.html) that
`export KIMI_API_KEY=…` does nothing. The vendor then carves out one exception — the `KIMI_MODEL_*`
family, "an explicit channel that *does* read credentials from the shell". Setting
`KIMI_MODEL_NAME` makes the CLI synthesize a provider and a model alias **in memory**, outranking
`default_model` and evaporating when the process exits.

That makes this the cleanest integration in the catalogue after Claude Code: nothing is written to
the user's files at all, so there is no temp config to merge (OpenCode, Crush), no additive block to
maintain (`pi`), and no patch-and-revert window (`codex-desktop`). A bare `kimi` run afterwards is
byte-for-byte unaffected.

`KIMI_CODE_CUSTOM_HEADERS` carries the gateway routing headers, one `Name: Value` per line — the
same shape as `ANTHROPIC_CUSTOM_HEADERS`. It was added in Kimi Code 0.20.2 and **is not in the
vendor's environment-variables reference**; it appears only in that release's notes ("A new
`KIMI_CODE_CUSTOM_HEADERS` environment variable lets you customize headers on outbound LLM
requests"). Its behaviour was therefore confirmed on the wire against a loopback server rather than
taken from documentation. That is a weaker documentation guarantee than the other Transport A
targets have, and it is the one thing to re-check when Kimi ships a major version.

Like OpenCode and Crush — and unlike Claude Code and Codex — this path does not redirect an agent
the user already authenticated. The session runs entirely on the Edgee-supplied model, billed
through Edgee or BYOK credentials; the user's own Kimi login is not involved.

### Kilo Code (`edgee launch kilo`)

Implementation: [`src/commands/launch/kilo.rs`](../src/commands/launch/kilo.rs)

```
KILO_CONFIG_CONTENT = {"$schema":"https://app.kilo.ai/config.json",
                       "provider":{"edgee":{"npm":"@ai-sdk/openai-compatible",
                                            "name":"Edgee",
                                            "options":{"baseURL":"https://<gateway>/v1",
                                                       "apiKey":"…",
                                                       "headers":{"x-edgee-api-key":"…",
                                                                  "x-edgee-session-id":"…"}},
                                            "models":{…}}}}
```

That is the whole injection: one environment variable, carrying one `provider.edgee` key.

[`KILO_CONFIG_CONTENT`](https://kilocode.ai/docs/code-with-ai/platforms/cli#environment-variables) is
documented on Kilo's CLI reference page, which describes it — alongside `KILO_CONFIG` and the global
config — as *trusted config*, in contrast to a project-level `kilo.json` committed to a repository.
The [config reference](https://kilocode.ai/docs/code-with-ai/platforms/cli#config-reference)
documents the `$schema`, the `provider` block, and per-provider `options` including `baseURL` and
`apiKey`; the machine-readable schema at `https://app.kilo.ai/config.json` covers the `models` map
with `limit.context` / `limit.output` and `cost`. The one detail taken from the reference embedded in
the binary rather than the public page is the **exact position** of `KILO_CONFIG_CONTENT` in the
precedence chain (above project config, below MDM-managed config) — worth re-checking on a major
version, though the integration only depends on it ranking above the user's own files.

Kilo's CLI is an OpenCode fork, so this could have been `opencode.rs` with the variable renamed —
merge the user's config in `$TMPDIR`, point `KILO_CONFIG` at it. `KILO_CONFIG_CONTENT` is better on
two counts. The Edgee key **never touches disk**, where the OpenCode and Crush temp configs embed it
and rely on cleanup that a crash can skip. And because Kilo deep-merges this payload over the user's
own configuration, Edgee never has to read, parse, or re-emit their files — it contributes one
provider and nothing else.

`KILO_CONFIG_DIR` looks like the natural companion for delivering skills and agents, and is not:
Kilo's embedded documentation calls it "appended to the search list", but the binary resolves
`config: KILO_CONFIG_DIR ?? <default>`, **replacing** the user's global config root and hiding their
own commands, agents and skills. Edgee does not use it.

Edgee fills the `models` map from the gateway's `/v1/models` listing and the per-model `cost` rates
from the Edgee catalog, so Kilo's own cost display stays accurate. The base URL keeps its `/v1`
because Kilo speaks OpenAI Chat Completions (`POST /v1/chat/completions`) and does not append the
version segment itself.

Like OpenCode and Crush — and unlike Claude Code and Codex — this path **runs entirely on
Edgee-supplied credentials**. Edgee appears as an additional provider named "Edgee" that the user
selects, billed through their Edgee or BYOK credentials. It does not redirect an agent the user
already authenticated, and no subscription is involved: Kilo's own `kilo auth` login is left
untouched and unused.

### Pi (`edgee launch pi`)

Implementation: [`src/commands/launch/pi.rs`](../src/commands/launch/pi.rs), whose
module docs carry the full rationale.

Pi gets no provider config from Edgee. The first-party [`pi-edgee`](https://www.npmjs.com/package/pi-edgee)
extension registers the `edgee` provider, discovers models, draws the footer and syncs session
metadata, and the launch loads it with Pi's documented `-e npm:pi-edgee@<pinned>` flag. Pi treats
that as a temporary source: it caches the package under its own `tmp/extensions` directory and
never writes `settings.json`, so a plain `pi` run is unaffected and no install needs confirming.

The identity the CLI selected travels in one child-only variable, `EDGEE_PI_CONTEXT` (versioned
JSON: gateway key, console token, organization, endpoints, session id, debug-log headers). The
extension reads it once, removes it from its own environment, and keeps it in memory. It is never
placed in argv, `settings.json` or `auth.json`, and it wins over a different `/login edgee` account
stored in Pi for the whole run. A context the extension cannot read disables the Edgee models
instead of falling back to the stored login. `EDGEE_API_KEY` and `EDGEE_SESSION_ID` are still
exported so a `pi-edgee` installed before this contract keeps working.

Two things are checked before launch:

- **An existing install.** If `pi-edgee` is already in the user's agent dir (a `packages` entry in
  `settings.json`, or `extensions/`), or the user passed it with `-e`, no second copy is injected,
  because Pi dedupes by path only and would register `edgee` twice. An install whose `package.json`
  lacks `edgee.cliContract` produces a warning. `-ne` ignores installs, so the extension is
  injected anyway. A project-level `.pi/settings.json` is not read, since Pi only loads it for
  trusted projects.
- **Old provider blocks.** Earlier releases wrote `edgee` and `edgee-anthropic` into `models.json`,
  and Pi layers that file over extension providers. Blocks that still match the generated shape
  (`$EDGEE_API_KEY` and `$EDGEE_SESSION_ID` references) are removed after a one-time
  `models.json.edgee-bak`. Customised blocks, comment-bearing or unparseable files are left alone
  with a warning.

`EDGEE_PI_EXTENSION` replaces the pinned spec with a local checkout or another npm spec.

---

## Transport B: config-file patch (`omp`, `cursor`, `codex-desktop`)

These targets write into configuration storage the user owns, with target-specific lifecycles.

### Oh My Pi (`edgee launch omp`)

Implementation: [`src/commands/launch/omp.rs`](../src/commands/launch/omp.rs), whose module docs
carry the full rationale. `pi` used to share this path and now loads an extension instead.

OMP uses Pi's custom-provider schema. Edgee writes the same additive provider blocks to
`~/.omp/agent/models.yml`, launches `omp` with credential references supplied through environment
variables, and reuses the `pi` coding-agent key. Existing OMP providers and credentials remain
untouched.

### Cursor (`edgee launch cursor`)

Cursor's documented BYOK settings support an OpenAI-compatible base URL, API key, and custom
models. Edgee writes these fields into Cursor's VS Code-style `state.vscdb`:

- `openAIBaseUrl` and `useOpenAIKey` in the `applicationUser` JSON blob;
- gateway model IDs in `aiSettings.userAddedModels` and `modelOverrideEnabled`;
- the Edgee key in `cursorAuth/openAIKey`, which Cursor imports into Electron safe storage on
  startup.

Cursor must be fully stopped during writes; otherwise its in-memory state can overwrite the
database. Before the first provider write, Edgee snapshots the original application blob and both
legacy and encrypted key rows. `edgee relay cursor` restores that snapshot before starting the
existing Plan relay.

### Codex Desktop (`edgee launch codex-desktop`)

Implementation: [`src/commands/launch/codex_desktop.rs`](../src/commands/launch/codex_desktop.rs).
Full rationale in
[`src/commands/launch/README.md`](../src/commands/launch/README.md#codex-desktop--config-patch-not-relay).

The ChatGPT desktop app runs a bundled `codex app-server` that reads `$CODEX_HOME/config.toml` and
honours the same `model_providers` keys as the CLI. Three cleaner approaches were tried first and
each is closed off:

- `-c` injection is impossible, because the app supplies its own argv.
- `--profile` is argv-only, with no env-var equivalent.
- A private `CODEX_HOME` is unsafe, because the ChatGPT OAuth refresh token is single-use and
  rotating, so two copies of `auth.json` invalidate each other.

That leaves the config file, and the lifecycle is: **patch → spawn detached → wait ~10 s → revert →
exit.** The app parses the config once at startup and caches it, so the patch only has to survive
the handoff. Four specifics matter:

- The inserted block is bracketed by marker comments and removed surgically from the file *as it
  then stands*, so concurrent writes by codex itself (trust levels, plugin state) survive the revert.
- A backup is taken, and recovered on the next run if a crash strands the patch.
- `auth.json` is **never** read or modified.
- Worst case, if the grace period is ever too short, the app reads the reverted config and talks to
  OpenAI directly. No metering, nothing broken, but also no warning.

The config keys themselves are documented. Writing them into another application's config file is
our own pattern, and it is the most invasive thing Edgee does short of the relay. It is time-boxed
to seconds and fully reverted.

---

## Transport C: local relay

Implementation: [`src/commands/relay/mod.rs`](../src/commands/relay/mod.rs) and
[`src/commands/relay/handler.rs`](../src/commands/relay/handler.rs)

Used for GUI targets that need their existing subscription traffic preserved: `copilot-vscode`,
`claude-desktop`, Cursor when explicitly started with `edgee relay cursor`, and Antigravity on its
Google plan (`edgee relay agy`, `edgee relay agy-desktop`). The corresponding `launch` commands
instead seed the model picker from Edgee and authenticate with the Edgee key. `edgee relay`
is itself a hidden subcommand, because transport
is an implementation detail rather than public UX.

**This is the part of the product that deserves the most scrutiny.** It is a compatibility bridge,
not the core mechanism. We use it where preserving a paid app subscription matters. Each relayed
surface can also be pointed at a gateway through documented vendor settings; Cursor's public launch
target now does so automatically. For remaining migration paths, see
[If the relay breaks](#if-the-relay-breaks-fall-back-to-transport-a).

### What it is

A `hudsucker`-based HTTP proxy bound to **127.0.0.1** on an OS-assigned available port. It is
started by the launch command and runs in the foreground for that command's lifetime. For the GUI
editors it keeps serving after the editor window is handed off, until the user presses Ctrl-C. It is
never installed, never registered as a service, and never survives the terminal.

Every relay reserves its listener before starting the client. Proxy-only mode also
chooses an available port and prints its address; use `edgee relay <target> --no-launch
--port <port>` for clients that need a stable address. Explicit `--port` values override
automatic selection.

The child app is pointed at it using conventional, documented plumbing:

| Mechanism | Documented at |
| --- | --- |
| `HTTPS_PROXY` / `HTTP_PROXY` / `NO_PROXY` env vars | De-facto standard, honoured by Node, curl and Electron |
| `--proxy-server=<uri>` (Cursor, Claude Desktop) | Chromium switch, surfaced by [VS Code](https://code.visualstudio.com/docs/setup/network) and [Electron](https://www.electronjs.org/docs/latest/api/command-line-switches) |
| `NODE_EXTRA_CA_CERTS` | [Node.js CLI docs](https://nodejs.org/api/cli.html#node_extra_ca_certsfile), the supported way to add a CA to a Node process |
| `CODEX_CA_CERTIFICATE` | Codex's own CA override |
| `SSL_CERT_DIR` (agy, Linux) | Go's `crypto/x509`: every file in the listed directories joins the system roots |
| `cursor.general.disableHttp2: true` | Cursor's HTTP/1.1 compatibility mode, merged into the user's `settings.json`. The relay can only MITM HTTP/1.1 |

`NO_PROXY` always includes loopback, so local MCP servers and other localhost services bypass the
relay entirely.

### What it decrypts, and what it does not

TLS termination is decided **per host, at CONNECT time**, before any bytes are decrypted
(`should_intercept` in `handler.rs`). Only these hosts are ever decrypted:

```
api.anthropic.com    api.openai.com    chatgpt.com    cursor.sh
```

`githubcopilot.com` is decrypted **only under the Copilot-in-VS-Code relay**, and
`cloudcode-pa.googleapis.com` / `daily-cloudcode-pa.googleapis.com` **only under the Antigravity relays** (`agy`, `agy-desktop`).
`api.github.com` and Google OAuth remain **blind-tunnelled** so clients validate the real certificate
during authentication. Every other host is **blind-tunnelled**: the bytes pass through opaquely and the app
validates the real certificate. That covers telemetry, updates, auth, extension marketplaces and the
user's own MCP servers. This is a deliberate, tested boundary, not a best effort.

Within the decrypted hosts, only inference paths are rerouted (`/v1/messages`, `/v1/responses`,
`/v1/chat/completions`, and the Cursor and Codex equivalents). Everything else on the same host is
forwarded untouched.

### The certificate question

The relay generates local CAs, stored `0600` in the user's Edgee config directory. For Cursor, the
CA is handed to the child process alone through `NODE_EXTRA_CA_CERTS`; nothing is installed in the
system trust store. Copilot CLI, the Copilot desktop app, Copilot-in-VS-Code, and Claude Desktop use
dedicated, name-constrained CAs that are explicitly installed in the macOS **System** keychain
because their native or Electron network stacks do not trust `NODE_EXTRA_CA_CERTS` for all requests.

Claude Desktop and the three Copilot surfaces are the exceptions: they touch the OS trust store. Claude
Desktop's Chromium net stack consults only the macOS **System** keychain, so
`edgee launch claude-desktop` asks for `sudo` **once** to trust a CA. The Copilot relays use
the same explicit trust lifecycle because the CLI's native model client, the desktop app's bundled
CLI, and VS Code's Electron network stack also check the macOS system keychain. Four mitigations,
all in code:

- It is a **separate, dedicated CA** (`Edgee Claude Desktop CA`), never the shared relay CA.
- It carries an **X.509 name constraint permitting only `anthropic.com`** (RFC 5280), with all IPv4
  and IPv6 address space excluded. Chromium enforces name constraints on locally-trusted roots, so
  even a leaked key could not vouch for any other domain.
- Trust is matched by SHA-1 fingerprint, so a regenerated CA reads as untrusted and gets refreshed
  rather than silently shadowed, and stale duplicates are purged.
- `edgee relay claude-desktop --untrust` removes it, and fails loudly rather than silently if
  removal is denied.
- The Copilot relay uses a separate `Edgee Copilot CA`, constrained to the known inference domains,
  and `edgee relay copilot-cli --untrust` removes it.
- `edgee relay agy` uses a separate `Edgee Antigravity CA`, constrained to the two Code Assist
  hosts. It is trusted in the macOS System keychain because Go uses the platform verifier there, and
  `edgee relay agy --untrust` removes it. On Linux it reaches agy alone through `SSL_CERT_DIR`.

These are nonetheless persistent system trust roots installed by a third-party tool. They are
scoped, reversible and documented in the README, but expect them to be the single most scrutinised
item in any security review, and never describe the product as if they did not exist.

### If the relay breaks: fall back to Transport A

The relay is a convenience layer, not a dependency. Relayed GUI surfaces expose a documented,
vendor-supported way to point them at a custom gateway. Cursor already uses that path for
`edgee launch cursor`; its relay remains available explicitly to preserve Cursor Plan billing.

| Surface | Documented Transport A path | What it costs |
| --- | --- | --- |
| `claude-desktop` | **Anthropic's own third-party inference configuration**: Developer → Configure Third-Party Inference, or [distributed by an administrator through managed settings](https://code.claude.com/docs/en/llm-gateway-connect#configure-each-surface) | Enabling Developer Mode on each device, or an admin rollout. The app then runs local sessions only: no SSH or Anthropic-hosted cloud environments, and no Remote Control |
| `copilot-vscode` | **Custom Endpoint provider** in `chatLanguageModels.json` (`url`, `apiKey`, `apiType`, `requestHeaders`), [documented for "self-hosted models, enterprise gateways"](https://code.visualstudio.com/docs/copilot/customization/language-models) | This is BYOK, so it *replaces* the Copilot subscription rather than preserving it. Copilot Business/Enterprise admins also control whether the policy is allowed at all |
| `cursor` | **Settings → Models → OpenAI API Key + Override OpenAI Base URL** ([Bring your own API key](https://cursor.com/help/models-and-usage/api-keys)) | Chat models only, as tab completion stays on Cursor's own models. The override also disables Cursor's built-in Pro models, Cursor's Zero Data Retention policy no longer applies, and there is no per-model base URL |

Two things about that table are worth saying out loud.

First, the Claude Desktop fallback is the strongest of the three. Anthropic documents it as a
first-class gateway surface, and an admin-distributed configuration needs nothing from the developer
at all. For an enterprise rollout it is arguably *better* than the relay.

Second, the Copilot and Cursor gateway paths change the commercial shape of the integration,
because both are BYOK paths that consume API credits instead of the seat the customer already pays
for. Cursor users can explicitly choose its relay when preserving Plan billing matters.

So relay failure means **degraded onboarding, not a dead surface**.

---

## Delivering org plugins

A second axis, orthogonal to the three transports. A transport decides where the agent's **LLM
traffic** goes; plugin delivery decides whether Edgee can put an org's **skills, subagents, hooks
and MCP servers** in front of that agent. A target can score well on one and badly on the other —
Kimi Code is the cleanest Transport A integration in the catalogue and still cannot take a full
plugin bundle.

Implementation: `src/commands/util/plugins/`, with the per-agent matrix in `delivery.rs`.

**The rule the design turns on.** Edgee materializes components into a directory **it owns** and
points the agent at it. It never writes into a user-owned config file, and never into a git working
tree. A component kind that cannot be redirected for a given agent is reported as *undelivered*
rather than worked around — no silent half-delivery. That rule is what makes most of the gaps below
gaps rather than bugs.

| Target | Skills | Subagents | Hooks | MCP | How it lands |
| --- | :-: | :-: | :-: | :-: | --- |
| `claude` | ✅ | ✅ | ✅ | ✅ | `claude --plugin-dir` — session-only, all four kinds at once, nothing written to `~/.claude` |
| `codebuddy` | ✅ | ✅ | ✅ | ✅ | `CODEBUDDY_PLUGIN_DIRS` — the same bundle byte for byte, down to the `${CLAUDE_PLUGIN_ROOT}` aliases |
| `opencode` | ✅ | ✅ | ❌ | ✅ | config fragments on the redirected document; no `hooks` key exists — its extension point is JS plugins |
| `codex` | ✅¹ | ❌ | ⏳ | ✅ | skills via a `CODEX_HOME` symlink mirror; MCP via `-c mcp_servers`; no user-defined subagents exist |
| `crush` | ✅ | ✅ | ⏳ | ✅ | config fragments on the redirected document |
| `kimi` | ⏳ | ❌ | ❌ | ❌ | not yet wired — see below |
| `pi` | ✅ | ❌ | ❌ | ❌ | repeatable `--skill`; other kinds require extension code or have no configuration surface. The `pi-edgee` extension Edgee loads is first-party and not part of the org plugin matrix |
| `omp` | ✅ | ✅ | ✅ | ✅ | Claude-compatible bundle via repeatable `--plugin-dir` |
| `copilot-cli` | ✅ | ✅ | ✅ | ✅ | the Claude bundle via repeatable `--plugin-dir`, injected by the relay; subagents surface as `<plugin>:<name>` |
| `cursor`, `copilot-vscode`, `claude-desktop` | ❌ | ❌ | ❌ | ❌ | GUI targets with no supported session-scoped plugin injection path |
| `codex-desktop` | ❌ | ❌ | ❌ | ❌ | launched, but reads the real Codex config root that Edgee patches only for the handoff and reverts; it cannot use the symlink mirror because `auth.json` holds a single-use rotating token |

¹ Unix only. The mirror is symlinks, Windows needs elevated privileges for those, and copying a
config root would duplicate the user's credentials — not a trade worth making.

⏳ marks a mechanism that is plausible but unverified. Those stay undelivered on purpose: injecting
config an agent silently ignores is worse than reporting that nothing was delivered.

### What decides the answer

Two questions, in order:

1. **Does the target expose a supported session-scoped plugin injection path?** If not, there is no
   safe launch-time destination and the whole row is `❌`.
2. **Is there a documented way to point the agent at a directory, without editing a file the user
   owns?** A flag or env var means delivery. Discovery driven only by the user's config file or data
   root means no delivery — the rule above forbids writing there.

That second question is why Claude Code and CodeBuddy get everything and most others get a subset:
`--plugin-dir` is a *session-scoped, additive* pointer at an arbitrary directory, and few agents
ship an equivalent.

### Kimi Code: skills yes, bundle no

Kimi has a real plugin format — a manifest at `kimi.plugin.json` or `.kimi-plugin/plugin.json`, with
`${KIMI_PLUGIN_ROOT}` substitution inside it, and a dedicated "Plugin Instructions" block in the
system prompt. It is a close analogue of Claude Code's `.claude-plugin/plugin.json` and
`${CLAUDE_PLUGIN_ROOT}`. What it lacks is the pointer: plugins are installed from a **marketplace**
catalog into the user's data root, and there is no `--plugin-dir` equivalent to load one from an
arbitrary directory for a single session. Under the rule above, that makes the bundle undeliverable
today.

Skills are a different story. `kimi --skills-dir <dir>` is repeatable and takes an arbitrary
directory — exactly the shape delivery needs. One caveat decides how it must be used:

> `--skills-dir <dir>` — Load skills from this directory **instead of** auto-discovered user and
> project directories.

It **replaces** discovery rather than adding to it, unlike Claude Code's additive `--plugin-dir`. So
delivering Edgee skills naively would hide every skill the user already has. Because the flag is
repeatable, the fix is to pass the user's own discovered directories alongside the Edgee tree — but
that means the CLI has to know Kimi's discovery rules, which is a materially larger job than
appending one flag, and it is why this row is `⏳` rather than `✅`.

Subagents have a near-miss: `--agent-file <path>` is repeatable and loads an agent definition from a
Markdown file, but it *selects* that agent for the session and cannot be combined with
`--session` / `--continue`. That is a way to start one agent, not a way to register a set. Hooks and
MCP servers have no CLI surface at all — both are `config.toml`, which Edgee will not write.

---

## FAQ

### 1. How does interception work, exactly?

- **CLI agents:** by setting the environment variables and config keys the vendor publishes for
  pointing their agent at a gateway.
- **The ChatGPT desktop app:** by a patch of its own config file, reverted about ten seconds later.
- **Relayed GUI apps:** by a local loopback proxy that decrypts known inference hosts and
  blind-tunnels everything else. Cursor's default launch uses its BYOK configuration instead.

None of the three involves binary patching, code injection, credential extraction, an endpoint
agent, or a daemon.

### 2. Is it consistent with the providers' terms?

The *technical* mechanisms for Transport A are the vendors' own documented extension points, and
Anthropic explicitly documents subscription traffic routed through a third-party gateway, including
what such a gateway must forward. That is a strong position, and it is verifiable from public docs.

Before the clauses themselves, one thing to settle: **which contract applies depends on how the
developer pays for the model**, and both cases occur in a real Edgee deployment.

| What the developer is on | Governing contract |
| --- | --- |
| A ChatGPT subscription (Plus, Pro) | OpenAI [Terms of Use](https://openai.com/policies/row-terms-of-use/) |
| A claude.ai subscription | Anthropic [Consumer Terms](https://www.anthropic.com/legal/consumer-terms) |
| OpenAI API credits, or their own OpenAI key under BYOK | OpenAI [Services Agreement](https://openai.com/policies/services-agreement/) |

This matters because the clauses do not carry across. OpenAI's prohibition on transferring API keys,
for instance, lives in the Services Agreement, which states that it "does not apply to OpenAI
services used by consumers or individuals". It therefore says nothing about a developer on a ChatGPT
subscription. Reading a business-tier clause onto a consumer plan, or the reverse, is the easiest
way to reach a wrong conclusion here, so the *Where* column below names the document behind each
clause.

With that settled, here are the restrictions that could plausibly be raised, and where Edgee sits
against each.

| Clause | Where | Our position |
| --- | --- | --- |
| "You may not share your Account login information, Anthropic API key, or Account credentials with anyone else" / "You may not share your account credentials or make your account available to anyone else" | Anthropic §2; OpenAI ToU, *Registration* | No credential is shared. One user authenticates with their own credential, on their own machine, for their own use. It transits the gateway inside the request their own client initiates, and Edgee neither extracts, stores nor replays it. Anthropic's [gateway protocol](https://code.claude.com/docs/en/llm-gateway-protocol) specifies what a gateway must do with exactly this traffic: a vendor that writes that spec is not treating transit as making an account available to someone else |
| "Modify, copy, lease, sell or distribute any of our Services"; no reselling the Services; "buy, sell, or transfer API keys from, to, or with a third party" | OpenAI ToU, *What you cannot do*; Anthropic §3; OpenAI Services Agreement §3.3(g) | Edgee sells no model access. Customers arrive with their own subscription or their own provider keys, and what they pay Edgee for is the gateway itself: routing, metering and governance. No provider credential is minted, brokered or transferred, on either the consumer or the API path |
| "circumvent any rate limits or restrictions or bypass any protective measures or safety mitigations"; "violate or circumvent Usage Limits or otherwise configure the Services to avoid Usage Limits" | OpenAI ToU + Services Agreement §3.3(h)–(i); Anthropic §3–§4 | Nothing is circumvented. Because the user's own credential stays active, the provider enforces their quota exactly as before. Budget rerouting means the request is not sent to that provider at all — declining to consume a service is not evading its limits. Note that both texts frame this prohibition as a species of interfering with or disrupting the Services |
| "Automatically or programmatically extract data or Output" | OpenAI ToU, *What you cannot do* | Metering counts tokens; it does not retain Output. Debug logs are opt-in and encrypted to a public key that the CLI derives from the user's own passphrase and then discards the private half of ([`src/crypto.rs`](../src/crypto.rs)). The passphrase never reaches Edgee, so the ciphertext is undecryptable by us. No Output corpus is accumulated, and none is used for training — which is the clause this one sits next to |
| "access the Services through automated or non-human means" outside an API key or where explicitly allowed | Anthropic §3(7) | The client is Claude Code, Anthropic's own product, explicitly supported on subscription plans. Edgee originates no traffic; it forwards what the user's agent sends |
| No reverse engineering, decompiling, or discovering underlying components | Anthropic §3(3); OpenAI ToU + Services Agreement §3.3(d) | Transports A and B use published configuration surfaces only. Transport C reads a proprietary wire protocol as it crosses a proxy running on the user's own machine, which is observation of one's own traffic rather than decompilation or model extraction. It remains the mechanism least anchored in a documented contract |

**Our view.** These terms govern *who* uses an account and *whether limits are evaded*, not which
network path a request takes. Edgee changes only the path: one user, one credential, one quota, one
bill, on infrastructure their employer chose. That is what every enterprise egress proxy already
does. If credential transit through infrastructure were itself the violation, TLS-inspecting
corporate proxies would be too.

One design constraint keeps that argument true, and it is worth stating because it is what a review
will probe: **Edgee never multiplexes several users onto one subscription, and never rotates
credentials to defeat a per-account cap.** That is the line, and the architecture does not permit
crossing it, because provider keys are issued per user and per agent.

On routing specifically, Anthropic states that it "doesn't support routing Claude Code to non-Claude
models through any gateway". That is a support-scope statement in developer documentation, not a
prohibition in the terms: it means Anthropic will not help debug it, not that it is disallowed. The
substantive obligations above are unaffected by which model ultimately serves a request.

Residual risk, stated plainly. Terms can change, and neither provider has a clause that addresses
proxies by name, which cuts both ways. The clause with the most textual friction is OpenAI's ban on
programmatically extracting Output, because a metering gateway necessarily sees the stream; the
answer there is architectural rather than interpretive, which is why the end-to-end encryption of
debug logs matters. The broader mitigation is structural: BYOK and API-credit routing are untouched
by any change to consumer-plan terms, so no single set of terms governs the business.

### 3. Can a vendor update break the product?

Yes, at very different severities per transport. See
[Fragility](#fragility-what-a-vendor-update-can-break) below.

### 4. Does it need a local proxy, a certificate, a wrapper, or an endpoint agent?

- **Wrapper:** yes — `edgee launch <agent>`, or a PATH shim installed by `edgee alias`.
- **Local proxy:** for `copilot-vscode`, `claude-desktop`, and explicit `edgee relay cursor` Plan
  launches. Loopback only, foreground, and it dies with the command.
- **Certificate:** only for those relayed paths. Process-scoped where supported; for Claude Desktop, one
  persistent, name-constrained, removable system root on macOS.
- **Endpoint agent, daemon or kernel module:** **never**.

### 5. Can providers block Edgee, technically or contractually?

Technically, the answer differs per transport:

- **Transport A** would require removing gateway support from their own product — a feature their
  enterprise customers depend on, and one Anthropic documents as an org rollout path. Removing it is
  possible but costly for them, and it would hit every gateway product at once rather than Edgee
  specifically.
- **Whatever the transport**, fine-grained blocking is possible in principle: client attestation,
  refusing subscription credentials on requests with a non-Anthropic TLS peer, or terms enforcement
  against known gateway IPs. Nothing in the clients does this today, and Anthropic's documented
  `401`-on-stripped-OAuth behaviour implies they expect and accommodate this traffic. But that is a
  product decision on their side, not a technical impossibility on ours.
- **Transport B** is the cheapest to block, because it is one vendor, one surface, and the lever sits
  entirely inside their own application. The ChatGPT desktop app could ignore `model_providers` when
  it spawns its bundled `app-server`, pin it to the first-party provider, or move the setting out of
  `config.toml`. None of those would touch the `codex` CLI, so OpenAI could close this surface at no
  cost to the CLI users who depend on custom providers. It could also break by accident: a config
  schema change, or a cold start slower than the ~10 s grace window, degrades it silently. There is
  no second configuration path on this surface, so the only fallback is the `codex` CLI — a
  different product for the user, even though it reaches the same models.
- **Transport C** could be broken cheaply, and possibly unintentionally, by certificate pinning, an
  HTTP/2-only transport, or a protocol change. Relayed surfaces have documented vendor-supported
  gateway configuration to fall back on, so a break
  costs onboarding simplicity rather than the surface itself. See
  [If the relay breaks](#if-the-relay-breaks-fall-back-to-transport-a).

Contractually, a provider can change subscription terms at any time. BYOK and API-credit routing
work identically and are unaffected, so the business does not depend on any single credential mode.

### 6. Are there official partnerships or integrations?

**No.** There is no partnership, endorsement, certification or private API with Anthropic, OpenAI,
GitHub, Cursor, or any other vendor named in this document.

Where available, the CLI uses the vendor’s documented settings to connect to Edgee Gateway.
For example, Anthropic documents how to configure Claude Code with an LLM gateway.

---

## Fragility: what a vendor update can break

| Transport | Blast radius | Failure mode | Recovery |
| --- | --- | --- | --- |
| **A — CLI env/config** | Low | A renamed env var or config key breaks one target, and requests fall back to the vendor's own endpoint | One-line change, shipped in a CLI release |
| **B — config patch** | Medium | A config schema or storage change breaks one patched target | Update that target's writer; Cursor Plan mode remains available through its relay |
| **C — relay** | **High** | Certificate pinning, an HTTP/2-only transport, or a protocol change breaks the relay outright, with no relay-side workaround | [Migrate the surface to Transport A](#if-the-relay-breaks-fall-back-to-transport-a) |

Fragility is therefore highest exactly where usage is lowest, which is the right way round.

Three structural mitigations are already in the codebase. Every target degrades to the vendor's own
endpoint rather than failing closed. The launch catalogue is deliberately wide, so no single vendor
decision removes the product. And `src/commands/launch/README.md` treats target names as long-lived
public API, so integrations can be swapped underneath without breaking user aliases.

### GitHub Copilot app (`edgee launch copilot-desktop`)

[Launch module](../src/commands/launch/copilot_desktop.rs). macOS local sessions only.
The app binary is launched directly with (`<port>` is the relay's assigned port):

```text
HTTPS_PROXY=http://127.0.0.1:<port>
HTTP_PROXY=http://127.0.0.1:<port>
https_proxy=http://127.0.0.1:<port>
http_proxy=http://127.0.0.1:<port>
NO_PROXY=localhost,127.0.0.1,::1 (plus existing exclusions)
no_proxy=<same exclusions>
NODE_EXTRA_CA_CERTS=~/.local/share/edgee/ca/edgee-copilot-ca.pem
```

This redirects an agent the user already authenticated with GitHub Copilot. It preserves
subscription credentials and shares the `copilot` key with the CLI and VS Code.
The bundled runtime inherits the proxy and CA, and the same dedicated CA is trusted once in the
macOS system keychain for its native model client.
App exit stops the relay, and Ctrl-C closes the app before stopping the relay.

[GitHub app](https://github.com/features/ai/github-app) documents subscription and BYOK
options. The app's inheritance of proxy variables is an observed behavior, not a published
app configuration contract: verified with 1.1.20 / bundled CLI 1.0.84-5 on 2026-09-14,
including native `/responses`, a successful `bash` tool call and follow-up model response.
[Node documents NODE_EXTRA_CA_CERTS](https://nodejs.org/api/cli.html#node_extra_ca_certsfile).
The shipped app ignores `COPILOT_CLI_PATH`; BYOK would replace subscription billing.

| Target | Skills | Subagents | Hooks | MCP servers |
| --- | --- | --- | --- | --- |
| `copilot-desktop` | Unsupported: delivery unverified | Unsupported: delivery unverified | Unsupported: delivery unverified | Unsupported: delivery unverified |

Remote/cloud sessions and Windows/Linux desktop launching remain outside this integration.

### GitHub Copilot in Xcode (`edgee launch copilot-xcode`)

[Launch module](../src/commands/launch/copilot_xcode.rs). macOS, Xcode 27.3 beta or later.
The Xcode executable is launched directly with (`<port>` is the relay's assigned port):

```text
HTTPS_PROXY=http://127.0.0.1:<port>
HTTP_PROXY=http://127.0.0.1:<port>
https_proxy=http://127.0.0.1:<port>
http_proxy=http://127.0.0.1:<port>
NO_PROXY=localhost,127.0.0.1,::1 (plus existing exclusions)
no_proxy=<same exclusions>
NODE_EXTRA_CA_CERTS=~/.local/share/edgee/ca/edgee-copilot-ca.pem
COPILOT_CLI_DISABLE_WEBSOCKET_RESPONSES=true
```

This redirects an agent the user already authenticated with GitHub Copilot: Xcode spawns
Copilot CLI (`copilot --acp`) as a child, which inherits this environment and keeps the
user's subscription. Env injection (`COPILOT_PROVIDER_*`) is not used because it is BYOK and
replaces the subscription, and Xcode chooses the child's flags itself. Same dedicated CA and
lifecycle as `copilot-desktop`.

[GitHub's announcement](https://github.blog/changelog/2026-11-04-github-copilot-is-now-available-in-xcodes-coding-assistant/)
documents setup only (Xcode > Settings > Intelligence); proxy inheritance is observed
behavior, not a published contract — verified on 2026-11-12 with Xcode 27.3 beta (27C5020n)
and bundled Copilot CLI 1.0.100, with a chat turn and an `XcodeRead` tool round trip rerouted
to the gateway. Re-check on each
Xcode release. [GitHub documents proxy variables for Copilot](https://docs.github.com/en/copilot/concepts/network-settings).

| Target | Skills | Subagents | Hooks | MCP servers |
| --- | --- | --- | --- | --- |
| `copilot-xcode` | Unsupported: Xcode owns Copilot's arguments and config root | Unsupported: same | Unsupported: same | Unsupported: same |
