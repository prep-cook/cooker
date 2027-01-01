//! The client egress under test, behind one object-safe view.

use super::*;
use codec::ResponseEgress;

/// Object-safe view of a response egress that appends its output to a buffer.
pub(super) trait ResponseEgressDyn {
    fn advance(&mut self, writer: &mut ck_stream::Writer, lease: ck_stream::Lease, output: &mut Vec<u8>);
    fn finish(&mut self);
}
impl<E: ResponseEgress> ResponseEgressDyn for E {
    fn advance(&mut self, writer: &mut ck_stream::Writer, lease: ck_stream::Lease, output: &mut Vec<u8>) {
        ResponseEgress::advance(self, writer, lease, |part| {
            output.extend_from_slice(&bytes(&part));
            Ok(())
        })
        .unwrap();
    }
    fn finish(&mut self) {
        ResponseEgress::finish(self).unwrap();
    }
}

/// The `client` egress under test.
pub(super) fn client_egress(
    m: &mut Mapped,
    client: Client,
    mode: BodyMode,
    answer: LocalId,
    identity: Identity,
) -> Box<dyn ResponseEgressDyn> {
    match client {
        Client::Gemini => {
            Box::new(gemini::egress::Egress::new(&mut m.writer, identity, Operation::Generate, mode, |_| {}).unwrap())
        }
        Client::Chat => Box::new(
            ck_translate::chat::egress::Egress::new(&mut m.writer, identity, Operation::Generate, mode, true, |_| {})
                .unwrap(),
        ),
        Client::Anthropic => Box::new(
            anthropic::egress::Egress::new(&mut m.writer, identity, Operation::Generate, mode, |_| {}).unwrap(),
        ),
        Client::Responses => Box::new(
            responses::egress::Egress::new(&mut m.writer, answer, Operation::Generate, mode, |_, _| {}).unwrap(),
        ),
    }
}
