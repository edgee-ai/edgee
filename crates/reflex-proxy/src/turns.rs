//! The developer's messages as the session's proxy sees them go to the gateway, and Reflex's
//! labels for them.
//!
//! The proxy reads each Messages API request: when its last message is one the developer
//! typed (not tool results), it is a new turn, labelled once with the exchange before it. The
//! proxy hands the label to the gateway with the request, and keeps the id the gateway gives
//! the request's usage row (`x-edgee-request-id`).
//!
//! The Claude Code mod claims its turn with its own turn id and the message's text
//! ([`Turns::claim`]): the oldest turn with that text no one claimed yet, that started at most
//! [`CLAIM_GRACE`] before the mod asked, or else the next one to start. Two turns with the same
//! message ("continue") are then two turns, each with its own label and request id, whichever of
//! the mod and the request comes first. Texts stay in this process's memory, a few turns deep,
//! and are never logged.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{watch, Notify};

use crate::Label;

/// How many recent turns are kept.
const KEPT: usize = 16;

/// How long before the mod claims its turn the request may have started it: Claude Code's
/// turn start and its first request race. An older unclaimed turn is one the mod never asked
/// for (annotation was off), never this one.
pub const CLAIM_GRACE: Duration = Duration::from_secs(10);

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

struct Entry {
    prompt: Prompt,
    label: Pending,
    begun: Instant,
    /// The mod's id for the turn, once it claimed it.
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
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.iter().find(|e| e.prompt == prompt) {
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
            claimed: None,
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
