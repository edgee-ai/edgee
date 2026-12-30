//! The developer's messages as the session's proxy sees them go to the gateway, and Reflex's
//! labels for them.
//!
//! The proxy reads each model request in any of the APIs coding agents speak ([`Api`]): the
//! Messages API (Claude Code, and agents on an Anthropic transport), Chat Completions and
//! Responses (OpenAI-compatible agents), and Gemini's `generateContent`. When its last message
//! is one the developer typed (not tool results), it is a new turn, labelled once with the
//! exchange before it. The proxy hands the label to the gateway with the request, and keeps the
//! id the gateway gives the request's usage row (`x-edgee-request-id`).
//!
//! The Claude Code mod claims its turn with its own turn id and the message's text
//! ([`Turns::claim`]): the oldest turn with that text no one claimed yet, that started at most
//! [`CLAIM_GRACE`] before the mod asked, or else the next one to start. Two turns with the same
//! message ("continue") are then two turns, each with its own label and request id, whichever of
//! the mod and the request comes first. Other agents have no mod: their turns are labelled, and
//! the annotation page claims them as they start when annotation is enabled.
//! Recent turns stay in memory and are never logged.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{watch, Notify};

use crate::Label;

/// How many recent turns are kept: the annotation page shows the developer's last 50, and
/// subagents start turns too.
const KEPT: usize = 200;

/// How many recent turns a request may be a resend of.
const RESENT: usize = 16;

/// How long before the mod claims its turn the request may have started it: Claude Code's
/// turn start and its first request race. An older unclaimed turn is one the mod never asked
/// for (annotation was off), never this one.
pub const CLAIM_GRACE: Duration = Duration::from_secs(10);

/// Reflex's label for a turn's message, or why there is none (still loading, failed).
pub type Labelled = Result<Label, String>;

/// A turn's label: None until Reflex has answered.
pub type Pending = watch::Receiver<Option<Labelled>>;

/// The model API a request speaks, told by its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Api {
    /// Anthropic's Messages API: `…/messages`.
    Messages,
    /// OpenAI's Chat Completions: `…/chat/completions`.
    ChatCompletions,
    /// OpenAI's Responses API: `…/responses`.
    Responses,
    /// Gemini's `…:generateContent` and `…:streamGenerateContent`.
    GenerateContent,
}

impl Api {
    /// The API of a request to `path` (without its query), if it is a model request.
    pub fn of_path(path: &str) -> Option<Self> {
        let path = path.trim_end_matches('/');
        if path.ends_with("/messages") {
            Some(Self::Messages)
        } else if path.ends_with("/chat/completions") {
            Some(Self::ChatCompletions)
        } else if path.ends_with("/responses") {
            Some(Self::Responses)
        } else if path.ends_with(":generateContent") || path.ends_with(":streamGenerateContent") {
            Some(Self::GenerateContent)
        } else {
            None
        }
    }
}

/// A message the developer typed, with the exchange before it when there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    /// Each text block of the message: the mod knows the message by one of these.
    pub blocks: Vec<String>,
    /// The developer's message before this one.
    pub previous: Option<String>,
    /// The agent's last reply before this message.
    pub reply: Option<String>,
}

/// Who wrote a message of the conversation, whatever the API calls them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// The developer, or a tool's result handed back on their side.
    User,
    /// The agent: its replies and its tool calls.
    Assistant,
}

/// One message of the conversation, in any API: who wrote it and its text blocks (trimmed,
/// empty ones left out). A tool's result is a user message without text; a tool call an
/// assistant message without text.
struct Message {
    role: Role,
    texts: Vec<String>,
}

impl Message {
    fn new(role: Role, texts: Vec<String>) -> Self {
        Self { role, texts }
    }

    /// What the developer typed in it: its text, without what agents add to it (system
    /// reminders, the note that a turn was interrupted, the environment and project
    /// instructions). Empty for an assistant message.
    fn typed(&self) -> Vec<String> {
        if self.role != Role::User {
            return Vec::new();
        }
        self.texts
            .iter()
            .filter(|t| !ADDED.iter().any(|added| t.starts_with(added)))
            .cloned()
            .collect()
    }
}

