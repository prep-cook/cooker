//! Billing continuity and the caller identity applied to a request.

use super::*;

impl<'a> Ctx<'a> {
    /// `claudeDiagnosticsCredentialIdentity`.
    pub(super) fn continuity_identity(&self) -> String {
        if !self.credential.id.trim().is_empty() {
            return format!("id:{}", self.credential.id.trim());
        }
        let account = identity::account_uuid(self.credential);
        if !account.is_empty() {
            return format!("account:{account}");
        }
        String::new()
    }

    /// `resolveClaudeContinuityTags`.
    pub(super) fn continuity_tags(
        &self,
        headers: &http::HeaderMap,
        body: &str,
        session_id: &str,
        existing_prev: &str,
        existing_prompt: &str,
    ) -> (String, String, session::Continuity) {
        let session = if session_id.is_empty() {
            session::agent_session_uuid(
                &session::Inputs {
                    headers,
                    original: body,
                    translated: body,
                    derived: "",
                    execution: &self.execution,
                },
                false,
            )
        } else {
            session_id.to_owned()
        };
        // ClaudeRequestHasExecutionMetadata.
        let has_execution_metadata = !self.execution.is_empty();
        let new_turn = signals::new_prompt_turn(body);
        let begun = session::begin(&self.continuity_identity(), &session, new_turn, existing_prompt);
        if begun.key.is_empty() {
            return Default::default();
        }
        let prompt = if !existing_prompt.is_empty() {
            existing_prompt.to_owned()
        } else if !begun.previous_message_id.is_empty()
            && !begun.prompt_id.is_empty()
            && (has_execution_metadata || !new_turn)
        {
            begun.prompt_id.clone()
        } else if !has_execution_metadata {
            session::deterministic_prompt_id(&format!("cpa:prompt:{}", cloak::fingerprint_message(body)))
        } else {
            begun.prompt_id.clone()
        };
        let use_stored = has_execution_metadata || !existing_prev.is_empty();
        let prev = if use_stored && !begun.previous_request_id.is_empty() {
            begun.previous_request_id.clone()
        } else {
            existing_prev.to_owned()
        };
        let continuity = session::Continuity {
            key: begun.key,
            sequence: begun.sequence,
            previous_message_id: if use_stored {
                begun.previous_message_id
            } else {
                String::new()
            },
            previous_request_id: if use_stored {
                begun.previous_request_id
            } else {
                String::new()
            },
            prompt_id: prompt.clone(),
            initialized: true,
        };
        (prev, prompt, continuity)
    }

    /// `claudeCCHFallbackBillingHeader`.
    pub(super) fn fallback_billing(
        &self,
        headers: &http::HeaderMap,
        body: &str,
        detection: &detect::Detection,
        continuity: &session::Continuity,
        reminder: Option<String>,
    ) -> String {
        let probe = signals::probe_or_helper(body);
        let (mut prev, mut prompt) = signals::billing_tags(body);
        if !probe {
            if prev.is_empty() {
                prev = continuity.previous_request_id.clone();
            }
            if prompt.is_empty() {
                prompt = continuity.prompt_id.clone();
            }
        }
        let message = reminder.unwrap_or_else(|| cloak::fingerprint_message(body));
        cloak::billing_header(&cloak::Billing {
            signed: true,
            // A forwarded newer release signs with its own version, as its User-Agent
            // says.
            version: &profile::billing_version(
                detect::header(headers, "user-agent"),
                detection.confirmed,
                &self.settings,
            ),
            message: &message,
            entrypoint: &detection.entrypoint,
            workload: detect::header(headers, "x-ck-claude-workload"),
            subagent: signals::subagent(headers, body),
            prev_req: &prev,
            prompt_id: &prompt,
            human_turn: false,
        })
    }

    pub(super) fn apply_identity(&self, body: &str, session_id: &str) -> Result<String, ExecError> {
        let synthesize = self.cli_profile && !self.oauth_token;
        // Delegated providers seed from the stable auth identity, so a token rotation
        // does not rotate the device fingerprint.
        let seed = if self.kimi {
            identity_seed(self.credential)
        } else {
            self.api_key.clone()
        };
        let (device, account) = identity::wire_identity(self.credential, &seed, synthesize);
        // applyClaudeCLIIdentity wraps every ApplyClaudeCredentialMetadata error once more.
        identity::apply(body, &device, &account, session_id).map_err(|e| match e {
            identity::ApplyError::Plain(e) => plain_error(format!("apply Claude credential metadata: {e}")),
            identity::ApplyError::Request(e) => ExecError::local(
                400,
                FailureScope::Request,
                format!("apply Claude credential metadata: {e}"),
            ),
        })
    }
}
