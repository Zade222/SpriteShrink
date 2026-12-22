use thiserror::Error;

use crate::lib_structs::{
    CueFile, CueSheet, DiscFile, DiscIndex, DiscManifest, DiscTrack, MsfTime,
    Track, TrackIndex,
};

/// Writes the CUE sheet for a disc extracted to the single file
/// `bin_filename`.
///
/// The tracks and indices come from the manifest's file layout, moved to
/// their positions in the joined file, with each track's PREGAP and
/// POSTGAP, the session lines and, for a GD-ROM, the area markers.
///
/// A GD-ROM or a disc with sessions should be written as files instead,
/// with [`generate_split_cue_string`] (see `DiscManifest::keeps_layout`).
/// Joined, a GD-ROM's positions can pass 99 minutes, which CUE sheets
/// can't hold.
///
/// `manifest` must list at least one file, as every manifest
/// [`parse_ssmd_prefix`](crate::parse_ssmd_prefix) returns does: with none,
/// the sheet has no tracks.
#[must_use]
pub fn generate_cue_string<H>(
    manifest: &DiscManifest<H>,
    bin_filename: &str,
) -> String {
    debug_assert!(!manifest.files.is_empty(), "the manifest lists no files");
    let mut tracks = Vec::new();
    //Where each file starts in the joined file.
    let mut file_start: u32 = 0;
    for file in &manifest.files {
        tracks.extend(
            file.tracks.iter().map(|track| sheet_track(track, file_start)),
        );
        file_start = file_start.saturating_add(file.sector_count);
    }
    let sheet = CueSheet {
        source_filename: String::new(),
        files: vec![CueFile { name: bin_filename.to_string(), tracks }],
    };
    sheet.to_string()
}

/// Writes the CUE sheet for a disc extracted as the files `files`: its
/// original files (`DiscManifest::files`) or one file per track
/// ([`track_files`]). Each file is listed with its own name, and indices
/// count from the start of each file.
///
/// `files` must list at least one file, as every manifest
/// [`parse_ssmd_prefix`](crate::parse_ssmd_prefix) returns does: with none,
/// the sheet is empty.
#[must_use]
pub fn generate_split_cue_string(files: &[DiscFile]) -> String {
    debug_assert!(!files.is_empty(), "no files to list");
    let sheet = CueSheet {
        source_filename: String::new(),
        files: files
            .iter()
            .map(|file| CueFile {
                name: file.name.clone(),
                tracks: file
                    .tracks
                    .iter()
                    .map(|track| sheet_track(track, 0))
                    .collect(),
            })
            .collect(),
    };
    sheet.to_string()
}

/// Why a disc can't be cut into one file per track.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum TrackSplitProblem {
    /// The disc has sessions, and a file holds more than one track. In
    /// such a sheet, as `ImgBurn` and `DiscImageCreator`'s `.img` write
    /// them, `REM LEAD-OUT` is a position, and the file may or may not
    /// hold filler for the gap between sessions; the sheet doesn't say
    /// which.
    #[error(
        "Its sessions share a file, and the sheet doesn't say whether the \
        gap between them is in it."
    )]
    SessionsInOneFile,

    /// A track has no INDEX, or an INDEX outside the part of its file
    /// between the track before it and the track after it.
    #[error(
        "Track {0}'s indices don't fit between its neighbours in its file."
    )]
    MisplacedTrack(u8),

    /// A track's number is used twice, or is outside 1 to 99, the numbers
    /// a CD's table of contents can hold. The files would share a name, or
    /// be more than a disc may have.
    #[error("Track number {0} is used twice or isn't from 1 to 99.")]
    TrackNumber(u8),

    /// A file with sectors holds no track, so its sectors would be in no
    /// track's file.
    #[error("Its file {0:?} has sectors but no tracks.")]
    UntrackedFile(String),

    /// The disc has no tracks.
    #[error("It has no tracks.")]
    NoTracks,
}

