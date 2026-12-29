// Reflex: picks the model and effort of each turn of a Claude Code session, on this machine.
// `edgee reflex claude` loads it. Requests go from Claude Code straight to Anthropic: nothing goes
// through Edgee, and a message is read by Reflex's daemon only, on a Unix socket of this user's.
//
//   /reflex          what it does in this session
//   /reflex why      the last decision
//   /reflex savings  a pane: what its picks saved, or cost, turn by turn
//   /reflex on       route each turn (also after a pause)
//   /reflex suggest  show what it would pick, change nothing
//   /reflex off      stop
//
// The decision is made once, as a turn starts, and holds for its whole tool loop. Subagents keep
// their own model. The rules are in policy.ts.

import { update } from "claude-code";
import type { EngineInterface, On, RenderElement } from "claude-code";
import type { ReflexDecision, ReflexLabel, ReflexLedger, ReflexSavings, ReflexState, ReflexTier } from "../types/index.d.ts";
import { answered, atLeast, atMost, decide, ended, FIVE_MINUTES, initial, isNotice, modelOf, started, SURE_OF_REACTION, TIERS } from "./policy";
import { add, dollars, mismatched, nothing, outcome, record, savedOf } from "./savings";

type $ = EngineInterface;
type Elements = ReturnType<$["ui"]["resolve"]>;

const COMMAND = "reflex";
const KEY = { plugin: "reflex", key: "state" } as const;
const PAST = { plugin: "reflex", key: "past" } as const; // the sessions before this one, summed
const PANE = "reflex-savings";
const LEDGER_PREFIX = "savings:";
const ACCENT = "#B12ACB";
// The longest a turn waits for its label before it starts without one.
const LABEL_BUDGET_MS = 3_000;
// Reflex reads the start of a message and both ends of a reply: no need to send more.
const MAX_CHARS = 100_000;

