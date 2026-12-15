use std::{collections::BTreeSet, sync::LazyLock};

use regex::Regex;
use thiserror::Error;
use tracing::warn;

use crate::lib_structs::{
    MAX_DISC_FILES, CueFile, CueSheet, DiscArea, MsfTime, Track, TrackIndex,
    TrackSession, TrackType,
};

#[derive(Error, Debug, PartialEq, Eq)]
pub enum ParseError {
    #[error("Invalid or unexpected line format: {0}")]
    InvalidLine(String),
    #[error(
        "Unexpected command '{0}' found outside of a FILE or TRACK context"
    )]
    UnexpectedCommand(String),
    #[error("A TRACK or INDEX command was found before a FILE command")]
    MissingFile,
    #[error("An INDEX command was found before a TRACK command")]
    MissingTrack,
    #[error("Invalid MM:SS:FF timestamp format: {0}:{1}:{2}")]
    InvalidTimestamp(String, String, String),
    #[error("Failed to parse number from string: {text}: {source}")]
    ParseIntError { text: String, source: std::num::ParseIntError },
    #[error("Invalid track type: {0}")]
    InvalidTrackType(String),
    #[error("Unsupported file type: {0}")]
    UnsupportedFileType(String),
    #[error("The CUE sheet has no TRACK in a FILE")]
    NoTracks,
    #[error(
        "{command} in track {track} is out of place: PREGAP must come \
        before the track's first INDEX and POSTGAP after its last, each at \
        most once"
    )]
    MisplacedGap { command: &'static str, track: u8 },
    #[error("The GD-ROM area markers are out of order: {0}")]
    InvalidArea(&'static str),
    #[error("The session lines are out of order or malformed: {0}")]
    InvalidSession(&'static str),
    #[error("The CUE sheet lists {0} files; a disc has at most {max}.",
        max = MAX_DISC_FILES)]
    TooManyFiles(usize),
}

/*Keywords are matched case-insensitively, as most CUE readers do, and only
at the start of a line, so that a REM or TITLE line that mentions INDEX
isn't read as one.

(?i-u:...) folds case for ASCII only, and only for the keyword. Unicode case
folding needs regex's unicode-case feature, which this crate doesn't enable;
without it a (?i) pattern fails to build at run time. Track and file types
are compared in upper case after matching.

Digits and words are ASCII classes ([0-9], [A-Za-z0-9_]) rather than \d
and \w, and whitespace is the WS class below rather than \s: the Unicode
versions of \d, \w and \s need regex's unicode-perl tables, which this
crate doesn't enable. Numbers and track or file types are only valid in
ASCII anyway.

The last field must end at whitespace or the end of the line, so a field
with a character its class doesn't take (AUDIO\u{e9}) doesn't match a
shorter prefix of itself. \b would do that but needs the Unicode tables.

The patterns are constants, so whether they build doesn't depend on the
input. The parser tests build every one, but in a workspace build the
dev-dependencies turn on more regex features than a release build has, so
only the CLI's tests run on their own (as CI does) check the release
feature set.*/

/// Unicode's `White_Space` characters, the same set `char::is_whitespace`
/// uses, so a separator the regexes accept is one `trim` and
/// `split_whitespace` (also used on these lines) treat the same way. Listed
/// out because `\s` needs the unicode-perl tables.
const WS: &str = r"[\t\n\x0B\x0C\r \x{85}\x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}]";

/// The commands the patterns below read; any other is dropped with a
/// warning (see [`drop_command`]).
const PARSED_COMMANDS: [&str; 5] =
    ["FILE", "TRACK", "INDEX", "PREGAP", "POSTGAP"];

static RE_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"^(?i-u:FILE){WS}+"([^"]+)"{WS}+([A-Za-z0-9_]+)(?:{WS}|$)"#
    ))
    .expect("the FILE pattern is valid")
});
static RE_TRACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?i-u:TRACK){WS}+([0-9]+){WS}+([A-Za-z0-9_/]+)(?:{WS}|$)"
    ))
    .expect("the TRACK pattern is valid")
});
static RE_INDEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?i-u:INDEX){WS}+([0-9]+){WS}+([0-9]{{2}}):([0-9]{{2}}):([0-9]{{2}})(?:{WS}|$)"
    ))
        .expect("the INDEX pattern is valid")
});
static RE_GAP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?i-u:(PREGAP|POSTGAP)){WS}+([0-9]{{2}}):([0-9]{{2}}):([0-9]{{2}})(?:{WS}|$)"
    ))
        .expect("the PREGAP/POSTGAP pattern is valid")
});

fn parse_track_type(track: &str) -> Result<TrackType, ParseError> {
    match track.to_uppercase().as_str() {
        "AUDIO" => Ok(TrackType::Audio),
        "MODE1/2352" => Ok(TrackType::Mode1_2352),
        "MODE2/2352" => Ok(TrackType::Mode2_2352),
        _ => Err(ParseError::InvalidTrackType(track.to_string())),
    }
}

