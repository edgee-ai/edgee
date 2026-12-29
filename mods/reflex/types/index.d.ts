export type ReflexTier = "low" | "medium" | "high" | "max";
export type ReflexModel = "sonnet" | "opus";
export type ReflexEffort = "low" | "medium" | "high" | "xhigh" | "max";
export type ReflexRoute = { model: ReflexModel; effort: ReflexEffort };

// Reflex's answer on one message. `levels`: how likely each tier is, lowest first.
export type ReflexLabel = {
  tier: ReflexTier;
  levels: readonly number[];
  task?: string;
  reaction?: string;
};

// What a model's prompt cache holds of the conversation, as its last response reported it.
export type ReflexCache = { tokens: number; at: number; ttlMs: number };

export type ReflexDecision = {
  tier?: ReflexTier; // none: nothing decided yet, the session's own model and effort stay
  route?: ReflexRoute;
  reason: string;
  waiting?: boolean; // Sonnet would do, but moving there costs more than it saves for now
  switched?: boolean;
};

// Micro-dollars at list prices: see hooks/savings.ts.
export type ReflexSavings = {
  cost: number; // what the priced requests cost
  prices: number; // the same tokens on the session's model, less that
  rewrites: number; // the part of `prices` the session's own cache would have spared
  requests: number;
  unpriced: number; // of `requests`: left out of the amounts
};

// `asked` is what Reflex picked; `models` the ids the API's responses named, in order of use.
export type ReflexTurnRow = {
  id: string;
  text: string;
  asked?: ReflexModel;
  effort?: string;
  models: string[];
  amounts: ReflexSavings;
};

export type ReflexLedger = {
  total: ReflexSavings;
  turns: ReflexTurnRow[];
  base?: ReflexModel; // the session's own model
  cache?: ReflexCache; // what its cache would hold, had it answered everything
  away?: boolean; // another model answered last
};

export type ReflexState = {
  mode: "auto" | "suggest" | "off";
  paused?: string; // why routing stopped by itself, until /reflex on
  session?: string; // the session's own model, as last seen: another one means the person picked it
  tier?: ReflexTier; // the last turn's
  route?: ReflexRoute; // the last one applied
  serving?: ReflexModel; // the model that answered last
  context: number; // the conversation's tokens, as of the last response
  caches: Partial<Record<ReflexModel, ReflexCache>>;
  credit: number; // micro-dollars Sonnet would have saved over the turns that waited for it
  lastSaving: number; // the same, over the last turn alone
  turn?: { id: string; route?: ReflexRoute; saving: number; waiting: boolean };
  ledger?: ReflexLedger;
  previous?: string; // the last message and its answer: what a reaction is judged on
  reply?: string;
  label?: ReflexLabel;
  decision?: ReflexDecision;
  turns: Partial<Record<ReflexModel, number>>;
  switches: number;
};

declare module "claude-code" {
  interface PluginState {
    "reflex": { state: ReflexState; past: ReflexSavings };
  }
}
