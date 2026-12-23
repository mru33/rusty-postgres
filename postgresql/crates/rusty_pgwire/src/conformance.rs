//! Golden frame captures and robustness checks for the complete codec.

use rusty_types::oid::{
    OID_BOOL, OID_BOOL_ARRAY, OID_BYTEA, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4,
    OID_INT4_ARRAY, OID_INT8, OID_INTERVAL, OID_INVALID, OID_NUMERIC, OID_TEXT, OID_TIME,
    OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_UUID, OID_UUID_ARRAY,
};

use crate::{
    CopyFormat, CopyReader, ErrorFields, FieldDescription, FormatCode, FunctionCall,
    FunctionCallResponse, TransactionStatus, authentication_cleartext_password,
    authentication_md5_password, authentication_ok, authentication_sasl, command_complete,
    copy_both_response, copy_data, copy_done, copy_in_response, copy_out_response, data_row,
    decode_array_binary, decode_parameter, encode_startup, error_response, function_call_response,
    notice_response, parameter_status, read_frontend_message_with_max, read_startup_with_max,
    ready_for_query, row_description,
};

#[test]
fn startup_frame() {
    let expected: &[u8] = &[
        0, 0, 0, 20, 0, 3, 0, 0, b'u', b's', b'e', b'r', 0, b'a', b'l', b'i', b'c', b'e', 0, 0,
    ];
    assert_eq!(encode_startup(&[("user", "alice")]), expected);
}

#[test]
fn authentication_frames() {
    assert_eq!(
        authentication_ok(),
        &b"R\x00\x00\x00\x08\x00\x00\x00\x00"[..]
    );
    assert_eq!(
        authentication_cleartext_password(),
        &b"R\x00\x00\x00\x08\x00\x00\x00\x03"[..]
    );
    assert_eq!(
        authentication_md5_password([0xde, 0xad, 0xbe, 0xef]),
        &b"R\x00\x00\x00\x0c\x00\x00\x00\x05\xde\xad\xbe\xef"[..]
    );
    assert_eq!(
        authentication_sasl(&["SCRAM-SHA-256"]),
        &b"R\x00\x00\x00\x17\x00\x00\x00\x0aSCRAM-SHA-256\x00\x00"[..]
    );
}

#[test]
fn parameter_status_frame() {
    assert_eq!(
        parameter_status("server_version", "16.0"),
        &b"S\x00\x00\x00\x18server_version\x0016.0\x00"[..]
    );
}

#[test]
fn row_description_frames_in_both_formats() {
    let text_field = FieldDescription::new("n").with_type_oid(25);
    let expected_text: &[u8] = &[
        b'T', 0, 0, 0, 0x1a, 0, 1, b'n', 0, // header, count, name
        0, 0, 0, 0, // table OID
        0, 0, // column attribute
        0, 0, 0, 0x19, // type OID 25 (text)
        0xff, 0xff, // type size -1
        0xff, 0xff, 0xff, 0xff, // type modifier -1
        0, 0, // text format
    ];
    assert_eq!(row_description(&[text_field]), expected_text);

    let binary_field = FieldDescription::binary("n").with_type_oid(25);
    let expected_binary: &[u8] = &[
        b'T', 0, 0, 0, 0x1a, 0, 1, b'n', 0, // header, count, name
        0, 0, 0, 0, // table OID
        0, 0, // column attribute
        0, 0, 0, 0x19, // type OID 25 (text)
        0xff, 0xff, // type size -1
        0xff, 0xff, 0xff, 0xff, // type modifier -1
        0, 1, // binary format
    ];
    assert_eq!(row_description(&[binary_field]), expected_binary);
}

#[test]
fn data_row_frames_in_both_formats() {
    let expected_text: &[u8] = &[
        b'D', 0, 0, 0, 0x13, 0, 2, 0, 0, 0, 2, b'4', b'2', 0, 0, 0, 3, b'a', b'b', b'c',
    ];
    assert_eq!(data_row(&[Some(b"42"), Some(b"abc")]), expected_text);

    let expected_binary: &[u8] = &[
        b'D', 0, 0, 0, 0x12, 0, 2, 0, 0, 0, 4, 0, 0, 0, 0x2a, 0xff, 0xff, 0xff, 0xff,
    ];
    assert_eq!(data_row(&[Some(&[0, 0, 0, 0x2a]), None]), expected_binary);
}

