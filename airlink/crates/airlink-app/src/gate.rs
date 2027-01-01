//! The display gate (HANDOFF 3.7) and the pure helpers around it: trusted
//! match, fitting length, which lyric line to show, status text.

use airlink_lyrics::text::{fold, same_artist};
use airlink_lyrics::{clean, Lyrics};

/// Duration tolerance of a trusted match.
pub const TRUST_DURATION_MS: u64 = 2_000;
/// Lyrics run without waiting for the audio check when their length is less than this off.
pub const RUN_DURATION_MS: u64 = 3_000;
/// Confidence at or above which the label says "high".
pub const HIGH_CONFIDENCE: f32 = 0.75;

/// What the aligner says, reduced to what the gate needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlignKind {
    /// No aligner yet (lookup running, or no audio).
    None,
    Guessing,
    Synced,
    Unsure,
    Instrumental,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timing {
    /// Offset measured from the audio.
    Aligned,
    /// Plain song position (plus a remembered offset, if any).
    SongPosition,
    /// Song position, and the line times themselves are guessed (lyrics without times).
    Estimated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HideWhy {
    /// The source gave no usable song position yet.
    WaitingPosition,
    /// The audio check is still running.
    Checking,
    /// The audio check gave up and nothing else vouches for the lyrics.
    NotConfirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Show(Timing),
    Hide(HideWhy),
}

#[derive(Clone, Copy, Debug)]
pub struct GateInput {
    pub align: AlignKind,
    /// Clean source, names equal after normalisation, duration within 2 s.
    pub trusted: bool,
    /// Remembered in the match memory, or picked by the user.
    pub confirmed: bool,
    /// Names and length fit ([`length_fits`]): enough to show the lyrics, not to call them identified.
    pub fits: bool,
    /// The line times are a guess: there is nothing the aligner could check.
    pub estimated: bool,
    /// The source reports a song position.
    pub pos_known: bool,
}

/// HANDOFF 3.7: aligner confident -> show (synced); else trusted match ->
/// show from the song position; else user-confirmed -> show; else names and
/// length fit -> show, unless the audio has no voice; else nothing.
pub fn decide(i: &GateInput) -> Gate {
    if !i.pos_known {
        return Gate::Hide(HideWhy::WaitingPosition);
    }
    if i.estimated {
        return Gate::Show(Timing::Estimated);
    }
    if i.align == AlignKind::Synced {
        return Gate::Show(Timing::Aligned);
    }
    if i.trusted || i.confirmed || (i.fits && i.align != AlignKind::Instrumental) {
        return Gate::Show(Timing::SongPosition);
    }
    match i.align {
        AlignKind::None | AlignKind::Guessing => Gate::Hide(HideWhy::Checking),
        _ => Gate::Hide(HideWhy::NotConfirmed),
    }
}

/// Both lengths are known and less than [`RUN_DURATION_MS`] apart (user decision 2026-12-31).
pub fn length_fits(song_ms: Option<u64>, lyrics_ms: Option<u64>) -> bool {
    matches!((song_ms, lyrics_ms), (Some(a), Some(b)) if a > 0 && b > 0 && a.abs_diff(b) < RUN_DURATION_MS)
}

/// What the player reports (the part that matters for trust).
#[derive(Clone, Debug)]
pub struct TrustInput<'a> {
    /// Artist is a real artist, not an uploader (AirPlay, Spotify, ...).
    pub clean_source: bool,
    pub src_artist: &'a str,
    pub src_title: &'a str,
    pub src_duration_ms: Option<u64>,
    pub cand_artist: &'a str,
    pub cand_title: &'a str,
    pub cand_duration_ms: Option<u64>,
}

/// The trusted-match rule of HANDOFF 3.7: artist and title equal, length within
/// +-2 s; both durations must be known.
/// - Clean source (AirPlay, Spotify, ...): equal after normalisation, so tags like
///   "(Remastered 2011)" on the sender side are allowed.
/// - Other source (a browser playing SoundCloud or YouTube): the names exactly as
///   reported must equal the lyrics' names (case, accents and punctuation folded,
///   nothing cleaned away). "Song (Official Video)" or a channel name as artist
///   is not trusted. User decision 2026-12-14.
/// - Spaces in the artist do not count: SoundCloud says "fayewebster". In the title
///   they do ("Nowhere", "Now Here").
pub fn trusted_match(t: &TrustInput<'_>) -> bool {
    if t.src_artist.trim().is_empty() || t.src_title.trim().is_empty() {
        return false;
    }
    let (Some(a), Some(b)) = (t.src_duration_ms, t.cand_duration_ms) else {
        return false;
    };
    if a.abs_diff(b) > TRUST_DURATION_MS {
        return false;
    }
    let cand_title = fold(t.cand_title);
    if cand_title.is_empty() {
        return false;
    }
    if !t.clean_source {
        return fold(t.src_title) == cand_title && same_artist(t.src_artist, t.cand_artist);
    }
    let title_ok = fold(t.src_title) == cand_title || {
        // "Song (Remastered 2011)", "Song - Live" etc. on the sender side.
        let c = clean(t.src_title, None);
        fold(&c.title) == cand_title || c.title_variants.iter().any(|v| fold(v) == cand_title)
    };
    let artist_ok = same_artist(t.src_artist, t.cand_artist) || {
        let c = clean("x", Some(t.src_artist));
        c.artist_candidates.iter().any(|v| same_artist(v, t.cand_artist))
    };
    title_ok && artist_ok
}

