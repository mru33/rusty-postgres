//! Argon2id password hashing (RFC 9106, version 0x13).
//!
//! The implementation fills all lanes slice by slice, which is the
//! specification's required order; lanes are processed sequentially rather
//! than in parallel threads. The hybrid addressing mode is honoured: the first
//! half of the first pass uses data-independent addresses, everything else
//! uses data-dependent addresses.
//!
//! Encoded hashes use the standard form
//! `$argon2id$v=19$m=<KiB>,t=<passes>,p=<lanes>$<salt>$<tag>` with unpadded
//! base64.

use crate::blake2b::{blake2b_unchecked, blake2b512};
use crate::{CryptoError, base64_decode, base64_encode, ct_eq};

/// Largest memory size accepted, in kibibytes (1 GiB).
const MAX_MEMORY_KIB: u32 = 1 << 20;
/// Largest number of passes accepted.
const MAX_ITERATIONS: u32 = 1 << 20;
/// Largest lane count accepted.
const MAX_PARALLELISM: u32 = 1024;
/// Smallest accepted salt length.
const MIN_SALT_LEN: usize = 8;
/// Largest accepted salt length.
const MAX_SALT_LEN: usize = 64;
/// Smallest accepted tag length.
const MIN_OUTPUT_LEN: usize = 4;
/// Largest accepted tag length.
const MAX_OUTPUT_LEN: usize = 1024;

/// One 1024-byte Argon2 memory block, as 128 little-endian 64-bit words.
type Block = [u64; 128];

/// Argon2id cost parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Argon2Params {
    /// Requested memory in kibibytes (at least `8 * parallelism`).
    pub memory_kib: u32,
    /// Number of passes over the memory.
    pub iterations: u32,
    /// Number of lanes (parallelism).
    pub parallelism: u32,
    /// Tag length in bytes.
    pub output_len: usize,
}

impl Argon2Params {
    /// Check that the parameters are inside the supported ranges.
    pub fn validate(&self) -> Result<(), CryptoError> {
        if self.parallelism == 0 || self.parallelism > MAX_PARALLELISM {
            return Err(invalid("Argon2 parallelism is out of range"));
        }
        if self.memory_kib < 8 * self.parallelism || self.memory_kib > MAX_MEMORY_KIB {
            return Err(invalid("Argon2 memory size is out of range"));
        }
        if self.iterations == 0 || self.iterations > MAX_ITERATIONS {
            return Err(invalid("Argon2 pass count is out of range"));
        }
        if !(MIN_OUTPUT_LEN..=MAX_OUTPUT_LEN).contains(&self.output_len) {
            return Err(invalid("Argon2 tag length is out of range"));
        }
        Ok(())
    }
}

struct Layout {
    lanes: usize,
    lane_length: usize,
    segment_length: usize,
    passes: u32,
    memory_blocks: usize,
}

/// Compute a raw Argon2id tag.
///
/// `secret` and `associated_data` are the optional Argon2 `K` and `X` inputs;
/// pass empty slices when they are not used. Salt must be 8 to 64 bytes.
/// Memory is capped at 1 GiB, tag length at 1024 bytes and lanes at 1024, so
/// hostile parameters cannot force unbounded work.
pub fn argon2id_raw(
    password: &[u8],
    salt: &[u8],
    secret: &[u8],
    associated_data: &[u8],
    params: &Argon2Params,
) -> Result<Vec<u8>, CryptoError> {
    argon2id_raw_mode(
        password,
        salt,
        secret,
        associated_data,
        params,
        params.parallelism > 1,
    )
}

