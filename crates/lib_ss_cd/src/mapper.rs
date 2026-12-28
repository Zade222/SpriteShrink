use std::{borrow::Cow, io};

use thiserror::Error;

use crate::{
    analyze::analyze_data_sector,
    lib_error_handling::SpriteShrinkCDError,
    lib_structs::{
        CueFile, CueSheet, DiscFile, DiscIndex, DiscTrack, ExceptionRegistry,
        MsfTime, RleSectorMap, SectorMap, SectorMapResult, SectorType,
        SubHeaderEntry, SubheaderRegistry, Track, TrackType,
    },
};

#[derive(Error, Debug)]
pub enum MapperError {
    #[error("Track {0} is missing an INDEX 01 entry.")]
    MissingIndex01(u8),
    #[error("The CUE sheet is empty and contains no files to map.")]
    EmptyCueSheet,
    #[error(
        "The number of file lengths provided ({0}) does not match the number of files in the CUE sheet ({1})."
    )]
    FileCountMismatch(usize, usize),
    #[error("More different exceptions were found than a u32 ID can number.")]
    TooManyExceptions,
    #[error(
        "More than 65,536 different subheaders were found, more than a u16 ID can number."
    )]
    TooManySubheaders,
    #[error("A disc refers to exception {0}, which was never registered.")]
    UnregisteredException(u32),
    #[error("A disc refers to subheader {0}, which was never registered.")]
    UnregisteredSubheader(u16),
}

/// Gives a disc's sectors, numbered from the start of its first file, so
/// the library doesn't read the file system itself.
pub trait SectorDataProvider {
    /// The 2352 bytes of sector `sector_index`.
    ///
    /// # Errors
    ///
    /// Whatever error the host has for a sector it can't read.
    fn read_sector(&mut self, sector_index: u32) -> io::Result<[u8; 2352]>;
}

/// Reads every sector of a disc from `provider`, works out its type, and
/// returns the sector map, the exception and subheader indexes (registering
/// new exception data and subheaders), and the LBA map. A disc of several
/// files is first mapped onto one image, `file_sec_count` giving each
/// file's sectors.
///
/// # Errors
///
/// - `SpriteShrinkCDError::Mapper` if `file_sec_count` doesn't give one
///   length per file of the sheet, for a sheet with no files, or for a
///   track without INDEX 01.
/// - `SpriteShrinkCDError::Io` with `provider`'s own error, for a sector it
///   can't read.
pub fn analyze_and_map_disc(
    cue_sheet: &CueSheet,
    file_sec_count: &[u32],
    provider: &mut impl SectorDataProvider,
    subheader_registry: &SubheaderRegistry,
    exception_registry: &ExceptionRegistry,
) -> Result<SectorMapResult, SpriteShrinkCDError> {
    let mut mapper = DiscMapper::new(
        cue_sheet,
        file_sec_count,
        subheader_registry,
        exception_registry,
    )?;
    for sector in 0..mapper.sector_count() {
        mapper.classify_next(&provider.read_sector(sector)?);
    }
    Ok(mapper.finish())
}

/// Classifies a disc's sectors one at a time, in order, for a caller that
/// also needs each sector's bytes. [`analyze_and_map_disc`] is a loop over
/// it.
pub(crate) struct DiscMapper<'a> {
    sectors: Vec<SectorType>,
    next: u32,
    subheaders: SubheaderRuns,
    last_subheader: Option<([u8; 8], u16)>,
    lba_map: Vec<(u32, u32)>,
    current_offset: Option<u32>,
    exception_index: Vec<(u32, u32)>,
    subheader_registry: &'a SubheaderRegistry,
    exception_registry: &'a ExceptionRegistry,
}

impl<'a> DiscMapper<'a> {
    pub(crate) fn new(
        cue_sheet: &CueSheet,
        file_sec_count: &[u32],
        subheader_registry: &'a SubheaderRegistry,
        exception_registry: &'a ExceptionRegistry,
    ) -> Result<Self, SpriteShrinkCDError> {
        if file_sec_count.len() != cue_sheet.files.len() {
            return Err(MapperError::FileCountMismatch(
                file_sec_count.len(),
                cue_sheet.files.len(),
            )
            .into());
        }

        let normalized_sheet = if cue_sheet.files.len() > 1 {
            Cow::Owned(normalize_cue_sheet(
                cue_sheet,
                file_sec_count,
                &cue_sheet.source_filename,
            ))
        } else {
            Cow::Borrowed(cue_sheet)
        };

        let total_sectors = file_sec_count.iter().sum::<u32>();
        let tracks = &normalized_sheet
            .files
            .first()
            .ok_or(MapperError::EmptyCueSheet)?
            .tracks;
        Ok(Self {
            sectors: coarse_sector_types(tracks, total_sectors)?,
            next: 0,
            subheaders: SubheaderRuns::default(),
            last_subheader: None,
            lba_map: Vec::new(),
            current_offset: None,
            exception_index: Vec::new(),
            subheader_registry,
            exception_registry,
        })
    }