/// Parses a CUE sheet.
///
/// FILE, TRACK, INDEX, PREGAP and POSTGAP are kept, along with the GD-ROM
/// area markers `REM SINGLE-DENSITY AREA` and `REM HIGH-DENSITY AREA`, and
/// the session lines `REM SESSION`, `REM LEAD-IN`, `REM PREGAP` and
/// `REM LEAD-OUT` (see [`TrackSession`]).
/// Other commands (FLAGS, CATALOG, ISRC, CD-Text, other REM lines) don't
/// change where the disc's data is, so they're dropped, with one warning
/// per sheet naming them.
///
/// # Errors
///
/// Returns a `ParseError` if the sheet has no tracks, its commands are out
/// of order, a value is out of range, or it uses a file or track type this
/// crate can't store.
pub fn parse_cue(
    source_filename: &str,
    content: &str,
) -> Result<CueSheet, ParseError> {
    let (sheet, dropped) = parse_cue_lines(source_filename, content)?;
    if !dropped.is_empty() {
        let dropped: Vec<&str> = dropped.iter().map(String::as_str).collect();
        warn!(
            "{source_filename}: these CUE commands aren't stored, so the \
            extracted CUE sheet won't have them: {}",
            dropped.join(", ")
        );
    }
    Ok(sheet)
}

/// Where a sheet is in its GD-ROM area markers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AreaMarkers {
    /// No marker so far: a CD, or a GD-ROM sheet before its first line.
    None,
    SingleDensity,
    HighDensity,
}

/// `parse_cue`, also returning the first word of each line it didn't use,
/// in upper case.
fn parse_cue_lines(
    source_filename: &str,
    content: &str,
) -> Result<(CueSheet, BTreeSet<String>), ParseError> {
    let mut cue_sheet = CueSheet {
        source_filename: source_filename.chars().take(255).collect(),
        files: Vec::new(),
    };
    let mut current_file: Option<CueFile> = None;
    let mut current_track: Option<Track> = None;
    let mut seen_track = false;
    let mut markers = AreaMarkers::None;
    let mut sessions = Sessions::default();
    let mut dropped = BTreeSet::new();

    /*Some editors save CUE files with a UTF-8 byte order mark, which would
    otherwise stop the first line from matching.*/
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(caps) = RE_INDEX.captures(trimmed) {
            let track =
                current_track.as_mut().ok_or(ParseError::MissingTrack)?;
            read_index(track, &caps)?;
        } else if let Some(caps) = RE_GAP.captures(trimmed) {
            let track =
                current_track.as_mut().ok_or(ParseError::MissingTrack)?;
            read_gap(track, &caps)?;
        } else if let Some(caps) = RE_TRACK.captures(trimmed)
            && let (Some(num_match), Some(type_match)) =
                (caps.get(1), caps.get(2))
        {
            finish_track(&mut current_file, current_track.take())?;
            if current_file.is_none() {
                return Err(ParseError::MissingFile);
            }

            let num_str = num_match.as_str();
            let number: u8 = parse_u8(num_str)?;

            let type_str = type_match.as_str();
            let track_type = parse_track_type(type_str)?;

            seen_track = true;
            let session = sessions.start_track()?;
            current_track = Some(Track {
                number,
                track_type,
                indices: Vec::new(),
                pregap: 0,
                postgap: 0,
                area: if markers == AreaMarkers::HighDensity {
                    DiscArea::HighDensity
                } else {
                    DiscArea::SingleDensity
                },
                session,
            });
        } else if let Some(caps) = RE_FILE.captures(trimmed)
            && let (Some(name_match), Some(type_match)) =
                (caps.get(1), caps.get(2))
        {
            finish_track(&mut current_file, current_track.take())?;
            if let Some(file) = current_file.take() {
                cue_sheet.files.push(file);
            }

            let file_type = type_match.as_str();
            if file_type.to_uppercase() != "BINARY" {
                return Err(ParseError::UnsupportedFileType(
                    file_type.to_string(),
                ));
            }

            current_file = Some(CueFile {
                name: name_match.as_str().to_string(),
                tracks: Vec::new(),
            });
        } else if !read_rem(
            trimmed,
            seen_track,
            &mut markers,
            &mut sessions,
            current_track.as_mut(),
        )? {
            drop_command(trimmed, &mut dropped)?;
        }
    }

    if markers == AreaMarkers::SingleDensity {
        return Err(ParseError::InvalidArea(
            "REM SINGLE-DENSITY AREA without a REM HIGH-DENSITY AREA",
        ));
    }

    sessions.finish()?;
    finish_track(&mut current_file, current_track.take())?;

    if let Some(file) = current_file.take() {
        cue_sheet.files.push(file);
    }

    check_whole_sheet(&cue_sheet, markers)?;

    /*Lines the parser doesn't recognise are skipped, so a file that isn't
    a CUE sheet at all would otherwise parse as an empty disc.*/
    if cue_sheet.files.iter().all(|file| file.tracks.is_empty()) {
        return Err(ParseError::NoTracks);
    }

    Ok((cue_sheet, dropped))
}