/// How the text agents add to the developer's messages starts: Claude Code's reminders and
/// interruptions, Codex's environment, instructions and aborted turns.
const ADDED: [&str; 7] = [
    "<system-reminder>",
    "[Request interrupted",
    "<environment_context>",
    "<user_instructions>",
    "# AGENTS.md instructions",
    "<turn_aborted>",
    "<INSTRUCTIONS>",
];

impl Prompt {
    /// The new turn a Messages API request body starts, if it starts one; see
    /// [`Prompt::from_api`].
    pub fn from_request(body: &[u8]) -> Option<Self> {
        Self::from_api(Api::Messages, body)
    }

    /// The new turn a request body in `api` starts, if it starts one: its last message is the
    /// developer's, with text of their own. A request that carries tools' results continues a
    /// turn; one without tools is the agent's own (a title, a summary), not the agent's loop.
    pub fn from_api(api: Api, body: &[u8]) -> Option<Self> {
        let body: Value = serde_json::from_slice(body).ok()?;
        // Code Assist wraps Gemini's request in `request`.
        let body = match api {
            Api::GenerateContent if body["contents"].is_null() => &body["request"],
            _ => &body,
        };
        if !has_tools(body) {
            return None;
        }
        let messages = match api {
            Api::Messages | Api::ChatCompletions => chat_messages(body)?,
            Api::Responses => response_items(body)?,
            Api::GenerateContent => gemini_contents(body)?,
        };
        Self::from_messages(&messages)
    }

    fn from_messages(messages: &[Message]) -> Option<Self> {
        let (last, before) = messages.split_last()?;
        if last.role != Role::User {
            return None;
        }
        let blocks = last.typed();
        if blocks.is_empty() {
            return None;
        }
        let previous = before.iter().rev().find(|m| !m.typed().is_empty());
        let reply = previous.and_then(|_| {
            before
                .iter()
                .rev()
                .take_while(|m| m.typed().is_empty())
                .filter(|m| m.role == Role::Assistant)
                .map(|m| m.texts.join("\n"))
                .find(|t| !t.trim().is_empty())
        });
        Some(Self {
            text: blocks.join("\n"),
            previous: previous.map(|m| m.typed().join("\n")),
            reply,
            blocks,
        })
    }

    fn known_as(&self, text: &str) -> bool {
        self.text == text || self.blocks.iter().any(|b| b == text)
    }
}

/// Whether a request offers the model tools: in `tools`, or, in a Responses request, in an
/// input item that carries them (Codex sends its tools as an `additional_tools` item).
fn has_tools(body: &Value) -> bool {
    let offers = |v: &Value| v["tools"].as_array().is_some_and(|t| !t.is_empty());
    offers(body)
        || body["input"]
            .as_array()
            .is_some_and(|items| items.iter().any(offers))
}

/// A content's text blocks, trimmed, empty ones left out: a string, or blocks of text
/// (`text`, `input_text`, `output_text`). Images, tool calls and results carry none.
fn texts(content: &Value) -> Vec<String> {
    let trimmed = |t: &str| Some(t.trim().to_string()).filter(|t| !t.is_empty());
    match content {
        Value::String(s) => trimmed(s).into_iter().collect(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| {
                matches!(
                    b["type"].as_str(),
                    Some("text" | "input_text" | "output_text")
                )
            })
            .filter_map(|b| b["text"].as_str().and_then(trimmed))
            .collect(),
        _ => Vec::new(),
    }
}

/// The conversation of a Messages or Chat Completions request. Only the conversation: system
/// and developer messages are the agent's (Claude Code sends its environment as one, after the
/// developer's). A Chat Completions tool result (`tool`, `function`) is on the user's side.
fn chat_messages(body: &Value) -> Option<Vec<Message>> {
    Some(
        body["messages"]
            .as_array()?
            .iter()
            .filter_map(|m| match m["role"].as_str()? {
                "user" => Some(Message::new(Role::User, texts(&m["content"]))),
                "assistant" => Some(Message::new(Role::Assistant, texts(&m["content"]))),
                "tool" | "function" => Some(Message::new(Role::User, Vec::new())),
                _ => None,
            })
            .collect(),
    )
}

