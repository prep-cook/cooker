//! The request and response streams attempts share.

use super::*;

/// The request stream, shared by the handler and every attempt: discarded with
/// `Terminal::Gone` when the last of them lets go, which is never before every attempt
/// settled (each finalizer holds a share until then).
pub(super) struct Upload(pub(super) Writer);

impl Drop for Upload {
    fn drop(&mut self) {
        self.0.finish(Terminal::Gone);
    }
}

/// The request document rebuilt from the request stream for a further attempt (the
/// Responses-only `withdraw_background` does not apply).
pub(super) fn rebuild(store: &Store, upload: &Upload, operation: Operation) -> codec::Result<OwnedRequest> {
    let mut records = store.reader(upload.0.id(), 0)?;
    let mut owner = upload.0.allocator();
    let (document, media) = codec::chat::request::read_request(&mut owner, &mut records)?;
    Ok(OwnedRequest {
        document,
        media,
        operation,
    })
}

/// The streams one attempt keeps: its response stream, discarded with `Terminal::Gone` when
/// the last share drops, which is never before settlement (the finalizer holds a share until
/// it settled), and a share of the request stream.
pub(crate) struct Streams {
    pub(crate) response: Writer,
    pub(super) upload: Arc<Upload>,
}
impl Streams {
    pub(crate) fn request(&self) -> &Writer {
        &self.upload.0
    }
}

impl Drop for Streams {
    fn drop(&mut self) {
        self.response.finish(Terminal::Gone);
    }
}
