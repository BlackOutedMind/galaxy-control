//! Reads Samsung continuity adverts (Bluetooth company ID 0x0075).
//!
//! Ported from galaxy-continuity-mac (MIT, see THIRD_PARTY.md).

use sha2::{Digest, Sha256};

pub const COMPANY_ID: u16 = 0x0075;
const ROTATION_MS: u64 = 43_200_000;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Advert {
    /// L2CAP channel number to connect to.
    pub psm: Option<u16>,
    /// Bytes of the sender's Bluetooth address, starting at the fourth.
    pub address_hint: Vec<u8>,
}

impl Advert {
    pub fn is_from(&self, address: [u8; 6]) -> bool {
        !self.address_hint.is_empty() && address[3..].starts_with(&self.address_hint)
    }
}

/// Why manufacturer data is of no use, the most promising last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reject {
    /// Another kind of Samsung advert, such as from a TV or a tag.
    Other,
    /// Continuity, but from another Samsung account.
    Account,
    /// Continuity from this account, but damaged or cut off.
    Damaged,
}

/// Decodes manufacturer data without the company ID.
pub fn parse(data: &[u8], fingerprint: &[u8], now_ms: u64) -> Result<Advert, Reject> {
    if fingerprint.len() < 2 || data.len() < 14 || data.len() > 512 {
        return Err(Reject::Other);
    }
    // The advert and its scan response can arrive joined together.
    let mut starts = vec![0];
    starts.extend((2..data.len() - 1).filter(|&i| data[i] == 2 && data[i + 1] == 24));
    if starts.len() > 4 {
        return Err(Reject::Other);
    }
    let mut reason = Reject::Other;
    for (i, &start) in starts.iter().enumerate().rev() {
        let end = starts.get(i + 1).copied().unwrap_or(data.len());
        for limit in [data.len(), end] {
            match frame(&data[start..limit], fingerprint, now_ms) {
                Ok(advert) => return Ok(advert),
                Err(error) => reason = reason.max(error),
            }
        }
    }
    Err(reason)
}

fn frame(data: &[u8], fingerprint: &[u8], now_ms: u64) -> Result<Advert, Reject> {
    if data.len() < 14 || data[0] != 2 || data[1] != 24 {
        return Err(Reject::Other);
    }
    let table = Sha256::digest(fingerprint);
    let rotation = (now_ms / ROTATION_MS) as i64;
    if data[3] & 0x80 != 0 {
        // Short layout: the first record starts with a five-byte account hash.
        let length = (data[3] >> 4) as usize;
        if data[3] & 15 != 1 || length < 10 {
            return Err(Reject::Other);
        }
        if !account_matches(&data[4..9], fingerprint, rotation) {
            return Err(Reject::Account);
        }
        let clear = unscramble(data, 9, &data[4..9], &table);
        let first = length - 5;
        if first > clear.len() {
            return Err(Reject::Damaged);
        }
        let mut records = vec![(first as u8) << 4 | 1];
        records.extend(clear);
        return parse_records(&records).ok_or(Reject::Damaged);
    }
    if data.len() < 16 || data[3] & 0x40 != 0 || data[13] & 15 != 1 {
        return Err(Reject::Other);
    }
    let matches = [rotation, rotation - 1].iter().any(|r| {
        let sum = (0..10i64).fold(0u8, |a, i| a ^ table[(i - r).rem_euclid(32) as usize]);
        sum == data[2]
    });
    let (start, length) = (data[14] as usize, data[15] as usize);
    if !matches {
        return Err(Reject::Account);
    }
    if start < 16 || start > data.len() {
        return Err(Reject::Damaged);
    }
    let data = &data[..data.len().min(start + length)];
    parse_records(&unscramble(data, start, &data[5..13], &table)).ok_or(Reject::Damaged)
}

/// The bytes from `start` on, in clear text. Where a byte is in the whole frame
/// decides what it was combined with.
fn unscramble(frame: &[u8], start: usize, seed: &[u8], table: &[u8]) -> Vec<u8> {
    let seed = seed.iter().fold(0u8, |a, b| a ^ b) as usize;
    frame.iter().enumerate().skip(start).map(|(i, b)| b ^ table[(seed + i) % 32]).collect()
}

/// Each record is one byte (length in the high half, type in the low) and its
/// data. Phones spread a long frame over two packets and BlueZ may only pass on
/// the first, so the end can be missing; the channel comes at the beginning.
fn parse_records(mut data: &[u8]) -> Option<Advert> {
    let mut advert = Advert::default();
    if data.is_empty() {
        return None;
    }
    while let Some((&head, rest)) = data.split_first() {
        let length = (head >> 4) as usize;
        if length == 0 || length > rest.len() {
            return advert.psm.is_some().then_some(advert);
        }
        let (body, tail) = rest.split_at(length);
        match (head & 15, length) {
            (1, 5..) if advert.psm.is_none() => {
                advert.psm = Some(u16::from_be_bytes([body[0], body[1]])).filter(|p| *p != 0);
            }
            (4, 3 | 4) => advert.address_hint = body[1..].to_vec(),
            _ => {}
        }
        data = tail;
    }
    Some(advert)
}

fn account_matches(hash: &[u8], fingerprint: &[u8], rotation: i64) -> bool {
    [rotation, rotation - 1].iter().any(|r| {
        let (flip, mask) = account_bits(fingerprint, *r);
        (0..5).all(|i| (hash[i] ^ flip[i]) & mask[i] == mask[i])
    })
}

