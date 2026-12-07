use chrono::{DateTime, Local};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct ScheduleTimeZone {
    name: Option<String>,
    offset: String,
}

impl ScheduleTimeZone {
    pub(super) fn local(now: DateTime<Local>) -> Self {
        Self {
            name: local_name(),
            offset: now.offset().to_string(),
        }
    }
}

fn local_name() -> Option<String> {
    // Chrono's Local honors the process's TZ override on Unix.
    #[cfg(unix)]
    if let Ok(tz) = std::env::var("TZ") {
        match tz.as_str() {
            "" => return Some("UTC".to_owned()),
            "localtime" | "/etc/localtime" | ":/etc/localtime" => {}
            _ => return name_from_tz(&tz),
        }
    }

    let name = iana_time_zone::get_timezone().ok()?;
    #[cfg(target_os = "linux")]
    if let Ok(local_rules) = std::fs::read("/etc/localtime") {
        // A copied or bind-mounted localtime can disagree with /etc/timezone.
        let rules = std::fs::read(zoneinfo_file(&name)?).ok()?;
        if local_rules != rules {
            return None;
        }
    }
    Some(name)
}

#[cfg(unix)]
const ZONEINFO_DIRS: &[&str] = &[
    "/usr/share/zoneinfo",
    "/share/zoneinfo",
    "/etc/zoneinfo",
    "/usr/share/lib/zoneinfo",
];

#[cfg(unix)]
fn is_zone_name(name: &str) -> bool {
    name.split('/').all(|part| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_+.-".contains(&c))
    })
}

#[cfg(unix)]
fn zoneinfo_file(name: &str) -> Option<std::path::PathBuf> {
    use std::path::Path;

    if !is_zone_name(name) {
        return None;
    }
    ZONEINFO_DIRS
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|path| path.is_file())
}

#[cfg(unix)]
fn name_from_tz(tz: &str) -> Option<String> {
    use std::path::Path;

    let tz = tz.strip_prefix(':').unwrap_or(tz);
    let path = Path::new(tz);
    let (name, path) = if path.is_absolute() {
        let name = ZONEINFO_DIRS
            .iter()
            .copied()
            .chain(["/var/db/timezone/zoneinfo"])
            .find_map(|dir| path.strip_prefix(dir).ok())?
            .to_str()?;
        if !is_zone_name(name) || !path.is_file() {
            return None;
        }
        (name, path.to_path_buf())
    } else {
        (tz, zoneinfo_file(tz)?)
    };
    // A POSIX rule or arbitrary file path has no reliable IANA name.
    let rules = std::fs::read(path).ok()?;
    rules.starts_with(b"TZif").then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, TimeZone, Utc};
    use serde_json::json;

    #[test]
    fn serializes_name_and_offset() {
        let zone = ScheduleTimeZone {
            name: Some("Asia/Kolkata".to_owned()),
            offset: FixedOffset::east_opt(5 * 3600 + 30 * 60)
                .unwrap()
                .to_string(),
        };
        assert_eq!(
            json!(zone),
            json!({ "name": "Asia/Kolkata", "offset": "+05:30" })
        );
    }

    #[test]
    fn uses_the_actual_local_offset() {
        let now = Utc
            .with_ymd_and_hms(2026, 7, 1, 12, 0, 0)
            .unwrap()
            .with_timezone(&Local);
        assert_eq!(
            json!(ScheduleTimeZone::local(now))["offset"],
            now.offset().to_string()
        );
    }

    #[cfg(unix)]
    #[test]
    fn unnamed_overrides_do_not_inherit_the_system_zone() {
        assert_eq!(name_from_tz("EST5EDT,M3.2.0,M11.1.0"), None);
        assert_eq!(name_from_tz("Unknown/Zone"), None);
        assert_eq!(name_from_tz(":/etc/custom-timezone"), None);
        assert_eq!(
            name_from_tz(":/usr/share/zoneinfo/../zoneinfo/Asia/Tokyo"),
            None
        );
    }
}
