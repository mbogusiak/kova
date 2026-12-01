//! Zero-dependency `SemVer` 2.0.0 parser and precedence comparator (`KOVA-072`).

use std::cmp::Ordering;
use std::fmt;

use super::UpdateError;

/// A single dot-separated pre-release identifier per `SemVer` 2.0.0 §9.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PreReleaseId {
    /// Purely numeric identifier (no leading zeros unless `"0"`).
    Numeric(u64),
    /// Alphanumeric or hyphen-containing identifier.
    AlphaNumeric(String),
}

impl fmt::Display for PreReleaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Numeric(n) => write!(f, "{n}"),
            Self::AlphaNumeric(s) => f.write_str(s),
        }
    }
}

/// Parsed Semantic Version (`MAJOR.MINOR.PATCH[-prerelease][+build]`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre_release: Vec<PreReleaseId>,
    build: Option<String>,
}

impl SemVer {
    /// Parses a `SemVer` 2.0.0 version string, stripping an optional leading `'v'`.
    ///
    /// # Errors
    /// Returns [`UpdateError::InvalidVersion`] if the string violates `SemVer` 2.0.0 syntax
    /// (for example leading zeros on numeric identifiers, missing components, or empty segments).
    pub fn parse(raw: &str) -> Result<Self, UpdateError> {
        let trimmed = raw.trim();
        let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
        if stripped.is_empty() {
            return Err(invalid(raw, "version string is empty"));
        }

        let (version_and_pre, build) = match stripped.split_once('+') {
            Some((left, right)) => {
                validate_build_metadata(raw, right)?;
                (left, Some(right.to_owned()))
            }
            None => (stripped, None),
        };

        let (core, pre_release) = match version_and_pre.split_once('-') {
            Some((left, right)) => (left, parse_pre_release(raw, right)?),
            None => (version_and_pre, Vec::new()),
        };

        let mut parts = core.split('.');
        let major = parts
            .next()
            .ok_or_else(|| invalid(raw, "missing major component"))?;
        let minor = parts
            .next()
            .ok_or_else(|| invalid(raw, "missing minor component"))?;
        let patch = parts
            .next()
            .ok_or_else(|| invalid(raw, "missing patch component"))?;
        if parts.next().is_some() {
            return Err(invalid(
                raw,
                "expected exactly three core version components",
            ));
        }

        Ok(Self {
            major: parse_numeric_id(raw, major)?,
            minor: parse_numeric_id(raw, minor)?,
            patch: parse_numeric_id(raw, patch)?,
            pre_release,
            build,
        })
    }

    /// Major version component.
    #[must_use]
    pub const fn major(&self) -> u64 {
        self.major
    }

    /// Minor version component.
    #[must_use]
    pub const fn minor(&self) -> u64 {
        self.minor
    }

    /// Patch version component.
    #[must_use]
    pub const fn patch(&self) -> u64 {
        self.patch
    }

    /// Pre-release identifiers (empty for stable releases).
    #[must_use]
    pub fn pre_release(&self) -> &[PreReleaseId] {
        &self.pre_release
    }

    /// Optional build metadata (`+...`), ignored when comparing precedence.
    #[must_use]
    pub fn build(&self) -> Option<&str> {
        self.build.as_deref()
    }

    /// Compares two versions according to `SemVer` 2.0.0 §11 precedence rules.
    ///
    /// Build metadata is ignored.
    #[must_use]
    pub fn cmp_precedence(&self, other: &Self) -> Ordering {
        let core =
            (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch));
        if core != Ordering::Equal {
            return core;
        }

        match (self.pre_release.is_empty(), other.pre_release.is_empty()) {
            (true, true) => Ordering::Equal,
            // Pre-release versions have lower precedence than a normal version.
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => compare_pre_release(&self.pre_release, &other.pre_release),
        }
    }

    /// Returns `true` when `self` has strictly higher `SemVer` precedence than `other`.
    #[must_use]
    pub fn is_newer_than(&self, other: &Self) -> bool {
        self.cmp_precedence(other) == Ordering::Greater
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre_release.is_empty() {
            f.write_str("-")?;
            for (idx, id) in self.pre_release.iter().enumerate() {
                if idx > 0 {
                    f.write_str(".")?;
                }
                write!(f, "{id}")?;
            }
        }
        if let Some(build) = &self.build {
            write!(f, "+{build}")?;
        }
        Ok(())
    }
}

fn compare_pre_release(lhs: &[PreReleaseId], rhs: &[PreReleaseId]) -> Ordering {
    for (a, b) in lhs.iter().zip(rhs.iter()) {
        let ord = match (a, b) {
            (PreReleaseId::Numeric(na), PreReleaseId::Numeric(nb)) => na.cmp(nb),
            (PreReleaseId::AlphaNumeric(sa), PreReleaseId::AlphaNumeric(sb)) => sa.cmp(sb),
            // Numeric identifiers always have lower precedence than non-numeric identifiers.
            (PreReleaseId::Numeric(_), PreReleaseId::AlphaNumeric(_)) => Ordering::Less,
            (PreReleaseId::AlphaNumeric(_), PreReleaseId::Numeric(_)) => Ordering::Greater,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    lhs.len().cmp(&rhs.len())
}

fn parse_numeric_id(raw: &str, segment: &str) -> Result<u64, UpdateError> {
    if segment.is_empty() {
        return Err(invalid(raw, "empty numeric version component"));
    }
    if !segment.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid(
            raw,
            format!("non-numeric version component `{segment}`"),
        ));
    }
    if segment.len() > 1 && segment.starts_with('0') {
        return Err(invalid(
            raw,
            format!("leading zero not permitted in `{segment}`"),
        ));
    }
    segment
        .parse::<u64>()
        .map_err(|err| invalid(raw, format!("numeric overflow in `{segment}`: {err}")))
}

fn parse_pre_release(raw: &str, pre: &str) -> Result<Vec<PreReleaseId>, UpdateError> {
    if pre.is_empty() {
        return Err(invalid(raw, "empty pre-release section"));
    }
    let mut ids = Vec::new();
    for segment in pre.split('.') {
        if segment.is_empty() {
            return Err(invalid(raw, "empty pre-release identifier"));
        }
        if !is_valid_ident_chars(segment) {
            return Err(invalid(
                raw,
                format!("invalid character in pre-release identifier `{segment}`"),
            ));
        }
        if segment.bytes().all(|b| b.is_ascii_digit()) {
            ids.push(PreReleaseId::Numeric(parse_numeric_id(raw, segment)?));
        } else {
            ids.push(PreReleaseId::AlphaNumeric(segment.to_owned()));
        }
    }
    Ok(ids)
}

fn validate_build_metadata(raw: &str, build: &str) -> Result<(), UpdateError> {
    if build.is_empty() {
        return Err(invalid(raw, "empty build metadata section"));
    }
    for segment in build.split('.') {
        if segment.is_empty() {
            return Err(invalid(raw, "empty build metadata identifier"));
        }
        if !is_valid_ident_chars(segment) {
            return Err(invalid(
                raw,
                format!("invalid character in build metadata identifier `{segment}`"),
            ));
        }
    }
    Ok(())
}

fn is_valid_ident_chars(segment: &str) -> bool {
    segment
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn invalid(raw: &str, reason: impl Into<String>) -> UpdateError {
    UpdateError::InvalidVersion {
        raw: raw.to_owned(),
        reason: reason.into(),
    }
}
