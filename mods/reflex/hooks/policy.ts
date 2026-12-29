// Which model and effort a turn gets, from Reflex's label. Pure: no `$`, no clock.
//
// - The tier picks both from TARGETS. Changing the effort keeps the prompt cache, so it always
//   applies. Changing the model does not: each model has its own cache.
// - Up to Opus: at once. Quality comes before the cache.
// - Down to Sonnet: once what it saves covers what reading the conversation there costs more than
//   staying. Free on a first turn, cheap while Sonnet's cache is warm, dear on a long
//   conversation Sonnet never read. Meanwhile Opus answers at the lower effort.

import type { ReflexCache, ReflexDecision, ReflexLabel, ReflexModel, ReflexRoute, ReflexState, ReflexTier } from "../types/index.d.ts";

export const TIERS: readonly ReflexTier[] = ["low", "medium", "high", "max"];

export const TARGETS: Record<ReflexTier, ReflexRoute> = {
  low: { model: "sonnet", effort: "low" },
  medium: { model: "sonnet", effort: "high" },
  high: { model: "opus", effort: "high" },
  max: { model: "opus", effort: "max" },
};

// List prices in dollars per million tokens, so tokens × price is micro-dollars. On a Claude plan
// they stand for how fast each model uses the plan up.
export const PRICES: Record<ReflexModel, { input: number; output: number; read: number }> = {
  sonnet: { input: 2, output: 10, read: 0.1 },
  opus: { input: 4, output: 20, read: 0.2 },
};

export const HOUR = 3_600_000;
export const FIVE_MINUTES = 300_000;

// A cache write costs twice the input price for an hour, 1.25 times for five minutes.
export const writePrice = (model: ReflexModel, ttlMs: number) => PRICES[model].input * (ttlMs >= HOUR ? 2 : 1.25);

// How sure Reflex must be that a message needs more, or no more, than the turn before.
const SURE = 0.6;
// How sure of the reaction to the turn before.
export const SURE_OF_REACTION = 0.5;
// A follow-up this short ("yes, do it") says nothing of the work it sets off.
const SHORT_WORDS = 4;

export type Usage = {
  input_tokens: number;
  output_tokens: number;
  cache_read_input_tokens: number;
  cache_creation_input_tokens: number;
  ephemeral_5m_input_tokens?: number;
  ephemeral_1h_input_tokens?: number;
};

export function initial(): ReflexState {
  return { mode: "auto", context: 0, caches: {}, credit: 0, lastSaving: 0, turns: {}, switches: 0 };
}

export function modelOf(id: string | null | undefined): ReflexModel | undefined {
  if (!id) return undefined;
  if (/opus/i.test(id)) return "opus";
  if (/sonnet/i.test(id)) return "sonnet";
  return undefined;
}

const rank = (tier: ReflexTier) => TIERS.indexOf(tier);
const higher = (a: ReflexTier, b: ReflexTier) => (rank(a) >= rank(b) ? a : b);

const sum = (values: readonly number[]) => values.reduce((a, b) => a + b, 0);

// How likely the message needs `tier` or more, and `tier` or less.
export const atLeast = (label: ReflexLabel, tier: ReflexTier) => sum(label.levels.slice(rank(tier)));
export const atMost = (label: ReflexLabel, tier: ReflexTier) => sum(label.levels.slice(0, rank(tier) + 1));

// As far from `base` toward the label's tier as Reflex is sure of: a message at 54% `max` that is
// 90% `high` or more is `high`. `base` itself when it is not sure of any move.
function sureTier(label: ReflexLabel, base: ReflexTier): ReflexTier {
  if (rank(label.tier) > rank(base)) {
    const between = TIERS.slice(rank(base) + 1, rank(label.tier) + 1).reverse();
    return between.find((t) => atLeast(label, t) >= SURE) ?? base;
  }
  const between = TIERS.slice(rank(label.tier), rank(base));
  return between.find((t) => atMost(label, t) >= SURE) ?? base;
}

// What reading the conversation costs on `model` now: what its cache holds, then the rest written.
function promptCost(model: ReflexModel, context: number, cache: ReflexCache | undefined, now: number, ttlMs: number): number {
  const warm = cache && now - cache.at < cache.ttlMs ? Math.min(cache.tokens, context) : 0;
  return warm * PRICES[model].read + (context - warm) * writePrice(model, ttlMs);
}

// What a response would have cost less on Sonnet than on Opus.
export function savingOf(usage: Usage): number {
  const ttl = ttlOf(usage) ?? HOUR;
  const cost = (model: ReflexModel) =>
    usage.input_tokens * PRICES[model].input +
    usage.output_tokens * PRICES[model].output +
    usage.cache_read_input_tokens * PRICES[model].read +
    usage.cache_creation_input_tokens * writePrice(model, ttl);
  return cost("opus") - cost("sonnet");
}

