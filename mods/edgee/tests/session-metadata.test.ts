import { expect, test } from "claude-code/testing";

import { commitShas, pullRequestUrls, stripUserinfo, titleFromRows } from "../hooks/metadata";

const SHA = "0123456789abcdef0123456789abcdef01234567";
const TITLE = '{"type":"ai-title","aiTitle":"Fix the build","sessionId":"n-1"}';
const RENAME = '{"type":"custom-title","customTitle":"Mine","sessionId":"n-1"}';

const ok = { value: { content: [{ type: "text", text: "ok" }], isError: false } };
const refused = { value: { content: [{ type: "text", text: "Session not available yet" }], isError: true } };
const run = (exitCode: number, stdout = "") => ({
  value: { exitCode, stdout, stderr: "", isStdoutTruncated: false, isStderrTruncated: false },
});

const wait = (ms: number) => new Promise((resolve) => (globalThis as any).setTimeout(resolve, ms));
const until = async (check: () => boolean) => {
  for (let i = 0; i < 100 && !check(); i++) await wait(5);
  expect(check()).toBe(true);
};
const quiet = () => wait(40); // the hooks report in the background: let any call land before asserting none did

type Call = { tool: string; args: Record<string, unknown> };

// What the engine answers beneath the mod: Edgee's MCP server, git, grep and the Bash tool.
function setup(
  $: any,
  on: any,
  world: {
    rows?: string;
    remote?: string | null;
    native?: string;
    reply?: () => unknown;
    bash?: { stdout: string; isError?: boolean };
    commitExists?: boolean;
    launch?: string | undefined;
  } = {},
) {
  const calls: Call[] = [];
  const state = { rows: "", remote: "https://tok:x@github.com/edgee-ai/edgee.git" as string | null, native: "n-1", reply: () => ok, launch: "launch-1" as string | undefined, ...world };
  on("env.get", (_: unknown, e: { name: string }) => ({ value: e.name === "EDGEE_SESSION_ID" ? state.launch : undefined }));
  on("clock.now", () => ({ value: 0 }));
  on("session.id", () => ({ value: state.native }));
  on("session.root", () => ({ value: "/work/repo" }));
  on("session.repo", () => ({ value: state.remote ? { root: "/work/repo", remote: state.remote, internal: false, name: null } : null }));
  on("session.info", () => ({ value: { transcriptPath: "/t/n-1.jsonl" } }));
  on("turn.start", (_: unknown, e: { turnId: string }) => ({ turnId: e.turnId }));
  on("turn.complete", () => ({ text: "" }));
  on("process.run", (_: unknown, e: { argv: string[] }) => {
    if (e.argv[0] === "grep") return run(state.rows ? 0 : 1, state.rows);
    if (e.argv[0] === "git") return state.commitExists === false ? run(1) : run(0, `${SHA}\n`);
    return run(1);
  });
  on("mcp.call", (_: unknown, e: { server: string; tool: string; args: Record<string, unknown> }) => {
    expect(e.server).toBe("edgee");
    calls.push({ tool: e.tool, args: e.args });
    return state.reply();
  });
  on("tool.call", { tool: "Bash" }, () => ({
    result: { stdout: state.bash?.stdout ?? "", stderr: "" },
    text: state.bash?.stdout ?? "",
    ...(state.bash?.isError ? { isError: true } : {}),
  }));
  return { calls, state };
}

const turnStart = ($: any, turnId = "t1") => $.turn.start({ text: "hi", turnId });
const bash = ($: any, command: string) => $.tool.call({ tool: "Bash", command });
const names = (calls: Call[]) => calls.map((c) => c.tool);

test("metadata helpers read titles, commits, pull requests and remotes", async () => {
  expect(titleFromRows(TITLE)).toBe("Fix the build");
  expect(titleFromRows(`${TITLE}\n${RENAME}\n${TITLE}`)).toBe("Mine"); // /rename beats the generated one
  expect(titleFromRows("not json\n")).toBeUndefined();

  expect(commitShas("git commit -m x", "[main abc1234] x\n 1 file changed")).toEqual(["abc1234"]);
  expect(commitShas("cd sub && git commit --amend --no-edit", "[feat/x 0123abc] x")).toEqual(["0123abc"]);
  expect(commitShas("git -C sub commit -m x", "[main abc1234] x")).toEqual(["abc1234"]);
  expect(commitShas("git log", "[main abc1234] x")).toEqual([]);
  expect(commitShas("git commit -m x", "nothing to commit")).toEqual([]);

  const url = "https://github.com/edgee-ai/edgee/pull/12";
  expect(pullRequestUrls("gh pr create --fill", `Creating pull request\n${url}\n`)).toEqual([url]);
  expect(pullRequestUrls("gh pr edit 12 --title x", `${url}\n`)).toEqual([url]);
  expect(pullRequestUrls("gh pr view 12", `${url}\n`)).toEqual([]);
  expect(pullRequestUrls("gh pr list", `${url}\n`)).toEqual([]);

  expect(stripUserinfo("https://tok:x@github.com/o/r.git")).toBe("https://github.com/o/r.git");
  expect(stripUserinfo("git@github.com:o/r.git")).toBe("git@github.com:o/r.git");
});

