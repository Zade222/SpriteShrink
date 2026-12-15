use crate::lib_structs::{
    CueFile, CueSheet, DiscManifest, DiscTrack, MsfTime, Track, TrackIndex,
};

/// Writes the CUE sheet for a disc extracted to the single file
/// `bin_filename`.
///
/// The tracks and indices come from the manifest's file layout, moved to
/// their positions in the joined file, with each track's PREGAP and
/// POSTGAP, the session lines and, for a GD-ROM, the area markers.
///
/// A GD-ROM or a disc with sessions should be written with
/// [`generate_split_cue_string`] instead (see `DiscManifest::keeps_layout`).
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

/// Writes the CUE sheet for a disc extracted to its original files, as
/// its source sheet listed them: each file with its own name, and indices
/// counted from the start of each file.
///
/// `manifest` must list at least one file, as every manifest
/// [`parse_ssmd_prefix`](crate::parse_ssmd_prefix) returns does: with none,
/// the sheet is empty.
#[must_use]
pub fn generate_split_cue_string<H>(manifest: &DiscManifest<H>) -> String {
    debug_assert!(!manifest.files.is_empty(), "the manifest lists no files");
    let sheet = CueSheet {
        source_filename: String::new(),
        files: manifest
            .files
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
    use crate::{
        SpriteShrinkCDError,
        cue_parser::parse_cue,
        lib_structs::{DiscFile, RleSectorMap, SectorType},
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
            let split = generate_split_cue_string(&manifest(files, &[]));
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
