import { describe, expect, test } from "claude-code/testing";
import type { ReflexLabel, ReflexState, ReflexTier } from "../types/index.d.ts";
import { answered, decide, ended, HOUR, initial, isNotice, modelOf, savingOf, started } from "../hooks/policy";

const NOW = 1_800_000_000_000;
const SURE_LEVELS: Record<ReflexTier, number[]> = { low: [0.9, 0.1, 0, 0], medium: [0.1, 0.8, 0.1, 0], high: [0, 0.1, 0.8, 0.1], max: [0, 0, 0.1, 0.9] };
const label = (tier: ReflexTier, more: Partial<ReflexLabel> = {}): ReflexLabel => ({ tier, levels: SURE_LEVELS[tier], ...more });
const on = (state: Partial<ReflexState>, l: ReflexLabel | null, text = "please do this piece of work now", session: "opus" | "sonnet" = "opus") =>
  decide({ ...initial(), ...state }, { text, label: l, session, now: NOW });
const usage = (read: number, write: number, output: number) => ({ input_tokens: 0, output_tokens: output, cache_read_input_tokens: read, cache_creation_input_tokens: write, ephemeral_1h_input_tokens: write });

// A long Opus conversation whose cache is warm.
const LONG: Partial<ReflexState> = { tier: "high", serving: "opus", context: 100_000, caches: { opus: { tokens: 100_000, at: NOW - 60_000, ttlMs: HOUR } } };

describe("policy", () => {
  test("a first turn takes the tier's model and effort", () => {
    expect(on({}, label("low")).route).toEqual({ model: "sonnet", effort: "low" });
    expect(on({}, label("medium")).route).toEqual({ model: "sonnet", effort: "high" });
    expect(on({}, label("high")).route).toEqual({ model: "opus", effort: "high" });
    expect(on({}, label("max")).route).toEqual({ model: "opus", effort: "max" });
    expect(on({}, label("high"), undefined, "sonnet").route?.model).toBe("opus");
  });

  test("an unsure label, or none, keeps what was there", () => {
    expect(on({}, null).route).toBe(undefined);
    expect(on({}, label("low", { levels: [0.4, 0.15, 0.4, 0.05] })).route).toBe(undefined);
    const route = { model: "sonnet", effort: "high" } as const;
    expect(on({ tier: "medium", serving: "sonnet", route }, label("high", { levels: [0.2, 0.25, 0.5, 0.05] })).route).toEqual(route);
  });

  test("a move goes as far as Reflex is sure", () => {
    // 54% max, 95% high or more.
    expect(on({ tier: "low", serving: "sonnet" }, label("max", { levels: [0, 0.05, 0.41, 0.54] })).tier).toBe("high");
    // 50% low, 85% medium or less.
    expect(on({ tier: "max", serving: "opus" }, label("low", { levels: [0.5, 0.35, 0.1, 0.05] })).tier).toBe("medium");
  });

  test("moving up is immediate, whatever the conversation's length", () => {
    const d = on({ ...LONG, tier: "low", serving: "sonnet" }, label("high"));
    expect(d.route).toEqual({ model: "opus", effort: "high" });
    expect(d.switched).toBe(true);
  });

  test("a long conversation stays on Opus at the lower effort, until the savings pay the switch", () => {
    let state: ReflexState = { ...initial(), ...LONG };
    let turns = 0;
    for (; turns < 50; turns++) {
      const d = decide(state, { text: "please do this piece of work now", label: label("low"), session: "opus", now: NOW });
      if (d.route?.model === "sonnet") break;
      expect(d.route).toEqual({ model: "opus", effort: "low" });
      expect(d.waiting).toBe(true);
      state = started(state, `t${turns}`, d, true);
      for (let i = 0; i < 5; i++) state = answered(state, "opus", usage(100_000, 500, 500), NOW);
      state = ended(state, "ok");
    }
    expect(turns).toBeGreaterThan(1);
    expect(turns).toBeLessThan(10);
  });

  test("Sonnet's warm cache, or Opus's cold one, makes the move cheap", () => {
    const sonnet = { tokens: 99_000, at: NOW - 60_000, ttlMs: HOUR };
    expect(on({ ...LONG, lastSaving: 5_000, caches: { ...LONG.caches, sonnet } }, label("low")).route?.model).toBe("sonnet");
    expect(on({ ...LONG, caches: { opus: { tokens: 100_000, at: NOW - 2 * HOUR, ttlMs: HOUR } } }, label("low")).route?.model).toBe("sonnet");
  });

  test("an approval or a short follow-up carries on the last turn's work", () => {
    expect(on({ tier: "max", serving: "opus" }, label("low", { reaction: "approval" }), "that plan looks right to me, go ahead").tier).toBe("max");
    expect(on({ tier: "high", serving: "opus" }, label("low"), "yes, do it").tier).toBe("high");
    expect(on({ tier: "high", serving: "opus" }, label("low", { reaction: "new_task" }), "fix the typo").tier).toBe("low");
    // An approval that also asks for hard work is that work.
    expect(on({ tier: "low", serving: "sonnet" }, label("high", { reaction: "approval" })).tier).toBe("high");
  });

  test("a correction goes a tier up, to high at most", () => {
    const correction = label("low", { reaction: "correction" });
    expect(on({ tier: "medium", serving: "sonnet" }, correction).route).toEqual({ model: "opus", effort: "high" });
    expect(on({ tier: "low", serving: "sonnet" }, correction).tier).toBe("medium");
    expect(on({ tier: "high", serving: "opus" }, correction).tier).toBe("high");
    expect(on({ tier: "max", serving: "opus" }, correction).tier).toBe("max");
  });

  test("a notice is not a request", () => {
    expect(isNotice("")).toBe(true);
    expect(isNotice("<task-notification>\n<status>done</status>\n</task-notification>")).toBe(true);
    expect(isNotice("<b>why</b> is this bold?")).toBe(false);
  });

  test("a suggestion changes no route and counts no switch", () => {
    const state = started(initial(), "t", on({}, label("low")), false);
    expect(state.route).toBe(undefined);
    expect(state.turn?.route).toBe(undefined);
    expect(state.switches).toBe(0);
  });

  test("reads model ids and aliases, and prices a response", () => {
    expect(modelOf("claude-opus-5-6[1m]")).toBe("opus");
    expect(modelOf("sonnet")).toBe("sonnet");
    expect(modelOf("claude-haiku-5-5")).toBe(undefined);
    // Read 1M: $0.20 vs $0.10. Output 1M: $20 vs $10.
    expect(Math.round(savingOf(usage(1_000_000, 0, 1_000_000)))).toBe(10_100_000);
  });
});
