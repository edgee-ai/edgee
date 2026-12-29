import type { RenderPropsOf } from "claude-code";
import { describe, expect, mock, test } from "claude-code/testing";

const BAND_PROPS = { hasSurvey: false, isWorking: false, maxRows: 10, bodyColumns: 120 } as unknown as RenderPropsOf["AbovePrompt"];
const SOCKET = "/tmp/reflex/daemon.sock";

const answers = (tier: string, probabilities: number[], reaction?: string) => ({
  run: "reflex-code",
  answers: {
    capability: { tier, confidence: 0.9, probabilities },
    task_type: { choice: "frontend", confidence: 0.8 },
    ...(reaction ? { reaction_context: { choice: reaction, confidence: 0.9 } } : {}),
  },
});
const LOW = answers("low", [0.9, 0.1, 0, 0]);
const HIGH = answers("high", [0, 0.1, 0.8, 0.1]);

// A session whose requests are recorded, `reflex` answering each label (null: not ready).
async function session($: any, on: any, reflex: (body: any) => unknown, model = "claude-opus-5-6", past: Record<string, any> = {}) {
  const sent: { model: string; effort?: string }[] = [];
  const asked: any[] = [];
  const running = { model };
  on("session.start", ($: any, e: any) => ({ cwd: e.cwd }));
  on("session.model", () => ({ value: running.model }));
  on("session.id", () => ({ value: "s1" }));
  on("ui.open", () => ({ value: { isPlaced: true } }));
  on("command.register", ($: any, e: any) => ({ value: { command: e.name } }));
  on("env.get", ($: any, e: any) => ({ value: e.name === "EDGEE_REFLEX_DAEMON" ? SOCKET : undefined }));
  on("ui.render", { component: "AbovePrompt" }, ($: any, e: any) => $.ui.resolve(e).Box({ children: [] }));
  on("turn.start", ($: any, e: any) => ({ turnId: e.turnId }));
  on("turn.complete", () => ({ text: "" }));
  mock.clock(on);
  mock.store(on, past);
  on("http.fetch", ($: any, e: any) => {
    expect(e.url).toBe("http://reflex/v1/label");
    expect(e.init.socketPath).toBe(SOCKET);
    asked.push(JSON.parse(e.init.body));
    const body = reflex(asked.at(-1));
    return { value: body ? { status: 200, ok: true, headers: {}, text: JSON.stringify(body) } : { status: 503, ok: false, headers: {}, text: "{}" } };
  });
  on("turn.step", async function* ($: any, e: any) {
    sent.push({ model: e.model, effort: e.effort });
    const usage = { model: /sonnet/.test(e.model) ? "claude-sonnet-5-6" : e.model, input_tokens: 2, output_tokens: 100, cache_read_input_tokens: 0, cache_creation_input_tokens: 30_000 };
    return { turnId: e.turnId, index: e.index, answer: "Done.", toolUses: [], stopReason: "end_turn", usage };
  });
  await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" });
  const turn = async (id: string, text: string, { steps = 1, agentId, reason = "answer" }: { steps?: number; agentId?: string; reason?: string } = {}) => {
    await $.turn.start({ turnId: id, text, ...(agentId ? { agentId } : {}) });
    for (let index = 0; index < steps; index++) {
      for await (const _ of $.turn.step({ turnId: id, index, model: running.model, effort: "medium", messageCount: 1, ...(agentId ? { agentId } : {}) }));
    }
    await $.turn.complete({ turnId: id, reason, answer: "Done.", durationMs: 1, ...(agentId ? { agentId } : {}) });
  };
  const say = async (args: string) => (await $.command.run({ command: "reflex", args })).text as string;
  return { sent, asked, running, turn, say };
}

