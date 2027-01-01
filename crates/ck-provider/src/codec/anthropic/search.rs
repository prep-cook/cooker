//! Messages wire shapes for web search grounding.

use crate::codec::{Result, encode::Encoder};

/// The caller supplies quoted values so each renderer can preserve its string encoding.
pub fn location(
    e: &mut Encoder<'_, '_>,
    cited_text: impl FnOnce(&mut Encoder<'_, '_>) -> Result<()>,
    title: impl FnOnce(&mut Encoder<'_, '_>) -> Result<()>,
    url: impl FnOnce(&mut Encoder<'_, '_>) -> Result<()>,
    encrypted_index: Option<&str>,
) -> Result<()> {
    e.bytes(b"{\"cited_text\":")?;
    cited_text(e)?;
    e.bytes(b",\"title\":")?;
    title(e)?;
    e.bytes(b",\"type\":\"web_search_result_location\",\"url\":")?;
    url(e)?;
    if let Some(index) = encrypted_index {
        e.bytes(b",\"encrypted_index\":")?;
        e.string(index)?;
    }
    e.bytes(b"}")
}

/// A search source with its page title, when supplied, and any native replay content.
pub fn result(
    e: &mut Encoder<'_, '_>,
    title: Option<impl FnOnce(&mut Encoder<'_, '_>) -> Result<()>>,
    url: impl FnOnce(&mut Encoder<'_, '_>) -> Result<()>,
    encrypted_content: Option<&str>,
) -> Result<()> {
    e.bytes(b"{\"type\":\"web_search_result\",\"page_age\":null")?;
    if let Some(title) = title {
        e.bytes(b",\"title\":")?;
        title(e)?;
    }
    e.bytes(b",\"url\":")?;
    url(e)?;
    if let Some(content) = encrypted_content {
        e.bytes(b",\"encrypted_content\":")?;
        e.string(content)?;
    }
    e.bytes(b"}")
}
