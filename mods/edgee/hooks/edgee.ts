// Edgee Model: pick the model that serves this session through the Edgee
// gateway, using the session reroute tools of the Edgee MCP server that
// `edgee launch claude` injects.
//
//   /edgee                    show the active reroute
//   /edgee list [filter]      models this session's API key can use
//   /edgee <model> [effort] [minutes]  reroute the session, optionally pinning its reasoning effort (default 60 minutes, max 1440)
//   /edgee off                route normally again
//   /edgee panel              open and focus the side pane: a model selector, each API request and the model that served it
//   /edgee minimize           fold the pane into one line above the prompt (its [–] and Esc do too; the line's [+] unfolds it)
//   /edgee annotate [on|off]  open the annotation pane (and give the annotation page's address), or switch annotation mode for this session
//
// Annotation mode (`EDGEE_ANNOTATE=1 edgee launch claude`): after each turn the band asks how hard the
// turn was and its kind of work, and after each message what it says about the turn before,
// showing what Reflex, on this machine, said. A digit answers while the prompt is empty; the
// answers go to the Edgee API as ground truth for Reflex.
//
// It also reports the session's name, repo, commits and pull requests (session-metadata.ts).

import { update } from "claude-code";
import type { EngineInterface, On, RenderElement, TextProps, BoxProps, TurnStepInput, TurnStepResult } from "claude-code";
import type { EdgeeAnnotatedTurn, EdgeeAnnotation, EdgeeAnnotationField, EdgeeModelTotals, EdgeePicker, EdgeeRequest, EdgeeReflexLabel, EdgeeReroute, EdgeeSavings, EdgeeSuggestion, EdgeeSurvey } from "../types/index.d.ts";
import { onTurnComplete, onTurnStart, onTurnStep, registerSessionMetadata } from "./session-metadata";

type $ = EngineInterface;
type Elements = ReturnType<$["ui"]["resolve"]>;

const SERVER = "edgee";
const COMMAND = "edgee";
const DEFAULT_MINUTES = 60;
const PANE_MINUTES = 1440; // a pick in the pane lasts the longest reroute the gateway allows
const MAX_MINUTES = 1440;
// The reasoning efforts setSessionReroute accepts; the gateway also checks the target model supports it.
const EFFORTS = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
const LIST_LIMIT = 40;
const PANE = "edgee-requests";
const RECENT = 30;
const OFF = "__off"; // the selector's "no reroute" option
const CATALOG_ATTEMPTS = 20;
const CATALOG_RETRY_MS = 1_000;
const ROWS = 8; // model rows under the filter; past that, typing narrows
const SUGGESTED_PROVIDERS = 8; // provider chips shown on an empty filter
const SPINNER = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_MS = 80;

// Held by the host, so they survive a hot reload of this file.
const reroute = { plugin: "edgee", key: "reroute" } as const;
const requests = { plugin: "edgee", key: "requests" } as const; // the last RECENT requests
const models = { plugin: "edgee", key: "models" } as const; // session totals per served model
const catalog = { plugin: "edgee", key: "catalog" } as const; // models the selector offers
const picker = { plugin: "edgee", key: "picker" } as const; // the selector's filter, duration and last notice
const minimized = { plugin: "edgee", key: "minimized" } as const; // the pane folded into a line above the prompt
const savings = { plugin: "edgee", key: "savings" } as const;
let refreshingSavings = false;
let restoringPane = false; // a /clear's pane reopen is under way
let savingsPending = false; // a refresh was asked for while one ran: run once more after it
let savingsRound = 0; // bumped by each turn: an older turn's scheduled refreshes skip
// Usage reaches the analytics store in batches, after the request: refresh a
// few times once a turn ends, then stop. An idle session costs no query.
const SAVINGS_DELAYS_MS = [3_000, 15_000, 60_000];
// Start minimized by default; remember an explicit choice across sessions.
const MINIMIZED_KEY = "minimized";
const TASK_TYPE_COUNTS_KEY = "taskTypeCounts"; // how often the developer picked each kind of work, across sessions
const KIND_OF_WORK_CHOICES = 3; // the kinds of work the band offers on keys, before "more…"

// Annotation mode: the gateway's vocabularies, so an answer compares with a label as is.
const annotation = { plugin: "edgee", key: "annotation" } as const;
// `reflexLabel` (per turn id): Reflex on this machine's label for the turn's message, written once by the
// turn.start that read it from launch's proxy. Kept out of `annotation`, which other events rewrite whole: a dispatch reads the
// state as it stood when it began, so merging a late answer into `annotation` would undo another event's write.
const ANNOTATE_PANE = "edgee-annotate";
const TIERS = ["low", "medium", "high", "max"];
const TASK_TYPES = ["code_review", "debugging", "testing", "documentation", "question", "frontend", "backend", "data", "infrastructure", "refactoring", "other"];
const REACTIONS = ["approval", "refinement", "correction", "abandon", "question", "new_task", "other"];
const KEPT_TURNS = 50;
const PANE_TURNS = 12;
const MAX_REPLY = 20_000; // characters of the agent's reply the annotation page shows
const MOD_VERSION = "edgee-mod/annotate-1";
// A turn's request id is known once its first request completes and its usage row is written.
const REQUEST_ID_DELAYS_MS = [3_000, 15_000, 60_000];
let requestIdsRound = 0;
// How often the band hears from the annotation page while it has a question to ask.
const PAGE_SYNC_MS = 2_000;
let pageRound = 0;

