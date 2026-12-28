//! The user status request and its response.

use super::*;

/// `DevinUserStatus`: plan, quota and account metadata from `GetUserStatus`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserStatus {
    pub email: String,
    pub user_name: String,
    pub user_id: String,
    pub team_id: String,
    pub org_id: String,
    pub org_name: String,
    pub plan: String,
    pub daily_quota_remaining_percent: Option<i64>,
    pub weekly_quota_remaining_percent: Option<i64>,
    pub daily_quota_reset_at: Option<DateTime<Utc>>,
    pub weekly_quota_reset_at: Option<DateTime<Utc>>,
    pub plan_start: Option<DateTime<Utc>>,
    pub plan_end: Option<DateTime<Utc>>,
}

impl UserStatus {
    /// The quota observation signals Go writes on refresh and login.
    pub fn quota_signals(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if !self.plan.is_empty() {
            out.push(("plan", self.plan.clone()));
        }
        for (key, percent) in [
            ("daily_quota_remaining_percent", self.daily_quota_remaining_percent),
            ("weekly_quota_remaining_percent", self.weekly_quota_remaining_percent),
        ] {
            if let Some(percent) = percent {
                out.push((key, format!("{percent}%")));
            }
        }
        for (key, at) in [
            ("daily_quota_reset_at", self.daily_quota_reset_at),
            ("weekly_quota_reset_at", self.weekly_quota_reset_at),
            ("plan_start", self.plan_start),
            ("plan_end", self.plan_end),
        ] {
            if let Some(at) = at {
                out.push((key, rfc3339(at)));
            }
        }
        out
    }
}

/// Go `time.Time.Format(time.RFC3339)` for a UTC time.
fn rfc3339(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn unix(secs: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_opt(secs, 0).single()
}

/// `BuildGetUserStatusRequest`.
pub(crate) fn user_status_request(session_token: &str, fingerprint: &str) -> Vec<u8> {
    let fingerprint = if fingerprint.is_empty() {
        device_fingerprint(session_token)
    } else {
        fingerprint.to_owned()
    };
    let mut meta = Vec::with_capacity(1024);
    pb::bytes(&mut meta, 1, b"chisel");
    pb::bytes(&mut meta, 2, b"3000.10.21");
    pb::bytes(&mut meta, 3, session_token.as_bytes());
    pb::bytes(&mut meta, 4, b"en");
    pb::bytes(&mut meta, 5, crate::kimi_http::go_os().as_bytes());
    pb::bytes(&mut meta, 7, b"3000.10.21");
    pb::bytes(&mut meta, 12, b"chisel");
    pb::bytes(&mut meta, 31, fingerprint.as_bytes());
    let mut out = Vec::with_capacity(meta.len() + 4);
    pb::bytes(&mut out, 1, &meta);
    out
}

/// Visits each field of a protobuf message; stops quietly at the first parse error.
/// `f` receives the field number and either its bytes or its varint.
fn fields(data: &[u8], mut f: impl FnMut(i64, Field<'_>)) -> Result<(), pb::Error> {
    let mut pos = 0;
    while pos < data.len() {
        let (num, wire, n) = pb::consume_tag(&data[pos..])?;
        pos += n;
        match wire {
            pb::BYTES => {
                let (b, n) = pb::consume_bytes(&data[pos..])?;
                pos += n;
                f(num, Field::Bytes(b));
            }
            pb::VARINT => {
                let (v, n) = pb::consume_varint(&data[pos..])?;
                pos += n;
                f(num, Field::Varint(v));
            }
            _ => pos += pb::consume_field_value(num, wire, &data[pos..])?,
        }
    }
    Ok(())
}

enum Field<'a> {
    Bytes(&'a [u8]),
    Varint(u64),
}

pub(super) fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// `parseSecondsSubfield`: the varint field 1, 0 when absent or malformed.
pub(super) fn seconds(data: &[u8]) -> i64 {
    let mut pos = 0;
    while pos < data.len() {
        let Ok((num, wire, n)) = pb::consume_tag(&data[pos..]) else {
            return 0;
        };
        pos += n;
        if wire == pb::VARINT {
            let Ok((v, n)) = pb::consume_varint(&data[pos..]) else {
                return 0;
            };
            pos += n;
            if num == 1 {
                return v as i64;
            }
        } else {
            let Ok(n) = pb::consume_field_value(num, wire, &data[pos..]) else {
                return 0;
            };
            pos += n;
        }
    }
    0
}

/// `ParseGetUserStatusResponse`.
pub fn parse_user_status(data: &[u8]) -> Result<UserStatus, String> {
    if data.is_empty() {
        return Err("empty response data".into());
    }
    let mut status = UserStatus::default();
    let mut pos = 0;
    while pos < data.len() {
        let (num, wire, n) = pb::consume_tag(&data[pos..]).map_err(|e| e.to_string())?;
        pos += n;
        if num == 1 && wire == pb::BYTES {
            let (user, n) = pb::consume_bytes(&data[pos..]).map_err(|e| e.to_string())?;
            pos += n;
            parse_user(user, &mut status);
        } else {
            pos += pb::consume_field_value(num, wire, &data[pos..]).map_err(|e| e.to_string())?;
        }
    }
    Ok(status)
}

fn parse_user(data: &[u8], status: &mut UserStatus) {
    let _ = fields(data, |num, field| {
        if let Field::Bytes(b) = field {
            match num {
                3 => status.user_name = text(b),
                5 => status.team_id = text(b),
                7 => status.email = text(b),
                13 => parse_plan_status(b, status),
                36 => status.user_id = text(b),
                _ => {}
            }
        }
    });
}

fn parse_plan_status(data: &[u8], status: &mut UserStatus) {
    // Protobuf omits zero-valued scalars even when the plan status is present.
    status.daily_quota_remaining_percent.get_or_insert(0);
    status.weekly_quota_remaining_percent.get_or_insert(0);
    let _ = fields(data, |num, field| match field {
        Field::Bytes(b) => match num {
            1 => parse_plan_info(b, status),
            2 => {
                let sec = seconds(b);
                if sec > 0 {
                    status.plan_start = unix(sec);
                }
            }
            3 => {
                let sec = seconds(b);
                if sec > 0 {
                    status.plan_end = unix(sec);
                }
            }
            _ => {}
        },
        Field::Varint(v) => match num {
            14 => status.daily_quota_remaining_percent = Some(v as i64),
            15 => status.weekly_quota_remaining_percent = Some(v as i64),
            17 if v > 0 => status.daily_quota_reset_at = unix(v as i64),
            18 if v > 0 => status.weekly_quota_reset_at = unix(v as i64),
            _ => {}
        },
    });
}

fn parse_plan_info(data: &[u8], status: &mut UserStatus) {
    let _ = fields(data, |num, field| {
        if let Field::Bytes(b) = field {
            match num {
                2 => status.plan = text(b),
                33 => {
                    let _ = fields(b, |num, field| {
                        if let Field::Bytes(b) = field {
                            match num {
                                4 => status.org_id = text(b),
                                8 => status.org_name = text(b),
                                _ => {}
                            }
                        }
                    });
                }
                _ => {}
            }
        }
    });
}