/// The bits that the account hash has inverted, and those that must then be set.
pub fn account_bits(fingerprint: &[u8], rotation: i64) -> ([u8; 5], [u8; 5]) {
    let n = fingerprint.len();
    let (mut flip, mut remaining) = ([0u8; 5], 20);
    for bit in 0..40 {
        if (fingerprint[bit % n] as usize % (40 - bit)) < remaining {
            flip[4 - bit / 8] |= 1 << (bit % 8);
            remaining -= 1;
        }
    }
    let mut account = vec![0u8; n];
    for (i, byte) in fingerprint.iter().enumerate() {
        account[(i as i64 + rotation).rem_euclid(n as i64) as usize] = *byte;
    }
    let (mut mask, mut total) = ([0u8; 5], 0i32);
    for _ in 0..9 {
        total += Sha256::digest(&account).iter().map(|b| *b as i8 as i32).sum::<i32>();
        let bit = total.unsigned_abs() as usize % 40;
        mask[4 - bit / 8] |= 1 << (bit % 8);
        account[0] = account[0].wrapping_add(1);
    }
    (flip, mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_700_000_000_000;

    /// Same synthetic advert as the Mac project's own test.
    fn sample() -> (Vec<u8>, Vec<u8>) {
        let fingerprint: Vec<u8> = (0..32).collect();
        let table = Sha256::digest(&fingerprint);
        let rotation = (NOW / ROTATION_MS) as i64;
        let check = (0..10i64).fold(0u8, |a, i| a ^ table[(i - rotation).rem_euclid(32) as usize]);
        let mut raw = vec![2, 24, check, 0, 0x61, 0, 0, 0, 0, 0, 0, 0, 0, 0x21, 16, 11];
        let records = [0x61, 0, 128, 10, 7, 5, 0, 0x34, 1, 4, 5];
        raw.extend(records.iter().enumerate().map(|(i, b)| b ^ table[(16 + i) % 32]));
        (raw, fingerprint)
    }

    #[test]
    fn reads_channel_and_sender() {
        let (raw, fingerprint) = sample();
        let advert = parse(&raw, &fingerprint, NOW).unwrap();
        assert_eq!(advert.psm, Some(128));
        assert!(advert.is_from([1, 2, 3, 4, 5, 6]));
        assert!(!advert.is_from([0x11, 0x12, 0x13, 0x14, 0x15, 0x16]));
        // Still valid in the next 12-hour window, not in the one after.
        assert!(parse(&raw, &fingerprint, NOW + ROTATION_MS).is_ok());
        assert!(parse(&raw, &fingerprint, NOW + 2 * ROTATION_MS) == Err(Reject::Account));
    }

    #[test]
    fn rejects_other_accounts_and_cut_off_data() {
        let (raw, fingerprint) = sample();
        assert_eq!(parse(&raw, &[0xaa; 32], NOW), Err(Reject::Account));
        for length in 0..raw.len() {
            match parse(&raw[..length], &fingerprint, NOW) {
                Ok(advert) => assert!(length >= 23 && advert.psm == Some(128) && advert.address_hint.is_empty()),
                Err(_) => assert!(length < 23, "length {length}"),
            }
        }
    }

    /// Values from Seuil, another project, so that both sides cannot share a mistake.
    #[test]
    fn unscrambles_like_other_projects() {
        let fingerprint: Vec<u8> = (0..16).map(|i| i * 0x11).collect();
        let table = Sha256::digest(&fingerprint);
        let short = hex::decode("021861a1112233445505fabaa7c2aa642703").unwrap();
        assert_eq!(hex::encode(unscramble(&short, 9, &short[4..9], &table)), "66778899aabbccddee");
        let long = hex::decode("0218612128323c46505a646e78828c96085059d473").unwrap();
        let (flip, mask) = account_bits(&fingerprint, 41_234);
        assert_eq!((hex::encode(flip), hex::encode(mask)), ("193681f96b".into(), "3000091420".into()));
        let clear: Vec<u8> = (16..21).map(|i| i * 10).collect();
        assert_eq!(unscramble(&long, 16, &long[5..13], &table), clear);
    }

    /// Phones also send this older layout: 33 bytes, of which 24 fit in the first packet.
    #[test]
    fn reads_the_short_layout_whole_or_cut() {
        let fingerprint: Vec<u8> = (0..32).collect();
        let table = Sha256::digest(&fingerprint);
        let (flip, mask) = account_bits(&fingerprint, (NOW / ROTATION_MS) as i64);
        let mut raw = vec![2, 24, 0x61, 0xa1];
        raw.extend((0..5).map(|i| flip[i] ^ mask[i]));
        raw.extend([0, 129, 10, 7, 5, 0x96, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x34, 1, 4, 5]);
        assert_eq!(raw.len(), 28);
        let scrambled = unscramble(&raw, 9, &raw[4..9], &table);
        raw.splice(9.., scrambled);
        let whole = parse(&raw, &fingerprint, NOW).unwrap();
        assert_eq!((whole.psm, whole.is_from([1, 2, 3, 4, 5, 6])), (Some(129), true));
        let cut = parse(&raw[..24], &fingerprint, NOW).unwrap();
        assert_eq!((cut.psm, cut.address_hint.is_empty()), (Some(129), true));
        assert_eq!(parse(&raw, &[0xaa; 32], NOW), Err(Reject::Account));
        assert!(parse(&raw[24..], &fingerprint, NOW).is_err());
    }
}