    /// The disc's length in sectors.
    pub(crate) fn sector_count(&self) -> u32 {
        u32::try_from(self.sectors.len()).unwrap_or(u32::MAX)
    }

    pub(crate) fn classify_next(&mut self, data: &[u8; 2352]) -> SectorType {
        let index = self.next;
        let Some(sector_type) = self.sectors.get_mut(index as usize) else {
            return SectorType::None;
        };
        self.next += 1;
        match *sector_type {
            SectorType::Mode1
            | SectorType::Mode2Form1
            | SectorType::PregapMode1
            | SectorType::PregapMode2 => {}
            SectorType::None => {
                *sector_type = SectorType::PregapAudio;
                return *sector_type;
            }
            _ => return *sector_type,
        }

        /*Extraction gives each sector the number its index plus the LBA
        map's offset there. A header that holds a number at or past its
        index sets the offset from here on; a header below its index, or
        not a valid MSF time, can't, and its sector won't rebuild plain.*/
        if let Some(header_lba) = header_number(data)
            && let Some(detected_offset) = header_lba.checked_sub(index)
            && self.current_offset != Some(detected_offset)
        {
            //A first header, or the offset changed (likely a GD-ROM gap)
            self.lba_map.push((index, detected_offset));
            self.current_offset = Some(detected_offset);
        }

        let analysis = analyze_data_sector(
            data,
            *sector_type,
            self.current_offset.and_then(|offset| index.checked_add(offset)),
        );
        *sector_type = analysis.sector_type;

        if let Some(subheader) = data
            .get(analysis.sector_type.metadata_range())
            .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        {
            let id = match self.last_subheader {
                Some((last, id)) if last == subheader => id,
                _ => self.subheader_registry.get_or_register(subheader),
            };
            self.last_subheader = Some((subheader, id));
            self.subheaders.add(index, id);
        }

        if let Some(exception) = analysis.exception_data {
            let id = self.exception_registry.get_or_register(exception);
            self.exception_index.push((index, id));
        }

        analysis.sector_type
    }

    /// What the disc's sectors gave, once every one is classified.
    pub(crate) fn finish(self) -> SectorMapResult {
        debug_assert_eq!(self.next, self.sector_count());
        SectorMapResult {
            sector_map: SectorMap { sectors: self.sectors },
            exception_index: self.exception_index,
            subheader_index: self.subheaders.finish(),
            lba_map: self.lba_map,
        }
    }
}

/// Each sector's type as its track gives it, before any sector is read:
/// pregap from the track's start (INDEX 00, or INDEX 01 without one) to
/// INDEX 01, then audio, Mode 1 or Mode 2 Form 1 up to the next track.
/// Sectors no track covers stay `SectorType::None`.
///
/// # Errors
///
/// `MapperError::MissingIndex01` for a track without INDEX 01.
fn coarse_sector_types(
    tracks: &[Track],
    total_sectors: u32,
) -> Result<Vec<SectorType>, MapperError> {
    let mut sectors = vec![SectorType::None; total_sectors as usize];
    let mut tracks_iter = tracks.iter().peekable();

    while let Some(track) = tracks_iter.next() {
        let track_start_sector = get_track_start_sector(track)?;
        let content_start = get_track_content_start(track)?;
        let next_track_start = match tracks_iter.peek() {
            Some(next_track) => get_track_start_sector(next_track)?,
            None => total_sectors,
        };

        let coarse_pregap_type = match track.track_type {
            TrackType::Audio => SectorType::PregapAudio,
            TrackType::Mode1_2352 => SectorType::PregapMode1,
            TrackType::Mode2_2352 => SectorType::PregapMode2,
        };

        for i in track_start_sector..content_start {
            if let Some(sector) = sectors.get_mut(i as usize) {
                *sector = coarse_pregap_type;
            }
        }

        let coarse_type = match track.track_type {
            TrackType::Audio => SectorType::Audio,
            TrackType::Mode1_2352 => SectorType::Mode1,
            TrackType::Mode2_2352 => SectorType::Mode2Form1,
        };

        for i in content_start..next_track_start {
            if let Some(sector) = sectors.get_mut(i as usize) {
                *sector = coarse_type;
            }
        }
    }
    Ok(sectors)
}