fn argon2id_raw_mode(
    password: &[u8],
    salt: &[u8],
    secret: &[u8],
    associated_data: &[u8],
    params: &Argon2Params,
    parallel: bool,
) -> Result<Vec<u8>, CryptoError> {
    params.validate()?;
    if !(MIN_SALT_LEN..=MAX_SALT_LEN).contains(&salt.len()) {
        return Err(invalid("Argon2 salt must be 8 to 64 bytes"));
    }
    for input in [password, salt, secret, associated_data] {
        if input.len() > u32::MAX as usize {
            return Err(invalid("Argon2 input is too large"));
        }
    }

    let lanes = params.parallelism as usize;
    let memory_blocks = 4 * lanes * (params.memory_kib as usize / (4 * lanes));
    let lane_length = memory_blocks / lanes;
    let layout = Layout {
        lanes,
        lane_length,
        segment_length: lane_length / 4,
        passes: params.iterations,
        memory_blocks,
    };

    let h0 = initial_hash(password, salt, secret, associated_data, params);

    let mut memory: Vec<Block> = Vec::new();
    memory
        .try_reserve_exact(memory_blocks)
        .map_err(|_| invalid("Argon2 memory allocation failed"))?;
    memory.resize(memory_blocks, [0u64; 128]);
    for lane in 0..lanes {
        memory[lane * lane_length] = initial_block(&h0, 0, lane);
        memory[lane * lane_length + 1] = initial_block(&h0, 1, lane);
    }

    for pass in 0..params.iterations as usize {
        for slice in 0..4 {
            fill_slice(&mut memory, &layout, pass, slice, parallel);
        }
    }

    let mut final_block = memory[lane_length - 1];
    for lane in 1..lanes {
        let last = &memory[lane * lane_length + lane_length - 1];
        for (word, other) in final_block.iter_mut().zip(last.iter()) {
            *word ^= other;
        }
    }

    let mut final_bytes = [0u8; 1024];
    for (chunk, word) in final_bytes.chunks_exact_mut(8).zip(final_block.iter()) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    Ok(h_prime(&final_bytes, params.output_len))
}

/// Hash a password with Argon2id and return the encoded string.
///
/// Uses empty secret and associated data. The salt must be 8 to 64 bytes;
/// parameters are validated as in [`argon2id_raw`].
pub fn argon2id_hash(
    password: &[u8],
    salt: &[u8],
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
    output_len: usize,
) -> Result<String, CryptoError> {
    let params = Argon2Params {
        memory_kib,
        iterations,
        parallelism,
        output_len,
    };
    let tag = argon2id_raw(password, salt, b"", b"", &params)?;
    Ok(format!(
        "$argon2id$v=19$m={},t={},p={}${}${}",
        memory_kib,
        iterations,
        parallelism,
        base64_nopad(salt),
        base64_nopad(&tag)
    ))
}

/// Verify a password against an encoded `$argon2id$...` hash.
///
/// Returns [`CryptoError::AuthenticationFailed`] on a mismatch and
/// [`CryptoError::InvalidInput`] for a malformed or unsupported encoding.
pub fn argon2id_verify(encoded: &str, password: &[u8]) -> Result<(), CryptoError> {
    let (params, salt, expected) = parse_encoded(encoded)?;
    let actual = argon2id_raw(password, &salt, b"", b"", &params)?;
    if ct_eq(&actual, &expected) {
        Ok(())
    } else {
        Err(CryptoError::AuthenticationFailed)
    }
}

fn parse_encoded(encoded: &str) -> Result<(Argon2Params, Vec<u8>, Vec<u8>), CryptoError> {
    let mut parts = encoded.split('$');
    if parts.next() != Some("") {
        return Err(invalid("Argon2 encoding must start with '$'"));
    }
    if parts.next() != Some("argon2id") {
        return Err(invalid("only Argon2id hashes are supported"));
    }
    match parts.next() {
        Some("v=19") => {}
        Some(_) => return Err(invalid("unsupported Argon2 version")),
        None => return Err(invalid("truncated Argon2 encoding")),
    }
    let params_field = parts
        .next()
        .ok_or_else(|| invalid("Argon2 encoding has no parameters"))?;
    let mut params = Argon2Params {
        memory_kib: 0,
        iterations: 0,
        parallelism: 0,
        output_len: 0,
    };
    for item in params_field.split(',') {
        let (name, value) = item
            .split_once('=')
            .ok_or_else(|| invalid("malformed Argon2 parameter"))?;
        let value: u32 = value
            .parse()
            .map_err(|_| invalid("invalid Argon2 parameter value"))?;
        match name {
            "m" => params.memory_kib = value,
            "t" => params.iterations = value,
            "p" => params.parallelism = value,
            _ => return Err(invalid("unknown Argon2 parameter")),
        }
    }
    let salt = base64_decode(
        parts
            .next()
            .ok_or_else(|| invalid("Argon2 encoding has no salt"))?,
    )?;
    let tag = base64_decode(
        parts
            .next()
            .ok_or_else(|| invalid("Argon2 encoding has no tag"))?,
    )?;
    if parts.next().is_some() {
        return Err(invalid("trailing data in Argon2 encoding"));
    }
    params.output_len = tag.len();
    params.validate()?;
    Ok((params, salt, tag))
}

