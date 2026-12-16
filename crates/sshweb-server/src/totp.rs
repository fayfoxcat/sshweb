//! Pure-Rust RFC 6238 TOTP (Time-based One-Time Password, HMAC-SHA1, 6 digits,
//! 30-second step) with zero extra crate dependencies.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use rand::RngExt;

/// TOTP time step in seconds (RFC 6238 default).
pub const STEP_SECS: u64 = 30;
/// Number of decimal digits in a TOTP code.
pub const DIGITS: u32 = 6;
/// Base32 alphabet (RFC 4648, uppercase, no padding).
const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// Generate a fresh 160-bit (20-byte) Base32-encoded TOTP secret (32 chars).
pub fn generate_secret() -> String {
    let mut bytes = [0u8; 20];
    rand::rng().fill(&mut bytes);
    base32_encode(&bytes)
}

/// Build an `otpauth://totp/...` URI compatible with Google Authenticator,
/// 1Password, Bitwarden, Authy, etc.
pub fn otpauth_uri(secret: &str, account: &str, issuer: &str) -> String {
    format!(
        "otpauth://totp/{issuer}:{account}?secret={secret}&issuer={issuer}&algorithm=SHA1&\
         digits={DIGITS}&period={STEP_SECS}"
    )
}

/// Verify a 6-digit TOTP `code` against a Base32 `secret` at the current wall
/// clock, tolerating ±1 step (±30 s) of clock skew.
pub fn verify_now(secret: &str, code: &str) -> Result<bool> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    verify_at(secret, code, now)
}

/// Verify a 6-digit TOTP `code` against a Base32 `secret` at `unix_secs`
/// (±1 step window).
pub fn verify_at(secret: &str, code: &str, unix_secs: u64) -> Result<bool> {
    let trimmed: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    if trimmed.len() != DIGITS as usize || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(false);
    }
    let key = base32_decode(secret)?;
    let step = unix_secs / STEP_SECS;
    let mut matched = false;
    for delta in [-1i64, 0, 1] {
        let Some(counter) = step.checked_add_signed(delta) else {
            continue;
        };
        let expected = hotp_code(&key, counter);
        if constant_time_eq(trimmed.as_bytes(), expected.as_bytes()) {
            matched = true;
        }
    }
    Ok(matched)
}

/// Compute the 6-digit TOTP code for raw `key` bytes at `unix_secs`.
#[cfg(test)]
pub fn code_at(key: &[u8], unix_secs: u64) -> String {
    hotp_code(key, unix_secs / STEP_SECS)
}

fn hotp_code(key: &[u8], counter: u64) -> String {
    let mac = hmac_sha1(key, &counter.to_be_bytes());
    let offset = (mac[19] & 0x0f) as usize;
    let bin = (u32::from(mac[offset] & 0x7f) << 24)
        | (u32::from(mac[offset + 1]) << 16)
        | (u32::from(mac[offset + 2]) << 8)
        | u32::from(mac[offset + 3]);
    let otp = bin % 10u32.pow(DIGITS);
    format!("{otp:06}")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Encode bytes as unpadded uppercase RFC 4648 Base32.
pub fn base32_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() * 8).div_ceil(5));
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in data {
        buf = (buf << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(BASE32[((buf >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(BASE32[((buf << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

/// Decode RFC 4648 Base32 (case-insensitive, ignores spaces/hyphens/`=`
/// padding).
pub fn base32_decode(input: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 5 / 8);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a',
            b'2'..=b'7' => b - b'2' + 26,
            b'=' | b' ' | b'-' => continue,
            _ => bail!("无效的 Base32 密钥字符"),
        };
        buf = (buf << 5) | u32::from(val);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    if out.is_empty() {
        bail!("TOTP 密钥不能为空");
    }
    Ok(out)
}

/// HMAC-SHA1 (RFC 2104).
fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let digest = sha1(key);
        block[..20].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block[i];
        opad[i] ^= block[i];
    }
    let mut inner = Vec::with_capacity(64 + msg.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(msg);
    let inner_hash = sha1(&inner);

    let mut outer = [0u8; 64 + 20];
    outer[..64].copy_from_slice(&opad);
    outer[64..].copy_from_slice(&inner_hash);
    sha1(&outer)
}

/// SHA-1 (FIPS 180-4) — used strictly for RFC 6238 TOTP HMAC-SHA1.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xefcd_ab89;
    let mut h2: u32 = 0x98ba_dcfe;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xc3d2_e1f0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6238 Appendix B test vectors (truncated to 6 digits).
    #[test]
    fn rfc6238_sha1_test_vectors() {
        let key = b"12345678901234567890";
        let secret = base32_encode(key);
        assert_eq!(base32_decode(&secret).unwrap(), key);

        // RFC 6238 8-digit values: 94287082 (t=59), 07081804 (t=1111111109),
        // 14050471 (t=1111111111), 89005924 (t=1234567890).
        assert_eq!(code_at(key, 59), "287082");
        assert_eq!(code_at(key, 1_111_111_109), "081804");
        assert_eq!(code_at(key, 1_111_111_111), "050471");
        assert_eq!(code_at(key, 1_234_567_890), "005924");

        // ±1 step tolerance works, ±2 steps fails.
        assert!(verify_at(&secret, "287082", 59).unwrap());
        assert!(verify_at(&secret, "287082", 89).unwrap());
        assert!(!verify_at(&secret, "287082", 120).unwrap());
        assert!(!verify_at(&secret, "12345", 59).unwrap());
    }

    #[test]
    fn generated_secret_round_trips() {
        let secret = generate_secret();
        assert_eq!(secret.len(), 32);
        let raw = base32_decode(&secret).unwrap();
        assert_eq!(raw.len(), 20);
        let code = code_at(&raw, 1_700_000_000);
        assert!(verify_at(&secret, &code, 1_700_000_000).unwrap());
    }
}
