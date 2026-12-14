//! RAOP crypto: Apple-Challenge signing, rsaaeskey (RSA-OAEP/SHA-1) and the
//! per-packet AES-128-CBC used for audio (IV reset per packet, tail left clear).

use aes::Aes128;
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::{Oaep, Pkcs1v15Sign, PrivateKey, PublicKey};
use std::net::IpAddr;

const KEY_PEM: &str = include_str!("../keys/airport_express.pem");

/// Base64 that accepts input with or without `=` padding (Apple omits it).
const B64_LENIENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);
/// Base64 without padding, the form Apple-Response uses.
const B64_NOPAD: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_encode_padding(false),
);

pub fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    B64_LENIENT.decode(clean.trim_end_matches('=')).map_err(|e| format!("base64: {e}"))
}

pub fn b64_encode_nopad(b: &[u8]) -> String {
    B64_NOPAD.encode(b)
}

pub struct RaopCrypto {
    key: PrivateKey,
}

impl RaopCrypto {
    pub fn new() -> Result<Self, String> {
        // The PEM uses 76-column lines, which the strict PEM reader rejects:
        // decode the base64 body ourselves and load the DER.
        let body: String = KEY_PEM.lines().filter(|l| !l.starts_with("-----")).collect();
        let der = b64_decode(&body)?;
        let key = PrivateKey::from_pkcs1_der(&der).map_err(|e| format!("airport key: {e}"))?;
        Ok(Self { key })
    }

    pub fn public_key(&self) -> PublicKey {
        self.key.as_ref().clone()
    }

    /// Bytes that get signed for an Apple-Challenge: challenge || local IP || MAC,
    /// zero-padded to at least 32 bytes.
    pub fn challenge_message(challenge: &[u8], local_ip: IpAddr, mac: [u8; 6]) -> Vec<u8> {
        let mut msg = challenge.to_vec();
        match local_ip {
            IpAddr::V4(v4) => msg.extend_from_slice(&v4.octets()),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => msg.extend_from_slice(&v4.octets()),
                None => msg.extend_from_slice(&v6.octets()),
            },
        }
        msg.extend_from_slice(&mac);
        if msg.len() < 32 {
            msg.resize(32, 0);
        }
        msg
    }

    /// Value for the `Apple-Response` header.
    pub fn challenge_response(
        &self,
        challenge_b64: &str,
        local_ip: IpAddr,
        mac: [u8; 6],
    ) -> Result<String, String> {
        let challenge = b64_decode(challenge_b64)?;
        let msg = Self::challenge_message(&challenge, local_ip, mac);
        let sig = self
            .key
            .sign(Pkcs1v15Sign::new_unprefixed(), &msg)
            .map_err(|e| format!("rsa sign: {e}"))?;
        Ok(b64_encode_nopad(&sig))
    }

    /// Decrypt the session AES key from SDP `a=rsaaeskey:`.
    pub fn decrypt_aes_key(&self, rsaaeskey_b64: &str) -> Result<[u8; 16], String> {
        let ct = b64_decode(rsaaeskey_b64)?;
        let pt = self
            .key
            .decrypt(Oaep::<sha1::Sha1>::new(), &ct)
            .map_err(|e| format!("rsa oaep: {e}"))?;
        pt.as_slice()
            .try_into()
            .map_err(|_| format!("aes key has {} bytes, expected 16", pt.len()))
    }
}

/// AES-128-CBC as RAOP uses it: each packet starts again from the session IV,
/// only whole 16-byte blocks are encrypted, the remaining tail is plain.
pub struct PacketCipher {
    aes: Aes128,
    iv: [u8; 16],
}

impl PacketCipher {
    pub fn new(key: [u8; 16], iv: [u8; 16]) -> Self {
        Self { aes: Aes128::new(&key.into()), iv }
    }

    pub fn decrypt(&self, data: &mut [u8]) {
        let mut prev = self.iv;
        for chunk in data.chunks_exact_mut(16) {
            let ct: [u8; 16] = (&*chunk).try_into().unwrap();
            let mut block = aes::Block::from(ct);
            self.aes.decrypt_block(&mut block);
            for i in 0..16 {
                chunk[i] = block[i] ^ prev[i];
            }
            prev = ct;
        }
    }

    pub fn encrypt(&self, data: &mut [u8]) {
        let mut prev = self.iv;
        for chunk in data.chunks_exact_mut(16) {
            let mut x = [0u8; 16];
            for i in 0..16 {
                x[i] = chunk[i] ^ prev[i];
            }
            let mut block = aes::Block::from(x);
            self.aes.encrypt_block(&mut block);
            chunk.copy_from_slice(&block);
            prev = chunk.try_into().unwrap();
        }
    }
}

/// Startup self-test, like Leonida's `crypto_selftest`: if this fails the
/// receiver must not start.
pub fn selftest(c: &RaopCrypto) -> Result<(), String> {
    // AES-128-CBC, NIST SP 800-38A F.2.1 first block.
    let key = hex16("2b7e151628aed2a6abf7158809cf4f3c");
    let iv = hex16("000102030405060708090a0b0c0d0e0f");
    let mut buf = hex16("6bc1bee22e409f96e93d7e117393172a").to_vec();
    buf.push(0xAB); // clear tail must survive untouched
    let pc = PacketCipher::new(key, iv);
    pc.encrypt(&mut buf);
    if buf[..16] != hex16("7649abac8119b246cee98e9b12e9197d") || buf[16] != 0xAB {
        return Err("AES-CBC test vector failed".into());
    }
    pc.decrypt(&mut buf);
    if buf[..16] != hex16("6bc1bee22e409f96e93d7e117393172a") {
        return Err("AES-CBC round trip failed".into());
    }
    // RSA: sign a challenge and verify with the public key; OAEP round trip.
    let msg = RaopCrypto::challenge_message(&[7u8; 16], "192.168.1.2".parse().unwrap(), [1, 2, 3, 4, 5, 6]);
    let sig = c.key.sign(Pkcs1v15Sign::new_unprefixed(), &msg).map_err(|e| e.to_string())?;
    c.public_key()
        .verify(Pkcs1v15Sign::new_unprefixed(), &msg, &sig)
        .map_err(|e| format!("RSA verify failed: {e}"))?;
    let ct = c
        .public_key()
        .encrypt(&mut getrandom::SysRng, Oaep::<sha1::Sha1>::new(), &key)
        .map_err(|e| format!("OAEP encrypt: {e}"))?;
    if c.decrypt_aes_key(&base64::engine::general_purpose::STANDARD.encode(ct))? != key {
        return Err("RSA-OAEP round trip failed".into());
    }
    Ok(())
}

fn hex16(s: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn selftest_passes() {
        let c = super::RaopCrypto::new().unwrap();
        super::selftest(&c).unwrap();
    }
}
