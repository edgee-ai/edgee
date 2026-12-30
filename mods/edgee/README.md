# Edgee for Claude Code

Use the `/edgee` command to choose which model handles your current Claude Code session.
[Edgee Gateway](https://www.edgee.ai/gateway) applies the temporary reroute within your team’s
rules. You choose the model manually. This works without access to the Reflex Code research preview.

The mod calls the session reroute tools on the Edgee MCP server that `edgee launch claude`
configures. It identifies the session using `EDGEE_SESSION_ID`.

```
/edgee                             show the active reroute
/edgee list [filter]               models this session's API key can use
/edgee <model> [effort] [minutes]  reroute the session (default 60, max 1440)
/edgee off                         route normally again
/edgee panel                       open and focus the side pane
/edgee minimize                    fold the pane into one line above the prompt
/edgee annotate [on|off]           open the annotation pane, or switch annotation mode
```

`<model>` matches an exact id (`qwen/qwen3-coder-next`), a bare name
(`qwen3-coder-next`) or a unique substring (`coder-next`). `[effort]` pins the
reasoning effort the target model is dispatched with: `none`, `minimal`,
`low`, `medium`, `high`, `xhigh` or `max` (`/edgee glm-5 high 90`). Omitted,
the request's own reasoning controls pass through. The gateway rejects an
effort the target model does not support. While a reroute is active, the
pane's header and the minimized band show `⇄ <model> until HH:MM`, with the
pinned effort when there is one.

## Annotation mode

`EDGEE_ANNOTATE=1 edgee launch claude` (or `annotate = true` in the profile)
has the mod ask, above the prompt, what each turn was:

- when a turn ends: how hard it was (low, medium, high, max), then its kind of
  work (debugging, frontend, …);
- when you send the next message: what that message says about the turn
  before (approval, refinement, correction, abandon, question, new task, other).

It is off by default. `EDGEE_ANNOTATE=0` turns it off for one launch even when
the profile turns it on, and `/edgee annotate on|off` switches it for the
current session.

Each question marks what Reflex, running on this machine, suggested, e.g.
`medium (Reflex)`: the difficulty and kind of work of your message, and for a
follow-up its reaction, judged with the exchange before it. Reflex is the only
source of suggestions: while it loads, or without a model installed, the band
asks without one. The kind of work offers its three likeliest values on 1–3
(Reflex's top three, else the ones you pick most) and the full list on 4 (`more…`); they
are fixed when the question comes up, so a label arriving later never moves
them. A digit answers while the prompt is empty, `0` skips, and nothing ever
blocks the prompt. Each answer shows what it saved in a toast: a message that
starts with a number, typed in an empty prompt, answers the band instead. `/edgee annotate` opens a pane listing the session's turns, where a
picker sets or fixes any answer: ↑↓ choose, Enter saves, Tab moves to the next
question or turn, Esc goes back to the prompt. Opened from the band's `more…`,
the pane closes on the pick.

With a Reflex model installed, the launch points Claude Code at a proxy on
127.0.0.1 that passes every request on to the gateway: on the way, Reflex
labels each message that starts a turn, with the exchange before it (the
previous message and the agent's last reply) for its reaction. That request
waits for the label at most 3 s and carries it to the gateway in
`x-edgee-reflex`, which stores it on the turn; the tool loop's requests never
wait. The mod claims its turn on a socket only this user can open, by its turn
id and message (two turns with the same message, such as "continue", stay two
turns), and reads the same label, then the gateway's id for the turn's request
(`x-edgee-request-id`, kept by the proxy).

Answers go to the Edgee API (`annotateTurn`) as labels only, never text, with
Reflex's label, keyed to the gateway's turn start: by the proxy's request id
when there is one, else by the one `listSessionTurns` matched by time (read for
its request ids only). `x-edgee-annotate: 1` marks annotated requests. It does
not ask the gateway to evaluate the previous exchange. The local proxy sets
the marker even without a Reflex model. `/edgee annotate off` tells the proxy
to stop marking requests and `/edgee annotate on` resumes marking them.
If the organization runs Reflex for the launch (the whole organization, or a
squad, member or key an admin picked), local labelling continues
even when annotation is off. Without the Edgee MCP integration the mod does
not load, and the launch says so.

`edgee print-config claude` shows the upstream gateway URL. It does not install
a model, start the daemon or create a session proxy or socket.

### In your browser

With Reflex Code running, use `edgee annotate` in another terminal to open the shared
annotation page in your browser. Inside Claude Code, `/edgee annotate` shows the URL.
The page lists each session's last 50 turns with each message,
the agent's reply and Reflex's suggestions. Digits answer, ↑↓ change turn. Answers go both ways:
one given on the page moves the band on, and one given in the terminal shows on the page. While the
page has focus, the band stays quiet.

The Reflex daemon serves the page on 127.0.0.1. Other processes on the same machine
can read it. Each session's messages and replies come from its local proxy's memory
and leave the page when the session ends. The page saves
answers through `annotateTurn`, as the mod does: labels only. It loads its fonts from
`www.edgee.ai`. It is not available on Windows.

## Requests pane

Sessions start minimized by default. `/edgee panel` opens and focuses the pane:
docked beside the transcript on a wide terminal, waiting unplaced on a narrow
one until the window is wide enough. It shows:

- the Edgee session id and the active reroute;
- a model picker: a search field over a list of rows. "Claude Code's choice"
  (no reroute) is always first; on an empty search, the active and recently
  served models follow, then providers to browse; while searching, the first 8
  matches (provider and name prefixes first, newest version first). `●` marks
  the model in use. Picking reroutes at once, for 24 h; a spinner shows until
  the gateway confirms;
- session totals: requests, input, cached and output tokens;
- a Unicode donut chart of session cost savings, with estimated total saved,
  percentage cost reduction, and a purple/gray legend for routing and remaining cost.
  It stacks below the breakdown in narrow panes;
- session savings in USD: estimated rerouting savings, refreshed every 30 seconds and after
  each main-agent turn. `—` means unavailable; a failed refresh marks the last
  known amounts as stale;
- per served model: request count and tokens;
- the last 30 API requests, newest first: time, served model, tokens in→out,
  duration, `↳` for subagents, and `asked <model>` when Claude Code asked for
  another model than the one that answered (a reroute at work).

Each Claude Code API request (`turn.step`) is recorded; the served model is the
one the gateway's response names. Requests made before the mod loaded are not
shown, and Claude Code side calls outside the turn loop are not seen.

### Keys

The pane takes the keyboard when it opens (or with `ctrl+x tab`, or a click).
Type to search; ↑/↓ (or Tab) move the highlight from the search field down
the rows, Enter picks the highlighted row (in the search
field, the first match). Picking a provider fills the search with it;
`m` (or the `[–]` button in the header) minimizes the pane;
Esc minimizes it too and hands the keyboard back to the prompt.

### Minimized

Minimized, the pane closes and one line above the prompt stands in for it:
where requests go (`● direct`, or `⇄ <model> until HH:MM`), the last model
served, rerouting savings, and the session's requests, tokens and
cache hit (as space permits). Its `[+]` button, or
`/edgee panel`, brings the pane back. The choice is remembered: subsequent
sessions restore the last minimized or expanded state.

## Session metadata

The mod fills in the session page itself, through the same Edgee MCP server, so
`edgee launch claude` no longer asks the model to (no system prompt, and the
metadata tools are not allowed for it). Everything is derived from what the
session does (`hooks/session-metadata.ts`, helpers in `hooks/metadata.ts`):

| Field | Tool | Where it comes from |
|---|---|---|
| Repository | `setSessionGitRepo` | the session's `origin` remote, credentials stripped; once per conversation |
| Name | `setSessionName` | the title Claude Code generated, or the `/rename` one, read from the transcript |
| Commits | `addSessionCommit` | a Bash `git commit` that printed `[branch sha]`, checked with `git rev-parse` in the session's repository; sent as the full SHA |
| Pull requests | `addSessionPullRequest` | a Bash `gh pr create`, `edit`, `ready` or `reopen` (or `glab mr create`, `update`) that printed the PR URL |

Names are looked for when a turn starts and ends, and before each model request
until the first is accepted. A call the API refuses (the session is not in the
usage store yet) stays queued and is retried at the next turn. The API drops a
commit it receives before the session has a repo, so commits wait for it. A
`/clear` starts a new conversation, which gets its own repo and name.

Limits: a commit made by a script, an MCP tool or another checkout than the
session's is not seen, and a PR opened some other way than the commands above
is not either. Without the mod (Claude Code older than 2.1.287,
`EDGEE_MODS_DISABLED`) launch keeps the system prompt that asks the model.

## Shipping

`edgee launch claude` bundles this mod: the CLI compiles these files into its
binary (`src/commands/launch/claude_mods.rs`), writes them to
`~/.edgee/mods/edgee/` and loads them with `--plugin-dir`. It does so only
when the Edgee MCP server is injected, on Claude Code 2.1.287 or later, and it
pre-allows the three reroute tools the mod calls (`listSessionModels`,
`setSessionReroute`, `clearSessionReroute`). `EDGEE_MODS_DISABLED=1` turns it off.

## Limits

The mod replaces Edgee's legacy statusline. Without mod support or Edgee MCP,
there is no Edgee inline display. Gateway spend, reasoning-token totals, and
fallback alerts are not shown by this mod; consult the Edgee console.

Savings come from session analytics through `edgee stats --json --launch-session <id>`,
using the CLI binary and profile that launched Claude. They include the whole
gateway session (including background calls) and may lag behind the request
timeline. Routing savings are estimates for requests with available pricing;
they are not inferred from model names. The CLI needs a signed-in profile to
read them. Older launchers without `EDGEE_CLI_PATH` show unavailable amounts.

- No tool reads a reroute back, so the pane reflects only what this mod
  set in this session. A reroute changed elsewhere leaves it stale.
- The reroute has no `sourceModel`: every request of the session goes to the
  target, Claude Code's background Haiku calls included.
- Claude Code's own `/model` and status line still show the model it asks for.
- The gateway may name the served model without its provider; the pane finds
  it in the model list. Token counts are what the gateway's response reports.

## Develop

```
claude --plugin-dir ./mods/edgee   # hot-reloads on save
claude plugin validate ./mods/edgee
claude plugin test ./mods/edgee

# Type-check: Claude Code writes its declarations to .claude-plugin/types/
# each time it loads the mod (any session with --plugin-dir does), which
# tsconfig.json extends.
npx -p typescript@5 tsc -p ./mods/edgee
```