/// Apps whose artist field is a real artist (not a browser tab or uploader).
pub fn is_clean_pc_app(session_id: &str) -> bool {
    let s = session_id.to_ascii_lowercase();
    ["spotify", "applemusic", "apple music", "itunes", "tidal", "deezer", "amazonmusic", "amazon music", "foobar", "musicbee", "zunemusic", "media.player"]
        .iter()
        .any(|k| s.contains(k))
}

/// Current and next line text for LRC time `lrc_ms`. Blank lines (breaks)
/// give `None` for the current line; `next` skips breaks.
pub fn lines_at(l: &Lyrics, lrc_ms: i64) -> (Option<String>, Option<String>) {
    let idx = l.lines.partition_point(|x| x.t_ms <= lrc_ms);
    let cur = idx.checked_sub(1).and_then(|i| l.lines.get(i)).filter(|x| !x.text.trim().is_empty()).map(|x| x.text.clone());
    let next = l.lines.iter().skip(idx).find(|x| !x.text.trim().is_empty()).map(|x| x.text.clone());
    (cur, next)
}

/// LRC start times around `lrc_ms`: the current line's start (when it has text) and, when the very next
/// line has text, that line's start. Lets a client switch to the next line on its own clock.
pub fn line_starts_at(l: &Lyrics, lrc_ms: i64) -> (Option<i64>, Option<i64>) {
    let idx = l.lines.partition_point(|x| x.t_ms <= lrc_ms);
    let cur = idx.checked_sub(1).and_then(|i| l.lines.get(i)).filter(|x| !x.text.trim().is_empty()).map(|x| x.t_ms);
    let next = l.lines.get(idx).filter(|x| !x.text.trim().is_empty()).map(|x| x.t_ms);
    (cur, next)
}

/// "+3.2 s" style.
pub fn fmt_offset(ms: i64) -> String {
    format!("{:+.1} s", ms as f64 / 1000.0)
}

