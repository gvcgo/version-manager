//! Zero-based index ranges for version lists (`--range`).
//!
//! Accepted forms: `m,n`, `m,`, `m`, and `,n`. Bounds are inclusive and clamp to the list:
//! negative values become the first item, values past the end become the last item. This keeps
//! `--range 100,200` useful (it shows the last version) instead of yielding an empty slice.

/// Inclusive, zero-based slice bounds parsed from a `--range` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexRange {
    start: Option<i64>,
    end: Option<i64>,
}

impl IndexRange {
    /// Parses `m,n`, `m,`, `m`, or `,n`; whitespace around the bounds is ignored.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("empty range: expected m,n, m, or ,n".to_string());
        }
        let mut parts = raw.split(',');
        let first = parts.next().unwrap_or_default().trim();
        let second = parts.next().map(str::trim);
        if parts.next().is_some() {
            return Err(format!("invalid range `{raw}`: expected m,n, m, or ,n"));
        }
        let start = parse_bound(first, raw)?;
        let end = match second {
            // Without a comma the value is a start bound with an open end (`m`).
            None => None,
            Some(value) => parse_bound(value, raw)?,
        };
        if start.is_none() && end.is_none() {
            return Err(format!("invalid range `{raw}`: expected m,n, m, or ,n"));
        }
        Ok(Self { start, end })
    }

    /// Returns the inclusive slice selected by this range; bounds are clamped to `items`.
    pub fn slice<'a, T>(&self, items: &'a [T]) -> &'a [T] {
        if items.is_empty() {
            return items;
        }
        let last = items.len() - 1;
        let start = self.start.map(|v| clamp_index(v, last)).unwrap_or(0);
        let end = self.end.map(|v| clamp_index(v, last)).unwrap_or(last);
        if start > end {
            &items[0..0]
        } else {
            &items[start..=end]
        }
    }
}

fn parse_bound(value: &str, raw: &str) -> Result<Option<i64>, String> {
    if value.is_empty() {
        return Ok(None);
    }
    value
        .parse::<i64>()
        .map(Some)
        .map_err(|_| format!("invalid range `{raw}`: `{value}` is not an integer"))
}

fn clamp_index(value: i64, last: usize) -> usize {
    if value <= 0 {
        0
    } else {
        usize::try_from(value).unwrap_or(usize::MAX).min(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn versions() -> Vec<String> {
        ["4.0", "3.0", "2.0", "1.0"]
            .iter()
            .map(|v| v.to_string())
            .collect()
    }

    fn selected(raw: &str) -> Vec<String> {
        IndexRange::parse(raw).unwrap().slice(&versions()).to_vec()
    }

    #[test]
    fn accepts_all_documented_forms() {
        assert_eq!(selected("0,2"), ["4.0", "3.0", "2.0"]);
        assert_eq!(selected("1,"), ["3.0", "2.0", "1.0"]);
        assert_eq!(selected("2"), ["2.0", "1.0"]);
        assert_eq!(selected(",1"), ["4.0", "3.0"]);
        assert_eq!(selected(" 1 , 2 "), ["3.0", "2.0"]);
    }

    #[test]
    fn clamps_bounds_to_the_list() {
        assert_eq!(selected("9,99"), ["1.0"]);
        assert_eq!(selected("99"), ["1.0"]);
        assert_eq!(selected("-5,1"), ["4.0", "3.0"]);
        assert_eq!(selected(",99"), ["4.0", "3.0", "2.0", "1.0"]);
    }

    #[test]
    fn empty_when_start_passes_end() {
        assert!(selected("3,1").is_empty());
        assert!(
            IndexRange::parse("1,1")
                .unwrap()
                .slice(&[] as &[String])
                .is_empty()
        );
    }

    #[test]
    fn rejects_malformed_ranges() {
        for raw in ["", " ", ",", "1,2,3", "a", "a,2", "1,b", "1,,2"] {
            assert!(IndexRange::parse(raw).is_err(), "{raw}");
        }
    }
}
