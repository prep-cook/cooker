//! Building the chat request.

use super::*;

/// The process-wide per-session request counter (`sessionTurnLRU`, 5000 sessions).
struct TurnCounters {
    counters: HashMap<String, (u64, u64)>,
    tick: u64,
}

static TURNS: Mutex<Option<TurnCounters>> = Mutex::new(None);

/// `NextDevinSessionTurnIndex`: 0 for a session's first request, then 1, 2, ...
pub(crate) fn next_turn_index(session_id: &str) -> u64 {
    let id = session_id.trim();
    if id.is_empty() {
        return 0;
    }
    let mut guard = TURNS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let turns = guard.get_or_insert_with(|| TurnCounters {
        counters: HashMap::new(),
        tick: 0,
    });
    turns.tick += 1;
    let tick = turns.tick;
    if let Some((count, used)) = turns.counters.get_mut(id) {
        *used = tick;
        let index = *count;
        *count += 1;
        return index;
    }
    if turns.counters.len() >= MAX_SESSION_TURN_COUNTERS
        && let Some(oldest) = turns
            .counters
            .iter()
            .min_by_key(|(_, (_, used))| *used)
            .map(|(k, _)| k.clone())
    {
        turns.counters.remove(&oldest);
    }
    turns.counters.insert(id.to_owned(), (1, tick));
    0
}

/// An image attached to a prompt (`DevinImage`).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Image {
    pub base64: Vec<u8>,
    pub mime: Vec<u8>,
}

/// `DevinToolCall`.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ToolCall {
    pub id: Vec<u8>,
    pub name: Vec<u8>,
    pub arguments: Vec<u8>,
}

/// `DevinPrompt`: one history turn. `source` is 1 user, 2 assistant, 4 tool.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Prompt {
    pub message_id: String,
    pub source: i64,
    pub content: Vec<u8>,
    pub images: Vec<Image>,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Vec<u8>,
    pub original_tool_call_id: Vec<u8>,
    pub is_orphaned_tool: bool,
    /// The type of a user media part Devin cannot send; never on the wire.
    pub dropped_part: String,
    pub thinking: Vec<u8>,
    pub signature: Vec<u8>,
    pub signature_type: Vec<u8>,
}

/// `DevinTool`.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Tool {
    pub name: Vec<u8>,
    pub description: Vec<u8>,
    pub parameters: Vec<u8>,
}

/// Everything `BuildDevinGetChatMessageRequest` encodes.
pub(crate) struct ChatRequest<'a> {
    pub session_token: &'a str,
    pub device_seed: &'a str,
    pub model_uid: &'a str,
    pub system_prompt: &'a [u8],
    pub prompts: &'a [Prompt],
    pub tools: &'a [Tool],
    pub temperature: Option<f64>,
    pub max_tokens: i64,
    pub session_id: &'a str,
    pub cascade_id: &'a str,
    pub matcher: Option<&'a SensitiveWords>,
}

/// `BuildDevinClientMetadataBytes`.
pub(crate) fn client_metadata(session_token: &str, device_seed: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(1024);
    pb::bytes(&mut out, 1, CLIENT_NAME.as_bytes());
    pb::bytes(&mut out, 2, CLIENT_VERSION.as_bytes());
    pb::bytes(&mut out, 3, session_token.as_bytes());
    pb::bytes(&mut out, 4, b"en");
    pb::bytes(&mut out, 5, crate::kimi_http::go_os().as_bytes());
    pb::bytes(&mut out, 7, CLIENT_VERSION.as_bytes());
    pb::bytes(&mut out, 12, CLIENT_NAME.as_bytes());
    pb::bytes(&mut out, 31, device_fingerprint(device_seed).as_bytes());
    out
}

