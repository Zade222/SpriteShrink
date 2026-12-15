use std::{
    fmt::{self, Display, Formatter},
    hash::Hash,
    mem,
    ops::Range,
    sync::atomic::{AtomicU16, AtomicU32, Ordering},
};

use bitcode::{Decode, Encode};
use bytemuck::{Pod, Zeroable};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use sprite_shrink::{ChunkLocation, ChunkMap, FileHeader, FileRegion};
use zerocopy::{FromBytes, Immutable, IntoBytes};

use crate::{lib_error_handling::SpriteShrinkCDError, mapper::MapperError};

pub const SSMD_UID: u16 = 0xd541;

/// The most sectors a disc can have: a GD-ROM's 549,150, which is more than
/// a 99-minute CD's 450,000. Archiving rejects a larger disc, and reading
/// rejects a manifest that claims more, before anything is sized from it.
pub const MAX_DISC_SECTORS: u64 = 549_150;

/// The most files a disc's CUE sheet may list: a CD has at most 99
/// tracks, and Redump gives each its own file. Parsing a sheet and reading
/// an archive both reject more, so extraction never opens more files than
/// this for one disc.
pub const MAX_DISC_FILES: usize = 99;

/// The most sectors one audio block may hold. The compressor writes 16; the
/// rest is room to change that without a format change. Decoding an audio
/// block never produces more than this many sectors of audio.
pub const MAX_AUDIO_BLOCK_SECTORS: u32 = 1024;

#[derive(
    Clone, Debug, Decode, Deserialize, Encode, Eq, PartialEq, Serialize,
)]
pub struct ContentBlock<H> {
    pub start_sector: u32,
    pub sector_count: u32,
    pub content_hash: H,
    pub sector_type: SectorType,
}

#[derive(Debug)]
pub struct CueAnalysisResult {
    pub total_data_size: u64,
    pub cue_sheets: Vec<CueSheet>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueFile {
    pub name: String,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueSheet {
    pub source_filename: String,
    pub files: Vec<CueFile>,
}

impl CueSheet {
    /// Converts the `CueSheet` struct into a String with the format of a
    /// .cue file.
    ///
    /// This is an alias for the standard `to_string()` method provided by
    /// implementing the `Display` trait.
    #[must_use]
    pub fn to_cue_string(&self) -> String {
        self.to_string()
    }
}

impl Display for CueSheet {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let tracks = || self.files.iter().flat_map(|file| &file.tracks);
        let is_gdrom =
            tracks().any(|track| track.area == DiscArea::HighDensity);
        if is_gdrom {
            cue_line!(f, "REM SINGLE-DENSITY AREA")?;
        }
        let mut area = DiscArea::SingleDensity;
        let mut session = 0;

        for file in &self.files {
            if file.tracks.is_empty() {
                cue_line!(f, "FILE \"{}\" BINARY", file.name)?;
            }
            for (position, track) in file.tracks.iter().enumerate() {
                /*A new session or area is marked before the FILE line when
                it starts with the file, as Redump's sheets have it, and
                before the TRACK line otherwise.*/
                write_track_markers(f, track, &mut session, &mut area)?;
                if position == 0 {
                    cue_line!(f, "FILE \"{}\" BINARY", file.name)?;
                }

                cue_line!(
                    f,
                    "  TRACK {:02} {}",
                    track.number,
                    track.track_type
                )?;
                if track.pregap > 0 {
                    let gap = MsfTime::from_total_frames(track.pregap);
                    cue_line!(f, "    PREGAP {gap}")?;
                }
                for index in &track.indices {
                    cue_line!(
                        f,
                        "    INDEX {:02} {}",
                        index.number,
                        index.position
                    )?;
                }
                if track.postgap > 0 {
                    let gap = MsfTime::from_total_frames(track.postgap);
                    cue_line!(f, "    POSTGAP {gap}")?;
                }
                if track.session.lead_out > 0 {
                    let lead_out =
                        MsfTime::from_total_frames(track.session.lead_out);
                    cue_line!(f, "REM LEAD-OUT {lead_out}")?;
                }
            }
        }
        Ok(())
    }
}

/// Writes the lines that come before `track` when it starts a session
/// (`REM SESSION`, then any `REM LEAD-IN` and `REM PREGAP`) or the GD-ROM's
/// high-density area, and moves `session` and `area` on to the track's.
fn write_track_markers(
    f: &mut Formatter<'_>,
    track: &Track,
    session: &mut u8,
    area: &mut DiscArea,
) -> fmt::Result {
    if track.session.number > 0 && track.session.number != *session {
        *session = track.session.number;
        cue_line!(f, "REM SESSION {:02}", track.session.number)?;
        if track.session.lead_in > 0 {
            let lead_in = MsfTime::from_total_frames(track.session.lead_in);
            cue_line!(f, "REM LEAD-IN {lead_in}")?;
        }
        if track.session.pregap > 0 {
            let pregap = MsfTime::from_total_frames(track.session.pregap);
            cue_line!(f, "REM PREGAP {pregap}")?;
        }
    }
    if track.area == DiscArea::HighDensity && *area != DiscArea::HighDensity {
        *area = DiscArea::HighDensity;
        cue_line!(f, "REM HIGH-DENSITY AREA")?;
    }
    Ok(())
}

#[derive(
    Clone, Debug, Decode, Deserialize, Encode, Eq, PartialEq, Serialize,
)]
pub struct DataChunkLayout<H> {
    pub hash: H,
    pub uncomp_len: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct DecodedSectorInfo {
    pub sector_type: SectorType,
    pub stream_offset: u64,
}

/// The metadata of an SSMD archive, read from its prefix by
/// [`parse_ssmd_prefix`].
///
/// [`parse_ssmd_prefix`]: crate::parse_ssmd_prefix
#[derive(Debug)]
pub struct ParsedSSMD<H> {
    pub header: FileHeader,
    pub format_data: SSMDFormatData,
    pub toc: Vec<SSMDTocEntry>,
    pub disc_manifests: Vec<DiscManifest<H>>,
    pub data_dictionary: Vec<u8>,
    /// The chunk and audio block indexes hold absolute file offsets, so a
    /// host can seek straight to a chunk or block.
    pub indices: SSMDIndices<H>,
    pub subheader_table: Vec<[u8; 8]>,
    pub exception_blob: Vec<u8>,
}

/// One source file of a disc, as its CUE sheet listed it.
#[derive(
    Clone, Deserialize, Debug, Decode, Encode, Eq, PartialEq, Serialize,
)]
pub struct DiscFile {
    /// The file name as the CUE sheet's FILE line gave it.
    pub name: String,
    /// The file's length in 2352-byte sectors.
    pub sector_count: u32,
    /// The tracks in the file, in order.
    pub tracks: Vec<DiscTrack>,
}

