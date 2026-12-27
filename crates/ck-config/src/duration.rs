//! Durations as text.
use std::time::Duration;

/// `d` as Go's `time.Duration.String` writes it, a spelling [`crate::parse_duration`] reads back:
/// `1h30m0s`, `1.5s`, `250ms`.
pub fn format_duration(d: Duration) -> String {
    let nanos = d.as_nanos();
    // `width` is the number of decimals one unit has in nanoseconds.
    let decimal = |nanos: u128, width: usize| {
        let unit = 10u128.pow(width as u32);
        let text = format!("{}.{:0width$}", nanos / unit, nanos % unit);
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    };
    match nanos {
        0 => "0s".into(),
        1..1_000 => format!("{nanos}ns"),
        1_000..1_000_000 => format!("{}µs", decimal(nanos, 3)),
        1_000_000..1_000_000_000 => format!("{}ms", decimal(nanos, 6)),
        _ => {
            let seconds = decimal(nanos % 60_000_000_000, 9);
            let minutes = nanos / 60_000_000_000;
            match (minutes / 60, minutes % 60) {
                (0, 0) => format!("{seconds}s"),
                (0, m) => format!("{m}m{seconds}s"),
                (h, m) => format!("{h}h{m}m{seconds}s"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_written_as_go_writes_them() {
        for (d, text) in [
            (Duration::ZERO, "0s"),
            (Duration::from_nanos(7), "7ns"),
            (Duration::from_micros(3), "3µs"),
            (Duration::from_nanos(1_050), "1.05µs"),
            (Duration::from_millis(250), "250ms"),
            (Duration::from_secs(1), "1s"),
            (Duration::from_millis(1500), "1.5s"),
            (Duration::from_secs(10), "10s"),
            (Duration::from_secs(60), "1m0s"),
            (Duration::from_secs(5400), "1h30m0s"),
            (Duration::from_millis(3_723_004), "1h2m3.004s"),
            (Duration::from_secs(43_200), "12h0m0s"),
        ] {
            assert_eq!(format_duration(d), text);
            assert_eq!(crate::parse_duration(text), Some(d.as_nanos() as i64), "{text}");
        }
    }
}
