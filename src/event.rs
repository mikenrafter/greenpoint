use std::fmt::Write as _;
use std::io::{self, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::state::{Action, Outcome, State};

pub struct Event<'a> {
    pub before: State,
    pub after: State,
    pub outcome: Outcome,
    pub action: Action,
    pub sha: Option<&'a str>,
    pub exit_code: Option<i32>,
}

impl Event<'_> {
    pub fn append(&self, log: &mut impl Write) -> io::Result<()> {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        let time = timestamp(seconds)?;
        let sha = self.sha.map_or_else(|| "null".into(), json_string);
        let code = self
            .exit_code
            .map_or_else(|| "null".into(), |code| code.to_string());
        let (before, after, outcome, action) = (
            self.before.name(),
            self.after.name(),
            self.outcome.name(),
            self.action.name(),
        );
        let line = format!(
            "{{\"time\":\"{time}\",\"state_before\":\"{before}\",\"state_after\":\"{after}\",\"outcome\":\"{outcome}\",\"action\":\"{action}\",\"sha\":{sha},\"exit_code\":{code}}}\n"
        );
        log.write_all(line.as_bytes())
    }
}

fn json_string(text: &str) -> String {
    let mut json = String::from("\"");
    for character in text.chars() {
        match character {
            '"' => json.push_str("\\\""),
            '\\' => json.push_str("\\\\"),
            '\u{0}'..='\u{1f}' => {
                let _ = write!(json, "\\u{:04x}", u32::from(character));
            }
            _ => json.push(character),
        }
    }
    json.push('"');
    json
}

fn timestamp(seconds: u64) -> io::Result<String> {
    const SECONDS_PER_DAY: u64 = 86_400;
    const DAYS_PER_ERA: u64 = 146_097;

    let days = seconds / SECONDS_PER_DAY;
    let mut remaining = days % DAYS_PER_ERA;
    let mut year = 1970_u64.saturating_add((days / DAYS_PER_ERA).saturating_mul(400));
    loop {
        let days_in_year = if leap_year(year) { 366 } else { 365 };
        let Some(next) = remaining.checked_sub(days_in_year) else {
            break;
        };
        remaining = next;
        year = year.saturating_add(1);
    }
    if year > 9999 {
        return Err(io::Error::other("time exceeds the RFC 3339 year range"));
    }

    let month_lengths = [
        31,
        if leap_year(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 1_u64;
    for length in month_lengths {
        let Some(next) = remaining.checked_sub(length) else {
            break;
        };
        remaining = next;
        month = month.saturating_add(1);
    }
    let day = remaining.saturating_add(1);
    let hour = (seconds % SECONDS_PER_DAY) / 3600;
    let minute = (seconds % 3600) / 60;
    let second = seconds % 60;
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

const fn leap_year(year: u64) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

#[cfg(test)]
mod tests {
    use super::*;

    // why: one event must occupy one line and preserve quotes and control bytes.
    // catches: escaping quotes while leaving backslashes or control characters raw.
    #[test]
    fn escapes_json_strings() -> io::Result<()> {
        let mut log = Vec::new();
        Event {
            before: State::Failing,
            after: State::Passing,
            outcome: Outcome::Pass,
            action: Action::Commit,
            sha: Some("a\"\\\n\t\r\0\u{1f}é"),
            exit_code: Some(0),
        }
        .append(&mut log)?;
        let log = String::from_utf8(log).map_err(io::Error::other)?;
        assert!(log.ends_with(concat!(
            r#","sha":"a\"\\\u000a\u0009\u000d\u0000\u001fé","exit_code":0}"#,
            "\n"
        )));
        Ok(())
    }

    // why: RFC 3339 timestamps encode Gregorian dates and UTC time of day.
    // catches: treating every fourth year as leap, or omitting the UTC time fields.
    #[test]
    fn formats_utc_dates() -> io::Result<()> {
        assert_eq!(timestamp(0)?, "1970-01-01T00:00:00Z");
        assert_eq!(timestamp(951_827_696)?, "2000-02-29T12:34:56Z");
        assert_eq!(timestamp(4_107_542_400)?, "2100-03-01T00:00:00Z");
        assert_eq!(timestamp(12_622_780_800)?, "2370-01-01T00:00:00Z");
        Ok(())
    }
}
