# The annotation page

How `EDGEE_ANNOTATE=1 edgee launch <agent>` puts the developer's turns on one browser page
served by Reflex's daemon, and how an answer reaches the Edgee API. macOS and Linux only, in
builds with the `reflex` feature (the default).

## Components

```mermaid
flowchart LR
    subgraph launch["edgee launch AGENT (one per session)"]
        agent["Coding agent"]
        proxy["Session proxy<br/>127.0.0.1:random<br/>reflex_proxy::proxy"]
        page["Page: the session's turns<br/>reflex_proxy::page"]
        sock[["Session socket<br/>edgee-reflex-*/reflex.sock (0700)"]]
    end
    subgraph daemon["edgee reflex daemon (one per user)"]
        dsock[["Daemon socket<br/>data dir/reflex/ (0700)"]]
        model["Reflex model"]
        board["Board<br/>127.0.0.1:47219<br/>reflex_proxy::board"]
    end
    gateway["Edgee gateway"]
    api["Edgee API"]
    browser["Browser tab"]
    cli["edgee reflex annotate"]

    agent -- "model requests" --> proxy
    proxy -- "x-edgee-reflex, x-edgee-annotate: 1" --> gateway
    gateway -- "x-edgee-request-id" --> proxy
    proxy -- "new turn" --> page
    proxy -- "POST /v1/label" --> dsock
    launch -- "POST /v1/sessions {id, page}<br/>every 60 s" --> dsock
    cli -- "GET /v1/page/link" --> dsock
    cli -- "private redirect file,<br/>printed spare link" --> browser
    browser -- "POST /token {code}<br/>GET /state, POST /answer<br/>Bearer token" --> board
    board -- "GET /v1/page/state<br/>POST /v1/page/answer" --> sock
    sock --- page
    page -- "POST …/turn-annotations<br/>user token" --> api
```

- **Launch.** `EDGEE_ANNOTATE` (else the profile's `annotate`) turns annotation on
  ([`org_reflex.rs`](../src/commands/launch/org_reflex.rs) `annotate_turns`). `OrgProxy::start`
  starts the local proxy when the developer annotates or the organization runs Reflex. With
  annotation on, the session gets a `Page` whose `Api` is the CLI's user token and the launch's
  `turn-annotations` URL ([`api.rs`](../src/api.rs) `into_annotation_api`).
- **Session proxy** ([`proxy.rs`](../crates/reflex-proxy/src/proxy.rs)). Passes every request
  to the gateway unchanged, except: it strips client-sent `x-edgee-reflex` and
  `x-edgee-annotate`, adds `x-edgee-annotate: 1` when the session has a page, and adds the
  Reflex label in `x-edgee-reflex` to a turn's first request (waiting at most `LABEL_BUDGET`,
  3 s). It keeps the gateway's `x-edgee-request-id` for the turn.
- **Session socket** ([`local_proxy.rs`](../src/local_proxy.rs)). Only annotated sessions open
  one, in a fresh `0700` temp folder removed when the launch ends. It serves
  `GET /v1/page/state` and `POST /v1/page/answer`
  ([`session.rs`](../crates/reflex-proxy/src/session.rs)).
- **Reflex daemon** ([`daemon.rs`](../crates/reflex-proxy/src/daemon.rs),
  [`src/reflex/daemon.rs`](../src/reflex/daemon.rs)). One per user, started by the first launch.
  Each session holds a lease (`POST /v1/sessions`, renewed every 60 s, lapses after 3 min) and
  names its session socket in it (`page`). `Status.annotation_page` says whether the daemon
  serves the page; `GET /v1/page/link` returns a one-time link. Both are optional in protocol 1.
- **Board** ([`board.rs`](../crates/reflex-proxy/src/board.rs)). The page itself, on
  `127.0.0.1:47219` (any free port if taken). It keeps no turns: on each `/state` it asks every
  leased session socket (2 s each) and merges their turns oldest first, with ids
  `<lease>:<turn id>`. An `/answer` goes to the session owning the turn.
- **Browser** ([`page.js`](../crates/reflex-proxy/assets/page.js)). Polls `/state` every 1.5 s;
  shows a choice as saved only once the API confirmed it.
- **API** (`api` repo, `pkg/handler/aigateway/turn_annotations.go`, `AnnotateLaunchTurn`).
  Checks the caller owns the launch: whoever registered it at launch (`cli-version`, before the
  agent starts), else, for a launch registered without an owner, its ClickHouse usage. Then
  merges the answer into the DynamoDB row `TurnAnnotation#<launch>#<turn start ms>` in the
  organization's partition and returns `204`; `503` only while an ownerless launch has no usage.
- **Gateway labels.** The gateway writes the Reflex label as `edgee_internal:turn:reflex_*` tags
  next to `edgee_internal:turn:start` on the turn's usage row. The ClickHouse view
  `ai_gateway_turn_labels_mv` copies only rows tagged `edgee_internal:turn:start`.

## One turn

```mermaid
sequenceDiagram
    participant A as Agent
    participant P as Session proxy
    participant T as Turns / Page
    participant D as Daemon (model)
    participant G as Gateway
    participant B as Browser (board)
    participant API as Edgee API

    A->>P: POST /v1/messages (or chat, responses, generateContent)
    P->>T: Session::observe(api, body, subagent, conversation)
    Note over T: Prompt::from_api: last message typed by the developer,<br/>history hash includes native conversation id
    alt same prompt as one of the last 16 (retry)
        T-->>P: existing label and request id
    else new turn
        T->>T: Page::started (unique ms start)
        T->>D: label in background
        D-->>T: label
    end
    P->>P: wait for label, at most 3 s
    P->>G: request + x-edgee-reflex + x-edgee-annotate: 1
    G-->>P: response + x-edgee-request-id
    P->>T: RequestId::set (first id wins)
    P-->>A: streamed response
    B->>B: GET /state shows the turn and Reflex's suggestion
    B->>T: POST /answer {turnId, field, value}
    T->>T: wait for request id, at most 10 s
    T->>API: POST …/turn-annotations {turn_started_at, field, request_id, suggested, local_reflex}
    API-->>T: 204
    T->>T: record answer
    T-->>B: 200 + every session's turns
```