fn base64_nopad(data: &[u8]) -> String {
    base64_encode(data).trim_end_matches('=').to_string()
}

fn initial_hash(
    password: &[u8],
    salt: &[u8],
    secret: &[u8],
    associated_data: &[u8],
    params: &Argon2Params,
) -> [u8; 64] {
    let mut input = Vec::new();
    for value in [
        params.parallelism,
        params.output_len as u32,
        params.memory_kib,
        params.iterations,
        0x13,
        2,
    ] {
        input.extend_from_slice(&value.to_le_bytes());
    }
    for field in [password, salt, secret, associated_data] {
        input.extend_from_slice(&(field.len() as u32).to_le_bytes());
        input.extend_from_slice(field);
    }
    blake2b512(&input)
}

fn initial_block(h0: &[u8; 64], index: u32, lane: usize) -> Block {
    let mut input = Vec::with_capacity(72);
    input.extend_from_slice(h0);
    input.extend_from_slice(&index.to_le_bytes());
    input.extend_from_slice(&(lane as u32).to_le_bytes());
    block_from_bytes(&h_prime(&input, 1024))
}

fn block_from_bytes(bytes: &[u8]) -> Block {
    let mut block = [0u64; 128];
    for (word, chunk) in block.iter_mut().zip(bytes.chunks_exact(8)) {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(chunk);
        *word = u64::from_le_bytes(raw);
    }
    block
}

/// Variable-length hash `H'` from RFC 9106 section 3.3.
fn h_prime(input: &[u8], output_len: usize) -> Vec<u8> {
    let mut prefixed = Vec::with_capacity(4 + input.len());
    prefixed.extend_from_slice(&(output_len as u32).to_le_bytes());
    prefixed.extend_from_slice(input);

    if output_len <= 64 {
        return blake2b_unchecked(&prefixed, output_len);
    }
    let r = output_len.div_ceil(32) - 2;
    let mut v = blake2b512(&prefixed);
    let mut out = Vec::with_capacity(output_len);
    for i in 0..r {
        out.extend_from_slice(&v[..32]);
        if i + 1 < r {
            v = blake2b512(&v);
        }
    }
    let remaining = output_len - 32 * r;
    out.extend_from_slice(&blake2b_unchecked(&v, remaining));
    out
}

fn fill_slice(memory: &mut [Block], layout: &Layout, pass: usize, slice: usize, parallel: bool) {
    if parallel && layout.lanes > 1 {
        let mut buffers: Vec<Vec<Block>> = (0..layout.lanes)
            .map(|_| vec![[0u64; 128]; layout.segment_length])
            .collect();
        {
            let memory_view: &[Block] = memory;
            std::thread::scope(|scope| {
                for (lane, buffer) in buffers.iter_mut().enumerate() {
                    scope.spawn(move || {
                        fill_segment_into(memory_view, buffer, layout, pass, slice, lane);
                    });
                }
            });
        }
        for (lane, buffer) in buffers.iter().enumerate() {
            let start = lane * layout.lane_length + slice * layout.segment_length;
            memory[start..start + layout.segment_length].copy_from_slice(buffer);
        }
    } else {
        for lane in 0..layout.lanes {
            fill_segment(layout, memory, pass, slice, lane);
        }
    }
}