export function register(on: On) {
  registerSessionMetadata(on);

  on("session.start", async ($, e, next) => {
    const result = await next(e);
    await $.command.register({
      name: COMMAND,
      description: "Route this session to another model through Edgee",
      argumentHint: "[list [filter] | <model> [effort] [minutes] | off | panel | minimize | annotate [on|off]]",
    });
    await restoreView($);
    // A resumed session keeps the annotation it had: launch's new proxy hears it.
    void tellProxy($, (await annotationState($)).on).catch(() => {});
    // And its page is this launch's, at another address.
    if ((await annotationState($)).page) await updateAnnotation($, (a) => ({ ...a, page: undefined }));
    return result;
  });

  on("turn.start", async ($, e, next) => {
    onTurnStart($, e.agentId);
    const result = await next(e);
    if (e.agentId === undefined && (await annotationState($)).on) await startTurn($, e.turnId, e.text);
    return result;
  });

  on("turn.complete", async ($, e, next) => {
    const result = await next(e);
    onTurnComplete($, e.agentId);
    if (!e.agentId) {
      await current($); // drop the reroute once expired, so the pane and band redraw
      // The models are served per session key, known once a request went through.
      const { value } = await $.state.get(picker);
      if (value?.failed && !(await $.state.get(catalog)).value?.length) void loadCatalog($, 1);
      if ((await annotationState($)).on) await endTurn($, e.turnId, e.isAborted, e.answer);
    }
    // A subagent's turn too: its requests can land after the main turn ended.
    scheduleSavings($);
    return result;
  });

  // One step is one API request: record what Claude Code asked for and what answered.
  on("turn.step", async function* ($, e, next) {
    await onTurnStep($);
    const startedAt = await $.clock.now();
    const result = yield* next(e);
    await record($, e, result, startedAt);
    return result;
  });

  on("ui.render", { component: "Pane", requestId: PANE }, async ($, e) => {
    const elements = $.ui.resolve(e);
    return paneView(elements, {
      sessionId: await $.env.get("EDGEE_SESSION_ID"),
      active: await current($),
      catalog: (await $.state.get(catalog)).value ?? [],
      picker: (await $.state.get(picker)).value ?? {},
      recent: (await $.state.get(requests)).value ?? [],
      totals: (await $.state.get(models)).value ?? {},
      savings: (await $.state.get(savings)).value,
      columns: e.props.bodyColumns,
      clickable: e.viewport?.isFullscreen === true,
      isFocused: e.props.isFocused,
    });
  });

  // The selector's elements: hooks rather than closures, so the work has `$`.
  // Each passes first, then acts: the work redraws the pane, and the element
  // `next` hands the event to would no longer be the one that raised it.
  on("ui.input", { plugin: "edgee", element: "filter" }, async ($, e, next) => {
    const result = await next(e);
    await updatePicker($, { filter: e.value });
    if (e.kind === "submit") {
      // Enter picks the first match; on an empty filter it steps into the list.
      const { value: models = [] } = await $.state.get(catalog);
      const [first] = e.value.trim() ? matching(models, e.value.trim()) : [];
      if (first) await pickModel($, first);
      else if (!e.value.trim()) await $.ui.focus({ requestId: PANE, key: `pick:${OFF}` });
    }
    return result;
  });

  // The list's rows: plain Buttons, so ↑↓ (or Tab) walk them and Enter picks.
  on("ui.press", { plugin: "edgee", element: /^(pick|provider):/ }, async ($, e, next) => {
    const result = await next(e);
    const [kind, value = ""] = splitOnce(e.element, ":");
    if (kind === "pick") await pickModel($, value);
    else if (kind === "provider") {
      await updatePicker($, { filter: `${value}/` });
      await $.ui.focus({ requestId: PANE, key: "filter" });
    }
    return result;
  });

  // The pane's [–] folds it into one line above the prompt; that line's [+] unfolds it.
  on("ui.press", { plugin: "edgee", element: "minimize" }, async ($, e, next) => {
    const result = await next(e);
    await minimize($);
    return result;
  });

  on("ui.press", { plugin: "edgee", element: "expand" }, async ($, e, next) => {
    const result = await next(e);
    await openPane($);
    return result;
  });

  // Esc, or the pane's close mark, closes it as the person's close: fold it into the line rather than lose it.
  on("ui.close", async ($, e, next) => {
    const result = await next(e);
    if (e.id === PANE && e.origin.kind === "person") await setMinimized($, true);
    if (e.id === ANNOTATE_PANE) await updateAnnotation($, (a) => ({ ...a, pick: undefined }));
    return result;
  });

  on("ui.render", { component: "AbovePrompt" }, async ($, e, next) => {
    if (e.props.hasSurvey) return next(e);
    const asking = await currentSurvey($);
    const folded = await isMinimized($);
    if (!asking && !folded) return next(e);
    // The band is shared: draw what the plugins beneath draw, then the annotation question,
    // then our line right above the prompt.
    const below = await next(e);
    const elements = $.ui.resolve(e);
    const children = [below];
    if (asking) children.push(surveyView(elements, asking.survey, asking.turn, asking.choices, e.props.bodyColumns));
    if (folded) {
      children.push(bandView(elements, {
        active: await current($),
        catalog: (await $.state.get(catalog)).value ?? [],
        recent: (await $.state.get(requests)).value ?? [],
        totals: (await $.state.get(models)).value ?? {},
        savings: (await $.state.get(savings)).value,
        columns: e.props.bodyColumns,
        clickable: e.viewport?.isFullscreen === true,
      }));
    }
    return elements.Box({ flexDirection: "column", children });
  });

  on("ui.render", { component: "Pane", requestId: ANNOTATE_PANE }, async ($, e) => {
    const a = await annotationState($);
    const turns = await Promise.all(a.turns.map((t) => withReflex($, t)));
    return annotationPaneView($.ui.resolve(e), { ...a, turns }, e.props.bodyColumns);
  });

  // A band answer (`annot:<field>:<turn>:<value>`), a skip (`annot-skip:<turn>`), the kind of
  // work's "change…" (`annot-change:<turn>`), or a pane row picking the turn to edit.
  on("ui.press", { plugin: "edgee", element: /^annot(-skip|-change|-focus)?:/ }, async ($, e, next) => {
    const result = await next(e);
    const [kind, rest = ""] = splitOnce(e.element, ":");
    if (kind === "annot") {
      const [field, turnAndValue = ""] = splitOnce(rest, ":");
      const [turnId, value = ""] = splitOnce(turnAndValue, ":");
      await answer($, turnId, field as EdgeeAnnotationField, value);
      // A digit typed first in an empty prompt answers the band and is not typed: say what it saved, and
      // how to change it, so a message that began with a number does not go unnoticed.
      $.ui.toast(`Saved: ${SURVEY_FIELDS[field as EdgeeAnnotationField] ?? field} → ${human(value)} · /edgee annotate to change`);
    } else if (kind === "annot-skip") await skipSurvey($);
    else if (kind === "annot-change") await openAnnotationPane($, rest, "task_type");
    else await updateAnnotation($, (a) => ({ ...a, focus: rest, pick: undefined }));
    return result;
  });

  // A pick saves at once. Opened for one question (the band's "change…"), the pane then closes
  // and the keyboard goes back to the prompt; opened with /edgee annotate, it stays for more.
  on("ui.select", { plugin: "edgee", element: /^annot-select:/ }, async ($, e, next) => {
    const result = await next(e);
    const [field, turnId = ""] = splitOnce(splitOnce(e.element, ":")[1], ":");
    await answer($, turnId, field as EdgeeAnnotationField, e.value);
    $.ui.toast(`Saved: ${SURVEY_FIELDS[field as EdgeeAnnotationField] ?? field} → ${human(e.value)}`);
    const { pick } = await annotationState($);
    if (pick?.turnId === turnId && pick.field === field) await $.ui.close({ id: ANNOTATE_PANE });
    return result;
  });

  on("command.run", { command: COMMAND }, async ($, e) => {
    const [verb = "", ...rest] = e.args.trim().split(/\s+/).filter(Boolean);
    if (verb === "panel") return { text: await openPane($) };
    if (verb === "minimize") {
      await minimize($);
      return { text: `Edgee pane minimized: /${COMMAND} panel restores it.` };
    }
    if (verb === "annotate") return { text: await annotateCommand($, rest[0]) };
    const sessionId = await $.env.get("EDGEE_SESSION_ID");
    if (!sessionId) {
      return { text: "Not running under Edgee. Start Claude Code with `edgee launch claude`." };
    }
    try {
      if (verb === "") return { text: await describe($) };
      if (verb === "list") return { text: await list($, sessionId, rest.join(" ")) };
      if (verb === "off" || verb === "clear" || verb === "reset") return { text: await clear($, sessionId) };
      return { text: await set($, sessionId, verb, rest) };
    } catch (err) {
      // No `edgee` server (MCP not enabled), or its reroute tools not allowed yet.
      return { text: `Edgee MCP call failed: ${errorText(err)}` };
    }
  });
}

async function describe($: $): Promise<string> {
  const active = await current($);
  if (!active) return `No reroute: requests go to the model Claude Code asks for.\nUsage: /${COMMAND} list [filter] · /${COMMAND} <model> [effort] [minutes] · /${COMMAND} off`;
  return `Rerouted to ${active.model}${active.effort ? ` (${active.effort} effort)` : ""} until ${clockTime(active.expiresAt)}.`;
}

async function list($: $, sessionId: string, filter: string): Promise<string> {
  const models = await availableModels($, sessionId);
  const needle = filter.toLowerCase();
  const hits = models.filter((m) => m.toLowerCase().includes(needle));
  if (hits.length === 0) return `No model matches "${filter}".`;
  if (!needle) {
    // 200+ models: summarise by provider instead of dumping them all.
    const byProvider = new Map<string, number>();
    for (const m of hits) {
      const provider = m.split("/")[0]!;
      byProvider.set(provider, (byProvider.get(provider) ?? 0) + 1);
    }
    const rows = [...byProvider].map(([p, n]) => `  ${p} (${n})`);
    return `${hits.length} models available. Narrow with /${COMMAND} list <filter>:\n${rows.join("\n")}`;
  }
  const shown = hits.slice(0, LIST_LIMIT).map((m) => `  ${m}`);
  const more = hits.length > LIST_LIMIT ? `\n  … ${hits.length - LIST_LIMIT} more, narrow the filter` : "";
  return `${shown.join("\n")}${more}`;
}

// `<model> [effort] [minutes]`: effort is optional, told apart from the minutes by its vocabulary.
async function set($: $, sessionId: string, query: string, rest: string[]): Promise<string> {
  const models = await availableModels($, sessionId);
  const match = resolveModel(models, query);
  if (match.error !== undefined) return match.error;

  let [effortArg, minutesArg]: (string | undefined)[] = rest;
  if (effortArg !== undefined && !EFFORTS.includes(effortArg.toLowerCase())) {
    if (!/^\d+$/.test(effortArg)) return `Invalid effort "${effortArg}": give one of ${EFFORTS.join(", ")}.`;
    [effortArg, minutesArg] = [undefined, effortArg];
  }
  const minutes = clampMinutes(minutesArg);
  if (minutes === null) return `Invalid duration "${minutesArg}": give minutes between 1 and ${MAX_MINUTES}.`;
  return applyReroute($, sessionId, match.model, minutes, effortArg?.toLowerCase());
}

async function applyReroute($: $, sessionId: string, model: string, minutes: number, effort?: string): Promise<string> {
  await callEdgee($, "setSessionReroute", { sessionId, targetModel: model, durationMinutes: minutes, ...(effort ? { effort } : {}) });
  const expiresAt = (await $.clock.now()) + minutes * 60_000;
  await $.state.set(reroute, { model, expiresAt, ...(effort ? { effort } : {}) });
  const span = minutes % 60 === 0 ? `${minutes / 60} h` : `${minutes} min`;
  const pinned = effort ? ` at ${effort} effort` : "";
  return `Session rerouted to ${model}${pinned} for ${span} (until ${clockTime(expiresAt)}).`;
}

async function clear($: $, sessionId: string): Promise<string> {
  await callEdgee($, "clearSessionReroute", { sessionId });
  await $.state.set(reroute, null);
  return "Reroute cleared: requests go to the model Claude Code asks for.";
}

async function availableModels($: $, sessionId: string): Promise<string[]> {
  const value = (await callEdgee($, "listSessionModels", { sessionId })) as { models?: unknown } | null;
  return Array.isArray(value?.models) ? value.models.filter((m): m is string => typeof m === "string") : [];
}

// Exact id first, then the bare name without its provider, then a unique substring.
function resolveModel(models: string[], query: string): { model: string; error?: undefined } | { model?: undefined; error: string } {
  const q = query.toLowerCase();
  const exact = models.find((m) => m.toLowerCase() === q || m.toLowerCase().split("/")[1] === q);
  if (exact) return { model: exact };
  const partial = models.filter((m) => m.toLowerCase().includes(q));
  if (partial.length === 1) return { model: partial[0]! };
  if (partial.length === 0) return { error: `Unknown model "${query}". See /${COMMAND} list <filter>.` };
  const shown = partial.slice(0, 10).map((m) => `  ${m}`).join("\n");
  return { error: `"${query}" matches ${partial.length} models, be more specific:\n${shown}` };
}

function clampMinutes(arg: string | undefined): number | null {
  if (arg === undefined) return DEFAULT_MINUTES;
  const n = Number(arg);
  if (!Number.isInteger(n) || n < 1 || n > MAX_MINUTES) return null;
  return n;
}