## Turn identity

A request starts a turn when it offers tools and its last message is text the developer typed
(agent-injected reminders and environment blocks removed), not a tool result
([`turns.rs`](../crates/reflex-proxy/src/turns.rs) `Prompt::from_api`).

- **The developer's or the agent's.** Text the agent writes on the developer's side is labelled
  but never put on the page or taken as the previous message: text sent with tool results
  (Claude Code's skill bodies), and messages that open like the gateway's agent turns
  (`AGENT_TEXT`: skills, handoffs, side calls, housekeeping).
- **Retry or new turn.** `Prompt` carries a hash of the conversation before the message, seeded
  with the agent's conversation id and the body's `conversation` and `previous_response_id`
  (Responses API server-side history). An identical `Prompt` among the last 16 is a resend: it
  shares that turn's label and gateway request id. Typing `continue` again after another
  exchange changes the hash and starts a new turn.
- **Conversation id.** The first of the `CONVERSATION_HEADERS` present
  (`x-claude-code-session-id`, `session-id`, `session_id`, `x-edgee-harness-session-id`,
  `x-opencode-session-id`), when not blank; else the body: Claude Code's `metadata.user_id` JSON
  `session_id`, Code Assist's `request.sessionId`. The same opening prompt after Claude Code's
  `/clear` is a new turn.
- **Subagents.** Requests marked by `x-openai-subagent`, `x-codex-parent-thread-id`,
  `x-parent-session-id` or Claude Code's `cc_is_subagent=true` attribution never share turns with
  the developer and never appear on the page.
- **Previous reply.** A later request carries the previous reply. It is attached to an earlier
  turn only when exactly one retained turn matches both its text and its history hash.
- **Start time.** The API keys answers by launch and UTC millisecond, so turns of one session get
  strictly increasing millisecond starts ([`page.rs`](../crates/reflex-proxy/src/page.rs)
  `Page::started`).

## Security model

- The board listens on 127.0.0.1 only and answers only requests whose `Host` is its own origin
  (DNS rebinding).
- Each daemon start creates a new random token. `/state` and `/answer` require
  `Authorization: Bearer <token>`, compared in constant time. Static assets need no token.
- `POST /answer` and `POST /token` also require a JSON content type and, when the browser sends
  `Origin`, the board's own origin. Bodies are capped at 16 KiB. Every response is `no-store`,
  `nosniff`, `no-referrer`, with a CSP that only allows the page's own assets and Edgee's font.
- `edgee reflex annotate` asks the daemon for links over its Unix socket (`GET /v1/page/link`),
  in a `0700` folder; links are never in `Status` or lease responses. Each carries a new
  one-time code in its fragment, which the page spends on `POST /token` for the token: single
  use, 2 minutes, at most 8 outstanding. One link goes in `annotate.html` in that folder,
  replaced atomically and removed when the daemon stops; the browser launcher gets only that
  file's path, so no code is in process arguments. A second link is printed in the terminal, for
  sandboxed browsers that cannot read hidden folders. Daemons before one-time links answered
  `GET /v1/page` with their token; the new path keeps the CLI from mistaking that for a code.
- The tab keeps the token in `sessionStorage` and clears the address bar. A `401` clears it.
  Processes running as the same user can still obtain the token.
- Session sockets live in their own `0700` folders. Only labels and turn metadata go to the API,
  never message text. Messages and replies stay in memory, at most 50 turns per session.

## Failure behavior

Annotation is best effort. The agent always starts, talking to the gateway directly when the
proxy cannot run.

- Off, with a note: no Reflex in the build, not signed in or no organization, no installed model,
  `EDGEE_REFLEX_DEVICE=off`, or a running v1 daemon without a page (shared rather than replaced
  while other sessions hold it; `edgee reflex stop` then relaunch). The proxy still runs when the
  organization runs Reflex.
- Refused because turns would never reach the proxy (`OrgProxy::start_with`, `unannotated`):
  Cursor through `edgee relay` (Connect-RPC), OpenCode attached to a server (`attach`,
  `--server`, `--attach`), and agy when its admin settings pin Edgee's gateway.
- Board, proxy, session and daemon accept loops wait and retry on accept errors instead of
  ending ([`lib.rs`](../crates/reflex-proxy/src/lib.rs) `accepted`).
- A session that does not answer `/state` within 2 s is left out of that read. A save waits up to
  10 s for the gateway request id, then sends without it; the API call times out after 20 s and
  the board after 35 s. A failed save shows an error with a retry; nothing is marked saved.
- The page queues a choice made while that answer is saving and sends it next (newest wins),
  and ignores a `/state` read sent before a save finished.
- A daemon whose model failed to load is not replaced on the 60 s lease renewal, which would
  give the page a new token every minute; the next launch retries it.

## Deploy order

Deploy the API before the CLI. The CLI saves through
`POST /v1/organizations/:orgId/launch-sessions/:sessionId/turn-annotations`; an older API lacks
it. The MCP `annotateTurn` tool stays for older clients. The daemon protocol stays 1: a new CLI
shares an older daemon without the page, and an older CLI ignores `annotation_page`.
