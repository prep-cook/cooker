// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/search/response.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::search::response`)
use ck_provider::codec::{
    Error, ResponseEgress, Result,
    document::Document,
    event::{Identity, Kind},
    internal::Binding,
    provenance,
};
use ck_stream::{Lease, ScratchLease, Writer};

pub struct ResultEgress {
    binding: Binding,
    result: Option<Document>,
    done: bool,
    closed: bool,
}

impl ResultEgress {
    pub fn new(owner: &Writer, identity: Option<Identity>) -> Self {
        Self {
            binding: Binding::new(owner, identity),
            result: None,
            done: false,
            closed: false,
        }
    }

    fn record(
        &mut self,
        owner: &mut Writer,
        input: Lease,
        mut output: impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let (kind, mut doc) = self.binding.decode(owner, input)?;
        match kind {
            Kind::ResponseStart | Kind::Heartbeat => {}
            Kind::Operation if self.result.is_none() => {
                provenance::restore_bindings(&mut doc)?;
                self.result = Some(doc);
            }
            Kind::Done => {
                let result = self.result.as_ref().ok_or(Error::Schema)?;
                output(super::encode(owner, result)?)?;
                self.done = true;
            }
            Kind::Error | Kind::Cancelled => return Err(Error::Truncated),
            _ => return Err(Error::Schema),
        }
        Ok(())
    }
}

impl ResponseEgress for ResultEgress {
    fn advance(
        &mut self,
        owner: &mut Writer,
        input: Lease,
        output: impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if self.closed || self.done {
            return Err(Error::Closed);
        }
        let result = self.record(owner, input, output);
        if result.is_err() {
            self.closed = true;
        }
        result
    }

    fn finish(&mut self) -> Result<()> {
        if self.done {
            Ok(())
        } else {
            self.closed = true;
            Err(Error::Truncated)
        }
    }
}