// Calls one Edgee MCP tool and returns its result parsed from JSON when it is JSON.
// A tool's own error throws EdgeeToolError: the server answered, retrying won't help.
async function callEdgee($: $, tool: string, args: Record<string, unknown>): Promise<unknown> {
  const result = await $.mcp.call(SERVER, tool, args);
  const text = (result.content ?? [])
    .flatMap((b) => (b.type === "text" && typeof b.text === "string" ? [b.text] : []))
    .join("\n");
  if (result.isError) throw new EdgeeToolError(text || `${tool} failed`);
  if (result.structuredContent !== undefined) return result.structuredContent;
  try {
    return JSON.parse(text);
  } catch {
    return text;
  }
}

class EdgeeToolError extends Error {}

// The active reroute, or null once it has expired.
async function current($: $): Promise<EdgeeReroute | null> {
  const { value } = await $.state.get(reroute);
  if (!value) return null;
  if (value.expiresAt <= (await $.clock.now())) {
    await $.state.set(reroute, null);
    return null;
  }
  return value;
}

async function openPane($: $, { focus = true } = {}): Promise<string> {
  await setMinimized($, false);
  // Only a pane that takes the keyboard folds on Esc: a restored one leaves Esc at the prompt alone.
  const opened = await $.ui.open({ id: PANE, title: "Edgee requests", ...(focus ? { focus: true, closeOnEscape: true } : {}) });
  // Not awaited: the MCP server may still be connecting; the picker shows a loading state meanwhile.
  void loadCatalog($);
  return opened.isPlaced ? "Edgee requests pane opened." : `Edgee requests pane waits: ${opened.reason}`;
}

// Start with the compact line unless the user last left the pane expanded.
// Restoring the pane does not take the keyboard.
async function restoreView($: $): Promise<void> {
  const folded = (await storedMinimized($)) !== false;
  await $.state.set(minimized, folded);
  if (!folded) await openPane($, { focus: false });
  if (await $.env.get("EDGEE_CLI_PATH")) {
    void refreshSavings($).catch(() => {}); // the host may unload during a refresh
  }
}

// /clear, /new and /resume go on under a new session with empty state and no
// `session.start`, and other plugins may not pass `classic.SessionStart` on:
// fall back to the stored preference, and reopen the pane left expanded.
async function isMinimized($: $): Promise<boolean> {
  const { value } = await $.state.get(minimized);
  if (value !== undefined) return value;
  const folded = (await storedMinimized($)) !== false;
  if (!folded && !restoringPane) {
    // Drawing is pure: reopen from a timer, outside the render. Its write ends the fallback.
    restoringPane = true;
    $.clock.after(0, () => openPane($, { focus: false }).catch(() => {}).finally(() => (restoringPane = false)));
  }
  return folded;
}

async function minimize($: $): Promise<void> {
  await setMinimized($, true);
  await $.ui.close({ id: PANE });
}

async function setMinimized($: $, value: boolean): Promise<void> {
  if ((await $.state.get(minimized)).value === value) return;
  await $.state.set(minimized, value);
  try {
    await $.store.set(MINIMIZED_KEY, value);
  } catch {
    // A preference: losing it means the next session starts minimized.
  }
}

async function storedMinimized($: $): Promise<unknown> {
  try {
    return await $.store.get(MINIMIZED_KEY);
  } catch {
    return undefined;
  }
}

// Loads the selector's models; a failure leaves the requests view working.
// The `edgee` MCP server is often still connecting at session start: retry that
// every second. A tool error (no traffic yet) reports at once; the next turn reloads.
async function loadCatalog($: $, attemptsLeft = CATALOG_ATTEMPTS): Promise<void> {
  const sessionId = await $.env.get("EDGEE_SESSION_ID");
  if (!sessionId) return;
  try {
    await $.state.set(catalog, await availableModels($, sessionId));
    const { value } = await $.state.get(picker);
    if (value?.failed) await updatePicker($, { notice: undefined, failed: false });
  } catch (err) {
    if (attemptsLeft > 1 && !(err instanceof EdgeeToolError)) {
      $.clock.after(CATALOG_RETRY_MS, () => void loadCatalog($, attemptsLeft - 1));
      return;
    }
    await updatePicker($, { notice: `Edgee MCP call failed: ${errorText(err)}`, failed: true });
  }
}

// A pick in the pane: reroute to `model`, or clear on OFF; a spinner shows
// while the gateway applies it, then the outcome shows under the selector.
async function pickModel($: $, model: string): Promise<void> {
  const sessionId = await $.env.get("EDGEE_SESSION_ID");
  let notice: string;
  let failed = false;
  if (!sessionId) [notice, failed] = ["Not running under Edgee.", true];
  else {
    await updatePicker($, { pending: model, frame: 0, notice: undefined, failed: false });
    let frame = 0;
    const spin = $.clock.every(SPINNER_MS, () => void updatePicker($, { frame: ++frame }));
    try {
      if (model === OFF) notice = await clear($, sessionId);
      else {
        notice = await applyReroute($, sessionId, model, PANE_MINUTES);
      }
    } catch (err) {
      [notice, failed] = [`Edgee MCP call failed: ${errorText(err)}`, true];
    } finally {
      spin.cancel();
    }
  }
  await updatePicker($, { notice, failed, pending: undefined });
}

async function updatePicker($: $, change: Partial<EdgeePicker>): Promise<void> {
  const { value } = await $.state.get(picker);
  await $.state.set(picker, { ...value, ...change });
}

async function record($: $, e: TurnStepInput, result: TurnStepResult | undefined, startedAt: number): Promise<void> {
  const usage = result?.usage;
  const entry: EdgeeRequest = {
    at: startedAt,
    durationMs: (await $.clock.now()) - startedAt,
    requested: e.model,
    served: usage?.model ?? null,
    input: (usage?.input_tokens ?? 0) + (usage?.cache_creation_input_tokens ?? 0),
    cached: usage?.cache_read_input_tokens ?? 0,
    output: usage?.output_tokens ?? 0,
    subagent: Boolean(e.agentId),
  };
  const { value: recent = [] } = await $.state.get(requests);
  await $.state.set(requests, [...recent, entry].slice(-RECENT));

  const key = entry.served ?? "failed";
  const { value: totals = {} } = await $.state.get(models);
  const t: EdgeeModelTotals = totals[key] ?? { requests: 0, input: 0, cached: 0, output: 0 };
  await $.state.set(models, {
    ...totals,
    [key]: {
      requests: t.requests + 1,
      input: t.input + entry.input,
      cached: t.cached + entry.cached,
      output: t.output + entry.output,
    },
  });
}

// Refreshes after a turn, replacing what an earlier turn scheduled.
function scheduleSavings($: $): void {
  const round = ++savingsRound;
  for (const ms of SAVINGS_DELAYS_MS) {
    $.clock.after(ms, () => {
      if (round === savingsRound) void refreshSavings($).catch(() => {});
    });
  }
}

// Use the CLI's profile-aware authentication; credentials never enter plugin state.
// Replace the snapshot each time: the API totals already cover the whole session.
async function refreshSavings($: $): Promise<void> {
  if (refreshingSavings) {
    savingsPending = true;
    return;
  }
  refreshingSavings = true;
  try {
    const binary = await $.env.get("EDGEE_CLI_PATH");
    const sessionId = await $.env.get("EDGEE_SESSION_ID");
    if (!binary || !sessionId) return;
    const profile = await $.env.get("EDGEE_PROFILE");
    const result = await $.process.run(
      [binary, ...(profile ? ["--profile", profile] : []), "stats", "--json", "--launch-session", sessionId],
      { timeoutMs: 10_000, env: { EDGEE_NO_UPDATE_CHECK: "1" } },
    );
    if (result.exitCode !== 0 || result.isStdoutTruncated) throw new Error("Savings unavailable");
    const value = JSON.parse(result.stdout);
    const input = nano(value.total_token_cost_savings);
    const output = nano(value.total_output_cost_savings);
    await $.state.set(savings, {
      compression: input !== null && output !== null ? input + output : null,
      rerouting: nano(value.estimated_routing_savings),
      remaining: nano(value.total_cost),
    });
  } catch {
    const { value } = await $.state.get(savings);
    await $.state.set(savings, { compression: null, rerouting: null, remaining: null, ...value, stale: true });
  } finally {
    refreshingSavings = false;
    if (savingsPending) {
      savingsPending = false;
      void refreshSavings($).catch(() => {});
    }
  }
}

function nano(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null;
}

function dollars(nano: number | null | undefined): string {
  if (nano == null) return "—";
  if (nano > 0 && nano < 10_000_000) return "<$0.01";
  return `$${(nano / 1_000_000_000).toFixed(2)}`;
}

// The pane's palette: Edgee's accent, and one hue per provider so a model reads at a glance.
const ACCENT = "#A78BFA";
const PROVIDER_COLORS: Record<string, string> = {
  anthropic: "#D97757",
  openai: "#10A37F",
  google: "#4285F4",
  qwen: "#8B5CF6",
  deepseek: "#4D6BFE",
  mistral: "#FA520F",
  meta: "#3B82F6",
  xai: "#E5E7EB",
  zai: "#22D3EE",
  moonshotai: "#F472B6",
  minimax: "#F43F5E",
  nvidia: "#76B900",
  amazon: "#FF9900",
};

