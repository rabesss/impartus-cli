//! In-place AES-128/192/256-CBC decryption with zero IV, Impartus 2-byte-strip + reverse
//! key derivation, and Go-parity lenient PKCS7 unpadding (`internal/downloader/decrypt.go`).

use aes::cipher::{BlockDecryptMut, KeyIvInit};
use zeroize::Zeroizing;

use crate::error::{Error, Result};

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type Aes192CbcDec = cbc::Decryptor<aes::Aes192>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

/// Derives the AES key from raw Impartus key-endpoint bytes:
/// strips the 2-byte upstream header prefix, reverses the remaining bytes,
/// and validates the key length is 16, 24, or 32 bytes.
pub fn derive_decryption_key(raw: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    if raw.len() <= 2 {
        return Err(Error::Crypto(format!(
            "raw key response too short ({} bytes)",
            raw.len()
        )));
    }
    let mut derived: Vec<u8> = raw[2..].iter().copied().rev().collect();
    if !matches!(derived.len(), 16 | 24 | 32) {
        derived.clear();
        return Err(Error::Crypto(format!(
            "derived AES key has invalid length: {} (expected 16, 24, or 32)",
            raw.len() - 2
        )));
    }
    Ok(Zeroizing::new(derived))
}

/// Decrypts an Impartus HLS chunk in place using a zero IV and strips PKCS7 padding
/// leniently (matching Go `removePKCS7Padding`: invalid/absent padding leaves bytes intact).
pub fn decrypt_aes_in_place(buf: &mut Vec<u8>, key: &[u8]) -> Result<()> {
    if buf.is_empty() || buf.len() % 16 != 0 {
        return Err(Error::Crypto(format!(
            "ciphertext length {} is not a non-zero multiple of 16",
            buf.len()
        )));
    }
    let iv = [0u8; 16];
    match key.len() {
        16 => {
            let mut dec = Aes128CbcDec::new_from_slices(key, &iv)
                .map_err(|e| Error::Crypto(e.to_string()))?;
            for chunk in buf.chunks_exact_mut(16) {
                dec.decrypt_block_mut(chunk.into());
            }
        }
        24 => {
            let mut dec = Aes192CbcDec::new_from_slices(key, &iv)
                .map_err(|e| Error::Crypto(e.to_string()))?;
            for chunk in buf.chunks_exact_mut(16) {
                dec.decrypt_block_mut(chunk.into());
            }
        }
        32 => {
            let mut dec = Aes256CbcDec::new_from_slices(key, &iv)
                .map_err(|e| Error::Crypto(e.to_string()))?;
            for chunk in buf.chunks_exact_mut(16) {
                dec.decrypt_block_mut(chunk.into());
            }
        }
        n => return Err(Error::Crypto(format!("invalid AES key length: {n}"))),
    }

    remove_pkcs7_padding_lenient(buf);
    Ok(())
}

fn remove_pkcs7_padding_lenient(buf: &mut Vec<u8>) {
    let Some(&last) = buf.last() else {
        return;
    };
    let pad_len = last as usize;
    if pad_len == 0 || pad_len > 16 || pad_len > buf.len() {
        return;
    }
    let start = buf.len() - pad_len;
    if buf[start..].iter().all(|&b| b == last) {
        buf.truncate(start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};

    #[test]
    fn derives_key_by_stripping_2_bytes_and_reversing() {
        let mut raw = vec![0xAA, 0xBB];
        raw.extend_from_slice(&(0u8..16u8).collect::<Vec<_>>());
        let key = derive_decryption_key(&raw).unwrap();
        let expected: Vec<u8> = (0u8..16u8).rev().collect();
        assert_eq!(key.as_slice(), expected.as_slice());
        assert!(derive_decryption_key(&[1, 2, 3]).is_err());
    }

    #[test]
    fn roundtrip_aes128_and_aes256_cbc_zero_iv() {
        let key = [0x11u8; 16];
        let iv = [0u8; 16];
        let plaintext = b"impartus-ts-segment-payload";
        let mut buf = vec![0u8; plaintext.len() + 16];
        let enc_len = cbc::Encryptor::<aes::Aes128>::new_from_slices(&key, &iv)
            .unwrap()
            .encrypt_padded_b2b_mut::<Pkcs7>(plaintext, &mut buf)
            .unwrap()
            .len();
        buf.truncate(enc_len);

        decrypt_aes_in_place(&mut buf, &key).unwrap();
        assert_eq!(buf.as_slice(), plaintext);

        // AES-256
        let key256 = [0x22u8; 32];
        let mut buf256 = vec![0u8; plaintext.len() + 16];
        let enc_len256 = cbc::Encryptor::<aes::Aes256>::new_from_slices(&key256, &iv)
            .unwrap()
            .encrypt_padded_b2b_mut::<Pkcs7>(plaintext, &mut buf256)
            .unwrap()
            .len();
        buf256.truncate(enc_len256);
        decrypt_aes_in_place(&mut buf256, &key256).unwrap();
        assert_eq!(buf256.as_slice(), plaintext);
    }

    #[test]
    fn rejects_unaligned_or_bad_key_len() {
        let mut empty = vec![];
        assert!(decrypt_aes_in_place(&mut empty, &[0u8; 16]).is_err());
        let mut bad = vec![0u8; 15];
        assert!(decrypt_aes_in_place(&mut bad, &[0u8; 16]).is_err());
        let mut aligned = vec![0u8; 16];
        assert!(decrypt_aes_in_place(&mut aligned, &[0u8; 12]).is_err());
    }
}