/// Fill one segment into `buffer` while reading the rest of the memory.
///
/// References to the current segment of this lane are served from `buffer`,
/// which is initialized with the pre-slice contents, so a lane never needs to
/// observe another lane's in-progress writes. Cross-lane references always
/// point at earlier slices by construction of `index_alpha`.
fn fill_segment_into(
    memory: &[Block],
    buffer: &mut [Block],
    layout: &Layout,
    pass: usize,
    slice: usize,
    lane: usize,
) {
    let segment_start = slice * layout.segment_length;
    let lane_start = lane * layout.lane_length;
    buffer.copy_from_slice(
        &memory[lane_start + segment_start..lane_start + segment_start + layout.segment_length],
    );

    let data_independent = pass == 0 && slice < 2;
    let mut input = [0u64; 128];
    if data_independent {
        input[0] = pass as u64;
        input[1] = lane as u64;
        input[2] = slice as u64;
        input[3] = layout.memory_blocks as u64;
        input[4] = layout.passes as u64;
        input[5] = 2;
    }
    let zero = [0u64; 128];
    let mut address = [0u64; 128];
    let mut starting_index = 0;
    if pass == 0 && slice == 0 {
        starting_index = 2;
        if data_independent {
            next_addresses(&mut input, &mut address, &zero);
        }
    }

    for index in starting_index..layout.segment_length {
        let curr_offset = lane_start + segment_start + index;
        let prev_offset = if curr_offset % layout.lane_length == 0 {
            curr_offset + layout.lane_length - 1
        } else {
            curr_offset - 1
        };
        let previous = if prev_offset >= lane_start + segment_start
            && prev_offset < lane_start + segment_start + layout.segment_length
        {
            buffer[prev_offset - (lane_start + segment_start)]
        } else {
            memory[prev_offset]
        };

        let pseudo_random = if data_independent {
            if index % 128 == 0 {
                next_addresses(&mut input, &mut address, &zero);
            }
            address[index % 128]
        } else {
            previous[0]
        };
        let j1 = pseudo_random & 0xffff_ffff;
        let j2 = pseudo_random >> 32;

        let reference_lane = if pass == 0 && slice == 0 {
            lane
        } else {
            (j2 % layout.lanes as u64) as usize
        };
        let reference_index = index_alpha(layout, pass, slice, index, reference_lane == lane, j1);
        let reference = if reference_lane == lane
            && reference_index >= segment_start
            && reference_index < segment_start + layout.segment_length
        {
            buffer[reference_index - segment_start]
        } else {
            memory[reference_lane * layout.lane_length + reference_index]
        };

        let mut current = buffer[index];
        fill_block(&previous, &reference, &mut current, pass != 0);
        buffer[index] = current;
    }
}

fn fill_segment(layout: &Layout, memory: &mut [Block], pass: usize, slice: usize, lane: usize) {
    let data_independent = pass == 0 && slice < 2;
    let mut input = [0u64; 128];
    if data_independent {
        input[0] = pass as u64;
        input[1] = lane as u64;
        input[2] = slice as u64;
        input[3] = layout.memory_blocks as u64;
        input[4] = layout.passes as u64;
        input[5] = 2;
    }
    let zero = [0u64; 128];
    let mut address = [0u64; 128];
    let mut starting_index = 0;
    if pass == 0 && slice == 0 {
        starting_index = 2;
        if data_independent {
            next_addresses(&mut input, &mut address, &zero);
        }
    }

    for index in starting_index..layout.segment_length {
        let curr_offset = lane * layout.lane_length + slice * layout.segment_length + index;
        let prev_offset = if curr_offset % layout.lane_length == 0 {
            curr_offset + layout.lane_length - 1
        } else {
            curr_offset - 1
        };

        let pseudo_random = if data_independent {
            if index % 128 == 0 {
                next_addresses(&mut input, &mut address, &zero);
            }
            address[index % 128]
        } else {
            memory[prev_offset][0]
        };
        let j1 = pseudo_random & 0xffff_ffff;
        let j2 = pseudo_random >> 32;

        let reference_lane = if pass == 0 && slice == 0 {
            lane
        } else {
            (j2 % layout.lanes as u64) as usize
        };
        let reference_index = index_alpha(layout, pass, slice, index, reference_lane == lane, j1);
        let reference_offset = reference_lane * layout.lane_length + reference_index;

        let previous = memory[prev_offset];
        let reference = memory[reference_offset];
        let mut current = memory[curr_offset];
        fill_block(&previous, &reference, &mut current, pass != 0);
        memory[curr_offset] = current;
    }
}

fn next_addresses(input: &mut Block, address: &mut Block, zero: &Block) {
    input[6] = input[6].wrapping_add(1);
    let mut intermediate = [0u64; 128];
    fill_block(zero, input, &mut intermediate, false);
    fill_block(zero, &intermediate, address, false);
}