type PaneData = {
  sessionId: string | undefined;
  active: EdgeeReroute | null;
  catalog: string[];
  picker: EdgeePicker;
  recent: EdgeeRequest[];
  totals: Record<string, EdgeeModelTotals>;
  savings: EdgeeSavings | undefined;
  columns: number;
  clickable: boolean; // the surface reports mouse clicks (fullscreen only): buttons are drawn only there
  isFocused: boolean;
};

function paneView(elements: Elements, { sessionId, active, catalog, picker, recent, totals, savings, columns, clickable, isFocused }: PaneData): RenderElement {
  const { Box, Text, Button } = elements;
  const inner = Math.max(24, columns - 4); // inside a card's border and padding
  const span = (children: string, props: Omit<TextProps, "children"> = {}) => Text({ ...props, children });
  const row = (children: RenderElement[], props: Omit<BoxProps, "children"> = {}) => Box({ flexDirection: "row", ...props, children });
  const card = (children: RenderElement[], color: string) =>
    Box({ flexDirection: "column", borderStyle: "round", borderColor: color, paddingX: 1, children });
  const rule = (title: string) => row([span("── ", { color: ACCENT, dimColor: true }), span(title.toUpperCase(), { color: ACCENT, bold: true }), span(` ${"─".repeat(Math.max(0, columns - title.length - 4))}`, { color: ACCENT, dimColor: true })], { marginTop: 1 });

  // ── Header: who we are and where requests go.
  const lastAsked = [...recent].reverse().find((r) => !r.subagent)?.requested;
  const header = card(
    [
      row(
        [
          row([span("◆ EDGEE", { color: ACCENT, bold: true }), span(`  session ${sessionId ? sessionId.slice(0, 8) : "—"}`, { dimColor: true })]),
          row([
            picker.pending
              ? span(` ${spinner(picker)} APPLYING `, { backgroundColor: "#92400E", color: "white", bold: true })
              : active
                ? span(" ⇄ REROUTED ", { backgroundColor: "#7C3AED", color: "white", bold: true })
                : span(" ● DIRECT ", { backgroundColor: "#065F46", color: "white", bold: true }),
            ...(clickable ? [span(" "), Button({ key: "minimize", label: "–", onPress: () => {} })] : []),
          ]),
        ],
        { justifyContent: "space-between" },
      ),
      active
        ? row([
            span(fit(bare(lastAsked ?? "claude"), Math.floor(inner / 3)).trimEnd(), { dimColor: true, strikethrough: true }),
            span("  ━━▶  ", { color: ACCENT, bold: true }),
            span(active.model, { color: providerColor(active.model), bold: true }),
            ...(active.effort ? [span(` · ${active.effort}`, { color: ACCENT })] : []),
            span(`  ⏱ ${clockTime(active.expiresAt)}`, { dimColor: true }),
          ])
        : span(sessionId ? "No reroute: requests go to the model Claude Code asks for" : "Not under edgee launch: requests are only observed", { dimColor: true, italic: true }),
    ],
    active ? ACCENT : "gray",
  );

  // ── Totals as tiles, then how much of the input the prompt cache served.
  const sum = sumTotals(totals);
  const tile = (label: string, value: string, color: string) =>
    Box({ flexDirection: "column", flexGrow: 1, alignItems: "center", borderStyle: "single", borderColor: color, borderDimColor: true, children: [span(value, { color, bold: true }), span(label, { dimColor: true })] });
  const hit = cacheHit(sum);
  const barWidth = Math.max(10, inner - 16);
  const stats = [
    row([tile("requests", String(sum.requests), ACCENT), tile("input", short(sum.input), "cyan"), tile("cached", short(sum.cached), "green"), tile("output", short(sum.output), "yellow")]),
    row([span(" cache hit ", { dimColor: true }), span("█".repeat(Math.round(hit * barWidth)), { color: "green" }), span("░".repeat(barWidth - Math.round(hit * barWidth)), { dimColor: true }), span(` ${Math.round(hit * 100)}%`, { color: "green", bold: true })]),
    savingsCard(elements, savings, inner),
  ];

  // ── Route: the selector.
  const route: RenderElement[] = [];
  if (catalog.length > 0) {
    const filter = (picker.filter ?? "").trim().toLowerCase();
    if ("Input" in elements) {
      route.push(elements.Input({ key: "filter", label: "⌕", placeholder: "search 200+ models: qwen, opus, gpt-5…", value: picker.filter ?? "", submitLabel: "pick first", autoFocus: true, onSubmit: () => {} }));
      route.push(span("┄".repeat(inner), { color: ACCENT, dimColor: true }));
    }
    route.push(...modelList(elements, { catalog, filter, active, totals, pending: picker.pending, inner }));
  } else {
    const waiting = sessionId ? (picker.failed ? "Models unavailable: is the Edgee MCP enabled?" : "Loading models from the Edgee MCP…") : "Launch with `edgee launch claude` to pick a model";
    route.push(span(waiting, { dimColor: true, italic: true }));
  }
  if (picker.pending) {
    const target = picker.pending === OFF ? "Claude Code's choice" : picker.pending;
    route.push(row([span(`${spinner(picker)} `, { color: ACCENT, bold: true }), span(picker.pending === OFF ? "Clearing the reroute → " : "Rerouting to ", { dimColor: true }), span(target, { color: providerColor(target), bold: true }), span(" …", { dimColor: true })], { marginTop: 1 }));
  } else if (picker.notice) route.push(row([span(picker.failed ? "✗ " : "✓ ", { color: picker.failed ? "red" : "green", bold: true }), span(picker.notice, { color: picker.failed ? "red" : undefined, dimColor: !picker.failed })], { marginTop: 1 }));

  // ── Models served: a share bar per model, in its provider's color.
  const entries = Object.entries(totals).sort((a, b) => b[1].requests - a[1].requests);
  const nameWidth = Math.max(12, Math.min(34, inner - 30));
  const shareWidth = Math.max(6, inner - nameWidth - 25);
  const served = entries.length
    ? entries.map(([servedAs, t]) => {
        const model = withProvider(servedAs, catalog);
        const filled = Math.max(1, Math.round((t.requests / sum.requests) * shareWidth));
        const color = model === "failed" ? "red" : providerColor(model);
        return row([
          span("● ", { color }),
          span(fit(model, nameWidth), { color, bold: true }),
          span(` ${"▰".repeat(filled)}`, { color }),
          span("▱".repeat(shareWidth - filled), { dimColor: true }),
          span(` ${String(t.requests).padStart(3)} req `, { bold: true }),
          span(`${short(t.input + t.cached).padStart(6)}↑ ${short(t.output).padStart(5)}↓`, { dimColor: true }),
        ]);
      })
    : [span("none yet", { dimColor: true, italic: true })];

  // ── Recent requests: a timeline, newest first; hovering a row lights it.
  const reqWidth = Math.max(12, inner - 34);
  const timeline = recent.length
    ? [...recent].reverse().map((r, i) => {
        const served = r.served && withProvider(r.served, catalog);
        const color = served ? providerColor(served) : "red";
        const secs = r.durationMs / 1000;
        const pace = secs < 3 ? "green" : secs < 10 ? "yellow" : "red";
        const lines = [
          row([
            span(clockTime(r.at, true), { dimColor: true }),
            span(r.subagent ? "  ↳ " : "  ● ", { color }),
            span(fit(served || "no response", reqWidth), { color, bold: !r.subagent }),
            span(` ${short(r.input + r.cached).padStart(6)}`, { color: "cyan" }),
            span("→", { dimColor: true }),
            span(short(r.output).padEnd(5), { color: "yellow" }),
            span(`${secs.toFixed(1).padStart(5)}s`, { color: pace }),
          ]),
        ];
        if (r.served && !sameModel(r.requested, r.served)) {
          lines.push(row([span("          ╰ ", { dimColor: true }), span(`⇄ from ${r.requested}`, { color: ACCENT, dimColor: true, italic: true })]));
        }
        return Box({ key: `req-${i}`, flexDirection: "column", hover: { backgroundColor: "#1F1B2E" }, children: lines });
      })
    : [span("none yet", { dimColor: true, italic: true })];

  return Box({
    flexDirection: "column",
    children: [
      header,
      ...stats,
      rule("Route"),
      card(route, "cyan"),
      rule("Models served"),
      Box({ flexDirection: "column", paddingX: 1, children: served }),
      rule("Recent requests"),
      Box({ flexDirection: "column", paddingX: 1, children: timeline }),
      row(isFocused
        ? [span("tab", { color: ACCENT, bold: true }), span(" move  ", { dimColor: true }), span("↑↓", { color: ACCENT, bold: true }), span(" choose  ", { dimColor: true }), span("⏎", { color: ACCENT, bold: true }), span(" pick  ", { dimColor: true }), span("/edgee minimize", { color: ACCENT, bold: true }), span("  ", { dimColor: true }), span("esc", { color: ACCENT, bold: true }), span(" fold", { dimColor: true })]
        : [span("/edgee panel", { color: ACCENT, bold: true }), span(" focus  ", { dimColor: true }), span("/edgee minimize", { color: ACCENT, bold: true }), span(" fold", { dimColor: true })], { justifyContent: "center", marginTop: 1 }),
    ],
  });
}

const COMPRESSION_COLOR = "#55B98A";
const ROUTING_COLOR = "#B12ACB";
const REMAINING_COLOR = "#60566B";

