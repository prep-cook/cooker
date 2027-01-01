use super::*;
use ck_provider::codec::identity::{answer_id, local};

/// Matches the native item type, including types that reach egress as opaque items.
pub(super) fn item_prefix(doc: &Document, item: usize) -> Result<&'static str> {
    for (kind, prefix) in [
        ("message", "msg_"),
        ("function_call", "fc_"),
        ("custom_tool_call", "ctc_"),
        ("reasoning", "rs_"),
        ("compaction", "cmp_"),
        ("web_search_call", "ws_"),
        ("file_search_call", "fs_"),
        ("code_interpreter_call", "ci_"),
        ("image_generation_call", "ig_"),
        ("computer_call", "cu_"),
        ("local_shell_call", "lsc_"),
        ("shell_call", "sh_"),
        ("apply_patch_call", "apc_"),
        ("mcp_call", "mcp_"),
        ("mcp_list_tools", "mcpl_"),
        ("mcp_approval_request", "mcpr_"),
    ] {
        if is(doc, item, "type", kind)? {
            return Ok(prefix);
        }
    }
    Ok("item_")
}

pub(super) fn scoped_id(doc: &Document, x: usize, field: &str, answer: LocalId, prefix: &str) -> Result<LocalId> {
    answer_id(prefix, answer, local(doc, doc.required(x, field)?)?)
}
