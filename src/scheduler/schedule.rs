//! Schedule expression parsing and next-fire computation. Pure, offline,
//! ported from tc-sched's `normalize.go`. Everything here is deterministic
//! given a zoned "now" (in production a `DateTime<Local>`: expressions are
//! read in the local time zone of the machine running mistl) -- no
//! filesystem, no network -- so it's fully covered by the inline unit tests
//! without a daemon. The computation is generic over the time zone so the
//! tests can pin a zone with known DST transitions instead of depending on
//! the zone of the machine running them.
//!
//! DST: a wall-clock time that occurs twice (clocks go back) fires at its
//! first occurrence. For the `@every ... HH:MM` forms, a wall-clock time that
//! does not exist (clocks go forward) fires at the first valid minute after
//! it. Calendar steps ("the next day", "the next week") are taken on the
//! local date, so the time of day does not drift across a DST change.

use std::str::FromStr;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Days, Duration, NaiveDate, TimeZone, Weekday};

/// A parsed schedule expression, ready to compute successive fire times
/// from. See `parse` for the accepted syntax.
pub(crate) enum Schedule {
    /// `@every Xw <dow> HH:MM`: every X weeks on a given weekday at a fixed
    /// time of day.
    WeeklyOnDow {
        days: Days,
        dow: Weekday,
        hour: u32,
        minute: u32,
    },
    /// `@every Xw HH:MM` / `@every Xd HH:MM`: a calendar interval at a
    /// fixed time of day.
    IntervalAtTime { days: Days, hour: u32, minute: u32 },
    /// `@every Xw`, `@every Xd`, `@every XwYd`, or `@every <go-duration>`:
    /// a plain fixed interval from "now".
    Interval(Duration),
    /// A 6-field (with-seconds) cron expression, including the ones mapped
    /// from `@hourly`/`@daily`/etc. Boxed: `cron::Schedule` is much larger
    /// than the interval variants (clippy::large_enum_variant).
    Cron(Box<cron::Schedule>),
}

impl Schedule {
    /// Next fire time after `t`, or `None` if there is no future occurrence
    /// within the supported date range.
    pub(crate) fn next_after<Tz: TimeZone>(&self, t: DateTime<Tz>) -> Option<DateTime<Tz>> {
        match self {
            Schedule::WeeklyOnDow {
                days,
                dow,
                hour,
                minute,
            } => next_after_weekly_on_dow(t, *days, *dow, *hour, *minute),
            Schedule::IntervalAtTime { days, hour, minute } => {
                let date = t.date_naive().checked_add_days(*days)?;
                next_at(t, date, *hour, *minute, Days::new(1))
            }
            Schedule::Interval(interval) => t.checked_add_signed(*interval),
            Schedule::Cron(schedule) => {
                let zone = t.timezone();
                // Search cron fields on a continuous wall clock, then resolve
                // each match in the schedule's zone. The cron iterator skips
                // ambiguous times when it resolves them itself.
                schedule.after(&t.naive_local().and_utc()).find_map(|wall| {
                    zone.from_local_datetime(&wall.naive_utc())
                        .earliest()
                        .filter(|next| next > &t)
                })
            }
        }
    }
}

/// Parses a schedule expression: `@every ...`, a descriptor (`@hourly` etc.),
/// or a 5- or 6-field cron expression. Case-insensitive, whitespace-trimmed.
/// Returns a clear `Err` (surfaced verbatim by `sched.add`/`sched.set`/
/// `sched.next`) on anything that doesn't match one of those forms.
pub(crate) fn parse(expr: &str) -> Result<Schedule> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        bail!("empty schedule expression");
    }
    if let Some(rest) = strip_every_prefix(trimmed) {
        return parse_every(rest).with_context(|| format!("invalid @every expression {trimmed:?}"));
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(cron_expr) = descriptor_cron(&lower) {
        return parse_cron(cron_expr);
    }
    parse_cron(trimmed)
}

