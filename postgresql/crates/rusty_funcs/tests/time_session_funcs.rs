//! Integration tests for clock, session-information, identifier, encoding and
//! hashing functions.

use rusty_funcs::{FuncError, Registry, Volatility};
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BYTEA, OID_FLOAT8, OID_INET, OID_INT4, OID_INT8, OID_TEXT, OID_TEXT_ARRAY,
    OID_TIMESTAMPTZ, OID_TSQUERY, OID_UUID, OID_XID8,
};
use rusty_types::tsquery::TsQuery;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry.call(name, args).unwrap_err()
}

/// Decodes a hexadecimal string into bytes.
fn unhex(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0);
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
        .collect()
}

/// Returns the current instant in microseconds since the PostgreSQL epoch.
fn current_postgres_micros() -> i64 {
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    let unix_micros =
        i64::try_from(duration.as_secs()).unwrap() * 1_000_000 + i64::from(duration.subsec_micros());
    unix_micros - 946_684_800 * 1_000_000
}

/// Extracts the microseconds of a `timestamp` literal.
fn timestamp_micros(value: &str) -> i64 {
    value.parse::<rusty_types::datetime::Timestamp>().unwrap().micros()
}

#[test]
fn clock_functions_return_timestamptz_near_now() {
    let registry = Registry::bootstrap();
    for name in [
        "now",
        "transaction_timestamp",
        "statement_timestamp",
        "clock_timestamp",
    ] {
        let def = registry.lookup(name, &[]).unwrap();
        assert_eq!(def.ret, OID_TIMESTAMPTZ, "{name}");
        let value = call(&registry, name, &[]);
        let Datum::TimestampTz(timestamp) = value else {
            panic!("{name} did not return timestamptz: {value:?}");
        };
        let difference = (timestamp.micros() - current_postgres_micros()).abs();
        assert!(
            difference < 10_000_000,
            "{name} is {difference} microseconds away from the current time"
        );
    }
    assert_eq!(
        registry.lookup("now", &[]).unwrap().volatility,
        Volatility::Stable
    );
    assert_eq!(
        registry.lookup("transaction_timestamp", &[]).unwrap().volatility,
        Volatility::Stable
    );
    assert_eq!(
        registry.lookup("statement_timestamp", &[]).unwrap().volatility,
        Volatility::Stable
    );
    assert_eq!(
        registry.lookup("clock_timestamp", &[]).unwrap().volatility,
        Volatility::Volatile
    );
}

#[test]
fn timeofday_uses_postgresql_text_format() {
    let registry = Registry::bootstrap();
    let def = registry.lookup("timeofday", &[]).unwrap();
    assert_eq!(def.ret, OID_TEXT);
    assert_eq!(def.volatility, Volatility::Volatile);
    let value = call(&registry, "timeofday", &[]);
    let Datum::Text(timestamp) = value else {
        panic!("timeofday did not return text: {value:?}");
    };
    let parts: Vec<&str> = timestamp.split_whitespace().collect();
    assert_eq!(parts.len(), 6, "{timestamp}");
    assert!(
        ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"].contains(&parts[0]),
        "{timestamp}"
    );
    assert!(
        [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"
        ]
        .contains(&parts[1]),
        "{timestamp}"
    );
    assert_eq!(parts[2].len(), 2, "{timestamp}");
    let time_parts: Vec<&str> = parts[3].split(':').collect();
    assert_eq!(time_parts.len(), 3, "{timestamp}");
    assert_eq!(time_parts[2].split('.').count(), 2, "{timestamp}");
    assert_eq!(time_parts[2].split('.').nth(1).unwrap().len(), 6);
    assert_eq!(parts[4].len(), 4, "{timestamp}");
    assert_eq!(parts[5], "UTC");
}

