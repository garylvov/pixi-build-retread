//! Version limits: reading them from uv, PyPI metadata and conda specs, and combining them without the losing ones.
use pep440_rs::{Operator, Version, VersionSpecifier, VersionSpecifiers};
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Lower,
    Upper,
    Not,
    Pin,
}

/// The limits one requirement sets on a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Limits {
    pub(super) text: String,
    /// A version is allowed when one of these allows it. Only uv's log gives more than one.
    any_of: Vec<VersionSpecifiers>,
}

impl Limits {
    pub(super) fn none() -> Self {
        Self::from_specifiers(VersionSpecifiers::empty())
    }

    pub(super) fn from_specifiers(specifiers: VersionSpecifiers) -> Self {
        Self {
            text: text(&specifiers),
            any_of: vec![specifiers],
        }
    }

    /// Reads a range as uv logs it: `>=2, <2.3`, `>=0.49.1, <0.49.1+` (an exact pin), `<1.5 | >1.5+` (`!=1.5`), `*`.
    pub(super) fn from_uv_range(range: &str) -> Option<Self> {
        let mut any_of = Vec::new();
        for alternative in range.split(" | ") {
            any_of.push(uv_alternative(alternative.trim())?);
        }
        let mut limits = Self {
            text: String::new(),
            any_of,
        };
        let parts = limits.parts();
        // Gaps that are not a plain `!=` have no specifier, so the alternatives are shown as they are.
        limits.text = if limits.gaps_are_exclusions() {
            text_of(&parts.into_iter().map(|(_, s)| s).collect::<Vec<_>>())
        } else {
            limits.any_of.iter().map(text).collect::<Vec<_>>().join(" | ")
        };
        Some(limits)
    }

    pub(super) fn allow(&self, version: &Version) -> bool {
        self.any_of.iter().any(|s| s.iter().all(|s| contains(s, version)))
    }

    /// Whether no version satisfies both these limits and `kept`.
    pub(super) fn lose_against(&self, kept: &[VersionSpecifier]) -> bool {
        !self.any_of.iter().any(|alternative| {
            let all: Vec<_> = alternative.iter().chain(kept).cloned().collect();
            satisfiable(&all)
        })
    }

    /// Whether some version satisfies both limits and `base`.
    pub(super) fn fits(&self, other: &Self, base: &[VersionSpecifier]) -> bool {
        self.any_of.iter().any(|alternative| {
            let all: Vec<_> = alternative.iter().chain(base).cloned().collect();
            !other.lose_against(&all)
        })
    }

    fn exclusion_after(&self, index: usize) -> Option<VersionSpecifier> {
        let upper = self.any_of[index].iter().find(|s| *s.operator() == Operator::LessThan)?;
        let lower = self.any_of[index + 1].iter().find(|s| *s.operator() == Operator::GreaterThan)?;
        (upper.version() == lower.version())
            .then(|| VersionSpecifier::not_equals_version(upper.version().clone()))
    }

    fn gaps_are_exclusions(&self) -> bool {
        (1..self.any_of.len()).all(|i| self.exclusion_after(i - 1).is_some())
    }

    /// The limits as single lower, upper, exclusion and exact parts.
    fn parts(&self) -> Vec<(Kind, VersionSpecifier)> {
        let (Some(first), Some(last)) = (self.any_of.first(), self.any_of.last()) else {
            return Vec::new();
        };
        if self.any_of.len() == 1 {
            return first.iter().flat_map(split).collect();
        }
        let lower = first.iter().flat_map(split).filter(|(kind, _)| *kind == Kind::Lower);
        let gaps = (1..self.any_of.len()).filter_map(|i| Some((Kind::Not, self.exclusion_after(i - 1)?)));
        let upper = last.iter().flat_map(split).filter(|(kind, _)| *kind == Kind::Upper);
        lower.chain(gaps).chain(upper).collect()
    }
}

fn uv_alternative(text: &str) -> Option<VersionSpecifiers> {
    if text == "*" {
        return Some(VersionSpecifiers::empty());
    }
    let mut pieces = Vec::new();
    for piece in text.split(", ") {
        let digits = piece.find(|c: char| c.is_ascii_digit())?;
        let (operator, version) = piece.split_at(digits);
        // uv writes a trailing `+` for "including local versions" and `.dev0` for "including pre-releases".
        let with_local = version.ends_with('+');
        let mut version = Version::from_str(version.trim_end_matches('+')).ok()?;
        if version.dev() == Some(0) {
            version = version.with_dev(None);
        }
        pieces.push((operator, version, with_local));
    }
    if let [(">=", low, false), ("<", high, true)] = pieces.as_slice()
        && low == high
    {
        return Some(VersionSpecifier::equals_version(low.clone()).into());
    }
    pieces
        .into_iter()
        .map(|(operator, version, with_local)| {
            Some(match (operator, with_local) {
                ("==", _) => VersionSpecifier::equals_version(version),
                (">=", _) => VersionSpecifier::greater_than_equal_version(version),
                (">", _) => VersionSpecifier::greater_than_version(version),
                ("<=", _) | ("<", true) => VersionSpecifier::less_than_equal_version(version),
                ("<", false) => VersionSpecifier::less_than_version(version),
                _ => return None,
            })
        })
        .collect()
}

