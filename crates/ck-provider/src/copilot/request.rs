//! Shape the encoded upload and identify the turn for every Copilot endpoint.

use std::collections::{HashMap, HashSet, VecDeque};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::PROVIDER;
use super::endpoint::Endpoint;
use super::turns::{Ids, Turns};
use crate::copilot_auth::USER_AGENT;
use crate::exec::{ExecError, FailureScope};
use crate::format::Format;
use crate::json as gj;
use crate::proxy::GoHeaders;
use crate::thinking::{self, ModelCaps, RequestThinking};
use crate::types::{Attempt, Client};

/// What the public model ids add to the ids Copilot knows.
const MODEL_PREFIX: &str = "copilot/";

/// Who asked for this request and the ids Copilot counts it under.
pub(super) struct Turn {
    initiator: &'static str,
    ids: Ids,
}

/// The body sent upstream and its turn, from the selected codec. `source` is the
/// client's protocol as payload rules name it.
pub(super) fn body(
    attempt: &Attempt<'_>,
    client: &Client<'_>,
    mut body: Vec<u8>,
    stream: bool,
    source: &str,
    endpoint: Endpoint,
    turns: &Turns,
) -> Result<(Vec<u8>, Turn), ExecError> {
    let requested = gj::get(&body, "model").str().trim().to_owned();
    let base = thinking::split_suffix(attempt.model).0.trim();
    let model = base.strip_prefix(MODEL_PREFIX).unwrap_or(base);
    gj::set_str(&mut body, "model", model);
    client.usage.upstream_model(model);
    let rules = crate::payload::Rules::of(attempt.cfg);
    let baseline = rules.baseline("", &body);
    let format = endpoint.format().as_str();
    let caps = attempt.resolved_model.map(|r| ModelCaps::from(&r.info));
    body = reasoning(attempt.model, caps.as_ref(), body, format)?;
    // The derived session stays the same as a conversation grows; a client that names its
    // session has none.
    let session = client.derived_session.or(client.session).unwrap_or_default();
    // Two client keys share no id, though they may name their sessions alike.
    let caller = crate::session::caller_scope(&client.caller.principal);
    // Read before the repairs, which add a user message that no person wrote.
    let turn = turn(turns, &body, [&attempt.credential.id, &caller, session]);
    match endpoint {
        Endpoint::Chat => {
            repair(&mut body, source == Format::OpenAI.as_str());
            if stream {
                gj::set_raw(&mut body, "stream_options.include_usage", "true");
            }
        }
        Endpoint::Responses => {
            let can_replay = source == Format::Claude.as_str()
                && crate::signature::provider_from_model_name(model).supports_responses_replay();
            responses(&mut body, can_replay);
        }
        Endpoint::Messages => {
            let mut text = String::from_utf8(body).map_err(|_| crate::exec::encoding(crate::codec::Error::Schema))?;
            if crate::claude::count_cache_controls(&text) == 0 {
                text = crate::claude::ensure_cache_control(text);
            }
            body = text.into_bytes();
        }
    }
    let body = crate::payload::apply(
        &rules,
        &crate::payload::Request {
            target_executor: "",
            model,
            requested_model: &requested,
            protocol: format,
            from_protocol: source,
            root: "",
            original: baseline.as_deref().unwrap_or_default(),
            request_path: client.route,
            headers: Some(client.headers),
        },
        body,
    )?;
    let body = thinking::normalize_after_payload_rules(&rules, body, model, format, PROVIDER, || caps.as_ref());
    Ok((body, turn))
}

/// The reasoning effort the model takes: the nearest level to the one asked for, and no
/// field for a model without reasoning.
fn reasoning(model: &str, caps: Option<&ModelCaps>, body: Vec<u8>, format: &str) -> Result<Vec<u8>, ExecError> {
    let request = RequestThinking {
        payload: None,
        original: None,
        model,
        // The upload is already in the target protocol.
        from: format,
        to: format,
        provider: PROVIDER,
        resolved: caps.map(Some),
        has_request_transformer: false,
        updates_changed: false,
    };
    thinking::apply_request_thinking(&request, body)
        .map_err(|error| ExecError::local(500, FailureScope::Request, error.message))
}

/// The server replays stored turns locally. Request encrypted reasoning for that replay.
fn responses(body: &mut Vec<u8>, can_replay: bool) {
    gj::set_raw(body, "store", "false");
    gj::delete(body, "previous_response_id");
    if !gj::get(body, "tools").exists() {
        gj::set_raw(body, "tools", "[]");
    }
    if can_replay || !matches!(gj::get(body, "reasoning.effort").str().as_ref(), "" | "none") {
        let include = gj::get(body, "include").array();
        if !include.iter().any(|item| item.str() == "reasoning.encrypted_content") {
            let mut values: Vec<_> = include.iter().map(|item| item.raw().to_vec()).collect();
            values.push(br#""reasoning.encrypted_content""#.to_vec());
            gj::set_raw(body, "include", gj::join(&values));
        }
    }
}

fn items(body: &[u8]) -> Vec<gj::Res<'_>> {
    let messages = gj::get(body, "messages");
    if messages.exists() {
        messages.array()
    } else {
        gj::get(body, "input").array()
    }
}

