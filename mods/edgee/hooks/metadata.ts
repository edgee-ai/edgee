// Pure helpers behind the session metadata the mod reports to Edgee: nothing here
// touches `$`, so each is tested on its own.

export type Pending = { tool: "addSessionCommit" | "addSessionPullRequest"; value: string };

/**
 * The session's title out of the transcript rows `titleRows` selects: the last
 * `/rename` title (`custom-title`), else the last generated one (`ai-title`).
 */
export function titleFromRows(rows: string): string | undefined {
  let custom: string | undefined;
  let generated: string | undefined;
  for (const line of rows.split("\n")) {
    let row: { type?: unknown; customTitle?: unknown; aiTitle?: unknown };
    try {
      row = JSON.parse(line);
    } catch {
      continue;
    }
    if (row.type === "custom-title" && typeof row.customTitle === "string") {
      custom = row.customTitle.trim() || custom;
    } else if (row.type === "ai-title" && typeof row.aiTitle === "string") {
      generated = row.aiTitle.trim() || generated;
    }
  }
  return custom ?? generated;
}

/** Selects the title rows by grep: a long session's transcript is over the 4 MiB `$.fs.read` takes. */
export const titleRows = (path: string): string[] => [
  "grep",
  "-E",
  "--no-filename",
  '^[{]"type":"(custom-title|ai-title)"',
  path,
];

const COMMIT = /(?:^|[\s;&|(])git\s+(?:-\S+\s+(?:\S+\s+)?)*commit(?:\s|$)/;
const COMMIT_LINE = /^\[[^\]\n]+ ([0-9a-f]{7,40})\]/gm;

/**
 * The abbreviated SHAs a `git commit` command printed (`[main abc1234] message`).
 * Empty for any other command: a SHA in some other output is not this session's commit.
 */
export function commitShas(command: string, stdout: string): string[] {
  if (!COMMIT.test(command)) return [];
  return [...new Set([...stdout.matchAll(COMMIT_LINE)].map((m) => m[1]!))];
}

const PR_COMMAND = /(?:^|[\s;&|(])(?:gh\s+pr\s+(?:create|edit|ready|reopen)|glab\s+mr\s+(?:create|update))(?:\s|$)/;
const PR_URL = /https?:\/\/[^\s/]+\/[^\s/]+\/[^\s]+?\/(?:pull|merge_requests)\/\d+/g;

/**
 * The pull request URLs a `gh pr create|edit|ready` (or `glab mr`) command printed.
 * `gh pr view` and `list` are excluded on purpose: they show other people's PRs.
 */
export function pullRequestUrls(command: string, stdout: string): string[] {
  if (!PR_COMMAND.test(command)) return [];
  return [...new Set(stdout.match(PR_URL) ?? [])];
}

/**
 * Drops `user:password@` from a URL-shaped remote, as `git::strip_userinfo` does in the
 * CLI, so a token embedded in an HTTPS remote never leaves the machine. scp-style
 * `git@host:owner/repo` has no secret and passes through.
 */
export function stripUserinfo(remote: string): string {
  return remote.trim().replace(/^([a-z][a-z0-9+.-]*:\/\/)[^/@]*@/i, "$1");
}
