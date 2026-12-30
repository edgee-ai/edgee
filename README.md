# Edgee CLI

**Reflex Models for AI agents.**

[Reflex Code](https://huggingface.co/edgee/reflex-code) is a 0.6B open-weight reflex model for coding agents.
It predicts task type, complexity, [data sensitivity](#data-sensitivity) and developer feedback.
It helps you decide what model to use, and when to route a request to a private model.

Run the playground locally to test your routing policy.
The CLI also launches Claude Code, Codex, Cursor and [other agents](#supported-agents) through [Edgee Gateway](#edgee-gateway).

**[Try the playground](https://huggingface.co/spaces/edgee/reflex-code)** · [Install](#install) · [CLI reference](docs/cli.md)

## Quickstart

With the [CLI installed](#install) on macOS or Linux, open the local playground.

```sh
edgee reflex playground
```

The first run downloads the interface and, if needed, the model (about 1.21 GB).
Your messages stay on your machine. No account, API key, Python or gateway required.
Press Ctrl+C to stop the server.

On Windows, [run the Python playground locally](https://huggingface.co/edgee/reflex-code#run-locally)
or use the [hosted playground](https://huggingface.co/spaces/edgee/reflex-code).
Use synthetic data on Hugging Face because the Space receives your input.

### Classify a message over HTTP

Run `edgee reflex serve` to keep Reflex Code loaded locally. From another terminal, try a request.

```sh
curl -sS http://127.0.0.1:8080/classify \
  -H 'Content-Type: application/json' \
  -d '{"text":"Add a regression test for duplicate payments."}'
```

See the [HTTP API reference](docs/cli.md#serve-reflex-code-over-http) for context, signal selection
and device options.

## How Reflex Code reads a session

**Reflex predicts the signals. You control the policy.** Reflex never calls a coding model or generates a reply.

### When a fix fails

> **Developer** · Fix the double charge when I retry checkout after a timeout.
>
> **Agent** · I added an idempotency key to the payment handler. The tests pass.

Reflex reads the developer’s next message before the agent responds.

| Developer reply | Task · Complexity · Feedback |
| --- | --- |
| “That fixed it. Can you add a regression test?” | `testing` · `medium` · **`refinement`** |
| “I retried checkout after a timeout and still got charged twice.” | `debugging` · `medium` · **`correction`** |

A router that uses only the complexity tier would treat these requests alike.
With feedback, you can reserve a stronger model for the failed fix.

**Try it.** Choose **Detect when an agent fails to fix a bug** in the playground.
Open **Policy**, turn off **Escalate on corrections** and select **Apply policy**.
The recommendation changes while the predictions stay fixed. The playground
simulates the agent’s replies and routing. It never calls a coding model.

### Data Sensitivity

**Would you send a payroll test and an employee payroll file to the same endpoint?**
Reflex rates both tasks `medium` in complexity. It labels the test with dummy salaries
`standard` and the file with salaries by name `restricted`. The playground’s **Enterprise**
policy recommends a private endpoint for the second request.

**Try it.** Choose **Route sensitive data to a private model** in the playground. Compare
**Payroll · Staff records** with **Payroll · Test data** under the simulated Enterprise policy.

[Compare the payroll examples](https://huggingface.co/edgee/reflex-code#data-sensitivity).
A `standard` prediction can miss sensitive content. Enforce access rules independently at your gateway.

[Inspect the Rust classifier](src/reflex/) · [Check a local model](docs/cli.md#local-reflex-code) · [Python example](https://huggingface.co/edgee/reflex-code#use-in-python) · [Model card and weights](https://huggingface.co/edgee/reflex-code)

## Install

The CLI is a single Rust binary. All three platforms support agent launch.
The official macOS and Linux releases also include `edgee reflex`.

**macOS or Linux** · You can decline the optional launch aliases when trying Reflex Code.

```sh
curl -fsSL https://edgee.ai/install.sh | bash
```

**Homebrew on macOS**

```sh
brew install edgee-ai/tap/edgee
```

**PowerShell on Windows**

```powershell
irm https://edgee.ai/install.ps1 | iex
```

Open a new terminal if needed and run `edgee --version`.
You can also [download a release](https://github.com/edgee-ai/edgee/releases/latest)
or [build from source](CONTRIBUTING.md#clone-and-build).

## Edgee Gateway

Edgee Gateway routes requests from coding agents to model providers. Developers keep the tools
they love. Platform teams choose the models, set the rules, and control the bill.

With Claude Code installed, open your project and run the following commands.

```sh
edgee auth login
edgee launch claude
```

For Codex, use `edgee launch codex`. When the session ends, run `edgee stats` to see usage.
To inspect the configuration before starting an agent, use `edgee print-config claude`.

You can launch agents through the Gateway without installing a model.
Running the playground leaves your agent’s routing unchanged.
[Managed Reflex Code routing](https://www.edgee.ai/reflex-code) is a separate research preview.

With Reflex Code installed on macOS or Linux, start an annotated session with
`EDGEE_ANNOTATE=1 edgee launch claude`. In another terminal, run `edgee reflex annotate`
to open the shared page for all annotated sessions in your default browser.
Annotation is browser-only and does not require the Claude Code mod or MCP injection.
The page requires a private token. Run `edgee reflex annotate` again after Reflex restarts.

[Gateway overview](https://www.edgee.ai/gateway) · [Reroute a session](docs/cli.md#reroute-a-session-at-launch) · [How the CLI connects agents](docs/how-edgee-wraps-agents.md)

## Supported agents

See the [launch guide](docs/cli.md#launch-a-coding-agent) before connecting desktop apps
or Copilot. Some targets change local settings or require trusting a certificate.

| Tool | Launch command |
| --- | --- |
| Claude Code (CLI) | `edgee launch claude` |
| Codex (CLI) | `edgee launch codex` |
| OpenCode (CLI) | `edgee launch opencode` |
| CodeBuddy (CLI) | `edgee launch codebuddy` |
| Crush (CLI) | `edgee launch crush` |
| Pi (CLI) | `edgee launch pi` |
| Oh My Pi (CLI) | `edgee launch omp` |
| DeepSeek Harness (`dsh`) | `edgee launch deepseek` |
| Kimi Code (CLI) | `edgee launch kimi` |
| Kilo Code (CLI) | `edgee launch kilo` |
| Antigravity (`agy` CLI) · Experimental (Edgee key only) | `edgee launch agy` |
| Antigravity desktop app · Experimental (Edgee key, Antigravity 2.15+ on macOS and Linux) | `edgee launch agy-desktop` |
| Cursor (app) | `edgee launch cursor` |
| GitHub Copilot in VS Code | `edgee launch copilot-vscode` |
| GitHub Copilot in IntelliJ IDEA · Experimental (validation pending) | `edgee launch intellij` |
| GitHub Copilot in PHPStorm · Experimental (validation pending) | `edgee launch phpstorm` |
| GitHub Copilot in Android Studio · Experimental (validation pending) | `edgee launch android-studio` |
| GitHub Copilot app (macOS, local sessions) | `edgee launch copilot-desktop` |
| GitHub Copilot in Xcode (macOS, Xcode 27.3+) · Experimental | `edgee launch copilot-xcode` |
| GitHub Copilot CLI | `edgee launch copilot-cli` |
| Claude Desktop (Claude Code) | `edgee launch claude-desktop` |
| ChatGPT desktop app (Codex tab) | `edgee launch codex-desktop` |

In Claude Desktop and ChatGPT, only the coding agent uses the Gateway. Regular chat
continues through your provider. [See how desktop routing works](docs/cli.md#desktop-chat-apps).

## CLI reference

- [Authentication and SSH](docs/cli.md#sign-in-to-edgee-gateway) · [Aliases](docs/cli.md#aliases) · [Pass-through mode](docs/cli.md#pass-through-mode)
- [Claude Code mod](docs/cli.md#claude-code-mod) · [Copilot CLI statusline](docs/cli.md#github-copilot-cli-statusline) · [Usage and MCP](docs/cli.md#usage-tracking)
- [Model downloads and offline use](docs/cli.md#local-reflex-code) · [Roadmap](docs/cli.md#roadmap)

## Repository layout

The Rust workspace builds the `edgee` binary and includes the local Reflex proxy.

| Path | Purpose |
| --- | --- |
| [src/reflex](src/reflex/) | Local inference with Rust and Candle |
| [src/commands/reflex.rs](src/commands/reflex.rs) | Model installation, checks and [playground](src/commands/reflex/playground/) |
| [crates/reflex-proxy](crates/reflex-proxy/) | Add local classification signals to supported Gateway sessions |
| [src/commands/launch](src/commands/launch/) | Agent integrations and [naming rules](src/commands/launch/README.md) |
| [src/commands/relay](src/commands/relay/) | Local relay for supported apps |
| [mods/edgee](mods/edgee/) | Claude Code session controls |

## Contributing

See the [contribution guide](CONTRIBUTING.md) to build the CLI, run tests or add an agent.
[Open an issue](https://github.com/edgee-ai/edgee/issues) for bugs and feature requests.

The CLI is licensed under [Apache 2.0](LICENSE). The [Reflex Code weights](https://huggingface.co/edgee/reflex-code#license)
are separately available under Apache 2.0. Edgee Gateway is a proprietary service available
in the cloud or [on premises](https://www.edgee.ai/on-premise).

[Documentation](https://www.edgee.ai/docs/introduction) · [Discord](https://www.edgee.ai/discord) · [Hugging Face](https://huggingface.co/edgee) · [Research](https://www.edgee.ai/research) · [Contact](https://www.edgee.ai/contact)