test("a turn reports the repo without credentials and the title Claude Code generated", async ($, on) => {
  const { calls } = setup($, on, { rows: TITLE });
  await turnStart($);
  await until(() => calls.length === 2);
  expect(calls).toEqual([
    { tool: "setSessionGitRepo", args: { sessionId: "launch-1", repo: "https://github.com/edgee-ai/edgee.git" } },
    { tool: "setSessionName", args: { sessionId: "launch-1", name: "Fix the build" } },
  ]);

  // Nothing changed: the next turn sends nothing.
  await turnStart($, "t2");
  await quiet();
  expect(calls.length).toBe(2);
});

test("a /rename since the last turn is sent, and is not sent twice", async ($, on) => {
  const { calls, state } = setup($, on, { rows: TITLE });
  await turnStart($);
  await until(() => calls.length === 2);

  state.rows = `${TITLE}\n${RENAME}`;
  await turnStart($, "t2");
  await until(() => calls.length === 3);
  expect(calls[2]).toEqual({ tool: "setSessionName", args: { sessionId: "launch-1", name: "Mine" } });

  await turnStart($, "t3");
  await quiet();
  expect(calls.length).toBe(3);
});

test("a git commit is reported with its full SHA, after the repo", async ($, on) => {
  const { calls } = setup($, on, { bash: { stdout: "[main 0123456] feat: x\n 2 files changed" } });
  await bash($, "cd cli && git commit -m 'feat: x'");
  await until(() => calls.length === 2);
  expect(calls).toEqual([
    { tool: "setSessionGitRepo", args: { sessionId: "launch-1", repo: "https://github.com/edgee-ai/edgee.git" } },
    { tool: "addSessionCommit", args: { sessionId: "launch-1", commit: SHA } },
  ]);

  // The same commit seen again is not sent again.
  await bash($, "git commit --amend --no-edit");
  await quiet();
  expect(names(calls)).toEqual(["setSessionGitRepo", "addSessionCommit"]);
});

test("a commit stays queued while the session has no repo, then is sent once it has one", async ($, on) => {
  const { calls, state } = setup($, on, { remote: null, bash: { stdout: "[main 0123456] x" } });
  await bash($, "git commit -m x");
  await quiet();
  expect(calls).toEqual([]); // the API drops a commit it gets before a repo: wait

  state.remote = "git@github.com:edgee-ai/edgee.git";
  await turnStart($);
  await until(() => calls.length === 2);
  expect(names(calls)).toEqual(["setSessionGitRepo", "addSessionCommit"]);
});

test("a failed, unrelated or foreign commit is not reported", async ($, on) => {
  const { calls, state } = setup($, on, { bash: { stdout: "[main 0123456] x", isError: true } });
  await bash($, "git commit -m x"); // the tool failed
  state.bash = { stdout: "[main 0123456] x" };
  await bash($, "git log --oneline"); // not a commit
  state.commitExists = false;
  await bash($, "git commit -m x"); // made in another checkout: not in the session's repo
  await quiet();
  expect(names(calls)).not.toContain("addSessionCommit");
});

test("a pull request is reported when created or edited, never when only viewed", async ($, on) => {
  const url = "https://github.com/edgee-ai/edgee/pull/12";
  const { calls, state } = setup($, on, { bash: { stdout: `Creating pull request\n${url}\n` } });
  await bash($, "gh pr create --fill");
  await until(() => names(calls).includes("addSessionPullRequest"));
  expect(calls.at(-1)).toEqual({ tool: "addSessionPullRequest", args: { sessionId: "launch-1", pullRequest: url } });

  const before = calls.length;
  await bash($, "gh pr view 12"); // other people's PRs are not this session's
  await bash($, "gh pr edit 12 --title y"); // already sent
  state.bash = { stdout: "https://github.com/edgee-ai/edgee/pull/13\n" };
  await bash($, "gh pr edit 13 --title y");
  await until(() => calls.length === before + 1);
  expect(calls.at(-1)?.args.pullRequest).toBe("https://github.com/edgee-ai/edgee/pull/13");
});

test("a call the API refused is retried at the next turn", async ($, on) => {
  const { calls, state } = setup($, on, { rows: TITLE, reply: () => refused });
  await turnStart($);
  await until(() => calls.length === 1); // the first refusal ends the round
  await quiet();
  expect(calls.length).toBe(1);

  state.reply = () => ok;
  await turnStart($, "t2");
  await until(() => calls.length === 3);
  expect(names(calls)).toEqual(["setSessionGitRepo", "setSessionGitRepo", "setSessionName"]);
});

test("a /clear starts a new conversation that gets its own repo and name", async ($, on) => {
  const { calls, state } = setup($, on, { rows: TITLE });
  await turnStart($);
  await until(() => calls.length === 2);

  state.native = "n-2";
  await turnStart($, "t2");
  await until(() => calls.length === 4);
  expect(names(calls)).toEqual(["setSessionGitRepo", "setSessionName", "setSessionGitRepo", "setSessionName"]);
});

test("outside an Edgee launch nothing is sent", async ($, on) => {
  const { calls } = setup($, on, { rows: TITLE, bash: { stdout: "[main 0123456] x" }, launch: undefined });
  await turnStart($);
  await bash($, "git commit -m x");
  await quiet();
  expect(calls).toEqual([]);
});
