export type EdgeeReroute = { model: string; expiresAt: number; effort?: string };

export type EdgeeRequest = {
  at: number;
  durationMs: number;
  requested: string;
  served: string | null;
  input: number;
  cached: number;
  output: number;
  subagent: boolean;
};

export type EdgeePicker = {
  filter?: string;
  notice?: string;
  failed?: boolean;
  pending?: string; // the model a pick is applying (OFF to clear), until the gateway answers
  frame?: number; // the pending spinner's frame
};

export type EdgeeModelTotals = { requests: number; input: number; cached: number; output: number };

// Nano-USD from session analytics; null is unavailable, never an assumed zero.
export type EdgeeSavings = { compression: number | null; rerouting: number | null; remaining: number | null; stale?: boolean };

// What the session page already has, so each value is sent once; `pending` waits for a call that failed.
export type EdgeeMetadata = {
  native: string | null; // the conversation these belong to: a /clear starts a new one
  repo: string | null;
  title: string | null;
  pending: { tool: "addSessionCommit" | "addSessionPullRequest"; value: string }[];
  sent: string[];
};

declare module "claude-code" {
  interface PluginState {
    "edgee": {
      metadata: EdgeeMetadata;
      reroute: EdgeeReroute | null;
      requests: EdgeeRequest[];
      models: Record<string, EdgeeModelTotals>;
      catalog: string[];
      picker: EdgeePicker;
      minimized: boolean;
      savings: EdgeeSavings;
    };
  }
}
