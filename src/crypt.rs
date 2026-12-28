//! Protects archives with a password.
//!
//! The data is encrypted with AES-256-GCM, which also notices every change. Its key is random and
//! different for each archive. The archive has this key too, but encrypted with another one that
//! Argon2id makes from the password. So a password can be replaced without encrypting all data
//! again.
//!
//! These are 80 bytes after the header, which are called the lock:
//!
//! | Lock | |
//! |---|---|
//! | 4 bytes | how much memory Argon2id needs, in KiB |
//! | 4 bytes | how many times it goes over the memory |
//! | 4 bytes | how many lanes it has |
//! | 4 bytes | 0 |
//! | 16 bytes | the salt |
//! | 48 bytes | the encrypted key of the data |
//!
//! AES-GCM must never encrypt two things with the same key and the same nonce. For the data, the
//! nonce is the number of the block in 8 bytes, and 4 bytes of 0. For the index, it is 8 bytes of
//! 0, and 4 bytes with the number 1. As each archive has its own key, this never repeats, and
//! blocks cannot change places. For the key itself the nonce is 0, because each salt gives another
//! key to encrypt it with.

use crate::error::{Error, Result, corrupt};
use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use argon2::{Algorithm, Argon2, Block, Params, Version};
use std::fmt;
use zeroize::{Zeroize, Zeroizing};

/// How much larger data gets when it is encrypted.
pub(crate) const TAG: usize = 16;
pub(crate) const LOCK: usize = 80;
/// The part of the lock before the encrypted key.
const OPEN_PART: usize = 32;

/// The most memory that Argon2id may go over in total, in KiB. This takes some seconds. Without
/// it, a small archive could keep the computer busy for years.
const MAX_WORK: u64 = 16 << 20;
const MAX_LANES: u32 = 64;

/// A password for an archive.
///
/// It is used exactly as it is, so upper and lower case, spaces and accents all matter. Its memory
/// is overwritten when it is no longer needed, and `{:?}` does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(Zeroizing<String>);

impl Password {
    /// Whether there is nothing in it. No archive can be made with such a password.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for Password {
    fn from(s: String) -> Self {
        Password(s.into())
    }
}

impl From<&str> for Password {
    fn from(s: &str) -> Self {
        s.to_owned().into()
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(..)")
    }
}

/// How much work it is to try a password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cost {
    /// In KiB.
    pub(crate) memory: u32,
    pub(crate) passes: u32,
    pub(crate) lanes: u32,
}

impl Cost {
    /// Four times the memory of the second recommendation in RFC 9106. The first one needs 2 GiB,
    /// which is too much for some computers.
    pub(crate) const DEFAULT: Cost = Cost {
        memory: 256 << 10,
        passes: 3,
        lanes: 4,
    };
}

/// What a nonce is for.
#[derive(Clone, Copy)]
pub(crate) enum Use {
    Block(u64),
    Index,
}

impl Use {
    fn nonce(self) -> [u8; 12] {
        let (number, kind) = match self {
            Use::Block(n) => (n, 0u32),
            Use::Index => (0, 1),
        };
        let mut nonce = [0; 12];
        nonce[..8].copy_from_slice(&number.to_le_bytes());
        nonce[8..].copy_from_slice(&kind.to_le_bytes());
        nonce
    }
}

/// Encrypts and decrypts the data of one archive.
pub(crate) struct Cipher(Aes256Gcm);

impl Cipher {
    fn new(key: &[u8; 32]) -> Self {
        Cipher(Aes256Gcm::new(<&Key<Aes256Gcm>>::from(key)))
    }

    /// Encrypts the data, which gets `TAG` bytes longer.
    pub(crate) fn seal(&self, what: Use, data: &mut Vec<u8>) -> Result<()> {
        self.seal_with(what, &[], data)
    }

    fn seal_with(&self, what: Use, also: &[u8], data: &mut Vec<u8>) -> Result<()> {
        // Otherwise the memory could double.
        data.reserve_exact(TAG);
        self.0
            .encrypt_in_place(&Nonce::from(what.nonce()), also, data)
            .map_err(|_| Error::InvalidInput("there is too much data to encrypt".into()))
    }

    /// The opposite of `seal`. If this gives an error, nothing was decrypted.
    pub(crate) fn open(&self, what: Use, data: &mut Vec<u8>) -> Result<()> {
        self.0
            .decrypt_in_place(&Nonce::from(what.nonce()), &[], data)
            .or_else(|_| corrupt("encrypted data was changed"))
    }
}

/// The key that comes from the password.
fn password_key(password: &Password, salt: &[u8], cost: Cost) -> Result<Cipher> {
    let failed =
        |e: argon2::Error| Error::InvalidInput(format!("the password cannot be used: {e}"));
    let params = Params::new(cost.memory, cost.passes, cost.lanes, Some(32)).map_err(failed)?;
    let count = params.block_count();
    let mut memory = Vec::new();
    memory
        .try_reserve_exact(count)
        .map_err(|_| Error::LimitExceeded("there is not enough memory to check the password"))?;
    memory.resize(count, Block::new());
    let mut key = Zeroizing::new([0; 32]);
    let result = Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into_with_memory(password.0.as_bytes(), salt, &mut *key, &mut memory);
    memory.iter_mut().for_each(|b| b.zeroize());
    result.map_err(failed)?;
    Ok(Cipher::new(&key))
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|e| Error::Io(e.into()))?;
    Ok(bytes)
}

