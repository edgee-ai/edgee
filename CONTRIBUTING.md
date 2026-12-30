# Contributing to the Edgee CLI

We welcome bug reports, feature requests and pull requests for the [Edgee CLI](README.md).
The CLI is open source under the [Apache 2.0 license](LICENSE).

## Scope of this repository

The CLI launches coding agents through Edgee Gateway. You can build and contribute to the CLI
without access to the Reflex Code research preview.

- **CLI contributions** include new launch targets, authentication, profiles, settings, session
  stats, aliases, the Claude Code mod, the local relay, platform fixes and documentation.
- **Edgee Gateway** applies routing, fallbacks and other policies. The CLI exposes controls
  for these features. The underlying implementation lives in a separate proprietary service
  available in Edgee’s cloud or as a licensed [on-premise deployment](https://www.edgee.ai/on-premise).
- **[Reflex Code](https://www.edgee.ai/reflex-code)** is Edgee’s first Reflex Model for coding agents.
  It classifies tasks and interprets developer feedback locally. Model training and weights are
  outside the scope of this repository.

See [AGENTS.md](AGENTS.md) for product context, the CLI surface, the repository map and conventions.

## Prerequisites

- **Rust** stable toolchain (1.89 or later). Install via [rustup](https://rustup.rs).
- **cargo** is bundled with Rust.
- On Linux you may need `pkg-config` and `libssl-dev` (or equivalent) for the TLS backend.
- Optional: a [Nix](https://nixos.org) + [direnv](https://direnv.net) setup works out of the box —
  `flake.nix` provides a dev shell with the full toolchain.

## Clone and build

```bash
git clone https://github.com/edgee-ai/edgee
cd edgee
cargo build
```

For a release (optimized) build:

```bash
cargo build --release
```

Install the CLI locally:

```bash
cargo install --path .
edgee --version
```

Or, to dogfood a local build without replacing an installed release, `make install` symlinks
`target/release/edgee` into `~/.local/bin`.

## Run the CLI in development

```bash
# Run directly with cargo (no install step required)
cargo run -- launch claude
cargo run -- stats
```

## Update the Reflex playground

Run `make update-playground` on macOS or Linux to refresh the pinned
[Space interface](https://huggingface.co/spaces/edgee/reflex-code) and run the
updater and playground tests. The maintenance script uses Python 3.9+ with the
standard library. It requires no Hugging Face account or model weights.

To preview changes, run `python3 scripts/update-playground.py --check`. It exits
with 0 for an unchanged UI, 1 for changes and 2 for an error. Review the changed
assets before merging, especially any JavaScript that handles messages. Use
`make update-playground PLAYGROUND_REVISION=<full-sha>` to pin the exact commit
you reviewed. The [update-playground skill](.agents/skills/update-playground/SKILL.md)
covers the compatibility and security checks.

The command updates only `src/commands/reflex/playground/ui.json` when assets
change. The next CLI release ships the updated pin. Server-only changes in the
Space need no CLI update.

## Tests

```bash
# All tests
cargo test --all

# A single test by name
cargo test my_test_name

# With stdout visible
cargo test --all -- --nocapture
```

## Lint and format

```bash
# Format all code in place
cargo fmt --all

# Lint (must be clean before opening a PR)
cargo clippy --all-targets
```

CI runs clippy with `-D warnings`, so any warning fails the build.

## Pre-commit gate

All three checks must pass before committing:

```bash
cargo fmt --all && cargo clippy --all-targets && cargo test --all
```

## Pull request process

1. Fork the repo and create a branch from `main`. Use the naming scheme `feat/<topic>`,
   `fix/<topic>`, or `chore/<topic>`.
2. Make your changes and ensure the pre-commit gate passes locally.
3. Open a PR against `main` with a concise, imperative title (e.g. `Add Kilo Code launch target`).
4. Reference the relevant GitHub issue in the PR description (e.g. `Closes #42`).
5. A maintainer will review within a few business days. Small, focused PRs get reviewed fastest.

For significant new features or architectural changes, open an issue first so we can discuss the
approach before you invest time building.

## Adding a launch target

`edgee launch <target>` names are not free-form: target names, provider keys, and transport are
three separate concerns with rules. Read
[`src/commands/launch/README.md`](src/commands/launch/README.md) before adding an agent — it has the
naming convention, the current catalogue, a step-by-step checklist, and the anti-patterns to avoid.

## Tool-result trimming strategies

Tool-output trimmers live in the gateway repo under
[`tool-result-trimming/`](https://github.com/edgee-ai/gateway/tree/develop/tool-result-trimming).
See [`tool-result-trimming/README.md`](https://github.com/edgee-ai/gateway/blob/develop/tool-result-trimming/README.md)
for how to add a new strategy.

## Repository layout

See the [Repository layout](README.md#repository-layout) section in the README for the source tree
and purpose table.

## License

By contributing you agree that your work will be licensed under the Apache License 2.0. See
[LICENSE](LICENSE).
