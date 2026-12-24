import type { RenderPropsOf } from "claude-code";
import { describe, expect, mock, test } from "claude-code/testing";

const PANE_PROPS = { title: "Edgee requests", isFocused: true, bodyColumns: 80, placement: "dock" } as unknown as RenderPropsOf["Pane"];

const BAND_PROPS = { hasSurvey: false, isWorking: false, maxRows: 10, bodyColumns: 120 } as unknown as RenderPropsOf["AbovePrompt"];

// Buttons are drawn only where clicks reach the mod.
const FULLSCREEN = { columns: 120, rows: 40, isFullscreen: true };

const MODELS = ["anthropic/claude-opus-5-5", "anthropic/claude-sonnet-5-5", "qwen/qwen3-coder-next", "qwen/qwen3-max"];

function text(value: unknown) {
  return { value: { content: [{ type: "text", text: JSON.stringify(value) }], isError: false } };
}

describe("edgee", () => {
  test("refreshes session savings, preserves unknown values, and marks failed refreshes stale", async ($, on) => {
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    const env: Record<string, string> = { EDGEE_SESSION_ID: "sess-1", EDGEE_CLI_PATH: "/edgee/bin/edgee", EDGEE_PROFILE: "dev" };
    on("env.get", ($, e) => ({ value: env[e.name] }));
    on("ui.render", { component: "AbovePrompt" }, ($, e) => $.ui.resolve(e).Box({ children: [] }));
    on("turn.complete", () => ({ text: "" }));
    const clock = mock.clock(on);
    mock.store(on);
    let payload: unknown = { total_cost: 6_250_000_000, total_token_cost_savings: 1_000_000_000, total_output_cost_savings: 250_000_000, estimated_routing_savings: 2_500_000_000 };
    let exitCode = 0;
    let calls = 0;
    on("process.run", ($, e) => {
      calls++;
      expect(e.argv).toEqual(["/edgee/bin/edgee", "--profile", "dev", "stats", "--json", "--launch-session", "sess-1"]);
      expect(e.init?.env).toEqual({ EDGEE_NO_UPDATE_CHECK: "1" });
      return { value: { exitCode, stdout: JSON.stringify(payload), stderr: "", isStdoutTruncated: false, isStderrTruncated: false } };
    });
    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    const band = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "AbovePrompt", props: BAND_PROPS });
    // Refreshes run in the background so they never delay a turn or a render.
    const settled = async (pattern: RegExp) => {
      for (let i = 0; i < 50; i++) {
        if (await band.find({ type: "Text", text: pattern })) return;
        await new Promise((resolve) => (globalThis as any).setTimeout(resolve, 5));
      }
      expect(await band.find({ type: "Text", text: pattern })).toBeDefined();
    };
    await settled(/compression \$1.25/);
    const pane = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "Pane", requestId: "edgee-requests", props: PANE_PROPS });
    expect(await pane.find({ type: "Text", text: /^\$1\.25$/ })).toBeDefined();
    expect(await pane.find({ type: "Text", text: /^\$2\.50$/ })).toBeDefined();
    expect(await pane.find({ type: "Text", text: /^\$3\.75$/ })).toBeDefined();
    expect(await pane.find({ type: "Text", text: /^\$6\.25$/ })).toBeDefined();
    expect(await pane.find({ type: "Text", text: /37.5% cost reduction/ })).toBeDefined();
    expect(await pane.find({ type: "Text", text: /^\s*37.5%\s*$/ })).toBeDefined();
    expect(await pane.find({ type: "Text", text: /12.5%/ })).toBeDefined();
    expect(await pane.find({ type: "Text", text: /25.0%/ })).toBeDefined();
    const ring = await pane.findAll({ type: "Text", text: /[\u2801-\u28ff]/ });
    expect([...new Set(ring.map(cell => cell.props.color))].sort()).toEqual(["#55B98A", "#60566B", "#B12ACB"]);

    expect(await band.find({ type: "Text", text: /saved ⇄ \$2.50 est. \/ compression \$1.25/ })).toBeDefined();

    // A turn refreshes shortly after it ends, once its usage has landed.
    const turn = async () => {
      await $.turn.complete({ reason: "answer", answer: "ok", durationMs: 1 } as any);
      await clock.advance(3_000);
    };

    // Updated snapshots replace the previous totals.
    payload = { total_token_cost_savings: 1_250_000_000, total_output_cost_savings: 250_000_000, estimated_routing_savings: 2_500_000_000 };
    await turn();
    await settled(/compression \$1.50/);
    exitCode = 1;
    await turn();
    await settled(/compression \$1.50 \(stale\)/);
    expect(await band.find({ type: "Text", text: /\(stale\)/ })).toBeDefined();

    exitCode = 0;
    // Without a reroute the routing estimate is null: compression alone still fills the ring.
    payload = { total_cost: 4_000_000_000, total_token_cost_savings: 0, total_output_cost_savings: 1_000_000_000, estimated_routing_savings: null };
    await turn();
    await settled(/saved ⇄ — est. \/ compression \$1.00/);
    expect(await pane.find({ type: "Text", text: /20.0% cost reduction/ })).toBeDefined();
    const compressionOnly = await pane.findAll({ type: "Text", text: /[\u2801-\u28ff]/ });
    expect([...new Set(compressionOnly.map(cell => cell.props.color))].sort()).toEqual(["#55B98A", "#60566B"]);

    payload = { total_token_cost_savings: 0, total_output_cost_savings: 0, estimated_routing_savings: null };
    await turn();
    await settled(/saved ⇄ — est. \/ compression \$0.00/);
    expect(await band.find({ type: "Text", text: /saved ⇄ — est. \/ compression \$0.00/ })).toBeDefined();
    payload = { total_token_cost_savings: 100, total_output_cost_savings: 0, estimated_routing_savings: 1 };
    await turn();
    await settled(/saved ⇄ <\$0.01 est. \/ compression <\$0.01/);
    expect(await band.find({ type: "Text", text: /saved ⇄ <\$0.01 est. \/ compression <\$0.01/ })).toBeDefined();
    payload = {};
    await turn();
    await settled(/saved ⇄ — est. \/ compression —/);
    expect(calls).toBe(7);
    // The last turn refreshes twice more for late usage; earlier turns' refreshes were replaced.
    const tick = () => new Promise((resolve) => (globalThis as any).setTimeout(resolve, 5));
    await clock.advance(12_000);
    for (let i = 0; i < 50 && calls < 8; i++) await tick();
    await clock.advance(45_000);
    for (let i = 0; i < 50 && calls < 9; i++) await tick();
    expect(calls).toBe(9);
    // Idle: no more refreshes.
    await clock.advance(3_600_000);
    for (let i = 0; i < 10; i++) await tick();
    expect(calls).toBe(9);
    await pane.unmount();
    await band.unmount();
  });

  test("reroutes the session through the Edgee MCP server and clears it", async ($, on) => {
    // Hooks registered here run after the mod and stub what Claude Code would answer.
    const calls: { tool: string; args: Record<string, unknown> }[] = [];
    let now = Date.UTC(2026, 9, 2, 10, 0);
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", ($, e) => ({ value: e.name === "EDGEE_SESSION_ID" ? "sess-1" : undefined }));
    on("clock.now", () => ({ value: now }));
    const statuses: unknown[] = [];
    on("ui.status", ($, e) => {
      statuses.push(e.text);
      return { value: undefined };
    });
    on("turn.complete", () => ({ text: "" }));
    on("mcp.call", ($, e) => {
      calls.push({ tool: e.tool, args: e.args });
      if (e.server !== "edgee") throw new Error(`unexpected server ${e.server}`);
      if (e.tool === "listSessionModels") return text({ models: MODELS });
      return text({ ok: true });
    });

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);

    const ambiguous = await $.command.run({ command: "edgee", args: "qwen" } as any);
    expect(ambiguous.text).toMatch(/matches 2 models/);

    const set = await $.command.run({ command: "edgee", args: "coder 30" } as any);
    expect(set.text).toMatch(/rerouted to qwen\/qwen3-coder-next for 30 min/);
    expect(calls.at(-1)).toEqual({
      tool: "setSessionReroute",
      args: { sessionId: "sess-1", targetModel: "qwen/qwen3-coder-next", durationMinutes: 30 },
    });
    expect((await $.command.run({ command: "edgee", args: "" } as any)).text).toMatch(/Rerouted to qwen\/qwen3-coder-next/);
    // The pane and the band show the reroute: no status line under the prompt too.
    expect(statuses).toEqual([]);

    // An effort between the model and the minutes pins the target's reasoning effort.
    // The harness wants a full command event; the mod reads only command and args.
    const run = (args: string) => $.command.run({ command: "edgee", args } as unknown as Parameters<typeof $.command.run>[0]);
    const pinned = await run("coder HIGH 30");
    expect(pinned.text).toMatch(/rerouted to qwen\/qwen3-coder-next at high effort for 30 min/);
    expect(calls.at(-1)).toEqual({
      tool: "setSessionReroute",
      args: { sessionId: "sess-1", targetModel: "qwen/qwen3-coder-next", durationMinutes: 30, effort: "high" },
    });
    expect((await run("")).text).toMatch(/Rerouted to qwen\/qwen3-coder-next \(high effort\)/);
    const callsBefore = calls.length;
    expect((await run("coder turbo 30")).text).toMatch(/Invalid effort "turbo"/);
    expect(calls.slice(callsBefore).map((c) => c.tool)).toEqual(["listSessionModels"]);

    // Past expiry, the reroute is gone.
    now += 31 * 60_000;
    await $.turn.complete({ reason: "answer", answer: "ok", durationMs: 1 } as any);
    expect((await $.command.run({ command: "edgee", args: "" } as any)).text).toMatch(/No reroute/);

    const cleared = await $.command.run({ command: "edgee", args: "off" } as any);
    expect(cleared.text).toMatch(/Reroute cleared/);
    expect(calls.at(-1)).toEqual({ tool: "clearSessionReroute", args: { sessionId: "sess-1" } });
  });

  test("lists models by provider, then by filter", async ($, on) => {
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", ($, e) => ({ value: e.name === "EDGEE_SESSION_ID" ? "sess-1" : undefined }));
    on("clock.now", () => ({ value: 0 }));
    on("ui.status", () => ({ value: undefined }));
    on("mcp.call", () => text({ models: MODELS }));

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    const all = await $.command.run({ command: "edgee", args: "list" } as any);
    expect(all.text).toMatch(/4 models available/);
    expect(all.text).toMatch(/qwen \(2\)/);
    const some = await $.command.run({ command: "edgee", args: "list sonnet" } as any);
    expect(some.text).toBe("  anthropic/claude-sonnet-5-5");
  });

  test("explains when the session was not launched through Edgee", async ($, on) => {
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", () => ({ value: undefined }));
    on("clock.now", () => ({ value: 0 }));
    on("ui.status", () => ({ value: undefined }));

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    const r = await $.command.run({ command: "edgee", args: "list" } as any);
    expect(r.text).toMatch(/Not running under Edgee/);
  });

  test("the pane lists each request and the model that served it", async ($, on) => {
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", ($, e) => ({ value: e.name === "EDGEE_SESSION_ID" ? "4eed308d-9830" : undefined }));
    on("clock.now", () => ({ value: Date.UTC(2026, 9, 2, 10, 0) }));
    on("ui.status", () => ({ value: undefined }));
    on("ui.open", () => ({ value: { isPlaced: true } }));
    on("mcp.call", () => text({ models: MODELS }));
    // The gateway may drop the provider: the pane finds it in the catalog.
    const served = ["claude-opus-5-5-20260101", "qwen3-coder-next"];
    on("turn.step", async function* ($, e) {
      return {
        turnId: e.turnId,
        index: e.index,
        answer: "",
        toolUses: [],
        stopReason: "end_turn",
        usage: { model: served[e.index], input_tokens: 1200, output_tokens: 300, cache_read_input_tokens: 40_000, cache_creation_input_tokens: 0 },
      } as any;
    });

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    const opened = await $.command.run({ command: "edgee", args: "panel" } as any);
    expect(opened.text).toMatch(/pane opened/);

    const ui = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "Pane", requestId: "edgee-requests", props: PANE_PROPS });
    expect(await ui.find({ type: "Text", text: /none yet/ })).toBeDefined();

    for (const index of [0, 1]) {
      const stream = $.turn.step({ turnId: "t1", index, model: "claude-opus-5-5[1m]", messageCount: 3 } as any);
      for await (const _ of stream);
    }
    // Tiles: requests, input, cached, output; then the cache-hit bar.
    for (const value of ["2", "2.4k", "80k", "600"]) {
      expect(await ui.find({ type: "Text", text: value })).toBeDefined();
    }
    expect(await ui.find({ type: "Text", text: / 97%/ })).toBeDefined();
    expect(await ui.find({ type: "Text", text: /^\s+1 req $/ })).toBeDefined();
    expect((await ui.findAll({ type: "Text", text: /^qwen\/qwen3-coder-next/ })).length).toBe(2); // served, timeline
    // Rerouted request: shows what Claude Code asked for. Same-model request: does not.
    expect((await ui.findAll({ type: "Text", text: /⇄ from claude-opus-5-5\[1m\]/ })).length).toBe(1);
    await ui.unmount();
  });

  test("the pane's selector filters and reroutes for 24 h", async ($, on) => {
    const calls: { tool: string; args: Record<string, unknown> }[] = [];
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", ($, e) => ({ value: e.name === "EDGEE_SESSION_ID" ? "sess-1" : undefined }));
    on("ui.status", () => ({ value: undefined }));
    on("ui.open", () => ({ value: { isPlaced: true } }));
    mock.clock(on, { now: Date.UTC(2026, 9, 2, 10, 0) }); // never advanced: no spinner frames, the test reads the first one
    let gate: Promise<void> = Promise.resolve();
    on("mcp.call", async ($, e) => {
      calls.push({ tool: e.tool, args: e.args });
      if (e.tool === "listSessionModels") return text({ models: MODELS });
      await gate;
      return text({ ok: true });
    });

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    await $.command.run({ command: "edgee", args: "panel" } as any);
    const ui = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "Pane", requestId: "edgee-requests", props: PANE_PROPS });

    // An empty filter offers Claude Code's choice, then providers to browse.
    const rows = async () => (await ui.findAll({ type: "Button" })).map((b) => b.props.key).filter((k) => String(k).startsWith("pick:"));
    // Opening the pane loads the models in the background: wait for them, across real ticks.
    for (let i = 0; i < 50 && (await rows()).length === 0; i++) {
      await new Promise((resolve) => (globalThis as unknown as { setTimeout(fn: () => void, ms: number): void }).setTimeout(() => resolve(undefined), 5));
    }
    expect(await rows()).toEqual(["pick:__off"]);
    await ui.press({ key: "provider:qwen" });
    expect((await ui.find({ type: "Input", key: "filter" }))?.props.value).toBe("qwen/");

    await ui.input({ key: "filter", text: "qwen", kind: "change" });
    expect(calls.at(-1)?.tool).toBe("listSessionModels"); // typing alone reroutes nothing
    // One row per match, newest first, Claude Code's choice pinned on top.
    expect(await rows()).toEqual(["pick:__off", "pick:qwen/qwen3-max", "pick:qwen/qwen3-coder-next"]);
    await ui.input({ key: "filter", text: "nope", kind: "change" });
    expect(await ui.find({ type: "Text", text: /no model matches "nope"/ })).toBeDefined();
    await ui.input({ key: "filter", text: "qwen", kind: "change" });

    // While the gateway applies a pick, the pane says so.
    let answer!: () => void;
    gate = new Promise<void>((resolve) => (answer = resolve));
    const picking = ui.press({ key: "pick:qwen/qwen3-max" });
    // Let the pick reach the gate: it crosses the host, so a real tick, not a microtask.
    await new Promise((resolve) => (globalThis as unknown as { setTimeout(fn: () => void, ms: number): void }).setTimeout(() => resolve(undefined), 10));
    expect(await ui.find({ type: "Text", text: /APPLYING/ })).toBeDefined();
    expect(await ui.find({ type: "Text", text: /Rerouting to/ })).toBeDefined();
    answer();
    await picking;
    expect(await ui.find({ type: "Text", text: /APPLYING/ })).toBeUndefined();
    expect(calls.at(-1)).toEqual({
      tool: "setSessionReroute",
      args: { sessionId: "sess-1", targetModel: "qwen/qwen3-max", durationMinutes: 1440 },
    });
    expect(await ui.find({ type: "Button", key: "for:60" })).toBeUndefined(); // a pane pick always lasts 24 h
    expect(await ui.find({ type: "Text", text: /⇄ REROUTED/ })).toBeDefined();
    expect(await ui.find({ type: "Text", text: /Session rerouted to qwen\/qwen3-max for 24 h/ })).toBeDefined();

    // Enter in the filter picks its first match.
    await ui.input({ key: "filter", text: "coder", kind: "submit" });
    expect(calls.at(-1)?.args).toMatchObject({ targetModel: "qwen/qwen3-coder-next" });

    await ui.press({ key: "pick:__off" });
    expect(calls.at(-1)?.tool).toBe("clearSessionReroute");
    expect(await ui.find({ type: "Text", text: /● DIRECT/ })).toBeDefined();
    expect(await ui.find({ type: "Text", text: /Reroute cleared/ })).toBeDefined();
    await ui.unmount();
  });

  test("starts minimized by default and opens the pane on request", async ($, on) => {
    const opens: { id: string; focus?: true; closeOnEscape?: true }[] = [];
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", ($, e) => ({ value: e.name === "EDGEE_SESSION_ID" ? "sess-1" : undefined }));
    on("clock.now", () => ({ value: 0 }));
    on("ui.status", () => ({ value: undefined }));
    on("mcp.call", () => text({ models: MODELS }));
    mock.store(on);
    on("ui.open", ($, e) => {
      opens.push({ id: e.id, focus: e.focus, closeOnEscape: e.closeOnEscape });
      return { value: { isPlaced: true } };
    });

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    expect(opens).toEqual([]);


    // Opened to take the keyboard, Esc folds it back into the line.
    await $.command.run({ command: "edgee", args: "panel" } as any);
    expect(opens.at(-1)).toEqual({ id: "edgee-requests", focus: true, closeOnEscape: true });

    // Restored without the keyboard, an Esc at the prompt leaves it be.
    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    expect(opens.at(-1)).toEqual({ id: "edgee-requests", focus: undefined, closeOnEscape: undefined });
  });

  test("retries the model list until the Edgee MCP server connects", async ($, on) => {
    let connected = false;
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", ($, e) => ({ value: e.name === "EDGEE_SESSION_ID" ? "sess-1" : undefined }));
    on("ui.status", () => ({ value: undefined }));
    on("ui.open", () => ({ value: { isPlaced: true } }));
    on("mcp.call", () => {
      if (!connected) throw new Error('no connected MCP tool "listSessionModels" on a server named "edgee"');
      return text({ models: MODELS });
    });
    const clock = mock.clock(on);

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    await $.command.run({ command: "edgee", args: "panel" } as any);
    const ui = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "Pane", requestId: "edgee-requests", props: PANE_PROPS });
    expect(await ui.find({ type: "Text", text: /Loading models/ })).toBeDefined();

    connected = true;
    await clock.advance(1_000);
    expect(await ui.find({ type: "Button", key: "pick:__off" })).toBeDefined();
    expect(await ui.find({ type: "Text", text: /MCP call failed/ })).toBeUndefined();
    await ui.unmount();
  });
  test("a tool error stops the model list retries until the next turn", async ($, on) => {
    let hasTraffic = false;
    let listCalls = 0;
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", ($, e) => ({ value: e.name === "EDGEE_SESSION_ID" ? "sess-1" : undefined }));
    on("ui.status", () => ({ value: undefined }));
    on("ui.open", () => ({ value: { isPlaced: true } }));
    on("turn.complete", () => ({ text: "" }));
    on("mcp.call", () => {
      listCalls++;
      if (!hasTraffic) return { value: { content: [{ type: "text", text: "Session has no gateway traffic yet; send a request first" }], isError: true } };
      return text({ models: MODELS });
    });
    const clock = mock.clock(on);

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    await $.command.run({ command: "edgee", args: "panel" } as any);
    const ui = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "Pane", requestId: "edgee-requests", props: PANE_PROPS });
    // The model list loads in the background: wait for its failure, across real ticks.
    for (let i = 0; i < 50 && !(await ui.find({ type: "Text", text: /no gateway traffic yet/ })); i++) {
      await new Promise((resolve) => (globalThis as any).setTimeout(resolve, 5));
    }
    expect(await ui.find({ type: "Text", text: /no gateway traffic yet/ })).toBeDefined();
    await clock.advance(30_000);
    expect(listCalls).toBe(1);

    hasTraffic = true;
    await $.turn.complete({ reason: "answer", answer: "ok", durationMs: 1 } as any);
    for (let i = 0; i < 50 && !(await ui.find({ type: "Button", key: "pick:__off" })); i++) {
      await new Promise((resolve) => (globalThis as any).setTimeout(resolve, 5));
    }
    expect(listCalls).toBe(2);
    expect(await ui.find({ type: "Button", key: "pick:__off" })).toBeDefined();
    await ui.unmount();
  });
  test("the line keeps the band other plugins draw above the prompt", async ($, on) => {
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", () => ({ value: undefined }));
    on("ui.status", () => ({ value: undefined }));
    // Another plugin's band beneath ours.
    on("ui.render", { component: "AbovePrompt" }, ($, e) => $.ui.resolve(e).Text({ children: "other plugin band" }));
    mock.store(on);

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    const band = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "AbovePrompt", props: BAND_PROPS });
    expect(await band.find({ type: "Text", text: /other plugin band/ })).toBeDefined();
    expect(await band.find({ type: "Text", text: /● direct/ })).toBeDefined();
    await band.unmount();
  });
  test("the pane minimizes to a line above the prompt and back, remembered across sessions", async ($, on) => {
    const opens: string[] = [];
    const closes: string[] = [];
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", ($, e) => ({ value: e.name === "EDGEE_SESSION_ID" ? "sess-1" : undefined }));
    on("clock.now", () => ({ value: Date.UTC(2026, 9, 2, 10, 0) }));
    on("ui.status", () => ({ value: undefined }));
    on("mcp.call", () => text({ models: MODELS }));
    on("ui.open", ($, e) => {
      opens.push(e.id);
      return { value: { isPlaced: true } };
    });
    on("ui.close", ($, e) => {
      closes.push(e.id);
      return { value: undefined };
    });
    on("ui.render", { component: "AbovePrompt" }, ($, e) => $.ui.resolve(e).Box({ children: [] })); // the band without the mod: empty
    mock.store(on);

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    expect(opens).toEqual([]);
    await $.command.run({ command: "edgee", args: "panel" } as any);
    expect(opens).toEqual(["edgee-requests"]);
    const band = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "AbovePrompt", props: BAND_PROPS, viewport: FULLSCREEN });
    expect(await band.find({ type: "Text", text: /Edgee/ })).toBeUndefined(); // the pane is open: no line

    const pane = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "Pane", requestId: "edgee-requests", props: PANE_PROPS, viewport: FULLSCREEN });
    await pane.press({ key: "minimize" });
    expect(closes).toEqual(["edgee-requests"]);
    expect(await band.find({ type: "Text", text: /● direct/ })).toBeDefined();
    expect(await band.find({ type: "Button", key: "expand" })).toBeDefined();

    // A new session starts minimized: no pane, the line instead.
    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    expect(opens).toEqual(["edgee-requests"]);
    expect(await band.find({ type: "Text", text: /● direct/ })).toBeDefined();

    await band.press({ key: "expand" });
    expect(opens).toEqual(["edgee-requests", "edgee-requests"]);
    expect(await band.find({ type: "Text", text: /Edgee/ })).toBeUndefined();
    await pane.unmount();
    await band.unmount();
  });
  test("a /clear keeps the line, or reopens the pane, from the stored choice", async ($, on) => {
    const opens: { id: string; focus?: true }[] = [];
    on("session.start", ($, e) => ({ cwd: e.cwd }));
    on("command.register", ($, e) => ({ value: { command: e.name } }));
    on("env.get", ($, e) => ({ value: e.name === "EDGEE_SESSION_ID" ? "sess-1" : undefined }));
    const clock = mock.clock(on);
    on("ui.status", () => ({ value: undefined }));
    on("mcp.call", () => text({ models: MODELS }));
    on("ui.open", ($, e) => {
      opens.push({ id: e.id, focus: e.focus });
      return { value: { isPlaced: true } };
    });
    on("ui.close", () => ({ value: undefined }));
    on("ui.render", { component: "AbovePrompt" }, ($, e) => $.ui.resolve(e).Box({ children: [] }));
    mock.store(on);
    // A /clear goes on under a new session with empty state and no session.start.
    let cleared = false;
    on("state.get", { plugin: "edgee", key: "minimized" } as any, ($, e, next) => (cleared ? { value: { value: undefined, version: 0 } } : next(e)));
    on("state.set", { plugin: "edgee", key: "minimized" } as any, ($, e, next) => ((cleared = false), next(e)));

    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    const band = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "AbovePrompt", props: BAND_PROPS, viewport: FULLSCREEN });
    expect(await band.find({ type: "Text", text: /● direct/ })).toBeDefined();

    cleared = true;
    const after = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "AbovePrompt", props: BAND_PROPS, viewport: FULLSCREEN });
    expect(await after.find({ type: "Text", text: /● direct/ })).toBeDefined();
    expect(opens).toEqual([]);

    // Left expanded, the pane comes back once, without taking the keyboard.
    await $.command.run({ command: "edgee", args: "panel" } as any);
    cleared = true;
    const expanded = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "AbovePrompt", props: BAND_PROPS, viewport: FULLSCREEN });
    await clock.advance(0);
    expect(opens).toEqual([{ id: "edgee-requests", focus: true }, { id: "edgee-requests", focus: undefined }]);
    expect(await expanded.find({ type: "Text", text: /Edgee/ })).toBeUndefined();
    expect(cleared).toBe(false);
    await band.unmount();
    await after.unmount();
    await expanded.unmount();
  });

  // Annotation mode: the session's MCP calls, what listSessionTurns answers per turn (`rows`: its request id,
  // and whatever else the API sends), and a band to answer on. `reflex`, when given, answers for Reflex on this
  // machine (launch's proxy): the answers for the message the body names, or null while it loads.
  async function annotating(
    $: any,
    on: any,
    env: Record<string, string> = { EDGEE_SESSION_ID: "sess-1", EDGEE_ANNOTATE: "1" },
    reflex?: (body: any) => unknown,
  ) {
    if (reflex) {
      env = { ...env, EDGEE_REFLEX_SOCKET: "/tmp/edgee-reflex-x/reflex.sock" };
      on("http.fetch", async ($: any, e: any) => {
        if (e.url === "http://reflex/v1/annotate") return { value: { status: 200, ok: true, headers: {}, text: e.init.body } };
        if (e.url === "http://reflex/v1/page") return { value: { status: 404, ok: false, headers: {}, text: "{}" } };
        const answers = await reflex(JSON.parse(e.init.body));
        return answers
          ? { value: { status: 200, ok: true, headers: {}, text: JSON.stringify({ run: "run-1", answers }) } }
          : { value: { status: 503, ok: false, headers: {}, text: '{"detail":"Reflex is loading"}' } };
      });
    }
    const saved: Record<string, unknown>[] = [];
    const listed: string[][] = [];
    const rows: Record<string, unknown> = {};
    const closed: string[] = [];
    const toasts: string[] = [];
    // `listing.rows` reshapes what listSessionTurns answers; `listing.during` runs while it answers.
    const listing: { rows?: (rows: any[]) => any[]; during?: () => Promise<void> } = {};
    on("session.start", ($: any, e: any) => ({ cwd: e.cwd }));
    on("command.register", ($: any, e: any) => ({ value: { command: e.name } }));
    on("env.get", ($: any, e: any) => ({ value: env[e.name] }));
    on("ui.render", { component: "AbovePrompt" }, ($: any, e: any) => $.ui.resolve(e).Box({ children: [] }));
    on("ui.open", () => ({ value: { isPlaced: true } }));
    on("ui.close", ($: any, e: any) => { closed.push(e.id); return { value: undefined }; });
    on("ui.toast", ($: any, e: any) => { toasts.push(e.text); return { value: undefined }; });
    on("turn.start", ($: any, e: any) => ({ turnId: e.turnId }));
    on("turn.complete", () => ({ text: "" }));
    on("mcp.call", async ($: any, e: any) => {
      if (e.tool === "annotateTurn") {
        saved.push(e.args);
        return text({ annotation: {} });
      }
      if (e.tool === "listSessionTurns") {
        listed.push(e.args.turnStarts);
        const during = listing.during;
        listing.during = undefined;
        await during?.();
        const answered = e.args.turnStarts.map((at: string, i: number) => ({ turnStartedAt: at, ...(rows[i] ?? {}) }));
        return text({ turns: listing.rows ? listing.rows(answered) : answered });
      }
      return text({ models: [] });
    });
    const clock = mock.clock(on);
    mock.store(on);
    await $.session.start({ surface: "terminal", isInteractive: true, cwd: "/work" } as any);
    const band = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "AbovePrompt", props: BAND_PROPS });
    const settle = async () => {
      for (let i = 0; i < 20; i++) await new Promise((resolve) => (globalThis as any).setTimeout(resolve, 2));
    };
    const turn = async (turnId: string, aborted = false) => {
      await $.turn.start({ text: "work", turnId } as any);
      await $.turn.complete({ reason: aborted ? "aborted" : "answer", isAborted: aborted, turnId, answer: "ok", durationMs: 1 } as any);
    };
    return { saved, listed, rows, closed, toasts, listing, clock, band, settle, turn };
  }

  test("an answer given while the request ids are matched is kept", async ($, on) => {
    const { saved, rows, listing, clock, band, settle, turn } = await annotating($, on);
    rows[0] = { requestId: "req-1" };
    await turn("t1");
    // The developer answers the difficulty while listSessionTurns is out: the match then writes the request
    // id without putting back the state it read before the answer.
    listing.during = () => band.press({ key: "annot:tier:t1:low" });
    await clock.advance(3_000);
    await settle();
    expect(saved.at(-1)).toMatchObject({ tier: "low" });
    expect(await band.find({ type: "Text", text: /How hard was the last turn/ })).toBeUndefined();
    expect(await band.find({ type: "Text", text: /Kind of work for the last turn/ })).toBeDefined();
    // And what the match wrote landed too: the next answer carries its request id.
    await band.press({ key: "annot:task_type:t1:debugging" });
    expect(saved.at(-1)).toMatchObject({ taskType: "debugging", requestId: "req-1" });
    await band.unmount();
  });

  test("request ids go to the turn they name, whatever the order", async ($, on) => {
    const { saved, rows, listing, clock, band, settle, turn } = await annotating($, on);
    await turn("t1");
    await clock.advance(1);
    await turn("t2");
    rows[0] = { requestId: "req-1" };
    rows[1] = { requestId: "req-2" };
    // The API answers t2's row only, then both in reverse: by position, t1 would take t2's request id.
    listing.rows = (answered) => answered.slice(1);
    await clock.advance(3_000);
    await settle();
    listing.rows = (answered) => [...answered].reverse();
    await clock.advance(12_000);
    await settle();
    await band.press({ key: "annot-skip:t2" }); // t2's message's reaction to t1
    await band.press({ key: "annot:tier:t2:low" });
    expect(saved.at(-1)).toMatchObject({ tier: "low", requestId: "req-2" });
    await band.unmount();
  });

  test("the kind of work's choices stay put once asked, and each band answer says what it saved", async ($, on) => {
    // Reflex answers only once the question is up (a slow model).
    let answer = () => {};
    const late = new Promise<void>((resolve) => (answer = resolve));
    const { saved, toasts, band, settle, turn } = await annotating($, on, undefined, async () => {
      await late;
      return { capability: { tier: "high", confidence: 0.8 }, task_type: { choice: "data" } };
    });
    await turn("t1");
    await settle();
    await band.press({ key: "annot:tier:t1:high" });
    expect(toasts.at(-1)).toBe("Saved: difficulty → high · /edgee annotate to change");
    const keys = async () => (await band.findAll({ type: "Button" })).map((b: any) => `${b.props.hotkey}:${b.key}`);
    const asked = await keys();
    expect(asked).toContain("1:annot:task_type:t1:code_review");
    // Reflex's label arrives and proposes another kind of work: the choices and their keys do not move.
    answer();
    await settle();
    expect(await keys()).toEqual(asked);
    await band.press({ key: "annot:task_type:t1:debugging" });
    expect(saved.at(-1)).toMatchObject({ taskType: "debugging" });
    expect(toasts.at(-1)).toBe("Saved: kind of work → debugging · /edgee annotate to change");
    await band.unmount();
  });

  test("annotation mode asks about each turn with Reflex's suggestions and saves the answers", async ($, on) => {
    // The proxy labels the first message alone, and a follow-up with its reaction to the turn before.
    let labelled = 0;
    const { saved, listed, rows, clock, band, settle, turn } = await annotating($, on, undefined, () =>
      labelled++
        ? { capability: { tier: "low", confidence: 0.9 }, reaction_context: { choice: "refinement" } }
        : { capability: { tier: "medium", confidence: 0.7 }, task_type: { choice: "debugging" } },
    );
    rows[0] = { requestId: "req-1" };
    await turn("t1");
    await clock.advance(3_000);
    await settle();
    expect(listed.at(-1)?.length).toBe(1);
    expect(await band.find({ type: "Text", text: /How hard was the last turn/ })).toBeDefined();
    expect(await band.find({ type: "Text", text: /medium \(Reflex\)/ })).toBeDefined();

    await band.press({ key: "annot:tier:t1:high" });
    expect(saved.at(-1)).toMatchObject({ sessionId: "sess-1", requestId: "req-1", tier: "high",
      suggested: { tier: { value: "medium", source: "reflex" } } });
    expect(await band.find({ type: "Text", text: /Kind of work for the last turn/ })).toBeDefined();
    // The suggestion first, marked, then the usual kinds of work ("other" only when proposed), then more…
    expect(await band.find({ type: "Text", text: /debugging \(Reflex\)/ })).toBeDefined();
    for (const key of ["annot:task_type:t1:debugging", "annot:task_type:t1:code_review", "annot:task_type:t1:testing", "annot-change:t1"]) {
      expect(await band.find({ type: "Button", key })).toBeDefined();
    }
    expect(await band.find({ type: "Button", key: "annot:task_type:t1:other" })).toBeUndefined();
    await band.press({ key: "annot:task_type:t1:debugging" });
    expect(saved.at(-1)).toMatchObject({ taskType: "debugging", suggested: { task_type: { value: "debugging", source: "reflex" } } });
    expect(await band.find({ type: "Text", text: /How hard|Kind of work/ })).toBeUndefined();

    // The next message: the band asks what it says about the turn before, with Reflex's reaction.
    rows[1] = { requestId: "req-2" };
    await $.turn.start({ text: "now style it", turnId: "t2" } as any);
    await clock.advance(3_000);
    await settle();
    expect(await band.find({ type: "Text", text: /about the turn before/ })).toBeDefined();
    expect(await band.find({ type: "Text", text: /refinement \(Reflex\)/ })).toBeDefined();
    await band.press({ key: "annot:reaction:t2:correction" });
    expect(saved.at(-1)).toMatchObject({ requestId: "req-2", reaction: "correction",
      suggested: { reaction: { value: "refinement", source: "reflex" } } });
    expect(saved.at(-1)).not.toHaveProperty("tier");

    // 0 skips the question.
    await $.turn.complete({ reason: "answer", isAborted: false, turnId: "t2", answer: "ok", durationMs: 1 } as any);
    await band.press({ key: "annot-skip:t2" });
    expect(await band.find({ type: "Text", text: /Kind of work for the last turn/ })).toBeDefined();
    // No suggestion for t2: the kind of work the developer picked before comes first.
    expect(await band.find({ type: "Button", key: "annot:task_type:t2:debugging" })).toBeDefined();
    expect(saved.length).toBe(3);
    await band.unmount();
  });

  test("Reflex on this machine suggests at once and its label goes with the answers", async ($, on) => {
    const fetched: any[] = [];
    let reflexReady = true;
    on("http.fetch", ($: any, e: any) => {
      if (e.url === "http://reflex/v1/annotate") return { value: { status: 200, ok: true, headers: {}, text: e.init.body } };
      fetched.push(e);
      if (!reflexReady) return { value: { status: 503, ok: false, headers: {}, text: '{"detail":"Reflex is loading"}' } };
      const answers = {
        capability: { tier: "high", confidence: 0.83 },
        task_type: { choice: "backend", probabilities: { backend: 0.5, debugging: 0.3, data: 0.1, other: 0.05, testing: 0.05 } },
      };
      return { value: { status: 200, ok: true, headers: {}, text: JSON.stringify({ run: "run-1", answers }) } };
    });
    const { saved, rows, clock, band, settle, turn } = await annotating($, on, {
      EDGEE_SESSION_ID: "sess-1", EDGEE_ANNOTATE: "1", EDGEE_REFLEX_SOCKET: "/tmp/edgee-reflex-x/reflex.sock",
    });
    await turn("t1");
    await settle();
    // Read over the session's socket as the message was sent: the proxy labelled it on its way to the gateway.
    expect(fetched[0]).toMatchObject({ url: "http://reflex/v1/turn", init: { method: "POST", socketPath: "/tmp/edgee-reflex-x/reflex.sock" } });
    // The mod claims its own turn: the proxy tells two turns with the same message apart.
    expect(JSON.parse(fetched[0].init.body)).toEqual({ text: "work", turnId: "t1" });
    expect(await band.find({ type: "Text", text: /high \(Reflex\)/ })).toBeDefined();

    // listSessionTurns' rows also carry the gateway's labels: they are not suggestions and do not replace it.
    rows[0] = { requestId: "req-1", labels: { labeller: "org-labeller", tier: "low", taskType: "question" } };
    await clock.advance(3_000);
    await settle();
    expect(await band.find({ type: "Text", text: /high \(Reflex\)/ })).toBeDefined();
    await band.press({ key: "annot:tier:t1:medium" });
    expect(saved.at(-1)).toMatchObject({ tier: "medium", requestId: "req-1",
      suggested: { tier: { value: "high", source: "reflex" } },
      reflex: { tier: "high", confidence: 0.83, taskType: "backend", run: "run-1" } });
    expect((saved.at(-1) as any).reflex).not.toHaveProperty("taskTypes");
    // Its three likeliest kinds of work on 1-3, best first, then more… on 4.
    expect(await band.find({ type: "Text", text: /backend \(Reflex\)/ })).toBeDefined();
    for (const [key, hotkey] of [["annot:task_type:t1:backend", "1"], ["annot:task_type:t1:debugging", "2"], ["annot:task_type:t1:data", "3"], ["annot-change:t1", "4"]]) {
      expect(await band.find({ type: "Button", key })).toMatchObject({ props: { hotkey } });
    }
    await band.press({ key: "annot:task_type:t1:debugging" });
    expect(saved.at(-1)).toMatchObject({ taskType: "debugging", suggested: { task_type: { value: "backend", source: "reflex" } } });

    // Still loading: no suggestion at all, and the gateway's labels do not stand in.
    reflexReady = false;
    rows[1] = { requestId: "req-2", labels: { labeller: "org-labeller", tier: "low", taskType: "question" } };
    await turn("t2");
    await clock.advance(3_000);
    await settle();
    await band.press({ key: "annot-skip:t2" }); // its message's reaction to t1 (t1's open questions went with it)
    expect(await band.find({ type: "Text", text: /How hard was the last turn/ })).toBeDefined();
    expect(await band.find({ type: "Text", text: /\(Reflex\)|org-labeller/ })).toBeUndefined();
    await band.press({ key: "annot:tier:t2:low" });
    expect(saved.at(-1)).toMatchObject({ tier: "low", requestId: "req-2" });
    expect(saved.at(-1)).not.toHaveProperty("reflex");
    expect(saved.at(-1)).not.toHaveProperty("suggested");
    await band.unmount();
  });

  test("the proxy's request id names the turn over the one matched by time", async ($, on) => {
    on("http.fetch", ($: any, e: any) => {
      const body = JSON.parse(e.init.body);
      if (e.url === "http://reflex/v1/turn/request") {
        return { value: { status: 200, ok: true, headers: {}, text: JSON.stringify({ requestId: `req-proxy-${body.turnId}` }) } };
      }
      const answers = { capability: { tier: "high", confidence: 0.83 } };
      return { value: { status: 200, ok: true, headers: {}, text: JSON.stringify({ run: "run-1", answers }) } };
    });
    const { saved, rows, clock, band, settle, turn } = await annotating($, on, {
      EDGEE_SESSION_ID: "sess-1", EDGEE_ANNOTATE: "1", EDGEE_REFLEX_SOCKET: "/tmp/edgee-reflex-x/reflex.sock",
    });
    await turn("t1");
    await settle();
    // A quick follow-up's row, matched by time, can be the wrong turn's.
    rows[0] = { requestId: "req-by-time" };
    await clock.advance(3_000);
    await settle();
    await band.press({ key: "annot:tier:t1:medium" });
    expect(saved.at(-1)).toMatchObject({ tier: "medium", requestId: "req-proxy-t1" });
    await band.unmount();
  });

  test("Reflex on this machine suggests a follow-up's reaction", async ($, on) => {
    const asked: any[] = [];
    on("http.fetch", ($: any, e: any) => {
      const body = JSON.parse(e.init.body);
      if (e.url !== "http://reflex/v1/turn") return { value: { status: 404, ok: false, headers: {}, text: "{}" } };
      asked.push(body);
      // The proxy read the exchange from the request: a follow-up's label carries its reaction.
      const answers: any = { capability: { tier: "low", confidence: 0.9 }, task_type: { choice: "testing" } };
      if (body.text !== "add a login page") answers.reaction_context = { choice: "refinement" };
      return { value: { status: 200, ok: true, headers: {}, text: JSON.stringify({ run: "run-2", answers }) } };
    });
    const { saved, band, settle } = await annotating($, on, {
      EDGEE_SESSION_ID: "sess-1", EDGEE_ANNOTATE: "1", EDGEE_REFLEX_SOCKET: "/tmp/edgee-reflex-x/reflex.sock",
    });
    await $.turn.start({ text: "add a login page", turnId: "t1" } as any);
    await $.turn.complete({ reason: "answer", isAborted: false, turnId: "t1", answer: "I added /login with a form.", durationMs: 1 } as any);
    await $.turn.start({ text: "make the button bigger", turnId: "t2" } as any);
    await settle();
    // Only the message goes to the socket: the proxy has the exchange before it.
    expect(asked).toEqual([{ text: "add a login page", turnId: "t1" }, { text: "make the button bigger", turnId: "t2" }]);
    expect(await band.find({ type: "Text", text: /refinement \(Reflex\)/ })).toBeDefined();
    await band.press({ key: "annot:reaction:t2:refinement" });
    expect(saved.at(-1)).toMatchObject({ reaction: "refinement",
      suggested: { reaction: { value: "refinement", source: "reflex" } },
      reflex: { tier: "low", taskType: "testing", reaction: "refinement", run: "run-2" } });

    await band.unmount();
  });

  test("an interrupted turn is saved as such, and its follow-up's reaction is not guessed", async ($, on) => {
    const { saved, band, turn } = await annotating($, on);
    await turn("t1", true);
    for (let i = 0; i < 20 && saved.length === 0; i++) await new Promise((resolve) => (globalThis as any).setTimeout(resolve, 2));
    expect(saved[0]).toMatchObject({ sessionId: "sess-1", aborted: true });
    expect(saved[0]).not.toHaveProperty("tier");
    await $.turn.start({ text: "no, the other file", turnId: "t2" } as any);
    expect(await band.find({ type: "Text", text: /about the turn before/ })).toBeDefined();
    expect(await band.find({ type: "Text", text: /correction \(/ })).toBeUndefined();
    await band.unmount();
  });

  test("the annotation page's answers land in the band, which stays quiet while the page is in view", async ($, on) => {
    const pushed: any[] = [];
    const url = "http://127.0.0.1:4000/_edgee/annotate/secret";
    let heard: any = { url, inView: false, answers: {} };
    on("http.fetch", ($: any, e: any) => {
      if (e.url !== "http://reflex/v1/page") return { value: { status: 404, ok: false, headers: {}, text: "{}" } };
      pushed.push(JSON.parse(e.init.body));
      const said = heard;
      heard = { ...heard, answers: {} }; // each answer is told once
      return { value: { status: 200, ok: true, headers: {}, text: JSON.stringify(said) } };
    });
    const { saved, clock, band, settle, turn } = await annotating($, on, {
      EDGEE_SESSION_ID: "sess-1", EDGEE_ANNOTATE: "1", EDGEE_REFLEX_SOCKET: "/tmp/edgee-reflex-x/reflex.sock",
    });
    await turn("t1");
    await settle();
    expect(pushed.some((p) => p.reply?.turnId === "t1" && p.reply.text === "ok")).toBe(true);
    expect(pushed.at(-1).turns[0]).toMatchObject({ turnId: "t1", ended: true, answers: {} });
    expect(await band.find({ type: "Text", text: /How hard was the last turn/ })).toBeDefined();

    // Answered on the page, which saved it: the band moves on and does not save it again.
    heard = { url, inView: false, answers: { t1: { tier: "high" } } };
    await clock.advance(2_000);
    await settle();
    expect(await band.find({ type: "Text", text: /Kind of work for the last turn/ })).toBeDefined();
    expect(saved.length).toBe(0);

    // In view, the page asks; out of view, the band asks again.
    heard = { url, inView: true, answers: {} };
    await clock.advance(2_000);
    await settle();
    expect(await band.find({ type: "Text", text: /Kind of work for the last turn/ })).toBeUndefined();
    heard = { url, inView: false, answers: {} };
    await clock.advance(2_000);
    await settle();
    // An answer on the band goes to the page, with the page's own.
    await band.press({ key: "annot:task_type:t1:testing" });
    await settle();
    expect(pushed.at(-1).turns[0].answers).toEqual({ tier: "high", task_type: "testing" });
    expect(saved.length).toBe(1);

    const reply = await $.command.run({ command: "edgee", args: "annotate" } as any);
    expect(reply.text).toContain(`In your browser: ${url}`);
    await band.unmount();
  });

  test("annotation stays off unless launched with it or switched on", async ($, on) => {
    const { saved, listed, clock, band, settle, turn } = await annotating($, on, { EDGEE_SESSION_ID: "sess-1" });
    await turn("t1");
    await clock.advance(60_000);
    await settle();
    expect(await band.find({ type: "Text", text: /How hard/ })).toBeUndefined();
    expect(listed.length + saved.length).toBe(0);

    const reply = await $.command.run({ command: "edgee", args: "annotate on" } as any);
    expect(reply.text).toMatch(/Reflex's suggestions need `EDGEE_ANNOTATE=1 edgee launch claude`/);
    await turn("t2");
    expect(await band.find({ type: "Text", text: /How hard/ })).toBeDefined();
    await $.command.run({ command: "edgee", args: "annotate off" } as any);
    expect(await band.find({ type: "Text", text: /How hard/ })).toBeUndefined();
    await band.unmount();
  });

  test("annotate off tells launch's proxy to stop marking requests annotated", async ($, on) => {
    const annotate: boolean[] = [];
    const turns: string[] = [];
    on("http.fetch", ($: any, e: any) => {
      const body = JSON.parse(e.init.body);
      if (e.url === "http://reflex/v1/annotate") {
        annotate.push(body.on);
        return { value: { status: 200, ok: true, headers: {}, text: JSON.stringify({ on: body.on }) } };
      }
      if (e.url === "http://reflex/v1/turn") turns.push(body.turnId);
      return { value: { status: 404, ok: false, headers: {}, text: "{}" } };
    });
    const { band, settle, turn } = await annotating($, on, {
      EDGEE_SESSION_ID: "sess-1", EDGEE_ANNOTATE: "1", EDGEE_REFLEX_SOCKET: "/tmp/edgee-reflex-x/reflex.sock",
    });
    await settle();
    expect(annotate).toEqual([true]); // at start, the session's own setting
    await turn("t1");
    await settle();
    const off = await $.command.run({ command: "edgee", args: "annotate off" } as any);
    expect(off.text).toBe("Annotation off for this session.");
    expect(annotate).toEqual([true, false]);
    await turn("t2");
    await settle();
    expect(turns).toEqual(["t1"]); // off: the mod asks for no label either
    await $.command.run({ command: "edgee", args: "annotate on" } as any);
    expect(annotate).toEqual([true, false, true]);
    await band.unmount();
  });

  test("the annotation pane lists the turns and fixes an answer with a picker", async ($, on) => {
    const { saved, rows, closed, clock, band, settle, turn } = await annotating($, on, undefined, () => ({
      capability: { tier: "medium", confidence: 0.7 },
      task_type: { choice: "debugging" },
    }));
    rows[0] = { requestId: "req-1" };
    await turn("t1");
    await clock.advance(3_000);
    await settle();
    // "change…" on the kind of work opens the pane on that turn.
    await band.press({ key: "annot-skip:t1" });
    await band.press({ key: "annot-change:t1" });
    const pane = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "Pane", requestId: "edgee-annotate", props: PANE_PROPS });
    expect(await pane.find({ type: "Text", text: /0\/1 turns answered/ })).toBeDefined();
    expect(await pane.find({ type: "Select", key: "annot-select:reaction:t1" })).toBeUndefined(); // a first message reacts to nothing
    expect(await pane.find({ type: "Text", text: /Enter saves and goes back to the prompt/ })).toBeDefined();
    await $.ui.select({ plugin: "edgee", key: "annot-select:task_type:t1", value: "frontend" });
    expect(saved.at(-1)).toMatchObject({ taskType: "frontend", suggested: { task_type: { value: "debugging", source: "reflex" } } });
    // Opened for that one question, the pane closes on the pick.
    expect(closed).toEqual(["edgee-annotate"]);
    await pane.unmount();
    // Reopened with /edgee annotate, it shows the saved answer and stays open after a pick.
    await $.command.run({ command: "edgee", args: "annotate" } as any);
    const review = await $.ui.mount({ plugin: "edgee", surface: "terminal", component: "Pane", requestId: "edgee-annotate", props: PANE_PROPS });
    expect(await review.find({ type: "Text", text: /1\/1 turns answered/ })).toBeDefined();
    expect(await review.find({ type: "Text", text: /✓ you: frontend/ })).toBeDefined();
    expect(await review.find({ type: "Text", text: /Tab next question · Esc back to the prompt/ })).toBeDefined();
    await $.ui.select({ plugin: "edgee", key: "annot-select:tier:t1", value: "high" });
    expect(saved.at(-1)).toMatchObject({ tier: "high" });
    expect(closed).toEqual(["edgee-annotate"]); // no second close
    await review.unmount();
    await band.unmount();
  });
});