/// The first version after every `version.*`.
fn next_release(version: &Version, length: usize) -> Version {
    let mut release: Vec<u64> = version.release()[..length].to_vec();
    if let Some(last) = release.last_mut() {
        *last += 1;
    }
    Version::new(release).with_epoch(version.epoch())
}

fn split(specifier: &VersionSpecifier) -> Vec<(Kind, VersionSpecifier)> {
    let version = specifier.version();
    let length = version.release().len();
    let between = |length: usize| {
        vec![
            (Kind::Lower, VersionSpecifier::greater_than_equal_version(version.clone())),
            (Kind::Upper, VersionSpecifier::less_than_version(next_release(version, length))),
        ]
    };
    match specifier.operator() {
        Operator::EqualStar => between(length),
        Operator::TildeEqual => between(length - 1),
        Operator::GreaterThan | Operator::GreaterThanEqual => vec![(Kind::Lower, specifier.clone())],
        Operator::LessThan | Operator::LessThanEqual => vec![(Kind::Upper, specifier.clone())],
        Operator::NotEqual | Operator::NotEqualStar => vec![(Kind::Not, specifier.clone())],
        Operator::Equal | Operator::ExactEqual => vec![(Kind::Pin, specifier.clone())],
    }
}

/// `==0.5.*` must not accept `0`, which pep440_rs does because it compares only the numbers both sides have.
fn contains(specifier: &VersionSpecifier, version: &Version) -> bool {
    if *specifier.operator() == Operator::ExactEqual {
        return specifier.contains(version);
    }
    let mut release: Vec<u64> = version.release().to_vec();
    release.resize(release.len().max(specifier.version().release().len()), 0);
    specifier.contains(&version.clone().with_release(release))
}

/// Versions that are enough to try. The allowed ranges can only start at zero, at a version named by a specifier, right
/// above one, or at the release after one.
fn candidates<'a>(specifiers: impl IntoIterator<Item = &'a VersionSpecifier>) -> Vec<Version> {
    let mut out = vec![Version::new([0u64])];
    for specifier in specifiers {
        let version = specifier.version();
        let mut above: Vec<u64> = version.release().to_vec();
        above.extend([0, 0, 0, 1]);
        out.push(version.clone());
        out.push(Version::new(above).with_epoch(version.epoch()));
        out.push(next_release(version, version.release().len()));
    }
    out
}

/// Whether some version satisfies every specifier.
pub(super) fn satisfiable(specifiers: &[VersionSpecifier]) -> bool {
    candidates(specifiers).iter().any(|version| specifiers.iter().all(|s| contains(s, version)))
}