/// A test manifest's file layout: one file of `sector_count` sectors, the
/// disc's length, with no tracks.
#[cfg(test)]
pub(crate) fn one_file(sector_count: u32) -> Vec<DiscFile> {
    vec![DiscFile { name: "disc.bin".into(), sector_count, tracks: Vec::new() }]
}

/// One track of a disc.
#[derive(
    Clone, Deserialize, Debug, Decode, Encode, Eq, PartialEq, Serialize,
)]
pub struct DiscTrack {
    pub number: u8,
    pub track_type: TrackType,
    pub indices: Vec<DiscIndex>,
    /// Sectors of silence before the track that aren't in its file, from
    /// the CUE sheet's PREGAP command. 0 when it has none.
    pub pregap: u32,
    /// Sectors of silence after the track that aren't in its file, from
    /// the CUE sheet's POSTGAP command. 0 when it has none.
    pub postgap: u32,
    pub area: DiscArea,
    pub session: TrackSession,
}

/// The session a track is in, and the gaps between sessions, from the CUE
/// sheet's `REM SESSION`, `REM LEAD-IN`, `REM PREGAP` and `REM LEAD-OUT`
/// lines. A multi-session disc, such as an Enhanced CD, has its audio in
/// the first session and its data in the second.
///
/// The times are stored as the sheet gives them, and what they mean
/// depends on its layout. On a sheet with a file per track, as Redump
/// and `DiscImageCreator` write them, each is a length, and the gaps aren't
/// in the files. On a single-file sheet, as `IsoBuster` and `ImgBurn` write
/// them, `REM LEAD-OUT` is the time at which the lead-out starts, and the
/// file may hold padding for the gap. So a disc with sessions is only
/// extracted in its original layout: see [`DiscManifest::keeps_layout`].
#[derive(
    Clone,
    Copy,
    Debug,
    Decode,
    Default,
    Deserialize,
    Encode,
    Eq,
    PartialEq,
    Serialize,
)]
pub struct TrackSession {
    /// The session's number, from 1; 0 when the sheet has no `REM SESSION`
    /// lines.
    pub number: u8,
    /// The `REM LEAD-IN` before the session, in sectors, on its first
    /// track; 0 when there is none or it is 00:00:00.
    pub lead_in: u32,
    /// The `REM PREGAP` before the session, in sectors, on its first
    /// track; 0 when there is none or it is 00:00:00.
    pub pregap: u32,
    /// The `REM LEAD-OUT` after the session, in sectors, on its last
    /// track; 0 when there is none or it is 00:00:00.
    pub lead_out: u32,
}

/// The area of a GD-ROM a track is in. Every track of a CD is in the
/// single-density area.
///
/// A GD-ROM's CUE sheet marks its areas with `REM SINGLE-DENSITY AREA`
/// before the first track and `REM HIGH-DENSITY AREA` before the first
/// track of the high-density area, which starts at sector 45000.
#[derive(
    Clone,
    Copy,
    Debug,
    Decode,
    Default,
    Deserialize,
    Encode,
    Eq,
    PartialEq,
    Serialize,
)]
pub enum DiscArea {
    #[default]
    SingleDensity,
    HighDensity,
}

/// One INDEX of a track.
#[derive(
    Clone, Copy, Deserialize, Debug, Decode, Encode, Eq, PartialEq, Serialize,
)]
pub struct DiscIndex {
    pub number: u8,
    /// The index's position, in sectors from the start of its file.
    pub sector: u32,
}

