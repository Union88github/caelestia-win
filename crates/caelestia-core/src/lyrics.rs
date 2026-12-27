//! LRC parser and LRCLIB search-result matcher (platform-independent).

use serde::Deserialize;

/// What identifies a song when asking for its lyrics.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrackKey {
    pub title: String,
    pub artist: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LyricLine {
    pub time: f64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lyrics {
    pub lines: Vec<LyricLine>,
    pub synced: bool,
}

impl Lyrics {
    /// Index of the line being sung at `position` seconds; None before the first line or when unsynced.
    pub fn line_at(&self, position: f64) -> Option<usize> {
        if !self.synced || self.lines.is_empty() || !position.is_finite() {
            return None;
        }
        let next = self.lines.partition_point(|line| line.time <= position);
        next.checked_sub(1)
    }
}

/// `[mm:ss.xx]` / `[mm:ss.xxx]` / `[mm:ss]`, several stamps per line, `[offset:+/-ms]`,
/// metadata tags skipped, sorted by time; keep empty lines (instrumental gaps).
pub fn parse_lrc(text: &str) -> Vec<LyricLine> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut offset_ms: i64 = 0;
    let mut lines = Vec::new();
    let mut stamps = Vec::new();

    for raw_line in text.lines() {
        let mut rest = raw_line.trim();
        if rest.is_empty() {
            continue;
        }
        stamps.clear();
        while rest.starts_with('[') {
            let Some(close) = rest.find(']') else {
                break;
            };
            let tag = &rest[1..close];
            if let Some(secs) = parse_timestamp(tag) {
                stamps.push(secs);
                rest = rest[close + 1..].trim_start_matches([' ', '\t']);
            } else {
                if stamps.is_empty()
                    && let Some(ms) = parse_offset_tag(tag)
                {
                    offset_ms = ms;
                }
                break;
            }
        }
        if stamps.is_empty() {
            continue;
        }
        let lyric = rest.trim().to_string();
        for &time in &stamps {
            lines.push(LyricLine {
                time,
                text: lyric.clone(),
            });
        }
    }

    if offset_ms != 0 {
        let shift = offset_ms as f64 / 1000.0;
        for line in &mut lines {
            line.time = (line.time - shift).max(0.0);
        }
    }

    lines.sort_by(|a, b| a.time.total_cmp(&b.time));
    lines
}

fn parse_timestamp(tag: &str) -> Option<f64> {
    let (min_str, rest) = tag.split_once(':')?;
    if min_str.is_empty() || !min_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let minutes: u64 = min_str.parse().ok()?;

    let (sec_str, frac_opt) = match rest.split_once('.') {
        Some((s, f)) => (s, Some(f)),
        None => match rest.split_once(':') {
            Some((s, f)) => (s, Some(f)),
            None => (rest, None),
        },
    };
    if !(1..=2).contains(&sec_str.len()) || !sec_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds: u64 = sec_str.parse().ok()?;
    if seconds >= 60 {
        return None;
    }

    let frac = match frac_opt {
        Some(f) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let capped = &f[..f.len().min(9)];
            let val: u64 = capped.parse().ok()?;
            val as f64 / 10f64.powi(capped.len() as i32)
        }
        None => 0.0,
    };

    let total = minutes as f64 * 60.0 + seconds as f64 + frac;
    total.is_finite().then_some(total)
}

fn parse_offset_tag(tag: &str) -> Option<i64> {
    let (key, val) = tag.split_once(':')?;
    if !key.trim().eq_ignore_ascii_case("offset") {
        return None;
    }
    val.trim().parse::<i64>().ok()
}

