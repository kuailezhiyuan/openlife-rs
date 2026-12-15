//! CarLife 4.1 `CONTENT_ENCRYPTION` (RSA-2048 key exchange + AES-ECB PKCS#7).
use aes::cipher::{generic_array::GenericArray, BlockDecrypt, BlockEncrypt, KeyInit};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use rsa::{pkcs8::EncodePublicKey, Pkcs1v15Encrypt, RsaPrivateKey};

#[derive(Clone)]
enum AesSchedule {
    Aes128(aes::Aes128),
    Aes192(aes::Aes192),
    Aes256(aes::Aes256),
}

/// AES-128/192/256 ECB content cipher with PKCS#7 padding.
#[derive(Clone)]
pub struct ContentCipher {
    schedule: AesSchedule,
    bits: usize,
}

impl std::fmt::Debug for ContentCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentCipher")
            .field("bits", &self.bits)
            .finish()
    }
}

impl ContentCipher {
    pub fn new(key: Vec<u8>) -> Result<Self, &'static str> {
        let bits = key.len() * 8;
        let schedule = match key.len() {
            16 => {
                AesSchedule::Aes128(aes::Aes128::new_from_slice(&key).expect("validated 16B key"))
            }
            24 => {
                AesSchedule::Aes192(aes::Aes192::new_from_slice(&key).expect("validated 24B key"))
            }
            32 => {
                AesSchedule::Aes256(aes::Aes256::new_from_slice(&key).expect("validated 32B key"))
            }
            _ => return Err("invalid AES key length"),
        };
        Ok(Self { schedule, bits })
    }

    pub fn encrypt(&self, plaintext: &[u8]) -> Vec<u8> {
        if plaintext.is_empty() {
            return Vec::new();
        }
        let mut data = plaintext.to_vec();
        let pad = 16 - (data.len() % 16);
        data.extend(std::iter::repeat_n(pad as u8, pad));
        self.apply(&mut data, true);
        data
    }

    pub fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>, &'static str> {
        if ciphertext.is_empty() {
            return Ok(Vec::new());
        }
        let mut data = ciphertext.to_vec();
        self.decrypt_in_place(&mut data)?;
        Ok(data)
    }

    pub fn decrypt_in_place(&self, data: &mut Vec<u8>) -> Result<(), &'static str> {
        if data.is_empty() {
            return Ok(());
        }
        if !data.len().is_multiple_of(16) {
            return Err("AES body not block aligned");
        }
        self.apply(data, false);
        let pad = *data.last().ok_or("missing AES padding")? as usize;
        if pad == 0
            || pad > 16
            || pad > data.len()
            || !data[data.len() - pad..].iter().all(|&b| b as usize == pad)
        {
            return Err("invalid AES padding");
        }
        data.truncate(data.len() - pad);
        Ok(())
    }

    fn apply(&self, data: &mut [u8], encrypt: bool) {
        macro_rules! run_cipher {
            ($cipher:expr) => {{
                let mut blocks = [GenericArray::default(); 8];
                let mut rest = data;
                while rest.len() >= 16 * 8 {
                    let (head, tail) = rest.split_at_mut(16 * 8);
                    for (dst, src) in blocks.iter_mut().zip(head.chunks_exact(16)) {
                        dst.copy_from_slice(src);
                    }
                    if encrypt {
                        $cipher.encrypt_blocks(&mut blocks);
                    } else {
                        $cipher.decrypt_blocks(&mut blocks);
                    }
                    for (dst, src) in head.chunks_exact_mut(16).zip(blocks.iter()) {
                        dst.copy_from_slice(src);
                    }
                    rest = tail;
                }
                for block in rest.chunks_exact_mut(16) {
                    let block = GenericArray::from_mut_slice(block);
                    if encrypt {
                        $cipher.encrypt_block(block);
                    } else {
                        $cipher.decrypt_block(block);
                    }
                }
            }};
        }
        match &self.schedule {
            AesSchedule::Aes128(c) => run_cipher!(c),
            AesSchedule::Aes192(c) => run_cipher!(c),
            AesSchedule::Aes256(c) => run_cipher!(c),
        }
    }
}

/// Ephemeral RSA-2048 keypair for `MSG_CMD_MD_RSA_KEY_REQUEST` / `MSG_CMD_MD_AES_SEED`.
#[derive(Clone)]
pub struct RsaKeyExchange {
    private_key: RsaPrivateKey,
}

impl RsaKeyExchange {
    pub fn generate<R: rand::CryptoRng + rand::RngCore>(
        rng: &mut R,
    ) -> Result<(Self, String), &'static str> {
        let private_key =
            RsaPrivateKey::new(rng, 2048).map_err(|_| "RSA-2048 key generation failed")?;
        let der = private_key
            .to_public_key()
            .to_public_key_der()
            .map_err(|_| "RSA public key encoding failed")?;
        let encoded = BASE64.encode(der.as_bytes());
        Ok((Self { private_key }, encoded))
    }

    pub fn decrypt_seed(&self, base64_ciphertext: &str) -> Result<ContentCipher, &'static str> {
        let encrypted = BASE64
            .decode(base64_ciphertext)
            .map_err(|_| "invalid base64 AES seed")?;
        let seed = self
            .private_key
            .decrypt(Pkcs1v15Encrypt, &encrypted)
            .map_err(|_| "RSA AES seed decryption failed")?;
        ContentCipher::new(seed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::RsaPublicKey;

    #[test]
    fn aes_round_trips_128_192_256_and_empty() {
        for key_len in [16, 24, 32] {
            let cipher = ContentCipher::new(vec![0x5a; key_len]).unwrap();
            assert_eq!(cipher.encrypt(&[]), Vec::<u8>::new());
            assert_eq!(cipher.decrypt(&[]).unwrap(), Vec::<u8>::new());
            for len in [1, 15, 16, 17, 64] {
                let plain: Vec<u8> = (0..len).map(|i| i as u8).collect();
                let encrypted = cipher.encrypt(&plain);
                assert_ne!(encrypted, plain);
                assert_eq!(encrypted.len() % 16, 0);
                assert_eq!(cipher.decrypt(&encrypted).unwrap(), plain);
            }
        }
        assert!(ContentCipher::new(vec![0; 15]).is_err());
    }

    #[test]
    fn rsa_key_exchange_round_trips_aes_seed() {
        use rsa::pkcs8::DecodePublicKey;
        let mut rng = rand::thread_rng();
        let (exchange, pub_b64) = RsaKeyExchange::generate(&mut rng).unwrap();
        let der = BASE64.decode(&pub_b64).unwrap();
        let pub_key = RsaPublicKey::from_public_key_der(&der).unwrap();
        let seed = [0x2a; 16];
        let encrypted = pub_key.encrypt(&mut rng, Pkcs1v15Encrypt, &seed).unwrap();
        let cipher = exchange.decrypt_seed(&BASE64.encode(encrypted)).unwrap();
        let ct = cipher.encrypt(b"hello carlife");
        assert_eq!(cipher.decrypt(&ct).unwrap(), b"hello carlife");
    }
}
