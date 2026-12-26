//! An authenticator and the part of the browser that speaks to it: one ES256 credential, no
//! attestation. What an honest one would not do is a field to set.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use btls::bn::BigNumContext;
use btls::ec::{EcGroup, EcKey, PointConversionForm};
use btls::ecdsa::EcdsaSig;
use btls::nid::Nid;
use btls::pkey::Private;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

const PRESENT: u8 = 0x01;
const VERIFIED: u8 = 0x04;
const ATTESTED: u8 = 0x40;

pub(crate) struct Authenticator {
    key: EcKey<Private>,
    pub(crate) id: Vec<u8>,
    /// The user handle that it was given.
    pub(crate) user: Vec<u8>,
    /// What the next answer says.
    pub(crate) counter: u32,
    /// Whether it asks for a finger or a PIN.
    pub(crate) verifies: bool,
}

fn sha256(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

fn encoded(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// What the browser of a page at `origin` says it was asked.
fn client_data(kind: &str, options: &Value, origin: &str) -> Vec<u8> {
    let data = json!({"type": kind, "challenge": options["challenge"], "origin": origin, "crossOrigin": false});
    data.to_string().into_bytes()
}

impl Authenticator {
    pub(crate) fn new(id: u8) -> Self {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        Self {
            key: EcKey::generate(&group).unwrap(),
            id: vec![id; 16],
            user: Vec::new(),
            counter: 1,
            verifies: true,
        }
    }

    fn data(&self, rp_id: &str, flags: u8) -> Vec<u8> {
        let verified = if self.verifies { VERIFIED } else { 0 };
        let mut data = sha256(rp_id.as_bytes());
        data.push(PRESENT | verified | flags);
        data.extend(self.counter.to_be_bytes());
        data
    }

    /// The public key as COSE (RFC 9053): EC2, ES256, P-256, x and y.
    fn public_key(&self) -> Vec<u8> {
        let mut context = BigNumContext::new().unwrap();
        let form = PointConversionForm::UNCOMPRESSED;
        let point = self.key.public_key().to_bytes(self.key.group(), form, &mut context);
        let point = point.unwrap();
        let (x, y) = point[1..].split_at(32);
        let mut key = vec![0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 0x20];
        key.extend(x);
        key.extend([0x22, 0x58, 0x20]);
        key.extend(y);
        key
    }

    /// `navigator.credentials.create()` on a page of `origin`.
    pub(crate) fn create(&mut self, options: &Value, origin: &str) -> Value {
        self.user = URL_SAFE_NO_PAD.decode(options["user"]["id"].as_str().unwrap()).unwrap();
        let mut data = self.data(options["rp"]["id"].as_str().unwrap(), ATTESTED);
        data.extend([0; 16]);
        data.extend(u16::try_from(self.id.len()).unwrap().to_be_bytes());
        data.extend(&self.id);
        data.extend(self.public_key());
        // {"fmt": "none", "attStmt": {}, "authData": data}
        let mut attestation = b"\xa3\x63fmt\x64none\x67attStmt\xa0\x68authData\x58".to_vec();
        attestation.push(u8::try_from(data.len()).unwrap());
        attestation.extend(data);
        json!({"id": encoded(&self.id), "rawId": encoded(&self.id), "type": "public-key",
            "response": {
                "attestationObject": encoded(attestation),
                "clientDataJSON": encoded(client_data("webauthn.create", options, origin)),
                "transports": ["internal"],
            },
            "clientExtensionResults": {}})
    }

    /// `navigator.credentials.get()` on a page of `origin`. The counter rises unless it is 0.
    pub(crate) fn get(&mut self, options: &Value, origin: &str) -> Value {
        if self.counter > 0 {
            self.counter += 1;
        }
        let data = self.data(options["rpId"].as_str().unwrap(), 0);
        let client = client_data("webauthn.get", options, origin);
        let signed = sha256(&[data.clone(), sha256(&client)].concat());
        let signature = EcdsaSig::sign(&signed, &self.key).unwrap().to_der().unwrap();
        json!({"id": encoded(&self.id), "rawId": encoded(&self.id), "type": "public-key",
            "response": {
                "authenticatorData": encoded(data),
                "clientDataJSON": encoded(client),
                "signature": encoded(signature),
                "userHandle": encoded(&self.user),
            },
            "clientExtensionResults": {}})
    }
}