#[derive(
    Clone, Deserialize, Debug, Decode, Encode, Eq, PartialEq, Serialize,
)]
pub struct DiscManifest<H> {
    /// The disc's files, tracks and indices, as its CUE sheet gave them.
    /// Every manifest `parse_ssmd_prefix` returns lists at least one file
    /// and at most `MAX_DISC_FILES`.
    pub files: Vec<DiscFile>,
    pub lba_map: Vec<(u32, u32)>,
    pub rle_sector_map: RleSectorMap,
    pub audio_block_map: Vec<ContentBlock<H>>,
    pub data_stream_layout: Vec<DataChunkLayout<H>>,
    pub subheader_index: Vec<SubHeaderEntry>,
    pub disc_exception_index: Vec<(u32, u32)>,
    pub integrity_hash: u64,
}

impl<H> DiscManifest<H> {
    /// Whether the disc is a GD-ROM: a track of its file layout is in the
    /// high-density area.
    #[must_use]
    pub fn is_gdrom(&self) -> bool {
        self.files
            .iter()
            .flat_map(|file| &file.tracks)
            .any(|track| track.area == DiscArea::HighDensity)
    }

    /// Whether the disc must be extracted in its original file layout,
    /// never joined: a GD-ROM, or a disc whose sheet has session lines.
    /// No emulator is known to run a joined GD-ROM sheet, and session times
    /// mean different things in the two layouts (see [`TrackSession`]).
    #[must_use]
    pub fn keeps_layout(&self) -> bool {
        keeps_layout(
            self.files
                .iter()
                .flat_map(|file| &file.tracks)
                .map(|track| (track.area, track.session)),
        )
    }
}

impl CueSheet {
    /// [`DiscManifest::keeps_layout`] for a parsed sheet, so compression
    /// can check that the disc's files can be written back.
    #[must_use]
    pub fn keeps_layout(&self) -> bool {
        keeps_layout(
            self.files
                .iter()
                .flat_map(|file| &file.tracks)
                .map(|track| (track.area, track.session)),
        )
    }
}

/// Whether a disc with these tracks (each one's area and session) must
/// keep its original file layout.
///
/// A joined GD-ROM sheet isn't known to work in any emulator. The session
/// times mean different things in a single-file sheet and a sheet with a
/// file per track (see [`TrackSession`]), so they can't be carried from
/// one layout to the other.
fn keeps_layout(
    mut tracks: impl Iterator<Item = (DiscArea, TrackSession)>,
) -> bool {
    tracks.any(|(area, session)| {
        area == DiscArea::HighDensity || session.number > 0
    })
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct ExceptionInfo {
    pub exception_type: ExceptionType,
    pub data_offset: u32,
}

pub struct ExceptionRegistry {
    map: DashMap<Vec<u8>, u32>,
    next_id: AtomicU32,
}

/*The `Debug` impls below give counts, not contents: a disc can have
hundreds of thousands of sectors and exceptions.*/
impl fmt::Debug for ExceptionRegistry {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExceptionRegistry")
            .field("entries", &self.map.len())
            .field("next_id", &self.next_id)
            .finish()
    }
}