/// The checks made once the whole sheet is read: a high-density area has
/// a track, and the sheet lists no more files than a disc can have.
fn check_whole_sheet(
    sheet: &CueSheet,
    markers: AreaMarkers,
) -> Result<(), ParseError> {
    let has_high_density_track = sheet
        .files
        .iter()
        .flat_map(|file| &file.tracks)
        .any(|track| track.area == DiscArea::HighDensity);
    if markers == AreaMarkers::HighDensity && !has_high_density_track {
        return Err(ParseError::InvalidArea(
            "the high-density area has no tracks",
        ));
    }
    if sheet.files.len() > MAX_DISC_FILES {
        return Err(ParseError::TooManyFiles(sheet.files.len()));
    }
    Ok(())
}

/// Adds `track`, if there is one, to the file being read.
fn finish_track(
    file: &mut Option<CueFile>,
    track: Option<Track>,
) -> Result<(), ParseError> {
    if let Some(track) = track {
        file.as_mut().ok_or(ParseError::MissingFile)?.tracks.push(track);
    }
    Ok(())
}

/// Adds the INDEX that `caps` matched (`RE_INDEX`) to `track`. An INDEX
/// can't follow the track's POSTGAP.
fn read_index(
    track: &mut Track,
    caps: &regex::Captures<'_>,
) -> Result<(), ParseError> {
    if track.postgap > 0 {
        return Err(ParseError::MisplacedGap {
            command: "POSTGAP",
            track: track.number,
        });
    }
    if let (Some(num), Some(min), Some(sec), Some(fra)) =
        (caps.get(1), caps.get(2), caps.get(3), caps.get(4))
    {
        let number: u8 = parse_u8(num.as_str())?;
        let position = parse_msf(min.as_str(), sec.as_str(), fra.as_str())?;
        track.indices.push(TrackIndex { number, position });
    }
    Ok(())
}

/// Sets `track`'s PREGAP or POSTGAP from what `caps` matched (`RE_GAP`).
/// PREGAP must come before the track's first INDEX and POSTGAP after one,
/// each at most once.
fn read_gap(
    track: &mut Track,
    caps: &regex::Captures<'_>,
) -> Result<(), ParseError> {
    let (Some(keyword), Some(min), Some(sec), Some(fra)) =
        (caps.get(1), caps.get(2), caps.get(3), caps.get(4))
    else {
        return Ok(());
    };
    let gap =
        parse_msf(min.as_str(), sec.as_str(), fra.as_str())?.to_total_frames();
    let is_pregap = keyword.as_str().eq_ignore_ascii_case("PREGAP");

    let (slot, in_place) = if is_pregap {
        (&mut track.pregap, track.indices.is_empty())
    } else {
        (&mut track.postgap, !track.indices.is_empty())
    };
    if !in_place || *slot > 0 {
        return Err(ParseError::MisplacedGap {
            command: if is_pregap { "PREGAP" } else { "POSTGAP" },
            track: track.number,
        });
    }
    *slot = gap;
    Ok(())
}

/// Records `line`'s command in `dropped`, for the warning about commands
/// that aren't stored.
///
/// # Errors
///
/// `ParseError::InvalidLine` if the command is one this parser reads
/// (`PARSED_COMMANDS`): its pattern didn't match, and dropping the line
/// would move its track or indices onto the one before.
fn drop_command(
    line: &str,
    dropped: &mut BTreeSet<String>,
) -> Result<(), ParseError> {
    let Some(word) = line.split_whitespace().next() else {
        return Ok(());
    };
    let word = word.to_ascii_uppercase();
    if PARSED_COMMANDS.contains(&word.as_str()) {
        return Err(ParseError::InvalidLine(line.to_string()));
    }
    dropped.insert(word);
    Ok(())
}

