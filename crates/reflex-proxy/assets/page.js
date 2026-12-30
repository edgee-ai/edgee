"use strict";

// Links carry a one-time code, spent here for the credential. That stays in this tab across
// reloads, never in copied URLs, history or HTTP paths.
let token = null;
try {
  token = sessionStorage.getItem("reflex");
} catch {
  // Storage disabled: the credential lasts until the page is reloaded.
}

const POLL_MS = 1500;
const QUESTIONS = [
  { field: "tier", ask: "Difficulty", values: ["low", "medium", "high", "max"] },
  {
    field: "task_type",
    ask: "Kind of work",
    values: ["code_review", "debugging", "testing", "documentation", "question", "frontend", "backend", "data", "infrastructure", "refactoring", "other"],
  },
  {
    field: "reaction",
    ask: "Reaction to the turn before",
    values: ["approval", "refinement", "correction", "abandon", "question", "new_task", "other"],
  },
];
const KEYS = "1234567890-";

let state = null; // what the daemon last said: every session's turns
let drawn = ""; // the state on screen, as text
let connected = true;
let selected = null; // a turn id
let following = true; // showing the newest turn, and moving on with it
let active = null; // the field the digit keys answer
const saving = new Map(); // "turn field" → the newest value chosen, until the API confirms it
const failed = new Map(); // "turn field" → { value, why }
const open = new Set(); // the replies unfolded

const $ = (id) => document.getElementById(id);
const slot = (turn, field) => `${turn.id} ${field}`;
const human = (value) => {
  const words = value.replaceAll("_", " ");
  return words[0].toUpperCase() + words.slice(1);
};
const asked = (turn) => QUESTIONS.filter((q) => q.field !== "reaction" || turn.follows);
// What the developer chose, saved or on its way: it moves the keyboard on.
const answer = (turn, field) => saving.get(slot(turn, field)) ?? turn.answers[field];
const unanswered = (turn) => asked(turn).find((q) => !answer(turn, q.field));
// Only what the API confirmed counts as labeled.
const unsaved = (turn) => asked(turn).find((q) => !turn.answers[q.field]);
const current = () => state?.turns.find((t) => t.id === selected);
// Several agents on the page: each turn says whose it is.
const several = () => (state?.agents?.length ?? 0) > 1;

// Text goes in as text: messages are never parsed as HTML.
function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(props)) {
    if (name.startsWith("on")) node.addEventListener(name.slice(2), value);
    else if (value === true) node.setAttribute(name, "");
    else if (value !== false && value != null) node.setAttribute(name, value);
  }
  node.append(...children.filter((c) => c != null));
  return node;
}

const reflexIcon = (alt = "") => el("img", { src: "/reflex-icon.svg", alt });

function select(id) {
  selected = id;
  following = id === state.turns.at(-1)?.id;
  active = null;
  draw();
}

function drawTurns() {
  const list = $("turns");
  const top = list.scrollTop;
  const done = state.turns.filter((t) => !unsaved(t)).length;
  $("count").textContent = `${done} of ${state.turns.length} labeled`;
  list.replaceChildren(
    ...state.turns.toReversed().map((turn) => {
      const saved = asked(turn).filter((q) => turn.answers[q.field]).length;
      const when = new Date(turn.startedAt).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
      return el("li", {},
        el("button", { class: "row", "data-key": `row ${turn.id}`, "aria-current": turn.id === selected ? "true" : null, onclick: () => select(turn.id) },
          el("span", { class: "said" }, turn.message.slice(0, 120)),
          el("span", { class: "dots", role: "img", "aria-label": `${saved} of ${asked(turn).length} saved` },
            ...asked(turn).map((q) => el("i", { class: turn.answers[q.field] ? "done" : saving.has(slot(turn, q.field)) ? "saving" : null }))),
          el("span", { class: "when" }, several() ? `${turn.agent} · ${when}` : when)));
    }),
  );
  list.scrollTop = top;
}

function fold(turn, name, title, text) {
  if (!text) return null;
  const key = `${name} ${turn.id}`;
  return el("details", {
    open: open.has(key),
    ontoggle: (e) => (e.target.open ? open.add(key) : open.delete(key)),
  }, el("summary", { "data-key": key }, title), el("div", {}, text));
}

function hint(turn, question) {
  const suggestion = turn.suggested[question.field];
  if (suggestion) return el("p", { class: "hint" }, reflexIcon(), `Reflex: ${human(suggestion)}`);
  if (turn.reflex === "reading") return el("p", { class: "hint" }, "Reflex is reading this message");
  return el("p", { class: "hint" }, "No suggestion");
}

