//! Optional hardware-accelerated cryptography host imports (`lean:crypto/v1`).
//!
//! Exposes native `ring` (SHA-NI / AES-NI) and `aes`+`cbc` (AES-NI) primitives
//! directly over Wasm linear memory with caller-provided output buffers (zero
//! `cabi_realloc` round-trips). Guests built for `leptos_wasi` or `laravel-wasi`
//! can offload session cookie encryption (AES-256-GCM or Laravel-compatible
//! AES-256-CBC + HMAC-SHA256), CSRF MACs, and JWT verification to native CPU
//! instructions.

use aes::Aes256;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::{digest, hmac};
use wasmtime::{Caller, Linker, Result};

use crate::imports::{Host, addr};

/// Wasm import module name for host-accelerated cryptography.
pub(crate) const CRYPTO_MODULE: &str = "lean:crypto/v1";

/// Maximum input buffer size accepted by any `lean:crypto/v1` call (16 MiB).
const MAX_CRYPTO_INPUT: usize = 16 * 1024 * 1024;

/// Status codes returned by `lean:crypto/v1` imports.
pub(crate) const STATUS_OK: u32 = 0;
/// Key length is invalid for the algorithm.
pub(crate) const STATUS_BAD_KEY: u32 = 1;
/// Output buffer capacity is too small.
pub(crate) const STATUS_BUFFER_TOO_SMALL: u32 = 3;
/// Authentication tag, decryption, or PKCS#7 padding check failed.
pub(crate) const STATUS_AUTH_FAILED: u32 = 4;
/// Input exceeds [`MAX_CRYPTO_INPUT`].
pub(crate) const STATUS_INPUT_TOO_LARGE: u32 = 5;
/// Guest pointer/length is out of linear memory bounds.
pub(crate) const STATUS_OUT_OF_BOUNDS: u32 = 6;

const AES_256_KEY_LEN: usize = 32;
const GCM_NONCE_LEN: usize = 12;
const GCM_TAG_LEN: usize = 16;
const CBC_IV_LEN: usize = 16;
const CBC_BLOCK_LEN: usize = 16;
const SHA256_LEN: usize = 32;

type Aes256CbcEnc = cbc::Encryptor<Aes256>;
type Aes256CbcDec = cbc::Decryptor<Aes256>;

fn read_bytes(mem: &[u8], ptr: u32, len: usize) -> Option<&[u8]> {
    let start = addr(ptr);
    let end = start.checked_add(len)?;
    mem.get(start..end)
}

fn write_bytes(mem: &mut [u8], ptr: u32, data: &[u8]) -> bool {
    let start = addr(ptr);
    let Some(end) = start.checked_add(data.len()) else {
        return false;
    };
    let Some(dst) = mem.get_mut(start..end) else {
        return false;
    };
    dst.copy_from_slice(data);
    true
}

fn write_u32(mem: &mut [u8], ptr: u32, value: u32) -> bool {
    write_bytes(mem, ptr, &value.to_le_bytes())
}

/// Computes SHA-256 over `data`.
pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; SHA256_LEN] {
    let d = digest::digest(&digest::SHA256, data);
    let mut out = [0_u8; SHA256_LEN];
    out.copy_from_slice(d.as_ref());
    out
}

/// Computes HMAC-SHA256 over `data` using `key`.
pub(crate) fn hmac_sha256_bytes(key: &[u8], data: &[u8]) -> [u8; SHA256_LEN] {
    let signing_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&signing_key, data);
    let mut out = [0_u8; SHA256_LEN];
    out.copy_from_slice(tag.as_ref());
    out
}

/// Verifies HMAC-SHA256 in constant time.
pub(crate) fn hmac_sha256_verify_bytes(key: &[u8], data: &[u8], tag: &[u8]) -> bool {
    let verify_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::verify(&verify_key, data, tag).is_ok()
}

/// Encrypts `plaintext` with AES-256-GCM, returning `ciphertext || 16-byte tag`.
pub(crate) fn aes_256_gcm_seal_bytes(
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> std::result::Result<Vec<u8>, u32> {
    let unbound = UnboundKey::new(&AES_256_GCM, key).map_err(|_| STATUS_BAD_KEY)?;
    let sealing_key = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| STATUS_AUTH_FAILED)?;
    let mut in_out = Vec::with_capacity(plaintext.len() + GCM_TAG_LEN);
    in_out.extend_from_slice(plaintext);
    sealing_key
        .seal_in_place_append_tag(nonce, Aad::from(aad), &mut in_out)
        .map_err(|_| STATUS_AUTH_FAILED)?;
    Ok(in_out)
}