export function register(on: On) {
  on("session.start", async ($, e, next) => {
    const result = await next(e);
    await $.command.register({
      name: COMMAND,
      description: "Reflex picks the model and effort of each turn",
      argumentHint: "[why | savings | on | suggest | off]",
    });
    const model = await $.session.model();
    await change($, (s) => ({ ...s, session: model }));
    return result;
  });

  // A cleared or compacted conversation is one no cache holds. A resumed one may still be cached.
  on("classic.SessionStart", async ($, e, next) => {
    const result = await next(e);
    if (e.source === "startup") return result;
    const now = await $.clock.now();
    const model = modelOf(e.model);
    const tokens = e.source === "resume" ? e.context_tokens ?? 0 : 0;
    await change($, (s) => ({
      ...s,
      context: tokens,
      // The cache a cleared or compacted conversation left is no use to the session's model either.
      ledger: s.ledger && { ...s.ledger, cache: undefined },
      caches: tokens && model && !e.prompt_cache_likely_expired ? { [model]: { tokens, at: now, ttlMs: FIVE_MINUTES } } : {},
      credit: 0,
      lastSaving: 0,
      ...(e.source === "clear" ? { tier: undefined, route: undefined, previous: undefined, reply: undefined, decision: undefined, label: undefined } : {}),
    }));
    return result;
  });

  on("turn.start", async ($, e, next) => {
    // Never in the way of the turn: whatever fails here, it starts on the model it had.
    if (e.agentId === undefined) await route($, e.turnId, e.text).catch(() => {});
    return next(e);
  });

  on("turn.step", async function* ($, e, next) {
    if (e.agentId !== undefined) return yield* next(e);
    const { turn, previous } = await read($);
    const picked = turn?.id === e.turnId ? turn.route : undefined;
    // The session's own id when it is already that model: it may carry a variant or a version.
    const result = yield* next(picked ? { ...e, effort: picked.effort, model: modelOf(e.model) === picked.model ? e.model : picked.model } : e);
    const usage = result?.usage;
    if (usage) {
      const now = await $.clock.now();
      const own = await $.session.model();
      const row = { id: e.turnId, text: (previous ?? "").replace(/\s+/g, " ").trim().slice(0, 80), asked: picked?.model, effort: picked?.effort };
      await change($, (s) => ({ ...answered(s, modelOf(usage.model), usage, now), ledger: record(s.ledger ?? empty(), row, own, usage, now) }));
    }
    return result;
  });

  on("turn.complete", async ($, e, next) => {
    const result = await next(e);
    if (e.agentId !== undefined) return result;
    const session = modelOf(await $.session.model());
    await change($, (s) => {
      const done = ended(s, e.answer.slice(-MAX_CHARS));
      const picked = s.turn?.route?.model;
      // The model Reflex picked may be out of reach (plan, limits): give the session its own back.
      return e.reason === "error" && picked && picked !== session
        ? { ...done, paused: `the last request to ${title(picked)} failed`, route: undefined, serving: session }
        : done;
    });
    await save($).catch(() => {}); // the past total only: never in the way of the turn
    return result;
  });

  on("ui.render", { component: "Pane", requestId: PANE }, async ($, e) => {
    const { ledger } = await read($);
    const { value: past } = await $.state.get(PAST);
    return paneView($.ui.resolve(e), ledger ?? empty(), past ?? nothing(), await $.session.model(), e.props.bodyColumns);
  });

  on("ui.render", { component: "AbovePrompt" }, async ($, e, next) => {
    if (e.props.hasSurvey) return next(e);
    const state = await look($);
    if (state.mode === "off") return next(e);
    const below = await next(e);
    const elements = $.ui.resolve(e);
    return elements.Box({ flexDirection: "column", children: [below, bandView(elements, state, e.props.bodyColumns)] });
  });

  on("command.run", { command: COMMAND }, async ($, e) => {
    const verb = e.args.trim().toLowerCase();
    if (verb === "why") return { text: why(await look($)) };
    if (verb === "savings") {
      await $.state.set(PAST, await pastSavings($).catch(nothing));
      const { ledger } = await read($);
      const opened = await $.ui.open({ id: PANE, title: "Reflex savings", focus: true, closeOnEscape: true });
      return { text: `This session: ${outcome((ledger ?? empty()).total)}.${opened.isPlaced ? "" : ` The pane waits: ${opened.reason}`}` };
    }
    if (verb === "on" || verb === "auto") {
      const model = await $.session.model();
      await change($, (s) => ({ ...s, mode: "auto", paused: undefined, session: model }));
      return { text: "Reflex picks the model and effort of each turn, from your next message." };
    }
    if (verb === "suggest") {
      await change($, (s) => ({ ...s, mode: "suggest", paused: undefined, route: undefined }));
      return { text: "Reflex shows what it would pick and changes nothing." };
    }
    if (verb === "off") {
      await change($, (s) => ({ ...s, mode: "off", paused: undefined, route: undefined, turn: undefined }));
      return { text: "Reflex is off for this session. `/reflex on` turns it back on." };
    }
    if (verb) return { text: `Unknown: ${verb}. Use /reflex, /reflex why, savings, on, suggest or off.` };
    return { text: summary(await look($)) };
  });
}

const empty = (): ReflexLedger => ({ total: nothing(), turns: [] });

// This session's totals, for the sessions after it. Amounts only: no message is written to disk.
async function save($: $): Promise<void> {
  const { ledger } = await read($);
  if (!ledger) return;
  await $.store.set(await ledgerKey($), ledger.total);
}

// One key per session and load: a resumed session starts a ledger of its own.
let loadedAt: number | undefined;
async function ledgerKey($: $): Promise<string> {
  loadedAt ??= await $.clock.now();
  return `${LEDGER_PREFIX}${await $.session.id()}:${loadedAt}`;
}

async function pastSavings($: $): Promise<ReflexSavings> {
  const own = await ledgerKey($);
  const keys = (await $.store.keys()).filter((k) => k.startsWith(LEDGER_PREFIX) && k !== own);
  const all = await Promise.all(keys.map((k) => $.store.get(k)));
  return all.reduce<ReflexSavings>((sum, s) => add(sum, { ...nothing(), ...(s as Partial<ReflexSavings>) }), nothing());
}

async function read($: $): Promise<ReflexState> {
  return (await $.state.get(KEY)).value ?? initial();
}

// The state, paused when the session's model is not the one last seen: the person picked it, and
// theirs stands. Compared here rather than on PostModelSwitch, which did not reach the mod.
async function look($: $): Promise<ReflexState> {
  const state = await read($);
  const model = await $.session.model();
  const moved = state.mode === "auto" && !state.paused && state.session !== undefined && state.session !== model;
  return moved ? { ...state, paused: `the session's model is now ${model}`, session: model, route: undefined, serving: modelOf(model) } : state;
}