function drawQuestion(turn, question) {
  const { field, ask, values } = question;
  const given = answer(turn, field);
  const failure = failed.get(slot(turn, field));
  return el("div", { class: `question${active === field ? " active" : ""}`, role: "group", "aria-label": ask },
    el("div", {}, el("h3", {}, ask), hint(turn, question)),
    el("div", { class: "choices" }, ...values.map((value, i) => {
      const suggested = value === turn.suggested[field];
      return el("button", {
        class: `choice${suggested ? " suggested" : ""}`,
        "data-key": `choice ${turn.id} ${field} ${value}`,
        "aria-pressed": String(value === given),
        "aria-busy": value === given && saving.has(slot(turn, field)) ? "true" : null,
        disabled: !connected,
        onclick: () => save(turn.id, field, value),
      }, el("kbd", { "aria-hidden": "true" }, KEYS[i]), human(value), suggested ? reflexIcon("suggested by Reflex") : null);
    })),
    failure
      ? el("p", { class: "error", role: "alert" }, `${human(failure.value)} was not saved. ${failure.why}.`,
        el("button", { onclick: () => save(turn.id, field, failure.value) }, "Try again"))
      : null);
}

function drawNext(turn) {
  if (unsaved(turn)) return null;
  const next = state.turns.findLast((t) => t.id !== turn.id && unsaved(t));
  return el("div", { class: "next" },
    el("p", {}, next ? "This turn is labeled." : "Every turn is labeled. The next one appears here."),
    next ? el("button", { class: "go", "data-key": "next", onclick: () => select(next.id) }, "Label another turn") : null);
}

function drawEmpty() {
  const text = state.agents.length
    ? `Send a message in ${state.agent}. It appears here with what Reflex makes of it.`
    : "Start an annotated session in a terminal, for example: EDGEE_ANNOTATE=1 edgee launch claude";
  return [el("div", { class: "empty" }, reflexIcon(), el("h2", {}, "No turns yet"), el("p", {}, text))];
}

function drawTurn(turn) {
  const long = turn.message.length > 280;
  return [
    el("div", { class: "exchange" },
      el("p", { class: "label" }, several() ? `Your message to ${turn.agent}` : "Your message"),
      el("blockquote", { tabindex: long ? "0" : null }, turn.message),
      fold(turn, "reply", "Agent reply", turn.reply),
      fold(turn, "before", "Agent reply before this message", turn.before)),
    el("div", { class: "card" }, ...asked(turn).map((q) => drawQuestion(turn, q))),
    drawNext(turn),
  ].filter(Boolean);
}

function drawStatus() {
  const [is, text] = !connected
    ? ["ended", "Disconnected. Reflex stops a while after your last session ends."]
    : ["live", several() ? "Following your sessions" : "Following your session"];
  const status = $("status");
  if (status.textContent !== text) status.textContent = text;
  status.dataset.is = is;
}

function draw() {
  drawStatus();
  if (!state) return;
  if (following || !current()) selected = state.turns.at(-1)?.id ?? null;
  const turn = current();
  // Another turn on screen: the keys answer its first open question, not the last one's field.
  if (turn && (!active || $("turn").dataset.turn !== selected || !asked(turn).some((q) => q.field === active))) {
    active = (unanswered(turn) ?? asked(turn)[0]).field;
  }
  // The keyboard and the reader's place survive a redraw.
  const focused = document.activeElement?.dataset?.key;
  const scrolled = document.querySelector("blockquote")?.scrollTop ?? 0;
  const shown = $("turn").dataset.turn;
  document.body.classList.toggle("empty-page", !turn);
  drawTurns();
  $("turn").dataset.turn = selected ?? "";
  $("turn").replaceChildren(...(turn ? drawTurn(turn) : drawEmpty()));
  if (turn && shown === selected) document.querySelector("blockquote").scrollTop = scrolled;
  if (focused) document.querySelector(`[data-key="${CSS.escape(focused)}"]`)?.focus({ preventScroll: true });
}

function take(next, changed = false) {
  const text = JSON.stringify(next);
  const back = !connected;
  connected = true;
  // A finished turn gives way to the newest; one still being labeled stays.
  const added = next.turns.at(-1)?.id !== state?.turns.at(-1)?.id;
  state = next;
  const shown = current();
  if (added && following && shown && (unsaved(shown) || [...saving.keys()].some((k) => k.startsWith(`${shown.id} `)))) {
    following = false;
  }
  if (text === drawn && !back && !changed) return;
  drawn = text;
  draw();
}

