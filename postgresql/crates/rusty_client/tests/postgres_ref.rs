//! Optional integration test against a stock PostgreSQL server.
//!
//! Run with:
//!
//! ```text
//! RUSTY_REF_DSN=postgres://user:password@127.0.0.1:5432/postgres \
//!     cargo test -p rusty_client --test postgres_ref -- --ignored
//! ```
//!
//! The DSN parser here is deliberately small: it understands
//! `postgres://user:password@host:port/database` and `host:port`. Percent
//! escapes and query parameters are not decoded.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusty_client::{
    BinaryValue, Client, ClientOptions, CopyFormat, CopyOptions, FormatCode, SslMode, Value,
    decode_copy_csv, decode_copy_text, encode_copy_csv, encode_copy_text,
};

fn options_from_dsn(dsn: &str) -> Option<ClientOptions> {
    let dsn = dsn.trim();
    if let Some(rest) = dsn
        .strip_prefix("postgres://")
        .or_else(|| dsn.strip_prefix("postgresql://"))
    {
        let (authority, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let (userinfo, hostport) = authority.rsplit_once('@').unwrap_or(("", authority));
        let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (host, port) = hostport.rsplit_once(':').unwrap_or((hostport, "5432"));
        let database = tail.split('?').next().filter(|value| !value.is_empty());

        let mut options = ClientOptions::new(if user.is_empty() { "postgres" } else { user })
            .with_host(host)
            .with_port(port.parse().ok()?)
            .with_sslmode(SslMode::Disable);
        if !password.is_empty() {
            options = options.with_password(password);
        }
        if let Some(database) = database {
            options = options.with_database(database);
        }
        Some(options)
    } else {
        let (host, port) = dsn.rsplit_once(':').unwrap_or((dsn, "5432"));
        Some(
            ClientOptions::new("postgres")
                .with_host(host)
                .with_port(port.parse().ok()?)
                .with_sslmode(SslMode::Disable),
        )
    }
}

#[test]
fn parses_reference_dsn() {
    let options =
        options_from_dsn("postgres://alice:secret@db.example:6543/app").expect("valid DSN");
    assert_eq!(options.user, "alice");
    assert_eq!(options.host, "db.example");
    assert_eq!(options.port, 6543);
    assert_eq!(options.database.as_deref(), Some("app"));
    assert_eq!(options.password.as_deref(), Some("secret"));

    let options = options_from_dsn("127.0.0.1:5433").expect("valid DSN");
    assert_eq!(options.host, "127.0.0.1");
    assert_eq!(options.port, 5433);
    assert_eq!(options.sslmode, SslMode::Disable);
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn queries_a_stock_postgres_server() {
    let Ok(dsn) = std::env::var("RUSTY_REF_DSN") else {
        return;
    };
    let options = options_from_dsn(&dsn).expect("RUSTY_REF_DSN must be a valid DSN");
    let mut client = Client::connect(options).expect("connect to reference server");

    let results = client
        .simple_query("SELECT 1 AS one, NULL::text AS nothing")
        .expect("query");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 1"));
    assert_eq!(results[0].columns[0].name, "one");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    assert_eq!(results[0].rows[0][1], None);

    let extended = client
        .execute("SELECT $1::int4 + 1", &[Some("41")])
        .expect("extended query");
    assert_eq!(extended.rows[0][0].as_deref(), Some(b"42".as_slice()));

    client.close().expect("close");
}

fn reference_client() -> Client {
    let dsn = std::env::var("RUSTY_REF_DSN").expect("RUSTY_REF_DSN must be set");
    let options = options_from_dsn(&dsn).expect("RUSTY_REF_DSN must be a valid DSN");
    Client::connect(options).expect("connect to reference server")
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn bytea_text_input_and_output_match_stock_postgres() {
    let mut client = reference_client();
    for output in ["hex", "escape"] {
        client
            .simple_query(&format!("SET bytea_output = '{output}'"))
            .unwrap();
        for input in [
            "",
            "\\x",
            "\\x \t\n\r",
            "\\x00 ff\t41",
            r" \000\377\\ ",
            r"\0000\3777",
            "é",
        ] {
            let expected = rusty_types::typeio::decode_bytea_text(input.as_bytes()).unwrap();
            let result = client.execute("SELECT $1::bytea", &[Some(input)]).unwrap();
            assert_eq!(result.get_bytes(0, 0).unwrap(), expected, "{input:?}");
        }
    }

    for input in ["\\x0", "\\x0 0", "\\xGG", r"\q", r"\12", r"\400", "a\0b"] {
        let expected = rusty_types::typeio::decode_bytea_text(input.as_bytes()).unwrap_err();
        let error = client
            .execute("SELECT $1::bytea", &[Some(input)])
            .unwrap_err();
        assert_eq!(error.sqlstate(), Some(expected.sqlstate()), "{input:?}");
    }
    client.close().unwrap();
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn csv_custom_escape_matches_stock_postgres() {
    let mut client = reference_client();
    client
        .simple_query("CREATE TEMP TABLE csv_escape_ref (a text, b text, c text, d text, e text)")
        .unwrap();
    let options = CopyOptions {
        format: CopyFormat::Csv,
        escape: Some('!'),
        ..CopyOptions::default()
    };
    let input = b"\"a!zb\",\"a!\"b\",\"a!!b\",\"a!,b\",\"line!\nnext\"\n";
    client
        .copy_in_with_options("COPY csv_escape_ref FROM STDIN", &options, input)
        .unwrap();
    let result = client
        .simple_query("SELECT a, b, c, d, e FROM csv_escape_ref")
        .unwrap();
    let reference: Vec<Option<String>> = result[0].rows[0]
        .iter()
        .map(|value| {
            value
                .as_ref()
                .map(|bytes| String::from_utf8(bytes.clone()).unwrap())
        })
        .collect();
    assert_eq!(
        reference,
        vec![
            Some("a!zb".to_owned()),
            Some("a\"b".to_owned()),
            Some("a!b".to_owned()),
            Some("a!,b".to_owned()),
            Some("line!\nnext".to_owned()),
        ]
    );
    assert_eq!(decode_copy_csv(input, &options).unwrap(), vec![reference]);
    client.close().unwrap();
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn csv_mixed_quoted_fields_match_stock_postgres() {
    let mut client = reference_client();
    client
        .simple_query(
            "CREATE TEMP TABLE csv_mixed_ref (a text, b text, c text, d text, e text, f text)",
        )
        .unwrap();
    let default_options = CopyOptions {
        format: CopyFormat::Csv,
        null: Some("NULL".to_owned()),
        ..CopyOptions::default()
    };
    let custom_options = CopyOptions {
        format: CopyFormat::Csv,
        delimiter: Some(';'),
        quote: Some('\''),
        escape: Some('!'),
        null: Some("NULL".to_owned()),
        ..CopyOptions::default()
    };
    let cases: [(&CopyOptions, &[u8], &str, &str); 2] = [
        (
            &default_options,
            b"ab\"c,d\"ef,N\"UL\"L,NULL,a\"\"b,ab\"q\"\"r\"z,pre\"line\nbreak\"post\n",
            "abc,def",
            "abq\"rz",
        ),
        (
            &custom_options,
            b"ab'c;d'ef;N'UL'L;NULL;a''b;ab'q!'r'z;pre'line\nbreak'post\n",
            "abc;def",
            "abq'rz",
        ),
    ];
    for (options, input, first, escaped) in cases {
        client.simple_query("TRUNCATE csv_mixed_ref").unwrap();
        client
            .copy_in_with_options("COPY csv_mixed_ref FROM STDIN", options, input)
            .unwrap();
        let result = client
            .simple_query("SELECT a, b, c, d, e, f FROM csv_mixed_ref")
            .unwrap();
        let reference: Vec<Option<String>> = result[0].rows[0]
            .iter()
            .map(|value| {
                value
                    .as_ref()
                    .map(|bytes| String::from_utf8(bytes.clone()).unwrap())
            })
            .collect();
        assert_eq!(
            reference,
            vec![
                Some(first.to_owned()),
                Some("NULL".to_owned()),
                None,
                Some("ab".to_owned()),
                Some(escaped.to_owned()),
                Some("preline\nbreakpost".to_owned()),
            ]
        );
        assert_eq!(decode_copy_csv(input, options).unwrap(), vec![reference]);
    }
    client.close().unwrap();
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn copy_record_terminators_match_stock_postgres() {
    let mut client = reference_client();
    client
        .simple_query("CREATE TEMP TABLE copy_lines_ref (id int, value text)")
        .unwrap();
    let text = CopyOptions::default();
    let csv = CopyOptions {
        format: CopyFormat::Csv,
        ..CopyOptions::default()
    };
    let cases: [(&CopyOptions, &[u8], &str); 7] = [
        (&text, b"1\tfirst\n2\tsecond\n", "first"),
        (&text, b"1\tfirst\r2\tsecond\r", "first"),
        (&text, b"1\tfirst\r\n2\tsecond\r\n", "first"),
        (&text, b"1\tfirst\\\nline\n2\tsecond\n", "first\nline"),
        (&csv, b"1,first\n2,second\n", "first"),
        (&csv, b"1,first\r2,second\r", "first"),
        (
            &csv,
            b"1,\"first\r\nline\"\r\n2,second\r\n",
            "first\r\nline",
        ),
    ];
    for (options, input, first) in cases {
        client.simple_query("TRUNCATE copy_lines_ref").unwrap();
        client
            .copy_in_with_options("COPY copy_lines_ref FROM STDIN", options, input)
            .unwrap();
        let result = client
            .simple_query("SELECT id, value FROM copy_lines_ref ORDER BY id")
            .unwrap();
        let expected = vec![
            vec![Some("1".to_owned()), Some(first.to_owned())],
            vec![Some("2".to_owned()), Some("second".to_owned())],
        ];
        let reference: Vec<Vec<Option<String>>> = result[0]
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|value| {
                        value
                            .as_ref()
                            .map(|bytes| String::from_utf8(bytes.clone()).unwrap())
                    })
                    .collect()
            })
            .collect();
        assert_eq!(reference, expected);
        let decoded = match options.format {
            CopyFormat::Csv => decode_copy_csv(input, options),
            _ => decode_copy_text(input, options),
        }
        .unwrap();
        assert_eq!(decoded, reference, "input: {input:?}");
    }
    for (options, input) in [
        (&text, b"1\tfirst\n2\tsecond\r".as_slice()),
        (&csv, b"1,first\n2,second\r".as_slice()),
    ] {
        client.simple_query("TRUNCATE copy_lines_ref").unwrap();
        let error = client
            .copy_in_with_options("COPY copy_lines_ref FROM STDIN", options, input)
            .unwrap_err();
        assert_eq!(error.sqlstate(), Some("22P04"));
        let decoded = match options.format {
            CopyFormat::Csv => decode_copy_csv(input, options),
            _ => decode_copy_text(input, options),
        };
        assert!(decoded.is_err());
    }
    client.close().unwrap();
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn csv_single_column_end_marker_roundtrips_with_stock_postgres() {
    let mut client = reference_client();
    client
        .simple_query("CREATE TEMP TABLE csv_marker_ref (value text)")
        .unwrap();
    let default_options = CopyOptions {
        format: CopyFormat::Csv,
        ..CopyOptions::default()
    };
    let custom_options = CopyOptions {
        format: CopyFormat::Csv,
        quote: Some('\''),
        escape: Some('\\'),
        ..CopyOptions::default()
    };
    let rows = vec![vec![Some("before")], vec![Some("\\.")], vec![Some("after")]];
    for options in [&default_options, &custom_options] {
        client.simple_query("TRUNCATE csv_marker_ref").unwrap();
        let input = encode_copy_csv(&rows, options);
        client
            .copy_in_with_options("COPY csv_marker_ref FROM STDIN", options, &input)
            .unwrap();
        let result = client
            .simple_query("SELECT value FROM csv_marker_ref ORDER BY value COLLATE \"C\"")
            .unwrap();
        assert_eq!(
            result[0].rows,
            vec![
                vec![Some(b"\\.".to_vec())],
                vec![Some(b"after".to_vec())],
                vec![Some(b"before".to_vec())],
            ]
        );
        let output = client
            .copy_out_with_options("COPY csv_marker_ref TO STDOUT", options)
            .unwrap();
        assert_eq!(output.data, input);
    }
    client.close().unwrap();
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn copy_option_literals_match_stock_postgres_with_both_string_modes() {
    let mut client = reference_client();
    client
        .simple_query("CREATE TEMP TABLE copy_literal_ref (id int, value text)")
        .unwrap();
    let text_options = CopyOptions {
        delimiter: Some('|'),
        null: Some("\\N'!".to_owned()),
        ..CopyOptions::default()
    };
    let csv_options = CopyOptions {
        format: CopyFormat::Csv,
        delimiter: Some(';'),
        quote: Some('\''),
        escape: Some('\\'),
        null: Some("\\N".to_owned()),
        ..CopyOptions::default()
    };
    for mode in ["on", "off"] {
        client
            .simple_query(&format!("SET standard_conforming_strings = {mode}"))
            .unwrap();
        for (options, values) in [
            (
                &text_options,
                vec![
                    vec![Some("1"), None],
                    vec![Some("2"), Some("\\N'!")],
                    vec![Some("3"), Some("a|b")],
                ],
            ),
            (
                &csv_options,
                vec![
                    vec![Some("1"), None],
                    vec![Some("2"), Some("\\N")],
                    vec![Some("3"), Some("a'b\\c")],
                ],
            ),
        ] {
            client.simple_query("TRUNCATE copy_literal_ref").unwrap();
            let input = match options.format {
                CopyFormat::Csv => encode_copy_csv(&values, options),
                _ => encode_copy_text(&values, options),
            };
            client
                .copy_in_with_options("COPY copy_literal_ref FROM STDIN", options, &input)
                .unwrap();
            let result = client
                .simple_query("SELECT id, value FROM copy_literal_ref ORDER BY id")
                .unwrap();
            let expected: Vec<Vec<Option<Vec<u8>>>> = values
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|value| value.map(|s| s.as_bytes().to_vec()))
                        .collect()
                })
                .collect();
            assert_eq!(result[0].rows, expected, "mode={mode}, options={options:?}");
            let output = client
                .copy_out_with_options("COPY copy_literal_ref TO STDOUT", options)
                .unwrap();
            assert_eq!(output.data, input, "mode={mode}, options={options:?}");
        }
    }
    let nul_option = CopyOptions {
        null: Some("bad\0marker".to_owned()),
        ..CopyOptions::default()
    };
    let error = client
        .copy_in_with_options("COPY copy_literal_ref FROM STDIN", &nul_option, b"")
        .unwrap_err();
    assert_eq!(error.sqlstate(), Some("22021"));
    client.simple_query("SELECT 1").unwrap();
    client.close().unwrap();
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn binary_parameters_and_results_work_against_stock_postgres() {
    let mut client = reference_client();
    let result = client
        .execute_typed(
            "SELECT $1::int4 AS n, $2::text AS s, $3::bool AS b, $4::bytea AS d",
            &[
                Value::Binary(BinaryValue::Int4(41)),
                Value::Binary(BinaryValue::Text("héllo".to_owned())),
                Value::Binary(BinaryValue::Bool(true)),
                Value::Binary(BinaryValue::Bytea(vec![0, 1, 254, 255])),
            ],
            &[
                FormatCode::Binary,
                FormatCode::Binary,
                FormatCode::Binary,
                FormatCode::Binary,
            ],
        )
        .expect("binary extended query");
    assert_eq!(result.columns.len(), 4);
    for column in &result.columns {
        assert_eq!(column.format_code().expect("format"), FormatCode::Binary);
    }
    assert_eq!(
        result.typed_rows().expect("decode binary rows"),
        vec![vec![
            Value::Binary(BinaryValue::Int4(41)),
            Value::Binary(BinaryValue::Text("héllo".to_owned())),
            Value::Binary(BinaryValue::Bool(true)),
            Value::Binary(BinaryValue::Bytea(vec![0, 1, 254, 255])),
        ]]
    );

    let error = client.execute_typed(
        "SELECT $1::int4",
        &[Value::Binary(BinaryValue::Int4(1))],
        &[FormatCode::Binary, FormatCode::Binary],
    );
    assert!(error.is_err(), "extra result format code must be rejected");
    let after = client
        .simple_query("SELECT 1")
        .expect("connection remains usable");
    assert_eq!(after[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    client.close().expect("close");
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn typed_binary_parameters_declare_types_to_stock_postgres() {
    let mut client = reference_client();
    let result = client
        .execute_typed(
            "SELECT $1",
            &[Value::Binary(BinaryValue::Int4(42))],
            &[FormatCode::Binary],
        )
        .unwrap();
    assert_eq!(
        result.typed_rows().unwrap(),
        vec![vec![Value::Binary(BinaryValue::Int4(42))]]
    );

    let result = client
        .execute_typed(
            "SELECT $1, $1::int8, $2::bytea, $3::int4, $4",
            &[
                Value::Binary(BinaryValue::Int4(42)),
                Value::Text("\\x00ff".to_owned()),
                Value::Null,
                Value::Binary(BinaryValue::Unknown {
                    type_oid: 25,
                    bytes: b"word".to_vec(),
                }),
            ],
            &[FormatCode::Binary],
        )
        .unwrap();
    assert_eq!(
        result.typed_rows().unwrap(),
        vec![vec![
            Value::Binary(BinaryValue::Int4(42)),
            Value::Binary(BinaryValue::Int8(42)),
            Value::Binary(BinaryValue::Bytea(vec![0, 255])),
            Value::Null,
            Value::Binary(BinaryValue::Text("word".to_owned())),
        ]]
    );
    let result = client
        .execute_typed(
            "SELECT $1::int4, $2::int4, $3::text",
            &[
                Value::Binary(BinaryValue::Unknown {
                    type_oid: 0,
                    bytes: 42i32.to_be_bytes().to_vec(),
                }),
                Value::Text("5".to_owned()),
                Value::Null,
            ],
            &[FormatCode::Binary],
        )
        .unwrap();
    assert_eq!(
        result.typed_rows().unwrap(),
        vec![vec![
            Value::Binary(BinaryValue::Int4(42)),
            Value::Binary(BinaryValue::Int4(5)),
            Value::Null,
        ]]
    );
    client.close().unwrap();
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn large_extended_parameter_counts_match_stock_postgres() {
    let mut client = reference_client();
    for count in [32768, 65535] {
        let name = format!("large_params_{count}");
        let statement = client
            .prepare(&name, &format!("SELECT ${count}"), &vec![23; count])
            .unwrap();
        assert_eq!(statement.parameter_oids, vec![23; count]);

        let mut text_parameters = vec![None; count];
        text_parameters[count - 1] = Some("42");
        let result = client.execute_prepared(&name, &text_parameters).unwrap();
        assert_eq!(result.get_i32(0, 0).unwrap(), 42);

        let mut binary_parameters = vec![Value::Null; count];
        binary_parameters[count - 1] = Value::Binary(BinaryValue::Int4(42));
        let result = client
            .execute_prepared_typed(&name, &binary_parameters, &[FormatCode::Binary])
            .unwrap();
        assert_eq!(result.get_i32(0, 0).unwrap(), 42);
        client.close_prepared(&name).unwrap();
    }

    let count = usize::from(u16::MAX) + 1;
    assert!(
        client
            .prepare("too_many", "SELECT 1", &vec![23; count])
            .is_err()
    );
    assert!(client.execute("SELECT 1", &vec![None; count]).is_err());
    assert!(
        client
            .execute_typed("SELECT 1", &[], &vec![FormatCode::Text; count])
            .is_err()
    );
    assert_eq!(
        client.simple_query("SELECT 42").unwrap()[0]
            .get_i32(0, 0)
            .unwrap(),
        42
    );
    client.close().unwrap();
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn copy_text_csv_and_binary_roundtrip_against_stock_postgres() {
    let mut client = reference_client();
    client
        .simple_query("CREATE TEMP TABLE tools2_copy (n int4, s text)")
        .expect("create temp table");

    client
        .copy_in(
            "COPY tools2_copy FROM STDIN",
            b"1\talpha\n2\t\\N\n3\ttab\\there\n",
        )
        .expect("text COPY in");
    let text = client
        .copy_out("COPY tools2_copy TO STDOUT")
        .expect("text COPY out");
    let text = String::from_utf8(text.data).expect("utf-8 COPY");
    assert!(text.contains("1\talpha\n"), "{text}");
    assert!(text.contains("2\t\\N\n"), "{text}");
    assert!(text.contains("3\ttab\\there\n"), "{text}");

    let options = CopyOptions {
        format: CopyFormat::Csv,
        header: true,
        ..CopyOptions::default()
    };
    client
        .copy_in_with_options(
            "COPY tools2_copy FROM STDIN",
            &options,
            b"n,s\n4,\"four, five\"\n5,\n",
        )
        .expect("CSV COPY in");
    let csv = client
        .copy_out_with_options("COPY tools2_copy TO STDOUT", &options)
        .expect("CSV COPY out");
    let csv = String::from_utf8(csv.data).expect("utf-8 CSV");
    assert!(csv.starts_with("n,s\n"), "{csv}");
    assert!(csv.contains("\"four, five\""), "{csv}");

    client
        .simple_query("TRUNCATE tools2_copy")
        .expect("truncate temp table");
    let rows = vec![
        vec![Some(1i32.to_be_bytes().to_vec()), Some(b"alpha".to_vec())],
        vec![None, None],
        vec![Some((-7i32).to_be_bytes().to_vec()), Some(b"raw".to_vec())],
    ];
    client
        .copy_in_binary("COPY tools2_copy FROM STDIN WITH (FORMAT binary)", &rows)
        .expect("binary COPY in");
    let binary = client
        .copy_out_binary("COPY tools2_copy TO STDOUT WITH (FORMAT binary)")
        .expect("binary COPY out");
    assert_eq!(binary.rows, rows);
    client.close().expect("close");
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn notices_parameters_and_notifications_work_against_stock_postgres() {
    let mut client = reference_client();
    let parameters: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_parameters = Arc::clone(&parameters);
    client.set_parameter_handler(move |name, value| {
        seen_parameters
            .lock()
            .expect("parameter lock")
            .push((name.to_owned(), value.to_owned()));
    });
    let notices = Arc::new(Mutex::new(Vec::new()));
    let seen_notices = Arc::clone(&notices);
    client.set_notice_handler(move |notice| {
        seen_notices
            .lock()
            .expect("notice lock")
            .push(notice.message.clone());
    });

    client
        .simple_query("SET DateStyle TO 'ISO, DMY'")
        .expect("set DateStyle");
    assert!(
        client
            .parameter("DateStyle")
            .is_some_and(|value| value.contains("DMY")),
        "DateStyle was not updated: {:?}",
        client.parameters()
    );
    assert!(
        parameters
            .lock()
            .expect("parameter lock")
            .iter()
            .any(|(name, _)| name == "DateStyle"),
        "parameter handler did not see DateStyle"
    );
    let snapshot = client.parameter_snapshot();
    assert_eq!(
        snapshot.get("DateStyle").map(String::as_str),
        client.parameter("DateStyle")
    );

    client
        .simple_query("DO $$ BEGIN RAISE NOTICE 'hello %', 42; END $$")
        .expect("raise notice");
    assert_eq!(
        *notices.lock().expect("notice lock"),
        vec!["hello 42".to_owned()]
    );
    let queued = client.notices();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].severity, "NOTICE");
    assert_eq!(queued[0].message, "hello 42");

    client.simple_query("LISTEN rusty_tools2").expect("listen");
    let mut sender = reference_client();
    sender
        .simple_query("NOTIFY rusty_tools2, 'payload'")
        .expect("notify");
    sender.close().expect("close sender");
    let received = client
        .poll_notifications(Duration::from_secs(5))
        .expect("poll notifications");
    assert!(
        received
            .iter()
            .any(|notification| notification.channel == "rusty_tools2"
                && notification.payload == "payload"),
        "unexpected notifications: {received:?}"
    );

    client.cancel().expect("cancel request on idle connection");
    let results = client
        .simple_query("SELECT 1")
        .expect("connection remains usable after cancel");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    client.close().expect("close");
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a stock PostgreSQL server"]
fn error_positions_and_ssl_fallback_work_against_stock_postgres() {
    let mut client = reference_client();
    let error = client
        .simple_query("SELECT * FROM missing_tools2_table")
        .expect_err("missing table");
    match error {
        rusty_client::ClientError::Db {
            code,
            position,
            context,
            ..
        } => {
            assert_eq!(code, "42P01");
            assert!(position.is_some(), "missing error position");
            assert!(context.is_none());
        }
        other => panic!("expected Db error, got {other:?}"),
    }
    client.close().expect("close");

    let dsn = std::env::var("RUSTY_REF_DSN").expect("RUSTY_REF_DSN must be set");
    let options = options_from_dsn(&dsn)
        .expect("DSN")
        .with_sslmode(SslMode::Prefer);
    let mut client = Client::connect(options).expect("prefer falls back or negotiates");
    let results = client.simple_query("SELECT 1").expect("query");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    client.close().expect("close");
}