/// The conversation of a Responses request: `input` as one message, or its items. Tool calls
/// are the assistant's, their outputs the user's side; reasoning and the agent's own messages
/// (system, developer) are left out.
fn response_items(body: &Value) -> Option<Vec<Message>> {
    match &body["input"] {
        Value::String(text) => Some(vec![Message::new(
            Role::User,
            texts(&Value::from(text.as_str())),
        )]),
        Value::Array(items) => Some(
            items
                .iter()
                .filter_map(|item| {
                    let kind = item["type"].as_str().unwrap_or("message");
                    if kind == "message" {
                        return match item["role"].as_str()? {
                            "user" => Some(Message::new(Role::User, texts(&item["content"]))),
                            "assistant" => {
                                Some(Message::new(Role::Assistant, texts(&item["content"])))
                            }
                            _ => None,
                        };
                    }
                    if kind.ends_with("_output") {
                        Some(Message::new(Role::User, Vec::new()))
                    } else if kind.ends_with("_call") {
                        Some(Message::new(Role::Assistant, Vec::new()))
                    } else {
                        None
                    }
                })
                .collect(),
        ),
        _ => None,
    }
}

/// The conversation of a Gemini request: its `contents`, `user` or `model`. A function's
/// response is a user content without text; the model's thoughts are not its reply.
fn gemini_contents(body: &Value) -> Option<Vec<Message>> {
    let trimmed = |t: &str| Some(t.trim().to_string()).filter(|t| !t.is_empty());
    Some(
        body["contents"]
            .as_array()?
            .iter()
            .filter_map(|c| {
                let role = match c["role"].as_str().unwrap_or("user") {
                    "user" => Role::User,
                    "model" => Role::Assistant,
                    _ => return None,
                };
                let texts = c["parts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|p| p["thought"] != true)
                    .filter_map(|p| p["text"].as_str().and_then(trimmed))
                    .collect();
                Some(Message::new(role, texts))
            })
            .collect(),
    )
}

/// The gateway's id for the usage row of a turn's first request, once it answered: set once.
#[derive(Clone)]
pub struct RequestId(Arc<watch::Sender<Option<String>>>);

impl RequestId {
    fn new() -> Self {
        Self(Arc::new(watch::channel(None).0))
    }

    /// Keeps `id`, unless the turn has one already (a resent request keeps the first's).
    pub fn set(&self, id: &str) {
        self.0.send_if_modified(|kept| {
            if kept.is_some() {
                return false;
            }
            *kept = Some(id.to_string());
            true
        });
    }

    /// The id, if the gateway answered already.
    fn get(&self) -> Option<String> {
        self.0.borrow().clone()
    }

    /// The id, waiting at most `within` for the gateway to answer.
    pub async fn wait(&self, within: Duration) -> Option<String> {
        let mut id = self.0.subscribe();
        tokio::time::timeout(within, id.wait_for(Option::is_some))
            .await
            .ok()?
            .ok()?;
        let kept = id.borrow().clone();
        kept
    }
}

/// A turn the proxy saw start.
pub struct Begun {
    pub label: Pending,
    /// Takes the label, when the turn is new; None for a resent request.
    pub sender: Option<watch::Sender<Option<Labelled>>>,
    pub request: RequestId,
}

/// Share the prompt with the labeller and page instead of copying it on every poll.
pub(crate) struct Snapshot {
    pub prompt: Arc<Prompt>,
    /// None until Reflex has answered.
    pub label: Option<Labelled>,
    pub request_id: Option<String>,
}

struct Entry {
    prompt: Arc<Prompt>,
    label: Pending,
    begun: Instant,
    /// Assigned by the mod or by the proxy for agents without one.
    claimed: Option<String>,
    request: RequestId,
}

/// The session's recent turns and their labels: cheap to clone, every clone the same.
#[derive(Clone, Default)]
pub struct Turns {
    entries: Arc<Mutex<VecDeque<Entry>>>,
    added: Arc<Notify>,
}

impl Turns {
    /// The turn `prompt` starts: its label, the sender that takes it when the turn is new, and
    /// where its request id goes. A turn already recorded (Claude Code sent the request again)
    /// has no sender.
    pub fn begin(&self, prompt: Prompt) -> Begun {
        self.begin_as(Arc::new(prompt), None)
    }

    /// [`Turns::begin`], a new turn being claimed as `turn_id` from the start.
    pub(crate) fn begin_as(&self, prompt: Arc<Prompt>, turn_id: Option<String>) -> Begun {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries
            .iter()
            .rev()
            .take(RESENT)
            .find(|e| e.prompt == prompt)
        {
            return Begun {
                label: entry.label.clone(),
                sender: None,
                request: entry.request.clone(),
            };
        }
        let (sender, label) = watch::channel(None);
        let request = RequestId::new();
        entries.push_back(Entry {
            prompt,
            label: label.clone(),
            begun: Instant::now(),
            claimed: turn_id,
            request: request.clone(),
        });
        while entries.len() > KEPT {
            entries.pop_front();
        }
        drop(entries);
        self.added.notify_waiters();
        Begun {
            label,
            sender: Some(sender),
            request,
        }
    }

    /// The mod's turn `turn_id`, whose message is `text`: the one it claimed before, else the
    /// oldest unclaimed turn with that text that started at most [`CLAIM_GRACE`] ago, else the
    /// next one to start, waiting at most `within`. Its label and request id.
    pub async fn claim(
        &self,
        turn_id: &str,
        text: &str,
        within: Duration,
    ) -> Option<(Pending, RequestId)> {
        let text = text.trim();
        let asked = Instant::now();
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let added = self.added.notified();
            tokio::pin!(added);
            added.as_mut().enable();
            {
                let mut entries = self.entries.lock().unwrap();
                if let Some(e) = entries
                    .iter()
                    .find(|e| e.claimed.as_deref() == Some(turn_id))
                {
                    return Some((e.label.clone(), e.request.clone()));
                }
                if let Some(e) = entries.iter_mut().find(|e| {
                    e.claimed.is_none() && e.prompt.known_as(text) && e.begun + CLAIM_GRACE >= asked
                }) {
                    e.claimed = Some(turn_id.to_string());
                    return Some((e.label.clone(), e.request.clone()));
                }
            }
            tokio::time::timeout_at(deadline, added).await.ok()?;
        }
    }

    /// The request id of the turn the mod claimed as `turn_id`, waiting at most `within` for
    /// the gateway to answer; None when it claimed no such turn.
    pub async fn request_id(&self, turn_id: &str, within: Duration) -> Option<String> {
        let request = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.claimed.as_deref() == Some(turn_id))
            .map(|e| e.request.clone())?;
        request.wait(within).await
    }

    /// The turn claimed as `turn_id`, as it stands.
    pub(crate) fn claimed(&self, turn_id: &str) -> Option<Snapshot> {
        let entries = self.entries.lock().unwrap();
        let entry = entries
            .iter()
            .find(|e| e.claimed.as_deref() == Some(turn_id))?;
        let label = entry.label.borrow().clone();
        Some(Snapshot {
            prompt: entry.prompt.clone(),
            label,
            request_id: entry.request.get(),
        })
    }

    /// The label of the newest turn whose message is `text`: once its request has gone through
    /// and Reflex has answered, waiting at most `within` for each. For a mod that does not claim
    /// its turns ([`Turns::claim`]).
    pub async fn label(&self, text: &str, within: Duration) -> Option<Labelled> {
        let text = text.trim();
        let deadline = tokio::time::Instant::now() + within;
        let label = loop {
            let added = self.added.notified();
            tokio::pin!(added);
            added.as_mut().enable();
            let found = self
                .entries
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|e| e.prompt.known_as(text))
                .map(|e| e.label.clone());
            if let Some(label) = found {
                break label;
            }
            tokio::time::timeout_at(deadline, added).await.ok()?;
        };
        wait(label, within).await
    }
}