#[test]
fn make_timestamptz_interprets_fields_in_utc_or_named_zone() {
    let registry = Registry::bootstrap();
    let def = registry.lookup(
        "make_timestamptz",
        &[
            OID_INT4, OID_INT4, OID_INT4, OID_INT4, OID_INT4, rusty_types::oid::OID_FLOAT8,
        ],
    );
    assert!(def.is_ok());
    assert_eq!(def.unwrap().ret, OID_TIMESTAMPTZ);

    let value = call(
        &registry,
        "make_timestamptz",
        &[
            Datum::Int4(2013),
            Datum::Int4(7),
            Datum::Int4(15),
            Datum::Int4(8),
            Datum::Int4(15),
            Datum::Float8(23.5),
        ],
    );
    let Datum::TimestampTz(utc) = value else {
        panic!("expected timestamptz");
    };
    assert_eq!(utc.micros(), timestamp_micros("2013-07-15 08:15:23.5"));

    let value = call(
        &registry,
        "make_timestamptz",
        &[
            Datum::Int4(2024),
            Datum::Int4(7),
            Datum::Int4(15),
            Datum::Int4(8),
            Datum::Int4(15),
            Datum::Float8(23.5),
            text("America/New_York"),
        ],
    );
    let Datum::TimestampTz(new_york) = value else {
        panic!("expected timestamptz");
    };
    assert_eq!(new_york.micros(), timestamp_micros("2024-07-15 12:15:23.5"));

    let error = call_err(
        &registry,
        "make_timestamptz",
        &[
            Datum::Int4(2013),
            Datum::Int4(13),
            Datum::Int4(15),
            Datum::Int4(8),
            Datum::Int4(15),
            Datum::Float8(23.5),
        ],
    );
    assert_eq!(error.sqlstate(), "22008");
    assert_eq!(
        error.to_string(),
        "date field value out of range: 2013-13-15"
    );
}

#[test]
fn session_information_helpers() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "get_current_ts_config", &[]),
        text("english")
    );
    assert_eq!(
        registry.lookup("get_current_ts_config", &[]).unwrap().ret,
        OID_TEXT
    );
    assert_eq!(
        call(&registry, "pg_listening_channels", &[]),
        Datum::Array(Vec::new())
    );
    assert_eq!(
        registry.lookup("pg_listening_channels", &[]).unwrap().ret,
        OID_TEXT_ARRAY
    );
    assert_eq!(
        call(&registry, "pg_notification_queue_usage", &[]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        registry
            .lookup("pg_notification_queue_usage", &[])
            .unwrap()
            .ret,
        OID_FLOAT8
    );
    assert_eq!(call(&registry, "inet_client_addr", &[]), Datum::Null);
    assert_eq!(
        registry.lookup("inet_client_addr", &[]).unwrap().ret,
        OID_INET
    );
    assert_eq!(
        call(&registry, "pg_current_xact_id_if_assigned", &[]),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_current_xact_id_if_assigned", &[])
            .unwrap()
            .ret,
        OID_XID8
    );
    assert_eq!(call(&registry, "txid_current", &[]), Datum::Null);
    assert_eq!(
        registry.lookup("txid_current", &[]).unwrap().ret,
        OID_INT8
    );
}

#[test]
fn uuid_generate_v4_returns_a_v4_uuid() {
    let registry = Registry::bootstrap();
    let def = registry.lookup("uuid_generate_v4", &[]).unwrap();
    assert_eq!(def.ret, OID_UUID);
    assert_eq!(def.volatility, Volatility::Volatile);
    let value = call(&registry, "uuid_generate_v4", &[]);
    let Datum::Uuid(uuid) = value else {
        panic!("uuid_generate_v4 did not return uuid: {value:?}");
    };
    assert_eq!(uuid.version(), 4);
    assert_eq!(uuid.to_string().len(), 36);
}

#[test]
fn websearch_to_tsquery_matches_plain_text_conversion() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry.lookup("websearch_to_tsquery", &[OID_TEXT]).unwrap().ret,
        OID_TSQUERY
    );
    assert_eq!(
        registry
            .lookup("websearch_to_tsquery", &[OID_TEXT, OID_TEXT])
            .unwrap()
            .ret,
        OID_TSQUERY
    );
    let one_arg = call(&registry, "websearch_to_tsquery", &[text("fat cat")]);
    assert_eq!(
        one_arg,
        Datum::TsQuery(TsQuery::parse("'fat' & 'cat'").unwrap())
    );
    let two_args = call(
        &registry,
        "websearch_to_tsquery",
        &[text("english"), text("fat cat")],
    );
    assert_eq!(two_args, one_arg);
}

