use super::*;

/// One tunnel's life: authenticate the first connection that proves it belongs to this
/// session, then dial the fixed target through the proxy and splice.
pub(super) async fn serve(
    listener: TcpListener,
    target: SocketAddr,
    dialer: Arc<dyn Dial>,
    user: String,
    password: String,
    on_forwarding: OnForwarding,
) {
    let mut validating: JoinSet<Option<(TcpStream, Vec<u8>)>> = JoinSet::new();
    let (client, frame) = loop {
        tokio::select! {
            biased;
            joined = validating.join_next(), if !validating.is_empty() => {
                if let Some(Ok(Some(found))) = joined {
                    break found;
                }
            }
            accepted = listener.accept() => {
                let Ok((conn, _)) = accepted else {
                    tracing::warn!("codex live TCP proxy: accept candidate connection failed");
                    return;
                };
                if validating.len() >= MAX_UNAUTHENTICATED {
                    tracing::warn!("codex live TCP proxy: rejected excess unauthenticated candidate connection");
                    continue;
                }
                let (user, password) = (user.clone(), password.clone());
                validating.spawn(async move {
                    let mut conn = conn;
                    match read_validated_frame(&mut conn, &user, &password).await {
                        Ok(frame) => Some((conn, frame)),
                        Err(e) => {
                            tracing::warn!(error = %e, "codex live TCP proxy: rejected unauthenticated candidate connection");
                            None
                        }
                    }
                });
            }
        }
    };
    // Claimed: one connection per tunnel. The listener and the other unauthenticated
    // connections close here.
    drop(listener);
    drop(validating);
    // A proxy diagnostic may include peer response text and headers.
    let Ok(mut upstream) = dialer.dial(target).await else {
        tracing::warn!("codex live TCP proxy: connect fixed upstream candidate failed");
        return;
    };
    if let Err(e) = upstream.write_all(&frame).await {
        tracing::warn!(error = %e, "codex live TCP proxy: forward authenticated ICE frame failed");
        return;
    }
    on_forwarding();
    let (mut client_read, mut client_write) = client.into_split();
    let (mut upstream_read, mut upstream_write) = tokio::io::split(upstream);
    // Either direction ending closes both (Go closes both connections).
    tokio::select! {
        _ = tokio::io::copy(&mut client_read, &mut upstream_write) => {}
        _ = tokio::io::copy(&mut upstream_read, &mut client_write) => {}
    }
}

/// `readValidatedICEBindingFrame`: the first RFC 4571 frame, which must be the session's
/// ICE binding request; returned with its length prefix.
pub(super) async fn read_validated_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    user: &str,
    password: &str,
) -> Result<Vec<u8>, String> {
    let mut header = [0u8; 2];
    reader
        .read_exact(&mut header)
        .await
        .map_err(|e| format!("read ICE-TCP frame header: {e}"))?;
    let size = usize::from(u16::from_be_bytes(header));
    if !(STUN_HEADER..=MAX_FRAME).contains(&size) {
        return Err(format!("invalid initial ICE-TCP STUN frame size {size}"));
    }
    let mut frame = vec![0u8; 2 + size];
    frame[..2].copy_from_slice(&header);
    reader
        .read_exact(&mut frame[2..])
        .await
        .map_err(|e| format!("read ICE-TCP STUN frame: {e}"))?;
    check_binding(&frame[2..], user, password)?;
    Ok(frame)
}

fn check_binding(payload: &[u8], user: &str, password: &str) -> Result<(), String> {
    let mut message = Message::new();
    message
        .unmarshal_binary(payload)
        .map_err(|e| format!("decode initial ICE-TCP STUN message: {e}"))?;
    strict(&mut message);
    if payload.len() != STUN_HEADER + message.length as usize {
        return Err("initial ICE-TCP STUN message contains trailing data".into());
    }
    if message.typ != BINDING_REQUEST {
        return Err(format!(
            "initial ICE-TCP STUN message has unexpected type {}",
            message.typ
        ));
    }
    let username = message
        .get(ATTR_USERNAME)
        .map_err(|e| format!("read initial ICE-TCP STUN username: {e}"))?;
    if username != user.as_bytes() {
        return Err("initial ICE-TCP STUN username does not match the media session".into());
    }
    check_integrity(&message, password.as_bytes())
        .map_err(|e| format!("verify initial ICE-TCP STUN integrity: {e}"))?;
    FINGERPRINT
        .check(&message)
        .map_err(|e| format!("verify initial ICE-TCP STUN fingerprint: {e}"))?;
    Ok(())
}

/// pion/stun v3.1.6 `MessageIntegrity.Check`: HMAC-SHA1 over the message up to the
/// MESSAGE-INTEGRITY attribute, the header length covering the attributes up to and
/// including it. (rtc-stun's older check also counts attributes after it.)
fn check_integrity(message: &Message, key: &[u8]) -> Result<(), String> {
    let tag = message.get(ATTR_MESSAGE_INTEGRITY).map_err(|e| e.to_string())?;
    let mut length = 0;
    for attribute in &message.attributes.0 {
        length += 4 + usize::from(attribute.length).div_ceil(4) * 4;
        if attribute.typ == ATTR_MESSAGE_INTEGRITY {
            break;
        }
    }
    let start = STUN_HEADER + length - 24;
    let mut header = [0u8; STUN_HEADER];
    header.copy_from_slice(&message.raw[..STUN_HEADER]);
    header[2..4].copy_from_slice(&(length as u16).to_be_bytes());
    let provider = rtc::crypto::default_provider().map_err(|e| e.to_string())?;
    let mut mac = provider
        .crypto()
        .new_hmac(rtc::crypto::HmacAlgorithm::Sha1, key)
        .map_err(|e| e.to_string())?;
    mac.verify(&[&header, &message.raw[STUN_HEADER..start]], &tag)
        .map_err(|_| "integrity check failed".to_owned())
}

/// pion/stun `WithStrict(true)` decoding: attributes after MESSAGE-INTEGRITY other than
/// MESSAGE-INTEGRITY-SHA256 and FINGERPRINT are dropped (RFC 8489).
fn strict(message: &mut Message) {
    let (mut seen_mi, mut seen_mi256) = (false, false);
    message.attributes.0.retain(|attribute| {
        let (mi, mi256, fingerprint) = (
            attribute.typ == ATTR_MESSAGE_INTEGRITY,
            attribute.typ == ATTR_MESSAGE_INTEGRITY_SHA256,
            attribute.typ == ATTR_FINGERPRINT,
        );
        let after = (seen_mi && !mi256 && !fingerprint) || (!seen_mi && seen_mi256 && !fingerprint);
        if after {
            return false;
        }
        seen_mi |= mi;
        seen_mi256 |= mi256;
        true
    });
}