/// Makes the lock of a new archive, and what encrypts its data.
pub(crate) fn lock(header: &[u8], password: &Password, cost: Cost) -> Result<([u8; LOCK], Cipher)> {
    if password.is_empty() {
        return Err(Error::InvalidInput("the password is empty".into()));
    }
    let mut lock = [0; LOCK];
    let numbers = [cost.memory, cost.passes, cost.lanes];
    for (to, n) in lock.as_chunks_mut::<4>().0.iter_mut().zip(numbers) {
        *to = n.to_le_bytes();
    }
    lock[16..OPEN_PART].copy_from_slice(&random::<16>()?);
    let key = Zeroizing::new(random::<32>()?);
    let mut sealed = Vec::with_capacity(32 + TAG);
    sealed.extend_from_slice(&*key);
    password_key(password, &lock[16..OPEN_PART], cost)?.seal_with(
        Use::Block(0),
        &[header, &lock[..OPEN_PART]].concat(),
        &mut sealed,
    )?;
    lock[OPEN_PART..].copy_from_slice(&sealed);
    Ok((lock, Cipher::new(&key)))
}

/// Gets what decrypts the data of an archive.
pub(crate) fn unlock(
    header: &[u8],
    lock: &[u8; LOCK],
    password: &Password,
    max_memory: u64,
) -> Result<Cipher> {
    let n = |i| u32::from_le_bytes(lock.as_chunks::<4>().0[i]);
    let cost = Cost {
        memory: n(0),
        passes: n(1),
        lanes: n(2),
    };
    if n(3) != 0
        || cost.passes == 0
        || !(1..=MAX_LANES).contains(&cost.lanes)
        || cost.memory < 8 * cost.lanes
    {
        return corrupt("its password settings are not possible");
    }
    if cost.memory as u64 * 1024 > max_memory {
        return Err(Error::LimitExceeded("the password needs too much memory"));
    }
    if cost.memory as u64 * cost.passes as u64 > MAX_WORK {
        return Err(Error::LimitExceeded("the password needs too much time"));
    }
    let outer = password_key(password, &lock[16..OPEN_PART], cost)?;
    let mut key = Zeroizing::new(lock[OPEN_PART..].to_vec());
    outer
        .0
        .decrypt_in_place(
            &Nonce::from(Use::Block(0).nonce()),
            &[header, &lock[..OPEN_PART]].concat(),
            &mut *key,
        )
        .map_err(|_| Error::WrongPassword)?;
    match key.first_chunk() {
        Some(key) => Ok(Cipher::new(key)),
        None => corrupt("its key is too short"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{FOOTER, HEADER};
    use crate::{Archive, ArchiveWriter, FileOptions, Limits, Profile, WriteOptions};
    use std::io::{Cursor, Read};

    /// Fast, so that many archives can be tried.
    const CHEAP: Cost = Cost {
        memory: 16,
        passes: 1,
        lanes: 1,
    };
    const BLOCK: usize = 1 << 16;

    fn file(n: usize) -> Vec<u8> {
        (0..BLOCK).map(|i| ((i * (n + 3)) >> 5) as u8).collect()
    }

    /// Four files with a block each.
    fn pack(profile: Profile, cost: Cost) -> Vec<u8> {
        let options = WriteOptions::default()
            .profile(profile)
            .block_size(BLOCK as u64)
            .password("Whiplash");
        let mut w = ArchiveWriter::with_cost(Vec::new(), &options, cost).unwrap();
        for n in 0..4 {
            let name = format!("Moonforge{n}");
            w.add_file(&name, &FileOptions::default(), &file(n)[..])
                .unwrap();
        }
        w.finish().unwrap()
    }

    fn open(data: &[u8], password: &str) -> Result<Archive> {
        let data = Cursor::new(data.to_vec());
        Archive::from_reader_with_password(data, &password.into(), Limits::default())
    }

    fn read(archive: &Archive, n: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        archive.read_entry(n)?.read_to_end(&mut out)?;
        Ok(out)
    }

    /// Makes the checksum at the end right again, as someone who changes an archive on purpose
    /// would.
    fn fix_footer(data: &mut [u8]) {
        let end = data.len() - 4;
        let mut all = data[..HEADER + LOCK].to_vec();
        all.extend_from_slice(&data[end + 4 - FOOTER..end]);
        let sum = (crate::hash::hash(&all) as u32).to_le_bytes();
        data[end..].copy_from_slice(&sum);
    }

    #[test]
    fn round_trips() {
        for profile in [Profile::Stored, Profile::Fast, Profile::Normal] {
            let archive = open(&pack(profile, CHEAP), "Whiplash").unwrap();
            assert!(archive.is_encrypted());
            for n in (0..4).rev() {
                assert!(read(&archive, n).unwrap() == file(n));
            }
        }
    }

    #[test]
    fn nothing_can_be_seen() {
        let data = pack(Profile::Stored, CHEAP);
        let contains = |what: &[u8]| data.windows(what.len()).any(|w| w == what);
        assert!(!contains(b"Moonforge") && !contains(b"Whiplash"));
        assert!((0..4).all(|n| !contains(&file(n)[1000..1016])));
        // The footer only says where the index is.
        let footer = &data[data.len() - FOOTER..];
        assert!(footer[16..FOOTER - 4].iter().all(|b| *b == 0));
        // The same files with the same password give something else each time.
        let again = pack(Profile::Stored, CHEAP);
        let start = HEADER + 16;
        let same = (start..data.len() - FOOTER).filter(|i| data[*i] == again[*i]);
        assert!(same.count() < data.len() / 100);
    }

    #[test]
    fn nonces_never_repeat() {
        let all = [
            Use::Block(0),
            Use::Block(1),
            Use::Block(1 << 32),
            Use::Block(u64::MAX),
            Use::Index,
        ];
        let nonces: std::collections::HashSet<_> = all.iter().map(|u| u.nonce()).collect();
        assert_eq!(nonces.len(), all.len());
    }

    #[test]
    fn wrong_passwords() {
        let data = pack(Profile::Fast, CHEAP);
        for p in ["", "whiplash", "Whiplash ", "Whiplas"] {
            assert!(matches!(open(&data, p), Err(Error::WrongPassword)), "{p}");
        }
        let none = Archive::from_reader(Cursor::new(data), Limits::default());
        assert!(matches!(none, Err(Error::PasswordNeeded)));
    }

    #[test]
    fn every_change_is_noticed() {
        let good = pack(Profile::Fast, CHEAP);
        let ends = good.len() - FOOTER;
        let step = (good.len() / 1500).max(1);
        let places = (0..HEADER + LOCK)
            .chain((HEADER + LOCK..ends).step_by(step))
            .chain(ends - 200..good.len());
        for at in places {
            let mut bad = good.clone();
            bad[at] ^= 1 << (at % 8);
            for fix in [false, true] {
                // A change of the checksum itself is undone by this.
                if fix && at >= good.len() - 4 {
                    continue;
                }
                if fix {
                    fix_footer(&mut bad);
                }
                let failed = match open(&bad, "Whiplash") {
                    Ok(a) => (0..4).any(|n| match read(&a, n) {
                        Ok(d) => {
                            assert!(d == file(n), "wrong data after a change at {at}");
                            false
                        }
                        Err(_) => true,
                    }),
                    Err(_) => true,
                };
                assert!(failed, "{at}");
            }
        }
    }

    #[test]
    fn damage_is_not_a_wrong_password() {
        let mut data = pack(Profile::Fast, CHEAP);
        data[HEADER + 40] ^= 1;
        assert!(matches!(open(&data, "Whiplash"), Err(Error::Corrupt(_))));
        fix_footer(&mut data);
        assert!(matches!(open(&data, "Whiplash"), Err(Error::WrongPassword)));
    }

    #[test]
    fn blocks_cannot_change_places() {
        let mut data = pack(Profile::Stored, CHEAP);
        let start = HEADER + LOCK;
        let size = BLOCK + TAG;
        data[start..start + 2 * size].rotate_left(size);
        let archive = open(&data, "Whiplash").unwrap();
        for n in 0..4 {
            assert_eq!(read(&archive, n).is_ok(), n >= 2, "{n}");
        }
    }

    #[test]
    fn expensive_passwords() {
        let good = pack(Profile::Fast, CHEAP);
        let with = |numbers: [u32; 4]| {
            let mut data = good.clone();
            for (i, n) in numbers.iter().enumerate() {
                data[HEADER + 4 * i..][..4].copy_from_slice(&n.to_le_bytes());
            }
            fix_footer(&mut data);
            open(&data, "Whiplash").err().unwrap()
        };
        for limit in [
            [u32::MAX, 1, 1, 0],
            [1 << 10, u32::MAX, 1, 0],
            [1 << 21, 9, 1, 0],
        ] {
            assert!(matches!(with(limit), Error::LimitExceeded(_)), "{limit:?}");
        }
        for wrong in [
            [0, 1, 1, 0],
            [16, 0, 1, 0],
            [16, 1, 0, 0],
            [16, 1, u32::MAX, 0],
            [16, 1, 3, 0],
            [16, 1, 1, 1],
        ] {
            assert!(matches!(with(wrong), Error::Corrupt(_)), "{wrong:?}");
        }
    }

    #[test]
    fn passwords_are_not_shown() {
        let options = WriteOptions::default().password("Calypso");
        assert!(!format!("{options:?}").contains("Calypso"));
        let empty = ArchiveWriter::new(Vec::new(), &options.password(""));
        assert!(matches!(empty.err(), Some(Error::InvalidInput(_))));
    }
}
