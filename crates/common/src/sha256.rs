//! SHA-256 digest

use std::{path::Path, sync::LazyLock};

use sha2::{Digest as _, Sha256};

/// A digest value in text form. The digest is in <scheme>:<value>
/// format as specified by https://specs.opencontainers.org/image-spec/descriptor/#digests.
///
/// The type does not validate that the value conforms to any
/// specific digest format, but it does guarantee that the value
/// is restricted to the expected character set.
#[derive(Debug)]
pub struct ContentDigest {
    repr: String,
}

static SCHEME: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new("^[a-z0-9]+([+._-][a-z0-9]+)*$").expect("Invalid scheme regex")
});

static DIGEST_VALUE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new("^[a-z0-9=_-]+$").expect("Invalid digest value regex"));

impl TryFrom<String> for ContentDigest {
    type Error = anyhow::Error;

    fn try_from(value: String) -> anyhow::Result<Self> {
        let is_digest = match value.split_once(':') {
            Some((scheme, rest)) => SCHEME.is_match(scheme) && DIGEST_VALUE.is_match(rest),
            None => false,
        };
        if is_digest {
            Ok(Self { repr: value })
        } else {
            Err(anyhow::anyhow!("Invalid digest {value}"))
        }
    }
}

impl TryFrom<&str> for ContentDigest {
    type Error = anyhow::Error;

    fn try_from(value: &str) -> anyhow::Result<Self> {
        value.to_string().try_into()
    }
}

impl TryFrom<&String> for ContentDigest {
    type Error = anyhow::Error;

    fn try_from(value: &String) -> anyhow::Result<Self> {
        value.to_string().try_into()
    }
}

impl std::fmt::Display for ContentDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.repr)
    }
}

impl PartialEq<Self> for ContentDigest {
    fn eq(&self, other: &Self) -> bool {
        self.repr == other.repr
    }
}

impl PartialEq<String> for ContentDigest {
    fn eq(&self, other: &String) -> bool {
        &self.repr == other
    }
}

impl PartialEq<&ContentDigest> for String {
    fn eq(&self, other: &&ContentDigest) -> bool {
        self == &other.repr
    }
}

impl AsRef<str> for ContentDigest {
    fn as_ref(&self) -> &str {
        &self.repr
    }
}

impl From<ContentDigest> for String {
    fn from(value: ContentDigest) -> Self {
        value.repr
    }
}

impl ContentDigest {
    /// Return the SHA-256 digest of the given bytes.
    pub fn from_content(bytes: impl AsRef<[u8]>) -> Self {
        let digest = Sha256::digest(bytes);
        Self {
            repr: format!("sha256:{digest:x}"),
        }
    }

    /// Return the SHA-256 digest of the given file.
    pub fn from_file(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let mut file = std::fs::File::open(path)?;
        let mut hasher = sha2::Sha256::new();
        std::io::copy(&mut file, &mut hasher)?;
        let digest = hasher.finalize();
        Ok(ContentDigest {
            repr: format!("sha256:{digest:x}"),
        })
    }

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

    /// The unprefixed hex form of the digest
    pub fn unprefixed(&self) -> &str {
        // safe because all constuctors produce or verify a colon
        self.repr.split_once(':').unwrap().1
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn test_hex_digest_from_bytes() {
        let digest = ContentDigest::from_content("spin");
        assert_eq!(
            digest.as_ref(),
            "sha256:a5a2729ffa0eeacc15323a9168807c72d18d1cb375dbde899c44d6803dad2b19"
        );
        assert_eq!(
            digest.unprefixed(),
            "a5a2729ffa0eeacc15323a9168807c72d18d1cb375dbde899c44d6803dad2b19"
        );
    }

    #[test]
    fn test_hex_digest_from_file() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        write!(&mut f, "spin").unwrap();
        let digest = ContentDigest::from_file(f.path()).unwrap();
        assert_eq!(
            digest.as_ref(),
            "sha256:a5a2729ffa0eeacc15323a9168807c72d18d1cb375dbde899c44d6803dad2b19"
        );
    }

    #[test]
    fn test_digest_cannot_contain_eeeevil_characters() {
        ContentDigest::try_from(
            "sha123:1234abcd1234abcd1234abcd1234abcd1234abcd1234abcd1234abcd1234abcd",
        )
        .expect("schemed alphanumeric should be valid for digest");
        ContentDigest::try_from("sha123:1234abcd").expect("should be flexible on length");

        ContentDigest::try_from("sha123-45:1234abcd")
            .expect("scheme should admit valid separators");
        ContentDigest::try_from("sha123.45:1234abcd")
            .expect("scheme should admit valid separators");
        ContentDigest::try_from("sha123+45:1234abcd")
            .expect("scheme should admit valid separators");
        ContentDigest::try_from("sha123_45:1234abcd")
            .expect("scheme should admit valid separators");

        ContentDigest::try_from("sha123..45:1234abcd")
            .expect_err("scheme should NOT admit repeated separators");
        ContentDigest::try_from("%!&*sha123:1234abcd")
            .expect_err("scheme should not admit bad string containing good substring");
        ContentDigest::try_from("sha123#$%^:1234abcd")
            .expect_err("scheme should not admit bad string containing good substring");
        ContentDigest::try_from("sha/123:1234abcd")
            .expect_err("scheme should NOT admit forbidden separators");
        ContentDigest::try_from(".:1234abcd").expect_err("scheme should NOT admit separator alone");
        ContentDigest::try_from(":1234abcd").expect_err("empty scheme should be invalid");
        ContentDigest::try_from("1234abcd").expect_err("missing scheme should be invalid");

        ContentDigest::try_from("sha123:1234=-_abcd").expect("value should admit specific chars");

        ContentDigest::try_from("sha123:^&%$1234abcd")
            .expect_err("digest should not admit bad string containing good substring");
        ContentDigest::try_from("sha123:1234.abcd").expect_err("digest value should NOT admit .");
        ContentDigest::try_from("sha123:1234..abcd").expect_err("digest value should NOT admit ..");
        ContentDigest::try_from("sha123:/1234abcd").expect_err("digest value should NOT admit /");
        ContentDigest::try_from("sha123:1234/abcd").expect_err("digest value should NOT admit /");
        ContentDigest::try_from(".").expect_err(". should be invalid for digest");
        ContentDigest::try_from("sha123:..").expect_err(".. should be invalid for digest");
        ContentDigest::try_from("sha123:../1234abcd").expect_err(".. should be invalid for digest");
    }
}
