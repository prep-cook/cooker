//! Bounded per-route wire formats. Recovery accepts only complete canonical records.
use super::{directory::invalid, projection::*, *};
use std::os::unix::fs::FileExt;
fn envelope(id: Uuid, route: Route) -> io::Result<Frame> {
    Frame::encode(Line::Envelope {
        schema: if matches!(route, Route::CountTokens) {
            "obs1.v2"
        } else {
            "obs1.v1"
        },
        capture_id: id.simple().encode_lower(&mut [0; 32]),
        route,
        method: HttpMethod::Post,
    })
}
pub(super) fn write(
    file: &mut File,
    id: Uuid,
    route: Route,
    records: impl Iterator<Item = Record>,
) -> io::Result<bool> {
    let first = envelope(id, route)?;
    file.write_all(first.bytes())?;
    let mut bytes = first.len;
    for (i, record) in records.enumerate() {
        let seq = i + 1;
        let frame = Frame::encode(Line::Record { seq, record })?;
        bytes += frame.len;
        if seq + 1 >= CAPTURE_FRAMES || bytes + BUDGET.len() > CAPTURE_BYTES {
            return Ok(false);
        }
        file.write_all(frame.bytes())?;
    }
    Ok(true)
}
#[derive(serde::Deserialize)]
struct Numbered {
    seq: usize,
    #[serde(flatten)]
    record: Record,
}
pub(super) fn validate(file: &File, id: Uuid) -> io::Result<usize> {
    let len = file.metadata()?.len();
    if len == 0 || len > CAPTURE_BYTES as u64 {
        return Err(invalid());
    }
    let mut bytes = vec![0; len as usize];
    file.read_exact_at(&mut bytes, 0)?;
    let mut lines = bytes.split_inclusive(|b| *b == b'\n');
    let first = lines.next().ok_or_else(invalid)?;
    let route = route_of(id, first)?;
    let mut started = 0;
    let mut settled = std::collections::HashSet::new();
    let mut delivered = false;
    let mut rejection = None;
    let mut head = false;
    let mut shape = false;
    let mut response = false;
    for (i, line) in lines.enumerate() {
        let seq = i + 1;
        if seq + 1 >= CAPTURE_FRAMES || line.len() > 512 || delivered {
            return Err(invalid());
        }
        let row = canonical_row(line, seq)?;
        if matches!(route, Route::CountTokens) {
            count_row(seq, row.record, &mut started, &mut delivered)?;
            continue;
        }
        if matches!(route, Route::Responses) {
            responses_row(seq, row.record, &mut started, &mut settled, &mut delivered)?;
            continue;
        }
        if !matches!(route, Route::ChatCompletions) {
            if !realtime_row(route, seq, row.record, &mut rejection) {
                return Err(invalid());
            }
            delivered = matches!(row.record.fact, Fact::Delivery { .. });
            continue;
        }
        match (row.record.view, row.record.fact) {
            (View::ClientRequest, Fact::Head { .. }) if seq == 1 => head = true,
            (View::ClientRequest, Fact::ChatRequest { .. }) if seq == 2 && head => shape = true,
            (View::ClientRequest, Fact::Item { .. }) if shape && started == 0 => (),
            (View::UpstreamRequest { attempt }, Fact::GatewayAttempt { .. })
                if shape && attempt.get() == started + 1 =>
            {
                started += 1
            }
            (
                View::UpstreamResponse { attempt },
                Fact::AttemptResult { failure: None, .. }
                | Fact::AttemptResult {
                    outcome: Outcome::Failed,
                    failure: Some(AttemptFailure::Rejection(_)),
                    ..
                },
            ) if attempt.get() <= started && settled.insert(attempt) => (),
            (View::ClientResponse, Fact::Head { .. }) if started > 0 && !response => response = true,
            (View::ClientResponse, Fact::Event { .. }) if started > 0 => (),
            (View::ClientResponse, Fact::Delivery { .. }) if response && settled.len() == started as usize => {
                delivered = true
            }
            _ => return Err(invalid()),
        }
    }
    if !delivered {
        return Err(invalid());
    }
    Ok(bytes.len())
}

fn canonical_row(line: &[u8], seq: usize) -> io::Result<Numbered> {
    let row: Numbered = serde_json::from_slice(line)?;
    if row.seq != seq
        || Frame::encode(Line::Record {
            seq,
            record: row.record,
        })?
        .bytes()
            != line
    {
        return Err(invalid());
    }
    Ok(row)
}

