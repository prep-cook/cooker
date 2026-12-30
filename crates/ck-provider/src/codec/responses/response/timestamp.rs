use super::*;

/// Python servers write Unix times as floats, some with a fraction: clients get whole seconds.
/// Any other value stays as the provider wrote it.
pub(super) fn normalize(doc: &mut Document, response: usize) -> Result<()> {
    if !matches!(doc.node(response)?.value, Value::Object) {
        return Ok(());
    }
    for name in ["created_at", "completed_at"] {
        let Some(node) = doc.member(response, name)? else {
            continue;
        };
        let Value::Number(text) = doc.node(node)?.value else {
            continue;
        };
        let mut cursor = doc.source(text)?.cursor(text.span)?;
        let mut digits = String::new();
        while let Some(byte) = cursor.next_byte()? {
            digits.push(char::from(byte));
        }
        if digits.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        if let Some(seconds) = digits.parse().ok().filter(|n: &f64| (0.0..=1e15).contains(n)) {
            doc.replace(node, Value::Unsigned(seconds as u64))?;
        }
    }
    Ok(())
}