impl ExceptionRegistry {
    pub fn get_or_register(&self, data: Vec<u8>) -> u32 {
        *self
            .map
            .entry(data)
            .or_insert_with(|| self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    /// Builds the exception blob and its index with the entries sorted by
    /// their bytes.
    ///
    /// Discs analysed in parallel register entries in whatever order their
    /// threads reach them, so registration IDs differ from run to run.
    /// Sorting makes the blob depend only on which entries exist, and the
    /// returned table moves each disc's registration IDs onto it.
    ///
    /// # Errors
    ///
    /// Returns `MapperError::TooManyExceptions` if more entries were
    /// registered than a `u32` ID can number.
    pub fn sorted_table(&self) -> Result<ExceptionTable, SpriteShrinkCDError> {
        let (entries, new_ids) =
            order_by_bytes(&self.map).ok_or(MapperError::TooManyExceptions)?;

        /*Sized up front: growing by doubling would copy the blob as it
        grows, and leave up to twice its size allocated when it's turned
        into an `Arc<[u8]>`.*/
        let mut blob = Vec::with_capacity(entries.iter().map(Vec::len).sum());
        let mut index = Vec::with_capacity(entries.len());

        for data in entries {
            index.push(blob.len() as u64);
            blob.extend_from_slice(&data);
        }

        Ok(ExceptionTable { blob, index, new_ids })
    }
}

/// The exception blob shared by every disc in an archive, sorted by bytes.
#[derive(Debug)]
pub struct ExceptionTable {
    /// Every exception's data, one after another.
    pub blob: Vec<u8>,
    /// The offset of each exception in `blob`, by ID.
    pub index: Vec<u64>,
    /// The sorted ID of each registration ID.
    new_ids: Vec<u32>,
}

impl ExceptionTable {
    /// Replaces the registration IDs in a disc's exception index with
    /// sorted IDs. Apply it once to each disc's index.
    ///
    /// # Errors
    ///
    /// Returns `MapperError::UnregisteredException` for an ID the registry
    /// never handed out. Entries before it have already been replaced.
    pub fn renumber(
        &self,
        exception_index: &mut [(u32, u32)],
    ) -> Result<(), SpriteShrinkCDError> {
        for (_lba, id) in exception_index {
            *id = usize::try_from(*id)
                .ok()
                .and_then(|old| self.new_ids.get(old))
                .copied()
                .ok_or(MapperError::UnregisteredException(*id))?;
        }

        Ok(())
    }
}

impl Default for ExceptionRegistry {
    fn default() -> Self {
        Self { map: DashMap::new(), next_id: AtomicU32::new(0) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExceptionType {
    Mode1,
    Mode2Form1,
    Mode2Form2,
    None,
}

pub struct SubheaderRegistry {
    map: DashMap<[u8; 8], u16>,
    next_id: AtomicU16,
}

impl fmt::Debug for SubheaderRegistry {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubheaderRegistry")
            .field("entries", &self.map.len())
            .field("next_id", &self.next_id)
            .finish()
    }
}

impl SubheaderRegistry {
    pub fn get_or_register(&self, data: [u8; 8]) -> u16 {
        *self
            .map
            .entry(data)
            .or_insert_with(|| self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    /// Builds the subheader table with the entries sorted by their bytes.
    ///
    /// Discs analysed in parallel register entries in whatever order their
    /// threads reach them, so registration IDs differ from run to run.
    /// Sorting makes the table depend only on which entries exist, and the
    /// returned table moves each disc's registration IDs onto it.
    ///
    /// # Errors
    ///
    /// Returns `MapperError::TooManySubheaders` if more than 65,536
    /// different subheaders were registered. Their `u16` IDs wrapped around
    /// during registration, so some discs share IDs that mean different
    /// subheaders.
    pub fn sorted_table(&self) -> Result<SubheaderTable, SpriteShrinkCDError> {
        let (entries, new_ids) =
            order_by_bytes(&self.map).ok_or(MapperError::TooManySubheaders)?;

        Ok(SubheaderTable { entries, new_ids })
    }
}

/// The subheader table shared by every disc in an archive, sorted by bytes.
#[derive(Debug)]
pub struct SubheaderTable {
    /// The subheaders, by ID.
    pub entries: Vec<[u8; 8]>,
    /// The sorted ID of each registration ID.
    new_ids: Vec<u16>,
}

impl SubheaderTable {
    /// Replaces the registration IDs in a disc's subheader index with
    /// sorted IDs. Apply it once to each disc's index.
    ///
    /// Each registration ID maps to exactly one sorted ID, so neighbouring
    /// runs that had different IDs still do.
    ///
    /// # Errors
    ///
    /// Returns `MapperError::UnregisteredSubheader` for an ID the registry
    /// never handed out. Entries before it have already been replaced.
    pub fn renumber(
        &self,
        subheader_index: &mut [SubHeaderEntry],
    ) -> Result<(), SpriteShrinkCDError> {
        for entry in subheader_index {
            entry.data_id = self
                .new_ids
                .get(usize::from(entry.data_id))
                .copied()
                .ok_or(MapperError::UnregisteredSubheader(entry.data_id))?;
        }

        Ok(())
    }
}

/// Sorts a registry's entries by their bytes. Returns the entries in that
/// order, and a table giving each registration ID's position in it.
///
/// A registry hands out IDs from a counter inside the map's entry lock, so
/// the IDs are exactly `0..len` unless the counter wrapped. Returns `None`
/// then, as a position no longer fits in `I`.
fn order_by_bytes<K, I>(map: &DashMap<K, I>) -> Option<(Vec<K>, Vec<I>)>
where
    K: Clone + Eq + Hash + Ord,
    I: Copy + Default + TryFrom<usize>,
    usize: TryFrom<I>,
{
    let mut pairs: Vec<(K, I)> =
        map.iter().map(|pair| (pair.key().clone(), *pair.value())).collect();

    // Keys are unique, so an unstable sort still has one result.
    pairs.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));

    let mut new_ids = vec![I::default(); pairs.len()];
    let mut entries = Vec::with_capacity(pairs.len());

    for (position, (key, old_id)) in pairs.into_iter().enumerate() {
        let slot = usize::try_from(old_id)
            .ok()
            .and_then(|old| new_ids.get_mut(old))?;
        *slot = I::try_from(position).ok()?;
        entries.push(key);
    }

    Some((entries, new_ids))
}

impl Default for SubheaderRegistry {
    fn default() -> Self {
        Self { map: DashMap::new(), next_id: AtomicU16::new(0) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsfTime {
    pub minute: u8,
    pub second: u8,
    pub frame: u8,
}

impl MsfTime {
    /// Converts the MSF time into an absolute total number of frames, aka
    /// sectors, from the beginning of the file.
    #[must_use]
    pub fn to_total_frames(&self) -> u32 {
        ((u32::from(self.minute) * 60) + u32::from(self.second)) * 75
            + u32::from(self.frame)
    }

    /// Creates a new `MsfTime` from an absolute sector count.
    /// If called on an already relative CUE sheet type, will return the same
    /// values. Minutes past 255, far beyond any disc, saturate; archives
    /// with such times are refused when read.
    #[must_use]
    pub fn from_total_frames(total_frames: u32) -> Self {
        let minutes = total_frames / (60 * 75);
        MsfTime {
            minute: u8::try_from(minutes).unwrap_or(u8::MAX),
            //Below 60 and 75, so they fit.
            second: ((total_frames / 75) % 60) as u8,
            frame: (total_frames % 75) as u8,
        }
    }
}

impl Display for MsfTime {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}:{:02}", self.minute, self.second, self.frame)
    }
}

#[derive(
    Clone, Debug, Decode, Deserialize, Encode, Eq, PartialEq, Serialize,
)]
pub struct RleSectorMap {
    pub runs: Vec<(u32, SectorType)>,
}

pub struct SectorAnalysis {
    pub sector_type: SectorType,
    pub exception_data: Option<Vec<u8>>,
}

pub struct SectorMap {
    pub sectors: Vec<SectorType>,
}

impl fmt::Debug for SectorMap {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SectorMap")
            .field("sectors", &self.sectors.len())
            .finish()
    }
}

pub struct SectorMapResult {
    pub sector_map: SectorMap,
    pub exception_index: Vec<(u32, u32)>,
    pub subheader_index: Vec<SubHeaderEntry>,
    pub lba_map: Vec<(u32, u32)>,
}

impl fmt::Debug for SectorMapResult {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SectorMapResult")
            .field("sector_map", &self.sector_map)
            .field("exception_index", &self.exception_index.len())
            .field("subheader_index", &self.subheader_index.len())
            .field("lba_map", &self.lba_map.len())
            .finish()
    }
}

#[derive(
    Clone, Copy, Debug, Decode, Deserialize, Encode, Eq, PartialEq, Serialize,
)]
pub enum SectorType {
    Audio,
    Mode1,
    Mode1Exception,
    Mode2Form1,
    Mode2Form1Exception,
    Mode2Form2,
    Mode2Form2Exception,
    PregapMode1,
    PregapMode1Exception,
    PregapMode2,
    PregapMode2Exception,
    PregapAudio,
    ZeroedAudio,
    ZeroedMode1Data,
    ZeroedMode2Data,
    None,
}