fn index_alpha(
    layout: &Layout,
    pass: usize,
    slice: usize,
    index: usize,
    same_lane: bool,
    j1: u64,
) -> usize {
    let segment = layout.segment_length as u64;
    let lane_length = layout.lane_length as u64;
    let index = index as u64;
    let reference_area_size = if pass == 0 {
        if slice == 0 {
            index - 1
        } else if same_lane {
            slice as u64 * segment + index - 1
        } else {
            slice as u64 * segment - u64::from(index == 0)
        }
    } else if same_lane {
        lane_length - segment + index - 1
    } else {
        lane_length - segment - u64::from(index == 0)
    };

    let mut relative_position = j1;
    relative_position = (relative_position * relative_position) >> 32;
    relative_position = reference_area_size - 1 - ((reference_area_size * relative_position) >> 32);

    let start_position = if pass == 0 || slice == 3 {
        0
    } else {
        ((slice as u64 + 1) * segment) % lane_length
    };
    ((start_position + relative_position) % lane_length) as usize
}

fn fill_block(previous: &Block, reference: &Block, current: &mut Block, with_xor: bool) {
    let mut r = [0u64; 128];
    for (value, (a, b)) in r.iter_mut().zip(previous.iter().zip(reference.iter())) {
        *value = a ^ b;
    }
    let mut z = r;
    permute(&mut z);
    for (slot, (z_word, r_word)) in current.iter_mut().zip(z.iter().zip(r.iter())) {
        let value = z_word ^ r_word;
        if with_xor {
            *slot ^= value;
        } else {
            *slot = value;
        }
    }
}

/// The Argon2 permutation `P`, applied to rows and then columns.
fn permute(block: &mut Block) {
    for row in 0..8 {
        let mut words = [0u64; 16];
        words.copy_from_slice(&block[row * 16..row * 16 + 16]);
        blake2_round(&mut words);
        block[row * 16..row * 16 + 16].copy_from_slice(&words);
    }
    for column in 0..8 {
        let mut words = [0u64; 16];
        for row in 0..8 {
            words[2 * row] = block[row * 16 + 2 * column];
            words[2 * row + 1] = block[row * 16 + 2 * column + 1];
        }
        blake2_round(&mut words);
        for row in 0..8 {
            block[row * 16 + 2 * column] = words[2 * row];
            block[row * 16 + 2 * column + 1] = words[2 * row + 1];
        }
    }
}

fn blake2_round(v: &mut [u64; 16]) {
    argon_g(v, 0, 4, 8, 12);
    argon_g(v, 1, 5, 9, 13);
    argon_g(v, 2, 6, 10, 14);
    argon_g(v, 3, 7, 11, 15);
    argon_g(v, 0, 5, 10, 15);
    argon_g(v, 1, 6, 11, 12);
    argon_g(v, 2, 7, 8, 13);
    argon_g(v, 3, 4, 9, 14);
}

fn argon_g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize) {
    v[a] = blamka(v[a], v[b]);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = blamka(v[c], v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = blamka(v[a], v[b]);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = blamka(v[c], v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

/// The Argon2 `fBlaMka` mixing function.
fn blamka(x: u64, y: u64) -> u64 {
    x.wrapping_add(y).wrapping_add(
        (x & 0xffff_ffff)
            .wrapping_mul(y & 0xffff_ffff)
            .wrapping_mul(2),
    )
}

fn invalid(reason: &str) -> CryptoError {
    CryptoError::InvalidInput(reason.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex_encode;

    #[test]
    fn threaded_and_sequential_agree() {
        for parallelism in 1..=4u32 {
            let params = Argon2Params {
                memory_kib: 64,
                iterations: 2,
                parallelism,
                output_len: 32,
            };
            let sequential =
                argon2id_raw_mode(b"password", b"saltsaltsaltsalt", b"", b"", &params, false)
                    .unwrap();
            let threaded =
                argon2id_raw_mode(b"password", b"saltsaltsaltsalt", b"", b"", &params, true)
                    .unwrap();
            assert_eq!(sequential, threaded, "parallelism {parallelism}");
        }
    }

    #[test]
    fn rfc9106_vector_in_both_modes() {
        let params = Argon2Params {
            memory_kib: 32,
            iterations: 3,
            parallelism: 4,
            output_len: 32,
        };
        for parallel in [false, true] {
            let tag = argon2id_raw_mode(
                &[1u8; 32], &[2u8; 16], &[3u8; 8], &[4u8; 12], &params, parallel,
            )
            .unwrap();
            assert_eq!(
                hex_encode(&tag),
                "0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659"
            );
        }
    }
}