/// The disc's layout cut into one file per track, as Redump stores discs,
/// for [`generate_split_cue_string`] and writing the disc's bytes across
/// files in order.
///
/// - Files are named after `disc_name` (its `.bin` extension, in any case,
///   removed): `<name> (Track N).bin`, with two digits when the disc has 10
///   or more tracks. A one-track disc is `<name>.bin`.
/// - Each track's file starts at its first INDEX, so a pregap stored in
///   the data (INDEX 00) is at the start of its own track's file, and runs
///   to where the next track in the same original file starts. The first
///   track of each original file starts at that file's start, so no
///   sectors are left out.
/// - PREGAP, POSTGAP, the GD-ROM area markers and session lines carry
///   over as they are.
///
/// # Errors
///
/// A [`TrackSplitProblem`] for a disc that can't be cut this way, such as
/// one with sessions whose tracks share a file, a track whose indices
/// aren't in order with its neighbours', or a track number used twice.
/// Such a disc can still be written as its original files.
pub fn track_files<H>(
    manifest: &DiscManifest<H>,
    disc_name: &str,
) -> Result<Vec<DiscFile>, TrackSplitProblem> {
    let tracks = || manifest.files.iter().flat_map(|file| &file.tracks);
    //With each number used once, there are at most 99 files.
    let mut used = [false; 100];
    for track in tracks() {
        match used.get_mut(usize::from(track.number)) {
            Some(used) if track.number > 0 && !*used => *used = true,
            _ => return Err(TrackSplitProblem::TrackNumber(track.number)),
        }
    }
    if let Some(file) = manifest
        .files
        .iter()
        .find(|file| file.tracks.is_empty() && file.sector_count > 0)
    {
        return Err(TrackSplitProblem::UntrackedFile(file.name.clone()));
    }
    if tracks().next().is_none() {
        return Err(TrackSplitProblem::NoTracks);
    }
    if tracks().any(|track| track.session.number > 0)
        && manifest.files.iter().any(|file| file.tracks.len() > 1)
    {
        return Err(TrackSplitProblem::SessionsInOneFile);
    }
    let stem = bin_stem(disc_name);
    let track_count = tracks().count();
    let name = |number: u8| match track_count {
        1 => format!("{stem}.bin"),
        2..10 => format!("{stem} (Track {number}).bin"),
        _ => format!("{stem} (Track {number:02}).bin"),
    };

    let mut cut = Vec::with_capacity(track_count);
    for file in &manifest.files {
        //Where each track starts in the file; the first at the start.
        let mut starts = Vec::with_capacity(file.tracks.len());
        for (position, track) in file.tracks.iter().enumerate() {
            let first = track.indices.iter().map(|index| index.sector).min();
            match (position, first) {
                (0, _) => starts.push(0),
                (_, Some(sector)) => starts.push(sector),
                (_, None) => {
                    return Err(TrackSplitProblem::MisplacedTrack(
                        track.number,
                    ));
                }
            }
        }
        let ends = starts.iter().skip(1).copied().chain([file.sector_count]);
        for ((track, &start), end) in file.tracks.iter().zip(&starts).zip(ends)
        {
            let fits = !track.indices.is_empty()
                && start < end
                && track
                    .indices
                    .iter()
                    .all(|index| (start..end).contains(&index.sector));
            if !fits {
                return Err(TrackSplitProblem::MisplacedTrack(track.number));
            }
            cut.push(DiscFile {
                name: name(track.number),
                sector_count: end - start,
                tracks: vec![DiscTrack {
                    number: track.number,
                    track_type: track.track_type,
                    indices: track
                        .indices
                        .iter()
                        .map(|index| DiscIndex {
                            number: index.number,
                            sector: index.sector - start,
                        })
                        .collect(),
                    pregap: track.pregap,
                    postgap: track.postgap,
                    area: track.area,
                    session: track.session,
                }],
            });
        }
    }
    Ok(cut)
}

