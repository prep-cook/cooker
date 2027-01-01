use ck_stream::Writer;

use super::responses::response::Ingress;
use super::{
    BodyMode, Error, Operation, ResponseIngress, Result,
    event::{Emitter, Identity},
};
use crate::responses_compaction as capsule;

pub(crate) struct Summary {
    pub model: String,
    pub mode: BodyMode,
    pub operation: Operation,
}

impl Summary {
    pub fn new(model: &str, stream: bool, operation: Operation) -> Self {
        Self {
            model: model.to_owned(),
            mode: if stream {
                BodyMode::Streaming
            } else {
                BodyMode::Buffered
            },
            operation,
        }
    }

    pub fn publish(
        self,
        owner: &mut Writer,
        identity: Identity,
        terminal: &mut bool,
        text: &str,
        usage: impl FnOnce(&mut Emitter, &mut Writer) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let sealed = capsule::seal(text, &self.model).map_err(|_| Error::Schema)?;
        let mut response = Ingress::new(
            owner,
            identity,
            self.operation,
            self.mode,
            crate::gemini::MAX_LINE as u64,
        )?
        .with_final_usage(Box::new(usage));
        // After this point the Responses ingress publishes any stream error.
        *terminal = true;
        if self.mode == BodyMode::Streaming {
            for chunk in capsule::stream_chunks(&self.model, &sealed, None) {
                response.advance(owner, &chunk)?;
            }
        } else {
            response.advance(owner, &capsule::response(&self.model, &sealed, None))?;
        }
        response.finish(owner)
    }
}