#[test]
fn command_complete_frame() {
    assert_eq!(
        command_complete("SELECT 1"),
        &b"C\x00\x00\x00\x0dSELECT 1\x00"[..]
    );
}

#[test]
fn error_and_notice_frames() {
    let fields = ErrorFields::new("ERROR", "42601", "syntax error");
    let expected: &[u8] = b"E\x00\x00\x00\x21SERROR\x00C42601\x00Msyntax error\x00\x00";
    assert_eq!(error_response(&fields), expected);

    let expected_notice: &[u8] = b"N\x00\x00\x00\x21SERROR\x00C42601\x00Msyntax error\x00\x00";
    assert_eq!(notice_response(&fields), expected_notice);
}

#[test]
fn copy_frames() {
    assert_eq!(
        copy_in_response(CopyFormat::Text, &[0]),
        &b"G\x00\x00\x00\x09\x00\x00\x01\x00\x00"[..]
    );
    assert_eq!(
        copy_out_response(CopyFormat::Binary, &[1]),
        &b"H\x00\x00\x00\x09\x01\x00\x01\x00\x01"[..]
    );
    assert_eq!(
        copy_both_response(CopyFormat::Text, &[]),
        &b"W\x00\x00\x00\x07\x00\x00\x00"[..]
    );
    assert_eq!(copy_data(b"abc"), &b"d\x00\x00\x00\x07abc"[..]);
    assert_eq!(copy_done(), &b"c\x00\x00\x00\x04"[..]);
}

#[test]
fn ready_for_query_frame() {
    assert_eq!(
        ready_for_query(TransactionStatus::Idle),
        &b"Z\x00\x00\x00\x05I"[..]
    );
    assert_eq!(
        ready_for_query(TransactionStatus::InTransaction),
        &b"Z\x00\x00\x00\x05T"[..]
    );
    assert_eq!(
        ready_for_query(TransactionStatus::FailedTransaction),
        &b"Z\x00\x00\x00\x05E"[..]
    );
}

#[test]
fn function_call_response_frame() {
    assert_eq!(
        function_call_response(Some(b"ok")),
        &b"V\x00\x00\x00\x0a\x00\x00\x00\x02ok"[..]
    );
    assert_eq!(
        function_call_response(None),
        &b"V\x00\x00\x00\x08\xff\xff\xff\xff"[..]
    );
}

/// Deterministic xorshift generator for reproducible fuzzing.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn byte(&mut self) -> u8 {
        self.next_u64() as u8
    }
}

#[test]
fn arbitrary_bytes_never_panic() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let oids = [
        OID_BOOL,
        OID_INT2,
        OID_INT4,
        OID_INT8,
        OID_FLOAT4,
        OID_FLOAT8,
        OID_TEXT,
        OID_BYTEA,
        OID_NUMERIC,
        OID_DATE,
        OID_TIME,
        OID_TIMESTAMP,
        OID_TIMESTAMPTZ,
        OID_INTERVAL,
        OID_UUID,
        OID_BOOL_ARRAY,
        OID_INT4_ARRAY,
        OID_UUID_ARRAY,
        OID_INVALID,
    ];
    for _ in 0..3_000 {
        let len = (rng.next_u64() % 80) as usize;
        let mut bytes = Vec::with_capacity(len);
        for _ in 0..len {
            bytes.push(rng.byte());
        }

        let mut input = bytes.as_slice();
        let _ = read_startup_with_max(&mut input, 256);
        let mut input = bytes.as_slice();
        let _ = read_frontend_message_with_max(&mut input, 256);
        let _ = FunctionCall::parse(&bytes);
        let _ = FunctionCallResponse::parse(&bytes);
        let _ = decode_array_binary(&bytes);
        for oid in oids {
            for format in [FormatCode::Text, FormatCode::Binary] {
                let _ = decode_parameter(oid, format, &bytes);
            }
        }
        let _ = decode_parameter(OID_INT4_ARRAY, FormatCode::Text, &bytes);
        let mut reader = CopyReader::new(bytes.as_slice(), 256);
        let _ = reader.next_chunk();
    }
}