/// `base` and the largest set of the other requirements that one version can satisfy together with it. Requirements with
/// an exact pin count only between sets that are equal without them, and of equal sets the one for the highest version
/// wins. `base` itself is never changed.
pub(super) fn combine(base: &[VersionSpecifier], others: &[&Limits]) -> Vec<VersionSpecifier> {
    let mut kept = base.to_vec();
    if base.iter().any(|s| matches!(s.operator(), Operator::Equal | Operator::ExactEqual)) {
        return kept;
    }
    let pinned = |limits: &Limits| limits.parts().iter().any(|(kind, _)| *kind == Kind::Pin);
    let (pins, ranges): (Vec<&Limits>, Vec<&Limits>) = others.iter().copied().partition(|l| pinned(l));
    let count = |list: &[&Limits], version: &Version| list.iter().filter(|l| l.allow(version)).count();
    let named = others.iter().flat_map(|l| l.any_of.iter()).flat_map(|s| s.iter());
    let best = candidates(base.iter().chain(named))
        .into_iter()
        .filter(|version| base.iter().all(|s| contains(s, version)))
        .max_by_key(|version| (count(&ranges, version), count(&pins, version), version.clone()));
    let Some(best) = best else {
        return kept;
    };

    let winners: Vec<_> = others.iter().filter(|l| l.allow(&best)).flat_map(|l| l.parts()).collect();
    if base.is_empty()
        && let Some((_, pin)) = winners.iter().find(|(kind, _)| *kind == Kind::Pin)
    {
        // An exact pin inside the other limits says everything they say.
        return vec![pin.clone()];
    }
    let own: Vec<_> = base.iter().flat_map(split).collect();
    // The strictest limit of each direction makes the others redundant. `>` is stricter than `>=`, `<` than `<=`.
    let lower = |list: &[(Kind, VersionSpecifier)]| {
        let lowers = list.iter().filter(|(kind, _)| *kind == Kind::Lower).map(|(_, s)| s.clone());
        lowers.max_by_key(|s| (s.version().clone(), *s.operator() == Operator::GreaterThan))
    };
    let upper = |list: &[(Kind, VersionSpecifier)]| {
        let uppers = list.iter().filter(|(kind, _)| *kind == Kind::Upper).map(|(_, s)| s.clone());
        uppers.min_by_key(|s| (s.version().clone(), *s.operator() == Operator::LessThanEqual))
    };
    let all: Vec<_> = own.iter().chain(&winners).cloned().collect();
    kept.extend(lower(&all).filter(|s| lower(&own).as_ref() != Some(s)));
    kept.extend(upper(&all).filter(|s| upper(&own).as_ref() != Some(s)));
    for (_, other) in winners.into_iter().filter(|(kind, _)| matches!(kind, Kind::Not | Kind::Pin)) {
        if !kept.contains(&other) {
            kept.push(other);
        }
    }
    kept
}

pub(super) fn text_of(specifiers: &[VersionSpecifier]) -> String {
    specifiers.iter().map(ToString::to_string).collect::<Vec<_>>().join(",")
}

fn text(specifiers: &VersionSpecifiers) -> String {
    text_of(&specifiers.iter().cloned().collect::<Vec<_>>())
}

/// PEP 440 limits as a conda version spec. conda writes `==1.2.*` as `1.2.*`, and has no `===`.
pub(super) fn to_conda(specifiers: &[VersionSpecifier]) -> String {
    let one = |s: &VersionSpecifier| {
        let text = s.to_string();
        match text.strip_prefix("===").or_else(|| text.strip_prefix("==")) {
            Some(version) if version.ends_with(".*") => version.to_string(),
            Some(version) => format!("=={version}"),
            None => text,
        }
    };
    specifiers.iter().map(one).collect::<Vec<_>>().join(",")
}

/// A conda version spec as PEP 440. None when it cannot be written that way (`|`).
pub(super) fn from_conda(spec: &str) -> Option<VersionSpecifiers> {
    // The part after a space is the build string.
    let spec = spec.replace(", ", ",");
    let version = spec.split_whitespace().next().unwrap_or("*");
    let mut out = String::new();
    for part in version.split(',') {
        if part == "*" {
            continue;
        }
        let digits = part.find(|c: char| c.is_ascii_digit())?;
        let (operator, number) = part.split_at(digits);
        let (number, star) = match number.strip_suffix('*') {
            Some(number) => (number.trim_end_matches('.'), true),
            None => (number, false),
        };
        let part = match (operator, star) {
            // pixi reads a bare version as exact and `=1.2` as `1.2.*`.
            ("" | "==", false) => format!("=={number}"),
            ("" | "==" | "=", _) => format!("=={number}.*"),
            ("!=", true) => format!("!={number}.*"),
            (">=" | "<=" | ">" | "<" | "~=" | "!=", _) => format!("{operator}{number}"),
            _ => return None,
        };
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(&part);
    }
    VersionSpecifiers::from_str(&out).ok()
}