#[test]
fn parse_ident_splits_and_follows_strict_mode() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry.lookup("parse_ident", &[OID_TEXT]).unwrap().ret,
        OID_TEXT_ARRAY
    );
    assert_eq!(
        registry
            .lookup("parse_ident", &[OID_TEXT, rusty_types::oid::OID_BOOL])
            .unwrap()
            .ret,
        OID_TEXT_ARRAY
    );
    assert_eq!(
        call(&registry, "parse_ident", &[text("\"SomeSchema\".someTable")]),
        Datum::Array(vec![text("SomeSchema"), text("sometable")])
    );
    assert_eq!(
        call(&registry, "parse_ident", &[text("foo . bar")]),
        Datum::Array(vec![text("foo"), text("bar")])
    );
    assert_eq!(
        call(&registry, "parse_ident", &[text("\"a\"\"b\".c")]),
        Datum::Array(vec![text("a\"b"), text("c")])
    );
    assert_eq!(
        call(
            &registry,
            "parse_ident",
            &[text("foo bar"), Datum::Bool(false)]
        ),
        Datum::Array(vec![text("foo")])
    );
    for invalid in ["foo bar", "\"unterminated", "\"\"", "foo..bar", "1foo", ""] {
        let error = call_err(&registry, "parse_ident", &[text(invalid)]);
        assert!(
            matches!(error, FuncError::InvalidArgument(_)),
            "{invalid}: {error}"
        );
        assert_eq!(
            error.to_string(),
            format!("string is not a valid identifier: \"{invalid}\"")
        );
    }
}

#[test]
fn unistr_decodes_unicode_escapes() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "unistr", &[text("d\\0061t\\+000061")]),
        text("data")
    );
    assert_eq!(
        call(&registry, "unistr", &[text("d\\u0061t\\U00000061")]),
        text("data")
    );
    assert_eq!(call(&registry, "unistr", &[text("a\\\\b")]), text("a\\b"));
    assert_eq!(
        call(&registry, "unistr", &[text("\\uD83D\\uDE00")]),
        text("😀")
    );
    assert_eq!(call(&registry, "unistr", &[text("plain")]), text("plain"));

    let error = call_err(&registry, "unistr", &[text("\\00")]);
    assert_eq!(error.to_string(), "invalid Unicode escape");
    let error = call_err(&registry, "unistr", &[text("\\0000")]);
    assert_eq!(error.to_string(), "invalid Unicode code point: 0000");
    let error = call_err(&registry, "unistr", &[text("\\uD800")]);
    assert_eq!(error.to_string(), "invalid Unicode surrogate pair");
}

#[test]
fn character_length_counts_characters() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "character_length", &[text("josé")]),
        Datum::Int4(4)
    );
    assert_eq!(
        registry.lookup("character_length", &[OID_TEXT]).unwrap().ret,
        OID_INT4
    );
    assert_eq!(
        call(&registry, "character_length", &[text("日😀")]),
        Datum::Int4(2)
    );
}

#[test]
fn to_ascii_drops_accents_and_validates_encoding() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "to_ascii", &[text("Karél")]), text("Karel"));
    assert_eq!(
        call(&registry, "to_ascii", &[text("Hôtel Crème Brûlée")]),
        text("Hotel Creme Brulee")
    );
    assert_eq!(
        call(&registry, "to_ascii", &[text("Karél"), text("LATIN1")]),
        text("Karel")
    );
    assert_eq!(
        call(&registry, "to_ascii", &[text("Karél"), text("UTF8")]),
        text("Karel")
    );
    assert_eq!(
        call(&registry, "to_ascii", &[text("Karél"), Datum::Int4(8)]),
        text("Karel")
    );
    assert_eq!(
        registry
            .lookup("to_ascii", &[OID_TEXT, OID_INT4])
            .unwrap()
            .ret,
        OID_TEXT
    );
    assert!(matches!(
        call_err(&registry, "to_ascii", &[text("abc"), text("NO_SUCH_ENCODING")]),
        FuncError::InvalidArgument(_)
    ));
    assert!(matches!(
        call_err(&registry, "to_ascii", &[text("abc"), Datum::Int4(999)]),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn to_hex_uses_twos_complement() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_hex", &[Datum::Int4(255)]),
        text("ff")
    );
    assert_eq!(
        call(&registry, "to_hex", &[Datum::Int4(-1)]),
        text("ffffffff")
    );
    assert_eq!(
        call(&registry, "to_hex", &[Datum::Int4(2_147_483_647)]),
        text("7fffffff")
    );
    assert_eq!(
        call(&registry, "to_hex", &[Datum::Int4(-1234)]),
        text("fffffb2e")
    );
    assert_eq!(
        call(&registry, "to_hex", &[Datum::Int8(-1)]),
        text("ffffffffffffffff")
    );
    assert_eq!(
        call(&registry, "to_hex", &[Datum::Int8(-1234)]),
        text("fffffffffffffb2e")
    );
    assert_eq!(
        registry.lookup("to_hex", &[OID_INT4]).unwrap().ret,
        OID_TEXT
    );
    assert_eq!(
        registry.lookup("to_hex", &[OID_INT8]).unwrap().ret,
        OID_TEXT
    );
}

