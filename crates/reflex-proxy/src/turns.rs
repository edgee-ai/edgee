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
//! A resent request shares the original label and request id. Marked subagents never share
//! turns with the developer, even for identical prompts. Recent turns stay in memory and are
//! never logged.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;

use crate::Label;

/// How many recent turns a request may be a resend of.
const RESENT: usize = 16;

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
    /// Distinguish repeated exchanges without retaining the whole conversation.
    history: u64,
    /// The same fingerprint just before the previous developer message.
    previous_history: Option<u64>,
    pub text: String,
    /// Whether the developer wrote it, not the agent on their side (a skill's body, a side
    /// call): only the developer's go on the annotation page and count as `previous`.
    pub by_developer: bool,
    /// The developer's message before this one.
    pub previous: Option<String>,
    /// The agent's last reply before this message.
    pub reply: Option<String>,
}

/// Who wrote a message of the conversation, whatever the API calls them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Role {
    /// The developer, or a tool's result handed back on their side.
    User,
    /// The agent: its replies and its tool calls.
    Assistant,
}

/// One message of the conversation, in any API: who wrote it and its text blocks (trimmed,
/// empty ones left out). A tool's result is a user message without text; a tool call an
/// assistant message without text.
#[derive(Hash)]
struct Message {
    role: Role,
    texts: Vec<String>,
    /// It also hands tools' results back: its text is what the agent added mid-turn (Claude
    /// Code's skill bodies), not the developer's.
    with_results: bool,
}

impl Message {
    fn new(role: Role, mut texts: Vec<String>) -> Self {
        // Agent-injected context can change between attempts of the same turn.
        if role == Role::User {
            texts.retain(|t| !ADDED.iter().any(|added| t.starts_with(added)));
        }
        Self {
            role,
            texts,
            with_results: false,
        }
    }

    /// A Messages API user message, from its `content`.
    fn user(content: &Value) -> Self {
        Self {
            with_results: content
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result")),
            ..Self::new(Role::User, texts(content))
        }
    }

    fn is_typed(&self) -> bool {
        self.role == Role::User && !self.texts.is_empty()
    }

    /// The developer's own message: not one the agent wrote on their side.
    fn by_developer(&self) -> bool {
        self.is_typed()
            && !self.with_results
            && !self.is_aside()
            && !WORK_ORDERS
                .iter()
                .any(|work| self.texts[0].starts_with(work))
    }

