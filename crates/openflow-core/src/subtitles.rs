//! Pure SubRip (SRT) subtitle parsing.

/// A single subtitle cue with timestamps in seconds.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleCue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

const MAX_CUES: usize = 5000;
const MAX_TEXT_CHARS: usize = 2000;

/// Parse SRT text into cues sorted by start time.
///
/// Malformed blocks, empty cues, and cues whose end is not after their start
/// are skipped. Never panics on arbitrary input.
pub fn parse_srt(input: &str) -> Vec<SubtitleCue> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");

    let mut cues = Vec::new();
    let mut block: Vec<&str> = Vec::new();

    for line in normalized.split('\n') {
        if line.trim().is_empty() {
            if !block.is_empty() {
                if let Some(cue) = parse_block(&block) {
                    cues.push(cue);
                }
                block.clear();
            }
        } else {
            block.push(line);
        }
    }
    if !block.is_empty() {
        if let Some(cue) = parse_block(&block) {
            cues.push(cue);
        }
    }

    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    cues.truncate(MAX_CUES);
    cues
}

/// Parse one blank-line-delimited block into a cue, if it is valid.
fn parse_block(lines: &[&str]) -> Option<SubtitleCue> {
    let first = lines.first()?.trim();
    let is_index = !first.is_empty() && first.chars().all(|c| c.is_ascii_digit());

    let timing_idx = usize::from(is_index);
    let timing_line = lines.get(timing_idx)?;
    let (start, end) = parse_timing_line(timing_line)?;

    if !(end > start) {
        return None;
    }

    let text_lines: Vec<&str> = lines
        .get(timing_idx + 1..)?
        .iter()
        .map(|line| line.trim_end())
        .collect();
    let text = text_lines.join("\n").trim().to_string();
    if text.is_empty() {
        return None;
    }

    let text: String = text.chars().take(MAX_TEXT_CHARS).collect();
    Some(SubtitleCue { start, end, text })
}

/// Parse a `HH:MM:SS,mmm --> HH:MM:SS,mmm` timing line.
fn parse_timing_line(line: &str) -> Option<(f64, f64)> {
    let mut parts = line.split("-->");
    let start = parts.next()?;
    let end = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let start = parse_timestamp(start.trim())?;
    let end = parse_timestamp(end.trim())?;
    Some((start, end))
}

/// Parse a timestamp such as `00:01:02,500` into seconds.
fn parse_timestamp(raw: &str) -> Option<f64> {
    let mut parts = raw.split(':');
    let hours = parts.next()?;
    let minutes = parts.next()?;
    let seconds_part = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let hours = parse_digits(hours)?;
    if minutes.len() != 2 || !minutes.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let minutes: u64 = minutes.parse().ok()?;
    if minutes >= 60 {
        return None;
    }

    let sep_idx = seconds_part.find([',', '.'])?;
    let (secs, millis) = seconds_part.split_at(sep_idx);
    let millis = &millis[1..];
    if secs.len() != 2 || !secs.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let secs: u64 = secs.parse().ok()?;
    if secs >= 60 {
        return None;
    }
    if millis.len() != 3 || !millis.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let millis: u64 = millis.parse().ok()?;

    let total_ms = hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(secs.checked_mul(1000)?)?
        .checked_add(millis)?;
    let seconds = total_ms as f64 / 1000.0;
    if seconds.is_finite() {
        Some(seconds)
    } else {
        None
    }
}

/// Parse a non-empty string of ASCII digits into a u64.
fn parse_digits(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_single_cue() {
        let cues = parse_srt("1\n00:00:01,000 --> 00:00:02,500\nHello world\n");
        assert_eq!(
            cues,
            vec![SubtitleCue {
                start: 1.0,
                end: 2.5,
                text: "Hello world".to_string(),
            }]
        );
    }

    #[test]
    fn parses_multiple_cues() {
        let input =
            "1\n00:00:01,000 --> 00:00:02,000\nFirst\n\n2\n00:00:03,000 --> 00:00:04,000\nSecond\n";
        let cues = parse_srt(input);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "First");
        assert_eq!(cues[1].text, "Second");
        assert_eq!(cues[1].start, 3.0);
        assert_eq!(cues[1].end, 4.0);
    }

    #[test]
    fn strips_bom_and_normalizes_crlf() {
        let input = "\u{feff}1\r\n00:00:01,000 --> 00:00:02,000\r\nLine one\r\n\r\n2\r00:00:03,000 --> 00:00:04,000\rLine two\r";
        let cues = parse_srt(input);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "Line one");
        assert_eq!(cues[1].text, "Line two");
    }

    #[test]
    fn joins_multiline_text_and_trims_lines() {
        let input = "1\n00:00:01,000 --> 00:00:02,000\n  Hello   \n    World  \n";
        let cues = parse_srt(input);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Hello\n    World");
    }

    #[test]
    fn accepts_dot_millisecond_separator() {
        let input = "1\n00:00:01.250   -->   00:00:02.750\nDot\n";
        let cues = parse_srt(input);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start, 1.25);
        assert_eq!(cues[0].end, 2.75);
    }

    #[test]
    fn skips_malformed_timing_and_invalid_ranges() {
        let input = concat!(
            "1\nnot a timing line\nBad\n\n",
            "2\n00:00:xx,000 --> 00:00:02,000\nBad\n\n",
            "3\n00:00:01,000 --> 00:00:01,000\nZero\n\n",
            "4\n00:00:05,000 --> 00:00:04,000\nReversed\n\n",
            "5\n00:00:06,000 --> 00:00:07,000\nGood\n"
        );
        let cues = parse_srt(input);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Good");
    }

    #[test]
    fn skips_empty_text() {
        let input = "1\n00:00:01,000 --> 00:00:02,000\n\n2\n00:00:03,000 --> 00:00:04,000\n\n";
        assert!(parse_srt(input).is_empty());
    }

    #[test]
    fn empty_input_returns_no_cues() {
        assert!(parse_srt("").is_empty());
        assert!(parse_srt("\n\n\r\n").is_empty());
    }

    #[test]
    fn sorts_out_of_order_cues_stably() {
        let input = concat!(
            "1\n00:00:05,000 --> 00:00:06,000\nLate\n\n",
            "2\n00:00:01,000 --> 00:00:02,000\nEarly A\n\n",
            "3\n00:00:01,000 --> 00:00:03,000\nEarly B\n"
        );
        let cues = parse_srt(input);
        let texts: Vec<&str> = cues.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["Early A", "Early B", "Late"]);
    }

    #[test]
    fn caps_text_length_and_cue_count() {
        let long_text = "a".repeat(2500);
        let input = format!("1\n00:00:01,000 --> 00:00:02,000\n{}\n", long_text);
        let cues = parse_srt(&input);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text.chars().count(), 2000);

        let many: String = (0..5100)
            .map(|i| {
                format!(
                    "{}\n00:00:{:02},000 --> 00:00:{:02},500\nCue {}\n\n",
                    i + 1,
                    i % 60,
                    i % 60,
                    i
                )
            })
            .collect();
        assert_eq!(parse_srt(&many).len(), 5000);
    }
}
