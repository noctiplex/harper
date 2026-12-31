//! Maps Harper's character spans onto UI Automation text ranges.
//!
//! Harper counts Unicode characters in the text it read. UI Automation moves through a document in
//! `TextUnit_Character` steps, and each app decides for itself how a line break or an emoji is
//! counted. Guessing wrong puts highlights over unrelated words, so every plausible way of counting
//! is tried and a position is only trusted when the text found there is the text Harper read.
//!
//! The idea of probing several counting schemes comes from the `harper-win` fork
//! (<https://github.com/1-underestimate/harper-win>, Apache-2.0).

use std::time::{Duration, Instant};

use harper_core::Span;
use uiautomation::Result;
use uiautomation::patterns::{UITextPattern, UITextRange};
use uiautomation::types::{TextPatternRangeEndpoint, TextUnit};
use windows::Win32::UI::Accessibility::IUIAutomationTextRange;

/// How many neighbouring characters must also match before a position is trusted.
const CONTEXT_CHARS: usize = 12;

/// The most repeats of a word to step through when searching for it by text.
const MAX_OCCURRENCES: usize = 40;

/// Converts the text before a position into the number of units an app counts for it.
type CountUnits = fn(&[char]) -> usize;

const COUNTING_SCHEMES: [CountUnits; 5] = [
    utf16_units,
    scalar_units,
    crlf_as_one_unit,
    lf_as_two_units,
    line_breaks_as_no_units,
];

/// Finds spans in one snapshot of one text element.
pub struct SpanLocator<'a> {
    pattern: &'a UITextPattern,
    text: &'a str,
    chars: Vec<char>,
    /// The scheme that worked last. An app is consistent, so it is tried first.
    preferred_scheme: usize,
    search_until: Option<Instant>,
}

impl<'a> SpanLocator<'a> {
    pub fn new(pattern: &'a UITextPattern, text: &'a str) -> Self {
        Self {
            pattern,
            text,
            chars: text.chars().collect(),
            preferred_scheme: 0,
            search_until: None,
        }
    }

    pub fn with_search_limit(self, limit: Duration) -> Self {
        Self {
            search_until: Some(Instant::now() + limit),
            ..self
        }
    }

    /// The characters `span` covers, or `None` when it is empty or outside the text.
    pub fn span_text(&self, span: Span<char>) -> Option<String> {
        let chars = self.chars.get(span.start..span.end)?;
        (!chars.is_empty()).then(|| chars.iter().collect())
    }

    /// The range covering `span`, or `None` when no position could be verified.
    pub fn locate(&mut self, span: Span<char>) -> Option<UITextRange> {
        let expected = self.span_text(span)?;
        let context = context_span(&self.chars, span);
        let expected_context = self.span_text(context)?;

        let preferred = self.preferred_scheme;
        let schemes = std::iter::once(preferred)
            .chain((0..COUNTING_SCHEMES.len()).filter(|index| *index != preferred));
        let mut tried = Vec::with_capacity(COUNTING_SCHEMES.len());

        for index in schemes {
            let count = COUNTING_SCHEMES[index];
            let context_units = units_for(&self.chars, context, count);

            // Most schemes agree on plain text, and each attempt costs several calls into the app.
            if tried.contains(&context_units) {
                continue;
            }
            tried.push(context_units);

            if !self.reads_as(context_units, &expected_context) {
                continue;
            }

            let (start, len) = units_for(&self.chars, span, count);
            if let Ok(range) = self.range_at(start, len)
                && range_reads_as(&range, &expected)
            {
                self.preferred_scheme = index;
                return Some(range);
            }
        }

        self.locate_by_search(span, &expected)
            .filter(|range| surroundings_read_as(range, span, context, &expected_context))
    }

    fn is_out_of_time(&self) -> bool {
        self.search_until
            .is_some_and(|until| Instant::now() >= until)
    }

    fn reads_as(&self, (start, len): (usize, usize), expected: &str) -> bool {
        self.range_at(start, len)
            .is_ok_and(|range| range_reads_as(&range, expected))
    }

    fn range_at(&self, start: usize, len: usize) -> Result<UITextRange> {
        // `UITextRange::clone` shares the underlying range, so ask the app for a fresh one.
        let range = self.pattern.get_document_range()?;
        range.move_endpoint_by_range(
            TextPatternRangeEndpoint::End,
            &range,
            TextPatternRangeEndpoint::Start,
        )?;
        // Moving the end first keeps the start from passing it and dragging it along.
        range.move_endpoint_by_unit(
            TextPatternRangeEndpoint::End,
            TextUnit::Character,
            (start + len) as i32,
        )?;
        range.move_endpoint_by_unit(
            TextPatternRangeEndpoint::Start,
            TextUnit::Character,
            start as i32,
        )?;
        Ok(range)
    }

    /// Asks the app to find the text itself, stepping to the same occurrence Harper flagged.
    fn locate_by_search(&self, span: Span<char>, expected: &str) -> Option<UITextRange> {
        let occurrence = occurrence_index(self.text, &self.chars, span, expected)?;
        if occurrence >= MAX_OCCURRENCES || self.is_out_of_time() {
            return None;
        }

        let remaining = self.pattern.get_document_range().ok()?;
        for _ in 0..occurrence {
            if self.is_out_of_time() {
                return None;
            }
            let skipped = remaining.find_text(expected, false, false).ok()?;
            remaining
                .move_endpoint_by_range(
                    TextPatternRangeEndpoint::Start,
                    &skipped,
                    TextPatternRangeEndpoint::End,
                )
                .ok()?;
        }

        let found = remaining.find_text(expected, false, false).ok()?;
        range_reads_as(&found, expected).then_some(found)
    }
}

