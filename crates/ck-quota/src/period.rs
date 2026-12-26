//! The periods a count runs over, as days of the server's local time.

use chrono::{DateTime, Datelike, Days, Months, NaiveDate, NaiveTime, TimeDelta, TimeZone, Utc};
use serde::{Deserialize, Serialize};

/// When a count starts anew: with the day, on Monday, on the first of the month, or never.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reset {
    Never,
    Day,
    Week,
    Month,
}

impl Reset {
    /// The first day of the period that holds `day`.
    pub fn start(self, day: NaiveDate) -> Option<NaiveDate> {
        match self {
            Reset::Never => None,
            Reset::Day => Some(day),
            Reset::Week => day.checked_sub_days(Days::new(day.weekday().num_days_from_monday().into())),
            Reset::Month => day.with_day(1),
        }
    }

    /// The first day of the period after the one that starts on `start`.
    pub fn next(self, start: NaiveDate) -> Option<NaiveDate> {
        match self {
            Reset::Never => None,
            Reset::Day => start.checked_add_days(Days::new(1)),
            Reset::Week => start.checked_add_days(Days::new(7)),
            Reset::Month => start.checked_add_months(Months::new(1)),
        }
    }
}

/// The instant `day` begins in `zone`: its first midnight, or where a clock change skips
/// midnight, the first time after it. Clocks change by whole quarters of an hour.
pub fn begins<Z: TimeZone>(zone: &Z, day: NaiveDate) -> DateTime<Utc> {
    let midnight = day.and_time(NaiveTime::MIN);
    (0..)
        .find_map(|quarters| {
            let local = midnight + TimeDelta::minutes(15 * quarters);
            zone.from_local_datetime(&local).earliest()
        })
        .expect("a zone skips no more than a day")
        .to_utc()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, MappedLocalTime, NaiveDateTime, Offset};

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    /// UTC+1, and UTC+2 from `forward` until `back`, both in UTC.
    #[derive(Clone, Copy)]
    struct Summer {
        forward: NaiveDateTime,
        back: NaiveDateTime,
    }

    impl TimeZone for Summer {
        type Offset = FixedOffset;

        fn from_offset(_: &FixedOffset) -> Self {
            unreachable!()
        }

        fn offset_from_local_date(&self, _: &NaiveDate) -> MappedLocalTime<FixedOffset> {
            unreachable!()
        }

        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> MappedLocalTime<FixedOffset> {
            // Summer time first: of two readings of a repeated hour it is the earlier.
            let mut fits = [2, 1]
                .map(|hours| FixedOffset::east_opt(hours * 3600).unwrap())
                .into_iter()
                .filter(|offset| self.offset_from_utc_datetime(&(*local - *offset)) == *offset);
            match (fits.next(), fits.next()) {
                (Some(first), Some(second)) => MappedLocalTime::Ambiguous(first, second),
                (Some(only), None) => MappedLocalTime::Single(only),
                _ => MappedLocalTime::None,
            }
        }

        fn offset_from_utc_date(&self, _: &NaiveDate) -> FixedOffset {
            unreachable!()
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            let summer = *utc >= self.forward && *utc < self.back;
            FixedOffset::east_opt(if summer { 7200 } else { 3600 }).unwrap().fix()
        }
    }

    #[test]
    fn periods_start_on_the_day_on_monday_and_on_the_first() {
        for (reset, on, start, next) in [
            (Reset::Day, "2026-12-31", "2026-12-31", "2027-01-01"),
            (Reset::Week, "2026-12-27", "2026-12-21", "2026-12-28"),
            (Reset::Week, "2026-12-28", "2026-12-28", "2027-01-04"),
            (Reset::Week, "2027-01-01", "2026-12-28", "2027-01-04"),
            (Reset::Month, "2026-12-31", "2026-12-01", "2027-01-01"),
            (Reset::Month, "2028-02-29", "2028-02-01", "2028-03-01"),
        ] {
            assert_eq!(reset.start(day(on)), Some(day(start)), "{reset:?} {on}");
            assert_eq!(reset.next(day(start)), Some(day(next)), "{reset:?} {on}");
        }
        assert_eq!(Reset::Never.start(day("2026-12-31")), None);
        assert_eq!(Reset::Never.next(day("2026-12-31")), None);
    }

    /// The instant a day begins is the first one whose local date is that day.
    fn begins_with_its_date(zone: Summer, on: &str, at: &str) {
        let at: DateTime<Utc> = at.parse().unwrap();
        assert_eq!(begins(&zone, day(on)), at, "{on}");
        let date = |instant: DateTime<Utc>| instant.with_timezone(&zone).date_naive();
        assert_eq!(date(at), day(on));
        assert_eq!(date(at - TimeDelta::seconds(1)), day(on).pred_opt().unwrap());
    }

    #[test]
    fn a_day_begins_right_where_the_clocks_change() {
        let utc = |text: &str| text.parse::<DateTime<Utc>>().unwrap().naive_utc();
        // Changes at 01:00 UTC, as in Europe: a day of 23 hours, and one of 25.
        let night = Summer {
            forward: utc("2026-03-29T01:00:00Z"),
            back: utc("2026-10-25T01:00:00Z"),
        };
        begins_with_its_date(night, "2026-03-29", "2026-03-28T23:00:00Z");
        begins_with_its_date(night, "2026-03-30", "2026-03-29T22:00:00Z");
        begins_with_its_date(night, "2026-10-25", "2026-10-24T22:00:00Z");
        begins_with_its_date(night, "2026-10-26", "2026-10-25T23:00:00Z");
        // Changes at local midnight: the day begins at 01:00, and midnight comes twice.
        let midnight = Summer {
            forward: utc("2026-03-28T23:00:00Z"),
            back: utc("2026-10-24T23:00:00Z"),
        };
        begins_with_its_date(midnight, "2026-03-29", "2026-03-28T23:00:00Z");
        begins_with_its_date(midnight, "2026-10-25", "2026-10-24T22:00:00Z");
    }
}