async function request(path, body) {
  const sent = token;
  const headers = { authorization: `Bearer ${sent}` };
  if (body) headers["content-type"] = "application/json";
  const response = await fetch(path, {
    method: body ? "POST" : "GET",
    headers,
    body: JSON.stringify(body),
    redirect: "error",
  });
  // Refused: unless a newer link replaced the credential meanwhile.
  if (response.status === 401 && token === sent) {
    token = null;
    try { sessionStorage.removeItem("reflex"); } catch {}
    location.reload();
  }
  return response;
}

// One save per answer at a time; a value chosen meanwhile goes next, so the newest choice wins.
async function save(id, field, value) {
  const key = `${id} ${field}`;
  if (!connected) return;
  failed.delete(key);
  const busy = saving.has(key);
  saving.set(key, value);
  const turn = current();
  if (turn?.id === id) active = unanswered(turn)?.field ?? field;
  draw();
  if (busy) return;
  let sent;
  let failure = null;
  let latest = null;
  while (sent !== saving.get(key)) {
    sent = saving.get(key);
    try {
      const response = await request("/answer", { turnId: id, field, value: sent });
      const body = await response.json();
      if (!response.ok) throw new Error(body.detail);
      latest = body;
      failure = null;
    } catch (err) {
      const why = err instanceof TypeError ? "Reflex did not answer" : String(err.message).replace(/\.$/, "");
      failure = { value: sent, why };
    }
  }
  saving.delete(key);
  saves += 1;
  if (failure) {
    failed.set(key, failure);
    if (current()?.id === id) active = field;
  }
  // Through `take`, so a turn that arrived meanwhile does not take the keyboard.
  if (latest) take(latest, true);
  else draw();
}

// Counts finished saves: a read sent before one may hold the state from before it.
let saves = 0;
let timer;
async function poll() {
  clearTimeout(timer);
  if (!token) {
    $("status").dataset.is = "ended";
    $("status").textContent = "Run `edgee reflex annotate` in a terminal to open this page.";
    return;
  }
  const sent = saves;
  try {
    const response = await request("/state");
    if (!response.ok) throw new Error(String(response.status));
    const next = await response.json();
    // An answer on its way, or saved since this read was sent, is newer than what it says.
    if (saving.size === 0 && saves === sent) take(next);
  } catch {
    if (connected) {
      connected = false;
      draw();
    }
  }
  clearTimeout(timer);
  timer = setTimeout(poll, POLL_MS);
}

document.addEventListener("keydown", (e) => {
  if (e.metaKey || e.ctrlKey || e.altKey || !current()) return;
  if (e.key === "ArrowUp" || e.key === "ArrowDown") {
    // A long message or reply in focus scrolls instead.
    if (e.target.closest?.("blockquote, details")) return;
    // Newest first in the list: up is a newer turn.
    const at = state.turns.findIndex((t) => t.id === selected) + (e.key === "ArrowUp" ? 1 : -1);
    if (state.turns[at]) {
      e.preventDefault();
      select(state.turns[at].id);
      document.querySelector('.row[aria-current="true"]')?.scrollIntoView({ block: "nearest" });
    }
    return;
  }
  const value = e.key.length === 1 && QUESTIONS.find((q) => q.field === active)?.values[KEYS.indexOf(e.key)];
  if (value) {
    e.preventDefault();
    save(selected, active, value);
  }
});

// Spends the code of the link the tab was opened with, or one pasted into it, for this daemon's
// credential. A spent or expired code leaves the one the tab had, if any.
async function redeem() {
  const code = location.hash.slice(1);
  if (!code) return;
  history.replaceState(null, "", "/");
  try {
    const response = await fetch("/token", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ code }),
      redirect: "error",
    });
    if (!response.ok) return;
    token = (await response.json()).token;
    try { sessionStorage.setItem("reflex", token); } catch {}
  } catch {
    // Reflex did not answer: polling says so.
  }
}

// Reads only once the link's code is spent, so no read goes out with a stale credential.
redeem().then(() => {
  document.addEventListener("visibilitychange", poll);
  window.addEventListener("focus", poll);
  window.addEventListener("hashchange", () => redeem().then(poll));
  poll();
});