describe("reflex", () => {
  test("a turn's every request takes the model and effort Reflex's label calls for", async ($, on) => {
    const { sent, asked, turn, say } = await session($, on, (b) => (b.text.startsWith("redesign") ? HIGH : LOW));
    await turn("t1", "make the button a little bigger please", { steps: 3 });
    expect(sent).toEqual(Array(3).fill({ model: "sonnet", effort: "low" }));
    await turn("t2", "redesign the whole payment retry flow");
    // The session's own Opus, by its own id.
    expect(sent[3]).toEqual({ model: "claude-opus-5-6", effort: "high" });
    expect(asked[0]).toEqual({ text: "make the button a little bigger please" });
    expect(asked[1]).toEqual({ text: "redesign the whole payment retry flow", previous: "make the button a little bigger please", reply: "Done." });
    expect(await say("why")).toMatch(/Picked: Opus, high effort/);
    expect(await say("")).toMatch(/Sonnet 1, Opus 1 · model switches: 2/);
  });

  test("the savings pane compares with the session's model, and past sessions add up", async ($, on) => {
    const { turn, say } = await session($, on, () => LOW, "claude-opus-5-6", { "savings:s0:1": { cost: 1e6, prices: 1.2e6, rewrites: 0.2e6, requests: 3, unpriced: 0 } });
    const pane = await $.ui.mount({ plugin: "reflex", surface: "terminal", component: "Pane", requestId: "reflex-savings", props: { isFocused: true, bodyColumns: 100 } as any });
    await turn("t1", "make the button a little bigger please");
    // 2 in, 100 out, 30k written for five minutes: $0.076 on Sonnet, twice that on Opus.
    expect(await say("savings")).toMatch(/This session: saved ~\$0\.08 \(50%\)/);
    expect(await pane.find({ type: "Text", text: /all on claude-opus-5-6/ })).toBeDefined();
    expect(await pane.find({ type: "Text", text: /make the button a little bigger/ })).toBeDefined();
    expect(await pane.find({ type: "Text", text: /✓ claude-sonnet-5-6/ })).toBeDefined();
    expect(await pane.find({ type: "Text", text: /saved ~\$1\.08/ })).toBeDefined();
    await pane.unmount();
  });

  test("without an answer from Reflex, requests go as Claude Code made them", async ($, on) => {
    const { sent, turn } = await session($, on, () => null);
    await turn("t1", "make the button a little bigger please");
    expect(sent).toEqual([{ model: "claude-opus-5-6", effort: "medium" }]);
  });

  test("subagents keep their model and are not read", async ($, on) => {
    const { sent, asked, turn } = await session($, on, () => LOW);
    await turn("a1", "search the repository for it", { agentId: "agent-1" });
    expect(sent).toEqual([{ model: "claude-opus-5-6", effort: "medium" }]);
    expect(asked.length).toBe(0);
  });

  test("a model the person picks pauses Reflex until /reflex on", async ($, on) => {
    const { sent, running, turn, say } = await session($, on, () => LOW);
    running.model = "claude-opus-5-5";
    expect(await say("why")).toMatch(/paused: the session's model is now claude-opus-5-5/);
    await turn("t1", "make the button a little bigger please");
    expect(sent.at(-1)).toEqual({ model: running.model, effort: "medium" });
    expect(await say("why")).toMatch(/paused: the session's model/);
    await say("on");
    await turn("t2", "make the button a little bigger please");
    expect(sent.at(-1)).toEqual({ model: "sonnet", effort: "low" });
  });

  test("a failed request to a model Reflex picked gives the session its own back", async ($, on) => {
    const { sent, turn, say } = await session($, on, () => LOW);
    await turn("t1", "make the button a little bigger please", { reason: "error" });
    expect(await say("why")).toMatch(/last request to Sonnet failed/);
    await turn("t2", "make the button a little bigger please");
    expect(sent.at(-1)).toEqual({ model: "claude-opus-5-6", effort: "medium" });
  });

  test("suggest shows the pick and changes nothing; off is silent; another model is left alone", async ($, on) => {
    const { sent, asked, running, turn, say } = await session($, on, () => LOW);
    const band = await $.ui.mount({ plugin: "reflex", surface: "terminal", component: "AbovePrompt", props: BAND_PROPS });
    await say("suggest");
    await turn("t1", "make the button a little bigger please");
    expect(sent.at(-1)).toEqual({ model: "claude-opus-5-6", effort: "medium" });
    expect(await band.find({ type: "Text", text: /would pick Sonnet, low effort/ })).toBeDefined();
    expect(await band.find({ type: "Text", text: /low · frontend/ })).toBeDefined();
    await say("off");
    await turn("t2", "make the button a little bigger please");
    expect(asked.length).toBe(1);
    expect(await band.find({ type: "Text", text: /Reflex/ })).toBe(undefined);
    await say("on");
    running.model = "claude-haiku-5-5";
    await say("on");
    await turn("t3", "make the button a little bigger please");
    expect(sent.at(-1)).toEqual({ model: "claude-haiku-5-5", effort: "medium" });
    await band.unmount();
  });
});
