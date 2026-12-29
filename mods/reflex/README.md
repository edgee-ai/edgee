# Reflex for Claude Code

`edgee reflex claude` loads this mod. Reflex Code labels each message on this machine, and the mod
picks the turn's Claude model and effort from the label. Requests go from Claude Code straight to
Anthropic.

## How a turn goes

1. `turn.start`: the mod sends the message, with the previous message and reply, to Reflex's daemon
   on a Unix socket only this user can open (`EDGEE_REFLEX_DAEMON`). It waits 3 s at most.
2. `hooks/policy.ts` decides once for the whole turn.
3. `turn.step`: every request of the turn's tool loop takes that model and effort.

If anything fails, the turn starts on the model it had. Subagents are never touched.

## Policy

| Tier | Model | Effort |
|---|---|---|
| low | Sonnet | low |
| medium | Sonnet | high |
| high | Opus | high |
| max | Opus | max |

- **How sure.** The tier moves only as far as Reflex is at least 60% sure. A message at 54% `max` that
  is 95% `high` or more is `high`.
- **Effort** always applies: changing it keeps the prompt cache.
- **Up to Opus** is immediate.
- **Down to Sonnet** happens once what Sonnet saves covers what reading the conversation there costs
  more than on Opus. The mod keeps track of both models' caches. A first turn, a cleared or compacted
  conversation, or a warm Sonnet cache makes it cheap.
- **Approvals and short follow-ups** ("yes, do it") never go below the last turn's tier.
- **Corrections** go one tier up, to `high` at most.
- **Pauses:** you pick a model with `/model`, or a request to the model Reflex picked fails.
  `/reflex on` resumes. A session on another model (Haiku, Fable) is left alone.

Costs use list prices. On a Claude plan they stand for how fast each model uses the plan.

## Savings

`/reflex savings` compares the session with its own model answering everything (`hooks/savings.ts`):

- **Cheaper model prices**: the tokens served, at the session model's prices less at the served model's.
- **Cache rewritten by switches**: taken off. Each model has its own cache, so a switch writes the
  conversation again where the session's model would have read it.

The result can be negative: short sessions that alternate between models often cost more. It is an
estimate at list prices, and it assumes answers of the same length whatever the model and effort.

Each turn shows Reflex's pick next to the model named in Anthropic's response, with a ✗ if they differ.
Responses do not name the effort. To check without this mod, Claude Code's transcript
(`~/.claude/projects/<project>/<session>.jsonl`) holds each request's `requestedModel`, `effort`,
`requestId`, and the response's `message.model` and `message.usage`.

Only amounts are kept between sessions, never messages.

## Develop

```
edgee reflex claude                  # writes the bundled copy to ~/.edgee/mods/reflex
claude plugin validate ./mods/reflex
claude plugin test ./mods/reflex
```