/// The request is a person's when its last message that is not a system message is theirs.
/// The turn is named by its `[credential, client key, session]` and everything people said
/// up to now, which its tool rounds repeat.
fn turn(turns: &Turns, body: &[u8], owner: [&str; 3]) -> Turn {
    let mut said = Sha256::new();
    let mut initiator = "user";
    for message in items(body) {
        match message.get("role").str().as_ref() {
            "system" | "developer" => {}
            "user" => {
                initiator = "user";
                // Only the words and pictures: clients move cache marks between requests.
                let content = message.get("content");
                if content.is_array() {
                    let mut human = false;
                    for part in content.array() {
                        if part.get("type").str() == "tool_result" {
                            continue;
                        }
                        human = true;
                        said.update(part.get("text").bytes());
                        let image = part.get("image_url");
                        if image.kind == gj::Kind::String {
                            said.update(image.bytes());
                        } else {
                            said.update(image.get("url").bytes());
                        }
                        said.update(part.get("source.data").bytes());
                    }
                    if !human {
                        initiator = "agent";
                        continue;
                    }
                } else {
                    said.update(content.bytes());
                }
                said.update([0]);
            }
            _ => initiator = "agent",
        }
    }
    let said = said.finalize();
    let id = |kind: &str, said: &[u8]| {
        let [credential, caller, session] = owner.map(str::as_bytes);
        let name = [credential, caller, session, kind.as_bytes(), said].join(&0);
        Uuid::new_v5(&Uuid::NAMESPACE_OID, &name)
    };
    let session = (!owner[2].is_empty()).then(|| id("session", &[]));
    Turn {
        initiator,
        ids: turns.ids(id("turn", &said), initiator == "user", session),
    }
}

/// Makes the messages ones Copilot reads: `system` for `developer`, strings for plain text
/// blocks, one name per tool call, and the images of tool results in a user message after
/// them.
fn repair(body: &mut Vec<u8>, chat_client: bool) {
    let messages = gj::get(body, "messages");
    if !messages.is_array() {
        return;
    }
    let messages = messages.array();
    let mut ids = CallIds::of(&messages);
    let mut out = Vec::with_capacity(messages.len());
    let mut images = Vec::new();
    for message in &messages {
        let mut role = message.get("role").str().into_owned();
        let mut message = message.raw().to_vec();
        if role != "tool" {
            relay(&mut out, &mut images);
        }
        if role == "developer" {
            role = "system".into();
            gj::set_str(&mut message, "role", &role);
        }
        // Copilot can ignore an assistant's history sent as text blocks. A Chat client's
        // other messages stay in the shape it chose.
        let assistant = role == "assistant";
        if assistant || (!chat_client && matches!(role.as_str(), "system" | "user")) {
            let text = plain_text(&gj::get(&message, "content"), assistant);
            if let Some(text) = text {
                gj::set_str(&mut message, "content", text);
            }
        }
        match role.as_str() {
            "assistant" => ids.calls(&mut message),
            "tool" => {
                ids.result(&mut message);
                take_images(&mut message, &mut images);
            }
            _ => {}
        }
        out.push(message);
    }
    relay(&mut out, &mut images);
    let joined = gj::join(&out);
    gj::set_raw(body, "messages", joined);
}

/// The text of `content` made only of bare text blocks; `many` allows more than one.
fn plain_text(content: &gj::Res<'_>, many: bool) -> Option<String> {
    if !content.is_array() {
        return None;
    }
    let parts = content.array();
    if parts.is_empty() || (!many && parts.len() != 1) {
        return None;
    }
    parts
        .iter()
        .map(|part| {
            let text = part.get("text");
            let bare = part.get("type").str() == "text" && text.kind == gj::Kind::String && part.map().len() == 2;
            bare.then(|| text.str().into_owned())
        })
        .collect()
}

/// Gives each repeated tool call id a new name, in the call and in its result: some models
/// count their ids from one again each round.
struct CallIds {
    /// Every id of the history and every new one, so that a new one collides with none.
    reserved: HashSet<String>,
    /// The ids already called, each with the number its next repeat tries first.
    next: HashMap<String, usize>,
    /// The latest assistant message's calls: each original id and the names given to it.
    batch: HashMap<String, VecDeque<String>>,
}

