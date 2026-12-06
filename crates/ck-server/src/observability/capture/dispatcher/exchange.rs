use super::*;

impl Exchange {
    pub(crate) fn request_shape(
        &self,
        doc: &ck_provider::codec::document::Document,
        headers: &axum::http::HeaderMap,
        stream: bool,
    ) {
        let view = View::ClientRequest;
        self.record(Record {
            view,
            fact: Fact::Head {
                headers: headers.into(),
                framing: Framing::Json,
                length: LengthBucket::Unknown,
                status: None,
            },
        });
        self.record(Record {
            view,
            fact: Fact::ChatRequest { stream },
        });
        let shape = || -> ck_provider::codec::Result<()> {
            for message in doc.children(doc.required(doc.root(), "messages")?)? {
                if self.lost.load(Ordering::Relaxed) {
                    break;
                }
                let role = doc.required(message, "role")?;
                let mut selected = Role::Other;
                for (name, kind) in [
                    ("user", Role::User),
                    ("assistant", Role::Assistant),
                    ("system", Role::System),
                    ("developer", Role::Developer),
                    ("tool", Role::Tool),
                ] {
                    if doc.string_is(role, name)? {
                        selected = kind;
                        break;
                    }
                }
                self.record(Record {
                    view,
                    fact: Fact::Item {
                        role: selected,
                        class: EventClass::Start,
                    },
                });
            }
            Ok(())
        };
        if shape().is_err() {
            self.discard();
        }
    }
    pub(crate) fn take_response(response: &mut axum::response::Response) -> Option<Arc<Self>> {
        let observation = response.extensions_mut().remove::<Arc<Self>>()?;
        if !matches!(observation.route, Route::Responses | Route::CountTokens) {
            observation.response_head(response);
        }
        if response
            .extensions_mut()
            .remove::<realtime::AcceptedRealtimeResponse>()
            .is_some()
            && let Some(fact) = match observation.route {
                Route::LiveCall | Route::RealtimeCall => Some(Fact::CallAnswer),
                Route::RealtimeHangup => Some(Fact::HangupAccepted),
                _ => None,
            }
        {
            observation.record(Record {
                view: View::ClientResponse,
                fact,
            });
        }
        Some(observation)
    }
    fn response_head(&self, response: &axum::response::Response) {
        let framing = match response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
        {
            Some("application/sdp") if matches!(self.route, Route::LiveCall | Route::RealtimeCall) => Framing::Media,
            Some("text/event-stream") => Framing::Sse,
            Some("application/json") => Framing::Json,
            _ => Framing::Unknown,
        };
        self.record(Record {
            view: View::ClientResponse,
            fact: Fact::Head {
                headers: response.headers().into(),
                framing,
                length: LengthBucket::Unknown,
                status: Some(response.status().into()),
            },
        });
    }
}
