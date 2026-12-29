// What Reflex's picks cost, next to the session's own model answering everything. Pure.
//
// Two amounts, in micro-dollars at list prices:
//
// - `prices`: the tokens served, at the session model's prices less at the served model's. This is
//   how Edgee's console estimates routing savings.
// - `rewrites`: what `prices` overstates. A switch writes the conversation into another cache; the
//   session's model would have read it from its own. That cache is followed here as if the model
//   had never been left.
//
// Saved = prices - rewrites; below zero, Reflex cost more. Output is taken as served: how much the
// session's model would have written, at its own effort, cannot be known.

import type { ReflexLedger, ReflexSavings, ReflexTurnRow } from "../types/index.d.ts";
import { FIVE_MINUTES, modelOf, PRICES, ttlOf, writePrice } from "./policy";
import type { Usage } from "./policy";

// Turns the pane can show.
const KEPT_TURNS = 50;

export const nothing = (): ReflexSavings => ({ cost: 0, prices: 0, rewrites: 0, requests: 0, unpriced: 0 });

export const savedOf = (s: ReflexSavings) => s.prices - s.rewrites;

export function add(a: ReflexSavings, b: ReflexSavings): ReflexSavings {
  return {
    cost: a.cost + b.cost,
    prices: a.prices + b.prices,
    rewrites: a.rewrites + b.rewrites,
    requests: a.requests + b.requests,
    unpriced: a.unpriced + b.unpriced,
  };
}

// The price family of a model id. PRICES holds for the 5.5 and 5.6 models, and for the bare
// aliases that name the latest: any other version is left unpriced.
function priced(id: string) {
  return /(^|[./-])(opus|sonnet)(-5-[56])?(-\d{8})?(\[1m\])?$/i.test(id) ? modelOf(id) : undefined;
}

type Asked = Omit<ReflexTurnRow, "models" | "amounts">;

// True when the API answered a request of this turn with another model than Reflex picked.
export const mismatched = (row: ReflexTurnRow) => row.asked !== undefined && row.models.some((id) => modelOf(id) !== row.asked);

// Adds a request of `turn` to the ledger. `own` is the session's own model.
export function record(
  ledger: ReflexLedger,
  turn: Asked,
  own: string,
  usage: Usage & { model: string },
  now: number,
): ReflexLedger {
  const base = priced(own);
  const served = priced(usage.model);
  if (!base || !served) return into(ledger, turn, usage.model, { ...nothing(), requests: 1, unpriced: 1 });

  // Another session model: its cache is not the one followed so far.
  const same = ledger.base === base;
  const cache = same ? ledger.cache : undefined;
  const away = same && ledger.away;

  const { input_tokens: input, output_tokens: output, cache_read_input_tokens: read, cache_creation_input_tokens: written } = usage;
  const ttlMs = ttlOf(usage) ?? cache?.ttlMs ?? FIVE_MINUTES;
  const cost = (model: typeof base, reads: number, writes: number) =>
    input * PRICES[model].input + output * PRICES[model].output + reads * PRICES[model].read + writes * writePrice(model, ttlMs);

  // While the session's model answers and was not left, what it read is what it would have read.
  const cached = read + written;
  const warm = cache && now - cache.at < cache.ttlMs ? cache.tokens : 0;
  const wouldRead = served === base && !away ? read : Math.min(cached, Math.max(read, warm));

  const actual = cost(served, read, written);
  const samePrompt = cost(base, read, written);
  const amounts: ReflexSavings = {
    cost: actual,
    prices: samePrompt - actual,
    rewrites: samePrompt - cost(base, wouldRead, cached - wouldRead),
    requests: 1,
    unpriced: 0,
  };
  return {
    ...into(ledger, turn, usage.model, amounts),
    base,
    away: served !== base,
    cache: { tokens: cached, at: now, ttlMs },
  };
}

function into(ledger: ReflexLedger, turn: Asked, model: string, amounts: ReflexSavings): ReflexLedger {
  const last = ledger.turns.at(-1);
  const turns =
    last?.id === turn.id
      ? [...ledger.turns.slice(0, -1), { ...last, models: last.models.includes(model) ? last.models : [...last.models, model], amounts: add(last.amounts, amounts) }]
      : [...ledger.turns, { ...turn, models: [model], amounts }].slice(-KEPT_TURNS);
  return { ...ledger, total: add(ledger.total, amounts), turns };
}

// "$1.23"; four decimals under a cent, so that a small turn is not zero.
export function dollars(micros: number): string {
  const value = Math.abs(micros) / 1e6;
  return `$${value.toFixed(value > 0 && value < 0.01 ? 4 : 2)}`;
}

// "saved ~$1.23 (31%)" or "cost ~$0.02 more (4%)".
export function outcome(s: ReflexSavings): string {
  const saved = savedOf(s);
  const without = s.cost + saved;
  const share = without > 0 ? ` (${Math.round((Math.abs(saved) / without) * 100)}%)` : "";
  if (Math.abs(saved) < 50) return "no difference";
  return saved > 0 ? `saved ~${dollars(saved)}${share}` : `cost ~${dollars(saved)} more${share}`;
}