    /// A side call or handoff the agent wrote on the developer's side: what the agent says
    /// after it is not its reply to the developer.
    fn is_aside(&self) -> bool {
        // Claude Code's quota probe is the whole text.
        self.is_typed()
            && !self.with_results
            && (self.texts == ["quota"]
                || AGENT_TEXT
                    .iter()
                    .any(|agent| self.texts[0].starts_with(agent)))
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

/// How work the agent hands on starts, as the gateway tells it (`routing/labels/author.rs`): a
/// skill's body, a subagent's assignment. Labelled as turns, but the developer's turn goes on.
const WORK_ORDERS: [&str; 2] = [
    "Base directory for this skill",
    "Complete assignment thoroughly",
];

/// How the agents' side calls, handoffs and housekeeping on the developer's side start, as the
/// gateway tells them (`routing/labels/author.rs`, `routing/dynamic_routing/request.rs`).
/// Labelled as turns, but not the developer's to annotate, nor part of their exchange.
const AGENT_TEXT: [&str; 16] = [
    "You are performing a CONTEXT CHECKPOINT",
    "Another language model started to solve",
    "Describe your most recent action",
    "[SUGGESTION MODE",
    "The user stepped away",
    "<recap>",
    "Generate a session title",
    "Please write a brief title",
    "<session>",
    "<transcript>",
    "The following is the Codex agent history",
    "The coordinator sent a message",
    "Another Claude session sent a message",
    "[Your previous response had no visible output",
    "[MESSAGE FROM NON-USER SOURCE",
    "Read-only investigation of",
];

impl Prompt {
    /// The new turn a Messages API request body starts, if it starts one; see
    /// [`Prompt::from_api`].
    pub fn from_request(body: &[u8]) -> Option<Self> {
        Self::from_api(Api::Messages, body, None)
    }

    /// The new turn a request body in `api` starts, if it starts one: its last message is the
    /// developer's, with text of their own. A request that carries tools' results continues a
    /// turn; one without tools is the agent's own (a title, a summary), not the agent's loop.
    /// `conversation` is the agent's own id for it, from the request's headers, else from its
    /// body: the same opening message in two conversations (after Claude Code's `/clear`) is
    /// two turns, not a resend.
    pub fn from_api(api: Api, body: &[u8], conversation: Option<&str>) -> Option<Self> {
        let body: Value = serde_json::from_slice(body).ok()?;
        let native = conversation
            .map(str::to_owned)
            .or_else(|| native_conversation(&body));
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
        let server_side = body["conversation"]
            .as_str()
            .or_else(|| body["conversation"]["id"].as_str());
        Self::from_messages(
            &messages,
            [native.as_deref(), server_side],
            body["previous_response_id"].as_str(),
        )
    }

    fn from_messages(
        messages: &[Message],
        conversation: [Option<&str>; 2],
        parent: Option<&str>,
    ) -> Option<Self> {
        let (last, before) = messages.split_last()?;
        if !last.is_typed() {
            return None;
        }
        // Responses clients can reference server-side history instead of resending it, and
        // agents name their conversations: neither is in the messages.
        let mut history = DefaultHasher::new();
        conversation.hash(&mut history);
        parent.hash(&mut history);
        // Hash messages individually so the prefix at each turn is exactly the history
        // that turn had when it was first observed, independent of later messages.
        let mut previous = None;
        let mut previous_history = None;
        let mut reply = None;
        // After a side call, until the developer writes again.
        let mut aside = false;
        for message in before {
            if message.by_developer() {
                previous = Some(message);
                previous_history = Some(history.finish());
                reply = None;
                aside = false;
            } else if message.is_aside() {
                aside = true;
            } else if previous.is_some()
                && !aside
                && message.role == Role::Assistant
                && !message.texts.is_empty()
            {
                reply = Some(message);
            }
            message.hash(&mut history);
        }
        Some(Self {
            history: history.finish(),
            previous_history,
            text: last.texts.join("\n"),
            by_developer: last.by_developer(),
            previous: previous.map(|m| m.texts.join("\n")),
            reply: reply.map(|m| m.texts.join("\n")),
        })
    }

    pub(crate) fn follows(&self, candidate: &Self) -> bool {
        self.previous_history == Some(candidate.history)
            && self.previous.as_ref() == Some(&candidate.text)
    }
}

/// The agent's own id for the conversation, when the body carries it: Claude Code's session in
/// `metadata.user_id` (a JSON string, of which nothing else is kept), Code Assist's
/// `request.sessionId`.
fn native_conversation(body: &Value) -> Option<String> {
    if let Some(id) = body["request"]["sessionId"].as_str() {
        return Some(id.to_owned());
    }
    let user: Value = serde_json::from_str(body["metadata"]["user_id"].as_str()?).ok()?;
    user["session_id"].as_str().map(str::to_owned)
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
                "user" => Some(Message::user(&m["content"])),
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

impl Default for RequestId {
    fn default() -> Self {
        Self(Arc::new(watch::channel(None).0))
    }
}

impl RequestId {
    /// Keeps `id`, unless the turn has one already (a resent request keeps the first's).
    pub fn set(&self, id: &str) {
        self.0.send_if_modified(|kept| {
            let new = kept.is_none();
            if new {
                *kept = Some(id.to_string());
            }
            new
        });
    }

    /// The id, if the gateway answered already.
    pub(crate) fn get(&self) -> Option<String> {
        self.0.borrow().clone()
    }

    /// Waits at most `within` for the gateway to answer.
    pub(crate) async fn wait(&self, within: Duration) {
        let mut id = self.0.subscribe();
        let _ = tokio::time::timeout(within, id.wait_for(Option::is_some)).await;
    }
}

/// A turn the proxy saw start.
pub(crate) struct Begun {
    pub label: Pending,
    /// Takes the label, when the turn is new; None for a resent request.
    pub sender: Option<watch::Sender<Option<Labelled>>>,
    pub request: RequestId,
}

struct Entry {
    prompt: Arc<Prompt>,
    label: Pending,
    subagent: bool,
    request: RequestId,
}

/// The session's recent turns and their labels: cheap to clone, every clone the same.
#[derive(Clone, Default)]
pub(crate) struct Turns {
    entries: Arc<Mutex<VecDeque<Entry>>>,
}

impl Turns {
    /// The turn `prompt` starts: its label, the sender that takes it when the turn is new, and
    /// where its request id goes. A resent request has no sender.
    pub(crate) fn begin(&self, prompt: Arc<Prompt>, subagent: bool) -> Begun {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries
            .iter()
            .rev()
            .find(|e| e.subagent == subagent && e.prompt == prompt)
        {
            return Begun {
                label: entry.label.clone(),
                sender: None,
                request: entry.request.clone(),
            };
        }
        let (sender, label) = watch::channel(None);
        let request = RequestId::default();
        if entries.len() == RESENT {
            entries.pop_front();
        }
        entries.push_back(Entry {
            prompt,
            label: label.clone(),
            subagent,
            request: request.clone(),
        });
        Begun {
            label,
            sender: Some(sender),
            request,
        }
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
    fn text_the_agent_adds_mid_turn_is_labelled_but_not_the_developers() {
        let skill = json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "a", "content": "Launching skill: release"},
            {"type": "text", "text": "Base directory for this skill: /x\n\nSteps"}
        ]});
        let asked = json!({"role": "user", "content": "release the crate"});
        let call = json!({"role": "assistant", "content": [{"type": "tool_use", "id": "a"}]});
        let mid_turn = Prompt::from_request(&request(json!([asked, call, skill]))).unwrap();
        assert!(!mid_turn.by_developer);
        assert_eq!(mid_turn.previous.as_deref(), Some("release the crate"));

        let done = json!({"role": "assistant", "content": "Released 1.2."});
        let next = Prompt::from_request(&request(json!([
            asked,
            call,
            skill,
            done,
            {"role": "user", "content": "thanks"}
        ])))
        .unwrap();
        assert!(next.by_developer);
        // The reply belongs to the developer's turn, which the next one follows.
        let first = Prompt::from_request(&request(json!([asked]))).unwrap();
        assert!(next.follows(&first));
        assert_eq!(next.reply.as_deref(), Some("Released 1.2."));

        let side_call = Prompt::from_request(&request(json!([
            {"role": "user", "content": "[SUGGESTION MODE: suggest the next prompt]"}
        ])))
        .unwrap();
        assert!(!side_call.by_developer);

        // What the agent answers a side call is not its reply to the developer.
        let after_title = Prompt::from_request(&request(json!([
            asked,
            done,
            {"role": "user", "content": "Generate a session title for this conversation"},
            {"role": "assistant", "content": "Crate release"},
            {"role": "user", "content": "thanks"}
        ])))
        .unwrap();
        assert_eq!(after_title.reply.as_deref(), Some("Released 1.2."));

        // Only a message that is just `quota` is Claude Code's probe.
        let quota = |content: Value| {
            Prompt::from_request(&request(json!([{"role": "user", "content": content}])))
        };
        assert!(!quota(json!("quota")).unwrap().by_developer);
        let asked_more =
            json!([{"type": "text", "text": "quota"}, {"type": "text", "text": "raise it"}]);
        assert!(quota(asked_more).unwrap().by_developer);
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
        let prompt =
            Prompt::from_api(Api::ChatCompletions, body.to_string().as_bytes(), None).unwrap();
        assert_eq!(prompt.text, "make the button bigger");
        assert_eq!(prompt.previous.as_deref(), Some("add a login page"));
        assert_eq!(prompt.reply.as_deref(), Some("I added /login."));

        let tool_result = json!({"tools": [{"type": "function"}], "messages": [
            {"role": "user", "content": "go"},
            {"role": "assistant", "tool_calls": [{"id": "a"}]},
            {"role": "tool", "tool_call_id": "a", "content": "done"}
        ]});
        assert!(Prompt::from_api(
            Api::ChatCompletions,
            tool_result.to_string().as_bytes(),
            None
        )
        .is_none());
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
        let prompt = Prompt::from_api(Api::Responses, body.to_string().as_bytes(), None).unwrap();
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
        let prompt = Prompt::from_api(Api::Responses, codex.to_string().as_bytes(), None).unwrap();
        assert_eq!(prompt.text, "say hi");
        let no_tools = json!({"input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "title this"}]}
        ]});
        assert!(Prompt::from_api(Api::Responses, no_tools.to_string().as_bytes(), None).is_none());

