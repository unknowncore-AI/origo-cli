use crate::store::{ControlError, Result};
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;

pub(super) struct Calendar<'a> {
    timezone: Tz,
    time: NaiveTime,
    weekdays: &'a [u64],
}

impl<'a> Calendar<'a> {
    pub(super) fn new(timezone: &str, hour: u64, minute: u64, weekdays: &'a [u64]) -> Result<Self> {
        let timezone = timezone
            .parse()
            .map_err(|_| ControlError::Invalid("calendar requires an IANA timezone".into()))?;
        if hour > 23 || minute > 59 {
            return Err(ControlError::Invalid(
                "calendar requires hour 0..23 and minute 0..59".into(),
            ));
        }
        let time = NaiveTime::from_hms_opt(hour as u32, minute as u32, 0).unwrap();
        if weekdays.is_empty()
            || weekdays
                .iter()
                .enumerate()
                .any(|(index, day)| !(1..=7).contains(day) || weekdays[..index].contains(day))
        {
            return Err(ControlError::Invalid(
                "calendar weekdays must be nonempty, unique values in 1 (Monday)..7 (Sunday)"
                    .into(),
            ));
        }
        Ok(Self {
            timezone,
            time,
            weekdays,
        })
    }

    fn local_date(&self, timestamp: u64) -> Result<NaiveDate> {
        i64::try_from(timestamp)
            .ok()
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .map(|time| time.with_timezone(&self.timezone).date_naive())
            .ok_or_else(|| ControlError::Invalid("calendar timestamp is out of range".into()))
    }

    fn occurrence(&self, date: NaiveDate) -> Option<u64> {
        if !self
            .weekdays
            .contains(&u64::from(date.weekday().number_from_monday()))
        {
            return None;
        }
        // A gap has no occurrence; a fold has exactly one, at its earlier instant.
        self.timezone
            .from_local_datetime(&date.and_time(self.time))
            .earliest()
            .and_then(|time| u64::try_from(time.timestamp_millis()).ok())
    }

    pub(super) fn first(&self, start: u64) -> Result<Option<u64>> {
        let mut date = self.local_date(start)?;
        loop {
            if let Some(at) = self.occurrence(date).filter(|at| *at >= start) {
                return Ok(Some(at));
            }
            let Some(next) = date.succ_opt() else {
                return Ok(None);
            };
            date = next;
        }
    }

    pub(super) fn coalesce(&self, due: u64, now: u64) -> Result<(u64, Option<u64>)> {
        // Consume all missed civil occurrences in this transaction, never by
        // replaying one old firing on every worker tick or adding fixed UTC days.
        let mut date = self.local_date(due)?;
        self.local_date(now)?;
        let mut missed = 0;
        loop {
            if let Some(at) = self.occurrence(date).filter(|at| *at > due) {
                if at > now {
                    return Ok((missed, Some(at)));
                }
                missed += 1;
            }
            let Some(next) = date.succ_opt() else {
                return Ok((missed, None));
            };
            date = next;
        }
    }
}
