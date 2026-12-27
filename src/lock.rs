//! Drives with a password. The server checks it. Each computer keeps the secret of its local
//! copies only in a form that needs the password too.
use anyhow::{Result, bail};
use argon2::Argon2;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};

pub type Secret = [u8; 32];

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    getrandom::fill(&mut b).expect("the system gives random numbers");
    b
}
pub fn text(b: &[u8]) -> String {
    HEXLOWER.encode(b)
}
pub fn bytes<const N: usize>(t: &str) -> Option<[u8; N]> {
    HEXLOWER.decode(t.as_bytes()).ok()?.try_into().ok()
}

/// Slow on purpose: 19 MB of memory for each guess.
fn slow(password: &str, salt: &[u8; 16]) -> Secret {
    let mut out = [0; 32];
    Argon2::default().hash_password_into(password.as_bytes(), salt, &mut out).expect("the sizes are right");
    out
}

/// The lock of a drive, on the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    salt: String,
    hash: String,
    /// After this time, a computer must ask for the password again.
    pub minutes: u64,
}

impl Lock {
    pub fn new(password: &str, minutes: u64) -> Result<Self> {
        if password.chars().count() < 6 {
            bail!("the password needs 6 characters or more");
        }
        let salt = random();
        Ok(Lock { hash: text(blake3::hash(&slow(password, &salt)).as_bytes()), salt: text(&salt), minutes })
    }

    pub fn opens(&self, password: &str) -> bool {
        let (Some(salt), Some(hash)) = (bytes(&self.salt), bytes::<32>(&self.hash)) else { return false };
        // This compare takes the same time for all answers.
        blake3::hash(&slow(password, &salt)) == blake3::Hash::from_bytes(hash)
    }
}

/// The secret of the local copies, for use without the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vault {
    salt: String,
    data: String,
    pub minutes: u64,
}

impl Vault {
    pub fn new(password: &str, secret: &Secret, minutes: u64) -> Self {
        let (salt, nonce) = (random(), random::<24>());
        let mut data = nonce.to_vec();
        data.extend(XChaCha20Poly1305::new(&slow(password, &salt).into()).encrypt(&XNonce::from(nonce), secret.as_slice()).expect("it is short"));
        Vault { salt: text(&salt), data: text(&data), minutes }
    }

    pub fn open(&self, password: &str) -> Option<Secret> {
        let data = HEXLOWER.decode(self.data.as_bytes()).ok()?;
        let (nonce, body) = data.split_at_checked(24)?;
        let nonce: [u8; 24] = nonce.try_into().ok()?;
        XChaCha20Poly1305::new(&slow(password, &bytes(&self.salt)?).into()).decrypt(&XNonce::from(nonce), body).ok()?.try_into().ok()
    }
}

/// Makes guesses slow: after 5 wrong ones, each next one has to wait longer.
#[derive(Default)]
pub struct Guesses(u32, Option<std::time::Instant>);

impl Guesses {
    /// Counts one try before its result is known. So many at one time do not help.
    pub fn start(&mut self) -> Result<(), u64> {
        let wait = if self.0 < 5 { 0 } else { (10u64 << (self.0 - 5).min(7)).min(900) };
        let left = self.1.map_or(0, |t| wait.saturating_sub(t.elapsed().as_secs()));
        if left > 0 {
            return Err(left);
        }
        self.0 += 1;
        self.1 = Some(std::time::Instant::now());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_password_opens() {
        assert!(Lock::new("short", 5).is_err());
        let l = Lock::new("correct horse", 5).unwrap();
        assert!(l.opens("correct horse") && !l.opens("correct horsf") && !l.opens(""));
        let v = Vault::new("correct horse", &[7; 32], 5);
        assert_eq!(v.open("correct horse"), Some([7; 32]));
        assert_eq!(v.open("Correct horse"), None);
        assert!(!serde_json::to_string(&v).unwrap().contains(&text(&[7; 8])));
    }

    #[test]
    fn guesses_get_slow() {
        let mut g = Guesses::default();
        assert!((0..5).all(|_| g.start().is_ok()));
        assert_eq!(g.start(), Err(10));
    }
}