function savingsCard({ Box, Text }: Elements, savings: EdgeeSavings | undefined, width: number): RenderElement {
  const compression = savings?.compression;
  const routing = savings?.rerouting;
  const remaining = savings?.remaining;
  // A session without a reroute has no routing estimate: its compression savings still count.
  const saved = compression != null || routing != null ? (compression ?? 0) + (routing ?? 0) : null;
  const baseline = saved != null && remaining != null ? saved + remaining : null;
  const percent = (value: number | null | undefined) => value != null && baseline != null && baseline > 0
    ? `${(100 * value / baseline).toFixed(1)}%` : "—";
  const legend = [
    ["Compression savings", compression, COMPRESSION_COLOR],
    ["Routing savings", routing, ROUTING_COLOR],
    ["Remaining cost", remaining, REMAINING_COLOR],
  ] as const;
  const details = Box({ flexDirection: "column", flexGrow: 1, children: [
    Text({ bold: true, children: dollars(saved) }),
    Text({ dimColor: true, children: "Estimated total saved" }),
    Text({ children: `${percent(saved)} cost reduction` }),
    ...legend.map(([label, value, color]) => Box({ flexDirection: "row", marginTop: 1, children: [
      Text({ color, children: "● " }),
      Text({ dimColor: true, children: `${label}  ` }),
      Text({ children: dollars(value) }),
      ...(label !== "Remaining cost" ? [Text({ dimColor: true, children: ` (${percent(value)})` })] : []),
    ] })),
  ] });
  return Box({ flexDirection: "column", borderStyle: "round", borderColor: ROUTING_COLOR, paddingX: 1, marginTop: 1, children: [
    Text({ bold: true, children: "Cost savings" }),
    Box({ flexDirection: width >= 64 ? "row" : "column", alignItems: "center", columnGap: 2, marginTop: 1, children: [
      details,
      savingsDonut({ Box, Text }, baseline ? [(compression ?? 0) / baseline, (routing ?? 0) / baseline] : [0, 0], percent(saved)),
    ] }),
    Text({ dimColor: true, children: savings?.stale ? "Refresh unavailable · last known amounts" : "Session estimates · USD · — unavailable" }),
  ] });
}

// Braille provides 2×4 dots per terminal cell: a round ring without image support.
// Color each cell by its angle; all numeric labels use the exact savings amounts.
function savingsDonut({ Box, Text }: Pick<Elements, "Box" | "Text">, [compression, routing]: [number, number], label: string): RenderElement {
  const width = 21;
  const height = 9;
  const dots = [[1, 8], [2, 16], [4, 32], [64, 128]];
  const rows: RenderElement[] = [];
  for (let y = 0; y < height; y++) {
    const cells: RenderElement[] = [];
    for (let x = 0; x < width; x++) {
      if (y === 4 && x === 7) {
        cells.push(Text({ bold: true, children: label.padStart(6).padEnd(7) }));
        x += 6;
        continue;
      }
      let mask = 0;
      for (let dy = 0; dy < 4; dy++) for (let dx = 0; dx < 2; dx++) {
        const px = (x * 2 + dx + 0.5 - width) / width;
        const py = (y * 4 + dy + 0.5 - height * 2) / (height * 2);
        const radius = px * px + py * py;
        if (radius >= 0.52 && radius <= 1) mask |= dots[dy]![dx]!;
      }
      const angle = (Math.atan2((x + 0.5 - width / 2) / width, -(y + 0.5 - height / 2) / height) / (2 * Math.PI) + 1) % 1;
      const color = angle < compression ? COMPRESSION_COLOR : angle < compression + routing ? ROUTING_COLOR : REMAINING_COLOR;
      cells.push(Text({ color, children: mask ? String.fromCharCode(0x2800 + mask) : " " }));
    }
    rows.push(Box({ flexDirection: "row", children: cells }));
  }
  return Box({ flexDirection: "column", width, flexShrink: 0, children: rows });
}

// The models containing `filter`, those whose provider or name starts with it
// first ("qwen" lists qwen/… before deepseek/…-qwen-14b), newest version first.
function matching(models: string[], filter: string): string[] {
  const f = filter.toLowerCase();
  const rank = (m: string) => {
    const [provider = "", name = m] = m.toLowerCase().split("/");
    return provider.startsWith(f) ? 0 : name.startsWith(f) ? 1 : 2;
  };
  return models.filter((m) => m.toLowerCase().includes(f)).sort((a, b) => rank(a) - rank(b) || b.localeCompare(a, undefined, { numeric: true }));
}

function spinner(picker: EdgeePicker): string {
  return SPINNER[(picker.frame ?? 0) % SPINNER.length]!;
}

type ListData = { catalog: string[]; filter: string; active: EdgeeReroute | null; totals: Record<string, EdgeeModelTotals>; pending: string | undefined; inner: number };

// The picker's rows, each a plain Button: ↑↓ move the highlight, Enter picks.
// Claude Code's choice is always first. An empty filter offers the active and
// recently served models, then providers to narrow by; a filter, its matches.
function modelList({ Box, Text, Button }: Elements, { catalog, filter, active, totals, pending, inner }: ListData): RenderElement[] {
  const span = (children: string, props: Omit<TextProps, "children"> = {}) => Text({ ...props, children });
  const chosen = pending ?? active?.model ?? OFF;
  const option = (value: string, label: string, color: string, note = "") =>
    Box({
      flexDirection: "row",
      children: [
        span(value === chosen ? "● " : "○ ", { color: value === chosen ? "green" : color, bold: value === chosen }),
        Button({ key: `pick:${value}`, label: fit(label, Math.max(12, inner - 4 - note.length)).trimEnd(), plain: true, dimColor: value !== chosen, onPress: () => {} }),
        span(note, { dimColor: true }),
      ],
    });
  const rows = [option(OFF, "Claude Code's choice", "green", "  no reroute")];

  if (!filter) {
    const served = Object.keys(totals).filter((m) => m !== "failed").map((m) => withProvider(m, catalog));
    const suggested = [...new Set([...(active ? [active.model] : []), ...served])].filter((m) => catalog.includes(m) || m === active?.model);
    for (const m of suggested.slice(0, ROWS)) rows.push(option(m, m, providerColor(m), m === active?.model ? "  active" : "  used"));
    const providers = [...countBy(catalog, (m) => m.split("/")[0] ?? m)].sort((a, b) => b[1] - a[1]).slice(0, SUGGESTED_PROVIDERS);
    rows.push(
      Box({
        flexDirection: "row",
        flexWrap: "wrap",
        columnGap: 1,
        marginTop: 1,
        children: [span("browse", { dimColor: true }), ...providers.map(([p, n]) => Button({ key: `provider:${p}`, label: `${p} ${n}`, plain: true, onPress: () => {} }))],
      }),
    );
    return rows;
  }

  const hits = matching(catalog, filter);
  if (hits.length === 0) return [...rows, span(`  no model matches "${filter}"`, { color: "red", italic: true })];
  for (const m of hits.slice(0, ROWS)) rows.push(option(m, m, providerColor(m), m === active?.model ? "  active" : ""));
  if (hits.length > ROWS) rows.push(span(`  +${hits.length - ROWS} more · keep typing to narrow`, { dimColor: true, italic: true }));
  return rows;
}

function countBy<T>(items: T[], key: (item: T) => string): Map<string, number> {
  const counts = new Map<string, number>();
  for (const item of items) counts.set(key(item), (counts.get(key(item)) ?? 0) + 1);
  return counts;
}

function splitOnce(text: string, sep: string): [string, string] {
  const at = text.indexOf(sep);
  return at < 0 ? [text, ""] : [text.slice(0, at), text.slice(at + sep.length)];
}

type BandData = Pick<PaneData, "active" | "catalog" | "recent" | "totals" | "savings" | "columns" | "clickable">;

// The minimized pane: one line above the prompt, where requests go and what they cost.
function bandView({ Box, Text, Button }: Elements, { active, catalog, recent, totals, savings, columns, clickable }: BandData): RenderElement {
  const sum = sumTotals(totals);
  const lastServed = [...recent].reverse().find((r) => r.served)?.served;
  const served = lastServed ? withProvider(lastServed, catalog) : undefined;
  const facts = [`saved ⇄ ${dollars(savings?.rerouting)} est. / compression ${dollars(savings?.compression)}${savings?.stale ? " (stale)" : ""}`, `${sum.requests} req`, `${short(sum.input + sum.cached)}↑ ${short(sum.output)}↓`, `${Math.round(cacheHit(sum) * 100)}% cache`].join(" · ");
  return Box({
    flexDirection: "row",
    justifyContent: "space-between",
    width: columns,
    children: [
      Box({
        flexDirection: "row",
        flexShrink: 1,
        children: [
          Text({ color: ACCENT, bold: true, children: "◆ Edgee  " }),
          active
            ? Text({ color: ACCENT, bold: true, children: `⇄ ${bare(active.model)}${active.effort ? ` (${active.effort})` : ""} until ${clockTime(active.expiresAt)}` })
            : Text({ color: "green", children: "● direct" }),
          ...(served ? [Text({ dimColor: true, children: " · " }), Text({ color: providerColor(served), children: bare(served) })] : []),
          Text({ dimColor: true, wrap: "truncate-end", children: ` · ${facts}` }),
        ],
      }),
      Box({
        flexDirection: "row",
        flexShrink: 0,
        children: [
          clickable
            ? Button({ key: "expand", label: "+", hotkey: "o", onPress: () => {} })
            : Text({ dimColor: true, children: "/edgee panel" }),
        ],
      }),
    ],
  });
}