/// Reads a REM line the parser acts on: a GD-ROM area marker or a session
/// line. Returns `false` for any other line, which the caller passes to
/// [`drop_command`].
///
/// A GD-ROM sheet marks the single-density area before its first track
/// and the high-density area once, after at least one track. `track` is
/// the track being read, which a `REM LEAD-OUT` ends its session with.
fn read_rem(
    line: &str,
    seen_track: bool,
    markers: &mut AreaMarkers,
    sessions: &mut Sessions,
    track: Option<&mut Track>,
) -> Result<bool, ParseError> {
    let words: Vec<String> =
        line.split_whitespace().map(str::to_ascii_uppercase).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();

    /*A marker between a TRACK line and its first INDEX would apply to the
    next track, not this one, so it's refused.*/
    let between_track_and_index =
        track.as_ref().is_some_and(|track| track.indices.is_empty());

    match words.as_slice() {
        ["REM", "SINGLE-DENSITY", "AREA"] => {
            if *markers != AreaMarkers::None || seen_track {
                return Err(ParseError::InvalidArea(
                    "REM SINGLE-DENSITY AREA must come once, before the \
                    first track",
                ));
            }
            *markers = AreaMarkers::SingleDensity;
            Ok(true)
        }
        ["REM", "HIGH-DENSITY", "AREA"] => match *markers {
            AreaMarkers::None => Err(ParseError::InvalidArea(
                "REM HIGH-DENSITY AREA without a REM SINGLE-DENSITY AREA \
                    before the first track",
            )),
            AreaMarkers::HighDensity => Err(ParseError::InvalidArea(
                "REM HIGH-DENSITY AREA appears more than once",
            )),
            AreaMarkers::SingleDensity if !seen_track => {
                Err(ParseError::InvalidArea(
                    "the single-density area has no tracks",
                ))
            }
            AreaMarkers::SingleDensity if between_track_and_index => {
                Err(ParseError::InvalidArea(
                    "REM HIGH-DENSITY AREA comes between a TRACK and its \
                        first INDEX",
                ))
            }
            AreaMarkers::SingleDensity => {
                *markers = AreaMarkers::HighDensity;
                Ok(true)
            }
        },
        /*Words after the value are ignored: IsoBuster ends these lines
        with "(*)", pointing to a note that not every reader supports
        sessions.*/
        ["REM", "SESSION", rest @ ..] => {
            let number = rest
                .first()
                .and_then(|number| number.parse::<u8>().ok())
                .ok_or(ParseError::InvalidSession(
                    "REM SESSION needs a session number from 01 to 99",
                ))?;
            if between_track_and_index {
                return Err(ParseError::InvalidSession(
                    "REM SESSION comes between a TRACK and its first INDEX",
                ));
            }
            sessions.start_session(number, seen_track)
        }
        ["REM", gap @ ("LEAD-IN" | "PREGAP" | "LEAD-OUT"), rest @ ..] => {
            /*Without REM SESSION lines these aren't session gaps, and are
            dropped as before.*/
            if sessions.current == 0 {
                return Ok(false);
            }
            let sectors = match rest.first() {
                Some(time) => parse_rem_time(time)?,
                None => None,
            }
            .ok_or(ParseError::InvalidSession(
                "REM LEAD-IN, REM PREGAP and REM LEAD-OUT need an MM:SS:FF \
                time",
            ))?;
            if *gap == "LEAD-OUT" {
                if between_track_and_index {
                    return Err(ParseError::InvalidSession(
                        "REM LEAD-OUT comes between a TRACK and its first INDEX",
                    ));
                }
                sessions.end_session(track, sectors)
            } else {
                sessions.gap_before(gap, sectors)
            }
        }
        _ => Ok(false),
    }
}

