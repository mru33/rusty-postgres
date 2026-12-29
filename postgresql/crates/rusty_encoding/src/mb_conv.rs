use crate::encoding::EncodingError;
use crate::mb_tables::RadixTree;

fn pg_mb_radix_conv(rt: &RadixTree, l: usize, b1: u8, b2: u8, b3: u8, b4: u8) -> u32 {
    match l {
        4 => {
            if b1 < rt.b4_1_lower || b1 > rt.b4_1_upper
                || b2 < rt.b4_2_lower || b2 > rt.b4_2_upper
                || b3 < rt.b4_3_lower || b3 > rt.b4_3_upper
                || b4 < rt.b4_4_lower || b4 > rt.b4_4_upper
            {
                return 0;
            }
            let mut idx = rt.b4root as usize;
            idx = rt.table[b1 as usize + idx - rt.b4_1_lower as usize] as usize;
            idx = rt.table[b2 as usize + idx - rt.b4_2_lower as usize] as usize;
            idx = rt.table[b3 as usize + idx - rt.b4_3_lower as usize] as usize;
            rt.table[b4 as usize + idx - rt.b4_4_lower as usize]
        }
        3 => {
            if b2 < rt.b3_1_lower || b2 > rt.b3_1_upper
                || b3 < rt.b3_2_lower || b3 > rt.b3_2_upper
                || b4 < rt.b3_3_lower || b4 > rt.b3_3_upper
            {
                return 0;
            }
            let mut idx = rt.b3root as usize;
            idx = rt.table[b2 as usize + idx - rt.b3_1_lower as usize] as usize;
            idx = rt.table[b3 as usize + idx - rt.b3_2_lower as usize] as usize;
            rt.table[b4 as usize + idx - rt.b3_3_lower as usize]
        }
        2 => {
            if b3 < rt.b2_1_lower || b3 > rt.b2_1_upper || b4 < rt.b2_2_lower || b4 > rt.b2_2_upper {
                return 0;
            }
            let mut idx = rt.b2root as usize;
            idx = rt.table[b3 as usize + idx - rt.b2_1_lower as usize] as usize;
            rt.table[b4 as usize + idx - rt.b2_2_lower as usize]
        }
        1 => {
            if b4 < rt.b1_lower || b4 > rt.b1_upper {
                return 0;
            }
            rt.table[b4 as usize + rt.b1root as usize - rt.b1_lower as usize]
        }
        _ => 0,
    }
}

fn store_coded_char(out: &mut Vec<u8>, code: u32) {
    if code & 0xff00_0000 != 0 { out.push((code >> 24) as u8); }
    if code & 0x00ff_0000 != 0 { out.push((code >> 16) as u8); }
    if code & 0x0000_ff00 != 0 { out.push((code >> 8) as u8); }
    if code & 0x0000_00ff != 0 { out.push(code as u8); }
}

