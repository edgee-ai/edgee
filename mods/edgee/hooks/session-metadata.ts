// Session metadata for the Edgee session page, reported from what the session does
// instead of asking the model to call the Edgee MCP tools:
//
//   repo     setSessionGitRepo       the session's origin remote, once per conversation
//   name     setSessionName          the title Claude Code generated, or the /rename one
//   commits  addSessionCommit        each `git commit` a Bash call ran
//   PRs      addSessionPullRequest   each `gh pr create|edit|ready` a Bash call ran
//
// Everything rides the `edgee` MCP server `edgee launch claude` injects, so the mod holds
// no credentials. Registered by `edgee.ts`: a plugin names one hooks module. A call that fails (the session is not in the usage store yet) stays
// queued and is retried when the next turn starts or ends. Never blocks a turn or a tool.

import type { EngineInterface, On } from "claude-code";
import type { EdgeeMetadata } from "../types/index.d.ts";
import { commitShas, pullRequestUrls, stripUserinfo, titleFromRows, titleRows } from "./metadata";
import type { Pending } from "./metadata";

type $ = EngineInterface;

const SERVER = "edgee";
const metadata = { plugin: "edgee", key: "metadata" } as const;
const EMPTY: EdgeeMetadata = { native: null, repo: null, title: null, pending: [], sent: [] };
const MAX_PENDING = 50;
const MAX_SENT = 200;
// A title is looked for before each model request until one is accepted; usage that
// maps the session lands in batches, so a refused attempt waits before the next.
const STEP_RETRY_MS = 15_000;

let syncing = false;
let syncAgain = false;
let lastStepTry = 0;
// State updates run one at a time: a Bash hook and a sync round both read and write it.
let writes: Promise<unknown> = Promise.resolve();

// `tool.call` is this module's own; `turn.start`, `turn.complete` and `turn.step` already
// have a hook in `edgee.ts`, and a plugin may not register one event twice without a
// matcher, so that hook calls `onTurnStart`, `onTurnComplete` and `onTurnStep`.
export function registerSessionMetadata(on: On) {
  // Subagents' Bash calls count too: they commit on this session's behalf.
  on("tool.call", { tool: "Bash" }, async ($, e, next) => {
    const ran = await next(e);
    if (ran.deny === undefined && ran.isError !== true) {
      void collect($, e.command, stdoutOf(ran)).catch(() => {});
    }
    return ran;
  });
}

// A /rename since the last turn, and anything a failed call left queued.
export function onTurnStart($: $, agentId: string | undefined): void {
  if (!agentId) void sync($, true).catch(() => {});
}

export function onTurnComplete($: $, agentId: string | undefined): void {
  if (!agentId) void sync($, true).catch(() => {});
}

// A plan and its implementation run as one turn: name the session while it runs.
export async function onTurnStep($: $): Promise<void> {
  try {
    const now = await $.clock.now();
    if ((await titled($)) || now - lastStepTry < STEP_RETRY_MS) return;
    lastStepTry = now;
    void sync($, false).catch(() => {});
  } catch {
    // a model request never waits on, or fails with, the session page
  }
}

async function titled($: $): Promise<boolean> {
  return (await $.state.get(metadata)).value?.title != null;
}

// `full` also sends the repo and the queued commits and pull requests; without it, the title alone.
async function sync($: $, full: boolean): Promise<void> {
  if (syncing) {
    syncAgain = syncAgain || full;
    return;
  }
  syncing = true;
  try {
    const sessionId = await $.env.get("EDGEE_SESSION_ID");
    if (!sessionId) return;
    // A /clear starts a new conversation under the same launch id: it has no repo or name yet.
    const native = await $.session.id();
    await update($, (m) => (m.native === native ? m : { ...m, native, repo: null, title: null }));

    // The first failing call ends the round: they all fail the same way until usage lands.
    if (full) await sendRepo($, sessionId);
    await sendTitle($, sessionId);
    if (full) await flush($, sessionId);
  } finally {
    syncing = false;
    if (syncAgain) {
      const again = syncAgain;
      syncAgain = false;
      void sync($, again).catch(() => {});
    }
  }
}