/// Builds a disc's subheader index: runs of consecutive sectors that have
/// the same subheader.
#[derive(Default)]
struct SubheaderRuns {
    runs: Vec<SubHeaderEntry>,
    /// The last run, which the next sector may extend.
    open: Option<SubHeaderEntry>,
}

impl SubheaderRuns {
    /// Adds `sector`, whose subheader is `id`. Sectors must come in
    /// increasing order. A sector extends the last run if it directly
    /// follows it with the same `id`, and the run's count has room;
    /// otherwise it starts a run.
    fn add(&mut self, sector: u32, id: u16) {
        if let Some(run) = &mut self.open
            && run.data_id == id
            && run.count < u32::MAX
            && run.start_lba.checked_add(run.count) == Some(sector)
        {
            run.count += 1;
            return;
        }
        let run = SubHeaderEntry { start_lba: sector, count: 1, data_id: id };
        if let Some(closed) = self.open.replace(run) {
            self.runs.push(closed);
        }
    }

    /// Every run, in sector order.
    fn finish(mut self) -> Vec<SubHeaderEntry> {
        self.runs.extend(self.open);
        self.runs
    }
}

fn get_track_content_start(track: &Track) -> Result<u32, MapperError> {
    track
        .indices
        .iter()
        .find(|i| i.number == 1)
        .map(|i| (i.position).to_total_frames())
        .ok_or(MapperError::MissingIndex01(track.number))
}

fn get_track_start_sector(track: &Track) -> Result<u32, MapperError> {
    let index_01 = track
        .indices
        .iter()
        .find(|i| i.number == 1)
        .map(|i| i.position.to_total_frames())
        .ok_or(MapperError::MissingIndex01(track.number))?;

    let index_00 = track
        .indices
        .iter()
        .find(|i| i.number == 0)
        .map(|i| i.position.to_total_frames());

    Ok(index_00.unwrap_or(index_01))
}

/// Lists a disc's files, tracks and indices for its manifest, so the CUE
/// sheet can be written back on extraction.
///
/// Index positions stay relative to their own file, as the CUE sheet gives
/// them, so the original file layout can be rebuilt as well as a single
/// joined file.
///
/// # Arguments
///
/// * `cue_sheet`: The parsed CUE sheet.
/// * `file_sec_count`: The length of each of the sheet's files in sectors,
///   in the same order.
///
/// # Errors
///
/// `SpriteShrinkCDError::Mapper` if `file_sec_count` doesn't have one
/// length per file.
pub fn disc_files(
    cue_sheet: &CueSheet,
    file_sec_count: &[u32],
) -> Result<Vec<DiscFile>, SpriteShrinkCDError> {
    if file_sec_count.len() != cue_sheet.files.len() {
        return Err(MapperError::FileCountMismatch(
            file_sec_count.len(),
            cue_sheet.files.len(),
        )
        .into());
    }

    Ok(cue_sheet
        .files
        .iter()
        .zip(file_sec_count)
        .map(|(file, &sector_count)| DiscFile {
            name: file.name.clone(),
            sector_count,
            tracks: file
                .tracks
                .iter()
                .map(|track| DiscTrack {
                    number: track.number,
                    track_type: track.track_type,
                    indices: track
                        .indices
                        .iter()
                        .map(|index| DiscIndex {
                            number: index.number,
                            sector: index.position.to_total_frames(),
                        })
                        .collect(),
                    pregap: track.pregap,
                    postgap: track.postgap,
                    area: track.area,
                    session: track.session,
                })
                .collect(),
        })
        .collect())
}

fn normalize_cue_sheet(
    source_sheet: &CueSheet,
    file_sec_count: &[u32],
    new_bin_filename: &str,
) -> CueSheet {
    let mut normalized_tracks = Vec::new();
    let mut file_start_offset: u32 = 0;

    for (file, &sector_count) in source_sheet.files.iter().zip(file_sec_count) {
        for track in &file.tracks {
            let mut new_track = track.clone();
            new_track.indices.clear();

            let offset = file_start_offset;

            for index in &track.indices {
                let relative_sectors = index.position.to_total_frames();
                let absolute_sectors = offset + relative_sectors;

                let mut new_index = index.clone();
                new_index.position =
                    MsfTime::from_total_frames(absolute_sectors);
                new_track.indices.push(new_index);
            }
            normalized_tracks.push(new_track);
        }

        file_start_offset += sector_count;
    }

    CueSheet {
        source_filename: new_bin_filename.to_string(),
        files: vec![CueFile {
            name: new_bin_filename.to_string(),
            tracks: normalized_tracks,
        }],
    }
}

