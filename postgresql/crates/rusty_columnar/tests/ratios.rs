//! End-to-end checks through the public API, including compression ratios.

use rusty_columnar::{Codec, decode, encode_best, fsst, lz4};

fn pseudo_random(len: usize, seed: u64) -> Vec<u64> {
    let mut state = seed;
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state
        })
        .collect()
}

#[test]
fn value_corpora_ratios() {
    let corpora: Vec<(&str, Vec<u64>)> = vec![
        ("empty", vec![]),
        ("single", vec![123_456_789]),
        ("constant", vec![42; 4096]),
        ("sequential", (0..4096).collect()),
        ("arithmetic", (0..4096).map(|value| value * 7 + 3).collect()),
        (
            "low_cardinality",
            (0..4096).map(|value| value % 8).collect(),
        ),
        ("random", pseudo_random(4096, 12345)),
        (
            "alternating_worst_case",
            (0..4096)
                .map(|value| if value % 2 == 0 { 0 } else { u64::MAX })
                .collect(),
        ),
    ];
    for (name, values) in corpora {
        let raw = values.len() * 8;
        let encoded = encode_best(&values).expect("encode");
        assert_eq!(decode(&encoded).expect("decode"), values);
        let codec = Codec::from_tag(encoded[0]).expect("tag");
        let factor = if encoded.is_empty() {
            1.0
        } else {
            raw as f64 / encoded.len() as f64
        };
        eprintln!(
            "encode_best {name:20} raw={raw:6} encoded={:6} factor={factor:6.2}x codec={codec:?}",
            encoded.len()
        );
        assert!(encoded.len() <= raw.saturating_mul(2).max(1));
    }
}

#[test]
fn byte_corpora_ratios() {
    let text: Vec<u8> = (0..256)
        .flat_map(|_| b"the quick brown fox jumps over the lazy dog. ".to_vec())
        .collect();
    let repetitive = vec![7u8; 65_536];
    let mut state = 0x1234_5678_9abc_def0u64;
    let random: Vec<u8> = (0..65_536)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u8
        })
        .collect();
    for (name, data) in [
        ("text", text.as_slice()),
        ("repetitive", repetitive.as_slice()),
        ("random", random.as_slice()),
    ] {
        let compressed = lz4::compress(data).expect("compress");
        assert_eq!(lz4::decompress(&compressed).expect("decompress"), data);
        eprintln!(
            "lz4 {name:12} raw={:6} encoded={:6} factor={:6.2}x",
            data.len(),
            compressed.len(),
            data.len() as f64 / compressed.len() as f64
        );
        assert!(!compressed.is_empty());
    }

    let lines: Vec<Vec<u8>> = (0..512)
        .map(|index| {
            format!(
                "the quick brown fox jumps over the lazy dog; row {index}; \
                 the quick brown fox jumps again"
            )
            .into_bytes()
        })
        .collect();
    let raw: usize = lines.iter().map(Vec::len).sum();
    let encoded = fsst::encode(&lines).expect("encode");
    let decoded = fsst::decode(&encoded).expect("decode");
    assert_eq!(decoded, lines);
    eprintln!(
        "fsst text        raw={raw:6} encoded={:6} factor={:6.2}x",
        encoded.len(),
        raw as f64 / encoded.len() as f64
    );
    assert!(encoded.len() < raw);
}