#[test]
fn sha2_digests_match_known_vectors() {
    let registry = Registry::bootstrap();
    let vectors: [(&str, &str); 4] = [
        (
            "sha224",
            "23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7",
        ),
        (
            "sha256",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            "sha384",
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7",
        ),
        (
            "sha512",
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
        ),
    ];
    for (name, expected) in vectors {
        assert_eq!(
            registry.lookup(name, &[OID_BYTEA]).unwrap().ret,
            OID_BYTEA,
            "{name}"
        );
        assert_eq!(
            call(&registry, name, &[Datum::Bytea(b"abc".to_vec())]),
            Datum::Bytea(unhex(expected)),
            "{name}"
        );
    }

    let empty_vectors: [(&str, &str); 4] = [
        (
            "sha224",
            "d14a028c2a3a2bc9476102bb288234c415a2b01f828ea62ac5b3e42f",
        ),
        (
            "sha256",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            "sha384",
            "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b",
        ),
        (
            "sha512",
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e",
        ),
    ];
    for (name, expected) in empty_vectors {
        assert_eq!(
            call(&registry, name, &[Datum::Bytea(Vec::new())]),
            Datum::Bytea(unhex(expected)),
            "{name}"
        );
    }

    let long_input: Vec<u8> = (0..=255).collect();
    let long_vectors: [(&str, &str); 4] = [
        (
            "sha224",
            "88702e63237824c4eb0d0fcfe41469a462493e8beb2a75bbe5981734",
        ),
        (
            "sha256",
            "40aff2e9d2d8922e47afd4648e6967497158785fbd1da870e7110266bf944880",
        ),
        (
            "sha384",
            "ffdaebff65ed05cf400f0221c4ccfb4b2104fb6a51f87e40be6c4309386bfdec2892e9179b34632331a59592737db5c5",
        ),
        (
            "sha512",
            "1e7b80bc8edc552c8feeb2780e111477e5bc70465fac1a77b29b35980c3f0ce4a036a6c9462036824bd56801e62af7e9feba5c22ed8a5af877bf7de117dcac6d",
        ),
    ];
    for (name, expected) in long_vectors {
        assert_eq!(
            call(&registry, name, &[Datum::Bytea(long_input.clone())]),
            Datum::Bytea(unhex(expected)),
            "{name}"
        );
    }
}

