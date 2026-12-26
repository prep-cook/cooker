//! The passkey library behind the few calls the operations need. It checks the challenge, the
//! origin, the RP id, the signature, and that the user was present and verified. It accepts
//! ES256, ES384 and RS256 and asks for no attestation.
//!
//! Two of its defaults are replaced here: a passkey has to be discoverable, because the sign-in
//! names no user, and a sign-in is a dialog the user opens, not an offer in a form field.
//!
//! Its log lines hold challenges, credential ids and whole answers;
//! `observability::logging` drops them.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use webauthn_rs::prelude::{
    DiscoverableAuthentication, Passkey, PasskeyRegistration, PublicKeyCredential, RegisterPublicKeyCredential, Url,
    Uuid, Webauthn, WebauthnBuilder,
};

use super::ceremonies::LIFETIME;

/// What authenticators show for the server and for its one user.
const SERVER: &str = "Cooker";
const USER: &str = "admin";
const USER_SHOWN: &str = "Cooker administrator";
const SERIALIZES: &str = "options of strings, numbers and lists";

pub(crate) struct Verifier {
    pub(crate) origin: String,
    /// The host name of the origin, which a passkey is bound to.
    pub(crate) rp_id: String,
    webauthn: Webauthn,
}

/// The stored form of a credential.
#[derive(Serialize, Deserialize)]
struct Record {
    /// The counter of `credential` again, where the store finds it.
    counter: u32,
    credential: Passkey,
}

/// A verified new credential.
pub(crate) struct Enrolled {
    pub(crate) credential_id: Vec<u8>,
    pub(crate) record: String,
}

impl Verifier {
    /// None for an origin without a host name, which the configuration refuses.
    pub(crate) fn new(origin: &str) -> Option<Self> {
        let url = Url::parse(origin).ok()?;
        let rp_id = url.domain()?.to_owned();
        let builder = WebauthnBuilder::new(&rp_id, &url).ok()?;
        let webauthn = builder.rp_name(SERVER).timeout(LIFETIME).build().ok()?;
        Some(Self {
            origin: origin.to_owned(),
            rp_id,
            webauthn,
        })
    }

    /// The options of `navigator.credentials.create()` and what their answer is checked with. An
    /// authenticator that holds one of `held` makes no second passkey.
    pub(crate) fn start_enrolment(&self, user: Uuid, held: Vec<Vec<u8>>) -> (Value, PasskeyRegistration) {
        let (options, state) = self
            .webauthn
            .start_passkey_registration(user, USER, USER_SHOWN, Some(held))
            .expect("the user has a name");
        let mut options = serde_json::to_value(options.public_key).expect(SERIALIZES);
        let selection = &mut options["authenticatorSelection"];
        selection["residentKey"] = "required".into();
        selection["requireResidentKey"] = true.into();
        (options, state)
    }

    pub(crate) fn finish_enrolment(
        &self,
        answer: &RegisterPublicKeyCredential,
        state: &PasskeyRegistration,
    ) -> Option<Enrolled> {
        let credential = self.webauthn.finish_passkey_registration(answer, state).ok()?;
        // The library gives the counter in the serialized credential only.
        let counter = serde_json::to_value(&credential).ok()?["cred"]["counter"].as_u64()?;
        let credential_id = credential.cred_id().clone();
        let record = Record {
            counter: u32::try_from(counter).ok()?,
            credential,
        };
        Some(Enrolled {
            credential_id,
            record: serde_json::to_string(&record).ok()?,
        })
    }

    /// The options of `navigator.credentials.get()`, which name no credential and no user, and
    /// what their answer is checked with.
    pub(crate) fn start_sign_in(&self) -> (Value, DiscoverableAuthentication) {
        let (options, state) = self
            .webauthn
            .start_discoverable_authentication()
            .expect("a challenge needs no input");
        // Without the library's `mediation`, which would make it an offer in a form field.
        let options = serde_json::to_value(options.public_key).expect(SERIALIZES);
        (options, state)
    }

    /// The user handle and the credential id that an answer claims; nothing of it is checked yet.
    pub(crate) fn claimed<'a>(&self, answer: &'a PublicKeyCredential) -> Option<(Uuid, &'a [u8])> {
        self.webauthn.identify_discoverable_authentication(answer).ok()
    }

    /// Checks an answer against the stored `record`, and returns the record with the new counter
    /// and backup state.
    pub(crate) fn finish_sign_in(
        &self,
        answer: &PublicKeyCredential,
        state: DiscoverableAuthentication,
        record: &str,
    ) -> Option<String> {
        let mut credential = serde_json::from_str::<Record>(record).ok()?.credential;
        let result = self
            .webauthn
            .finish_discoverable_authentication_v2(answer, state, &credential)
            .ok()?;
        credential.update_credential(&result)?;
        let counter = result.counter();
        serde_json::to_string(&Record { counter, credential }).ok()
    }
}
