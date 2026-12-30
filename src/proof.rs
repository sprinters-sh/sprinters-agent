//! Proves that GitHub signed the token of the job without revealing the signature. With it, whoever sees the token could
//! act as the job, e.g. sign in to clouds, so it must never leave this VM.
//!
//! The signature is the e-th root of the padded hash of the token's content, modulo the public key of GitHub. Knowing such
//! a root can be proven as described by [Guillou and Quisquater](https://doi.org/10.1007/0-387-34799-2_16), made
//! non-interactive by [Fiat and Shamir](https://doi.org/10.1007/3-540-47721-7_12). `OpenPubkey` does the same with GitHub's
//! tokens. The console checks these proofs.

use crate::error::{Error, Result};
use aws_lc_rs::digest::{self, SHA256};
use num_bigint::BigUint;

/// Changes whenever the format does.
const DOMAIN: &[u8] = b"sprinters-rs256-proof-1";
/// The only exponent supported. The challenges must be smaller, and it must be prime, or proofs could be forged.
const EXPONENT: u32 = 65537;
/// Each round has a challenge of 16 bits, so that all of them together are one SHA-256 hash.
const ROUNDS: usize = 16;
/// What precedes the hash in a signature (RFC 8017, 9.2).
const SHA256_PREFIX: [u8; 19] =
    [0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20];

/// `purpose` is part of the proof, so that it can't be used for anything else.
///
/// `random` fills its argument with random bytes. They must never repeat, as two proofs with the same ones reveal the
/// signature.
pub fn prove(
    modulus: &[u8],
    content: &[u8],
    signature: &[u8],
    purpose: &[u8],
    mut random: impl FnMut(&mut [u8]) -> Result<()>,
) -> Result<Vec<u8>> {
    let size = modulus.len();
    if size < 256 {
        return Err(Error::new("the key is too short"));
    }
    let n = BigUint::from_bytes_be(modulus);
    let e = BigUint::from(EXPONENT);
    let signature = BigUint::from_bytes_be(signature);
    // Also makes sure that this is the right key: a proof with another one could reveal something about the signature
    if signature >= n || signature.modpow(&e, &n) != BigUint::from_bytes_be(&padded_hash(content, size)) {
        return Err(Error::new("the token isn't signed with this key"));
    }

    let mut secrets = Vec::with_capacity(ROUNDS);
    for _ in 0..ROUNDS {
        // Longer than the modulus, so that all remainders are equally likely
        let mut bytes = vec![0; size + 16];
        random(&mut bytes)?;
        secrets.push(BigUint::from_bytes_be(&bytes) % &n);
    }
    let commitments: Vec<_> = secrets.iter().map(|secret| to_bytes(&secret.modpow(&e, &n), size)).collect();
    let mut fields = vec![DOMAIN, modulus, purpose, content];
    fields.extend(commitments.iter().map(Vec::as_slice));
    let challenges = hash(&fields);

    let mut proof = challenges.to_vec();
    for (secret, challenge) in secrets.iter().zip(challenges.as_chunks::<2>().0) {
        let challenge = BigUint::from_bytes_be(challenge);
        proof.extend(to_bytes(&(secret * signature.modpow(&challenge, &n) % &n), size));
    }
    Ok(proof)
}

/// Each field is preceded by its length, so that no two lists of fields have the same hash.
fn hash(fields: &[&[u8]]) -> [u8; 32] {
    let mut hash = digest::Context::new(&SHA256);
    for field in fields {
        hash.update(&u32::try_from(field.len()).expect("fields are short").to_be_bytes());
        hash.update(field);
    }
    hash.finish().as_ref().try_into().expect("SHA-256 has 32 bytes")
}

fn padded_hash(content: &[u8], size: usize) -> Vec<u8> {
    let mut padded = vec![0xff; size - 32];
    padded[..2].copy_from_slice(&[0, 1]);
    padded[size - 52] = 0;
    padded[size - 51..].copy_from_slice(&SHA256_PREFIX);
    padded.extend(digest::digest(&SHA256, content).as_ref());
    padded
}

fn to_bytes(number: &BigUint, size: usize) -> Vec<u8> {
    let bytes = number.to_bytes_be();
    let mut padded = vec![0; size - bytes.len()];
    padded.extend(bytes);
    padded
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::Value;

    struct Token {
        modulus: Vec<u8>,
        content: String,
        signature: Vec<u8>,
    }

    fn token() -> Token {
        let json: Value = serde_json::from_str(include_str!("../tests/clients/job-token.json")).unwrap();
        let (content, signature) = json["token"].as_str().unwrap().rsplit_once('.').unwrap();
        let decode = |text: &str| URL_SAFE_NO_PAD.decode(text).unwrap();
        Token {
            modulus: decode(json["keys"][0]["n"].as_str().unwrap()),
            content: content.to_owned(),
            signature: decode(signature),
        }
    }

    /// Always the same bytes, but different ones in each round.
    fn predictable() -> impl FnMut(&mut [u8]) -> Result<()> {
        let mut round = 0;
        move |bytes| {
            for (i, chunk) in bytes.chunks_mut(32).enumerate() {
                let hash = digest::digest(&SHA256, format!("{round} {i}").as_bytes());
                chunk.copy_from_slice(&hash.as_ref()[..chunk.len()]);
            }
            round += 1;
            Ok(())
        }
    }

    /// The tests of the console check that it accepts exactly this proof.
    #[test]
    fn same_proof_as_in_the_test_of_the_console() {
        let Token { modulus, content, signature } = token();
        let proof = prove(&modulus, content.as_bytes(), &signature, b"purpose", predictable()).unwrap();
        assert_eq!(URL_SAFE_NO_PAD.encode(proof), include_str!("../tests/proof.txt").trim());
    }

    #[test]
    fn only_with_a_valid_signature() {
        let Token { mut modulus, content, mut signature } = token();
        assert!(prove(&modulus, b"other", &signature, b"", predictable()).is_err());
        assert!(prove(&modulus[..128], content.as_bytes(), &signature, b"", predictable()).is_err());
        signature[100] ^= 1;
        assert!(prove(&modulus, content.as_bytes(), &signature, b"", predictable()).is_err());
        signature[100] ^= 1;
        modulus[100] ^= 1;
        assert!(prove(&modulus, content.as_bytes(), &signature, b"", predictable()).is_err());
    }

    #[test]
    fn never_twice_the_same() {
        let Token { modulus, content, signature } = token();
        let new = || {
            prove(&modulus, content.as_bytes(), &signature, b"", |bytes| {
                aws_lc_rs::rand::fill(bytes).map_err(|_| Error::new("no random numbers"))
            })
        };
        let (one, other) = (new().unwrap(), new().unwrap());
        assert!(one.chunks(256).zip(other.chunks(256)).all(|(a, b)| a != b));
    }
}
