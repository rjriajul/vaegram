//! The key agreement of a call and the checks Telegram asks of both sides:
//! <https://core.telegram.org/api/end-to-end/video-calls#key-generation>.

use num_bigint::BigUint;

use crate::crypto::{prime, random, sha1, sha256, to_be_padded};
use crate::errors::{Error, Result};

pub(super) fn check(ok: bool, what: &'static str) -> Result<()> {
    if ok { Ok(()) } else { Err(Error::Security(what)) }
}

/// The prime and generator from `messages.getDhConfig`, checked.
pub(super) struct Group {
    g: BigUint,
    p: BigUint,
}

impl Group {
    /// Takes only the safe prime Telegram is known to use, as the auth key exchange does, and a `g` that generates its
    /// subgroup of prime order.
    pub(super) fn check(g: i32, p: &[u8]) -> Result<Group> {
        let p = BigUint::from_bytes_be(p);
        check(p == prime::dh_prime(), "the call's prime isn't Telegram's known safe prime")?;
        check((2..=7).contains(&g), "the call's g is out of range")?;
        check(prime::generates_subgroup(g, &p), "the call's g doesn't generate the prime-order subgroup")?;
        Ok(Group { g: BigUint::from(g as u32), p })
    }
}

/// `2^(2048-64) < x < p - 2^(2048-64)`, which also gives `1 < x < p - 1`.
fn check_range(x: &BigUint, p: &BigUint, what: &'static str) -> Result<()> {
    let margin = BigUint::from(1u8) << (2048 - 64);
    check(*x > margin && *x < p - &margin, what)
}

/// This side's half of the key: its secret exponent, and `g` to the power of it for the other side.
pub(super) struct Half {
    secret: BigUint,
    p: BigUint,
    public: [u8; 256],
}

impl Half {
    pub(super) fn new(Group { g, p }: Group) -> Result<Half> {
        let one = BigUint::from(1u8);
        let top = &p - &one;
        // 1 < secret < p - 1; about one draw in four is too big.
        let secret = loop {
            let secret = BigUint::from_bytes_be(&random::<256>());
            if secret > one && secret < top {
                break secret;
            }
        };
        let public = g.modpow(&secret, &p);
        check_range(&public, &p, "this side's half of the call's key is out of the safe range")?;
        Ok(Half { secret, public: to_be_padded(&public), p })
    }

    /// `g_a` of the caller, `g_b` of the callee.
    pub(super) fn public(&self) -> &[u8; 256] {
        &self.public
    }

    /// The key both sides get, from the other side's `public`.
    pub(super) fn agree(&self, theirs: &[u8]) -> Result<[u8; 256]> {
        let theirs = BigUint::from_bytes_be(theirs);
        check_range(&theirs, &self.p, "the other side's half of the call's key is out of the safe range")?;
        Ok(to_be_padded(&theirs.modpow(&self.secret, &self.p)))
    }
}

/// Whether `g_a` is the one the caller committed to when the call came in.
pub(super) fn check_commitment(g_a: &[u8], g_a_hash: &[u8]) -> Result<()> {
    check(same(&sha256(&[g_a]), g_a_hash), "the caller's g_a doesn't match its hash")
}

/// The lower 64 bits of the key's SHA1.
pub(super) fn fingerprint(key: &[u8; 256]) -> i64 {
    let hash = sha1(&[key]);
    i64::from_le_bytes(std::array::from_fn(|i| hash[12 + i]))
}

/// Compares in time that depends on the lengths alone, not on where the bytes first differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |differ, (x, y)| differ | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn half() -> Half {
        Half::new(Group::check(3, &prime::dh_prime().to_bytes_be()).unwrap()).unwrap()
    }

    #[test]
    fn both_halves_give_one_key() {
        let (a, b) = (half(), half());
        let key = a.agree(b.public()).unwrap();
        assert_eq!(key, b.agree(a.public()).unwrap());
        assert_ne!(key, half().agree(a.public()).unwrap());
    }

    // Computed apart from this code, with Python's hashlib.
    #[test]
    fn a_known_key_has_a_known_fingerprint() {
        assert_eq!(fingerprint(&std::array::from_fn(|i| i as u8)), -3_972_359_982_579_920_590);
    }

    #[test]
    fn only_telegrams_prime_and_its_generators_pass() {
        let p = prime::dh_prime().to_bytes_be();
        for g in [3, 4, 7] {
            assert!(Group::check(g, &p).is_ok(), "g = {g}");
        }
        // 2, 5 and 6 are in range, but no residues of this prime.
        for g in [-3, 0, 1, 2, 5, 6, 8] {
            assert!(matches!(Group::check(g, &p), Err(Error::Security(_))), "g = {g}");
        }
        let mut other = p.clone();
        other[255] ^= 2;
        for p in [&other[..], &p[1..], &[23], &[]] {
            assert!(matches!(Group::check(3, p), Err(Error::Security(_))));
        }
    }

    #[test]
    fn halves_out_of_the_safe_range_are_refused() {
        let (half, p, one) = (half(), prime::dh_prime(), BigUint::from(1u8));
        let margin: BigUint = BigUint::from(1u8) << (2048 - 64);
        let bad = [BigUint::from(0u8), one.clone(), margin.clone(), &p - &margin, &p - &one, p.clone(), &p + &margin];
        for x in bad {
            assert!(matches!(half.agree(&x.to_bytes_be()), Err(Error::Security(_))), "{x}");
        }
        assert!(half.agree(&(&margin + &one).to_bytes_be()).is_ok());
        assert!(half.agree(&(&p - &margin - &one).to_bytes_be()).is_ok());
    }

    #[test]
    fn a_commitment_holds_for_its_value_alone() {
        let hash = sha256(&[b"g_a"]);
        assert!(check_commitment(b"g_a", &hash).is_ok());
        let bad: [(&[u8], &[u8]); 3] = [(b"g_b", &hash), (b"g_a", &hash[..31]), (b"g_a", &[])];
        for (g_a, hash) in bad {
            assert!(matches!(check_commitment(g_a, hash), Err(Error::Security(_))));
        }
    }
}
