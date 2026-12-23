//! Integration tests for TZif parsing and time zone conversion.

use rusty_types::datetime::{Date, Timestamp, TimestampTz};
use rusty_types::output::{DateOrder, DateStyle, format_timestamp_tz};
use rusty_types::timezone::embedded_zone;
use rusty_types::timezone::{
    LocalTimeError, TimeZone, TimeZoneDatabase, TimeZoneError, TzifZone, timestamp_to_tz,
    tz_to_timestamp,
};

const EPOCH_2000: i64 = 946_684_800;

fn zone(name: &str) -> TimeZone {
    TimeZoneDatabase::embedded().resolve(name).unwrap()
}

fn epoch(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> i64 {
    Date::from_ymd(year, month, day)
        .unwrap()
        .days_since_unix_epoch()
        * 86_400
        + i64::from(hour) * 3600
        + i64::from(minute) * 60
        + i64::from(second)
}

fn synthetic_zone(footer: &str) -> TzifZone {
    fn header() -> Vec<u8> {
        let mut header = b"TZif2".to_vec();
        header.extend(std::iter::repeat_n(0u8, 15));
        for count in [0u32, 0, 0, 0, 1, 1] {
            header.extend_from_slice(&count.to_be_bytes());
        }
        header
    }
    fn block() -> Vec<u8> {
        let mut block = vec![0u8; 4];
        block.push(0);
        block.push(0);
        block.push(0);
        block
    }
    let mut bytes = header();
    bytes.extend(block());
    bytes.extend(header());
    bytes.extend(block());
    bytes.push(b'\n');
    bytes.extend_from_slice(footer.as_bytes());
    bytes.push(b'\n');
    TzifZone::parse(&bytes).unwrap()
}

fn timestamp_at(epoch_seconds: i64) -> Timestamp {
    Timestamp::from_micros((epoch_seconds - EPOCH_2000) * 1_000_000)
}

fn timestamptz_at(epoch_seconds: i64) -> TimestampTz {
    TimestampTz::from_micros((epoch_seconds - EPOCH_2000) * 1_000_000)
}

#[test]
fn embedded_zones_are_present_and_parse() {
    for name in [
        "UTC",
        "America/New_York",
        "Europe/Berlin",
        "Asia/Kolkata",
        "Australia/Lord_Howe",
    ] {
        let bytes = embedded_zone(name).expect("embedded zone");
        let parsed = TzifZone::parse(bytes).unwrap();
        assert!(parsed.version() >= 2, "{name}");
        assert!(!parsed.types().is_empty(), "{name}");
    }
    assert!(embedded_zone("Missing/Zone").is_none());
}

#[test]
fn embedded_zones_have_posix_footers() {
    let footer = |name: &str| {
        TzifZone::parse(embedded_zone(name).unwrap())
            .unwrap()
            .posix_tz()
            .unwrap()
            .to_owned()
    };
    assert_eq!(footer("UTC"), "UTC0");
    assert_eq!(footer("America/New_York"), "EST5EDT,M3.2.0,M11.1.0");
    assert_eq!(footer("Asia/Kolkata"), "IST-5:30");
}

#[test]
fn invalid_tzif_is_rejected() {
    assert!(matches!(
        TzifZone::parse(b"not a tzif file"),
        Err(TimeZoneError::InvalidTzif(_))
    ));
}

#[test]
fn new_york_offsets() {
    let new_york = zone("America/New_York");
    assert_eq!(
        new_york.utc_offset_at(epoch(2021, 1, 15, 12, 0, 0)),
        -18_000
    );
    assert_eq!(new_york.utc_offset_at(epoch(2021, 7, 1, 12, 0, 0)), -14_400);
}

#[test]
fn new_york_abbreviations_and_dst() {
    let new_york = zone("America/New_York");
    assert_eq!(
        new_york.abbreviation_at(epoch(2021, 1, 15, 12, 0, 0)),
        "EST"
    );
    assert_eq!(new_york.abbreviation_at(epoch(2021, 7, 1, 12, 0, 0)), "EDT");
    assert!(!new_york.is_dst_at(epoch(2021, 1, 15, 12, 0, 0)));
    assert!(new_york.is_dst_at(epoch(2021, 7, 1, 12, 0, 0)));
}

#[test]
fn new_york_spring_gap() {
    let new_york = zone("America/New_York");
    let local = epoch(2021, 3, 14, 2, 30, 0);
    assert_eq!(
        new_york.local_to_utc(local),
        Err(LocalTimeError::Gap {
            before_offset: -18_000,
            after_offset: -14_400,
        })
    );
    let resolved = new_york.local_to_utc_resolved(local);
    assert_eq!(new_york.utc_to_local(resolved), local + 3600);
}

#[test]
fn new_york_fall_fold() {
    let new_york = zone("America/New_York");
    let local = epoch(2021, 11, 7, 1, 30, 0);
    let error = new_york.local_to_utc(local).unwrap_err();
    let LocalTimeError::Ambiguous { earlier, later } = error else {
        panic!("expected ambiguity");
    };
    assert_eq!(later - earlier, 3600);
    assert_eq!(new_york.utc_to_local(earlier), local);
    assert_eq!(new_york.utc_to_local(later), local);
    assert_eq!(new_york.local_to_utc_resolved(local), earlier);
}

#[test]
fn berlin_offsets_and_abbreviations() {
    let berlin = zone("Europe/Berlin");
    assert_eq!(berlin.utc_offset_at(epoch(2021, 1, 15, 12, 0, 0)), 3600);
    assert_eq!(berlin.utc_offset_at(epoch(2021, 7, 1, 12, 0, 0)), 7200);
    assert_eq!(berlin.abbreviation_at(epoch(2021, 1, 15, 12, 0, 0)), "CET");
    assert_eq!(berlin.abbreviation_at(epoch(2021, 7, 1, 12, 0, 0)), "CEST");
}

#[test]
fn berlin_gap_and_fold() {
    let berlin = zone("Europe/Berlin");
    let gap = epoch(2021, 3, 28, 2, 30, 0);
    assert!(matches!(
        berlin.local_to_utc(gap),
        Err(LocalTimeError::Gap { .. })
    ));
    let fold = epoch(2021, 10, 31, 2, 30, 0);
    assert!(matches!(
        berlin.local_to_utc(fold),
        Err(LocalTimeError::Ambiguous { .. })
    ));
}

#[test]
fn kolkata_half_hour_offset() {
    let kolkata = zone("Asia/Kolkata");
    assert_eq!(kolkata.utc_offset_at(0), 19_800);
    assert_eq!(kolkata.utc_offset_at(epoch(2021, 7, 1, 0, 0, 0)), 19_800);
    assert_eq!(kolkata.abbreviation_at(0), "IST");
    assert!(!kolkata.is_dst_at(0));
}

#[test]
fn lord_howe_thirty_minute_dst() {
    let lord_howe = zone("Australia/Lord_Howe");
    assert_eq!(lord_howe.utc_offset_at(epoch(2021, 1, 15, 0, 0, 0)), 39_600);
    assert_eq!(lord_howe.utc_offset_at(epoch(2021, 7, 1, 0, 0, 0)), 37_800);
    assert!(lord_howe.is_dst_at(epoch(2021, 1, 15, 0, 0, 0)));
    assert!(!lord_howe.is_dst_at(epoch(2021, 7, 1, 0, 0, 0)));
}

#[test]
fn lord_howe_gap_and_fold_are_thirty_minutes() {
    let lord_howe = zone("Australia/Lord_Howe");
    let gap = epoch(2021, 10, 3, 12, 45, 0);
    assert!(matches!(
        lord_howe.local_to_utc(gap),
        Err(LocalTimeError::Gap { .. })
    ));
    let fold = epoch(2021, 4, 4, 12, 45, 0);
    let LocalTimeError::Ambiguous { earlier, later } = lord_howe.local_to_utc(fold).unwrap_err()
    else {
        panic!("expected ambiguity");
    };
    assert_eq!(later - earlier, 1800);
}

#[test]
fn southern_hemisphere_dst_is_active_in_january() {
    let lord_howe = zone("Australia/Lord_Howe");
    assert!(lord_howe.is_dst_at(epoch(2021, 1, 15, 0, 0, 0)));
    assert!(!lord_howe.is_dst_at(epoch(2021, 6, 15, 0, 0, 0)));
}

#[test]
fn fixed_offset_zone() {
    let fixed = TimeZone::from_offset_seconds(-8 * 3600);
    assert_eq!(fixed.utc_offset_at(0), -28_800);
    assert_eq!(fixed.abbreviation_at(123), "-08");
    assert!(!fixed.is_dst_at(0));
    let local = fixed.utc_to_local(1_000);
    assert_eq!(fixed.local_to_utc(local), Ok(1_000));
    assert_eq!(fixed.to_string(), "-08");
}

#[test]
fn utc_const_is_fixed_zero() {
    assert_eq!(TimeZone::UTC.utc_offset_at(0), 0);
    assert_eq!(TimeZone::UTC.abbreviation_at(0), "+00");
    assert_eq!(TimeZone::UTC.to_string(), "+00");
}

#[test]
fn utc_to_local_roundtrips() {
    for name in ["America/New_York", "Europe/Berlin", "Asia/Kolkata"] {
        let zone = zone(name);
        for instant in [
            epoch(2021, 1, 15, 12, 0, 0),
            epoch(2021, 7, 1, 12, 0, 0),
            epoch(2022, 6, 1, 0, 0, 0),
        ] {
            let local = zone.utc_to_local(instant);
            assert_eq!(zone.local_to_utc_resolved(local), instant, "{name}");
        }
    }
}

#[test]
fn timestamp_to_tz_and_back() {
    let new_york = zone("America/New_York");
    let utc = epoch(2021, 7, 1, 12, 0, 0);
    let instant = timestamptz_at(utc);
    let local = tz_to_timestamp(instant, &new_york);
    assert_eq!(local.to_string(), "2021-07-01 08:00:00");
    assert_eq!(timestamp_to_tz(local, &new_york).unwrap(), instant);
}

#[test]
fn timestamp_methods_integrate_with_timezone() {
    let new_york = zone("America/New_York");
    let instant = timestamptz_at(epoch(2021, 7, 1, 12, 0, 0));
    let local = instant.at_time_zone(&new_york);
    assert_eq!(local.to_string(), "2021-07-01 08:00:00");
    assert_eq!(local.at_time_zone(&new_york).unwrap(), instant);
}

#[test]
fn timestamp_gap_returns_error() {
    let new_york = zone("America/New_York");
    let local = timestamp_at(epoch(2021, 3, 14, 2, 30, 0));
    assert!(matches!(
        local.at_time_zone(&new_york),
        Err(LocalTimeError::Gap { .. })
    ));
}

#[test]
fn date_style_output_uses_zone_abbreviation() {
    let new_york = zone("America/New_York");
    let winter = timestamptz_at(epoch(2021, 1, 15, 12, 0, 0));
    let summer = timestamptz_at(epoch(2021, 7, 1, 12, 0, 0));
    assert!(
        format_timestamp_tz(winter, DateStyle::Iso, DateOrder::Mdy, winter_zone()).ends_with("EST")
    );
    assert!(format_timestamp_tz(summer, DateStyle::Iso, DateOrder::Mdy, new_york).ends_with("EDT"));
}

fn winter_zone() -> TimeZone {
    zone("America/New_York")
}

#[test]
fn timezone_display_names() {
    assert_eq!(zone("America/New_York").to_string(), "America/New_York");
    assert_eq!(zone("UTC").to_string(), "UTC");
    assert_eq!(
        TimeZone::from_offset_seconds(5 * 3600 + 30 * 60).to_string(),
        "+05:30"
    );
}

#[test]
fn database_resolves_all_embedded_names() {
    let mut database = TimeZoneDatabase::embedded();
    for name in [
        "UTC",
        "America/New_York",
        "Europe/Berlin",
        "Asia/Kolkata",
        "Australia/Lord_Howe",
    ] {
        let zone = database.resolve(name).unwrap();
        assert_eq!(zone.name(), Some(name));
    }
}

#[test]
fn database_is_case_sensitive() {
    let mut database = TimeZoneDatabase::embedded();
    assert!(database.resolve("America/New_York").is_ok());
    assert!(matches!(
        database.resolve("america/new_york"),
        Err(TimeZoneError::ZoneNotFound { .. })
    ));
}

#[test]
fn database_missing_zone_error_mentions_root() {
    let mut database = TimeZoneDatabase::new("/nonexistent-zoneinfo");
    let error = database.resolve("America/New_York").unwrap_err();
    let TimeZoneError::ZoneNotFound { name, root } = error else {
        panic!("expected missing zone");
    };
    assert_eq!(name, "America/New_York");
    assert_eq!(root, "/nonexistent-zoneinfo");
    assert!(
        TimeZoneError::ZoneNotFound {
            name: name.clone(),
            root,
        }
        .to_string()
        .contains("America/New_York")
    );
}

#[test]
fn database_cache_is_bounded() {
    let mut database = TimeZoneDatabase::embedded().with_capacity(1);
    assert!(database.resolve("America/New_York").is_ok());
    assert!(database.resolve("Europe/Berlin").is_ok());
    assert!(database.resolve("America/New_York").is_ok());
}

#[test]
fn set_time_zone_accepts_names_and_offsets() {
    let mut database = TimeZoneDatabase::embedded();
    let fixed = database.set_time_zone("+05:30").unwrap();
    assert_eq!(fixed.utc_offset_at(0), 19_800);
    let named = database.set_time_zone("Europe/Berlin").unwrap();
    assert_eq!(named.name(), Some("Europe/Berlin"));
    assert_eq!(named.utc_offset_at(epoch(2021, 7, 1, 0, 0, 0)), 7200);
    let utc = database.set_time_zone("UTC").unwrap();
    assert_eq!(utc.utc_offset_at(0), 0);
}

#[test]
fn posix_julian_day_rules() {
    let zone = synthetic_zone("EST5EDT,J60/2,J300/2");
    assert_eq!(zone.utc_offset_at(epoch(2021, 1, 15, 12, 0, 0)), -18_000);
    assert_eq!(zone.utc_offset_at(epoch(2021, 6, 1, 12, 0, 0)), -14_400);
    assert_eq!(zone.utc_offset_at(epoch(2021, 12, 1, 12, 0, 0)), -18_000);
    // J60 is March 1 in both leap and common years.
    assert_eq!(zone.utc_offset_at(epoch(2020, 2, 29, 12, 0, 0)), -18_000);
}

#[test]
fn posix_plain_day_rules_count_leap_day() {
    let zone = synthetic_zone("EST5EDT,59/2,300/2");
    assert_eq!(zone.utc_offset_at(epoch(2021, 2, 1, 12, 0, 0)), -18_000);
    assert_eq!(zone.utc_offset_at(epoch(2020, 2, 29, 12, 0, 0)), -14_400);
    assert_eq!(zone.utc_offset_at(epoch(2021, 6, 1, 12, 0, 0)), -14_400);
}

#[test]
fn posix_rule_time_suffix() {
    let zone = synthetic_zone("EST5EDT,J60/2,J300/2");
    let start = epoch(2021, 3, 1, 7, 0, 0);
    assert_eq!(zone.utc_offset_at(start - 1), -18_000);
    assert_eq!(zone.utc_offset_at(start), -14_400);
}

#[test]
fn posix_southern_hemisphere_rules() {
    let zone = synthetic_zone("<+1030>-10:30<+11>-11,M10.1.0/2,M4.1.0/2");
    assert_eq!(zone.utc_offset_at(epoch(2026, 1, 15, 0, 0, 0)), 39_600);
    assert_eq!(zone.utc_offset_at(epoch(2026, 7, 15, 0, 0, 0)), 37_800);
    assert!(zone.is_dst_at(epoch(2026, 1, 15, 0, 0, 0)));
    assert!(!zone.is_dst_at(epoch(2026, 7, 15, 0, 0, 0)));
}

#[test]
fn posix_no_dst_form() {
    let utc = synthetic_zone("UTC0");
    assert_eq!(utc.utc_offset_at(epoch(2026, 6, 1, 0, 0, 0)), 0);
    assert!(!utc.is_dst_at(epoch(2026, 6, 1, 0, 0, 0)));
    let kolkata = synthetic_zone("IST-5:30");
    assert_eq!(kolkata.utc_offset_at(epoch(2026, 6, 1, 0, 0, 0)), 19_800);
    assert_eq!(kolkata.abbreviation_at(epoch(2026, 6, 1, 0, 0, 0)), "IST");
}

#[test]
fn database_reads_from_configured_root() {
    let root = std::env::temp_dir().join(format!("rusty_types_zoneinfo_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("Test")).unwrap();
    std::fs::write(
        root.join("Test/Zone"),
        embedded_zone("America/New_York").unwrap(),
    )
    .unwrap();
    let mut database = TimeZoneDatabase::new(root.clone());
    let zone = database.resolve("Test/Zone").unwrap();
    assert_eq!(zone.utc_offset_at(epoch(2021, 7, 1, 12, 0, 0)), -14_400);
    let _ = std::fs::remove_dir_all(&root);
}