async function change($: $, next: (s: ReflexState) => ReflexState): Promise<ReflexState> {
  return update($, KEY, (s) => next(s ?? initial()));
}

// Decides turn `id`, which starts with `text`.
async function route($: $, id: string, text: string): Promise<void> {
  const before = await look($);
  // Whatever happens next, the turn before's route is not this one's.
  await change($, (s) => ({ ...s, paused: before.paused, session: before.session ?? s.session, route: before.route, serving: before.serving, turn: { id, saving: 0, waiting: false } }));
  if (before.mode === "off") return;
  const notice = isNotice(text);
  const remember = notice ? {} : { previous: text.slice(0, MAX_CHARS) };
  if (before.paused) {
    await change($, (s) => ({ ...s, ...remember }));
    return;
  }
  const running = await $.session.model();
  const session = modelOf(running);
  if (!session) {
    await change($, (s) => ({ ...s, ...remember, decision: { reason: `Reflex picks between Sonnet and Opus: this session runs ${running}` } }));
    return;
  }
  const label = notice ? null : await ask($, text, before).catch(() => null);
  const now = await $.clock.now();
  await change($, (s) => {
    if (s.turn?.id !== id) return s;
    const decision = decide(s, { text, label, session, now });
    return { ...started(s, id, decision, s.mode === "auto"), ...remember, label: label ?? undefined };
  });
}

// Reflex's label for `text`, read with the exchange before it; null when it cannot tell in time.
async function ask($: $, text: string, { previous, reply }: ReflexState): Promise<ReflexLabel | null> {
  const socketPath = await $.env.get("EDGEE_REFLEX_DAEMON");
  if (!socketPath) return null;
  const response = await $.http.fetch("http://reflex/v1/label", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ text: text.slice(0, MAX_CHARS), ...(previous && reply ? { previous, reply } : {}) }),
    socketPath,
    timeoutMs: LABEL_BUDGET_MS,
  });
  return response.ok ? parseLabel(JSON.parse(response.text)) : null;
}

export function parseLabel(body: unknown): ReflexLabel | null {
  const answers = (body as { answers?: Record<string, Record<string, unknown>> } | null)?.answers;
  const capability = answers?.capability;
  const tier = capability?.tier as ReflexTier;
  if (!TIERS.includes(tier)) return null;
  const levels = capability?.probabilities;
  if (!Array.isArray(levels) || levels.length !== TIERS.length || !levels.every((p) => typeof p === "number")) return null;
  const task = answers?.task_type?.choice;
  const reaction = answers?.reaction_context;
  return {
    tier,
    levels,
    ...(typeof task === "string" ? { task } : {}),
    ...(typeof reaction?.choice === "string" && Number(reaction.confidence) >= SURE_OF_REACTION ? { reaction: reaction.choice } : {}),
  };
}

const title = (model: string) => model.charAt(0).toUpperCase() + model.slice(1);
const human = (value: string) => value.replace(/_/g, " ");

function picked(decision: ReflexDecision | undefined): string {
  return decision?.route ? `${title(decision.route.model)}, ${decision.route.effort} effort` : "your model and effort";
}

function bandView({ Box, Text }: Elements, state: ReflexState, columns: number): RenderElement {
  const line = (parts: RenderElement[]) =>
    Box({ width: columns, columnGap: 1, children: [Text({ color: ACCENT, bold: true, children: "◆ Reflex" }), ...parts] });
  const dim = (text: string) => Text({ dimColor: true, wrap: "truncate", children: text });
  if (state.paused) return line([dim(`paused: ${state.paused} · /reflex on`)]);
  const { decision, label } = state;
  if (!decision) return line([dim(state.mode === "auto" ? "picks the model of each turn" : "suggests the model of each turn")]);
  if (!decision.route) return line([dim(decision.reason)]);
  const read = label ? `${label.tier}${label.task ? ` · ${human(label.task)}` : ""} →` : "→";
  return line([
    dim(read),
    Text({ bold: true, children: `${state.mode === "suggest" ? "would pick " : ""}${picked(decision)}` }),
    ...(decision.waiting || !label || decision.tier !== label.tier ? [dim(`(${decision.reason})`)] : []),
    ...(state.ledger && Math.abs(savedOf(state.ledger.total)) >= 10_000 ? [dim(`· ${outcome(state.ledger.total)}`)] : []),
  ]);
}