pub fn range_reads_as(range: &UITextRange, expected: &str) -> bool {
    range.get_text(-1).is_ok_and(|text| text == expected)
}

fn surroundings_read_as(
    range: &UITextRange,
    span: Span<char>,
    context: Span<char>,
    expected: &str,
) -> bool {
    let raw: &IUIAutomationTextRange = range.as_ref();
    let Ok(widened) = (unsafe { raw.Clone() }).map(UITextRange::from) else {
        return false;
    };
    let before = span.start - context.start;
    let after = context.end - span.end;

    widened
        .move_endpoint_by_unit(
            TextPatternRangeEndpoint::Start,
            TextUnit::Character,
            -(before as i32),
        )
        .and_then(|_| {
            widened.move_endpoint_by_unit(
                TextPatternRangeEndpoint::End,
                TextUnit::Character,
                after as i32,
            )
        })
        .is_ok_and(|_| range_reads_as(&widened, expected))
}

/// `span` widened by a few characters each way, without crossing a line break.
///
/// A one-letter span can match by accident almost anywhere. Its neighbours make that unlikely.
fn context_span(chars: &[char], span: Span<char>) -> Span<char> {
    let is_break = |c: &char| matches!(c, '\n' | '\r');

    let before = chars[..span.start]
        .iter()
        .rev()
        .take(CONTEXT_CHARS)
        .take_while(|c| !is_break(c))
        .count();
    let after = chars[span.end..]
        .iter()
        .take(CONTEXT_CHARS)
        .take_while(|c| !is_break(c))
        .count();

    Span::new(span.start - before, span.end + after)
}

fn units_for(chars: &[char], span: Span<char>, count: CountUnits) -> (usize, usize) {
    (
        count(&chars[..span.start]),
        count(&chars[span.start..span.end]),
    )
}

/// Which non-overlapping occurrence of `expected` sits exactly at `span`.
fn occurrence_index(text: &str, chars: &[char], span: Span<char>, expected: &str) -> Option<usize> {
    let byte_start: usize = chars[..span.start].iter().map(|c| c.len_utf8()).sum();
    text.match_indices(expected)
        .position(|(start, _)| start == byte_start)
}

fn utf16_units(chars: &[char]) -> usize {
    chars.iter().map(|c| c.len_utf16()).sum()
}

fn scalar_units(chars: &[char]) -> usize {
    chars.len()
}

/// For apps that treat a Windows line break as a single step.
fn crlf_as_one_unit(chars: &[char]) -> usize {
    let pairs = chars
        .windows(2)
        .filter(|pair| *pair == ['\r', '\n'])
        .count();
    utf16_units(chars) - pairs
}

/// For apps that report `\n` but still count the original `\r\n`.
fn lf_as_two_units(chars: &[char]) -> usize {
    let lone_breaks = chars
        .iter()
        .enumerate()
        .filter(|(index, c)| **c == '\n' && (*index == 0 || chars[index - 1] != '\r'))
        .count();
    utf16_units(chars) + lone_breaks
}

/// For web-based editors that add line breaks between blocks which hold no position of their own.
fn line_breaks_as_no_units(chars: &[char]) -> usize {
    chars
        .iter()
        .filter(|c| !matches!(c, '\n' | '\r'))
        .map(|c| c.len_utf16())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    #[test]
    fn schemes_agree_on_plain_text() {
        let text = chars("I ate an banana");
        for count in COUNTING_SCHEMES {
            assert_eq!(count(&text), 15);
        }
    }

    #[test]
    fn schemes_count_line_breaks_and_emoji_differently() {
        let windows = chars("a\r\nb");
        assert_eq!(utf16_units(&windows), 4);
        assert_eq!(crlf_as_one_unit(&windows), 3);
        assert_eq!(lf_as_two_units(&windows), 4);
        assert_eq!(line_breaks_as_no_units(&windows), 2);

        assert_eq!(lf_as_two_units(&chars("a\nb")), 4);

        let emoji = chars("😸b");
        assert_eq!(utf16_units(&emoji), 3);
        assert_eq!(scalar_units(&emoji), 2);
    }

    #[test]
    fn context_stops_at_line_breaks_and_text_edges() {
        let text = chars("one\ntwo a six\nend");
        // The lone "a" on the second line.
        let context = context_span(&text, Span::new(8, 9));
        let covered: String = text[context.start..context.end].iter().collect();
        assert_eq!(covered, "two a six");

        let whole = chars("a");
        assert_eq!(context_span(&whole, Span::new(0, 1)), Span::new(0, 1));
    }

    #[test]
    fn occurrences_are_counted_up_to_the_flagged_one() {
        let text = "teh cat 😸 and teh dog";
        let all = chars(text);
        assert_eq!(
            occurrence_index(text, &all, Span::new(0, 3), "teh"),
            Some(0)
        );
        assert_eq!(
            occurrence_index(text, &all, Span::new(14, 17), "teh"),
            Some(1)
        );
        assert_eq!(occurrence_index(text, &all, Span::new(1, 4), "teh"), None);
    }
}