/// Decrypts `ciphertext || 16-byte tag` with AES-256-GCM.
pub(crate) fn aes_256_gcm_open_bytes(
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
) -> std::result::Result<Vec<u8>, u32> {
    if ciphertext_and_tag.len() < GCM_TAG_LEN {
        return Err(STATUS_AUTH_FAILED);
    }
    let unbound = UnboundKey::new(&AES_256_GCM, key).map_err(|_| STATUS_BAD_KEY)?;
    let opening_key = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| STATUS_AUTH_FAILED)?;
    let mut in_out = ciphertext_and_tag.to_vec();
    let plain_len = opening_key
        .open_in_place(nonce, Aad::from(aad), &mut in_out)
        .map_err(|_| STATUS_AUTH_FAILED)?
        .len();
    in_out.truncate(plain_len);
    Ok(in_out)
}

/// Encrypts `plaintext` with AES-256-CBC + PKCS#7 padding (Laravel `EncryptCookies`
/// compatible when paired with `hmac_sha256_bytes`).
pub(crate) fn aes_256_cbc_encrypt_bytes(
    key: &[u8],
    iv: &[u8],
    plaintext: &[u8],
) -> std::result::Result<Vec<u8>, u32> {
    let encryptor = Aes256CbcEnc::new_from_slices(key, iv).map_err(|_| STATUS_BAD_KEY)?;
    Ok(encryptor.encrypt_padded_vec_mut::<Pkcs7>(plaintext))
}

/// Decrypts `ciphertext` with AES-256-CBC + PKCS#7 unpadding.
pub(crate) fn aes_256_cbc_decrypt_bytes(
    key: &[u8],
    iv: &[u8],
    ciphertext: &[u8],
) -> std::result::Result<Vec<u8>, u32> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(CBC_BLOCK_LEN) {
        return Err(STATUS_AUTH_FAILED);
    }
    let decryptor = Aes256CbcDec::new_from_slices(key, iv).map_err(|_| STATUS_BAD_KEY)?;
    decryptor
        .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
        .map_err(|_| STATUS_AUTH_FAILED)
}