/// `disc_name` without its `.bin` extension, in any case.
fn bin_stem(disc_name: &str) -> &str {
    let cut = disc_name.len().saturating_sub(4);
    match (disc_name.get(..cut), disc_name.get(cut..)) {
        (Some(stem), Some(ext)) if ext.eq_ignore_ascii_case(".bin") => stem,
        _ => disc_name,
    }
}

/// `track` for printing, with its indices moved `offset` sectors on.
fn sheet_track(track: &DiscTrack, offset: u32) -> Track {
    Track {
        number: track.number,
        track_type: track.track_type,
        indices: track
            .indices
            .iter()
            .map(|index| TrackIndex {
                number: index.number,
                position: MsfTime::from_total_frames(
                    offset.saturating_add(index.sector),
                ),
            })
            .collect(),
        pregap: track.pregap,
        postgap: track.postgap,
        area: track.area,
        session: track.session,
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use crate::{
        SpriteShrinkCDError,
        cue_parser::parse_cue,
        lib_structs::{RleSectorMap, SectorType},
        mapper::{MapperError, disc_files},
    };
    use super::*;

    fn manifest(
        files: Vec<DiscFile>,
        runs: &[(u32, SectorType)],
    ) -> DiscManifest<u64> {
        DiscManifest {
            files,
            lba_map: Vec::new(),
            rle_sector_map: RleSectorMap { runs: runs.to_vec() },
            audio_block_map: Vec::new(),
            data_stream_layout: Vec::new(),
            subheader_index: Vec::new(),
            disc_exception_index: Vec::new(),
            integrity_hash: 0,
        }
    }

    /// Parses `content` and stores its layout, with each file
    /// `file_sectors` long, in a manifest whose sector map is `runs`.
    /// Returns the sheet and the CUE generated for the joined file.
    fn from_layout(
        content: &str,
        file_sectors: &[u32],
        runs: &[(u32, SectorType)],
    ) -> (CueSheet, String) {
        let sheet = parse_cue("game.cue", content).unwrap();
        let files = disc_files(&sheet, file_sectors).unwrap();
        let generated = generate_cue_string(&manifest(files, runs), "game.bin");
        (sheet, lf_lines(&generated))
    }

    /// `sheet` with LF line endings, after checking that every line ends
    /// with CRLF, so the expected sheets in these tests can use `\n`.
    #[track_caller]
    fn lf_lines(sheet: &str) -> String {
        assert!(
            sheet.ends_with("\r\n")
                && sheet.matches('\n').count() == sheet.matches("\r\n").count(),
            "not CRLF throughout: {sheet:?}"
        );
        sheet.replace("\r\n", "\n")
    }

    /// Asserts that `generated` parses to the same sheet as `expected`.
    #[track_caller]
    fn assert_same_sheet(generated: &str, expected: &str) {
        assert_eq!(
            parse_cue("game.cue", generated).unwrap(),
            parse_cue("game.cue", expected).unwrap(),
            "generated:\n{generated}"
        );
    }

    #[test]
    fn a_layout_is_printed_for_the_joined_file() {
        let (_, generated) = from_layout(
            "\
FILE \"disc.bin\" BINARY
  TRACK 01 MODE2/2352
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 00:40:00
    INDEX 01 00:42:00
",
            &[6000],
            &[],
        );
        assert_eq!(
            generated,
            "FILE \"game.bin\" BINARY\n\
            \x20 TRACK 01 MODE2/2352\n\
            \x20   INDEX 01 00:00:00\n\
            \x20 TRACK 02 AUDIO\n\
            \x20   INDEX 00 00:40:00\n\
            \x20   INDEX 01 00:42:00\n"
        );
    }

    #[test]
    fn gaps_and_gdrom_areas_are_printed_for_the_joined_file() {
        // The gaps add no sectors to the files; track 3 starts after
        // 300 + 450 sectors (00:10:00).
        let (_, generated) = from_layout(
            "\
REM SINGLE-DENSITY AREA
FILE \"t1.bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
    POSTGAP 00:02:00
FILE \"t2.bin\" BINARY
  TRACK 02 AUDIO
    PREGAP 00:02:00
    INDEX 01 00:00:00
REM HIGH-DENSITY AREA
FILE \"t3.bin\" BINARY
  TRACK 03 MODE1/2352
    INDEX 01 00:00:00
",
            &[300, 450, 300],
            &[],
        );
        assert_eq!(
            generated,
            "REM SINGLE-DENSITY AREA\n\
            FILE \"game.bin\" BINARY\n\
            \x20 TRACK 01 MODE1/2352\n\
            \x20   INDEX 01 00:00:00\n\
            \x20   POSTGAP 00:02:00\n\
            \x20 TRACK 02 AUDIO\n\
            \x20   PREGAP 00:02:00\n\
            \x20   INDEX 01 00:04:00\n\
            REM HIGH-DENSITY AREA\n\
            \x20 TRACK 03 MODE1/2352\n\
            \x20   INDEX 01 00:10:00\n"
        );
    }

    #[test]
    fn each_file_s_indices_move_to_where_the_file_starts() {
        // Track 2's file starts after track 1's 3000 sectors (00:40:00).
        let (_, generated) = from_layout(
            "\
FILE \"game (Track 1).bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE \"game (Track 2).bin\" BINARY
  TRACK 02 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
",
            &[3000, 4500],
            &[],
        );
        assert_same_sheet(
            &generated,
            "\
FILE \"game.bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 00:40:00
    INDEX 01 00:42:00
",
        );
    }

    #[test]
    fn the_layout_keeps_each_file_s_name_and_length() {
        let sheet = parse_cue(
            "game.cue",
            "\
FILE \"a.bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE \"b.bin\" BINARY
  TRACK 02 AUDIO
    INDEX 01 00:02:00
",
        )
        .unwrap();
        let files = disc_files(&sheet, &[3000, 4500]).unwrap();
        let summary: Vec<(&str, u32, Vec<u32>)> = files
            .iter()
            .map(|file| {
                (
                    file.name.as_str(),
                    file.sector_count,
                    file.tracks
                        .iter()
                        .flat_map(|track| {
                            track.indices.iter().map(|i| i.sector)
                        })
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [("a.bin", 3000, vec![0]), ("b.bin", 4500, vec![150])]
        );
    }

    #[test]
    fn the_split_sheet_is_the_source_sheet() {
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
";
        for (source, file_sectors) in
            [(GDROM, &[300, 450, 300][..]), (TWO_SESSIONS, &[300, 450])]
        {
            let (sheet, _) = from_layout(source, file_sectors, &[]);
            let files = disc_files(&sheet, file_sectors).unwrap();
            let split = generate_split_cue_string(&files);
            assert_same_sheet(&split, source);
        }
    }

    /// Audio in session 1, a data track in session 2.
    const TWO_SESSIONS: &str = "\
REM SESSION 01
FILE \"t1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
REM LEAD-OUT 01:30:00
REM SESSION 02
REM LEAD-IN 01:00:00
REM PREGAP 00:02:00
FILE \"t2.bin\" BINARY
  TRACK 02 MODE2/2352
    INDEX 01 00:00:00
";

    #[test]
    fn sessions_are_printed_for_the_joined_file() {
        let (_, generated) = from_layout(TWO_SESSIONS, &[300, 450], &[]);
        assert_eq!(
            generated,
            "REM SESSION 01\n\
            FILE \"game.bin\" BINARY\n\
            \x20 TRACK 01 AUDIO\n\
            \x20   INDEX 01 00:00:00\n\
            REM LEAD-OUT 01:30:00\n\
            REM SESSION 02\n\
            REM LEAD-IN 01:00:00\n\
            REM PREGAP 00:02:00\n\
            \x20 TRACK 02 MODE2/2352\n\
            \x20   INDEX 01 00:04:00\n"
        );
    }

    #[test]
    fn audio_tracks_without_pregaps_stay_separate() {
        const SHEET: &str = "\
FILE \"game.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 03:00:00
";
        let (_, generated) =
            from_layout(SHEET, &[30_000], &[(30_000, SectorType::Audio)]);
        assert_same_sheet(&generated, SHEET);
    }

    /// Data, then a data track with a two-second pregap.
    const DATA_PREGAP: &str = "\
FILE \"game.bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
  TRACK 02 MODE2/2352
    INDEX 00 01:00:00
    INDEX 01 01:02:00
";

    #[test]
    fn a_data_pregap_split_by_analysis_is_still_one_pregap() {
        // The analyzer types each pregap sector on its own, so one damaged
        // sector splits the pregap into runs.
        let (_, generated) = from_layout(
            DATA_PREGAP,
            &[5650],
            &[
                (4500, SectorType::Mode1),
                (100, SectorType::PregapMode2),
                (1, SectorType::PregapMode2Exception),
                (49, SectorType::PregapMode2),
                (1000, SectorType::Mode2Form1),
            ],
        );
        assert_same_sheet(&generated, DATA_PREGAP);
    }

    #[test]
    fn a_blank_data_pregap_keeps_its_index_00() {
        // An all-zero pregap sector is analyzed as zeroed data, not pregap.
        let (_, generated) = from_layout(
            DATA_PREGAP,
            &[5650],
            &[
                (4500, SectorType::Mode1),
                (150, SectorType::ZeroedMode2Data),
                (1000, SectorType::Mode2Form1),
            ],
        );
        assert_same_sheet(&generated, DATA_PREGAP);
    }

    /// The per-track layout of `content` with each file `file_sectors`
    /// long, for a disc named `game.bin`.
    fn tracks_of(
        content: &str,
        file_sectors: &[u32],
    ) -> Result<Vec<DiscFile>, TrackSplitProblem> {
        track_files(&layout(content, file_sectors), "game.bin")
    }

    /// A manifest of `content`'s layout, with each file `file_sectors`
    /// long.
    fn layout(content: &str, file_sectors: &[u32]) -> DiscManifest<u64> {
        let sheet = parse_cue("game.cue", content).unwrap();
        manifest(disc_files(&sheet, file_sectors).unwrap(), &[])
    }

    #[test]
    fn one_file_is_cut_at_each_track_s_first_index() {
        // Track 2's pregap (INDEX 00) starts its file; track 3 has a
        // PREGAP that isn't in the data.
        let files = tracks_of(
            "\
FILE \"disc.bin\" BINARY
  TRACK 01 MODE2/2352
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 00:40:00
    INDEX 01 00:42:00
  TRACK 03 AUDIO
    PREGAP 00:02:00
    INDEX 01 01:00:00
",
            &[6000],
        )
        .unwrap();
        let sizes: Vec<(&str, u32)> = files
            .iter()
            .map(|file| (file.name.as_str(), file.sector_count))
            .collect();
        assert_eq!(
            sizes,
            [
                ("game (Track 1).bin", 3000),
                ("game (Track 2).bin", 1500),
                ("game (Track 3).bin", 1500),
            ]
        );
        assert_same_sheet(
            &generate_split_cue_string(&files),
            "\
FILE \"game (Track 1).bin\" BINARY
  TRACK 01 MODE2/2352
    INDEX 01 00:00:00
FILE \"game (Track 2).bin\" BINARY
  TRACK 02 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
FILE \"game (Track 3).bin\" BINARY
  TRACK 03 AUDIO
    PREGAP 00:02:00
    INDEX 01 00:00:00
",
        );
    }

    #[test]
    fn a_file_s_first_track_keeps_the_sectors_before_its_index() {
        // The second file's track starts 2 seconds (150 sectors) in.
        let files = tracks_of(
            "\
FILE \"a.bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE \"b.bin\" BINARY
  TRACK 02 AUDIO
    INDEX 01 00:02:00
",
            &[300, 450],
        )
        .unwrap();
        assert_eq!(files[1].sector_count, 450);
        assert_eq!(files[1].tracks[0].indices[0].sector, 150);
    }

    #[test]
    fn ten_tracks_or_more_get_two_digit_numbers_and_one_gets_none() {
        let mut sheet = String::from("FILE \"disc.bin\" BINARY\n");
        for track in 1..=10 {
            let second = track - 1;
            write!(
                sheet,
                "  TRACK {track:02} AUDIO\n    INDEX 01 00:{second:02}:00\n"
            )
            .unwrap();
        }
        let files = tracks_of(&sheet, &[10 * 75]).unwrap();
        assert_eq!(files[0].name, "game (Track 01).bin");
        assert_eq!(files[9].name, "game (Track 10).bin");

        let one = tracks_of(
            "FILE \"disc.bin\" BINARY\n  TRACK 01 MODE1/2352\n    \
            INDEX 01 00:00:00\n",
            &[300],
        )
        .unwrap();
        assert_eq!(one[0].name, "game.bin");
    }

    #[test]
    fn sessions_are_cut_only_when_each_file_holds_one_track() {
        let files = tracks_of(TWO_SESSIONS, &[300, 450]).unwrap();
        assert_same_sheet(
            &generate_split_cue_string(&files),
            &TWO_SESSIONS
                .replace("t1.bin", "game (Track 1).bin")
                .replace("t2.bin", "game (Track 2).bin"),
        );

        let one_file = "\
REM SESSION 01
FILE \"game.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
REM LEAD-OUT 00:04:00
REM SESSION 02
  TRACK 02 MODE2/2352
    INDEX 01 00:10:00
";
        assert_eq!(
            tracks_of(one_file, &[1500]),
            Err(TrackSplitProblem::SessionsInOneFile)
        );
    }

    #[test]
    fn a_disc_whose_tracks_dont_cut_into_files_is_refused() {
        use TrackSplitProblem::{
            MisplacedTrack, NoTracks, TrackNumber, UntrackedFile,
        };

        let track = |number: u8| {
            format!("  TRACK {number:02} AUDIO\n    INDEX 01 00:00:00\n")
        };
        let file = |name: &str| format!("FILE \"{name}\" BINARY\n");
        let numbered = |numbers: &[u8]| {
            let mut sheet = String::new();
            for (position, &number) in numbers.iter().enumerate() {
                sheet += &file(&format!("{position}.bin"));
                sheet += &track(number);
            }
            sheet
        };
        let untracked =
            format!("{}{}{}", file("a.bin"), track(1), file("b.bin"));
        for (content, sectors, expected) in [
            (DATA_PREGAP.to_string(), &[4000][..], MisplacedTrack(2)),
            (numbered(&[1, 1]), &[10, 10], TrackNumber(1)),
            (numbered(&[1, 100]), &[10, 10], TrackNumber(100)),
            (numbered(&[0]), &[10], TrackNumber(0)),
            (untracked, &[10, 10], UntrackedFile("b.bin".into())),
        ] {
            assert_eq!(
                tracks_of(&content, sectors),
                Err(expected),
                "{content}"
            );
        }

        // The parser refuses a sheet with no tracks; an archive can still
        // hold one.
        let mut empty = layout(DATA_PREGAP, &[4000]);
        for file in &mut empty.files {
            file.tracks.clear();
            file.sector_count = 0;
        }
        assert_eq!(track_files(&empty, "game.bin"), Err(NoTracks));
    }

    #[test]
    fn the_layout_needs_one_length_per_file() {
        let sheet = parse_cue("game.cue", DATA_PREGAP).unwrap();
        assert!(matches!(
            disc_files(&sheet, &[1, 2]),
            Err(SpriteShrinkCDError::Mapper(MapperError::FileCountMismatch(
                2, 1
            )))
        ));
    }
}