// ── Annotation mode ──────────────────────────────────────────────────────────

// The session's annotation state; on from the start when `edgee launch claude` set EDGEE_ANNOTATE (annotation turned on).
async function annotationState($: $): Promise<EdgeeAnnotation> {
  const { value } = await $.state.get(annotation);
  return value ?? updateAnnotation($, (a) => a);
}

// Every change goes through `update`: it writes only over the version it read and, when another event wrote
// in between (an answer while a label refresh waited on the API), applies the change again to what stands.
// A plain read-then-set would put back the snapshot its dispatch read and drop the other write.
async function updateAnnotation($: $, change: (a: EdgeeAnnotation) => EdgeeAnnotation): Promise<EdgeeAnnotation> {
  const on = (await $.env.get("EDGEE_ANNOTATE")) === "1";
  return update($, annotation, (a) => change(a ?? { on, turns: [], surveys: [] }));
}

function updateTurn(a: EdgeeAnnotation, turnId: string, change: (t: EdgeeAnnotatedTurn) => EdgeeAnnotatedTurn): EdgeeAnnotation {
  return { ...a, turns: a.turns.map((t) => (t.turnId === turnId ? change(t) : t)) };
}

// A new message: it says something about the turn before, so the band asks that first. What
// the band still asked about older turns goes; the pane keeps those turns for later.
async function startTurn($: $, turnId: string, text: string): Promise<void> {
  const startedAt = await $.clock.now();
  await updateAnnotation($, (a) => {
    const previous = a.turns.at(-1);
    const turn: EdgeeAnnotatedTurn = { turnId, startedAt, follows: Boolean(previous), suggested: {}, answers: {} };
    return { ...a, turns: [...a.turns, turn].slice(-KEPT_TURNS), surveys: previous ? [{ field: "reaction", turnId }] : [], notice: undefined };
  });
  void askReflex($, turnId, text).catch(() => {});
  followPage($);
  scheduleRequestIds($);
}

// Reflex on this machine, when launch runs it (EDGEE_REFLEX_SOCKET): Claude Code's requests go to the gateway
// through launch's local proxy, which has Reflex label each message as it is sent (its difficulty and kind of
// work, and for a follow-up its reaction to the turn before, read with that exchange) and hands the label to
// the gateway with the request. The mod reads the same label on that local socket, so the band's suggestions
// are there when the turn ends. Still loading, or not there: the band asks without a suggestion.
// Tell the proxy whether to mark requests annotated. Organization-wide Reflex runs independently.
async function tellProxy($: $, on: boolean): Promise<boolean> {
  const socketPath = await $.env.get("EDGEE_REFLEX_SOCKET");
  if (!socketPath) return false;
  const response = await $.http.fetch("http://reflex/v1/annotate", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ on }),
    socketPath,
  });
  return response.ok;
}

// Claims the turn on launch's proxy by its id (two turns with the same message are two turns there), and reads
// its Reflex label, then the gateway's id for the turn's first request once the gateway answered it: a saved answer
// names that request exactly instead of the API matching it by time.
async function askReflex($: $, turnId: string, text: string): Promise<void> {
  const socketPath = await $.env.get("EDGEE_REFLEX_SOCKET");
  if (!socketPath || !text?.trim()) return;
  const ask = (path: string, body: unknown) =>
    $.http.fetch(`http://reflex${path}`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
      socketPath,
    });
  const response = await ask("/v1/turn", { text, turnId });
  const label = response.ok ? parseReflexLabel(JSON.parse(response.text)) : null;
  if (label) await $.state.set({ plugin: "edgee", key: "reflexLabel", id: turnId }, label);
  // 404: no request started the turn, so none has an id.
  if (response.status === 404) return;
  const request = await ask("/v1/turn/request", { turnId });
  const requestId = request.ok ? (JSON.parse(request.text) as { requestId?: unknown }).requestId : undefined;
  if (typeof requestId === "string" && requestId) {
    await $.state.set({ plugin: "edgee", key: "turnRequestId", id: turnId }, requestId);
  }
}

// The turn as the band, the pane and the saved answer show it: with Reflex on this machine's suggestions,
// when it answered.
async function withReflex($: $, turn: EdgeeAnnotatedTurn): Promise<EdgeeAnnotatedTurn> {
  const { value: label } = await $.state.get({ plugin: "edgee", key: "reflexLabel", id: turn.turnId });
  if (!label) return turn;
  return {
    ...turn,
    suggested: {
      ...turn.suggested,
      tier: { value: label.tier, source: "reflex" },
      ...(label.taskType ? { task_type: { value: label.taskType, source: "reflex" as const } } : {}),
      ...(label.reaction ? { reaction: { value: label.reaction, source: "reflex" as const } } : {}),
    },
  };
}

// Reflex's answer as the mod keeps it, or null when it is not one: only the values the questions offer.
function parseReflexLabel(body: unknown): EdgeeReflexLabel | null {
  const answers = (body as { answers?: Record<string, Record<string, unknown>> })?.answers;
  const tier = answers?.capability?.tier;
  const confidence = answers?.capability?.confidence;
  if (typeof tier !== "string" || !TIERS.includes(tier) || typeof confidence !== "number") return null;
  const choice = answers?.task_type?.choice;
  const reaction = answers?.reaction_context?.choice;
  const probabilities = answers?.task_type?.probabilities;
  const likeliest = probabilities && typeof probabilities === "object"
    ? Object.entries(probabilities as Record<string, unknown>)
      .filter((entry): entry is [string, number] => TASK_TYPES.includes(entry[0]) && typeof entry[1] === "number")
      .sort((a, b) => b[1] - a[1])
      .slice(0, KIND_OF_WORK_CHOICES)
      .map(([value]) => value)
    : [];
  const run = String((body as { run?: unknown }).run ?? "").replace(/[^A-Za-z0-9._-]/g, "").slice(0, 80);
  return {
    tier,
    confidence: Math.min(1, Math.max(0, confidence)),
    ...(typeof choice === "string" && TASK_TYPES.includes(choice) ? { taskType: choice } : {}),
    ...(likeliest.length ? { taskTypes: likeliest } : {}),
    ...(typeof reaction === "string" && REACTIONS.includes(reaction) ? { reaction } : {}),
    run,
  };
}

// A turn ended: ask how hard it was and its kind of work, after any question still open about its message.
async function endTurn($: $, turnId: string, aborted: boolean, reply?: string): Promise<void> {
  const a = await updateAnnotation($, (a) => ({
    ...updateTurn(a, turnId, (t) => ({ ...t, ended: true, aborted })),
    surveys: [...a.surveys, { field: "tier", turnId }, { field: "task_type", turnId }],
  }));
  const turn = a.turns.find((t) => t.turnId === turnId);
  if (turn && aborted) void saveAnswers($, turn, []).catch(() => {});
  followPage($, reply ? { turnId, text: reply.slice(0, MAX_REPLY) } : undefined);
  scheduleRequestIds($);
}

// The question the band asks now: the first one still unanswered about a turn the mod knows.
async function currentSurvey($: $): Promise<{ survey: EdgeeSurvey; turn: EdgeeAnnotatedTurn; choices: string[] } | null> {
  const { value: a } = await $.state.get(annotation);
  if (!a?.on || a.page?.inView) return null;
  for (const survey of a.surveys) {
    const turn = a.turns.find((t) => t.turnId === survey.turnId);
    if (!turn || turn.answers[survey.field] !== undefined) continue;
    const shown = await withReflex($, turn);
    const choices = survey.field === "task_type" ? survey.choices ?? await kindOfWorkChoices($, shown) : vocabulary(survey.field);
    return { survey, turn: shown, choices };
  }
  return null;
}

// The annotation page, which Reflex's daemon serves to the browser for every session, reading each from its
// launch.s proxy: the mod tells the proxy the turns and the answers given here (and the reply to a turn that just ended, which stays on this machine), and hears the answers
// given there, already saved, and whether the page is in view.
async function syncPage($: $, reply?: { turnId: string; text: string }): Promise<void> {
  const socketPath = await $.env.get("EDGEE_REFLEX_SOCKET");
  if (!socketPath) return;
  const { turns } = await annotationState($);
  const response = await $.http.fetch("http://reflex/v1/page", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      turns: turns.map(({ turnId, startedAt, ended, aborted, follows, answers }) => ({
        turnId, startedAt: new Date(startedAt).toISOString(), ended, aborted, follows, answers,
      })),
      reply,
    }),
    socketPath,
  });
  if (!response.ok) return;
  const heard = JSON.parse(response.text) as { url?: unknown; inView?: unknown; answers?: Record<string, Record<string, string>> };
  if (typeof heard.url !== "string") return;
  const page = { url: heard.url, inView: heard.inView === true };
  const given = Object.entries(heard.answers ?? {}).flatMap(([turnId, answers]) =>
    (Object.entries(answers) as [EdgeeAnnotationField, string][])
      .filter(([field, value]) => vocabulary(field).includes(value))
      .map(([field, value]) => ({ turnId, field, value })));
  const { page: known } = await annotationState($);
  if (!given.length && known?.url === page.url && known.inView === page.inView) return;
  await updateAnnotation($, (a) => ({
    ...given.reduce((a, { turnId, field, value }) => updateTurn(a, turnId, (t) => ({
      ...t,
      answers: { ...t.answers, [field]: value },
      unsaved: t.unsaved?.filter((f) => f !== field),
    })), a),
    surveys: a.surveys.filter((s) => !given.some((g) => g.turnId === s.turnId && g.field === s.field)),
    page,
  }));
  for (const { field, value } of given) if (field === "task_type") await countKindOfWork($, value);
  if (given.length) await fixKindOfWorkChoices($);
}