impl SectorType {
    /// The bytes of a sector of this type that the data stream (or, for
    /// audio, a FLAC block) stores.
    #[must_use]
    pub fn data_size(&self) -> u16 {
        match self {
            SectorType::Mode1
            | SectorType::Mode1Exception
            | SectorType::Mode2Form1
            | SectorType::Mode2Form1Exception
            | SectorType::PregapMode1
            | SectorType::PregapMode1Exception
            | SectorType::PregapMode2
            | SectorType::PregapMode2Exception => 2048,
            SectorType::Mode2Form2 | SectorType::Mode2Form2Exception => 2324,
            SectorType::Audio
            | SectorType::PregapAudio
            | SectorType::ZeroedAudio
            | SectorType::ZeroedMode1Data
            | SectorType::ZeroedMode2Data => 2352,
            SectorType::None => 0,
        }
    }

    /// The bytes of a sector of this type kept as exception data: those
    /// that don't match what would be computed for it. 0 for types that
    /// aren't exceptions.
    #[must_use]
    pub fn excep_size(&self) -> usize {
        match self {
            SectorType::Mode1Exception
            | SectorType::Mode2Form1Exception
            | SectorType::PregapMode1Exception
            | SectorType::PregapMode2Exception => 296,
            SectorType::Mode2Form2Exception => 20,
            SectorType::Audio
            | SectorType::Mode1
            | SectorType::Mode2Form1
            | SectorType::Mode2Form2
            | SectorType::PregapMode1
            | SectorType::PregapMode2
            | SectorType::PregapAudio
            | SectorType::ZeroedAudio
            | SectorType::ZeroedMode1Data
            | SectorType::ZeroedMode2Data
            | SectorType::None => 0,
        }
    }

    /// Where a sector of this type keeps the bytes the data stream stores
    /// for it, or `None` for audio, which is stored as FLAC blocks.
    pub(crate) fn user_data_range(self) -> Option<Range<usize>> {
        match self {
            SectorType::Mode1
            | SectorType::Mode1Exception
            | SectorType::PregapMode1
            | SectorType::PregapMode1Exception => Some(16..2064),
            SectorType::Mode2Form1
            | SectorType::Mode2Form1Exception
            | SectorType::PregapMode2
            | SectorType::PregapMode2Exception => Some(24..2072),
            SectorType::Mode2Form2 | SectorType::Mode2Form2Exception => {
                Some(24..2348)
            }
            SectorType::ZeroedMode1Data | SectorType::ZeroedMode2Data => {
                Some(0..2352)
            }
            SectorType::Audio
            | SectorType::PregapAudio
            | SectorType::ZeroedAudio
            | SectorType::None => None,
        }
    }

    /// Where a data sector of this type keeps the 8 bytes stored in the
    /// subheader table: the subheader for Mode 2, the reserved area
    /// otherwise.
    pub(crate) fn metadata_range(self) -> Range<usize> {
        match self {
            SectorType::Mode2Form1
            | SectorType::Mode2Form1Exception
            | SectorType::Mode2Form2
            | SectorType::Mode2Form2Exception
            | SectorType::PregapMode2
            | SectorType::PregapMode2Exception => 16..24,
            _ => 2068..2076,
        }
    }

    #[must_use]
    pub fn is_pregap(&self) -> bool {
        matches!(
            self,
            SectorType::PregapAudio
                | SectorType::PregapMode1
                | SectorType::PregapMode1Exception
                | SectorType::PregapMode2
                | SectorType::PregapMode2Exception
        )
    }
}

