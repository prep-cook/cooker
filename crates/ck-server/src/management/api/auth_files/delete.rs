//! Delete a credential while its document still has the requested hash.

use std::sync::{Arc, PoisonError};

use crate::management::api::Management;
use crate::management::api::admin::AdminError;
use crate::management::api::v0::credential_sources::{delete_locked, retry_busy};

pub(in crate::management::api) async fn delete(
    state: &Arc<Management>,
    id: String,
    expected: String,
) -> Result<(), AdminError> {
    let attempt = move |state: &Management| {
        let _disk = state.disk.lock().unwrap_or_else(PoisonError::into_inner);
        delete_locked(state, &id, &expected)
    };
    retry_busy(state, attempt).await
}