/// The route whose envelope `first` is, byte for byte.
fn route_of(id: Uuid, first: &[u8]) -> io::Result<Route> {
    [
        Route::CountTokens,
        Route::ChatCompletions,
        Route::Responses,
        Route::LiveCall,
        Route::RealtimeCall,
        Route::RealtimeHangup,
    ]
    .into_iter()
    .find(|r| envelope(id, *r).is_ok_and(|e| e.bytes() == first))
    .ok_or_else(invalid)
}

fn count_row(seq: usize, record: Record, started: &mut u32, delivered: &mut bool) -> io::Result<()> {
    match (seq, record.view, record.fact) {
        (
            1,
            View::UpstreamRequest { attempt },
            Fact::GatewayAttempt {
                selected_target: 1..,
                public_model: None,
                selected_model: SelectedModel::Unavailable | SelectedModel::Catalogue { ordinal: 1.. },
                physical_sends: PhysicalSends::Unknown,
                outbound_model: OutboundModel::Unavailable,
                ..
            },
        ) => *started = attempt.get(),
        (2, View::UpstreamResponse { attempt }, Fact::CountNeutral { .. }) if attempt.get() == *started => (),
        (3, View::ClientResponse, Fact::Delivery { .. }) => *delivered = true,
        _ => return Err(invalid()),
    }
    Ok(())
}

fn responses_row(
    seq: usize,
    record: Record,
    started: &mut u32,
    settled: &mut std::collections::HashSet<std::num::NonZeroU32>,
    delivered: &mut bool,
) -> io::Result<()> {
    match (record.view, record.fact) {
        (
            View::UpstreamRequest { attempt },
            Fact::GatewayAttempt {
                physical_sends: PhysicalSends::Unknown,
                outbound_model: OutboundModel::Unavailable,
                public_model: None,
                ..
            },
        ) if seq == 1 && attempt.get() == 1 => *started = 1,
        (View::UpstreamResponse { attempt }, Fact::AttemptResult { outcome, failure, .. })
            if *started == 1
                && attempt.get() == 1
                && (failure.is_none()
                    || (matches!(outcome, Outcome::Failed) && failure.is_some_and(AttemptFailure::is_protocol)))
                && settled.insert(attempt) => {}
        (View::ClientResponse, Fact::Delivery { .. }) if *started == 1 && settled.len() == 1 => *delivered = true,
        _ => return Err(invalid()),
    }
    Ok(())
}

fn realtime_row(route: Route, seq: usize, row: Record, rejection: &mut Option<AttemptFailure>) -> bool {
    let offer = matches!(route, Route::LiveCall | Route::RealtimeCall);
    match (seq, row.view, row.fact) {
        (1, View::ClientRequest, Fact::Head { status: None, .. }) => true,
        (2, View::ClientRequest, Fact::CallOffer) => offer,
        (2, View::ClientRequest, Fact::PinnedHangup) => matches!(route, Route::RealtimeHangup),
        (3, View::UpstreamRequest { attempt }, Fact::GatewayAttempt { .. })
        | (
            4,
            View::UpstreamResponse { attempt },
            Fact::AttemptResult {
                outcome: Outcome::Completed,
                failure: None,
                ..
            },
        ) => attempt.get() == 1,
        (
            4,
            View::UpstreamResponse { attempt },
            Fact::AttemptResult {
                outcome: Outcome::Failed,
                failure: Some(failure),
                reported_total: None,
                charged: None,
                ..
            },
        ) if offer && attempt.get() == 1 => {
            *rejection = Some(failure);
            true
        }
        (
            5,
            View::ClientResponse,
            Fact::Head {
                status: Some(status), ..
            },
        ) => rejection.is_none_or(|failure| failure.matches_response(status)),
        (6, View::ClientResponse, Fact::CallAnswer) => offer && rejection.is_none(),
        (6, View::ClientResponse, Fact::HangupAccepted) => matches!(route, Route::RealtimeHangup),
        (6, View::ClientResponse, Fact::Delivery { .. }) => rejection.is_some(),
        (7, View::ClientResponse, Fact::Delivery { .. }) => rejection.is_none(),
        _ => false,
    }
}