/// Strips a case-insensitive `@every` prefix, requiring a word boundary
/// (whitespace) right after it so `@everything` (say) isn't misread.
fn strip_every_prefix(expr: &str) -> Option<&str> {
    const PREFIX: &str = "@every";
    if expr.len() < PREFIX.len()
        || !expr.is_char_boundary(PREFIX.len())
        || !expr.as_bytes()[..PREFIX.len()].eq_ignore_ascii_case(PREFIX.as_bytes())
    {
        return None;
    }
    let rest = &expr[PREFIX.len()..];
    if rest.is_empty() {
        return Some("");
    }
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.trim())
}

fn descriptor_cron(lower: &str) -> Option<&'static str> {
    match lower {
        "@hourly" => Some("0 0 * * * *"),
        "@daily" | "@midnight" => Some("0 0 0 * * *"),
        "@weekly" => Some("0 0 0 * * SUN"),
        "@monthly" => Some("0 0 0 1 * *"),
        "@yearly" | "@annually" => Some("0 0 0 1 1 *"),
        _ => None,
    }
}

/// Promotes a plain 5-field crontab expression to the 6-field (with-seconds)
/// form the `cron` crate requires, by prepending a `0` seconds field, and
/// rewrites the day-of-week field from crontab convention (0-7, 0/7 = Sunday
/// — what tc-sched's robfig parser accepts) to the crate's Quartz-style 1-7
/// (1 = Sunday), which would otherwise silently shift every numeric weekday
/// by one day.
fn parse_cron(expr: &str) -> Result<Schedule> {
    let mut fields: Vec<String> = expr.split_whitespace().map(str::to_owned).collect();
    if fields.len() == 5 {
        fields.insert(0, "0".to_owned());
    }
    if fields.len() == 6 {
        fields[5] = rewrite_dow_field(&fields[5]);
    }
    let normalized = fields.join(" ");
    let schedule = cron::Schedule::from_str(&normalized).with_context(|| {
        format!("invalid cron expression {expr:?} (normalized to {normalized:?})")
    })?;
    Ok(Schedule::Cron(Box::new(schedule)))
}