// The lifetime a response's cache writes asked for, when it names one.
export function ttlOf(usage: Usage): number | undefined {
  if (usage.ephemeral_1h_input_tokens) return HOUR;
  if (usage.ephemeral_5m_input_tokens) return FIVE_MINUTES;
  return undefined;
}

// A message made only of tags is the agent's own notice (a background task ended), not a request.
export function isNotice(text: string): boolean {
  const t = text.trim();
  return t === "" || /^<([a-z][\w-]*)[^>]*>[\s\S]*<\/[a-z][\w-]*>$/i.test(t);
}

// The turn's tier, and why; none keeps the turn before's.
function tierOf(state: ReflexState, text: string, label: ReflexLabel, current: ReflexModel): { tier?: ReflexTier; reason: string } {
  const before = state.tier;
  // Before a first decision, the session's own model stands for the tier it suits.
  const base = before ?? (current === "opus" ? "high" : "medium");
  if (before && label.reaction === "correction") {
    // It fell short: one tier up, to high at most (max is for work Reflex itself finds that hard).
    const up = higher(before, TIERS[Math.min(rank(before) + 1, rank("high"))] ?? before);
    return { tier: higher(up, label.tier), reason: "you corrected the last turn: a tier up" };
  }
  const sure = sureTier(label, base);
  if (sure === base && label.tier !== base) return { tier: before, reason: `maybe ${label.tier}, not sure enough to move` };
  if (before && rank(sure) < rank(before)) {
    const short = text.trim().split(/\s+/).length <= SHORT_WORDS && label.reaction !== "new_task" && label.reaction !== "question";
    if (label.reaction === "approval" || short) return { tier: before, reason: "carries on the last turn's work" };
  }
  return { tier: sure, reason: sure === label.tier ? `${sure} complexity` : `${sure} complexity, maybe ${label.tier}` };
}

export function decide(state: ReflexState, ask: { text: string; label: ReflexLabel | null; session: ReflexModel; now: number }): ReflexDecision {
  const current = state.serving ?? ask.session;
  const kept = (reason: string): ReflexDecision => ({ tier: state.tier, route: state.route, reason });
  if (isNotice(ask.text)) return kept("no new request: same model");
  if (!ask.label) return kept("no answer from Reflex: same model");
  const { tier, reason } = tierOf(state, ask.text, ask.label, current);
  if (!tier) return kept(reason);

  const target = TARGETS[tier];
  if (target.model === current) return { tier, route: target, reason };
  if (target.model === "opus") return { tier, route: target, reason, switched: true };

  const ttl = state.caches[current]?.ttlMs ?? HOUR;
  const premium =
    promptCost("sonnet", state.context, state.caches.sonnet, ask.now, ttl) -
    promptCost("opus", state.context, state.caches.opus, ask.now, ttl);
  if (premium <= state.credit + state.lastSaving) return { tier, route: target, reason, switched: true };
  return {
    tier,
    route: { model: "opus", effort: target.effort },
    reason: `${reason}; staying on Opus while its cache is worth more than the switch`,
    waiting: true,
  };
}

// The state once `decision` starts turn `id`. `applied` is false when it is only a suggestion.
export function started(state: ReflexState, id: string, decision: ReflexDecision, applied: boolean): ReflexState {
  const route = applied ? decision.route : undefined;
  const settled = decision.switched || (decision.route?.model === "opus" && !decision.waiting);
  return {
    ...state,
    tier: decision.tier,
    route,
    decision,
    credit: applied && settled ? 0 : state.credit,
    switches: state.switches + (applied && decision.switched ? 1 : 0),
    turn: { id, route, saving: 0, waiting: applied && decision.waiting === true },
  };
}

// The state once a request of the current turn was answered by `model`.
export function answered(state: ReflexState, model: ReflexModel | undefined, usage: Usage, now: number): ReflexState {
  const tokens = usage.input_tokens + usage.cache_read_input_tokens + usage.cache_creation_input_tokens;
  const next: ReflexState = {
    ...state,
    context: tokens + usage.output_tokens,
    turn: state.turn && { ...state.turn, saving: state.turn.saving + savingOf(usage) },
  };
  if (!model) return next;
  const ttlMs = ttlOf(usage) ?? state.caches[model]?.ttlMs ?? HOUR;
  return { ...next, serving: model, caches: { ...state.caches, [model]: { tokens, at: now, ttlMs } } };
}

// The state once the current turn ended.
export function ended(state: ReflexState, reply: string): ReflexState {
  const { turn } = state;
  if (!turn) return { ...state, reply };
  const model = state.serving;
  return {
    ...state,
    reply,
    lastSaving: turn.saving,
    credit: turn.waiting ? state.credit + turn.saving : state.credit,
    turns: model ? { ...state.turns, [model]: (state.turns[model] ?? 0) + 1 } : state.turns,
  };
}