async function sendRepo($: $, sessionId: string): Promise<void> {
  if ((await read($)).repo !== null) return;
  const remote = (await $.session.repo())?.remote;
  if (!remote) return;
  const repo = stripUserinfo(remote);
  await callEdgee($, "setSessionGitRepo", { sessionId, repo });
  await update($, (m) => ({ ...m, repo }));
}

async function sendTitle($: $, sessionId: string): Promise<void> {
  const { transcriptPath } = await $.session.info();
  const rows = await $.process.run(titleRows(transcriptPath));
  const name = rows.exitCode === 0 ? titleFromRows(rows.stdout) : undefined;
  if (!name || name === (await read($)).title) return;
  await callEdgee($, "setSessionName", { sessionId, name });
  await update($, (m) => ({ ...m, title: name }));
}

// The API drops a commit it receives before the session has a repo, so they wait for it.
async function flush($: $, sessionId: string): Promise<void> {
  if ((await read($)).repo === null) return;
  for (const item of (await read($)).pending) {
    const args = item.tool === "addSessionCommit" ? { sessionId, commit: item.value } : { sessionId, pullRequest: item.value };
    await callEdgee($, item.tool, args);
    await update($, (m) => ({
      ...m,
      pending: m.pending.filter((p) => !(p.tool === item.tool && p.value === item.value)),
      sent: [...m.sent, item.value].slice(-MAX_SENT),
    }));
  }
}

// Reads what a Bash call printed, queues the commits and pull requests in it, and sends them.
async function collect($: $, command: string, stdout: string): Promise<void> {
  const found: Pending[] = [];
  for (const sha of commitShas(command, stdout)) {
    const full = await resolveCommit($, sha);
    if (full) found.push({ tool: "addSessionCommit", value: full });
  }
  for (const url of pullRequestUrls(command, stdout)) found.push({ tool: "addSessionPullRequest", value: url });
  if (found.length === 0) return;
  await update($, (m) => {
    const known = new Set([...m.sent, ...m.pending.map((p) => p.value)]);
    const fresh = found.filter((p) => !known.has(p.value));
    return fresh.length === 0 ? m : { ...m, pending: [...m.pending, ...fresh].slice(-MAX_PENDING) };
  });
  await sync($, true);
}

// The full SHA, when the commit exists in the session's repository: a commit made in some
// other checkout is not this session's.
async function resolveCommit($: $, sha: string): Promise<string | null> {
  const found = await $.process.run(["git", "rev-parse", "--verify", "--quiet", `${sha}^{commit}`], {
    cwd: await $.session.root(),
  });
  const full = found.stdout.trim();
  return found.exitCode === 0 && /^[0-9a-f]{40,64}$/.test(full) ? full : null;
}

function stdoutOf(ran: { result?: unknown; text?: string }): string {
  const result = ran.result;
  if (typeof result === "object" && result !== null && "stdout" in result && typeof result.stdout === "string") {
    return result.stdout;
  }
  return typeof ran.text === "string" ? ran.text : "";
}

async function read($: $): Promise<EdgeeMetadata> {
  return (await $.state.get(metadata)).value ?? EMPTY;
}

function update($: $, change: (m: EdgeeMetadata) => EdgeeMetadata): Promise<void> {
  const next = writes.then(async () => {
    const current = await read($);
    const changed = change(current);
    if (changed !== current) await $.state.set(metadata, changed);
  });
  writes = next.catch(() => {});
  return next;
}

async function callEdgee($: $, tool: string, args: Record<string, unknown>): Promise<void> {
  const result = await $.mcp.call(SERVER, tool, args);
  if (result.isError) {
    const text = (result.content ?? [])
      .flatMap((b) => (b.type === "text" && typeof b.text === "string" ? [b.text] : []))
      .join("\n");
    throw new Error(text || `${tool} failed`);
  }
}
