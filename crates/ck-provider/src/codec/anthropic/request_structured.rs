use crate::codec::chat::request::json_schema;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
};

/// Keywords the structured-outputs JSON Schema limitations list as unsupported: numeric and
/// string bounds, and array constraints other than `minItems`. Object property counts are not
/// in the supported list either.
const UNSTRUCTURED: [&str; 13] = [
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "maxItems",
    "uniqueItems",
    "contains",
    "prefixItems",
    "minProperties",
    "maxProperties",
];
/// String formats structured outputs support.
const FORMATS: [&str; 10] = [
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];
/// Refuses a Gemini response schema that uses what Anthropic structured outputs cannot hold: an
/// [`UNSTRUCTURED`] keyword, `minItems` above 1, `additionalProperties` other than false, a
/// `format` outside [`FORMATS`], an enum value that is an object or array, an external `$ref`,
/// or `allOf` with `$ref`. A Gemini `Schema` (`converted`) is judged as its JSON Schema form,
/// whose counts are numbers. Keywords are refused, never stripped.
pub(super) fn structured(doc: &Document, schema: usize, converted: bool) -> Result<()> {
    if !matches!(doc.node(schema)?.value, Value::Object) {
        return Ok(());
    }
    for member in doc.children(schema)? {
        let name = doc.node(member)?.name.ok_or(Error::Schema)?;
        let is = |key: &str| doc.name_is(name, key);
        let one_of = |values: &[&str]| -> Result<bool> {
            values
                .iter()
                .try_fold(false, |yes, v| Ok(yes || doc.string_is(member, v)?))
        };
        let refused = if UNSTRUCTURED
            .iter()
            .try_fold(false, |yes, key| Ok::<_, Error>(yes || is(key)?))?
        {
            true
        } else if is("minItems")? {
            let count = match converted {
                true => json_schema::count_value(doc, member)?,
                false => doc.unsigned(member).ok(),
            };
            count.is_none_or(|n| n > 1)
        } else if is("additionalProperties")? {
            !matches!(doc.node(member)?.value, Value::Bool(false))
        } else if is("format")? {
            !one_of(&FORMATS)?
        } else if is("enum")? {
            let mut complex = false;
            for value in doc.children(member)? {
                complex |= matches!(doc.node(value)?.value, Value::Object | Value::Array);
            }
            complex
        } else if is("$ref")? {
            doc.chars(member)?.next_scalar()? != Some('#')
        } else if is("allOf")? {
            let mut with_ref = doc.member(schema, "$ref")?.is_some();
            for part in doc.children(member)? {
                with_ref |= matches!(doc.node(part)?.value, Value::Object) && doc.member(part, "$ref")?.is_some();
            }
            with_ref
        } else {
            false
        };
        if refused {
            return Err(Error::Unsupported);
        }
        let map = is("properties")? || is("$defs")? || is("definitions")? || is("patternProperties")?;
        let list = is("anyOf")? || is("allOf")? || is("oneOf")?;
        if map || list || (is("items")? && matches!(doc.node(member)?.value, Value::Array)) {
            for child in doc.children(member)? {
                structured(doc, child, converted)?;
            }
        } else if is("items")? || is("not")? {
            structured(doc, member, converted)?;
        }
    }
    Ok(())
}