/// The length in bytes of each section of an SSMD archive's metadata and
/// stored data, in the order they're written, for
/// [`SSMDFormatData::build_format_data`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SSMDSectionLengths {
    pub disc_manifest: u64,
    pub data_dictionary: u64,
    pub chunk_index: u64,
    pub audio_index: u64,
    pub exception_index: u64,
    pub subheader_table: u64,
    pub exception_data: u64,
    pub audio_data: u64,
}

#[repr(C)]
#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    FromBytes,
    Immutable,
    IntoBytes,
    PartialEq,
    Pod,
    Zeroable,
)]
pub struct SSMDFormatData {
    pub enc_disc_manifest: FileRegion,
    pub data_dictionary: FileRegion,
    pub enc_chunk_index: FileRegion,
    pub enc_audio_index: FileRegion,
    pub enc_excep_index: FileRegion,
    pub subheader_table: FileRegion,
    pub exception_data: FileRegion,
    pub audio_data: FileRegion,
    pub data_offset: u64,
}

impl SSMDFormatData {
    pub const SIZE: u64 = mem::size_of::<SSMDFormatData>() as u64;

    /// The format data for sections of `lengths`, written one after
    /// another, starting straight after the format data itself at
    /// `format_data_offset`.
    #[must_use]
    pub fn build_format_data(
        format_data_offset: u64,
        lengths: &SSMDSectionLengths,
    ) -> Self {
        let man_offset = format_data_offset + Self::SIZE;
        let data_dict_offset = man_offset + lengths.disc_manifest;
        let enc_chunk_idx_offset = data_dict_offset + lengths.data_dictionary;
        let enc_audio_idx_offset = enc_chunk_idx_offset + lengths.chunk_index;
        let enc_except_idx_offset = enc_audio_idx_offset + lengths.audio_index;
        let subheader_tbl_offset =
            enc_except_idx_offset + lengths.exception_index;
        let exception_data_offset =
            subheader_tbl_offset + lengths.subheader_table;
        let audio_data_offset = exception_data_offset + lengths.exception_data;
        let data_offset = audio_data_offset + lengths.audio_data;

        SSMDFormatData {
            enc_disc_manifest: FileRegion {
                offset: man_offset,
                length: lengths.disc_manifest,
            },
            data_dictionary: FileRegion {
                offset: data_dict_offset,
                length: lengths.data_dictionary,
            },
            enc_chunk_index: FileRegion {
                offset: enc_chunk_idx_offset,
                length: lengths.chunk_index,
            },
            enc_audio_index: FileRegion {
                offset: enc_audio_idx_offset,
                length: lengths.audio_index,
            },
            enc_excep_index: FileRegion {
                offset: enc_except_idx_offset,
                length: lengths.exception_index,
            },
            subheader_table: FileRegion {
                offset: subheader_tbl_offset,
                length: lengths.subheader_table,
            },
            exception_data: FileRegion {
                offset: exception_data_offset,
                length: lengths.exception_data,
            },
            audio_data: FileRegion {
                offset: audio_data_offset,
                length: lengths.audio_data,
            },
            data_offset,
        }
    }

    /// Where the archive's metadata ends and the compressed audio begins.
    /// Every byte before this offset is part of the prefix that
    /// [`build_ssmd_prefix`] returns.
    ///
    /// This is `audio_data.offset`, not `data_offset`: the audio blocks sit
    /// between the metadata and the data chunks, so reading up to
    /// `data_offset` would load every audio block to get the metadata.
    ///
    /// [`build_ssmd_prefix`]: crate::build_ssmd_prefix
    #[must_use]
    pub fn metadata_prefix_end(&self) -> u64 {
        self.audio_data.offset
    }

    /// How much of the archive a reader loads to open it: the furthest end
    /// of the sections [`parse_ssmd_prefix`] reads (the header, the table
    /// of contents `header` records, the format data, the disc manifest,
    /// the dictionary, the chunk, audio and exception indexes, the
    /// subheader table and the exception data).
    ///
    /// The writer puts the audio straight after these, so this equals
    /// [`Self::metadata_prefix_end`] for an archive it wrote. Readers use
    /// this instead, so a damaged `audio_data.offset` can't make them load
    /// the whole archive. Every section must end by the start of the audio
    /// and of the data chunks (just the data chunks if `audio_data` has
    /// offset and length 0, meaning no audio), so one damaged section
    /// length or offset is refused here, before anything is read. A length
    /// and offset damaged to match still pass, and the read is then
    /// bounded only by the archive's size.
    ///
    /// # Errors
    ///
    /// `ParsingError::SectionOutOfBounds` (inside
    /// `SpriteShrinkCDError::SpriteShrink`) if a section's end doesn't fit
    /// in a `u64` or is past the start of the stored data.
    ///
    /// [`parse_ssmd_prefix`]: crate::parse_ssmd_prefix
    pub fn metadata_end(
        &self,
        header: &FileHeader,
    ) -> Result<u64, SpriteShrinkCDError> {
        Ok(FileRegion::metadata_end(
            &[
                FileRegion {
                    offset: 0,
                    length: FileHeader::HEADER_SIZE.into(),
                },
                FileRegion {
                    offset: header.enc_toc_offset.into(),
                    length: header.enc_toc_length.into(),
                },
                FileRegion {
                    offset: header.format_data_offset.into(),
                    length: Self::SIZE,
                },
                self.enc_disc_manifest,
                self.data_dictionary,
                self.enc_chunk_index,
                self.enc_audio_index,
                self.enc_excep_index,
                self.subheader_table,
                self.exception_data,
            ],
            self.data_start(),
        )?)
    }

