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

// Annotation mode (`EDGEE_ANNOTATE=1 edgee launch claude`): the developer's own labels on each turn.
export type EdgeeAnnotationField = "tier" | "task_type" | "reaction";

// A label Reflex, on this machine, proposed for a field.
export type EdgeeSuggestion = { value: string; source: "reflex" };

export type EdgeeAnnotatedTurn = {
  turnId: string;
  startedAt: number;
  ended?: boolean;
  aborted?: boolean;
  follows?: boolean; // a turn came before it in the session: its message reacts to that turn
  requestId?: string; // the gateway's turn start, once matched
  suggested: Partial<Record<EdgeeAnnotationField, EdgeeSuggestion>>;
  answers: Partial<Record<EdgeeAnnotationField, string>>;
  unsaved?: EdgeeAnnotationField[]; // answers the Edgee API has not stored yet
};

// Reflex's label for a message, from the server `edgee launch claude` runs on this machine;
// taskTypes are its likeliest kinds of work, best first (taskType is the first); reaction is what the message
// says of the turn before, read with that exchange (follow-ups only).
export type EdgeeReflexLabel = {
  tier: string;
  confidence: number;
  taskType?: string;
  taskTypes?: string[];
  reaction?: string;
  run: string;
};

// One question the band asks: a field of a turn.
// `choices`: the kind of work's choices, fixed when it becomes the band's question.
export type EdgeeSurvey = { field: EdgeeAnnotationField; turnId: string; choices?: string[] };

export type EdgeeAnnotation = {
  on: boolean;
  turns: EdgeeAnnotatedTurn[];
  surveys: EdgeeSurvey[]; // the band asks the first
  focus?: string; // the turn the annotation pane edits
  // The one question the pane was opened for (the band's "change…"): picking it closes the pane.
  pick?: { turnId: string; field: EdgeeAnnotationField };
  notice?: string;
  // The annotation page Reflex's daemon serves for every session: while it is in view, it asks and the band stays quiet.
  page?: { url: string; inView: boolean };
};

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
      annotation: EdgeeAnnotation;
      reflexLabel: StateFamily<EdgeeReflexLabel>; // per turn, Reflex on this machine's label for its message
      turnRequestId: StateFamily<string>; // per turn, the gateway's id for its first request, as launch's proxy kept it
    };
  }
}