#[test]
fn pg_encoding_name_conversions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_encoding_to_char", &[Datum::Int4(0)]),
        text("SQL_ASCII")
    );
    assert_eq!(
        call(&registry, "pg_encoding_to_char", &[Datum::Int4(6)]),
        text("UTF8")
    );
    assert_eq!(
        call(&registry, "pg_encoding_to_char", &[Datum::Int4(8)]),
        text("LATIN1")
    );
    assert_eq!(
        call(&registry, "pg_encoding_to_char", &[Datum::Int4(24)]),
        text("WIN1252")
    );
    assert_eq!(
        call(&registry, "pg_encoding_to_char", &[Datum::Int4(41)]),
        text("SHIFT_JIS_2004")
    );
    assert_eq!(
        call(&registry, "pg_encoding_to_char", &[Datum::Int4(999)]),
        text("")
    );
    assert_eq!(
        registry
            .lookup("pg_encoding_to_char", &[OID_INT4])
            .unwrap()
            .ret,
        OID_TEXT
    );

    for (name, expected) in [
        ("UTF8", 6),
        ("utf-8", 6),
        ("unicode", 6),
        ("SQL_ASCII", 0),
        ("LATIN1", 8),
        ("win1252", 24),
        ("Shift_JIS", 35),
    ] {
        assert_eq!(
            call(&registry, "pg_char_to_encoding", &[text(name)]),
            Datum::Int4(expected),
            "{name}"
        );
    }
    assert_eq!(
        call(&registry, "pg_char_to_encoding", &[text("no-such-encoding")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "pg_char_to_encoding", &[text("!!!")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        registry
            .lookup("pg_char_to_encoding", &[OID_TEXT])
            .unwrap()
            .ret,
        OID_INT4
    );
}

#[test]
fn date_trunc_interval_truncates_days_and_time() {
    let registry = Registry::bootstrap();
    // 2 years 3 months 10 days 05:06:07
    let interval = Datum::Interval(rusty_types::datetime::Interval::new(
        27, // 2 years 3 months
        10,
        ((5 * 3600 + 6 * 60 + 7) as i64) * 1_000_000,
    ));

    let month = call(&registry, "date_trunc", &[text("month"), interval.clone()]);
    assert_eq!(
        month,
        Datum::Interval(rusty_types::datetime::Interval::new(27, 0, 0))
    );

    let quarter = call(&registry, "date_trunc", &[text("quarter"), interval.clone()]);
    assert_eq!(
        quarter,
        Datum::Interval(rusty_types::datetime::Interval::new(27, 0, 0))
    );

    let year = call(&registry, "date_trunc", &[text("year"), interval.clone()]);
    assert_eq!(
        year,
        Datum::Interval(rusty_types::datetime::Interval::new(24, 0, 0))
    );

    let day = call(&registry, "date_trunc", &[text("day"), interval.clone()]);
    assert_eq!(
        day,
        Datum::Interval(rusty_types::datetime::Interval::new(27, 10, 0))
    );

    let hour = call(&registry, "date_trunc", &[text("hour"), interval]);
    assert_eq!(
        hour,
        Datum::Interval(rusty_types::datetime::Interval::new(
            27,
            10,
            5 * 3600 * 1_000_000
        ))
    );

    // Week truncates days to a 7-day boundary (toward zero) and zeros sub-day time.
    let week = call(
        &registry,
        "date_trunc",
        &[
            text("week"),
            Datum::Interval(rusty_types::datetime::Interval::new(0, 15, 123)),
        ],
    );
    assert_eq!(
        week,
        Datum::Interval(rusty_types::datetime::Interval::new(0, 14, 0))
    );

    let week_neg = call(
        &registry,
        "date_trunc",
        &[
            text("week"),
            Datum::Interval(rusty_types::datetime::Interval::new(0, -15, -123)),
        ],
    );
    assert_eq!(
        week_neg,
        Datum::Interval(rusty_types::datetime::Interval::new(0, -14, 0))
    );
}

#[test]
fn make_time_and_timestamp_round_fractional_seconds() {
    let registry = Registry::bootstrap();

    let time = call(
        &registry,
        "make_time",
        &[Datum::Int4(8), Datum::Int4(15), Datum::Float8(59.9999995)],
    );
    assert_eq!(
        time,
        Datum::Time(rusty_types::datetime::Time::from_hms_micro(8, 16, 0, 0).unwrap())
    );

    let timestamp = call(
        &registry,
        "make_timestamp",
        &[
            Datum::Int4(2013),
            Datum::Int4(7),
            Datum::Int4(15),
            Datum::Int4(8),
            Datum::Int4(15),
            Datum::Float8(59.9999995),
        ],
    );
    assert_eq!(
        timestamp,
        Datum::Timestamp(
            "2013-07-15 08:16:00"
                .parse::<rusty_types::datetime::Timestamp>()
                .unwrap()
        )
    );

    let rolled = call(
        &registry,
        "make_timestamp",
        &[
            Datum::Int4(2013),
            Datum::Int4(7),
            Datum::Int4(15),
            Datum::Int4(23),
            Datum::Int4(59),
            Datum::Float8(59.9999995),
        ],
    );
    assert_eq!(
        rolled,
        Datum::Timestamp(
            "2013-07-16 00:00:00"
                .parse::<rusty_types::datetime::Timestamp>()
                .unwrap()
        )
    );
}

#[test]
fn invalid_timezone_reports_pg_message() {
    let registry = Registry::bootstrap();
    let err = call_err(
        &registry,
        "make_timestamptz",
        &[
            Datum::Int4(2024),
            Datum::Int4(1),
            Datum::Int4(1),
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Float8(0.0),
            text("NoSuchZone"),
        ],
    );
    assert_eq!(
        err,
        FuncError::InvalidArgument("time zone \"NoSuchZone\" not recognized".into())
    );
}