fn parse_plain(text: &str) -> Vec<LyricLine> {
    let mut lines: Vec<LyricLine> = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .lines()
        .map(|l| LyricLine {
            time: 0.0,
            text: l.trim().to_string(),
        })
        .collect();
    while lines.first().is_some_and(|l| l.text.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.text.is_empty()) {
        lines.pop();
    }
    lines
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchEntry {
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    #[serde(default)]
    synced_lyrics: Option<String>,
    #[serde(default)]
    plain_lyrics: Option<String>,
}

/// Best match from LRCLIB `/api/search` JSON for a track `duration` seconds long (0 if unknown):
/// prefer synced over plain, close duration; skip instrumentals.
/// Returns `Err` when `json` is not a valid search array response.
pub fn parse_best_match(json: &str, duration: f64) -> Result<Option<Lyrics>, serde_json::Error> {
    let entries: Vec<SearchEntry> = serde_json::from_str(json)?;
    let target = (duration.is_finite() && duration > 0.0).then_some(duration);

    let mut best: Option<(bool, f64, Vec<LyricLine>)> = None;

    for entry in entries {
        if entry.instrumental {
            continue;
        }
        let candidate = entry
            .synced_lyrics
            .as_deref()
            .map(parse_lrc)
            .filter(|lines| lines.iter().any(|l| !l.text.is_empty()))
            .map(|lines| (true, lines))
            .or_else(|| {
                entry
                    .plain_lyrics
                    .as_deref()
                    .map(parse_plain)
                    .filter(|lines| !lines.is_empty())
                    .map(|lines| (false, lines))
            });
        let Some((synced, lines)) = candidate else {
            continue;
        };

        let diff = match target {
            Some(t) => entry
                .duration
                .filter(|d| d.is_finite() && *d > 0.0)
                .map_or(f64::INFINITY, |d| (d - t).abs()),
            None => 0.0,
        };

        let is_better = match &best {
            None => true,
            Some((best_synced, best_diff, _)) => {
                (synced && !*best_synced) || (synced == *best_synced && diff < *best_diff)
            }
        };
        if is_better {
            best = Some((synced, diff, lines));
        }
    }

    Ok(best.map(|(synced, _, lines)| Lyrics { lines, synced }))
}

/// Best match from LRCLIB `/api/search` JSON for a track `duration` seconds long (0 if unknown):
/// prefer synced over plain, close duration; skip instrumentals.
pub fn best_match(json: &str, duration: f64) -> Option<Lyrics> {
    parse_best_match(json, duration).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn parse_lrc_timestamps_multi_stamps_gaps_and_metadata() {
        let input = "\u{feff}[ti:Sample Track]\n\
                     [ar:Example Band]\n\
                     [length:02:10]\n\
                     [00:10.50]Second line\n\
                     [00:02.125]First line\n\
                     [00:15]\n\
                     [00:05.00][00:25.25]Repeated chorus\n\
                     [00:30.00] [not a stamp] Bracketed text\n\
                     not a timestamped line\n";
        let lines = parse_lrc(input);
        assert_eq!(lines.len(), 6);
        assert!(approx(lines[0].time, 2.125) && lines[0].text == "First line");
        assert!(approx(lines[1].time, 5.0) && lines[1].text == "Repeated chorus");
        assert!(approx(lines[2].time, 10.5) && lines[2].text == "Second line");
        assert!(approx(lines[3].time, 15.0) && lines[3].text.is_empty());
        assert!(approx(lines[4].time, 25.25) && lines[4].text == "Repeated chorus");
        assert!(approx(lines[5].time, 30.0) && lines[5].text == "[not a stamp] Bracketed text");
    }

    #[test]
    fn parse_lrc_applies_positive_and_negative_offset() {
        // Positive offset shifts lyrics earlier and clamps at 0.
        let earlier = "[offset:+500]\n[00:00.20]Intro\n[00:10.00]Verse\n";
        let lines = parse_lrc(earlier);
        assert_eq!(lines.len(), 2);
        assert!(approx(lines[0].time, 0.0));
        assert!(approx(lines[1].time, 9.5));

        // Negative offset delays lyrics later.
        let later = "[00:01.00]Start\n[OFFSET:-750]\n";
        let lines = parse_lrc(later);
        assert_eq!(lines.len(), 1);
        assert!(approx(lines[0].time, 1.75));
    }

    #[test]
    fn line_at_handles_boundaries_gaps_and_unsynced() {
        let synced = Lyrics {
            lines: parse_lrc("[00:05.00]Alpha\n[00:10.00]\n[00:15.00]Beta\n"),
            synced: true,
        };
        assert_eq!(synced.line_at(0.0), None);
        assert_eq!(synced.line_at(4.999), None);
        assert_eq!(synced.line_at(5.0), Some(0));
        assert_eq!(synced.line_at(9.99), Some(0));
        assert_eq!(synced.line_at(10.0), Some(1));
        assert_eq!(synced.line_at(14.5), Some(1));
        assert_eq!(synced.line_at(15.0), Some(2));
        assert_eq!(synced.line_at(99.0), Some(2));
        assert_eq!(synced.line_at(f64::NAN), None);

        let unsynced = Lyrics {
            lines: vec![LyricLine { time: 0.0, text: "Alpha".into() }],
            synced: false,
        };
        assert_eq!(unsynced.line_at(5.0), None);
    }

    #[test]
    fn best_match_prefers_synced_and_closest_duration_and_skips_instrumentals() {
        let json = r#"[
            {
                "duration": 200.0,
                "instrumental": true,
                "syncedLyrics": "[00:01.00]Should be ignored",
                "plainLyrics": "Should be ignored"
            },
            {
                "duration": 200.0,
                "instrumental": false,
                "syncedLyrics": null,
                "plainLyrics": "Plain exact duration"
            },
            {
                "duration": 240.0,
                "instrumental": false,
                "syncedLyrics": "[00:02.00]Far synced",
                "plainLyrics": "Far plain"
            },
            {
                "duration": 202.0,
                "instrumental": false,
                "syncedLyrics": "[00:03.00]Close synced",
                "plainLyrics": "Close plain"
            }
        ]"#;

        let matched = best_match(json, 200.0).expect("should find match");
        assert!(matched.synced);
        assert_eq!(matched.lines.len(), 1);
        assert_eq!(matched.lines[0].text, "Close synced");
    }

    #[test]
    fn best_match_falls_back_to_plain_and_unknown_duration_keeps_order() {
        let plain_only = r#"[
            {"duration": 180, "instrumental": false, "syncedLyrics": "", "plainLyrics": "\nFirst stanza\n\nSecond stanza\n"},
            {"duration": 181, "instrumental": false, "syncedLyrics": null, "plainLyrics": "Other"}
        ]"#;
        let matched = best_match(plain_only, 0.0).expect("should match plain");
        assert!(!matched.synced);
        assert_eq!(matched.lines.len(), 3);
        assert_eq!(matched.lines[0].text, "First stanza");
        assert_eq!(matched.lines[1].text, "");
        assert_eq!(matched.lines[2].text, "Second stanza");

        // Unknown duration: first synced wins over later synced.
        let tie = r#"[
            {"duration": 120, "instrumental": false, "syncedLyrics": "[00:01.00]First"},
            {"duration": 180, "instrumental": false, "syncedLyrics": "[00:01.00]Second"}
        ]"#;
        let matched = best_match(tie, 0.0).expect("should match first synced");
        assert_eq!(matched.lines[0].text, "First");
    }

    #[test]
    fn best_match_returns_none_for_errors_or_only_instrumentals() {
        assert_eq!(best_match("[]", 180.0), None);
        assert_eq!(best_match(r#"{"statusCode":400,"message":"bad"}"#, 180.0), None);
        assert_eq!(
            best_match(r#"[{"duration":180,"instrumental":true,"syncedLyrics":"[00:01.00]Hi"}]"#, 180.0),
            None
        );
        assert_eq!(parse_best_match("[]", 180.0).unwrap(), None);
        assert!(parse_best_match(r#"{"statusCode":400,"message":"bad"}"#, 180.0).is_err());
        assert!(parse_best_match("<html>502 Bad Gateway</html>", 180.0).is_err());
    }
}
