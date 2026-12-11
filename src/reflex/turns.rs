//! The developer's messages as the session's proxy sees them go to the gateway, and Reflex's
//! labels for them.
//!
//! The proxy reads each Messages API request: when its last message is one the developer
//! typed (not tool results), it is a new turn, labelled once with the exchange before it. The
//! proxy hands the label to the gateway with the request; the Claude Code mod reads it by the
//! message's text. Texts stay in this process's memory, a few turns deep, and are never logged.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{watch, Notify};

use super::Label;

/// How many recent turns are kept.
const KEPT: usize = 16;

/// Reflex's label for a turn's message, or why there is none (still loading, failed).
pub type Labelled = Result<Label, String>;

/// A turn's label: None until Reflex has answered.
pub type Pending = watch::Receiver<Option<Labelled>>;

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

impl Prompt {
    /// The new turn a Messages API request body starts, if it starts one: its last message is
    /// the developer's, with text of their own. A request that carries tools' results continues
    /// a turn; one without tools is Claude Code's own (a title, a summary), not the agent's.
    pub fn from_request(body: &[u8]) -> Option<Self> {
        let body: Value = serde_json::from_slice(body).ok()?;
        if body["tools"].as_array().is_none_or(|t| t.is_empty()) {
            return None;
        }
        // Only the conversation: Claude Code also sends its environment as a `system` message,
        // after the developer's.
        let messages: Vec<&Value> = body["messages"]
            .as_array()?
            .iter()
            .filter(|m| m["role"] == "user" || m["role"] == "assistant")
            .collect();
        let (last, before) = messages.split_last()?;
        if last["role"] != "user" {
            return None;
        }
        let blocks = typed(last);
        if blocks.is_empty() {
            return None;
        }
        let previous = before
            .iter()
            .rev()
            .find(|m| m["role"] == "user" && !typed(m).is_empty());
        let reply = previous.and_then(|_| {
            before
                .iter()
                .rev()
                .take_while(|m| m["role"] != "user" || typed(m).is_empty())
                .filter(|m| m["role"] == "assistant")
                .map(|m| texts(m).join("\n"))
                .find(|t| !t.trim().is_empty())
        });
        Some(Self {
            text: blocks.join("\n"),
            previous: previous.map(|m| typed(m).join("\n")),
            reply,
            blocks,
        })
    }

    fn known_as(&self, text: &str) -> bool {
        self.text == text || self.blocks.iter().any(|b| b == text)
    }
}

/// A message's text blocks, trimmed, empty ones left out.
fn texts(message: &Value) -> Vec<String> {
    let trimmed = |t: &str| Some(t.trim().to_string()).filter(|t| !t.is_empty());
    match &message["content"] {
        Value::String(s) => trimmed(s).into_iter().collect(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str().and_then(trimmed))
            .collect(),
        _ => Vec::new(),
    }
}

/// What the developer typed in a user message: its text, without what Claude Code adds to it
/// (system reminders, the note that a turn was interrupted).
fn typed(message: &Value) -> Vec<String> {
    texts(message)
        .into_iter()
        .filter(|t| !t.starts_with("<system-reminder>") && !t.starts_with("[Request interrupted"))
        .collect()
}

struct Entry {
    prompt: Prompt,
    label: Pending,
}

/// The session's recent turns and their labels: cheap to clone, every clone the same.
#[derive(Clone, Default)]
pub struct Turns {
    entries: Arc<Mutex<VecDeque<Entry>>>,
    added: Arc<Notify>,
}

impl Turns {
    /// The turn `prompt` starts: its label, and the sender that takes it when the turn is new.
    /// A turn already recorded (Claude Code sent the request again) has no sender.
    pub fn begin(&self, prompt: Prompt) -> (Pending, Option<watch::Sender<Option<Labelled>>>) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.iter().find(|e| e.prompt == prompt) {
            return (entry.label.clone(), None);
        }
        let (sender, label) = watch::channel(None);
        entries.push_back(Entry {
            prompt,
            label: label.clone(),
        });
        while entries.len() > KEPT {
            entries.pop_front();
        }
        drop(entries);
        self.added.notify_waiters();
        (label, Some(sender))
    }

    /// The label of the newest turn whose message is `text`: once its request has gone through
    /// and Reflex has answered, waiting at most `within` for each.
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
        let (_, sender) = turns.begin(prompt("go"));
        let (resent, none) = turns.begin(prompt("go"));
        assert!(none.is_none(), "a resent request is not labelled again");
        sender.unwrap().send(Some(label())).unwrap();
        assert_eq!(reading.await.unwrap().unwrap().unwrap().run, "r");
        assert!(wait(resent, Duration::from_millis(10)).await.is_some());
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
}
