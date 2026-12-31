//! Seed-zero SpookyHash V2. Both SQL widths use the low bits of lane zero.
const CONST: u64 = 0xdead_beef_dead_beef;

fn word(bytes: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap())
}

fn short_mix(h: &mut [u64; 4]) {
    for (step, rot) in [50, 52, 30, 41, 54, 48, 38, 37, 62, 34, 5, 36]
        .into_iter()
        .enumerate()
    {
        let i = (step + 2) % 4;
        h[i] = h[i].rotate_left(rot).wrapping_add(h[(i + 1) % 4]);
        h[(i + 2) % 4] ^= h[i];
    }
}

fn short(bytes: &[u8]) -> u64 {
    let mut h = [0, 0, CONST, CONST];
    let (blocks, mut tail) = bytes.as_chunks::<32>();
    for block in blocks {
        h[2] = h[2].wrapping_add(word(block, 0));
        h[3] = h[3].wrapping_add(word(block, 1));
        short_mix(&mut h);
        h[0] = h[0].wrapping_add(word(block, 2));
        h[1] = h[1].wrapping_add(word(block, 3));
    }
    if tail.len() >= 16 {
        h[2] = h[2].wrapping_add(word(tail, 0));
        h[3] = h[3].wrapping_add(word(tail, 1));
        short_mix(&mut h);
        tail = &tail[16..];
    }
    h[3] = h[3].wrapping_add((bytes.len() as u64) << 56);
    if tail.is_empty() {
        h[2] = h[2].wrapping_add(CONST);
        h[3] = h[3].wrapping_add(CONST);
    } else {
        let mut padded = [0; 16];
        padded[..tail.len()].copy_from_slice(tail);
        h[2] = h[2].wrapping_add(word(&padded, 0));
        h[3] = h[3].wrapping_add(word(&padded, 1));
    }
    for (step, rot) in [15, 52, 26, 51, 28, 9, 47, 54, 32, 25, 63]
        .into_iter()
        .enumerate()
    {
        let i = (step + 2) % 4;
        let j = (i + 1) % 4;
        h[j] ^= h[i];
        h[i] = h[i].rotate_left(rot);
        h[j] = h[j].wrapping_add(h[i]);
    }
    h[0]
}

pub(super) fn hash64(bytes: &[u8]) -> u64 {
    if bytes.len() < 192 {
        return short(bytes);
    }
    let mut h = [0, 0, CONST, 0, 0, CONST, 0, 0, CONST, 0, 0, CONST];
    let (blocks, tail) = bytes.as_chunks::<96>();
    for block in blocks {
        for (i, rot) in [11, 32, 43, 31, 17, 28, 39, 57, 55, 54, 22, 46]
            .into_iter()
            .enumerate()
        {
            let prev = (i + 11) % 12;
            h[i] = h[i].wrapping_add(word(block, i));
            h[(i + 2) % 12] ^= h[(i + 10) % 12];
            h[prev] ^= h[i];
            h[i] = h[i].rotate_left(rot);
            h[prev] = h[prev].wrapping_add(h[(i + 1) % 12]);
        }
    }
    // The final block always includes the remainder length, even for a full block.
    let mut padded = [0; 96];
    padded[..tail.len()].copy_from_slice(tail);
    padded[95] = tail.len() as u8;
    for (i, v) in h.iter_mut().enumerate() {
        *v = v.wrapping_add(word(&padded, i));
    }
    for _ in 0..3 {
        for (i, rot) in [44, 15, 34, 21, 38, 33, 10, 13, 38, 53, 42, 54]
            .into_iter()
            .enumerate()
        {
            let prev = (i + 11) % 12;
            let next = (i + 1) % 12;
            h[prev] = h[prev].wrapping_add(h[next]);
            h[(i + 2) % 12] ^= h[prev];
            h[next] = h[next].rotate_left(rot);
        }
    }
    h[0]
}

#[cfg(test)]
mod tests {
    use super::hash64;
    #[test]
    fn final_block_boundaries() {
        let data: Vec<u8> = (0..4096).map(|k| (k * 171 + 23) as u8).collect();
        for (size, expected) in [
            (0, 0x232706fc6bf50919),
            (191, 0xdf55683083574e16),
            (192, 0x336e9a9d034ff0eb),
            (193, 0xd2f1e71d3af17be1),
            (4096, 0xa91036e314bc0a96),
        ] {
            assert_eq!(hash64(&data[..size]), expected, "{size} bytes");
        }
    }
}