#[must_use]
pub fn rle_encode_map(sector_map: &SectorMap) -> RleSectorMap {
    let mut runs: Vec<(u32, SectorType)> = Vec::new();

    let Some((&first, rest)) = sector_map.sectors.split_first() else {
        return RleSectorMap { runs };
    };

    let mut current_type = first;
    let mut current_count = 1;

    for &sector_type in rest {
        if sector_type == current_type {
            current_count += 1;
        } else {
            runs.push((current_count, current_type));
            current_type = sector_type;
            current_count = 1;
        }
    }
    runs.push((current_count, current_type));

    RleSectorMap { runs }
}

/// The frame number a data sector's header holds (bytes 12..15, minutes,
/// seconds and frames in BCD), or `None` if they aren't a valid MSF time.
fn header_number(sector: &[u8; 2352]) -> Option<u32> {
    let digits = |bcd: u8, below: u8| {
        let value = from_bcd(bcd);
        (bcd & 0x0F <= 9 && bcd >> 4 <= 9 && value < below)
            .then_some(u32::from(value))
    };
    let minute = digits(sector[12], 100)?;
    let second = digits(sector[13], 60)?;
    let frame = digits(sector[14], 75)?;
    Some((minute * 60 + second) * 75 + frame)
}

pub(crate) const fn from_bcd(bcd: u8) -> u8 {
    let tens = (bcd >> 4) * 10;
    let ones = bcd & 0x0F;
    tens + ones
}

#[cfg(test)]
mod tests {
    use std::iter::repeat_n;

    use proptest::prelude::*;

    use super::*;
    use crate::reconstruction::expand_sector_map;

    const ALL_SECTOR_TYPES: [SectorType; 16] = [
        SectorType::Audio,
        SectorType::Mode1,
        SectorType::Mode1Exception,
        SectorType::Mode2Form1,
        SectorType::Mode2Form1Exception,
        SectorType::Mode2Form2,
        SectorType::Mode2Form2Exception,
        SectorType::PregapMode1,
        SectorType::PregapMode1Exception,
        SectorType::PregapMode2,
        SectorType::PregapMode2Exception,
        SectorType::PregapAudio,
        SectorType::ZeroedAudio,
        SectorType::ZeroedMode1Data,
        SectorType::ZeroedMode2Data,
        SectorType::None,
    ];

    /// A sector map built from runs, so long repeats are common. Adjacent
    /// runs can share a type, which `rle_encode_map` has to merge.
    fn sector_map() -> impl Strategy<Value = Vec<SectorType>> {
        proptest::collection::vec(
            (proptest::sample::select(ALL_SECTOR_TYPES.to_vec()), 1..40_usize),
            0..20,
        )
        .prop_map(|runs| {
            runs.into_iter()
                .flat_map(|(sector_type, count)| repeat_n(sector_type, count))
                .collect()
        })
    }

    fn encode(sectors: &[SectorType]) -> RleSectorMap {
        rle_encode_map(&SectorMap { sectors: sectors.to_vec() })
    }

    proptest! {
        #[test]
        fn expanding_an_encoded_map_gives_it_back(sectors in sector_map()) {
            prop_assert_eq!(expand_sector_map(&encode(&sectors)), sectors);
        }

        #[test]
        fn encoded_runs_are_as_long_as_possible(sectors in sector_map()) {
            let rle = encode(&sectors);
            prop_assert!(rle.runs.iter().all(|&(count, _)| count > 0));
            prop_assert!(rle.runs.windows(2).all(|pair| pair[0].1 != pair[1].1));
        }
    }

    #[test]
    fn a_map_without_repeats_encodes_as_runs_of_one() {
        let rle = encode(&ALL_SECTOR_TYPES);
        assert_eq!(rle.runs.len(), ALL_SECTOR_TYPES.len());
        for (&(count, sector_type), expected) in
            rle.runs.iter().zip(ALL_SECTOR_TYPES)
        {
            assert_eq!((count, sector_type), (1, expected));
        }
    }

    #[test]
    fn an_empty_map_encodes_as_no_runs() {
        assert_eq!(encode(&[]).runs.len(), 0);
    }

    #[test]
    fn a_subheader_run_ends_at_a_gap_or_another_id() {
        let mut runs = SubheaderRuns::default();
        for (sector, id) in [(0, 1), (1, 1), (3, 1), (4, 2)] {
            runs.add(sector, id);
        }
        let run = |start_lba, count, data_id| SubHeaderEntry {
            start_lba,
            count,
            data_id,
        };
        assert_eq!(runs.finish(), [run(0, 2, 1), run(3, 1, 1), run(4, 1, 2)]);
    }
}
