//! Validation helpers for pasted lists of Telegram message links that form one split file.
//!
//! The download order is the paste order: links are never reordered silently. When the segment
//! file names carry a part number (`.part001`, `_part1`, `foo.mp4.001`, `part001of003`), the
//! list is checked before any download starts so shuffled links, duplicate parts and missing
//! parts are refused with a clear message.

use std::collections::{BTreeSet, HashMap};

use crate::link::{TelegramLink, looks_like_telegram_url};

/// One link token from pasted text, with its 1-based source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkToken {
    pub line: usize,
    pub text: String,
}

/// Splits pasted text into Telegram link tokens. Newlines, spaces and tabs all separate links:
/// a single-line desktop edit box may turn pasted newlines into spaces.
pub fn link_tokens(input: &str) -> Vec<LinkToken> {
    let mut out = Vec::new();
    for (line, raw) in input.lines().enumerate() {
        for word in raw.split_whitespace() {
            let text = word.trim().trim_matches('"').to_string();
            if !text.is_empty() {
                out.push(LinkToken {
                    line: line + 1,
                    text,
                });
            }
        }
    }
    out
}

/// True when the text holds two or more tokens and at least one looks like a Telegram message
/// link. A single link keeps the old single-link path.
pub fn looks_like_link_list(input: &str) -> bool {
    let tokens = link_tokens(input);
    tokens.len() >= 2
        && tokens
            .iter()
            .any(|t| TelegramLink::parse(&t.text).is_ok() || looks_like_telegram_url(&t.text))
}

/// Parses every token as a Telegram message link, reporting the line of the first bad token and
/// refusing duplicate message links (the same part pasted twice).
pub fn parse_link_list(input: &str) -> Result<Vec<TelegramLink>, String> {
    let tokens = link_tokens(input);
    if tokens.is_empty() {
        return Err("No Telegram links found".to_owned());
    }
    let mut links = Vec::with_capacity(tokens.len());
    let mut seen: HashMap<String, usize> = HashMap::new();
    for token in tokens {
        let link = TelegramLink::parse(&token.text)
            .map_err(|e| format!("Line {}: {e}", token.line))?;
        let canonical = link.canonical_url();
        if let Some(first) = seen.get(&canonical) {
            return Err(format!(
                "Line {} duplicates the Telegram link on line {}",
                token.line, first
            ));
        }
        seen.insert(canonical, token.line);
        links.push(link);
    }
    Ok(links)
}

/// The part number and original-name pieces read from one segment file name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentName {
    /// Name without the part suffix (plus any extension that followed the part number).
    pub final_name: String,
    pub number: u64,
    /// Total part count when the name carries `partNNNofMMM`.
    pub declared_total: Option<u64>,
}

/// Reads a split-segment marker from a file name. Supported forms:
/// `name.part001`, `name.part001.mp4`, `name_part1`, `name-part1`, `name.part001of003`,
/// and a numeric final extension `name.mp4.001` / `name.001`.
pub fn segment_name(name: &str) -> Option<SegmentName> {
    let lower = name.to_ascii_lowercase();
    // Prefer the rightmost explicit part marker whose tail parses.
    let mut search_from = lower.len();
    while let Some(pos) = lower[..search_from].rfind(['.', '_', '-']) {
        let after = pos + 1;
        if lower[after..].starts_with("part") {
            let digits_from = after + 4;
            let digits_end = lower[digits_from..]
                .find(|c: char| !c.is_ascii_digit())
                .map(|n| digits_from + n)
                .unwrap_or(lower.len());
            if digits_end > digits_from {
                let number: u64 = name[digits_from..digits_end].parse().ok()?;
                let mut rest = digits_end;
                let mut declared_total = None;
                if lower[rest..].starts_with("of") {
                    let total_from = rest + 2;
                    let total_end = lower[total_from..]
                        .find(|c: char| !c.is_ascii_digit())
                        .map(|n| total_from + n)
                        .unwrap_or(lower.len());
                    if total_end > total_from {
                        declared_total = Some(name[total_from..total_end].parse().ok()?);
                        rest = total_end;
                    }
                }
                let suffix = &name[rest..];
                // The suffix is either empty or a single extension (e.g. ".mp4").
                if suffix.is_empty() || (suffix.starts_with('.') && !suffix[1..].contains('/') && !suffix[1..].contains('\\')) {
                    let base = &name[..pos];
                    if !base.is_empty() {
                        let mut final_name = String::with_capacity(base.len() + suffix.len());
                        final_name.push_str(base);
                        final_name.push_str(suffix);
                        return Some(SegmentName {
                            final_name,
                            number,
                            declared_total,
                        });
                    }
                }
            }
        }
        search_from = pos;
    }
    // Numeric final extension: name.mp4.001.
    let (stem, tail) = name.rsplit_once('.')?;
    if !stem.is_empty() && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
        let number: u64 = tail.parse().ok()?;
        return Some(SegmentName {
            final_name: stem.to_owned(),
            number,
            declared_total: None,
        });
    }
    None
}

