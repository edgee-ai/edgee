import { describe, expect, test } from "claude-code/testing";
import type { ReflexLedger } from "../types/index.d.ts";
import { mismatched, nothing, outcome, record, savedOf } from "../hooks/savings";

const OPUS = "claude-opus-5-6";
const SONNET = "claude-sonnet-5-6";
const HOUR = 3_600_000;
const usage = (model: string, read: number, written: number, output = 0) => ({
  model, input_tokens: 0, output_tokens: output, cache_read_input_tokens: read, cache_creation_input_tokens: written, ephemeral_5m_input_tokens: 0, ephemeral_1h_input_tokens: written,
});
const empty: ReflexLedger = { total: nothing(), turns: [] };
type Step = [string, number, number, number?, number?]; // model, read, written, output, at
const run = (own: string, steps: Step[]) =>
  steps.reduce((l, [model, read, written, output = 0, at = 0], i) => record(l, { id: `t${i}`, text: "" }, own, usage(model, read, written, output), at), empty);

describe("savings", () => {
  test("the session's own model saves nothing, even when its cache misses", () => {
    const { total } = run(OPUS, [[OPUS, 0, 40_000], [OPUS, 0, 41_000], [OPUS, 41_000, 100]]);
    expect(savedOf(total)).toBe(0);
    expect(outcome(total)).toBe("no difference");
  });

  test("a first turn on Sonnet saves the price difference", () => {
    const { total } = run(OPUS, [[SONNET, 0, 10_000, 1_000]]);
    // Opus 10k × $8 + 1k × $20 = 100,000 micro-dollars; Sonnet half.
    expect(total).toMatchObject({ cost: 50_000, prices: 50_000, rewrites: 0 });
  });

  test("a switch on a long conversation pays for the cache it rewrites", () => {
    const { total } = run(OPUS, [[OPUS, 0, 100_000], [SONNET, 0, 100_000, 100]]);
    // At the same tokens Opus looks twice as dear; in truth it would have read its cache.
    expect(Math.round(total.prices)).toBe(401_000);
    expect(Math.round(total.rewrites)).toBe(780_000);
    expect(outcome(total)).toMatch(/^cost ~\$0\.38 more/);
  });

  test("coming back, the session's model pays again for what it missed", () => {
    const { total, turns } = run(OPUS, [[OPUS, 0, 50_000], [SONNET, 0, 60_000], [OPUS, 50_000, 10_000], [OPUS, 60_000, 0]]);
    expect(Math.round(savedOf(turns[2]!.amounts))).toBe(-78_000);
    expect(savedOf(turns[3]!.amounts)).toBe(0);
    expect(total.requests).toBe(4);
  });

  test("an expired cache would have been rewritten without Reflex too", () => {
    const { turns } = run(OPUS, [[OPUS, 0, 100_000], [SONNET, 0, 100_000, 0, 2 * HOUR]]);
    expect(turns[1]!.amounts.rewrites).toBe(0);
  });

  test("a Sonnet session sent to Opus costs more", () => {
    expect(savedOf(run(SONNET, [[OPUS, 0, 10_000]]).total)).toBe(-40_000);
  });

  test("a turn answered by another model than the pick is flagged", () => {
    const answered = (...models: string[]) => models.reduce((l, m) => record(l, { id: "t", text: "", asked: "sonnet", effort: "low" }, OPUS, usage(m, 0, 10), 0), empty).turns[0]!;
    expect(mismatched(answered(SONNET, SONNET))).toBe(false);
    expect(mismatched(answered(SONNET, OPUS))).toBe(true);
    expect(answered(SONNET, OPUS).models).toEqual([SONNET, OPUS]);
  });

  test("models without a known price are counted, not priced", () => {
    for (const own of ["claude-opus-4-8", "claude-haiku-5-5", "claude-opus-5"]) {
      expect(run(own, [[SONNET, 0, 10_000]]).total).toEqual({ ...nothing(), requests: 1, unpriced: 1 });
    }
    expect(run("claude-opus-5-6[1m]", [[SONNET, 0, 10_000]]).total.unpriced).toBe(0);
    expect(run("opus", [["claude-sonnet-5-6-20261201", 0, 10_000]]).total.unpriced).toBe(0);
  });
});
