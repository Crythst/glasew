//! Maven-ish version ordering plus dynamic version and range matching.

use std::cmp::Ordering;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Num(String),
    Qual(String),
}

fn qualifier_rank(q: &str) -> u32 {
    match q {
        "alpha" | "a" => 0,
        "beta" | "b" => 1,
        "milestone" | "m" => 2,
        "rc" | "cr" => 3,
        "snapshot" => 4,
        "" | "ga" | "final" | "release" => 5,
        "sp" => 6,
        _ => 7,
    }
}

fn tokenize(version: &str) -> Vec<Part> {
    let lower = version.trim().to_ascii_lowercase();
    let mut parts = Vec::new();
    let chars: Vec<char> = lower.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '.' || ch == '-' || ch == '_' || ch == '+' {
            i += 1;
            continue;
        }
        if ch.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            let trimmed = raw.trim_start_matches('0');
            parts.push(Part::Num(if trimmed.is_empty() {
                "0".to_string()
            } else {
                trimmed.to_string()
            }));
        } else if ch.is_alphabetic() {
            let start = i;
            while i < chars.len() && chars[i].is_alphabetic() {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            parts.push(Part::Qual(raw));
        } else {
            i += 1;
        }
    }
    parts
}

fn cmp_num(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn qual_cmp(a: &str, b: &str) -> Ordering {
    let (ra, rb) = (qualifier_rank(a), qualifier_rank(b));
    match ra.cmp(&rb) {
        Ordering::Equal if ra == 7 => a.cmp(b),
        other => other,
    }
}

fn cmp_num_qual(num: &str, qual: &str) -> Ordering {
    let zero = num == "0";
    if zero {
        match qualifier_rank(qual).cmp(&5) {
            Ordering::Less => Ordering::Greater,
            Ordering::Equal => Ordering::Equal,
            Ordering::Greater => Ordering::Less,
        }
    } else {
        Ordering::Greater
    }
}

/// Compare two Maven-style versions. A release is greater than its
/// pre-releases (`1.0 > 1.0-rc1 > 1.0-M1 > 1.0-SNAPSHOT`) and service packs
/// sort after the release (`1.0-sp1 > 1.0`).
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let pa = tokenize(a);
    let pb = tokenize(b);
    let max = pa.len().max(pb.len());
    for i in 0..max {
        let x = pa.get(i);
        let y = pb.get(i);
        let ord = match (x, y) {
            (None, None) => Ordering::Equal,
            (Some(Part::Num(n)), None) => {
                if n == "0" {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                }
            }
            (None, Some(Part::Num(n))) => {
                if n == "0" {
                    Ordering::Equal
                } else {
                    Ordering::Less
                }
            }
            (Some(Part::Qual(q)), None) => qual_cmp(q, ""),
            (None, Some(Part::Qual(q))) => qual_cmp("", q),
            (Some(Part::Num(x)), Some(Part::Num(y))) => cmp_num(x, y),
            (Some(Part::Qual(x)), Some(Part::Qual(y))) => qual_cmp(x, y),
            (Some(Part::Num(n)), Some(Part::Qual(q))) => cmp_num_qual(n, q),
            (Some(Part::Qual(q)), Some(Part::Num(n))) => cmp_num_qual(n, q).reverse(),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

pub fn max_version<'a>(versions: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut best: Option<&str> = None;
    for v in versions {
        match best {
            None => best = Some(v),
            Some(b) => {
                if compare_versions(v, b) == Ordering::Greater {
                    best = Some(v);
                }
            }
        }
    }
    best.map(|s| s.to_string())
}

#[derive(Clone, Debug)]
struct Range {
    lower: Option<(String, bool)>, // (bound, inclusive)
    upper: Option<(String, bool)>,
    exact: Option<String>,
}

impl Range {
    fn matches(&self, version: &str) -> bool {
        if let Some(exact) = &self.exact {
            return compare_versions(version, exact) == Ordering::Equal;
        }
        if let Some((bound, inclusive)) = &self.lower {
            let cmp = compare_versions(version, bound);
            if cmp == Ordering::Less || (cmp == Ordering::Equal && !*inclusive) {
                return false;
            }
        }
        if let Some((bound, inclusive)) = &self.upper {
            let cmp = compare_versions(version, bound);
            if cmp == Ordering::Greater || (cmp == Ordering::Equal && !*inclusive) {
                return false;
            }
        }
        true
    }
}

fn parse_range_spec(spec: &str) -> Option<Vec<Range>> {
    let trimmed = spec.trim();
    if !(trimmed.starts_with('[') || trimmed.starts_with('(')) {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && (chars[i] == ',' || chars[i].is_whitespace()) {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let lower_inc = match chars[i] {
            '[' => true,
            '(' => false,
            _ => return None,
        };
        let start = i + 1;
        let mut j = start;
        while j < chars.len() && chars[j] != ']' && chars[j] != ')' {
            j += 1;
        }
        if j >= chars.len() {
            return None;
        }
        let upper_inc = chars[j] == ']';
        let body: String = chars[start..j].iter().collect();
        if let Some((left, right)) = body.split_once(',') {
            let lower = left.trim();
            let upper = right.trim();
            ranges.push(Range {
                lower: if lower.is_empty() {
                    None
                } else {
                    Some((lower.to_string(), lower_inc))
                },
                upper: if upper.is_empty() {
                    None
                } else {
                    Some((upper.to_string(), upper_inc))
                },
                exact: None,
            });
        } else {
            let exact = body.trim();
            if exact.is_empty() {
                return None;
            }
            ranges.push(Range {
                lower: None,
                upper: None,
                exact: Some(exact.to_string()),
            });
        }
        i = j + 1;
    }
    if ranges.is_empty() {
        None
    } else {
        Some(ranges)
    }
}

pub fn is_dynamic(spec: &str) -> bool {
    let s = spec.trim();
    s.is_empty()
        || s == "+"
        || s == "latest.release"
        || s == "latest.integration"
        || s == "latest.milestone"
        || s.ends_with('+')
        || s.starts_with('[')
        || s.starts_with('(')
}

/// Filter a list of available versions by a dynamic version selector.
pub fn filter_dynamic(spec: &str, available: &[String]) -> Vec<String> {
    let s = spec.trim();
    let mut out: Vec<String> = if let Some(ranges) = parse_range_spec(s) {
        available
            .iter()
            .filter(|v| ranges.iter().any(|r| r.matches(v)))
            .cloned()
            .collect()
    } else if s == "latest.release" {
        available
            .iter()
            .filter(|v| !v.to_ascii_uppercase().ends_with("-SNAPSHOT"))
            .cloned()
            .collect()
    } else if s == "latest.integration" || s == "latest.milestone" || s == "+" || s.is_empty() {
        available.to_vec()
    } else if let Some(prefix) = s.strip_suffix('+') {
        let boundary_ok = prefix.ends_with('.') || prefix.ends_with('-');
        available
            .iter()
            .filter(|v| {
                if !v.starts_with(prefix) {
                    return false;
                }
                if boundary_ok {
                    return v.len() > prefix.len();
                }
                match v[prefix.len()..].chars().next() {
                    None => true,
                    Some(c) => c == '.' || c == '-' || c == '+',
                }
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    out.sort_by(|a, b| compare_versions(a, b));
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering::*;

    fn max_str(v: Vec<String>) -> Option<String> {
        max_version(v.iter().map(|s| s.as_str()))
    }

    #[test]
    fn ordering() {
        assert_eq!(compare_versions("1.0", "1.0.0"), Equal);
        assert_eq!(compare_versions("1.0.1", "1.0"), Greater);
        assert_eq!(compare_versions("1.0-rc1", "1.0"), Less);
        assert_eq!(compare_versions("1.0-M1", "1.0-rc1"), Less);
        assert_eq!(compare_versions("1.0-SNAPSHOT", "1.0-rc1"), Greater);
        assert_eq!(compare_versions("1.0-sp1", "1.0"), Greater);
        assert_eq!(compare_versions("2.0", "10.0"), Less);
        assert_eq!(compare_versions("33.3.1-jre", "33.4.0-jre"), Less);
        assert_eq!(compare_versions("6.0.0-M1", "6.0.0"), Less);
        assert_eq!(compare_versions("1.0.Final", "1.0"), Equal);
    }

    #[test]
    fn dynamic() {
        let versions: Vec<String> = ["1.0", "1.1", "1.2", "2.0", "2.1-SNAPSHOT"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            max_str(filter_dynamic("1.+", &versions)).as_deref(),
            Some("1.2")
        );
        assert_eq!(
            max_str(filter_dynamic("latest.release", &versions)).as_deref(),
            Some("2.0")
        );
        assert_eq!(
            max_str(filter_dynamic("latest.integration", &versions)).as_deref(),
            Some("2.1-SNAPSHOT")
        );
        assert_eq!(
            max_str(filter_dynamic("[1.0,2.0)", &versions)).as_deref(),
            Some("1.2")
        );
        assert_eq!(
            max_str(filter_dynamic("[1.1,]", &versions)).as_deref(),
            Some("2.1-SNAPSHOT")
        );
        assert_eq!(
            max_str(filter_dynamic("(,1.1]", &versions)).as_deref(),
            Some("1.1")
        );
        assert_eq!(
            max_str(filter_dynamic("[1.1]", &versions)).as_deref(),
            Some("1.1")
        );
        assert_eq!(
            max_str(filter_dynamic("1.0+", &versions)).as_deref(),
            Some("1.0")
        );
    }
}