/// Maps every numeric weekday in a crontab day-of-week field (0-7, 0/7 =
/// Sunday) to the `cron` crate's 1-7 (1 = Sunday). Handles lists, ranges,
/// and steps; step divisors (after `/`) and non-numeric tokens (`*`, names)
/// pass through untouched. Out-of-range numbers are left alone so the crate
/// reports them as the user wrote them.
fn rewrite_dow_field(field: &str) -> String {
    fn map_num(tok: &str) -> String {
        match tok.parse::<u8>() {
            Ok(n) if n <= 7 => ((n % 7) + 1).to_string(),
            _ => tok.to_owned(),
        }
    }
    fn map_range(range: &str) -> String {
        range.split('-').map(map_num).collect::<Vec<_>>().join("-")
    }
    field
        .split(',')
        .map(|part| match part.split_once('/') {
            Some((range, step)) => format!("{}/{}", map_range(range), step),
            None => map_range(part),
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_every(rest: &str) -> Result<Schedule> {
    let parts: Vec<&str> = rest.split_whitespace().collect();
    match parts.len() {
        3 => {
            let days = parse_weeks_only(parts[0])
                .and_then(|weeks| weeks.checked_mul(7))
                .with_context(|| {
                    format!("expected a week interval like \"2w\", got {:?}", parts[0])
                })?;
            let dow = parse_dow(parts[1])
                .with_context(|| format!("expected a weekday (sun..sat), got {:?}", parts[1]))?;
            let (hour, minute) = parse_hhmm(parts[2])
                .with_context(|| format!("expected a time like \"21:00\", got {:?}", parts[2]))?;
            Ok(Schedule::WeeklyOnDow {
                days: Days::new(days as u64),
                dow,
                hour,
                minute,
            })
        }
        2 => {
            let days = parse_week_day(parts[0]).with_context(|| {
                format!(
                    "expected an interval like \"2w\" or \"3d\", got {:?}",
                    parts[0]
                )
            })?;
            let (hour, minute) = parse_hhmm(parts[1])
                .with_context(|| format!("expected a time like \"21:00\", got {:?}", parts[1]))?;
            Ok(Schedule::IntervalAtTime {
                days: Days::new(days as u64),
                hour,
                minute,
            })
        }
        1 => {
            if let Some(days) = parse_week_day(parts[0]) {
                let interval = Duration::try_days(days).context("@every interval is too large")?;
                return Ok(Schedule::Interval(interval));
            }
            if let Some((h, m, s)) = parse_hms(parts[0]) {
                let interval = Duration::hours(h) + Duration::minutes(m) + Duration::seconds(s);
                if interval <= Duration::zero() {
                    bail!("@every duration must be positive, got {:?}", parts[0]);
                }
                return Ok(Schedule::Interval(interval));
            }
            bail!("could not parse @every interval {:?}", parts[0]);
        }
        0 => bail!("@every needs an interval, e.g. \"@every 90m\""),
        _ => bail!("too many fields in @every expression: {rest:?}"),
    }
}

/// Splits a compact unit string like `"2w1d"` or `"1h30m"` into
/// `(number, unit_char)` pairs, in order. `None` if anything doesn't fit the
/// `<digits><letter>` pattern (no separators, no leftover characters).
fn parse_unit_pairs(s: &str) -> Option<Vec<(i64, char)>> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut result = Vec::new();
    let mut chars = s.chars().peekable();
    while chars.peek().is_some() {
        let mut digits = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_ascii_digit() {
                digits.push(c);
                chars.next();
            } else {
                break;
            }
        }
        if digits.is_empty() {
            return None;
        }
        let unit = chars.next()?.to_ascii_lowercase();
        let number: i64 = digits.parse().ok()?;
        result.push((number, unit));
    }
    Some(result)
}

fn parse_weeks_only(s: &str) -> Option<i64> {
    let pairs = parse_unit_pairs(s)?;
    if pairs.len() == 1 && pairs[0].1 == 'w' {
        Some(pairs[0].0)
    } else {
        None
    }
}

/// Weeks/days combination for `@every Xw`, `@every Xd`, `@every XwYd`
/// (and the interval half of `@every Xw HH:MM` / `@every Xd HH:MM`). Units
/// outside `{w, d}` (or a repeated unit) are rejected so this doesn't
/// accidentally accept an h/m/s go-duration too.
fn parse_week_day(s: &str) -> Option<i64> {
    let pairs = parse_unit_pairs(s)?;
    let mut weeks = 0i64;
    let mut days = 0i64;
    let mut seen_w = false;
    let mut seen_d = false;
    for (n, unit) in pairs {
        match unit {
            'w' if !seen_w => {
                seen_w = true;
                weeks = n;
            }
            'd' if !seen_d => {
                seen_d = true;
                days = n;
            }
            _ => return None,
        }
    }
    weeks.checked_mul(7)?.checked_add(days)
}

/// Go-style duration (`h`/`m`/`s` components, e.g. `"1h30m"`, `"45s"`).
/// Units outside `{h, m, s}` (or a repeated unit) are rejected.
fn parse_hms(s: &str) -> Option<(i64, i64, i64)> {
    let pairs = parse_unit_pairs(s)?;
    let mut hours = 0i64;
    let mut minutes = 0i64;
    let mut seconds = 0i64;
    let mut seen_h = false;
    let mut seen_m = false;
    let mut seen_s = false;
    for (n, unit) in pairs {
        match unit {
            'h' if !seen_h => {
                seen_h = true;
                hours = n;
            }
            'm' if !seen_m => {
                seen_m = true;
                minutes = n;
            }
            's' if !seen_s => {
                seen_s = true;
                seconds = n;
            }
            _ => return None,
        }
    }
    Some((hours, minutes, seconds))
}

fn parse_dow(s: &str) -> Option<Weekday> {
    match s.to_ascii_lowercase().as_str() {
        "sun" => Some(Weekday::Sun),
        "mon" => Some(Weekday::Mon),
        "tue" => Some(Weekday::Tue),
        "wed" => Some(Weekday::Wed),
        "thu" => Some(Weekday::Thu),
        "fri" => Some(Weekday::Fri),
        "sat" => Some(Weekday::Sat),
        _ => None,
    }
}

/// `HH:MM`, 24-hour, zero-padded minutes (hour may be 1 or 2 digits).
fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.split_once(':')?;
    if h.is_empty() || m.len() != 2 {
        return None;
    }
    if !h.bytes().all(|b| b.is_ascii_digit()) || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: u32 = h.parse().ok()?;
    let minute: u32 = m.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

/// Port of tc-sched's next-time algorithm for `@every Xw <dow> HH:MM`:
/// advance by X weeks on the calendar, then find the target weekday.
fn next_after_weekly_on_dow<Tz: TimeZone>(
    t: DateTime<Tz>,
    days: Days,
    dow: Weekday,
    hour: u32,
    minute: u32,
) -> Option<DateTime<Tz>> {
    let min_date = t.date_naive().checked_add_days(days)?;
    let advance = (dow.num_days_from_monday() as i64
        - min_date.weekday().num_days_from_monday() as i64)
        .rem_euclid(7);
    let date = min_date.checked_add_days(Days::new(advance as u64))?;
    next_at(t, date, hour, minute, Days::new(7))
}

/// Resolve the wall time, advancing to the first valid minute of any gap.
/// If the result has already passed, move to the next eligible date.
fn next_at<Tz: TimeZone>(
    t: DateTime<Tz>,
    mut date: NaiveDate,
    hour: u32,
    minute: u32,
    step: Days,
) -> Option<DateTime<Tz>> {
    let zone = t.timezone();
    loop {
        let wall_time = date.and_hms_opt(hour, minute, 0)?;
        // Chrono offsets are strictly within ±24 hours. The bound allows
        // a forward jump to cross midnight or even skip a calendar date.
        let next = (0..=48 * 60)
            .map_while(|minutes| wall_time.checked_add_signed(Duration::minutes(minutes)))
            .find_map(|wall| zone.from_local_datetime(&wall).earliest())?;
        if next > t {
            return Some(next);
        }
        date = date.checked_add_days(step)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, Local, LocalResult, NaiveDateTime, Timelike};

    /// A zone with known DST transitions, so the DST tests do not depend on
    /// the zone (or tzdata) of the machine running them. UTC-5 in winter,
    /// UTC-4 in summer; in 2026, clocks go forward on Sunday 8 March at
    /// 02:00 (02:00-02:59 does not exist) and back on Sunday 1 November at
    /// 02:00 (01:00-01:59 happens twice).
    #[derive(Clone, Copy, Debug)]
    struct UsLike2026;

    fn winter() -> FixedOffset {
        FixedOffset::west_opt(5 * 3600).unwrap()
    }

    fn summer() -> FixedOffset {
        FixedOffset::west_opt(4 * 3600).unwrap()
    }

    fn naive(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, 0)
            .unwrap()
    }

    impl TimeZone for UsLike2026 {
        type Offset = FixedOffset;

        fn from_offset(_offset: &FixedOffset) -> Self {
            UsLike2026
        }

        fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<FixedOffset> {
            self.offset_from_local_datetime(&local.and_hms_opt(12, 0, 0).unwrap())
        }

        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<FixedOffset> {
            if *local < naive(2026, 3, 8, 2, 0) || *local >= naive(2026, 11, 1, 2, 0) {
                LocalResult::Single(winter())
            } else if *local < naive(2026, 3, 8, 3, 0) {
                LocalResult::None
            } else if *local < naive(2026, 11, 1, 1, 0) {
                LocalResult::Single(summer())
            } else {
                LocalResult::Ambiguous(summer(), winter())
            }
        }

        fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
            self.offset_from_utc_datetime(&utc.and_hms_opt(12, 0, 0).unwrap())
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            if *utc >= naive(2026, 3, 8, 7, 0) && *utc < naive(2026, 11, 1, 6, 0) {
                summer()
            } else {
                winter()
            }
        }
    }

    /// A time in `UsLike2026` that exists exactly once.
    fn z(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<UsLike2026> {
        UsLike2026
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("unambiguous test time")
    }

    fn offset_secs(t: &DateTime<UsLike2026>) -> i32 {
        t.offset().local_minus_utc()
    }

    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("unambiguous test time")
    }

    #[test]
    fn every_weekly_on_dow_advances_to_target_weekday() {
        // 2026-07-10 is a Friday. Every 2 weeks on Sunday at 21:00.
        let sched = parse("@every 2w Sun 21:00").unwrap();
        let t = local(2026, 7, 10, 8, 0);
        let next = sched.next_after(t).unwrap();
        assert_eq!(next.weekday(), Weekday::Sun);
        // min_time = t + 14 days = 2026-07-24 (Fri); advance to next Sunday = 2026-07-26.
        assert_eq!(next, local(2026, 7, 26, 21, 0));
    }

    #[test]
    fn every_weekly_on_dow_is_case_insensitive() {
        let sched = parse("@EVERY 1w sun 06:00").unwrap();
        // 2026-07-10 is Friday; min_time = t + 7 days = 2026-07-17 (also Friday);
        // advance 2 days to Sunday 2026-07-19, which is still > t, so no extra week.
        let t = local(2026, 7, 10, 8, 0);
        let next = sched.next_after(t).unwrap();
        assert_eq!(next, local(2026, 7, 19, 6, 0));
    }

    #[test]
    fn every_weekly_on_dow_adds_a_week_when_the_candidate_time_already_passed() {
        let sched = parse("@every 0w Sun 06:00").unwrap();
        // 2026-07-12 is a Sunday; min_time = t (weeks = 0), landing the
        // candidate on today at 06:00 -- already before t's 08:00, so it
        // rolls to the following Sunday instead of firing "in the past".
        let t = local(2026, 7, 12, 8, 0);
        assert_eq!(sched.next_after(t).unwrap(), local(2026, 7, 19, 6, 0));
    }

    #[test]
    fn every_interval_at_time_snaps_to_time_of_day() {
        let sched = parse("@every 1d 09:30").unwrap();
        let t = local(2026, 7, 10, 8, 0);
        // base = t + 1 day = 2026-07-11 08:00; that date at 09:30 is already > t.
        assert_eq!(sched.next_after(t).unwrap(), local(2026, 7, 11, 9, 30));

        // A zero-length interval just snaps to the next HH:MM, rolling to
        // the next day once that time has already passed relative to t
        // (exercises the "if next <= t, add 24h" branch).
        let same_day = parse("@every 0d 09:30").unwrap();
        let before = local(2026, 7, 10, 8, 0);
        assert_eq!(
            same_day.next_after(before).unwrap(),
            local(2026, 7, 10, 9, 30)
        );
        let after = local(2026, 7, 10, 23, 0);
        assert_eq!(
            same_day.next_after(after).unwrap(),
            local(2026, 7, 11, 9, 30)
        );
    }

    #[test]
    fn every_plain_week_day_interval() {
        let t = local(2026, 7, 10, 8, 0);
        assert_eq!(
            parse("@every 2w").unwrap().next_after(t).unwrap(),
            t + Duration::days(14)
        );
        assert_eq!(
            parse("@every 3d").unwrap().next_after(t).unwrap(),
            t + Duration::days(3)
        );
        assert_eq!(
            parse("@every 1w2d").unwrap().next_after(t).unwrap(),
            t + Duration::days(9)
        );
    }

    #[test]
    fn every_go_duration_interval() {
        let t = local(2026, 7, 10, 8, 0);
        assert_eq!(
            parse("@every 90m").unwrap().next_after(t).unwrap(),
            t + Duration::minutes(90)
        );
        assert_eq!(
            parse("@every 1h30m").unwrap().next_after(t).unwrap(),
            t + Duration::hours(1) + Duration::minutes(30)
        );
        assert_eq!(
            parse("@every 45s").unwrap().next_after(t).unwrap(),
            t + Duration::seconds(45)
        );
    }

    #[test]
    fn every_zero_or_negative_duration_is_rejected() {
        assert!(parse("@every 0s").is_err());
    }

    #[test]
    fn descriptors_map_to_expected_cron_semantics() {
        // 2026-07-10 is a Friday.
        let t = local(2026, 7, 10, 12, 0);
        // @daily should fire at the next midnight.
        let next = parse("@daily").unwrap().next_after(t).unwrap();
        assert_eq!(next, local(2026, 7, 11, 0, 0));
        // @hourly fires at the next top of the hour.
        let next = parse("@hourly").unwrap().next_after(t).unwrap();
        assert_eq!(next, local(2026, 7, 10, 13, 0));
        // @weekly fires on Sunday at midnight.
        let next = parse("@weekly").unwrap().next_after(t).unwrap();
        assert_eq!(next.weekday(), Weekday::Sun);
        assert_eq!((next.hour(), next.minute()), (0, 0));
        // @midnight is an alias for @daily.
        assert_eq!(
            parse("@midnight").unwrap().next_after(t).unwrap(),
            local(2026, 7, 11, 0, 0)
        );
        // @monthly / @yearly / @annually just need to parse and produce a plausible time.
        assert!(parse("@monthly").unwrap().next_after(t).is_some());
        assert!(parse("@yearly").unwrap().next_after(t).is_some());
        assert!(parse("@annually").unwrap().next_after(t).is_some());
    }

    #[test]
    fn five_field_cron_is_promoted_to_six_fields() {
        // "0 9 * * *" (5-field, every day at 09:00) should behave the same
        // as its 6-field equivalent with an explicit seconds field.
        let t = local(2026, 7, 10, 8, 0);
        let five = parse("0 9 * * *").unwrap();
        let six = parse("0 0 9 * * *").unwrap();
        assert_eq!(five.next_after(t), six.next_after(t));
    }

    #[test]
    fn crontab_day_of_week_numbers_mean_crontab_days() {
        // 2026-07-10 is a Friday. In crontab (and tc-sched's robfig parser),
        // day-of-week 1 = Monday and 0 = Sunday; the `cron` crate's native
        // convention is 1 = Sunday, so without the rewrite these would all
        // land one day early.
        let t = local(2026, 7, 10, 12, 0);
        let monday = parse("0 0 * * 1").unwrap().next_after(t).unwrap();
        assert_eq!(monday.weekday(), Weekday::Mon);
        let sunday = parse("0 0 * * 0").unwrap().next_after(t).unwrap();
        assert_eq!(sunday.weekday(), Weekday::Sun);
        // Vixie cron also accepts 7 for Sunday.
        let sunday7 = parse("0 0 * * 7").unwrap().next_after(t).unwrap();
        assert_eq!(sunday7.weekday(), Weekday::Sun);
        // Names are shared by both conventions and pass through untouched.
        let named = parse("0 0 * * MON").unwrap().next_after(t).unwrap();
        assert_eq!(named.weekday(), Weekday::Mon);
    }

    #[test]
    fn rewrite_dow_field_handles_lists_ranges_and_steps() {
        assert_eq!(rewrite_dow_field("*"), "*");
        assert_eq!(rewrite_dow_field("0"), "1");
        assert_eq!(rewrite_dow_field("6"), "7");
        assert_eq!(rewrite_dow_field("7"), "1");
        assert_eq!(rewrite_dow_field("1-5"), "2-6"); // Mon-Fri
        assert_eq!(rewrite_dow_field("1,3,5"), "2,4,6");
        assert_eq!(rewrite_dow_field("1-5/2"), "2-6/2"); // step divisor untouched
        assert_eq!(rewrite_dow_field("*/2"), "*/2");
        assert_eq!(rewrite_dow_field("MON-FRI"), "MON-FRI");
        assert_eq!(rewrite_dow_field("9"), "9"); // out of range: crate reports it
    }

    #[test]
    fn raw_six_field_cron_expression_parses() {
        let sched = parse("0 0 9 * * *").unwrap();
        let t = local(2026, 7, 10, 8, 0);
        assert_eq!(sched.next_after(t).unwrap(), local(2026, 7, 10, 9, 0));
    }

    #[test]
    fn invalid_expressions_are_rejected_with_context() {
        assert!(parse("").is_err());
        assert!(parse("   ").is_err());
        assert!(parse("@every").is_err());
        assert!(parse("@every notaduration").is_err());
        assert!(parse("@every 2w notaday 21:00").is_err());
        assert!(parse("@every 2w Sun 25:99").is_err());
        assert!(parse("not a cron expression at all").is_err());
        assert!(parse("* * * * * * * *").is_err());
    }

    // -- time zone / DST --------------------------------------------------

    #[test]
    fn expressions_are_read_in_the_zone_of_now() {
        // The same expression fires at 09:00 *wall-clock* in whichever zone
        // "now" carries: 09:00 at UTC-5 is 14:00 UTC, 09:00 at +09:00 is
        // 00:00 UTC.
        let sched = parse("0 9 * * *").unwrap();
        let new_york = FixedOffset::west_opt(5 * 3600).unwrap();
        let tokyo = FixedOffset::east_opt(9 * 3600).unwrap();
        let t_ny = new_york.with_ymd_and_hms(2026, 1, 10, 8, 0, 0).unwrap();
        let t_tokyo = tokyo.with_ymd_and_hms(2026, 1, 10, 8, 0, 0).unwrap();
        assert_eq!(
            sched.next_after(t_ny).unwrap().naive_utc(),
            naive(2026, 1, 10, 14, 0)
        );
        assert_eq!(
            sched.next_after(t_tokyo).unwrap().naive_utc(),
            naive(2026, 1, 10, 0, 0)
        );
    }

    #[test]
    fn utc_now_reads_expressions_as_utc() {
        use chrono::Utc;
        let t = Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap();
        let next = parse("@daily").unwrap().next_after(t).unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 7, 11, 0, 0, 0).unwrap());
    }

    #[test]
    fn spring_forward_gap_fires_at_the_first_valid_minute() {
        // 02:30 does not exist on 2026-03-08; the run happens at 03:00 (the
        // first minute after the gap) instead of being dropped.
        let sched = parse("@every 0d 02:30").unwrap();
        let t = z(2026, 3, 8, 0, 30);
        let next = sched.next_after(t).unwrap();
        assert_eq!(next, z(2026, 3, 8, 3, 0));
        assert_eq!(offset_secs(&next), -4 * 3600);
        // The next day is back to the requested 02:30 (a time that exists).
        assert_eq!(sched.next_after(next).unwrap(), z(2026, 3, 9, 2, 30));
    }

    #[test]
    fn fall_back_ambiguous_time_fires_at_the_first_occurrence_only() {
        // 01:30 happens twice on 2026-11-01 (UTC-4, then UTC-5); the run is
        // at the first one, and the repeat does not fire a second time.
        let sched = parse("@every 0d 01:30").unwrap();
        let t = z(2026, 11, 1, 0, 0);
        let next = sched.next_after(t).unwrap();
        assert_eq!(next.naive_utc(), naive(2026, 11, 1, 5, 30));
        assert_eq!(offset_secs(&next), -4 * 3600);
        let after = sched.next_after(next).unwrap();
        assert_eq!(after, z(2026, 11, 2, 1, 30));
        assert_eq!(offset_secs(&after), -5 * 3600);
    }

    #[test]
    fn next_day_keeps_the_time_of_day_across_a_dst_change() {
        // 09:00 on the day clocks go forward is 09:00 local, not 09:00 plus
        // 24 elapsed hours (which would be 10:00).
        let sched = parse("@every 0d 09:00").unwrap();
        let spring = sched.next_after(z(2026, 3, 7, 10, 0)).unwrap();
        assert_eq!(spring, z(2026, 3, 8, 9, 0));
        assert_eq!(spring.hour(), 9);
        // Same when clocks go back (a 25-hour day).
        let fall = sched.next_after(z(2026, 10, 31, 10, 0)).unwrap();
        assert_eq!(fall, z(2026, 11, 1, 9, 0));
        assert_eq!(fall.hour(), 9);
    }

    #[test]
    fn timed_intervals_apply_the_base_step_on_the_local_calendar() {
        let sched = parse("@every 1d 09:00").unwrap();
        assert_eq!(
            sched.next_after(z(2026, 3, 7, 23, 30)),
            Some(z(2026, 3, 8, 9, 0))
        );
        assert_eq!(
            sched.next_after(z(2026, 11, 1, 0, 30)),
            Some(z(2026, 11, 2, 9, 0))
        );
    }

    #[test]
    fn weekly_on_dow_keeps_the_time_of_day_across_a_dst_change() {
        let sched = parse("@every 0w Sun 21:00").unwrap();
        // Friday 2026-03-06 -> Sunday 2026-03-08 (clocks go forward that day).
        let spring = sched.next_after(z(2026, 3, 6, 12, 0)).unwrap();
        assert_eq!(spring, z(2026, 3, 8, 21, 0));
        assert_eq!(spring.hour(), 21);
        // Friday 2026-10-30 -> Sunday 2026-11-01 (clocks go back that day).
        let fall = sched.next_after(z(2026, 10, 30, 12, 0)).unwrap();
        assert_eq!(fall, z(2026, 11, 1, 21, 0));
        assert_eq!(fall.hour(), 21);
        // A week later, from just after the Sunday run, is still 21:00.
        let following = sched.next_after(fall).unwrap();
        assert_eq!(following, z(2026, 11, 8, 21, 0));
    }

    #[test]
    fn plain_intervals_count_elapsed_time_across_a_dst_change() {
        // `@every 1d` is 24 elapsed hours, not "the same wall-clock time
        // tomorrow": across the spring-forward day the wall clock moves by
        // 25 hours.
        let t = z(2026, 3, 7, 10, 0);
        let next = parse("@every 1d").unwrap().next_after(t.clone()).unwrap();
        assert_eq!(next.clone() - t, Duration::hours(24));
        assert_eq!(next, z(2026, 3, 8, 11, 0));
    }

    #[test]
    fn cron_time_of_day_is_wall_clock_across_a_dst_change() {
        let sched = parse("0 9 * * *").unwrap();
        let spring = sched.next_after(z(2026, 3, 7, 10, 0)).unwrap();
        assert_eq!(spring, z(2026, 3, 8, 9, 0));
        let fall = sched.next_after(z(2026, 10, 31, 10, 0)).unwrap();
        assert_eq!(fall, z(2026, 11, 1, 9, 0));
    }

    #[test]
    fn cron_skips_missing_times_and_uses_only_the_first_repeated_time() {
        let sched = parse("30 1,2 * * *").unwrap();
        let spring = sched.next_after(z(2026, 3, 8, 0, 0)).unwrap();
        assert_eq!(spring, z(2026, 3, 8, 1, 30));
        assert_eq!(sched.next_after(spring), Some(z(2026, 3, 9, 1, 30)));

        let fall = sched.next_after(z(2026, 11, 1, 0, 0)).unwrap();
        assert_eq!(fall.naive_utc(), naive(2026, 11, 1, 5, 30));
        assert_eq!(sched.next_after(fall), Some(z(2026, 11, 1, 2, 30)));
        let second_hour = UsLike2026.from_utc_datetime(&naive(2026, 11, 1, 6, 0));
        assert_eq!(sched.next_after(second_hour), Some(z(2026, 11, 1, 2, 30)));
    }

    #[test]
    fn hourly_shortcut_fires_once_in_the_repeated_hour() {
        let sched = parse("@hourly").unwrap();
        let first = sched.next_after(z(2026, 11, 1, 0, 30)).unwrap();
        assert_eq!(first.naive_utc(), naive(2026, 11, 1, 5, 0));
        assert_eq!(sched.next_after(first), Some(z(2026, 11, 1, 2, 0)));
    }
}