pub fn confidence_label(c: f32) -> &'static str {
    if c >= HIGH_CONFIDENCE { "high" } else { "medium" }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Idle,
    Searching,
    Synced,
    SongPosition,
    Estimated,
    Checking,
    Hidden,
    Instrumental,
    TextOnly,
    NotFound,
    Waiting,
    Error,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gi(align: AlignKind, trusted: bool, confirmed: bool, pos: bool) -> GateInput {
        GateInput { align, trusted, confirmed, fits: false, estimated: false, pos_known: pos }
    }

    #[test]
    fn gate_order() {
        use AlignKind::*;
        assert_eq!(decide(&gi(Synced, false, false, true)), Gate::Show(Timing::Aligned));
        assert_eq!(decide(&gi(Unsure, true, false, true)), Gate::Show(Timing::SongPosition));
        assert_eq!(decide(&gi(Guessing, false, true, true)), Gate::Show(Timing::SongPosition));
        assert_eq!(decide(&gi(Guessing, false, false, true)), Gate::Hide(HideWhy::Checking));
        assert_eq!(decide(&gi(None, false, false, true)), Gate::Hide(HideWhy::Checking));
        assert_eq!(decide(&gi(Unsure, false, false, true)), Gate::Hide(HideWhy::NotConfirmed));
        assert_eq!(decide(&gi(Instrumental, false, false, true)), Gate::Hide(HideWhy::NotConfirmed));
        assert_eq!(decide(&gi(Synced, true, true, false)), Gate::Hide(HideWhy::WaitingPosition));
    }

    #[test]
    fn a_fitting_length_shows_until_the_audio_has_no_voice() {
        use AlignKind::*;
        let g = |align, pos| decide(&GateInput { fits: true, ..gi(align, false, false, pos) });
        for a in [None, Guessing, Unsure] {
            assert_eq!(g(a, true), Gate::Show(Timing::SongPosition), "{a:?}");
        }
        assert_eq!(g(Synced, true), Gate::Show(Timing::Aligned), "the aligner takes over");
        assert_eq!(g(Instrumental, true), Gate::Hide(HideWhy::NotConfirmed));
        assert_eq!(g(Guessing, false), Gate::Hide(HideWhy::WaitingPosition));
        let e = |pos| decide(&GateInput { estimated: true, ..gi(None, true, true, pos) });
        assert_eq!((e(true), e(false)), (Gate::Show(Timing::Estimated), Gate::Hide(HideWhy::WaitingPosition)));
    }

    #[test]
    fn less_than_three_seconds() {
        let song = Some(224_709);
        assert!(length_fits(song, Some(225_000)));
        assert!(length_fits(song, Some(224_709 + 2_999)) && length_fits(song, Some(224_709 - 2_999)));
        assert!(!length_fits(song, Some(224_709 + 3_000)) && !length_fits(song, Some(224_709 - 3_000)));
        assert!(!length_fits(song, Option::None) && !length_fits(Option::None, song) && !length_fits(Option::None, Option::None));
        assert!(!length_fits(Some(0), Some(1_000)), "0 is not a length");
    }

    #[test]
    fn a_glued_artist_name_is_trusted_a_glued_title_is_not() {
        let t = |artist, title| {
            trusted_match(&TrustInput {
                clean_source: false,
                src_artist: artist,
                src_title: title,
                src_duration_ms: Some(224_709),
                cand_artist: "Faye Webster",
                cand_title: "In A Good Way",
                cand_duration_ms: Some(225_000),
            })
        };
        assert!(t("fayewebster", "In A Good Way") && t("faye-webster", "in a good way"));
        assert!(!t("fayewest", "In A Good Way") && !t("fayewebstermusic", "In A Good Way"));
        assert!(!t("fayewebster", "InA GoodWay"));
    }

    fn ti<'a>(artist: &'a str, title: &'a str, dur: Option<u64>) -> TrustInput<'a> {
        TrustInput {
            clean_source: true,
            src_artist: artist,
            src_title: title,
            src_duration_ms: dur,
            cand_artist: "Chek",
            cand_title: "Mariela!?",
            cand_duration_ms: Some(254_000),
        }
    }

    #[test]
    fn trusted_match_rules() {
        assert!(trusted_match(&ti("CHEK", "Mariela!?", Some(253_600))));
        assert!(trusted_match(&ti("chek", "Mariela!? (Remastered 2011)", Some(255_900))));
        assert!(!trusted_match(&ti("CHEK", "Mariela!?", Some(257_000))), "3 s off");
        assert!(!trusted_match(&ti("CHEK", "Mariela!?", None)), "duration unknown");
        assert!(!trusted_match(&ti("Someone Else", "Mariela!?", Some(254_000))));
        assert!(!trusted_match(&ti("CHEK", "Other Song", Some(254_000))));
        // Browser (SoundCloud, YouTube): exact names only.
        let browser = |a, b, d| TrustInput { clean_source: false, ..ti(a, b, d) };
        assert!(trusted_match(&browser("chek", "mariela!?", Some(254_000))), "same names, other case");
        assert!(!trusted_match(&browser("CHEK", "Mariela!? (Official Video)", Some(254_000))), "tag needs cleaning");
        assert!(!trusted_match(&browser("CHEK uploads", "Mariela!?", Some(254_000))), "uploader as artist");
        assert!(!trusted_match(&browser("CHEK", "Mariela!?", Some(257_000))), "3 s off");
        assert!(!trusted_match(&browser("CHEK", "Mariela!?", None)), "duration unknown");
        assert!(!trusted_match(&ti("", "Mariela!?", Some(254_000))));
    }

    #[test]
    fn line_selection() {
        let l = Lyrics::parse_lrc("[00:10.00] one\n[00:20.00]\n[00:30.00] three\n[00:40.00] four");
        assert_eq!(lines_at(&l, 5_000), (None, Some("one".into())));
        assert_eq!(lines_at(&l, 10_000), (Some("one".into()), Some("three".into())));
        assert_eq!(lines_at(&l, 25_000), (None, Some("three".into())));
        assert_eq!(lines_at(&l, 99_000), (Some("four".into()), None));
        assert_eq!(lines_at(&l, -5), (None, Some("one".into())));
        // starts: only lines with text; the next start only when the very next line has text
        assert_eq!(line_starts_at(&l, 10_000).0, Some(l.lines.iter().rev().find(|x| x.t_ms <= 10_000).unwrap().t_ms));
        let first = l.lines[0].t_ms;
        assert_eq!(line_starts_at(&l, first - 1), (None, Some(first)));
        assert_eq!(line_starts_at(&l, 99_000).1, None);
    }

    #[test]
    fn formatting() {
        assert_eq!(fmt_offset(3200), "+3.2 s");
        assert_eq!(fmt_offset(-400), "-0.4 s");
        assert_eq!(confidence_label(0.8), "high");
        assert_eq!(confidence_label(0.6), "medium");
        assert!(is_clean_pc_app("Spotify.exe"));
        assert!(!is_clean_pc_app("Chrome"));
    }
}