impl CallIds {
    fn of(messages: &[gj::Res<'_>]) -> Self {
        let calls = messages.iter().flat_map(|message| message.get("tool_calls").array());
        Self {
            reserved: calls.map(|call| call.get("id").str().into_owned()).collect(),
            next: HashMap::new(),
            batch: HashMap::new(),
        }
    }

    fn calls(&mut self, message: &mut Vec<u8>) {
        self.batch.clear();
        let mut renamed = false;
        let calls: Vec<Vec<u8>> = gj::get(message, "tool_calls")
            .array()
            .iter()
            .map(|call| {
                let mut raw = call.raw().to_vec();
                let id = call.get("id").str().into_owned();
                if !id.is_empty() {
                    let name = self.name(&id);
                    if name != id {
                        gj::set_str(&mut raw, "id", &name);
                        renamed = true;
                    }
                    self.batch.entry(id).or_default().push_back(name);
                }
                raw
            })
            .collect();
        if renamed {
            gj::set_raw(message, "tool_calls", gj::join(&calls));
        }
    }

    /// The name of one more call with `id`: the id itself at first, then the next free
    /// `id_2`, `id_3` and on.
    fn name(&mut self, id: &str) -> String {
        let Some(number) = self.next.get_mut(id) else {
            self.next.insert(id.to_owned(), 2);
            return id.to_owned();
        };
        loop {
            let name = format!("{id}_{number}");
            *number += 1;
            if self.reserved.insert(name.clone()) {
                return name;
            }
        }
    }

    fn result(&mut self, message: &mut Vec<u8>) {
        let id = gj::get(message, "tool_call_id").str().into_owned();
        if let Some(name) = self.batch.get_mut(&id).and_then(VecDeque::pop_front)
            && name != id
        {
            gj::set_str(message, "tool_call_id", &name);
        }
    }
}

/// Moves a tool result's images and files into `images`, the parts of the user message that
/// follows the results: a tool message carries text only.
fn take_images(message: &mut Vec<u8>, images: &mut Vec<Vec<u8>>) {
    let content = gj::get(message, "content");
    if !content.is_array() {
        return;
    }
    let (mut rest, mut texts, mut moved) = (Vec::new(), Vec::new(), false);
    for part in content.array() {
        match part.get("type").str().as_ref() {
            kind @ ("image_url" | "file") => {
                if kind == "image_url" {
                    images.push(br#"{"type":"text","text":"Here is an image:"}"#.to_vec());
                }
                images.push(part.raw().to_vec());
                moved = true;
            }
            kind => {
                if kind == "text" {
                    texts.push(part.get("text").str().into_owned());
                }
                rest.push(part.raw().to_vec());
            }
        }
    }
    if !moved {
        return;
    }
    if rest.len() == texts.len() {
        gj::set_str(message, "content", texts.join("\n"));
    } else {
        gj::set_raw(message, "content", gj::join(&rest));
    }
}

/// Ends a batch of tool results with the user message that carries their images.
fn relay(out: &mut Vec<Vec<u8>>, images: &mut Vec<Vec<u8>>) {
    if images.is_empty() {
        return;
    }
    let mut message = br#"{"role":"user","content":"#.to_vec();
    message.extend_from_slice(&gj::join(images));
    message.push(b'}');
    out.push(message);
    images.clear();
}

/// Whether any message holds an image, tool results included.
pub(super) fn has_image(body: &[u8]) -> bool {
    fn image(part: &gj::Res<'_>) -> bool {
        matches!(part.get("type").str().as_ref(), "image_url" | "image" | "input_image")
    }
    items(body).iter().any(|message| {
        message.get("output").array().iter().any(image)
            || message.get("content").array().iter().any(|part| {
                image(part)
                    || (part.get("type").str() == "tool_result" && part.get("content").array().iter().any(image))
            })
    })
}

/// The headers of one request, none of them copied from the client.
pub(super) fn headers(token: &str, turn: &Turn, stream: bool, vision: bool, endpoint: Endpoint) -> GoHeaders {
    let mut headers = GoHeaders::new();
    headers.set("Content-Type", "application/json");
    headers.set("Authorization", format!("Bearer {token}"));
    headers.set("User-Agent", format!("{USER_AGENT} client/github/cli"));
    headers.set("Editor-Version", "copilot-cli/1.0.117");
    headers.set("Copilot-Integration-Id", "copilot-developer-cli");
    headers.set("Copilot-Harness-Id", "copilot-sdk");
    headers.set("X-GitHub-Api-Version", "2026-08-01");
    if endpoint == Endpoint::Messages {
        headers.set("Anthropic-Version", "2023-06-01");
    } else {
        headers.set("Accept", "application/json");
        headers.set("Openai-Intent", "conversation-agent");
    }
    headers.set("X-Initiator", turn.initiator);
    headers.set("X-Interaction-Type", format!("conversation-{}", turn.initiator));
    headers.set("X-Interaction-Id", turn.ids.interaction.to_string());
    headers.set("X-Agent-Task-Id", turn.ids.task.to_string());
    headers.set("X-Client-Session-Id", turn.ids.session.to_string());
    if stream {
        headers.set("X-Stainless-Helper-Method", "stream");
    }
    if vision {
        headers.set("Copilot-Vision-Request", "true");
    }
    headers
}

#[cfg(test)]
#[path = "request_tests.rs"]
mod tests;