/// Registers all `lean:crypto/v1` host imports on `linker`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn add_to_linker(linker: &mut Linker<Host>) -> Result<()> {
    linker.func_wrap(
        CRYPTO_MODULE,
        "sha256",
        |mut cx: Caller<'_, Host>, data_ptr: u32, data_len: u32, out_ptr: u32| -> u32 {
            let len = addr(data_len);
            if len > MAX_CRYPTO_INPUT {
                return STATUS_INPUT_TOO_LARGE;
            }
            let Some(memory) = cx.data().memory else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let mem = memory.data_mut(&mut cx);
            let Some(data) = read_bytes(mem, data_ptr, len) else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let digest = sha256_bytes(data);
            if write_bytes(mem, out_ptr, &digest) {
                STATUS_OK
            } else {
                STATUS_OUT_OF_BOUNDS
            }
        },
    )?;

    linker.func_wrap(
        CRYPTO_MODULE,
        "hmac_sha256",
        |mut cx: Caller<'_, Host>,
         key_ptr: u32,
         key_len: u32,
         data_ptr: u32,
         data_len: u32,
         out_ptr: u32|
         -> u32 {
            let klen = addr(key_len);
            let dlen = addr(data_len);
            if klen > MAX_CRYPTO_INPUT || dlen > MAX_CRYPTO_INPUT {
                return STATUS_INPUT_TOO_LARGE;
            }
            let Some(memory) = cx.data().memory else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let mem = memory.data_mut(&mut cx);
            let (Some(key), Some(data)) = (
                read_bytes(mem, key_ptr, klen),
                read_bytes(mem, data_ptr, dlen),
            ) else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let tag = hmac_sha256_bytes(key, data);
            if write_bytes(mem, out_ptr, &tag) {
                STATUS_OK
            } else {
                STATUS_OUT_OF_BOUNDS
            }
        },
    )?;

    linker.func_wrap(
        CRYPTO_MODULE,
        "hmac_sha256_verify",
        |cx: Caller<'_, Host>,
         key_ptr: u32,
         key_len: u32,
         data_ptr: u32,
         data_len: u32,
         tag_ptr: u32,
         tag_len: u32|
         -> u32 {
            let klen = addr(key_len);
            let dlen = addr(data_len);
            let tlen = addr(tag_len);
            if klen > MAX_CRYPTO_INPUT || dlen > MAX_CRYPTO_INPUT || tlen > MAX_CRYPTO_INPUT {
                return STATUS_INPUT_TOO_LARGE;
            }
            let Some(memory) = cx.data().memory else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let mem = memory.data(&cx);
            let (Some(key), Some(data), Some(tag)) = (
                read_bytes(mem, key_ptr, klen),
                read_bytes(mem, data_ptr, dlen),
                read_bytes(mem, tag_ptr, tlen),
            ) else {
                return STATUS_OUT_OF_BOUNDS;
            };
            if hmac_sha256_verify_bytes(key, data, tag) {
                STATUS_OK
            } else {
                STATUS_AUTH_FAILED
            }
        },
    )?;

    linker.func_wrap(
        CRYPTO_MODULE,
        "aes_256_gcm_seal",
        |mut cx: Caller<'_, Host>,
         key_ptr: u32,
         nonce_ptr: u32,
         aad_ptr: u32,
         aad_len: u32,
         pt_ptr: u32,
         pt_len: u32,
         out_ptr: u32,
         out_cap: u32,
         out_len_ptr: u32|
         -> u32 {
            let alen = addr(aad_len);
            let plen = addr(pt_len);
            if alen > MAX_CRYPTO_INPUT || plen > MAX_CRYPTO_INPUT {
                return STATUS_INPUT_TOO_LARGE;
            }
            if addr(out_cap) < plen.saturating_add(GCM_TAG_LEN) {
                return STATUS_BUFFER_TOO_SMALL;
            }
            let Some(memory) = cx.data().memory else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let mem = memory.data_mut(&mut cx);
            let (Some(key), Some(nonce), Some(aad), Some(pt)) = (
                read_bytes(mem, key_ptr, AES_256_KEY_LEN),
                read_bytes(mem, nonce_ptr, GCM_NONCE_LEN),
                read_bytes(mem, aad_ptr, alen),
                read_bytes(mem, pt_ptr, plen),
            ) else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let sealed = match aes_256_gcm_seal_bytes(key, nonce, aad, pt) {
                Ok(bytes) => bytes,
                Err(code) => return code,
            };
            let Ok(written) = u32::try_from(sealed.len()) else {
                return STATUS_INPUT_TOO_LARGE;
            };
            if !write_bytes(mem, out_ptr, &sealed) || !write_u32(mem, out_len_ptr, written) {
                return STATUS_OUT_OF_BOUNDS;
            }
            STATUS_OK
        },
    )?;

    linker.func_wrap(
        CRYPTO_MODULE,
        "aes_256_gcm_open",
        |mut cx: Caller<'_, Host>,
         key_ptr: u32,
         nonce_ptr: u32,
         aad_ptr: u32,
         aad_len: u32,
         ct_ptr: u32,
         ct_len: u32,
         out_ptr: u32,
         out_cap: u32,
         out_len_ptr: u32|
         -> u32 {
            let alen = addr(aad_len);
            let clen = addr(ct_len);
            if alen > MAX_CRYPTO_INPUT || clen > MAX_CRYPTO_INPUT + GCM_TAG_LEN {
                return STATUS_INPUT_TOO_LARGE;
            }
            let Some(plain_len) = clen.checked_sub(GCM_TAG_LEN) else {
                return STATUS_AUTH_FAILED;
            };
            if addr(out_cap) < plain_len {
                return STATUS_BUFFER_TOO_SMALL;
            }
            let Some(memory) = cx.data().memory else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let mem = memory.data_mut(&mut cx);
            let (Some(key), Some(nonce), Some(aad), Some(ct)) = (
                read_bytes(mem, key_ptr, AES_256_KEY_LEN),
                read_bytes(mem, nonce_ptr, GCM_NONCE_LEN),
                read_bytes(mem, aad_ptr, alen),
                read_bytes(mem, ct_ptr, clen),
            ) else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let opened = match aes_256_gcm_open_bytes(key, nonce, aad, ct) {
                Ok(bytes) => bytes,
                Err(code) => return code,
            };
            let Ok(written) = u32::try_from(opened.len()) else {
                return STATUS_INPUT_TOO_LARGE;
            };
            if !write_bytes(mem, out_ptr, &opened) || !write_u32(mem, out_len_ptr, written) {
                return STATUS_OUT_OF_BOUNDS;
            }
            STATUS_OK
        },
    )?;

    linker.func_wrap(
        CRYPTO_MODULE,
        "aes_256_cbc_encrypt",
        |mut cx: Caller<'_, Host>,
         key_ptr: u32,
         iv_ptr: u32,
         pt_ptr: u32,
         pt_len: u32,
         out_ptr: u32,
         out_cap: u32,
         out_len_ptr: u32|
         -> u32 {
            let plen = addr(pt_len);
            if plen > MAX_CRYPTO_INPUT {
                return STATUS_INPUT_TOO_LARGE;
            }
            let padded_len = (plen / CBC_BLOCK_LEN + 1) * CBC_BLOCK_LEN;
            if addr(out_cap) < padded_len {
                return STATUS_BUFFER_TOO_SMALL;
            }
            let Some(memory) = cx.data().memory else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let mem = memory.data_mut(&mut cx);
            let (Some(key), Some(iv), Some(pt)) = (
                read_bytes(mem, key_ptr, AES_256_KEY_LEN),
                read_bytes(mem, iv_ptr, CBC_IV_LEN),
                read_bytes(mem, pt_ptr, plen),
            ) else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let encrypted = match aes_256_cbc_encrypt_bytes(key, iv, pt) {
                Ok(bytes) => bytes,
                Err(code) => return code,
            };
            let Ok(written) = u32::try_from(encrypted.len()) else {
                return STATUS_INPUT_TOO_LARGE;
            };
            if !write_bytes(mem, out_ptr, &encrypted) || !write_u32(mem, out_len_ptr, written) {
                return STATUS_OUT_OF_BOUNDS;
            }
            STATUS_OK
        },
    )?;

    linker.func_wrap(
        CRYPTO_MODULE,
        "aes_256_cbc_decrypt",
        |mut cx: Caller<'_, Host>,
         key_ptr: u32,
         iv_ptr: u32,
         ct_ptr: u32,
         ct_len: u32,
         out_ptr: u32,
         out_cap: u32,
         out_len_ptr: u32|
         -> u32 {
            let clen = addr(ct_len);
            if clen > MAX_CRYPTO_INPUT + CBC_BLOCK_LEN {
                return STATUS_INPUT_TOO_LARGE;
            }
            let Some(memory) = cx.data().memory else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let mem = memory.data_mut(&mut cx);
            let (Some(key), Some(iv), Some(ct)) = (
                read_bytes(mem, key_ptr, AES_256_KEY_LEN),
                read_bytes(mem, iv_ptr, CBC_IV_LEN),
                read_bytes(mem, ct_ptr, clen),
            ) else {
                return STATUS_OUT_OF_BOUNDS;
            };
            let decrypted = match aes_256_cbc_decrypt_bytes(key, iv, ct) {
                Ok(bytes) => bytes,
                Err(code) => return code,
            };
            if addr(out_cap) < decrypted.len() {
                return STATUS_BUFFER_TOO_SMALL;
            }
            let Ok(written) = u32::try_from(decrypted.len()) else {
                return STATUS_INPUT_TOO_LARGE;
            };
            if !write_bytes(mem, out_ptr, &decrypted) || !write_u32(mem, out_len_ptr, written) {
                return STATUS_OUT_OF_BOUNDS;
            }
            STATUS_OK
        },
    )?;

    // Legacy 6-arg CBC aliases kept for backward compatibility with earlier guests.
    linker.func_wrap(
        CRYPTO_MODULE,
        "aes256_cbc_encrypt",
        |mut cx: Caller<'_, Host>,
         key_ptr: u32,
         iv_ptr: u32,
         pt_ptr: u32,
         pt_len: u32,
         out_ptr: u32,
         out_cap: u32|
         -> i32 {
            let plen = addr(pt_len);
            if plen > MAX_CRYPTO_INPUT {
                return -1;
            }
            let Some(memory) = cx.data().memory else {
                return -1;
            };
            let mem = memory.data_mut(&mut cx);
            let (Some(key), Some(iv), Some(pt)) = (
                read_bytes(mem, key_ptr, AES_256_KEY_LEN),
                read_bytes(mem, iv_ptr, CBC_IV_LEN),
                read_bytes(mem, pt_ptr, plen),
            ) else {
                return -1;
            };
            let Ok(ct) = aes_256_cbc_encrypt_bytes(key, iv, pt) else {
                return -1;
            };
            if ct.len() > addr(out_cap) || !write_bytes(mem, out_ptr, &ct) {
                return -1;
            }
            i32::try_from(ct.len()).unwrap_or(-1)
        },
    )?;

    linker.func_wrap(
        CRYPTO_MODULE,
        "aes256_cbc_decrypt",
        |mut cx: Caller<'_, Host>,
         key_ptr: u32,
         iv_ptr: u32,
         ct_ptr: u32,
         ct_len: u32,
         out_ptr: u32,
         out_cap: u32|
         -> i32 {
            let clen = addr(ct_len);
            if clen > MAX_CRYPTO_INPUT {
                return -1;
            }
            let Some(memory) = cx.data().memory else {
                return -1;
            };
            let mem = memory.data_mut(&mut cx);
            let (Some(key), Some(iv), Some(ct)) = (
                read_bytes(mem, key_ptr, AES_256_KEY_LEN),
                read_bytes(mem, iv_ptr, CBC_IV_LEN),
                read_bytes(mem, ct_ptr, clen),
            ) else {
                return -1;
            };
            let Ok(pt) = aes_256_cbc_decrypt_bytes(key, iv, ct) else {
                return -1;
            };
            if pt.len() > addr(out_cap) || !write_bytes(mem, out_ptr, &pt) {
                return -1;
            }
            i32::try_from(pt.len()).unwrap_or(-1)
        },
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vector() {
        let digest = sha256_bytes(b"abc");
        let expected = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ];
        assert_eq!(digest, expected);
    }

    #[test]
    fn hmac_sha256_sign_and_constant_time_verify() {
        let key = b"super-secret-session-key";
        let msg = b"session-id=42";
        let mut tag = hmac_sha256_bytes(key, msg);
        assert!(hmac_sha256_verify_bytes(key, msg, &tag));
        tag[0] ^= 0x01;
        assert!(!hmac_sha256_verify_bytes(key, msg, &tag));
        assert!(!hmac_sha256_verify_bytes(
            key,
            b"tampered",
            &hmac_sha256_bytes(key, msg)
        ));
    }

    #[test]
    fn aes_256_gcm_roundtrip_and_tamper_rejection() {
        let key = [0x42_u8; 32];
        let nonce = [0x11_u8; 12];
        let aad = b"cookie:session";
        let pt = b"{\"user_id\":123,\"role\":\"admin\"}";

        let mut ct = aes_256_gcm_seal_bytes(&key, &nonce, aad, pt).expect("seal");
        let opened = aes_256_gcm_open_bytes(&key, &nonce, aad, &ct).expect("open");
        assert_eq!(opened, pt);

        // Wrong AAD must fail.
        assert_eq!(
            aes_256_gcm_open_bytes(&key, &nonce, b"wrong-aad", &ct),
            Err(STATUS_AUTH_FAILED)
        );
        // Tampered ciphertext must fail.
        ct[0] ^= 0xff;
        assert_eq!(
            aes_256_gcm_open_bytes(&key, &nonce, aad, &ct),
            Err(STATUS_AUTH_FAILED)
        );
    }

    #[test]
    fn aes_256_cbc_roundtrip_and_bad_padding_rejection() {
        let key = [0x24_u8; 32];
        let iv = [0x99_u8; 16];
        for pt in [
            b"".as_slice(),
            b"a",
            b"0123456789abcdef",
            b"laravel-session-payload",
        ] {
            let ct = aes_256_cbc_encrypt_bytes(&key, &iv, pt).expect("encrypt");
            assert_eq!(ct.len() % 16, 0);
            let dec = aes_256_cbc_decrypt_bytes(&key, &iv, &ct).expect("decrypt");
            assert_eq!(dec, pt);
        }
        // Non-block-aligned ciphertext must fail cleanly.
        assert_eq!(
            aes_256_cbc_decrypt_bytes(&key, &iv, &[0_u8; 15]),
            Err(STATUS_AUTH_FAILED)
        );
    }
}