function paneView({ Box, Text }: Elements, { total, turns }: ReflexLedger, past: ReflexSavings, own: string, columns: number): RenderElement {
  const dim = (text: string) => Text({ dimColor: true, wrap: "truncate", children: text });
  const signed = (micros: number) => `${micros < 0 ? "-" : ""}${dollars(micros)}`;
  const saved = savedOf(total);
  const width = Math.max(12, columns - 62);
  const priced = total.requests - total.unpriced;
  const everything = add(total, past);
  return Box({
    flexDirection: "column",
    paddingX: 1,
    children: [
      Text({ color: ACCENT, bold: true, children: `◆ This session: ${outcome(total)}` }),
      dim(`${signed(total.cost + saved)} all on ${own} · ${signed(total.cost)} with Reflex · all sessions here: ${outcome(everything)}`),
      dim(`Model prices save ${signed(total.prices)} · cache rewritten by switches costs ${signed(total.rewrites)}`),
      dim(`Estimate, ${priced} ${priced === 1 ? "request" : "requests"}, API list prices (on a plan: usage, not money), same answer length assumed${total.unpriced ? ` · ${total.unpriced} without a price left out` : ""}`),
      ...(turns.length ? [Text({ bold: true, children: "Last turns: cost against your model · Reflex's pick · model named in Anthropic's response" })] : [dim("No request yet.")]),
      ...turns.slice(-8).reverse().map((t) => {
        const diff = savedOf(t.amounts);
        const amount = t.amounts.unpriced === t.amounts.requests ? "no price" : Math.abs(diff) < 50 ? "=" : `${diff > 0 ? "-" : "+"}${dollars(diff)}`;
        return Box({
          columnGap: 1,
          children: [
            Text({ color: diff >= 50 ? "green" : diff <= -50 ? "red" : undefined, children: amount.padStart(9) }),
            Text({ children: (t.asked ? `${title(t.asked)} ${t.effort}` : "no pick").padEnd(13) }),
            Text({ color: mismatched(t) ? "red" : undefined, children: `${t.asked ? (mismatched(t) ? "✗" : "✓") : " "} ${t.models.join(", ")}`.padEnd(20) }),
            Text({ dimColor: true, wrap: "truncate", children: t.text.slice(0, width) }),
          ],
        });
      }),
    ],
  });
}

function why(state: ReflexState): string {
  if (state.mode === "off") return "Reflex is off for this session.";
  if (state.paused) return `Reflex is paused: ${state.paused}. \`/reflex on\` resumes.`;
  const { decision, label } = state;
  if (!decision) return "No turn yet.";
  const percent = (p: number) => `${Math.round(p * 100)}%`;
  return [
    `${state.mode === "suggest" ? "Would pick" : "Picked"}: ${picked(decision)}`,
    `Because: ${decision.reason}`,
    ...(label
      ? [`Reflex read: ${label.tier} complexity (${percent(atLeast(label, label.tier))} at least, ${percent(atMost(label, label.tier))} at most)${label.task ? `, ${human(label.task)}` : ""}${label.reaction ? `, reaction to the last turn: ${human(label.reaction)}` : ""}`]
      : []),
    `Conversation: ${Math.round(state.context / 1000)}k tokens`,
  ].join("\n");
}

function summary(state: ReflexState): string {
  const mode = state.paused ? `paused: ${state.paused}` : { auto: "picks each turn's model and effort", suggest: "suggests only", off: "off" }[state.mode];
  const count = (model: "sonnet" | "opus") => `${title(model)} ${state.turns[model] ?? 0}`;
  return [
    `Reflex ${mode}.`,
    `Turns: ${count("sonnet")}, ${count("opus")} · model switches: ${state.switches}`,
    ...(state.ledger ? [`Estimate at list prices: ${outcome(state.ledger.total)}`] : []),
    "It runs on this machine. Requests go straight to Anthropic, not through Edgee.",
    "/reflex why · savings · on · suggest · off",
  ].join("\n");
}
