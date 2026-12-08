//! Anti-detection primitives for input injection.
//!
//! - dwExtraInfo randomization (simulates QPC timestamp range)
//! - Compile-time string obfuscation

// ── dwExtraInfo randomization ─────────────────────────────────────────

/// Return a random `dwExtraInfo` value that mimics a QPC timestamp.
///
/// Real hardware input carries a QPC-based value in `dwExtraInfo`.
/// We generate values in a plausible range to avoid the "completely
/// random 64-bit" fingerprint.
#[inline]
#[allow(dead_code)]
pub fn random_extra_info() -> usize {
    let lo: u64 = 100_000_000;
    let hi: u64 = 5_000_000_000;
    let v = lo + fastrand::u64(..) % (hi - lo);
    v as usize
}

// ── String obfuscation ────────────────────────────────────────────────

/// Compile-time XOR-based string obfuscation.
///
/// Usage: `obfstr!("secret")` — decodes at runtime, returns `String`.
/// The key is derived from string length. Encoded data is stored in a
/// fixed 256-byte array (only first N bytes are meaningful).
#[macro_export]
macro_rules! obfstr {
    ($s:expr) => {{
        const INPUT: &[u8] = $s.as_bytes();
        const KEY: u8 = (INPUT.len() as u8).wrapping_mul(0xA7).wrapping_add(0x3C);
        const ENCODED: [u8; 256] = $crate::stealth::encode_bytes(INPUT, KEY);
        $crate::stealth::decode_bytes(&ENCODED[..INPUT.len()], KEY)
    }};
}

/// Const-evaluated XOR encoding.
pub const fn encode_bytes(input: &[u8], key: u8) -> [u8; 256] {
    let mut buf = [0u8; 256];
    let mut i = 0;
    while i < input.len() && i < 256 {
        buf[i] = input[i] ^ key;
        i += 1;
    }
    buf
}

/// Runtime XOR decoding — returns a heap-allocated String.
pub fn decode_bytes(encoded: &[u8], key: u8) -> String {
    let mut buf = Vec::with_capacity(encoded.len());
    for &byte in encoded {
        buf.push(byte ^ key);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

// ── Random thread name generation ─────────────────────────────────────

/// Generate a random thread name that looks like a legitimate system thread.
/// Uses obfuscated prefix/suffix to avoid plaintext patterns in the binary.
pub fn random_thread_name() -> String {
    let prefix = match fastrand::usize(..17) {
        0 => obfstr!("ntdll"),
        1 => obfstr!("wer"),
        2 => obfstr!("clr"),
        3 => obfstr!("mswsock"),
        4 => obfstr!("wmi"),
        5 => obfstr!("winhttp"),
        6 => obfstr!("dnsapi"),
        7 => obfstr!("crypt32"),
        8 => obfstr!("secur32"),
        9 => obfstr!("uxinit"),
        10 => obfstr!("dwm"),
        11 => obfstr!("audioses"),
        12 => obfstr!("conhost"),
        13 => obfstr!("taskhostw"),
        14 => obfstr!("sihost"),
        15 => obfstr!("ctfmon"),
        _ => obfstr!("RuntimeBroker"),
    };
    let suffix = match fastrand::usize(..10) {
        0 => obfstr!("Worker"),
        1 => obfstr!("Callback"),
        2 => obfstr!("Dispatch"),
        3 => obfstr!("Timer"),
        4 => obfstr!("Completion"),
        5 => obfstr!("IoCompletion"),
        6 => obfstr!("Wait"),
        7 => obfstr!("Pool"),
        8 => obfstr!("Init"),
        _ => obfstr!("Shutdown"),
    };
    let id = fastrand::u32(..);
    format!("{prefix}{suffix}_{id:x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_info_in_qpc_range() {
        for _ in 0..100 {
            let v = random_extra_info();
            assert!(v >= 100_000_000, "too small: {v}");
            assert!(v < 5_000_000_001, "too large: {v}");
        }
    }

    #[test]
    fn obfstr_roundtrip() {
        let decoded = obfstr!("hello world");
        assert_eq!(decoded, "hello world");
    }

    #[test]
    fn random_thread_name_is_plausible() {
        let name = random_thread_name();
        assert!(!name.is_empty());
        assert!(name.len() > 5);
    }
}
