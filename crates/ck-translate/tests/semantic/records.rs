//! The mapped harness for tests that also publish records outside the codec.
#[path = "mod.rs"]
mod mapped;

use ck_provider::codec::{Result, encode};
use ck_stream::Writer;
pub use mapped::Mapped;

/// Appends one record to `writer`, as a producer other than the codec's own emitter would.
pub fn publish(
    writer: &mut Writer,
    kind: u32,
    write: impl Fn(&mut encode::Encoder<'_, '_>) -> Result<()>,
) -> Result<()> {
    let bytes = encode::owned(write, |_| true)?.expect("admitted");
    let mut record = writer.begin_record(bytes.len(), kind, 0)?;
    record.write(&bytes)?;
    record.commit()?;
    Ok(())
}