    /// Where the stored data starts: the audio blob, or the data chunks
    /// if they come first. An `audio_data` with offset and length both 0
    /// means there is no audio, so only `data_offset` counts.
    fn data_start(&self) -> u64 {
        let no_audio =
            self.audio_data.offset == 0 && self.audio_data.length == 0;
        if no_audio {
            self.data_offset
        } else {
            self.audio_data.offset.min(self.data_offset)
        }
    }

    /// Returns the format data as it's stored in an archive, with every
    /// integer little-endian whatever the host's byte order.
    #[must_use]
    pub fn to_le_bytes(&self) -> [u8; size_of::<Self>()] {
        bytemuck::cast(SSMDFormatData {
            enc_disc_manifest: FileRegion::to_le(self.enc_disc_manifest),
            data_dictionary: FileRegion::to_le(self.data_dictionary),
            enc_chunk_index: FileRegion::to_le(self.enc_chunk_index),
            enc_audio_index: FileRegion::to_le(self.enc_audio_index),
            enc_excep_index: FileRegion::to_le(self.enc_excep_index),
            subheader_table: FileRegion::to_le(self.subheader_table),
            exception_data: FileRegion::to_le(self.exception_data),
            audio_data: FileRegion::to_le(self.audio_data),
            data_offset: self.data_offset.to_le(),
        })
    }

    /// Reads format data written by [`SSMDFormatData::to_le_bytes`]. The
    /// bytes are copied, so `bytes` needs no particular alignment.
    #[must_use]
    pub fn from_le_bytes(bytes: &[u8; size_of::<Self>()]) -> Self {
        let raw: SSMDFormatData = bytemuck::cast(*bytes);
        SSMDFormatData {
            enc_disc_manifest: FileRegion::from_le(raw.enc_disc_manifest),
            data_dictionary: FileRegion::from_le(raw.data_dictionary),
            enc_chunk_index: FileRegion::from_le(raw.enc_chunk_index),
            enc_audio_index: FileRegion::from_le(raw.enc_audio_index),
            enc_excep_index: FileRegion::from_le(raw.enc_excep_index),
            subheader_table: FileRegion::from_le(raw.subheader_table),
            exception_data: FileRegion::from_le(raw.exception_data),
            audio_data: FileRegion::from_le(raw.audio_data),
            data_offset: u64::from_le(raw.data_offset),
        }
    }
}

#[derive(Debug)]
pub struct SSMDIndices<H> {
    pub chunk_index: ChunkMap<H, ChunkLocation>,
    pub audio_block_index: ChunkMap<H, ChunkLocation>,
    pub exception_index: Vec<u64>,
}

/// The `collection_id` of a disc in no collection (no playlist). Groups
/// use 0 to 254, so an archive holds at most 255 of them.
pub const NO_COLLECTION: u8 = u8::MAX;

#[derive(
    Decode, Encode, Serialize, Deserialize, Debug, Clone, PartialEq, Eq,
)]
pub struct SSMDTocEntry {
    pub filename: String,
    pub collection_id: u8,
    pub uncompressed_size: u64,
}

#[derive(
    Clone, Debug, Decode, Deserialize, Encode, Eq, PartialEq, Serialize,
)]
pub struct SubHeaderEntry {
    pub start_lba: u32,
    pub count: u32,
    pub data_id: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub number: u8,
    #[expect(
        clippy::struct_field_names,
        reason = "mirrors `DiscTrack::track_type`, which it converts to and from"
    )]
    pub track_type: TrackType,
    pub indices: Vec<TrackIndex>,
    /// PREGAP length in sectors; 0 when the sheet gives none.
    pub pregap: u32,
    /// POSTGAP length in sectors; 0 when the sheet gives none.
    pub postgap: u32,
    pub area: DiscArea,
    pub session: TrackSession,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackIndex {
    pub number: u8,
    pub position: MsfTime,
}

#[derive(
    Clone, Copy, Debug, Decode, Deserialize, Encode, Eq, PartialEq, Serialize,
)]
pub enum TrackType {
    Audio,
    Mode1_2352,
    Mode2_2352,
}

impl Display for TrackType {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            TrackType::Audio => write!(f, "AUDIO"),
            TrackType::Mode1_2352 => write!(f, "MODE1/2352"),
            TrackType::Mode2_2352 => write!(f, "MODE2/2352"),
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// Offset and length 0 mean no audio, so only `data_offset` bounds the
    /// metadata. An empty audio region anywhere else still bounds it.
    #[test]
    fn an_audio_region_of_all_zeros_means_no_audio() {
        let header = FileHeader {
            enc_toc_offset: 36,
            enc_toc_length: 10,
            format_data_offset: 46,
            ..FileHeader::zeroed()
        };
        let metadata_end = 46 + SSMDFormatData::SIZE;
        let mut format_data = SSMDFormatData {
            data_offset: metadata_end,
            ..SSMDFormatData::zeroed()
        };
        assert_eq!(format_data.metadata_end(&header).unwrap(), metadata_end);

        format_data.audio_data.offset = metadata_end - 1;
        format_data.metadata_end(&header).unwrap_err();
    }