/// A turn's label, once Reflex has answered, waiting at most `within`.
pub async fn wait(mut label: Pending, within: Duration) -> Option<Labelled> {
    tokio::time::timeout(within, label.wait_for(Option::is_some))
        .await
        .ok()?
        .ok()?;
    let labelled = label.borrow().clone();
    labelled
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn request(messages: Value) -> Vec<u8> {
        json!({"model": "m", "tools": [{"name": "Bash"}], "messages": messages})
            .to_string()
            .into_bytes()
    }

    #[test]
    fn a_typed_message_starts_a_turn() {
        let prompt = Prompt::from_request(&request(json!([
            {"role": "user", "content": [
                {"type": "text", "text": "<system-reminder>ctx</system-reminder>"},
                {"type": "text", "text": "fix the flaky test "}
            ]}
        ])))
        .unwrap();
        assert_eq!(prompt.text, "fix the flaky test");
        assert_eq!(prompt.previous, None);
        assert_eq!(prompt.reply, None);
    }

    #[test]
    fn claude_codes_trailing_system_message_is_not_the_turns() {
        let prompt = Prompt::from_request(&request(json!([
            {"role": "user", "content": [{"type": "text", "text": "Fix the login page bug"}]},
            {"role": "system", "content": [{"type": "text", "text": "# Environment\n..."}]}
        ])))
        .unwrap();
        assert_eq!(prompt.text, "Fix the login page bug");
    }

    #[test]
    fn a_follow_up_carries_the_exchange_before_it() {
        let prompt = Prompt::from_request(&request(json!([
            {"role": "user", "content": "add a login page"},
            {"role": "assistant", "content": [{"type": "text", "text": "Reading."}, {"type": "tool_use", "id": "a"}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "I added /login."}]},
            {"role": "user", "content": [
                {"type": "text", "text": "[Request interrupted by user]"},
                {"type": "text", "text": "make the button bigger"}
            ]}
        ])))
        .unwrap();
        assert_eq!(prompt.text, "make the button bigger");
        assert_eq!(prompt.previous.as_deref(), Some("add a login page"));
        assert_eq!(prompt.reply.as_deref(), Some("I added /login."));
    }

    #[test]
    fn tool_results_and_claude_codes_own_requests_start_no_turn() {
        assert!(Prompt::from_request(&request(json!([
            {"role": "user", "content": "go"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "a"}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "a"},
                {"type": "text", "text": "<system-reminder>x</system-reminder>"}
            ]}
        ])))
        .is_none());
        let no_tools = json!({"messages": [{"role": "user", "content": "go"}]}).to_string();
        assert!(Prompt::from_request(no_tools.as_bytes()).is_none());
        assert!(Prompt::from_request(b"not json").is_none());
    }

    #[test]
    fn each_api_is_told_by_its_path() {
        assert_eq!(Api::of_path("/v1/messages"), Some(Api::Messages));
        assert_eq!(
            Api::of_path("/v1/chat/completions"),
            Some(Api::ChatCompletions)
        );
        assert_eq!(
            Api::of_path("/chat/completions"),
            Some(Api::ChatCompletions)
        );
        assert_eq!(Api::of_path("/v1/responses"), Some(Api::Responses));
        assert_eq!(
            Api::of_path("/v1beta/models/gemini-3-pro:streamGenerateContent"),
            Some(Api::GenerateContent)
        );
        assert_eq!(
            Api::of_path("/v1internal:streamGenerateContent"),
            Some(Api::GenerateContent)
        );
        assert_eq!(Api::of_path("/v1/messages/count_tokens"), None);
        assert_eq!(Api::of_path("/v1/models"), None);
    }

    #[test]
    fn a_chat_completions_follow_up_carries_the_exchange_before_it() {
        let body = json!({"tools": [{"type": "function"}], "messages": [
            {"role": "system", "content": "You are an agent."},
            {"role": "user", "content": "add a login page"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "a"}]},
            {"role": "tool", "tool_call_id": "a", "content": "file written"},
            {"role": "assistant", "content": "I added /login."},
            {"role": "user", "content": [{"type": "text", "text": "make the button bigger"}]}
        ]});
        let prompt = Prompt::from_api(Api::ChatCompletions, body.to_string().as_bytes()).unwrap();
        assert_eq!(prompt.text, "make the button bigger");
        assert_eq!(prompt.previous.as_deref(), Some("add a login page"));
        assert_eq!(prompt.reply.as_deref(), Some("I added /login."));

        let tool_result = json!({"tools": [{"type": "function"}], "messages": [
            {"role": "user", "content": "go"},
            {"role": "assistant", "tool_calls": [{"id": "a"}]},
            {"role": "tool", "tool_call_id": "a", "content": "done"}
        ]});
        assert!(
            Prompt::from_api(Api::ChatCompletions, tool_result.to_string().as_bytes()).is_none()
        );
    }

    #[test]
    fn a_responses_follow_up_skips_codexs_own_messages() {
        let body = json!({"tools": [{"type": "function"}], "input": [
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "rules"}]},
            {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "<environment_context>cwd</environment_context>"}
            ]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "add a login page"}]},
            {"type": "reasoning", "summary": []},
            {"type": "function_call", "call_id": "a", "name": "shell"},
            {"type": "function_call_output", "call_id": "a", "output": "ok"},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "I added /login."}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "make the button bigger"}]}
        ]});
        let prompt = Prompt::from_api(Api::Responses, body.to_string().as_bytes()).unwrap();
        assert_eq!(prompt.text, "make the button bigger");
        assert_eq!(prompt.previous.as_deref(), Some("add a login page"));
        assert_eq!(prompt.reply.as_deref(), Some("I added /login."));

        // Codex sends its tools as an input item, not in `tools`.
        let codex = json!({"input": [
            {"type": "additional_tools", "role": "developer", "tools": [{"type": "function"}]},
            {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "<environment_context>cwd</environment_context>"}
            ]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "say hi"}]}
        ]});
        let prompt = Prompt::from_api(Api::Responses, codex.to_string().as_bytes()).unwrap();
        assert_eq!(prompt.text, "say hi");
        let no_tools = json!({"input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "title this"}]}
        ]});
        assert!(Prompt::from_api(Api::Responses, no_tools.to_string().as_bytes()).is_none());

        let bare = json!({"tools": [{"type": "function"}], "input": "fix it"});
        let prompt = Prompt::from_api(Api::Responses, bare.to_string().as_bytes()).unwrap();
        assert_eq!(prompt.text, "fix it");

        let output = json!({"tools": [{"type": "function"}], "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
            {"type": "function_call", "call_id": "a"},
            {"type": "function_call_output", "call_id": "a", "output": "ok"}
        ]});
        assert!(Prompt::from_api(Api::Responses, output.to_string().as_bytes()).is_none());
    }

    #[test]
    fn a_gemini_follow_up_carries_the_exchange_before_it() {
        let contents = json!([
            {"role": "user", "parts": [{"text": "add a login page"}]},
            {"role": "model", "parts": [{"text": "thinking", "thought": true}, {"functionCall": {"name": "write"}}]},
            {"role": "user", "parts": [{"functionResponse": {"name": "write"}}]},
            {"role": "model", "parts": [{"text": "I added /login."}]},
            {"role": "user", "parts": [{"text": "make the button bigger"}]}
        ]);
        let direct = json!({"tools": [{"functionDeclarations": []}], "contents": contents});
        // Code Assist wraps the same request.
        let wrapped = json!({"model": "m", "request": direct});
        for body in [direct.clone(), wrapped] {
            let prompt =
                Prompt::from_api(Api::GenerateContent, body.to_string().as_bytes()).unwrap();
            assert_eq!(prompt.text, "make the button bigger");
            assert_eq!(prompt.previous.as_deref(), Some("add a login page"));
            assert_eq!(prompt.reply.as_deref(), Some("I added /login."));
        }
    }

    fn prompt(text: &str) -> Prompt {
        Prompt {
            text: text.into(),
            blocks: vec![text.into()],
            previous: None,
            reply: None,
        }
    }

    fn label() -> Labelled {
        Ok(Label {
            run: "r".into(),
            answers: Default::default(),
            ms: 1.0,
            tokens: 1,
        })
    }

    #[tokio::test]
    async fn the_mod_reads_a_label_asked_before_the_request_went_through() {
        let turns = Turns::default();
        let reading = tokio::spawn({
            let turns = turns.clone();
            async move { turns.label(" go ", Duration::from_secs(5)).await }
        });
        tokio::task::yield_now().await;
        let sender = turns.begin(prompt("go")).sender;
        let resent = turns.begin(prompt("go"));
        assert!(
            resent.sender.is_none(),
            "a resent request is not labelled again"
        );
        sender.unwrap().send(Some(label())).unwrap();
        assert_eq!(reading.await.unwrap().unwrap().unwrap().run, "r");
        assert!(wait(resent.label, Duration::from_millis(10))
            .await
            .is_some());
    }

    #[tokio::test]
    async fn an_unknown_message_has_no_label() {
        let turns = Turns::default();
        let _turn = turns.begin(prompt("go"));
        assert!(turns
            .label("stop", Duration::from_millis(20))
            .await
            .is_none());
    }

    /// A turn whose message is `text`, after the one before it: the same text, another exchange.
    fn again(text: &str, before: &str) -> Prompt {
        Prompt {
            previous: Some(before.into()),
            ..prompt(text)
        }
    }

    fn labelled(run: &str) -> Option<Labelled> {
        Some(Ok(Label {
            run: run.into(),
            answers: Default::default(),
            ms: 1.0,
            tokens: 1,
        }))
    }

    #[tokio::test]
    async fn two_turns_with_the_same_message_are_each_their_own() {
        let turns = Turns::default();
        let within = Duration::from_millis(200);
        // The first turn: its request before the mod asks.
        let first = turns.begin(prompt("continue"));
        first.sender.unwrap().send(labelled("first")).unwrap();
        first.request.set("req-1");
        let (label, request) = turns.claim("turn-1", "continue", within).await.unwrap();
        assert_eq!(wait(label, within).await.unwrap().unwrap().run, "first");
        assert_eq!(request.wait(within).await.as_deref(), Some("req-1"));

        // The second: the mod asks before its request goes through, and gets it, not the first.
        let claiming = tokio::spawn({
            let turns = turns.clone();
            async move {
                turns
                    .claim("turn-2", "continue", Duration::from_secs(5))
                    .await
            }
        });
        tokio::task::yield_now().await;
        let second = turns.begin(again("continue", "continue"));
        second.sender.unwrap().send(labelled("second")).unwrap();
        second.request.set("req-2");
        let (label, _) = claiming.await.unwrap().unwrap();
        assert_eq!(wait(label, within).await.unwrap().unwrap().run, "second");
        assert_eq!(
            turns.request_id("turn-2", within).await.as_deref(),
            Some("req-2")
        );
        // Asked again, each turn keeps its own.
        assert_eq!(
            turns.request_id("turn-1", within).await.as_deref(),
            Some("req-1")
        );
        let (label, _) = turns.claim("turn-1", "continue", within).await.unwrap();
        assert_eq!(wait(label, within).await.unwrap().unwrap().run, "first");
    }

    #[tokio::test]
    async fn a_resent_request_keeps_the_first_request_id() {
        let turns = Turns::default();
        let first = turns.begin(prompt("go"));
        first.request.set("req-1");
        turns.begin(prompt("go")).request.set("req-2");
        let within = Duration::from_millis(100);
        turns.claim("t", "go", within).await.unwrap();
        assert_eq!(
            turns.request_id("t", within).await.as_deref(),
            Some("req-1")
        );
        assert!(turns.request_id("other", within).await.is_none());
    }
}
