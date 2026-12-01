//! SHA-256 digest

use std::path::Path;

use sha2::{Digest as _, Sha256};

/// A digest value in text form. The text may be a hex string
/// or may be prefixed with a scheme (e.g. `sha256:...`).
///
/// The type does not validate that the value conforms to any
/// specific digest format, but it does guarantee that the value
/// is restricted to the expected character set.
#[derive(Debug)]
pub struct Digest {
    repr: String,
}

impl TryFrom<String> for Digest {
    type Error = anyhow::Error;

    fn try_from(value: String) -> anyhow::Result<Self> {
        fn is_alpha(candidate: &str) -> bool {
            candidate.chars().all(|c| c.is_alphanumeric())
        }

        let is_digest = match value.split_once(':') {
            Some((scheme, rest)) => is_alpha(scheme) && is_alpha(rest),
            None => is_alpha(&value),
        };
        if is_digest {
            Ok(Self { repr: value })
        } else {
            Err(anyhow::anyhow!("Invalid digest {value}"))
        }
    }
}

impl TryFrom<&str> for Digest {
    type Error = anyhow::Error;

    fn try_from(value: &str) -> anyhow::Result<Self> {
        value.to_string().try_into()
    }
}

impl TryFrom<&String> for Digest {
    type Error = anyhow::Error;

    fn try_from(value: &String) -> anyhow::Result<Self> {
        value.to_string().try_into()
    }
}

impl std::fmt::Display for Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.repr)
    }
}

impl PartialEq<Self> for Digest {
    fn eq(&self, other: &Self) -> bool {
        self.repr == other.repr
    }
}

impl PartialEq<String> for Digest {
    fn eq(&self, other: &String) -> bool {
        &self.repr == other
    }
}

impl PartialEq<&Digest> for String {
    fn eq(&self, other: &&Digest) -> bool {
        self == &other.repr
    }
}

impl AsRef<str> for Digest {
    fn as_ref(&self) -> &str {
        &self.repr
    }
}

impl From<Digest> for String {
    fn from(value: Digest) -> Self {
        value.repr
    }
}

impl Digest {
    /// A form of the digest which is safe to append to an operating system directory path
    #[cfg(windows)]
    pub fn safe_name(&self) -> impl AsRef<str> {
        self.repr.replace(':', "_")
    }

    /// A form of the digest which is safe to append to an operating system directory path
    #[cfg(not(windows))]
    pub fn safe_name(&self) -> impl AsRef<str> {
        &self.repr
    }
}

/// Return the hex SHA-256 digest of the given bytes.
pub fn hex_digest_from_bytes(bytes: impl AsRef<[u8]>) -> String {
    let digest = Sha256::digest(bytes);
    format!("{digest:x}")
}

/// Return the SHA-256 digest of the given bytes.
pub fn digest_from_bytes(bytes: impl AsRef<[u8]>) -> Digest {
    // We can skip validation because `hex_digit_from_bytes` is safe
    Digest {
        repr: format!("sha256:{}", hex_digest_from_bytes(bytes)),
    }
}

/// Return the SHA-256 digest of the given bytes.
pub fn digest_from_bytes_unprefixed(bytes: impl AsRef<[u8]>) -> Digest {
    // We can skip validation because `hex_digit_from_bytes` is safe
    Digest {
        repr: hex_digest_from_bytes(bytes),
    }
}

/// Return the hex SHA-256 digest of the given file.
pub fn hex_digest_from_file(path: impl AsRef<Path>) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    let digest = hasher.finalize();
    Ok(format!("{digest:x}"))
}
/// Return the SHA-256 digest of the given file.
pub fn digest_from_file(path: impl AsRef<Path>) -> std::io::Result<Digest> {
    // We can skip validation because `hex_digit_from_bytes` is safe
    Ok(Digest {
        repr: format!("sha256:{}", hex_digest_from_file(path)?),
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn test_hex_digest_from_bytes() {
        let hex = hex_digest_from_bytes("spin");
        assert_eq!(
            hex,
            "a5a2729ffa0eeacc15323a9168807c72d18d1cb375dbde899c44d6803dad2b19"
        );
        let digest = digest_from_bytes("spin");
        assert_eq!(
            digest.as_ref(),
            "sha256:a5a2729ffa0eeacc15323a9168807c72d18d1cb375dbde899c44d6803dad2b19"
        );
        let digest = digest_from_bytes_unprefixed("spin");
        assert_eq!(
            digest.as_ref(),
            "a5a2729ffa0eeacc15323a9168807c72d18d1cb375dbde899c44d6803dad2b19"
        );
    }

    #[test]
    fn test_hex_digest_from_file() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        write!(&mut f, "spin").unwrap();
        let hex = hex_digest_from_file(f.path()).unwrap();
        assert_eq!(
            hex,
            "a5a2729ffa0eeacc15323a9168807c72d18d1cb375dbde899c44d6803dad2b19"
        );
        let digest = digest_from_file(f.path()).unwrap();
        assert_eq!(
            digest.as_ref(),
            "sha256:a5a2729ffa0eeacc15323a9168807c72d18d1cb375dbde899c44d6803dad2b19"
        );
    }

    #[test]
    fn test_digest_cannot_contain_eeeevil_characters() {
        Digest::try_from("12345abcd").expect("alphanumeric should be valid for digest");
        Digest::try_from("sha123:12345abcd")
            .expect("schemed alphanumeric should be valid for digest");
        Digest::try_from("/crimes").expect_err("/ should be invalid for digest");
        Digest::try_from("sha/123:123456abcd").expect_err("/ should be invalid in scheme");
        Digest::try_from("sha123:123456/abcd").expect_err("/ should be invalid in value");
        Digest::try_from(".").expect_err(". should be invalid for digest");
        Digest::try_from("sha123:..").expect_err(".. should be invalid for digest");
        Digest::try_from("sha123:../crimes").expect_err(".. should be invalid for digest");
    }
}