/// `BuildDevinGetChatMessageRequest`. Takes the next turn index of `session_id`.
pub(crate) fn build_chat_request(r: &ChatRequest<'_>) -> Vec<u8> {
    let max_tokens = if r.max_tokens <= 0 {
        DEFAULT_MAX_TOKENS
    } else {
        r.max_tokens
    };
    let session_id = if r.session_id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        r.session_id.to_owned()
    };
    let cascade_id = if r.cascade_id.is_empty() {
        session_id.as_str()
    } else {
        r.cascade_id
    };
    let mut out = Vec::with_capacity(4096 + r.system_prompt.len());
    pb::bytes(&mut out, 1, &client_metadata(r.session_token, r.device_seed));
    if !r.system_prompt.is_empty() {
        let sanitized = sanitize_system_prompt(r.system_prompt, r.matcher);
        if !sanitized.is_empty() {
            pb::bytes(&mut out, 2, &sanitized);
        }
    }
    for p in r.prompts {
        pb::bytes(&mut out, 3, &prompt_message(p));
    }
    pb::uint(&mut out, 7, 5);
    pb::bytes(&mut out, 8, &completion_config(r.temperature, max_tokens));
    for tool in r.tools {
        if tool.name.is_empty() || is_codex_app_automation_update(b"", &tool.name) {
            continue;
        }
        pb::bytes(&mut out, 10, &tool_definition(tool));
    }
    pb::bytes(&mut out, 15, &session_block(&session_id, r.prompts));
    pb::bytes(&mut out, 16, cascade_id.as_bytes());
    pb::uint(&mut out, 20, 1);
    pb::bytes(&mut out, 21, r.model_uid.as_bytes());
    out
}

/// One `DevinPrompt` as a history message.
fn prompt_message(p: &Prompt) -> Vec<u8> {
    let mut m = Vec::with_capacity(256 + p.content.len());
    let message_id = if p.message_id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        p.message_id.clone()
    };
    pb::bytes(&mut m, 1, message_id.as_bytes());
    pb::uint(&mut m, 2, if p.source <= 0 { 1 } else { p.source as u64 });
    pb::bytes(&mut m, 3, &p.content);
    for tc in &p.tool_calls {
        let mut t = Vec::new();
        for (num, value) in [(1, &tc.id), (2, &tc.name), (3, &tc.arguments)] {
            if !value.is_empty() {
                pb::bytes(&mut t, num, value);
            }
        }
        pb::bytes(&mut m, 6, &t);
    }
    if !p.tool_call_id.is_empty() {
        pb::bytes(&mut m, 7, &p.tool_call_id);
    }
    for img in &p.images {
        let data = crate::gostr::trim_space(&img.base64);
        if data.is_empty() {
            continue;
        }
        let mut i = Vec::with_capacity(data.len() + 32);
        pb::bytes(&mut i, 1, data);
        let mime = crate::gostr::trim_space(&img.mime);
        pb::bytes(&mut i, 2, if mime.is_empty() { b"image/png" } else { mime });
        pb::bytes(&mut m, 10, &i);
    }
    if !p.thinking.is_empty() {
        pb::bytes(&mut m, 11, &p.thinking);
    }
    if !p.signature.is_empty() {
        pb::bytes(&mut m, 12, &p.signature);
    }
    if !p.signature_type.is_empty() {
        pb::bytes(&mut m, 18, &p.signature_type);
    }
    m
}

fn completion_config(temperature: Option<f64>, max_tokens: i64) -> Vec<u8> {
    let mut config = Vec::with_capacity(64);
    pb::uint(&mut config, 1, 1);
    pb::uint(&mut config, 2, max_tokens as u64);
    pb::uint(&mut config, 3, 400);
    pb::fixed64(&mut config, 5, temperature.unwrap_or(1.0).to_bits());
    pb::uint(&mut config, 7, 40);
    pb::fixed64(&mut config, 8, f64::from(0.95f32).to_bits());
    config
}

fn tool_definition(tool: &Tool) -> Vec<u8> {
    let mut t = Vec::new();
    pb::bytes(&mut t, 1, &tool.name);
    let description = tool_description(&tool.name, &tool.description);
    if !description.is_empty() {
        pb::bytes(&mut t, 2, &description);
    }
    if !tool.parameters.is_empty() {
        pb::bytes(&mut t, 3, &tool.parameters);
    }
    t
}

/// Field 15: the session, its next turn index and the user-turn mark.
fn session_block(session_id: &str, prompts: &[Prompt]) -> Vec<u8> {
    let turn = next_turn_index(session_id);
    let mut session = Vec::with_capacity(64);
    pb::bytes(&mut session, 1, session_id.as_bytes());
    if turn > 0 {
        pb::uint(&mut session, 2, turn);
    }
    pb::uint(&mut session, 3, 4);
    // 15.4 = 14 marks a user-turn boundary.
    let n = prompts.len();
    if n > 0 && prompts[n - 1].source == 1 && (turn == 0 || n < 2 || prompts[n - 2].source != 1) {
        pb::uint(&mut session, 4, 14);
    }
    session
}