/// The length in sectors of an `MM:SS:FF` time on a REM line, or `None`
/// if `time` isn't shaped like one.
fn parse_rem_time(time: &str) -> Result<Option<u32>, ParseError> {
    let parts: Vec<&str> = time.split(':').collect();
    let [minute, second, frame] = parts.as_slice() else {
        return Ok(None);
    };
    let is_field = |part: &str| {
        part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    if ![minute, second, frame].into_iter().all(|part| is_field(part)) {
        return Ok(None);
    }
    Ok(Some(parse_msf(minute, second, frame)?.to_total_frames()))
}

/// Where a sheet is in its session lines.
///
/// Sessions are numbered from 1 with no gaps, the first before any track,
/// and each has at least one track. `REM LEAD-IN` and `REM PREGAP` come
/// between a session's `REM SESSION` and its first track, each at most
/// once; `REM LEAD-OUT` comes once after its last track.
#[derive(Default)]
struct Sessions {
    /// The session being read; 0 before any `REM SESSION`.
    current: u8,
    /// Whether the current session has a track yet.
    has_track: bool,
    /// Whether the current session has had its `REM LEAD-OUT`.
    ended: bool,
    /// The `REM LEAD-IN` and `REM PREGAP` for the session's first track,
    /// once given; a time of 00:00:00 still counts as given.
    lead_in: Option<u32>,
    pregap: Option<u32>,
}

impl Sessions {
    fn start_session(
        &mut self,
        number: u8,
        seen_track: bool,
    ) -> Result<bool, ParseError> {
        if self.current == 0 && seen_track {
            return Err(ParseError::InvalidSession(
                "REM SESSION 01 must come before the first track",
            ));
        }
        if Some(number) != self.current.checked_add(1) {
            return Err(ParseError::InvalidSession(
                "sessions must be numbered 01, 02 and so on",
            ));
        }
        if self.current > 0 && !self.has_track {
            return Err(ParseError::InvalidSession("a session has no tracks"));
        }
        *self = Self { current: number, ..Self::default() };
        Ok(true)
    }

    /// Records a `REM LEAD-IN` or `REM PREGAP` (`gap`) for the session's
    /// first track.
    fn gap_before(
        &mut self,
        gap: &str,
        sectors: u32,
    ) -> Result<bool, ParseError> {
        let slot =
            if gap == "LEAD-IN" { &mut self.lead_in } else { &mut self.pregap };
        if self.has_track || slot.is_some() {
            return Err(ParseError::InvalidSession(
                "REM LEAD-IN and REM PREGAP must come once each, between REM \
                SESSION and the session's first track",
            ));
        }
        *slot = Some(sectors);
        Ok(true)
    }

    /// Records a `REM LEAD-OUT` on `track`, the session's last.
    fn end_session(
        &mut self,
        track: Option<&mut Track>,
        sectors: u32,
    ) -> Result<bool, ParseError> {
        let track = track.filter(|_| self.has_track && !self.ended);
        let Some(track) = track else {
            return Err(ParseError::InvalidSession(
                "REM LEAD-OUT must come once, after the session's last track",
            ));
        };
        track.session.lead_out = sectors;
        self.ended = true;
        Ok(true)
    }

    /// The session of a track starting now.
    fn start_track(&mut self) -> Result<TrackSession, ParseError> {
        if self.ended {
            return Err(ParseError::InvalidSession(
                "a track follows its session's REM LEAD-OUT",
            ));
        }
        self.has_track = true;
        Ok(TrackSession {
            number: self.current,
            lead_in: self.lead_in.take().unwrap_or(0),
            pregap: self.pregap.take().unwrap_or(0),
            lead_out: 0,
        })
    }

    /// Checks that the last session has a track.
    fn finish(&self) -> Result<(), ParseError> {
        if self.current > 0 && !self.has_track {
            return Err(ParseError::InvalidSession("a session has no tracks"));
        }
        Ok(())
    }
}

/// `text`, digits the line's pattern matched, as a number. It fails only
/// past 255.
fn parse_u8(text: &str) -> Result<u8, ParseError> {
    text.parse().map_err(|source| ParseError::ParseIntError {
        text: text.to_string(),
        source,
    })
}

fn parse_msf(
    minute_str: &str,
    second_str: &str,
    frame_str: &str,
) -> Result<MsfTime, ParseError> {
    let minute: u8 = parse_u8(minute_str)?;
    let second: u8 = parse_u8(second_str)?;
    let frame: u8 = parse_u8(frame_str)?;

    if second >= 60 || frame >= 75 {
        return Err(ParseError::InvalidTimestamp(
            minute_str.to_string(),
            second_str.to_string(),
            frame_str.to_string(),
        ));
    }

    Ok(MsfTime { minute, second, frame })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msf(minute: u8, second: u8, frame: u8) -> MsfTime {
        MsfTime { minute, second, frame }
    }

    fn index(number: u8, position: MsfTime) -> TrackIndex {
        TrackIndex { number, position }
    }

    /// A single-density track with no PREGAP or POSTGAP.
    fn track(
        number: u8,
        track_type: TrackType,
        indices: Vec<TrackIndex>,
    ) -> Track {
        Track {
            number,
            track_type,
            indices,
            pregap: 0,
            postgap: 0,
            area: DiscArea::SingleDensity,
            session: TrackSession::default(),
        }
    }

    fn parse(content: &str) -> Result<CueSheet, ParseError> {
        parse_cue("game.cue", content)
    }

    /// A single-bin PS1 disc: one data track, then two audio tracks with
    /// pregaps.
    const PS1: &str = "\
FILE \"game.bin\" BINARY
  TRACK 01 MODE2/2352
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 41:10:20
    INDEX 01 41:12:20
  TRACK 03 AUDIO
    INDEX 00 44:01:70
    INDEX 01 44:03:70
";

    fn ps1_files() -> Vec<CueFile> {
        vec![CueFile {
            name: "game.bin".to_string(),
            tracks: vec![
                track(1, TrackType::Mode2_2352, vec![index(1, msf(0, 0, 0))]),
                track(
                    2,
                    TrackType::Audio,
                    vec![index(0, msf(41, 10, 20)), index(1, msf(41, 12, 20))],
                ),
                track(
                    3,
                    TrackType::Audio,
                    vec![index(0, msf(44, 1, 70)), index(1, msf(44, 3, 70))],
                ),
            ],
        }]
    }

    #[test]
    fn a_single_bin_disc_parses() {
        let sheet = parse(PS1).unwrap();
        assert_eq!(sheet.source_filename, "game.cue");
        assert_eq!(sheet.files, ps1_files());
    }

    #[test]
    fn a_number_too_large_for_a_byte_names_its_text() {
        let result =
            parse("FILE \"game.bin\" BINARY\n  TRACK 256 MODE1/2352\n");
        assert!(
            matches!(&result, Err(ParseError::ParseIntError { text, .. }) if text == "256"),
            "{result:?}"
        );
    }

    #[test]
    fn a_multi_bin_disc_keeps_each_file_s_tracks() {
        let sheet = parse(
            "\
FILE \"game (Track 1).bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE \"game (Track 2).bin\" BINARY
  TRACK 02 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
",
        )
        .unwrap();

        assert_eq!(
            sheet.files,
            vec![
                CueFile {
                    name: "game (Track 1).bin".to_string(),
                    tracks: vec![track(
                        1,
                        TrackType::Mode1_2352,
                        vec![index(1, msf(0, 0, 0))]
                    ),],
                },
                CueFile {
                    name: "game (Track 2).bin".to_string(),
                    tracks: vec![track(
                        2,
                        TrackType::Audio,
                        vec![index(0, msf(0, 0, 0)), index(1, msf(0, 2, 0)),]
                    )],
                },
            ]
        );
    }

    /// `WS` is written out by hand; it must be exactly the characters
    /// `char::is_whitespace` accepts, as `\s` was.
    #[test]
    fn the_separator_class_is_unicode_whitespace() {
        let separator = Regex::new(&format!("^{WS}$")).unwrap();
        let mut text = [0_u8; 4];
        let differ: Vec<char> = (char::MIN..=char::MAX)
            .filter(|c| {
                separator.is_match(c.encode_utf8(&mut text))
                    != c.is_whitespace()
            })
            .collect();
        assert!(differ.is_empty(), "{differ:?}");
    }

    #[test]
    fn gaps_are_kept_and_other_commands_are_dropped() {
        let (sheet, dropped) = parse_cue_lines(
            "game.cue",
            "\
CATALOG 0000000000000
REM GENRE Game
REM INDEX 01 99:99:99
FILE \"game.bin\" BINARY
  TRACK 01 MODE2/2352
    FLAGS DCP
    TITLE \"INDEX 05 01:00:00\"
    INDEX 01 00:00:00
    POSTGAP 00:01:00
  TRACK 02 AUDIO
    INDEX 00 41:10:20
    INDEX 01 41:12:20
  TRACK 03 AUDIO
    pregap 00:02:00
    INDEX 00 44:01:70
    INDEX 01 44:03:70
",
        )
        .unwrap();

        let mut expected = ps1_files();
        expected[0].tracks[0].postgap = 75;
        expected[0].tracks[2].pregap = 150;
        assert_eq!(sheet.files, expected);
        assert_eq!(
            dropped,
            BTreeSet::from(
                ["CATALOG", "FLAGS", "REM", "TITLE"].map(String::from)
            )
        );
    }

    #[test]
    fn gaps_out_of_place_are_errors() {
        let gap_error =
            |command, track| ParseError::MisplacedGap { command, track };
        for (body, expected) in [
            // PREGAP after an INDEX, and twice.
            ("INDEX 01 00:00:00\nPREGAP 00:02:00\n", gap_error("PREGAP", 1)),
            ("PREGAP 00:02:00\nPREGAP 00:02:00\n", gap_error("PREGAP", 1)),
            // POSTGAP before any INDEX, twice, and followed by an INDEX.
            ("POSTGAP 00:02:00\n", gap_error("POSTGAP", 1)),
            (
                "INDEX 01 00:00:00\nPOSTGAP 00:01:00\nPOSTGAP 00:01:00\n",
                gap_error("POSTGAP", 1),
            ),
            (
                "INDEX 00 00:00:00\nPOSTGAP 00:01:00\nINDEX 01 00:02:00\n",
                gap_error("POSTGAP", 1),
            ),
        ] {
            let content =
                format!("FILE \"a.bin\" BINARY\nTRACK 01 AUDIO\n{body}");
            assert_eq!(parse(&content), Err(expected), "{body:?}");
        }

        assert_eq!(
            parse("FILE \"a.bin\" BINARY\nPREGAP 00:02:00\n"),
            Err(ParseError::MissingTrack)
        );
    }

    /// A Dreamcast disc as Redump stores it: one BIN per track, with the
    /// high-density area starting at track 3.
    const GDROM: &str = "\
REM SINGLE-DENSITY AREA
FILE \"t1.bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE \"t2.bin\" BINARY
  TRACK 02 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
REM HIGH-DENSITY AREA
FILE \"t3.bin\" BINARY
  TRACK 03 MODE1/2352
    INDEX 01 00:00:00
FILE \"t4.bin\" BINARY
  TRACK 04 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
";

    #[test]
    fn gdrom_area_markers_set_each_track_s_area() {
        let (sheet, dropped) = parse_cue_lines("game.cue", GDROM).unwrap();
        let areas: Vec<DiscArea> = sheet
            .files
            .iter()
            .flat_map(|file| &file.tracks)
            .map(|track| track.area)
            .collect();
        assert_eq!(
            areas,
            [
                DiscArea::SingleDensity,
                DiscArea::SingleDensity,
                DiscArea::HighDensity,
                DiscArea::HighDensity,
            ]
        );
        assert!(dropped.is_empty(), "{dropped:?}");
    }

    #[test]
    fn gdrom_area_markers_out_of_order_are_errors() {
        const SINGLE: &str = "REM SINGLE-DENSITY AREA\n";
        const HIGH: &str = "REM HIGH-DENSITY AREA\n";
        const TRACK: &str =
            "FILE \"a.bin\" BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n";

        for (name, content) in [
            ("high without single", format!("{TRACK}{HIGH}{TRACK}")),
            ("single after a track", format!("{TRACK}{SINGLE}{HIGH}{TRACK}")),
            ("single twice", format!("{SINGLE}{SINGLE}{TRACK}{HIGH}{TRACK}")),
            (
                "high twice",
                format!("{SINGLE}{TRACK}{HIGH}{TRACK}{HIGH}{TRACK}"),
            ),
            ("single with no tracks", format!("{SINGLE}{HIGH}{TRACK}")),
            ("no high-density area", format!("{SINGLE}{TRACK}")),
            ("high with no tracks", format!("{SINGLE}{TRACK}{HIGH}")),
            (
                "high between a track and its index",
                format!(
                    "{SINGLE}{TRACK}TRACK 02 AUDIO\n{HIGH}INDEX 01 00:02:00\n"
                ),
            ),
        ] {
            assert!(
                matches!(parse(&content), Err(ParseError::InvalidArea(_))),
                "{name}: {:?}",
                parse(&content)
            );
        }
    }

    /// An Enhanced CD as Redump stores it: audio in the first session,
    /// data in the second, with the gap between them on REM lines.
    const TWO_SESSIONS: &str = "\
REM SESSION 01
FILE \"t1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
FILE \"t2.bin\" BINARY
  TRACK 02 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
REM LEAD-OUT 01:30:00
REM SESSION 02
REM LEAD-IN 01:00:00
REM PREGAP 00:02:00
FILE \"t3.bin\" BINARY
  TRACK 03 MODE2/2352
    INDEX 01 00:00:00
";

    #[test]
    fn each_track_keeps_its_session_and_the_gaps_between_sessions() {
        let (sheet, dropped) =
            parse_cue_lines("game.cue", TWO_SESSIONS).unwrap();
        let sessions: Vec<TrackSession> = sheet
            .files
            .iter()
            .flat_map(|file| &file.tracks)
            .map(|track| track.session)
            .collect();
        let session = |number, lead_in, pregap, lead_out| TrackSession {
            number,
            lead_in,
            pregap,
            lead_out,
        };
        assert_eq!(
            sessions,
            [
                session(1, 0, 0, 0),
                session(1, 0, 0, 6750),
                session(2, 4500, 150, 0),
            ]
        );
        assert!(dropped.is_empty(), "{dropped:?}");

        // IsoBuster's form, with "(*)" after each value and the REM lines
        // inside the FILE.
        let isobuster = "FILE \"game.bin\" BINARY\n\
            \x20 REM SESSION 01        (*)\n\
            \x20 TRACK 01 AUDIO\n\
            \x20   INDEX 01 00:00:00\n\
            \x20 REM LEAD-OUT 59:37:45 (*)\n\
            \x20 REM SESSION 02        (*)\n\
            \x20 TRACK 02 MODE1/2352\n\
            \x20   INDEX 01 62:09:45\n";
        let (sheet, _) = parse_cue_lines("game.cue", isobuster).unwrap();
        let sessions: Vec<TrackSession> =
            sheet.files[0].tracks.iter().map(|track| track.session).collect();
        assert_eq!(sessions, [session(1, 0, 0, 268_320), session(2, 0, 0, 0),]);

        // Without REM SESSION lines, a lead-out some rippers record is
        // dropped as before.
        let (sheet, dropped) = parse_cue_lines(
            "game.cue",
            &format!("{PS1}REM LEAD-OUT 00:30:00\n"),
        )
        .unwrap();
        assert_eq!(sheet.files, ps1_files());
        assert_eq!(dropped, BTreeSet::from(["REM".to_string()]));
    }

    #[test]
    fn session_lines_out_of_order_or_malformed_are_errors() {
        const TRACK: &str =
            "FILE \"a.bin\" BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n";
        const ONE: &str = "REM SESSION 01\n";
        const TWO: &str = "REM SESSION 02\n";
        const LEAD_IN: &str = "REM LEAD-IN 01:00:00\n";
        const LEAD_OUT: &str = "REM LEAD-OUT 01:30:00\n";

        for (name, content) in [
            ("first session after a track", format!("{TRACK}{ONE}{TRACK}")),
            ("starting at 02", format!("{TWO}{TRACK}")),
            (
                "a number skipped",
                format!("{ONE}{TRACK}REM SESSION 03\n{TRACK}"),
            ),
            ("a session with no tracks", format!("{ONE}{TWO}{TRACK}")),
            ("the last session with no tracks", format!("{ONE}{TRACK}{TWO}")),
            ("lead-in after a track", format!("{ONE}{TRACK}{LEAD_IN}")),
            ("lead-in twice", format!("{ONE}{LEAD_IN}{LEAD_IN}{TRACK}")),
            ("lead-out before a track", format!("{ONE}{LEAD_OUT}{TRACK}")),
            ("lead-out twice", format!("{ONE}{TRACK}{LEAD_OUT}{LEAD_OUT}")),
            (
                "a track after the lead-out",
                format!("{ONE}{TRACK}{LEAD_OUT}{TRACK}"),
            ),
            (
                "a session between a track and its index",
                format!("{ONE}{TRACK}TRACK 02 AUDIO\n{TWO}INDEX 01 00:02:00\n"),
            ),
            (
                "a lead-out between a track and its index",
                format!(
                    "{ONE}FILE \"a.bin\" BINARY\nTRACK 01 AUDIO\n{LEAD_OUT}"
                ),
            ),
            ("no session number", format!("REM SESSION\n{TRACK}")),
            (
                "a session number that isn't one",
                format!("REM SESSION 01:\n{TRACK}"),
            ),
            ("a lead-in with no time", format!("{ONE}REM LEAD-IN\n{TRACK}")),
            (
                "a lead-in with a malformed time",
                format!("{ONE}REM LEAD-IN 1:00:00\n{TRACK}"),
            ),
            (
                "a lead-in of 00:00:00 twice",
                format!(
                    "{ONE}REM LEAD-IN 00:00:00\nREM LEAD-IN 00:00:00\n{TRACK}"
                ),
            ),
        ] {
            assert!(
                matches!(parse(&content), Err(ParseError::InvalidSession(_))),
                "{name}: {:?}",
                parse(&content)
            );
        }
    }

    #[test]
    fn lowercase_keywords_crlf_and_a_bom_are_accepted() {
        let lowercase = PS1
            .replace("FILE", "file")
            .replace("TRACK", "Track")
            .replace("INDEX", "index")
            .replace("BINARY", "binary")
            .replace("MODE2", "mode2")
            .replace("AUDIO", "audio");
        let crlf = PS1.replace('\n', "\r\n");
        let bom = format!("\u{feff}{PS1}");
        let all = format!("\u{feff}{}", lowercase.replace('\n', "\r\n"));

        for (name, content) in [
            ("lowercase", &lowercase),
            ("crlf", &crlf),
            ("bom", &bom),
            ("all", &all),
        ] {
            assert_eq!(parse(content).unwrap().files, ps1_files(), "{name}");
        }
    }

    #[test]
    fn a_sheet_with_more_files_than_a_disc_can_have_is_an_error() {
        let file = "FILE \"a.bin\" BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n";
        parse(&file.repeat(MAX_DISC_FILES)).unwrap();
        assert_eq!(
            parse(&file.repeat(MAX_DISC_FILES + 1)),
            Err(ParseError::TooManyFiles(MAX_DISC_FILES + 1))
        );
    }

    #[test]
    fn a_sheet_without_tracks_is_an_error() {
        for content in ["", "REM nothing here\n", "FILE \"game.bin\" BINARY\n"]
        {
            assert_eq!(
                parse(content),
                Err(ParseError::NoTracks),
                "{content:?}"
            );
        }
    }

    /*A FILE, TRACK, INDEX or gap line that didn't match its pattern was
    dropped with a warning, so the indices after a bad TRACK line went to
    the track before it.*/
    #[test]
    fn a_command_line_that_doesnt_parse_is_an_error() {
        let sheet = "FILE \"a.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n  \
                     TRACK 02 AUDIO\n    PREGAP 00:02:00\n    INDEX 01 00:02:00\n";
        parse(sheet).unwrap();
        for (line, bad) in [
            ("TRACK 02 AUDIO", "TRACK \u{ff10}\u{ff12} AUDIO"),
            ("TRACK 02 AUDIO", "TRACK 02 AUDIO\u{e9}"),
            ("TRACK 02 AUDIO", "TRACK 2a AUDIO"),
            ("INDEX 01 00:02:00", "INDEX 01 00:02:0\u{ff10}"),
            ("PREGAP 00:02:00", "PREGAP 00:02"),
            ("FILE \"a.bin\" BINARY", "FILE a.bin BINARY"),
        ] {
            assert_eq!(
                parse(&sheet.replace(line, bad)),
                Err(ParseError::InvalidLine(bad.to_string())),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn commands_out_of_order_are_errors() {
        assert_eq!(
            parse("TRACK 01 MODE1/2352\n  INDEX 01 00:00:00\n"),
            Err(ParseError::MissingFile)
        );
        assert_eq!(
            parse("FILE \"a.bin\" BINARY\n  INDEX 01 00:00:00\n"),
            Err(ParseError::MissingTrack)
        );
    }

    #[test]
    fn unsupported_track_and_file_types_are_errors() {
        assert_eq!(
            parse("FILE \"a.iso\" BINARY\n  TRACK 01 MODE1/2048\n"),
            Err(ParseError::InvalidTrackType("MODE1/2048".to_string()))
        );
        assert_eq!(
            parse("FILE \"a.wav\" WAVE\n  TRACK 01 AUDIO\n"),
            Err(ParseError::UnsupportedFileType("WAVE".to_string()))
        );
    }

    #[test]
    fn timestamps_out_of_range_are_errors() {
        for (time, parts) in
            [("00:60:00", ("00", "60", "00")), ("00:00:75", ("00", "00", "75"))]
        {
            let content = format!(
                "FILE \"a.bin\" BINARY\n TRACK 01 AUDIO\n INDEX 01 {time}\n"
            );
            assert_eq!(
                parse(&content),
                Err(ParseError::InvalidTimestamp(
                    parts.0.to_string(),
                    parts.1.to_string(),
                    parts.2.to_string()
                )),
                "{time}"
            );
        }
    }

    #[test]
    fn the_largest_valid_timestamp_parses() {
        let sheet = parse(
            "FILE \"a.bin\" BINARY\n TRACK 01 AUDIO\n INDEX 01 99:59:74\n",
        )
        .unwrap();
        assert_eq!(
            sheet.files[0].tracks[0].indices,
            vec![index(1, msf(99, 59, 74))]
        );
    }

    #[test]
    fn the_source_file_name_is_cut_to_255_characters() {
        // Multi-byte characters, so a cut by bytes would differ.
        let long_name = "é".repeat(300);
        let sheet = parse_cue(&long_name, PS1).unwrap();
        assert_eq!(sheet.source_filename, "é".repeat(255));
    }

    #[test]
    fn a_parsed_sheet_prints_back_to_the_same_sheet() {
        let with_gaps = PS1.replace(
            "  TRACK 02 AUDIO\n",
            "  TRACK 02 AUDIO\n    PREGAP 00:02:00\n",
        ) + "    POSTGAP 00:02:00\n";
        for content in [PS1, &with_gaps, GDROM, TWO_SESSIONS] {
            let sheet = parse(content).unwrap();
            assert_eq!(
                parse(&sheet.to_cue_string()).unwrap(),
                sheet,
                "{content}"
            );
        }
    }
}