fn utf8_char_len(b: u8) -> Option<usize> {
    match b {
        0x00..=0x7f => Some(1),
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

fn utf8_to_unicode(s: &[u8]) -> Option<(u32, usize)> {
    let l = utf8_char_len(s[0])?;
    if s.len() < l { return None; }
    // validate continuation bytes
    for i in 1..l {
        if s[i] & 0xc0 != 0x80 { return None; }
    }
    let cp = match l {
        1 => s[0] as u32,
        2 => (((s[0] & 0x1f) as u32) << 6) | ((s[1] & 0x3f) as u32),
        3 => (((s[0] & 0x0f) as u32) << 12) | (((s[1] & 0x3f) as u32) << 6) | ((s[2] & 0x3f) as u32),
        4 => (((s[0] & 0x07) as u32) << 18) | (((s[1] & 0x3f) as u32) << 12) | (((s[2] & 0x3f) as u32) << 6) | ((s[3] & 0x3f) as u32),
        _ => return None,
    };
    // reject overlongs/surrogates/out of range minimally
    if l == 2 && cp < 0x80 { return None; }
    if l == 3 && cp < 0x800 { return None; }
    if l == 4 && cp < 0x10000 { return None; }
    if (0xD800..=0xDFFF).contains(&cp) || cp > 0x10FFFF { return None; }
    Some((cp, l))
}

fn unicode_to_utf8_bytes(cp: u32, out: &mut Vec<u8>) {
    if cp <= 0x7f {
        out.push(cp as u8);
    } else if cp <= 0x7ff {
        out.push(0xc0 | ((cp >> 6) as u8));
        out.push(0x80 | ((cp & 0x3f) as u8));
    } else if cp <= 0xffff {
        out.push(0xe0 | ((cp >> 12) as u8));
        out.push(0x80 | (((cp >> 6) & 0x3f) as u8));
        out.push(0x80 | ((cp & 0x3f) as u8));
    } else {
        out.push(0xf0 | ((cp >> 18) as u8));
        out.push(0x80 | (((cp >> 12) & 0x3f) as u8));
        out.push(0x80 | (((cp >> 6) & 0x3f) as u8));
        out.push(0x80 | ((cp & 0x3f) as u8));
    }
}

/// Determine local char length for supported multibyte encodings.
fn local_char_len(enc: super::Encoding, s: &[u8]) -> Option<usize> {
    use super::Encoding::*;
    let b = *s.first()?;
    if b == 0 { return None; }
    if b < 0x80 { return Some(1); }
    Some(match enc {
        EucJp => {
            if b == 0x8e { 2 } // SS2
            else if b == 0x8f { 3 } // SS3
            else { 2 }
        }
        EucCn | EucKr | Gbk | Uhc | Johab => 2,
        EucTw => {
            if b == 0x8e { 4 } else { 2 }
        }
        Big5 => 2,
        ShiftJis => 2,
        ShiftJis2004 => {
            // 2-byte; some 4-byte? Shift_JIS_2004 is 2 bytes in PG tables mostly, but can be complex.
            // Use 2 as default; radix tree will validate.
            2
        }
        EucJis2004 => {
            if b == 0x8e { 2 } else if b == 0x8f { 3 } else { 2 }
        }
        Gb18030 => {
            // 2 or 4 bytes. If second byte is 0x30-0x39 it's 4-byte.
            if s.len() >= 2 {
                let b2 = s[1];
                if (0x30..=0x39).contains(&b2) { 4 } else { 2 }
            } else { 2 }
        }
        _ => 1,
    })
}

pub(crate) fn local_to_utf8(enc: super::Encoding, src: &[u8], map: &RadixTree) -> Result<String, EncodingError> {
    let mut out: Vec<u8> = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() {
        let b = src[i];
        if b == 0 { return Err(EncodingError::InvalidSequence { offset: i }); }
        if b < 0x80 {
            out.push(b);
            i += 1;
            continue;
        }
        let l = local_char_len(enc, &src[i..]).ok_or(EncodingError::InvalidSequence { offset: i })?;
        if i + l > src.len() { return Err(EncodingError::InvalidSequence { offset: i }); }
        let (b1,b2,b3,b4) = match l {
            1 => (0,0,0,src[i]),
            2 => (0,0,src[i],src[i+1]),
            3 => (0,src[i],src[i+1],src[i+2]),
            4 => (src[i],src[i+1],src[i+2],src[i+3]),
            _ => return Err(EncodingError::InvalidSequence { offset: i }),
        };
        let code = pg_mb_radix_conv(map, l, b1,b2,b3,b4);
        if code == 0 {
            return Err(EncodingError::InvalidSequence { offset: i });
        }
        // code is packed UTF8 bytes (as in PostgreSQL radix maps)
        store_coded_char(&mut out, code);
        i += l;
    }
    String::from_utf8(out).map_err(|e| EncodingError::InvalidSequence { offset: e.utf8_error().valid_up_to() })
}

pub(crate) fn utf8_to_local(enc: super::Encoding, src: &str, map: &RadixTree) -> Result<Vec<u8>, EncodingError> {
    let bytes = src.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            out.push(b);
            i += 1;
            continue;
        }
        let (cp, l) = utf8_to_unicode(&bytes[i..]).ok_or(EncodingError::InvalidSequence { offset: i })?;
        // lookup by unicode codepoint bytes
        let (b1,b2,b3,b4) = match l {
            1 => (0,0,0,bytes[i] as u32),
            2 => (0,0,bytes[i] as u32, bytes[i+1] as u32),
            3 => (0,bytes[i] as u32, bytes[i+1] as u32, bytes[i+2] as u32),
            4 => (bytes[i] as u32, bytes[i+1] as u32, bytes[i+2] as u32, bytes[i+3] as u32),
            _ => return Err(EncodingError::InvalidSequence { offset: i }),
        };
        let local = pg_mb_radix_conv(map, l, b1 as u8, b2 as u8, b3 as u8, b4 as u8);
        if local == 0 {
            // no mapping
            let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
            return Err(EncodingError::Unrepresentable { character: ch });
        }
        store_coded_char(&mut out, local);
        i += l;
    }
    // validate produced bytes are valid for the encoding? minimal
    let _ = enc;
    Ok(out)
}