    proptest! {
        #[test]
        fn msf_time_round_trips_through_frames(frames in 0u32..100 * 60 * 75) {
            prop_assert_eq!(
                MsfTime::from_total_frames(frames).to_total_frames(),
                frames
            );
        }
    }

    #[test]
    fn msf_time_splits_frames_into_minutes_seconds_and_frames() {
        assert_eq!(
            MsfTime::from_total_frames(150),
            MsfTime { minute: 0, second: 2, frame: 0 }
        );
        assert_eq!(
            MsfTime::from_total_frames(99 * 4500 + 59 * 75 + 74),
            MsfTime { minute: 99, second: 59, frame: 74 }
        );
    }

    #[test]
    fn msf_time_prints_two_digits_per_field() {
        assert_eq!(MsfTime::from_total_frames(0).to_string(), "00:00:00");
        assert_eq!(
            MsfTime::from_total_frames(4500 + 75 + 1).to_string(),
            "01:01:01"
        );
        assert_eq!(
            MsfTime { minute: 99, second: 59, frame: 74 }.to_string(),
            "99:59:74"
        );
    }

    #[test]
    fn registering_the_same_exception_twice_returns_the_same_id() {
        let registry = ExceptionRegistry::default();
        let a = registry.get_or_register(vec![1; 20]);
        let b = registry.get_or_register(vec![2; 296]);
        assert_eq!(registry.get_or_register(vec![1; 20]), a);
        assert_eq!(registry.get_or_register(vec![2; 296]), b);
        assert_ne!(a, b);
    }

    #[test]
    fn exceptions_get_the_same_table_whatever_order_they_were_registered() {
        let entries = [vec![3; 296], vec![1; 20], vec![2; 296]];
        let build = |order: [usize; 3]| {
            let registry = ExceptionRegistry::default();
            for i in order {
                registry.get_or_register(entries[i].clone());
            }
            // A disc that met the entries in their listed order.
            let mut disc: Vec<(u32, u32)> = (0u32..)
                .zip(&entries)
                .map(|(lba, data)| {
                    (lba, registry.get_or_register(data.clone()))
                })
                .collect();
            let table = registry.sorted_table().unwrap();
            table.renumber(&mut disc).unwrap();
            (table.blob, table.index, disc)
        };

        let (blob, index, disc) = build([0, 1, 2]);
        assert_eq!(
            (blob.clone(), index.clone(), disc.clone()),
            build([2, 0, 1])
        );
        assert_eq!(index, [0, 20, 316]);
        for ((_, id), data) in disc.iter().zip(&entries) {
            let start = usize::try_from(index[*id as usize]).unwrap();
            assert_eq!(&blob[start..start + data.len()], data.as_slice());
        }
    }

    #[test]
    fn subheaders_get_the_same_table_whatever_order_they_were_registered() {
        let mode2 = [0, 0, 8, 0, 0, 0, 8, 0];
        let form2 = [1, 0, 0x20, 0, 1, 0, 0x20, 0];
        let zeros = [0; 8];
        let build = |order: [[u8; 8]; 3]| {
            let registry = SubheaderRegistry::default();
            for data in order {
                registry.get_or_register(data);
            }
            let entry = |start_lba, data| SubHeaderEntry {
                start_lba,
                count: 1,
                data_id: registry.get_or_register(data),
            };
            let mut disc =
                vec![entry(0, form2), entry(1, mode2), entry(2, form2)];
            let table = registry.sorted_table().unwrap();
            table.renumber(&mut disc).unwrap();
            (table.entries, disc)
        };

        let (entries, disc) = build([form2, mode2, zeros]);
        assert_eq!(
            (entries.clone(), disc.clone()),
            build([zeros, mode2, form2])
        );
        assert_eq!(entries, [zeros, mode2, form2]);
        let ids: Vec<u16> = disc.iter().map(|entry| entry.data_id).collect();
        assert_eq!(ids, [2, 1, 2]);
    }

    #[test]
    fn renumbering_an_id_the_registry_never_gave_fails() {
        let registry = SubheaderRegistry::default();
        registry.get_or_register([0; 8]);
        let mut disc = [SubHeaderEntry { start_lba: 0, count: 1, data_id: 1 }];
        let err =
            registry.sorted_table().unwrap().renumber(&mut disc).unwrap_err();
        assert!(matches!(
            err,
            SpriteShrinkCDError::Mapper(MapperError::UnregisteredSubheader(1))
        ));
    }

    #[test]
    fn more_subheaders_than_a_u16_can_number_are_refused() {
        let registry = SubheaderRegistry::default();
        for n in 0..=u32::from(u16::MAX) + 1 {
            let [a, b, c, d] = n.to_le_bytes();
            registry.get_or_register([a, b, c, d, 0, 0, 0, 0]);
        }
        assert!(matches!(
            registry.sorted_table().unwrap_err(),
            SpriteShrinkCDError::Mapper(MapperError::TooManySubheaders)
        ));
    }
}