// Syncs with the page now, then as long as the band has a question the page may answer first.
function followPage($: $, reply?: { turnId: string; text: string }): void {
  const round = ++pageRound;
  const again = async (): Promise<void> => {
    if (round !== pageRound) return;
    const { on, surveys, page } = await annotationState($);
    // No page: this launch has no proxy, or an older one.
    if (!on || !page || !surveys.length) return;
    $.clock.after(PAGE_SYNC_MS, () => {
      if (round === pageRound) void syncPage($).catch(() => {}).then(again);
    });
  };
  void syncPage($, reply).catch(() => {}).then(again).catch(() => {});
}

// The kinds of work the band offers on keys, likeliest first: Reflex's top ones when it answered on this
// machine, else the suggestion; then those the developer picks most, then the usual ones. "other" only
// when a classifier proposed it: as a filler it tells nothing.
async function kindOfWorkChoices($: $, turn: EdgeeAnnotatedTurn): Promise<string[]> {
  const { value: label } = await $.state.get({ plugin: "edgee", key: "reflexLabel", id: turn.turnId });
  const suggested = turn.suggested.task_type?.value;
  const counts = await kindOfWorkCounts($);
  const mostUsed = Object.keys(counts).filter((v) => TASK_TYPES.includes(v)).sort((x, y) => (counts[y] ?? 0) - (counts[x] ?? 0));
  const ordered = [...(label?.taskTypes ?? []), ...(suggested ? [suggested] : []), ...mostUsed, ...TASK_TYPES.filter((v) => v !== "other")];
  // The suggestion always leads: it is the one the band marks.
  const unique = [...new Set(suggested ? [suggested, ...ordered] : ordered)];
  return unique.slice(0, KIND_OF_WORK_CHOICES);
}

async function kindOfWorkCounts($: $): Promise<Record<string, number>> {
  try {
    const stored = await $.store.get(TASK_TYPE_COUNTS_KEY);
    return stored && typeof stored === "object" ? (stored as Record<string, number>) : {};
  } catch {
    return {};
  }
}

async function countKindOfWork($: $, value: string): Promise<void> {
  try {
    const counts = await kindOfWorkCounts($);
    await $.store.set(TASK_TYPE_COUNTS_KEY, { ...counts, [value]: (counts[value] ?? 0) + 1 });
  } catch {
    // An ordering hint: losing a count only reorders the band's choices.
  }
}

async function answer($: $, turnId: string, field: EdgeeAnnotationField, value: string): Promise<void> {
  if (!vocabulary(field).includes(value)) return;
  const a = await annotationState($);
  if (!a.turns.some((t) => t.turnId === turnId)) return;
  const chosen = value;
  if (field === "task_type") await countKindOfWork($, chosen);
  const updated = await updateAnnotation($, (a) => ({
    ...updateTurn(a, turnId, (t) => ({ ...t, answers: { ...t.answers, [field]: chosen } })),
    surveys: a.surveys.filter((s) => !(s.turnId === turnId && s.field === field)),
  }));
  const saved = updated.turns.find((t) => t.turnId === turnId)!;
  await fixKindOfWorkChoices($);
  followPage($);
  await saveAnswers($, saved, [...new Set([...(saved.unsaved ?? []), field])]);
}

async function skipSurvey($: $): Promise<void> {
  const asking = await currentSurvey($);
  if (!asking) return;
  const { survey } = asking;
  await updateAnnotation($, (a) => ({ ...a, surveys: a.surveys.filter((s) => !(s.turnId === survey.turnId && s.field === survey.field)) }));
  await fixKindOfWorkChoices($);
}

// The kind of work's choices are fixed as it becomes the band's question (its difficulty answered or
// skipped, by when the turn's labels are usually in): a label landing later must not reorder them under
// the developer's finger, where a digit would pick another value than the one read.
async function fixKindOfWorkChoices($: $): Promise<void> {
  const a = await annotationState($);
  const next = a.surveys.find((s) => a.turns.find((t) => t.turnId === s.turnId)?.answers[s.field] === undefined);
  const turn = a.turns.find((t) => t.turnId === next?.turnId);
  if (next?.field !== "task_type" || next.choices || !turn) return;
  const choices = await kindOfWorkChoices($, await withReflex($, turn));
  await updateAnnotation($, (a) => ({
    ...a,
    surveys: a.surveys.map((s) => (s.turnId === next.turnId && s.field === "task_type" && !s.choices ? { ...s, choices } : s)),
  }));
}

// Sends the turn's answers for `fields` (and whether it was interrupted) to the Edgee API. A
// failure keeps them unsaved: the next label refresh sends them again.
async function saveAnswers($: $, stored: EdgeeAnnotatedTurn, fields: EdgeeAnnotationField[]): Promise<void> {
  const sessionId = await $.env.get("EDGEE_SESSION_ID");
  if (!sessionId) return;
  const turn = await withReflex($, stored);
  const { value: reflex } = await $.state.get({ plugin: "edgee", key: "reflexLabel", id: turn.turnId });
  // The proxy's id names the turn's request exactly; listSessionTurns' is matched by time.
  const { value: proxied } = await $.state.get({ plugin: "edgee", key: "turnRequestId", id: turn.turnId });
  const requestId = typeof proxied === "string" && proxied ? proxied : turn.requestId;
  const args: Record<string, unknown> = {
    sessionId,
    turnStartedAt: new Date(turn.startedAt).toISOString(),
    modVersion: MOD_VERSION,
    ...(requestId ? { requestId } : {}),
    ...(turn.aborted ? { aborted: true } : {}),
    ...(reflex
      ? {
        reflex: {
          tier: reflex.tier,
          confidence: reflex.confidence,
          run: reflex.run,
          ...(reflex.taskType ? { taskType: reflex.taskType } : {}),
          ...(reflex.reaction ? { reaction: reflex.reaction } : {}),
        },
      }
      : {}),
  };
  const suggested: Record<string, EdgeeSuggestion> = {};
  for (const field of fields) {
    const value = turn.answers[field];
    if (value === undefined) continue;
    args[field === "task_type" ? "taskType" : field] = value;
    if (turn.suggested[field]) suggested[field] = turn.suggested[field]!;
  }
  if (Object.keys(suggested).length) args.suggested = suggested;
  try {
    await callEdgee($, "annotateTurn", args);
    await updateAnnotation($, (a) => updateTurn(a, turn.turnId, (t) => ({ ...t, unsaved: (t.unsaved ?? []).filter((f) => !fields.includes(f)) })));
  } catch (err) {
    await updateAnnotation($, (a) => ({
      ...updateTurn(a, turn.turnId, (t) => ({ ...t, unsaved: [...new Set([...(t.unsaved ?? []), ...fields])] })),
      notice: `Annotation not saved yet: ${errorText(err)}`,
    }));
  }
}

// Matches the session's turns to the gateway's requests a few times after a turn starts or ends, as savings
// does: a saved answer carries its turn's request id.
function scheduleRequestIds($: $): void {
  const round = ++requestIdsRound;
  for (const ms of REQUEST_ID_DELAYS_MS) {
    $.clock.after(ms, () => {
      if (round === requestIdsRound) void matchRequestIds($).catch(() => {});
    });
  }
}

// What the mod reads of listSessionTurns' rows: the turn start and its request id. Their labels are not
// suggestions: only Reflex suggests.
type ListedTurn = { turnStartedAt: string; requestId?: string };

async function matchRequestIds($: $): Promise<void> {
  const sessionId = await $.env.get("EDGEE_SESSION_ID");
  const a = await annotationState($);
  if (!sessionId || !a.on || a.turns.length === 0) return;
  const value = (await callEdgee($, "listSessionTurns", {
    sessionId,
    turnStarts: a.turns.map((t) => new Date(t.startedAt).toISOString()),
  })) as { turns?: ListedTurn[] } | null;
  // By turn start, not position: turns started or dropped while the API answered shift the positions.
  const listed = new Map((Array.isArray(value?.turns) ? value.turns : []).map((row) => [row.turnStartedAt, row]));
  await updateAnnotation($, (current) => ({
    ...current,
    turns: current.turns.map((t) => {
      const requestId = listed.get(new Date(t.startedAt).toISOString())?.requestId;
      return requestId ? { ...t, requestId } : t;
    }),
  }));
  // Answers a failed call left unsaved go out again, now with the matched request id.
  for (const turn of (await annotationState($)).turns) {
    if (turn.unsaved?.length) await saveAnswers($, turn, turn.unsaved);
  }
}

async function openAnnotationPane($: $, focus?: string, field?: EdgeeAnnotationField): Promise<string> {
  await updateAnnotation($, (a) => ({
    ...a,
    focus: focus ?? a.focus,
    pick: focus && field ? { turnId: focus, field } : undefined,
  }));
  void matchRequestIds($).catch(() => {});
  const opened = await $.ui.open({ id: ANNOTATE_PANE, title: "Edgee annotations", focus: true, closeOnEscape: true });
  const said = opened.isPlaced ? "Edgee annotations pane opened." : `Edgee annotations pane waits: ${opened.reason}`;
  await syncPage($).catch(() => {});
  const { page } = await annotationState($);
  return page ? `${said}\nIn your browser: ${page.url}` : said;
}