/// The one Python minor release a conda `python` spec allows.
pub(super) fn python_minor(spec: &str) -> Option<(u64, u64)> {
    let limits: Vec<_> = from_conda(spec)?.iter().cloned().collect();
    let mut found = (0..100).filter(|minor| {
        let mut all = limits.clone();
        all.push(VersionSpecifier::equals_star_version(Version::new([3, *minor])));
        satisfiable(&all)
    });
    match (found.next(), found.next()) {
        (Some(minor), None) => Some((3, minor)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(text: &str) -> Limits {
        Limits::from_specifiers(text.parse().unwrap())
    }

    fn list(text: &str) -> Vec<VersionSpecifier> {
        text.parse::<VersionSpecifiers>().unwrap().iter().cloned().collect()
    }

    fn combined(base: &str, others: &[&str]) -> String {
        let others: Vec<_> = others.iter().map(|o| limits(o)).collect();
        text_of(&combine(&list(base), &others.iter().collect::<Vec<_>>()))
    }

    #[test]
    fn only_the_losing_limits_are_dropped() {
        // scipy 1.11.4 against opencv-python 4.12.0.88 on numpy.
        assert_eq!(combined("", &["<1.28.0,>=1.21.6", "<2.3.0,>=2"]), ">=2,<2.3.0");
        // isaaclab 0.54.2 against fastapi 0.115.7 on starlette.
        assert_eq!(combined("", &["==0.49.1", "<0.46.0,>=0.40.0"]), ">=0.40.0,<0.46.0");
        // isaacsim-core 5.1.0.0 asks for both.
        assert_eq!(combined("", &["==23.0", "==26.3"]), "==26.3");
        assert_eq!(combined("", &["==1.5", ">=1.2,<2"]), "==1.5");
        assert_eq!(combined("", &["~=1.4.2", "!=1.4.5"]), ">=1.4.2,<1.5,!=1.4.5");
    }

    #[test]
    fn the_largest_set_of_requirements_is_kept_and_pins_go_first() {
        assert_eq!(combined("", &[">=5", "<3,>=1", "<4"]), ">=1,<3");
        assert_eq!(combined("", &["==5.0", "==5.0", "<3"]), "<3");
        assert_eq!(combined("", &[">=1", ">1", "<=2", "<2"]), ">1,<2");
        assert_eq!(combined(">=2,<3", &["<2", "<2.5", ">=1"]), ">=2,<3,<2.5");
    }

    #[test]
    fn a_top_level_entry_keeps_its_own_limits() {
        assert_eq!(combined("==2.2.6", &["<1.28.0,>=1.21.6"]), "==2.2.6");
        assert_eq!(combined(">=2", &["<1.28.0,>=1.21.6", "<2.3.0,>=2"]), ">=2,<2.3.0");
        assert_eq!(combined("<2", &[">=2.1", ">=1.20"]), "<2,>=1.20");
    }

    #[test]
    fn contradictions_are_found() {
        assert!(satisfiable(&list(">=2,<2.3")));
        assert!(satisfiable(&list(">1.2,<1.2.1")));
        assert!(satisfiable(&list(">=1.2,!=1.2.*")));
        assert!(satisfiable(&list("==2.7.0+cu128,>=2.7")));
        assert!(!satisfiable(&list("==0.49.1,<0.46.0")));
        assert!(!satisfiable(&list(">=2,<1.28")));
        assert!(!satisfiable(&list("==1.2,!=1.2")));
        assert!(!satisfiable(&list("==0.5.*,<0.3")));
    }

    #[test]
    fn uv_ranges_are_read_as_specifiers() {
        let text = |range: &str| Limits::from_uv_range(range).unwrap().text;
        assert_eq!(text(">=0.49.1, <0.49.1+"), "==0.49.1");
        assert_eq!(text(">=1.21.6, <1.28.0"), ">=1.21.6,<1.28.0");
        assert_eq!(text(">=1.2.dev0, <1.3.dev0"), ">=1.2,<1.3");
        assert_eq!(text("==5.1.0.0"), "==5.1.0.0");
        assert_eq!(text("*"), "");
        assert_eq!(text(">=1, <1.5 | >1.5+"), ">=1,!=1.5");
        assert_eq!(text("<=2+"), "<=2");
        assert!(Limits::from_uv_range("∅").is_none());
        let not = Limits::from_uv_range("<1.5 | >1.5+").unwrap();
        assert!(!not.allow(&"1.5".parse().unwrap()));
        assert!(not.allow(&"1.6".parse().unwrap()));
    }

    #[test]
    fn conda_specs_become_pep_440() {
        let text = |spec: &str| from_conda(spec).map(|s| super::text(&s));
        assert_eq!(text("3.11.*").as_deref(), Some("==3.11.*"));
        assert_eq!(text("=1.2").as_deref(), Some("==1.2.*"));
        assert_eq!(text("1.2.3").as_deref(), Some("==1.2.3"));
        assert_eq!(text(">=2026.10.19").as_deref(), Some(">=2026.10.19"));
        assert_eq!(text("2.5.* cuda126*").as_deref(), Some("==2.5.*"));
        assert_eq!(text("*").as_deref(), Some(""));
        assert_eq!(text("1.2|1.3"), None);
    }

    #[test]
    fn python_must_be_one_minor_release() {
        assert_eq!(python_minor("3.11.*"), Some((3, 11)));
        assert_eq!(python_minor(">=3.11,<3.12"), Some((3, 11)));
        assert_eq!(python_minor("==3.12.7"), Some((3, 12)));
        assert_eq!(python_minor(">=3.11"), None);
        assert_eq!(python_minor("*"), None);
    }
}