/// Result of validating a resolved list of segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchNaming {
    /// Name of the joined file (or the explicit `/f` override).
    pub final_name: String,
    /// Numbers in paste order; empty when names carried no part markers.
    pub numbers: Vec<u64>,
    /// Whether order/missing-part checks could be done from the names.
    pub validated: bool,
}

/// Validates segment names in paste order. Never reorders: a list whose part numbers are not
/// ascending consecutive is refused, as is a list with missing parts or parts of another file.
pub fn validate_batch_names(
    names: &[String],
    override_name: Option<&str>,
) -> Result<BatchNaming, String> {
    if names.len() < 2 {
        return Err("A Telegram batch needs at least two message links".to_owned());
    }
    let override_clean = override_name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned);
    let parsed: Vec<Option<SegmentName>> = names.iter().map(|n| segment_name(n)).collect();
    if parsed.iter().any(Option::is_none) {
        if let Some(name) = override_clean {
            return Ok(BatchNaming {
                final_name: name,
                numbers: Vec::new(),
                validated: false,
            });
        }
        return Err(
            "Cannot verify part order or missing parts: segment file names need a part number \
             like .part001, or pass /f <original file name> to merge in link order anyway"
                .to_owned(),
        );
    }
    let parts: Vec<SegmentName> = parsed.into_iter().map(Option::unwrap).collect();
    let derived = &parts[0].final_name;
    if let Some(other) = parts.iter().find(|p| &p.final_name != derived) {
        return Err(format!(
            "Segment file names do not belong to one file: \"{}\" vs \"{}\"",
            derived, other.final_name
        ));
    }
    let mut seen = BTreeSet::new();
    for p in &parts {
        if !seen.insert(p.number) {
            return Err(format!("Duplicate segment number part{:03}", p.number));
        }
    }
    let numbers: Vec<u64> = parts.iter().map(|p| p.number).collect();
    let declared = parts.iter().filter_map(|p| p.declared_total).collect::<BTreeSet<_>>();
    if declared.len() > 1 {
        return Err("Segment file names disagree about the total number of parts".to_owned());
    }
    let declared_total = declared.iter().next().copied();
    if let Some(total) = declared_total {
        if total != parts.len() as u64 {
            let missing = (1..=total)
                .filter(|n| !seen.contains(n))
                .map(|n| format!("{n:03}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "Missing Telegram segment(s): part {missing} (names declare {total} parts, {} link(s) pasted)",
                parts.len()
            ));
        }
    } else {
        let max = *seen.iter().next_back().unwrap_or(&0);
        let start = if seen.contains(&0) { 0 } else { 1 };
        let missing: Vec<u64> = (start..=max).filter(|n| !seen.contains(n)).collect();
        if !missing.is_empty() {
            let missing = missing
                .iter()
                .map(|n| format!("{n:03}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "Missing Telegram segment(s): part {missing} (pasted {})",
                numbers
                    .iter()
                    .map(|n| format!("{n:03}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        // A list starting past the first part (e.g. 002, 003) is missing its beginning.
        if start == 1 && max > parts.len() as u64 {
            let missing = (1..=max)
                .filter(|n| !seen.contains(n))
                .map(|n| format!("{n:03}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "Missing Telegram segment(s): part {missing} (pasted {})",
                numbers
                    .iter()
                    .map(|n| format!("{n:03}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    // Input order must already be ascending; the link order is the merge order.
    if numbers.windows(2).any(|w| w[0] >= w[1]) {
        let mut sorted = numbers.clone();
        sorted.sort_unstable();
        return Err(format!(
            "Telegram link order does not match part numbers: pasted {}, expected {}",
            numbers
                .iter()
                .map(|n| format!("{n:03}"))
                .collect::<Vec<_>>()
                .join(", "),
            sorted
                .iter()
                .map(|n| format!("{n:03}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // Also catch a missing/duplicate sequence tail that ascending check alone can miss.
    if let Some(total) = declared_total {
        if seen.len() as u64 != total {
            let missing = (1..=total)
                .filter(|n| !seen.contains(n))
                .map(|n| format!("{n:03}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!("Missing Telegram segment(s): part {missing}"));
        }
    }
    Ok(BatchNaming {
        final_name: override_clean.unwrap_or_else(|| derived.clone()),
        numbers,
        validated: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn reads_common_segment_names() {
        let a = segment_name("batch-test.bin.part001").unwrap();
        assert_eq!(a.final_name, "batch-test.bin");
        assert_eq!(a.number, 1);
        assert_eq!(a.declared_total, None);

        let b = segment_name("clip.part03.mp4").unwrap();
        assert_eq!(b.final_name, "clip.mp4");
        assert_eq!(b.number, 3);

        let c = segment_name("clip.mp4.003").unwrap();
        assert_eq!(c.final_name, "clip.mp4");
        assert_eq!(c.number, 3);

        let d = segment_name("archive_part002of004.rar").unwrap();
        assert_eq!(d.final_name, "archive.rar");
        assert_eq!(d.number, 2);
        assert_eq!(d.declared_total, Some(4));
    }

    #[test]
    fn accepts_in_order_parts_and_derives_name() {
        let ok = validate_batch_names(
            &names(&["movie.mp4.part001", "movie.mp4.part002", "movie.mp4.part003"]),
            None,
        )
        .unwrap();
        assert_eq!(ok.final_name, "movie.mp4");
        assert_eq!(ok.numbers, vec![1, 2, 3]);
        assert!(ok.validated);
    }

    #[test]
    fn refuses_shuffled_and_missing_parts() {
        let shuffled = validate_batch_names(
            &names(&["m.part001", "m.part003", "m.part002"]),
            None,
        )
        .unwrap_err();
        assert!(shuffled.contains("order"), "{shuffled}");

        let gap = validate_batch_names(&names(&["m.part001", "m.part003"]), None).unwrap_err();
        assert!(gap.contains("Missing") && gap.contains("002"), "{gap}");

        let start = validate_batch_names(&names(&["m.part002", "m.part003"]), None).unwrap_err();
        assert!(start.contains("Missing") && start.contains("001"), "{start}");

        let declared = validate_batch_names(
            &names(&["m.part001of003", "m.part002of003"]),
            None,
        )
        .unwrap_err();
        assert!(declared.contains("Missing") && declared.contains("003"), "{declared}");

        let base = validate_batch_names(&names(&["a.part001", "b.part002"]), None).unwrap_err();
        assert!(base.contains("one file"), "{base}");
    }

    #[test]
    fn override_allows_unstructured_names() {
        let ok = validate_batch_names(&names(&["alpha.bin", "beta.bin"]), Some("joined.bin")).unwrap();
        assert_eq!(ok.final_name, "joined.bin");
        assert!(!ok.validated);
        let refused = validate_batch_names(&names(&["alpha.bin", "beta.bin"]), None).unwrap_err();
        assert!(refused.contains("part number"), "{refused}");
    }

    #[test]
    fn parses_and_deduplicates_link_lists() {
        let text = "https://t.me/c/6053303709/277\n\nhttps://t.me/c/6053303709/278\n";
        assert!(looks_like_link_list(text));
        let links = parse_link_list(text).unwrap();
        assert_eq!(links.len(), 2);
        let dup = parse_link_list(
            "https://t.me/c/6053303709/277\nhttps://t.me/c/6053303709/277",
        )
        .unwrap_err();
        assert!(dup.contains("duplicates"), "{dup}");
    }
}