async function annotateCommand($: $, arg: string | undefined): Promise<string> {
  if (arg === "on" || arg === "off") {
    await updateAnnotation($, (a) => ({ ...a, on: arg === "on", surveys: arg === "on" ? a.surveys : [] }));
    // The proxy controls the annotation marker on subsequent requests.
    const told = await tellProxy($, arg === "on").catch(() => false);
    if (arg === "off") {
      return told || !(await $.env.get("EDGEE_ANNOTATE"))
        ? "Annotation off for this session."
        : "Annotation off for this session. Requests may still be marked annotated: the local proxy did not answer.";
    }
    const launched = (await $.env.get("EDGEE_ANNOTATE")) === "1";
    return launched
      ? "Annotation on: the band asks about each turn."
      : "Annotation on: the band asks about each turn. Reflex's suggestions need `EDGEE_ANNOTATE=1 edgee launch claude`.";
  }
  if (!(await $.env.get("EDGEE_SESSION_ID"))) return "Not running under Edgee. Start Claude Code with `edgee launch claude`.";
  return openAnnotationPane($);
}

function vocabulary(field: EdgeeAnnotationField): string[] {
  return field === "tier" ? TIERS : field === "task_type" ? TASK_TYPES : REACTIONS;
}

// `new_task` → `new task`.
function human(value: string): string {
  return value.replaceAll("_", " ");
}

function suggestionText(suggestion: EdgeeSuggestion | undefined): string {
  return suggestion ? `Reflex: ${human(suggestion.value)}` : "no suggestion yet";
}

const SURVEY_QUESTIONS: Record<EdgeeAnnotationField, string> = {
  tier: "How hard was the last turn?",
  task_type: "Kind of work for the last turn?",
  reaction: "Your message, about the turn before?",
};

const SURVEY_FIELDS: Record<EdgeeAnnotationField, string> = {
  tier: "difficulty",
  task_type: "kind of work",
  reaction: "reaction",
};

// One question above the prompt: a digit answers while the prompt is empty, 0 skips. The suggested choice is
// marked with who proposed it; the kind of work offers its likeliest choices, then "more…" for the picker.
function surveyView({ Box, Text, Button }: Elements, survey: EdgeeSurvey, turn: EdgeeAnnotatedTurn, choices: string[], columns: number): RenderElement {
  const suggestion = turn.suggested[survey.field];
  const button = (key: string, label: string, hotkey: string, marked = false) =>
    marked
      ? Button({ key, label, hotkey, plain: true, onPress: () => {}, children: [Text({ color: ACCENT, bold: true, children: label })] })
      : Button({ key, label, hotkey, plain: true, onPress: () => {} });
  const options = choices.map((value, i) => {
    const suggested = value === suggestion?.value;
    const label = suggested ? `${human(value)} (Reflex)` : human(value);
    return button(`annot:${survey.field}:${turn.turnId}:${value}`, label, String(i + 1), suggested);
  });
  if (survey.field === "task_type") options.push(button(`annot-change:${turn.turnId}`, "more…", String(choices.length + 1)));
  return Box({
    flexDirection: "row",
    flexWrap: "wrap",
    columnGap: 2,
    width: columns,
    children: [
      Text({ color: ACCENT, bold: true, children: "◆ Annotate" }),
      Text({ children: SURVEY_QUESTIONS[survey.field] }),
      ...options,
      button(`annot-skip:${turn.turnId}`, "skip", "0"),
    ],
  });
}

// The focused turn's three fields as pickers, to set or fix an answer at any time, with the keys
// that work them; then the session's turns with what each classifier said and what the
// developer answered. The pickers come first so a short pane never scrolls them out of view.
function annotationPaneView(elements: Elements, a: EdgeeAnnotation, columns: number): RenderElement {
  const { Box, Text, Button } = elements;
  const turns = a.turns.slice(-PANE_TURNS);
  const focus = a.turns.find((t) => t.turnId === a.focus) ?? turns.at(-1);
  const answered = a.turns.filter((t) => Object.keys(t.answers).length > 0).length;
  const fields: EdgeeAnnotationField[] = ["tier", "task_type", "reaction"];
  const asked = focus ? fields.filter((f) => f !== "reaction" || focus.follows) : []; // a first message reacts to nothing
  // The keyboard starts on the question the pane was opened for, else the first unanswered one.
  const start = a.pick?.turnId === focus?.turnId ? a.pick?.field : asked.find((f) => !focus?.answers[f]);
  const rows = turns.map((t, i) => {
    const said = fields.map((f) => t.answers[f] ?? "·").map(human).join(" · ");
    const proposed = fields.map((f) => (t.suggested[f] ? human(t.suggested[f]!.value) : "·")).join(" · ");
    return Box({
      flexDirection: "row",
      children: [
        Text({ color: t.turnId === focus?.turnId ? ACCENT : undefined, children: t.turnId === focus?.turnId ? "▶ " : "  " }),
        Button({ key: `annot-focus:${t.turnId}`, label: `#${a.turns.length - turns.length + i + 1} ${clockTime(t.startedAt)}`, plain: true, onPress: () => {} }),
        Text({ dimColor: true, children: `  suggested ${proposed}` }),
        Text({ children: `  you ${said}${t.aborted ? "  (interrupted)" : ""}${t.unsaved?.length ? "  (unsaved)" : ""}` }),
      ],
    });
  });
  const editor: RenderElement[] = [];
  if (focus && "Select" in elements) {
    for (const field of asked) {
      const options = vocabulary(field).map((value) => ({ value, label: human(value) }));
      const mine = focus.answers[field];
      editor.push(Box({ flexDirection: "row", columnGap: 1, children: [
        Text({ children: SURVEY_QUESTIONS[field] }),
        mine
          ? Text({ color: ACCENT, children: `✓ you: ${human(mine)}` })
          : Text({ dimColor: true, children: `(${suggestionText(focus.suggested[field])})` }),
      ] }));
      editor.push(elements.Select({
        key: `annot-select:${field}:${focus.turnId}`,
        options,
        value: mine ?? focus.suggested[field]?.value,
        ...(field === start ? { autoFocus: true as const } : {}),
        onSelect: () => {},
      }));
    }
    const closing = a.pick?.turnId === focus.turnId;
    editor.push(Text({ dimColor: true, children: closing
      ? "↑↓ choose · Enter saves and goes back to the prompt · Esc cancels"
      : "↑↓ choose · Enter saves · Tab next question · Esc back to the prompt" }));
  }
  return Box({
    flexDirection: "column",
    width: columns,
    children: [
      Box({ flexDirection: "row", justifyContent: "space-between", children: [
        Text({ color: ACCENT, bold: true, children: "◆ EDGEE ANNOTATIONS" }),
        Text({ dimColor: true, children: `${a.on ? "on" : "off"} · ${answered}/${a.turns.length} turns answered` }),
      ] }),
      ...(editor.length ? [Box({ flexDirection: "column", borderStyle: "round", borderColor: ACCENT, paddingX: 1, children: [
        Text({ bold: true, children: `Turn #${a.turns.indexOf(focus!) + 1} · ${clockTime(focus!.startedAt)}` }),
        ...editor,
      ] })] : []),
      ...(a.notice ? [Text({ color: "red", children: a.notice })] : []),
      Box({ marginTop: 1, children: [Text({ dimColor: true, children: "Turns · suggested and you: difficulty · kind of work · reaction (Tab to a turn, Enter to edit it)" })] }),
      ...(rows.length ? rows : [Text({ dimColor: true, italic: true, children: "no turn yet" })]),
    ],
  });
}

function sumTotals(totals: Record<string, EdgeeModelTotals>): EdgeeModelTotals {
  return Object.values(totals).reduce(
    (s, t) => ({ requests: s.requests + t.requests, input: s.input + t.input, cached: s.cached + t.cached, output: s.output + t.output }),
    { requests: 0, input: 0, cached: 0, output: 0 },
  );
}

// The share of the input the prompt cache served.
function cacheHit({ input, cached }: EdgeeModelTotals): number {
  return input + cached > 0 ? cached / (input + cached) : 0;
}

// The gateway may name the served model without its provider (`qwen3-coder-next`):
// find it in the catalog to label and color it like the rest.
function withProvider(model: string, catalog: string[]): string {
  return model.includes("/") ? model : (catalog.find((m) => m.endsWith(`/${model}`)) ?? model);
}

function providerColor(model: string): string {
  return PROVIDER_COLORS[model.split("/")[0] ?? ""] ?? (model.startsWith("claude") ? "#D97757" : "white");
}

function bare(model: string): string {
  return model.replace(/\[.*\]$/, "").split("/").pop() ?? model;
}

// `claude-opus-5-5[1m]` and `anthropic/claude-opus-5-5-20260101` are the same model.
function sameModel(requested: string, served: string): boolean {
  const a = bare(requested).toLowerCase();
  const b = bare(served).toLowerCase();
  return a.startsWith(b) || b.startsWith(a);
}

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function fit(text: string, width: number): string {
  return text.length > width ? `${text.slice(0, width - 1)}…` : text.padEnd(width);
}

function short(n: number): string {
  if (n >= 1_000_000) return `${+(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${+(n / 1_000).toFixed(1)}k`;
  return String(n);
}

function clockTime(ms: number, seconds = false): string {
  const d = new Date(ms);
  const parts = [d.getHours(), d.getMinutes(), ...(seconds ? [d.getSeconds()] : [])];
  return parts.map((n) => String(n).padStart(2, "0")).join(":");
}