        let bare = json!({"tools": [{"type": "function"}], "input": "fix it"});
        let prompt = Prompt::from_api(Api::Responses, bare.to_string().as_bytes(), None).unwrap();
        assert_eq!(prompt.text, "fix it");

        let output = json!({"tools": [{"type": "function"}], "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
            {"type": "function_call", "call_id": "a"},
            {"type": "function_call_output", "call_id": "a", "output": "ok"}
        ]});
        assert!(Prompt::from_api(Api::Responses, output.to_string().as_bytes(), None).is_none());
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
                Prompt::from_api(Api::GenerateContent, body.to_string().as_bytes(), None).unwrap();
            assert_eq!(prompt.text, "make the button bigger");
            assert_eq!(prompt.previous.as_deref(), Some("add a login page"));
            assert_eq!(prompt.reply.as_deref(), Some("I added /login."));
        }
    }

    fn prompt(text: &str, previous: Option<&str>) -> Arc<Prompt> {
        let mut messages = Vec::new();
        if let Some(previous) = previous {
            messages.push(json!({"role": "user", "content": previous}));
        }
        messages.push(json!({"role": "user", "content": text}));
        Arc::new(Prompt::from_request(&request(Value::Array(messages))).unwrap())
    }

    #[test]
    fn a_resent_request_shares_the_label_and_keeps_the_first_request_id() {
        let turns = Turns::default();
        let first = turns.begin(prompt("go", None), false);
        let resent = turns.begin(prompt("go", None), false);
        assert!(resent.sender.is_none());
        assert!(first.label.same_channel(&resent.label));
        first.request.set("req-1");
        resent.request.set("req-2");
        assert_eq!(resent.request.get().as_deref(), Some("req-1"));
    }

    #[test]
    fn the_same_message_after_another_exchange_starts_a_new_turn() {
        let turns = Turns::default();
        let first = turns.begin(prompt("continue", None), false);
        let second = turns.begin(prompt("continue", Some("continue")), false);
        assert!(second.sender.is_some());
        assert!(!first.label.same_channel(&second.label));
    }

    #[test]
    fn responses_with_different_parents_are_not_retries() {
        let turns = Turns::default();
        let send = |parent: &str| {
            let body = json!({
                "tools": [{"type": "function"}],
                "previous_response_id": parent,
                "input": "continue",
            });
            let prompt =
                Prompt::from_api(Api::Responses, body.to_string().as_bytes(), None).unwrap();
            turns.begin(Arc::new(prompt), false)
        };
        let first = send("resp_1");
        let second = send("resp_2");
        assert!(!first.label.same_channel(&second.label));
        assert!(second.label.same_channel(&send("resp_2").label));
    }

    #[test]
    fn the_same_opening_message_in_another_conversation_is_a_new_turn() {
        let turns = Turns::default();
        let messages = json!([{"role": "user", "content": "fix the build"}]);
        // Claude Code names its session in a header, or in the body's metadata; `/clear` starts
        // a new one.
        let in_header = |session: &str| {
            let prompt = Prompt::from_api(Api::Messages, &request(messages.clone()), Some(session));
            turns.begin(Arc::new(prompt.unwrap()), false)
        };
        let first = in_header("s1");
        assert!(in_header("s1").sender.is_none());
        assert!(in_header("s2").sender.is_some());
        let in_body = |session: &str| {
            let user_id = json!({"device_id": "d", "session_id": session}).to_string();
            let body = json!({
                "tools": [{"name": "Bash"}],
                "metadata": {"user_id": user_id},
                "messages": messages,
            });
            let prompt = Prompt::from_api(Api::Messages, body.to_string().as_bytes(), None);
            turns.begin(Arc::new(prompt.unwrap()), false)
        };
        assert!(first.label.same_channel(&in_body("s1").label));
        assert!(in_body("s3").sender.is_some());
    }

    #[test]
    fn a_subagent_cannot_suppress_an_identical_developer_turn() {
        let turns = Turns::default();
        let subagent = turns.begin(prompt("go", None), true);
        subagent.request.set("subagent");
        let developer = turns.begin(prompt("go", None), false);
        assert!(developer.sender.is_some());
        assert!(developer.request.get().is_none());
        let resent = turns.begin(prompt("go", None), true);
        assert!(resent.label.same_channel(&subagent.label));
    }
}
