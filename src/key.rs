//! The secret a person's devices share, shown as eight groups of four letters and digits.

use chacha20poly1305::aead::KeyInit;
use chacha20poly1305::{ChaCha20Poly1305, Key};
use sha2::{Digest, Sha256};

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SyncKey([u8; 20]);

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

impl SyncKey {
    pub fn generate() -> Result<Self, String> {
        let mut bytes = [0u8; 20];
        getrandom::fill(&mut bytes).map_err(|e| format!("No randomness: {e}"))?;
        Ok(Self(bytes))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let (mut bits, mut count, mut bytes) = (0u64, 0, Vec::with_capacity(20));
        for ch in text.chars().filter(char::is_ascii_alphanumeric) {
            let ch = match ch.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                other => other,
            };
            let value = ALPHABET.iter().position(|&a| a as char == ch).ok_or("That isn't a sync key.")?;
            bits = (bits << 5) | value as u64;
            count += 5;
            if count >= 8 {
                count -= 8;
                bytes.push((bits >> count) as u8);
                bits &= (1 << count) - 1;
            }
        }
        let bytes =
            bytes.try_into().map_err(|_| "That sync key is too short or too long. It has 32 letters and digits.")?;
        Ok(Self(bytes))
    }

    pub fn display(&self) -> String {
        let (mut letters, mut bits, mut count) = (String::new(), 0u64, 0);
        for &byte in &self.0 {
            bits = (bits << 8) | byte as u64;
            count += 8;
            while count >= 5 {
                count -= 5;
                letters.push(ALPHABET[((bits >> count) & 31) as usize] as char);
            }
            bits &= (1 << count) - 1;
        }
        let groups: Vec<&str> = (0..letters.len()).step_by(4).map(|at| &letters[at..at + 4]).collect();
        groups.join("-")
    }

    /// A short public name for the devices sharing this key, hashed with `salt`. Announced with a
    /// new salt each time, so it can't be linked across networks or hours.
    pub fn tag(&self, salt: &str) -> String {
        let digest = Sha256::new()
            .chain_update(b"openboard device sync group")
            .chain_update(self.0)
            .chain_update(salt.as_bytes())
            .finalize();
        digest[..8].iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn session_key(&self, label: &[u8], client: &[u8], server: &[u8]) -> ChaCha20Poly1305 {
        let digest =
            Sha256::new().chain_update(label).chain_update(self.0).chain_update(client).chain_update(server).finalize();
        ChaCha20Poly1305::new(Key::from_slice(&digest))
    }
}
