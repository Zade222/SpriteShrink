use std::{
    fmt::Display,
    hash::Hasher,
    io::{BufWriter, Write},
    num::NonZeroUsize,
    ops::Range,
    thread::{JoinHandle, ScopedJoinHandle, scope},
    vec,
};

use flume::{Receiver, bounded};
use sprite_shrink::{ChunkDecompressor, ChunkLocation, Hashable, SpriteShrinkError};
use thiserror::Error;
use xxhash_rust::xxh3::Xxh3;

use crate::{
    analyze::SYNC_PATTERN,
    disc_reader::SECTOR_LEN,
    ecc::{EdcSpan, calc_ecc_bitwise, calc_ecc_simd_inplace, calculate_edc},
    flac::{audio_block_len, decompress_flac_block},
    lib_error_handling::SpriteShrinkCDError,
    lib_structs::{
        DecodedSectorInfo, DiscManifest, MsfTime, RleSectorMap, SSMDIndices,
        SectorType, SubHeaderEntry,
    },
    manifest_check::{ManifestError, check_manifest},
    util::{
        AUDIO_STREAM, DATA_STREAM, OrderedPool, OrderedStream, StoredItem,
        UtilError, read_run, spawn_data_fetcher, spawn_ordered_decoders,
        spawn_ordered_pool,
    },
};

#[derive(Error, Debug)]
pub enum ReconstructionError {
    #[error(
        "Verification failed.\n
        Original Hash: {orig_hash}\n
        Calculated Hash: {calc_hash}"
    )]
    HashMismatchError { orig_hash: String, calc_hash: String },

    #[error("An internal logic error occurred: {0}")]
    InternalError(String),

    #[error("A thread panic occurred: {0}")]
    ThreadPanic(String),

    #[error("Unsupported sector type for reconstruction: {0:?}")]
    UnsupportedType(SectorType),

    #[error(
        "Data length mismatch. \n
        Type {sector_type}, Expected {expected}, got {actual}"
    )]
    DataLengthMismatch { sector_type: String, expected: usize, actual: usize },

    #[error("Missing subheader data for Mode 2 sector number {0}")]
    MissingSubheader(usize),

    #[error("Data for sector {0} is missing. The archive may be damaged.")]
    MissingSectorData(u32),

    #[error(
        "Reading {count} sectors from sector {first} runs past the end \
        of the disc, which has {total_sectors} sectors"
    )]
    SectorOutOfRange { first: u32, count: usize, total_sectors: usize },

    #[error("The disc manifest's {0} is out of order")]
    UnorderedIndex(&'static str),

    #[error("The disc manifest is damaged: {0}")]
    Manifest(#[from] ManifestError),

    #[error("Missing exception data for Exception sector type")]
    MissingExceptionData,

    #[error(
        "The exception index lists sector {sector}, but the disc has \
        {total_sectors} sectors"
    )]
    ExceptionSectorOutOfRange { sector: u32, total_sectors: usize },

    #[error("Exception id {0} isn't in the exception index")]
    UnknownException(u32),

    #[error(
        "Exception data at offset {offset} ({size} bytes) runs past the \
        end of the {blob_len}-byte exception blob"
    )]
    ExceptionDataOutOfRange { offset: u64, size: usize, blob_len: usize },

    #[error("Subheader id {0} isn't in the subheader table")]
    UnknownSubheader(u16),

    #[error(
        "Audio block failed its integrity check (expected hash \
        {expected}, got {actual}). The archive may be damaged."
    )]
    AudioBlockHashMismatch { expected: String, actual: String },

    #[error("Reconstruction failure.")]
    ReconstructionFailure,
}

pub fn build_decoded_map(rle_map: &RleSectorMap) -> Vec<DecodedSectorInfo> {
    let total_sectors: usize =
        rle_map.runs.iter().map(|(count, _)| *count as usize).sum();

    let mut map = Vec::with_capacity(total_sectors);
    let mut current_stream_offset = 0u64;

    for (run_count, run_type) in &rle_map.runs {
        // Audio sectors are stored as FLAC blocks, not in the data stream
        // (`UserDataStream` skips them), so they don't move the offset.
        let stream_bytes = match run_type {
            SectorType::Audio
            | SectorType::PregapAudio
            | SectorType::ZeroedAudio => 0,
            _ => u64::from(run_type.data_size()),
        };
        for _ in 0..*run_count {
            map.push(DecodedSectorInfo {
                sector_type: *run_type,
                stream_offset: current_stream_offset,
            });

            current_stream_offset += stream_bytes;
        }
    }
    map
}

/// Expands the disc's exception index into one entry per sector.
///
/// # Errors
/// `ReconstructionError::ExceptionSectorOutOfRange` when an entry names a
/// sector at or past `total_sectors`. The index is read from the archive, so
/// this means the archive is corrupt.
pub fn expand_exception_index(
    excep_idx: &[(u32, u32)],
    total_sectors: usize,
) -> Result<Vec<Option<u32>>, SpriteShrinkCDError> {
    let mut lookup = vec![None; total_sectors];

    for &(sector, excep_id) in excep_idx {
        let slot = lookup.get_mut(sector as usize).ok_or(
            ReconstructionError::ExceptionSectorOutOfRange {
                sector,
                total_sectors,
            },
        )?;
        *slot = Some(excep_id);
    }

    Ok(lookup)
}

/// Returns the `size` bytes of exception data stored for `excep_id`. The id
/// and the offset it leads to are both read from the archive, so each is
/// checked before use.
pub(crate) fn exception_data_for<'a>(
    exception_index: &[u64],
    exception_blob: &'a [u8],
    excep_id: u32,
    size: usize,
) -> Result<&'a [u8], ReconstructionError> {
    let &offset = exception_index
        .get(excep_id as usize)
        .ok_or(ReconstructionError::UnknownException(excep_id))?;

    usize::try_from(offset)
        .ok()
        .and_then(|start| exception_blob.get(start..start.checked_add(size)?))
        .ok_or(ReconstructionError::ExceptionDataOutOfRange {
            offset,
            size,
            blob_len: exception_blob.len(),
        })
}

/// Returns the subheader (or Mode 1 reserved bytes) stored as `data_id`.
pub(crate) fn subheader_for(
    subheader_table: &[[u8; 8]],
    data_id: u16,
) -> Result<&[u8; 8], ReconstructionError> {
    subheader_table
        .get(usize::from(data_id))
        .ok_or(ReconstructionError::UnknownSubheader(data_id))
}

/// A disc's sector types, and its subheader and exception IDs, one entry
/// per sector, with the archive's tables the IDs point into.
struct SectorTables<'a> {
    types: Vec<SectorType>,
    subheader_ids: Vec<Option<u16>>,
    exception_ids: Vec<Option<u32>>,
    exception_index: &'a [u64],
    exception_blob: &'a [u8],
    subheader_table: &'a [[u8; 8]],
}

impl<'a> SectorTables<'a> {
    /// Expands `manifest`'s sector map, subheader index and exception
    /// index.
    ///
    /// # Errors
    ///
    /// `ReconstructionError::ExceptionSectorOutOfRange` for an exception
    /// entry past the disc's last sector.
    fn new<H>(
        manifest: &DiscManifest<H>,
        exception_index: &'a [u64],
        exception_blob: &'a [u8],
        subheader_table: &'a [[u8; 8]],
    ) -> Result<Self, SpriteShrinkCDError> {
        let types = expand_sector_map(&manifest.rle_sector_map);
        let subheader_ids =
            expand_subheader_map(&manifest.subheader_index, types.len());
        let exception_ids = expand_exception_index(
            &manifest.disc_exception_index,
            types.len(),
        )?;
        Ok(Self {
            types,
            subheader_ids,
            exception_ids,
            exception_index,
            exception_blob,
            subheader_table,
        })
    }

    /// The subheader (or Mode 1 reserved bytes) of data sector `i`, of type
    /// `sector_type`, and its exception data if it has any.
    ///
    /// # Errors
    ///
    /// For a sector with no subheader, or an ID or exception offset that
    /// points outside the archive's tables.
    fn data_sector(
        &self,
        i: usize,
        sector_type: SectorType,
    ) -> Result<(&'a [u8; 8], Option<&'a [u8]>), ReconstructionError> {
        // `transpose` turns the `Option<Result>` from the lookup into a
        // `Result<Option>`, so `?` can return the error.
        let exception = self
            .exception_ids
            .get(i)
            .copied()
            .flatten()
            .map(|excep_id| {
                exception_data_for(
                    self.exception_index,
                    self.exception_blob,
                    excep_id,
                    sector_type.excep_size(),
                )
            })
            .transpose()?;

        let data_id = self
            .subheader_ids
            .get(i)
            .copied()
            .flatten()
            .ok_or(ReconstructionError::MissingSubheader(i))?;
        Ok((subheader_for(self.subheader_table, data_id)?, exception))
    }
}

/// Walks a disc's LBA map in sector order and gives each sector the frame
/// number its header holds.
///
/// Each map entry is `(sector, offset)`: from that point on, a sector's
/// frame number is its index plus `offset`. The map is empty when the
/// mapper saw no data sector header, as on an audio-only disc; the offset is
/// then 0.
pub(crate) struct MsfOffsets<'a> {
    lba_map: &'a [(u32, u32)],
    index: usize,
    offset: u32,
}

impl<'a> MsfOffsets<'a> {
    pub(crate) fn new(lba_map: &'a [(u32, u32)]) -> Self {
        let offset = lba_map.first().map_or(0, |&(_, offset)| offset);
        Self { lba_map, index: 0, offset }
    }

    /// The frame number of `sector_idx`. Calls must come in increasing
    /// sector order. A corrupt offset saturates instead of overflowing; the
    /// wrong header it gives fails the integrity check.
    pub(crate) fn sector_num(&mut self, sector_idx: u32) -> u32 {
        // Entries start at a sector index, not at a frame number.
        while let Some(&(start, offset)) = self.lba_map.get(self.index + 1)
            && sector_idx >= start
        {
            self.index += 1;
            self.offset = offset;
        }
        sector_idx.saturating_add(self.offset)
    }
}

#[must_use]
pub fn expand_sector_map(rle_map: &RleSectorMap) -> Vec<SectorType> {
    let mut sectors = Vec::new();
    for (count, s_type) in &rle_map.runs {
        sectors.extend(std::iter::repeat_n(*s_type, *count as usize));
    }
    sectors
}

#[must_use]
pub fn expand_subheader_map(
    index: &[SubHeaderEntry],
    total_sectors: usize,
) -> Vec<Option<u16>> {
    let mut metadata_map = vec![None; total_sectors];

    // Entries come from the archive. Clamping the range to the disc skips
    // sectors past the end without overflowing on a corrupt `start_lba`.
    for entry in index {
        let start = entry.start_lba as usize;
        let end = start.saturating_add(entry.count as usize).min(total_sectors);
        if let Some(slots) = metadata_map.get_mut(start..end) {
            slots.fill(Some(entry.data_id));
        }
    }

    metadata_map
}

/// Sectors between two calls of a `progress` callback.
const PROGRESS_SECTORS: usize = 256;

/// Rebuilds every sector of the disc `manifest` describes and checks the
/// XXH3-64 of the result against the manifest's `integrity_hash`, without
/// writing anything. [`write_disc`] checks the same hash, so a disc that
/// verifies here extracts, unless the archive is damaged afterwards.
///
/// `get_data_chunks` and `get_audio_blocks` return the uncompressed data
/// chunks and audio blocks for a list of hashes, in order. They run on
/// their own threads, ahead of the sectors being rebuilt, and neither runs
/// after this function returns, even with an error.
///
/// `progress` is called with the bytes rebuilt since its last call, every
/// 256 sectors and once for the sectors left at the end. Its calls add up
/// to the disc's size if the disc is rebuilt in full.
///
/// # Errors
///
/// Returns an error if the manifest fails its checks
/// (`ReconstructionError::Manifest`), either fetch callback fails, the
/// chunks or blocks hold less data than the sectors need, a sector can't be
/// rebuilt, or the rebuilt disc doesn't match the manifest's
/// `integrity_hash` (`ReconstructionError::HashMismatchError`).
pub fn verify_disc_integrity<A, D, E, H, P>(
    manifest: &DiscManifest<H>,
    exception_index: &[u64],
    exception_blob: &[u8],
    subheader_data: &[[u8; 8]],
    get_data_chunks: D,
    get_audio_blocks: A,
    mut progress: P,
) -> Result<(), SpriteShrinkCDError>
where
    A: Fn(&[H]) -> Result<Vec<Vec<u8>>, E> + Send + Sync + 'static,
    D: Fn(&[H]) -> Result<Vec<Vec<u8>>, E> + Send + Sync + 'static,
    E: std::error::Error + Send + Sync + 'static,
    H: Hashable,
    P: FnMut(u64),
{
    check_manifest(manifest).map_err(ReconstructionError::from)?;

    let tables = SectorTables::new(
        manifest,
        exception_index,
        exception_blob,
        subheader_data,
    )?;
    let total_sectors = tables.types.len();
    let mut msf_offsets = MsfOffsets::new(&manifest.lba_map);

    let chunks = manifest
        .data_stream_layout
        .iter()
        .map(|data| (data.hash, data.uncomp_len as usize))
        .collect();
    let audio_blocks = manifest
        .audio_block_map
        .iter()
        .map(|block| (block.content_hash, audio_block_len(block.sector_count)))
        .collect();
    let mut data = FetchedStream::spawn(chunks, get_data_chunks, "Data");
    let mut audio =
        FetchedStream::spawn(audio_blocks, get_audio_blocks, "Audio");

    let mut hasher = Xxh3::new();

    /*`check_manifest` caps a disc at MAX_DISC_SECTORS, so a u32 counter
    can't overflow.*/
    for ((i, sector_type), sector_idx) in
        tables.types.iter().enumerate().zip(0_u32..)
    {
        let missing_data =
            || ReconstructionError::MissingSectorData(sector_idx);
        match sector_type {
            SectorType::Audio
            | SectorType::PregapAudio
            | SectorType::ZeroedAudio => {
                hasher.update(audio.take(2352)?.ok_or_else(missing_data)?);
            }
            _ => {
                let needed = sector_type.data_size() as usize;
                let user_data = data.take(needed)?.ok_or_else(missing_data)?;
                let (metadata, exception) =
                    tables.data_sector(i, *sector_type)?;
                hasher.update(&rebuild_sector_simd(
                    user_data,
                    metadata,
                    *sector_type,
                    msf_offsets.sector_num(sector_idx),
                    exception,
                )?);
            }
        }

        if (i + 1).is_multiple_of(PROGRESS_SECTORS) {
            progress((PROGRESS_SECTORS * 2352) as u64);
        }
    }

    let left = total_sectors % PROGRESS_SECTORS;
    if left > 0 {
        progress((left * 2352) as u64);
    }

    //Both closed before either is joined, so both threads stop at once.
    data.close();
    audio.close();
    data.finish()?;
    audio.finish()?;

    check_integrity_hash(manifest.integrity_hash, hasher.finish())
}

/// Checks a rebuilt disc's XXH3-64, `calculated`, against the one its
/// manifest stores.
///
/// # Errors
///
/// `ReconstructionError::HashMismatchError`, with both hashes in hex, if
/// they differ.
fn check_integrity_hash(
    stored: u64,
    calculated: u64,
) -> Result<(), SpriteShrinkCDError> {
    if calculated == stored {
        Ok(())
    } else {
        Err(ReconstructionError::HashMismatchError {
            orig_hash: format!("{stored:02x}"),
            calc_hash: format!("{calculated:02x}"),
        }
        .into())
    }
}

/// The chunks or blocks a fetch thread of `verify_disc_integrity` gets,
/// read as one stream.
///
/// It lends bytes straight from the chunk it's reading; only a take that
/// spans chunks is copied, into `spanning`.
///
/// Dropping it stops the thread and joins it, so the fetch callback never
/// runs after `verify_disc_integrity` returns. C hosts rely on that: they
/// may free what their read callback uses.
struct FetchedStream {
    /// Gives the chunks in batches, in order, or the fetch callback's error.
    /// Closes when the thread ends. `None` once closed from this side.
    batches: Option<Receiver<Result<Vec<Vec<u8>>, SpriteShrinkCDError>>>,
    /// `None` once joined.
    thread: Option<JoinHandle<()>>,
    /// What the stream holds, for error messages.
    name: &'static str,
    /// The chunks of the last batch that haven't been read.
    batch: vec::IntoIter<Vec<u8>>,
    /// The chunk being read; its bytes before `start` have been taken.
    chunk: Vec<u8>,
    /// Never past the end of `chunk`.
    start: usize,
    /// Holds the bytes of a take that spans chunks.
    spanning: Vec<u8>,
}

impl FetchedStream {
    /// Starts a thread that calls `get_data` for the hashes in `items`, in
    /// order. Each is given with its recorded length.
    fn spawn<H, D, E>(
        items: Vec<(H, usize)>,
        get_data: D,
        name: &'static str,
    ) -> Self
    where
        D: Fn(&[H]) -> Result<Vec<Vec<u8>>, E> + Send + Sync + 'static,
        E: std::error::Error + Send + Sync + 'static,
        H: Hashable,
    {
        let (batch_tx, batches) = bounded(4);
        Self {
            batches: Some(batches),
            thread: Some(spawn_data_fetcher(items, get_data, batch_tx)),
            name,
            batch: Vec::new().into_iter(),
            chunk: Vec::new(),
            start: 0,
            spanning: Vec::new(),
        }
    }

    /// Takes the next `amount` bytes, receiving batches as needed, and
    /// lends them until the next call. Returns `None` if the stream ends
    /// before that many.
    ///
    /// # Errors
    ///
    /// The fetch callback's error, or `ReconstructionError::ThreadPanic` if
    /// it panicked.
    fn take(
        &mut self,
        amount: usize,
    ) -> Result<Option<&[u8]>, SpriteShrinkCDError> {
        /*The last take ended with the chunk, so this one starts at the next.
        At the stream's end it's left empty, and the loop below returns
        `None`.*/
        if self.start == self.chunk.len() {
            self.chunk = self.next_chunk()?.unwrap_or_default();
            self.start = 0;
        }

        let start = self.start;
        if self.chunk.len() - start >= amount {
            self.start = start + amount;
            return Ok(self.chunk.get(start..self.start));
        }

        self.spanning.clear();
        loop {
            let wanted = amount - self.spanning.len();
            let end = self.chunk.len().min(self.start.saturating_add(wanted));
            self.spanning.extend_from_slice(
                self.chunk.get(self.start..end).unwrap_or_default(),
            );
            self.start = end;
            if self.spanning.len() == amount {
                return Ok(Some(&self.spanning));
            }
            let Some(chunk) = self.next_chunk()? else {
                return Ok(None);
            };
            self.chunk = chunk;
            self.start = 0;
        }
    }

    /// The next chunk, or `None` if the thread has sent them all.
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, SpriteShrinkCDError> {
        loop {
            if let Some(chunk) = self.batch.next() {
                return Ok(Some(chunk));
            }
            let Some(batch) =
                self.batches.as_ref().and_then(|batches| batches.recv().ok())
            else {
                //The channel is closed, so the thread has ended or panicked.
                join_fetcher(self.thread.take(), self.name)?;
                return Ok(None);
            };
            self.batch = batch?.into_iter();
        }
    }

    /// Closes the channel, which stops the thread once the fetch it's on
    /// returns.
    fn close(&mut self) {
        drop(self.batches.take());
    }

    /// Stops the thread and joins it.
    ///
    /// # Errors
    ///
    /// `ReconstructionError::ThreadPanic` if the fetch callback panicked.
    fn finish(mut self) -> Result<(), ReconstructionError> {
        /*A manifest can list more than the sectors use. The thread would
        wait forever to send the rest if the channel stayed open.*/
        self.close();
        join_fetcher(self.thread.take(), self.name)
    }
}

impl Drop for FetchedStream {
    /// Does nothing after `finish`.
    fn drop(&mut self) {
        self.close();
        if let Err(err) = join_fetcher(self.thread.take(), self.name) {
            //Verification is already failing, with an error of its own.
            tracing::debug!("While stopping a failed verification: {err}");
        }
    }
}

/// Joins the fetch thread of the stream called `name`, if it hasn't been.
fn join_fetcher(
    thread: Option<JoinHandle<()>>,
    name: &str,
) -> Result<(), ReconstructionError> {
    thread.map_or(Ok(()), JoinHandle::join).map_err(|_panic| {
        ReconstructionError::ThreadPanic(format!(
            "{name} fetching thread panicked."
        ))
    })
}

/// `data` as the array a sector of `sector_type` needs, or the error for
/// data of the wrong length.
fn sized<const N: usize>(
    data: &[u8],
    sector_type: SectorType,
) -> Result<&[u8; N], ReconstructionError> {
    data.as_array().ok_or_else(|| ReconstructionError::DataLengthMismatch {
        sector_type: format!("{sector_type:?}"),
        expected: N,
        actual: data.len(),
    })
}

/// `exception_data`, which a sector of `sector_type` must have, as an array
/// of the length it needs.
fn sized_exception<const N: usize>(
    exception_data: Option<&[u8]>,
    sector_type: SectorType,
) -> Result<&[u8; N], ReconstructionError> {
    sized(
        exception_data.ok_or(ReconstructionError::MissingExceptionData)?,
        sector_type,
    )
}

/// Writes the header for `sector_num`, its MSF time in BCD and `mode`,
/// into bytes 12 to 16.
fn write_header(sector_buf: &mut [u8; SECTOR_LEN], sector_num: u32, mode: u8) {
    let msf_time = MsfTime::from_total_frames(sector_num);
    sector_buf[12] = to_bcd(msf_time.minute);
    sector_buf[13] = to_bcd(msf_time.second);
    sector_buf[14] = to_bcd(msf_time.frame);
    sector_buf[15] = mode;
}

fn rebuild_mode1_sec(
    sector_buf: &mut [u8; SECTOR_LEN],
    user_data: &[u8; 2048],
    metadata_bytes: [u8; 8],
    sector_num: u32,
) {
    sector_buf[0..12].copy_from_slice(&SYNC_PATTERN);
    write_header(sector_buf, sector_num, 0x01);
    sector_buf[16..2064].copy_from_slice(user_data);
    let edc_bytes = calculate_edc(sector_buf, EdcSpan::Mode1);
    sector_buf[2064..2068].copy_from_slice(&edc_bytes);
    sector_buf[2068..2076].copy_from_slice(&metadata_bytes);
}

fn rebuild_mode1_sec_excep(
    sector_buf: &mut [u8; SECTOR_LEN],
    user_data: &[u8; 2048],
    metadata_bytes: [u8; 8],
    exception_data: &[u8; 296],
) {
    //Copy the Sync and header bytes
    sector_buf[0..16].copy_from_slice(&exception_data[..16]);
    sector_buf[16..2064].copy_from_slice(user_data);
    //Copy the EDC bytes
    sector_buf[2064..2068].copy_from_slice(&exception_data[16..20]);
    //Copy the unused header bytes
    sector_buf[2068..2076].copy_from_slice(&metadata_bytes);
    //Copy the the ECC bytes
    sector_buf[2076..].copy_from_slice(&exception_data[20..]);
}

/// Form 1 data and EDC, with the header left zeroed: the ECC is computed
/// that way, and the caller writes the header after it.
fn rebuild_mode2form1_sec(
    sector_buf: &mut [u8; SECTOR_LEN],
    user_data: &[u8; 2048],
    metadata_bytes: [u8; 8],
) {
    sector_buf[0..12].copy_from_slice(&SYNC_PATTERN);
    sector_buf[16..24].copy_from_slice(&metadata_bytes);
    sector_buf[24..2072].copy_from_slice(user_data);
    let edc_bytes = calculate_edc(sector_buf, EdcSpan::Mode2Form1);
    sector_buf[2072..2076].copy_from_slice(&edc_bytes);
}

fn rebuild_mode2form1_sec_excep(
    sector_buf: &mut [u8; SECTOR_LEN],
    user_data: &[u8; 2048],
    metadata_bytes: [u8; 8],
    exception_data: &[u8; 296],
) {
    //Sync and header bytes
    sector_buf[0..16].copy_from_slice(&exception_data[..16]);
    //Subheader bytes
    sector_buf[16..24].copy_from_slice(&metadata_bytes);
    sector_buf[24..2072].copy_from_slice(user_data);
    //EDC and ECC bytes
    sector_buf[2072..].copy_from_slice(&exception_data[16..]);
}

fn rebuild_mode2form2_sec(
    sector_buf: &mut [u8; SECTOR_LEN],
    user_data: &[u8; 2324],
    metadata_bytes: [u8; 8],
    sector_num: u32,
) {
    sector_buf[0..12].copy_from_slice(&SYNC_PATTERN);
    write_header(sector_buf, sector_num, 0x02);
    //Subheader bytes
    sector_buf[16..24].copy_from_slice(&metadata_bytes);
    sector_buf[24..2348].copy_from_slice(user_data);
    let edc_bytes = calculate_edc(sector_buf, EdcSpan::Mode2Form2);
    sector_buf[2348..].copy_from_slice(&edc_bytes);
}

fn rebuild_mode2form2_sec_excep(
    sector_buf: &mut [u8; SECTOR_LEN],
    user_data: &[u8; 2324],
    metadata_bytes: [u8; 8],
    exception_data: &[u8; 20],
) {
    //Sync and header bytes
    sector_buf[0..16].copy_from_slice(&exception_data[..16]);
    //Subheader bytes
    sector_buf[16..24].copy_from_slice(&metadata_bytes);
    sector_buf[24..2348].copy_from_slice(user_data);
    //EDC bytes
    sector_buf[2348..].copy_from_slice(&exception_data[16..]);
}

/// Rebuilds a sector, computing P and Q parity with `calc_ecc`.
/// `calc_ecc` is a type parameter, not a function pointer, so each public
/// caller gets its own copy with a direct, inlinable call instead of an
/// indirect one.
fn rebuild_sector_with(
    user_data: &[u8],
    metadata_bytes: [u8; 8],
    sector_type: SectorType,
    sector_num: u32,
    exception_data: Option<&[u8]>,
    calc_ecc: impl Fn(&mut [u8; SECTOR_LEN]),
) -> Result<[u8; SECTOR_LEN], ReconstructionError> {
    let mut sector_buf = [0u8; SECTOR_LEN];

    match sector_type {
        SectorType::Mode1 | SectorType::PregapMode1 => {
            rebuild_mode1_sec(
                &mut sector_buf,
                sized(user_data, sector_type)?,
                metadata_bytes,
                sector_num,
            );
            calc_ecc(&mut sector_buf);
        }
        SectorType::Mode1Exception | SectorType::PregapMode1Exception => {
            rebuild_mode1_sec_excep(
                &mut sector_buf,
                sized(user_data, sector_type)?,
                metadata_bytes,
                sized_exception(exception_data, sector_type)?,
            );
        }
        SectorType::Mode2Form1 | SectorType::PregapMode2 => {
            rebuild_mode2form1_sec(
                &mut sector_buf,
                sized(user_data, sector_type)?,
                metadata_bytes,
            );
            calc_ecc(&mut sector_buf);
            write_header(&mut sector_buf, sector_num, 0x02);
        }
        SectorType::Mode2Form1Exception | SectorType::PregapMode2Exception => {
            rebuild_mode2form1_sec_excep(
                &mut sector_buf,
                sized(user_data, sector_type)?,
                metadata_bytes,
                sized_exception(exception_data, sector_type)?,
            );
        }
        SectorType::Mode2Form2 => {
            rebuild_mode2form2_sec(
                &mut sector_buf,
                sized(user_data, sector_type)?,
                metadata_bytes,
                sector_num,
            );
            //No P/Q bytes for Form2
        }
        SectorType::Mode2Form2Exception => {
            rebuild_mode2form2_sec_excep(
                &mut sector_buf,
                sized(user_data, sector_type)?,
                metadata_bytes,
                sized_exception(exception_data, sector_type)?,
            );
        }
        SectorType::ZeroedMode1Data | SectorType::ZeroedMode2Data => {
            sector_buf = *sized(user_data, sector_type)?;
        }
        _ => return Err(ReconstructionError::UnsupportedType(sector_type)),
    }

    Ok(sector_buf)
}

/// Rebuilds a 2352-byte sector of `sector_type` from its user data, its
/// subheader or reserved bytes (`metadata_bytes`), its frame number
/// `sector_num` for the header, and, for an exception type, the bytes stored
/// for it. P and Q parity are computed one byte at a time.
///
/// # Errors
///
/// `ReconstructionError::DataLengthMismatch` if `user_data` or
/// `exception_data` isn't the length the type needs,
/// `ReconstructionError::MissingExceptionData` if an exception type has
/// none, and `ReconstructionError::UnsupportedType` for audio and other
/// types that aren't rebuilt.
pub fn rebuild_sector_bitwise(
    user_data: &[u8],
    metadata_bytes: &[u8; 8], //reserved or subheader bytes
    sector_type: SectorType,
    sector_num: u32,
    exception_data: Option<&[u8]>,
) -> Result<[u8; SECTOR_LEN], SpriteShrinkCDError> {
    rebuild_sector_with(
        user_data,
        *metadata_bytes,
        sector_type,
        sector_num,
        exception_data,
        calc_ecc_bitwise,
    )
    .map_err(SpriteShrinkCDError::from)
}

/// Rebuilds a 2352-byte sector of `sector_type` from its user data, its
/// subheader or reserved bytes (`metadata_bytes`), its frame number
/// `sector_num` for the header, and, for an exception type, the bytes stored
/// for it. P and Q parity are computed with the best SIMD level the CPU has.
///
/// # Errors
///
/// `ReconstructionError::DataLengthMismatch` if `user_data` or
/// `exception_data` isn't the length the type needs,
/// `ReconstructionError::MissingExceptionData` if an exception type has
/// none, and `ReconstructionError::UnsupportedType` for audio and other
/// types that aren't rebuilt.
pub fn rebuild_sector_simd(
    user_data: &[u8],
    metadata_bytes: &[u8; 8], //reserved or subheader bytes
    sector_type: SectorType,
    sector_num: u32,
    exception_data: Option<&[u8]>,
) -> Result<[u8; SECTOR_LEN], SpriteShrinkCDError> {
    rebuild_sector_with(
        user_data,
        *metadata_bytes,
        sector_type,
        sector_num,
        exception_data,
        calc_ecc_simd_inplace,
    )
    .map_err(SpriteShrinkCDError::from)
}

const fn to_bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

/// Sectors rebuilt per job. Rebuilding one takes about a microsecond and a
/// half, so a batch is about 0.4 ms of work, far more than handing it to a
/// thread costs, while a batch's input and output stay near 1.2 MB.
const REBUILD_BATCH_SECTORS: usize = 256;

/// A data sector for `rebuild_batch` to rebuild into its slot.
struct DataSectorJob<'a> {
    sector_type: SectorType,
    /// Where its 2352 bytes go in the batch's `sectors`.
    slot: Range<usize>,
    /// Where its user data sits in the batch's `user_data`.
    user_data: Range<usize>,
    metadata: [u8; 8],
    sector_num: u32,
    exception: Option<&'a [u8]>,
}

/// Sectors gathered in disc order for a rebuild worker. Audio sectors are
/// copied straight into `sectors`; each data sector gets a slot there for
/// the worker to fill.
///
/// Batches are recycled: the worker hands the batch back with `sectors`
/// filled, and once they're written it's cleared and reused, so after the
/// first few no batch allocates or regrows.
struct RebuildBatch<'a> {
    sectors: Vec<u8>,
    user_data: Vec<u8>,
    data_jobs: Vec<DataSectorJob<'a>>,
    sector_count: usize,
}

impl<'a> RebuildBatch<'a> {
    /// An empty batch with room for `REBUILD_BATCH_SECTORS` sectors of any
    /// type.
    fn with_capacity() -> Self {
        Self {
            sectors: Vec::with_capacity(REBUILD_BATCH_SECTORS * 2352),
            user_data: Vec::with_capacity(REBUILD_BATCH_SECTORS * 2336),
            data_jobs: Vec::with_capacity(REBUILD_BATCH_SECTORS),
            sector_count: 0,
        }
    }

    /// Empties the batch, keeping its buffers' capacity.
    fn clear(&mut self) {
        self.sectors.clear();
        self.user_data.clear();
        self.data_jobs.clear();
        self.sector_count = 0;
    }

    fn push_audio(&mut self, sector: &[u8]) {
        self.sectors.extend_from_slice(sector);
        self.sector_count += 1;
    }

    fn push_data(
        &mut self,
        sector_type: SectorType,
        user_data: &[u8],
        metadata: [u8; 8],
        sector_num: u32,
        exception: Option<&'a [u8]>,
    ) {
        let slot_start = self.sectors.len();
        self.sectors.resize(slot_start + 2352, 0);
        let data_start = self.user_data.len();
        self.user_data.extend_from_slice(user_data);
        self.data_jobs.push(DataSectorJob {
            sector_type,
            slot: slot_start..self.sectors.len(),
            user_data: data_start..self.user_data.len(),
            metadata,
            sector_num,
            exception,
        });
        self.sector_count += 1;
    }
}

/// Rebuilds a batch's data sectors into their slots and hands the batch
/// back, its `sectors` ready to write.
fn rebuild_batch(
    mut batch: RebuildBatch<'_>,
) -> Result<RebuildBatch<'_>, SpriteShrinkCDError> {
    for job in &batch.data_jobs {
        let user_data =
            batch.user_data.get(job.user_data.clone()).unwrap_or_default();
        let rebuilt = rebuild_sector_simd(
            user_data,
            &job.metadata,
            job.sector_type,
            job.sector_num,
            job.exception,
        )?;
        if let Some(slot) = batch.sectors.get_mut(job.slot.clone()) {
            slot.copy_from_slice(&rebuilt);
        }
    }
    Ok(batch)
}

/// The rebuild pool `write_disc` hands batches to: each result is the batch
/// with its sectors rebuilt.
type RebuildPool<'a> = OrderedPool<
    RebuildBatch<'a>,
    Result<RebuildBatch<'a>, SpriteShrinkCDError>,
>;

/// Gathers the disc's sectors into batches in disc order: audio sectors
/// from `audio`, and data sectors' user data from `data` with what
/// `tables` and `msf_offsets` give them. Each full batch, and then the
/// last, goes to `rebuilds`, and each rebuilt batch, in the same order, to
/// `write`, which hands it back emptied for reuse.
///
/// # Errors
///
/// Returns an error if `is_cancelled` returns `true` before a sector, a
/// stream ends early or fails, a data sector's tables are wrong, or a
/// rebuild or `write` fails.
fn gather_sectors<'a, C, W>(
    tables: &SectorTables<'a>,
    msf_offsets: &mut MsfOffsets<'_>,
    data: &mut OrderedStream,
    audio: &mut OrderedStream,
    rebuilds: &mut RebuildPool<'a>,
    is_cancelled: C,
    mut write: W,
) -> Result<(), SpriteShrinkCDError>
where
    C: Fn() -> bool,
    W: FnMut(
        Result<RebuildBatch<'a>, SpriteShrinkCDError>,
    ) -> Result<RebuildBatch<'a>, SpriteShrinkCDError>,
{
    let mut spare: Vec<RebuildBatch> = Vec::new();
    let mut batch = RebuildBatch::with_capacity();

    /*`check_manifest` caps the disc at MAX_DISC_SECTORS, so the u32 counter
    can't overflow.*/
    for ((i, sector_type), sector_idx) in
        tables.types.iter().enumerate().zip(0_u32..)
    {
        if is_cancelled() {
            return Err(SpriteShrinkError::Cancelled.into());
        }

        let missing_data =
            || ReconstructionError::MissingSectorData(sector_idx);
        match sector_type {
            SectorType::Audio
            | SectorType::PregapAudio
            | SectorType::ZeroedAudio => {
                batch.push_audio(audio.take(2352)?.ok_or_else(missing_data)?);
            }
            _ => {
                let needed = sector_type.data_size() as usize;
                let user_data = data.take(needed)?.ok_or_else(missing_data)?;
                let (metadata, exception) =
                    tables.data_sector(i, *sector_type)?;
                batch.push_data(
                    *sector_type,
                    user_data,
                    *metadata,
                    msf_offsets.sector_num(sector_idx),
                    exception,
                );
            }
        }

        if batch.sector_count == REBUILD_BATCH_SECTORS {
            let next = spare.pop().unwrap_or_else(RebuildBatch::with_capacity);
            if let Some(rebuilt) =
                rebuilds.submit(std::mem::replace(&mut batch, next))?
            {
                spare.push(write(rebuilt)?);
            }
        }
    }

    if batch.sector_count > 0
        && let Some(rebuilt) = rebuilds.submit(batch)?
    {
        write(rebuilt)?;
    }
    while let Some(rebuilt) = rebuilds.next_result()? {
        write(rebuilt)?;
    }
    Ok(())
}

/// Joins `workers`, stopping at the first that panicked.
///
/// # Errors
///
/// `ReconstructionError::ThreadPanic` with `panicked`, if one did.
fn join_workers(
    workers: Vec<ScopedJoinHandle<'_, ()>>,
    panicked: &str,
) -> Result<(), ReconstructionError> {
    for worker in workers {
        worker.join().map_err(|_panic| {
            ReconstructionError::ThreadPanic(panicked.to_string())
        })?;
    }
    Ok(())
}

/// The disc's data chunks, in the order it uses them.
///
/// # Errors
///
/// Returns `UtilError::MissingHash` if the archive doesn't hold one.
fn data_items<H: Hashable + Display>(
    manifest: &DiscManifest<H>,
    indices: &SSMDIndices<H>,
) -> Result<Vec<StoredItem>, UtilError> {
    manifest
        .data_stream_layout
        .iter()
        .map(|data| {
            StoredItem::new(
                &indices.chunk_index,
                &data.hash,
                data.uncomp_len as usize,
            )
        })
        .collect()
}

/// The disc's audio blocks, in the order it uses them.
///
/// # Errors
///
/// Returns `UtilError::MissingHash` if the archive doesn't hold one.
fn audio_items<H: Hashable + Display>(
    manifest: &DiscManifest<H>,
    indices: &SSMDIndices<H>,
) -> Result<Vec<StoredItem>, UtilError> {
    manifest
        .audio_block_map
        .iter()
        .map(|block| {
            StoredItem::new(
                &indices.audio_block_index,
                &block.content_hash,
                audio_block_len(block.sector_count),
            )
        })
        .collect()
}

/// Rebuilds the disc `manifest` describes from the archive and writes its
/// raw image to `writer`, checking it against the manifest's integrity hash.
///
/// `read_stored` returns the `compressed_length` bytes stored at a
/// location in the archive. A location can be an entry of `indices`, or
/// cover several entries stored close together and the bytes between them,
/// which are read in one call. The host does the reading, and should check
/// the location against the archive's length before allocating, since the
/// location comes from the archive. It's called from several worker threads
/// at once. Data chunks are read one call at a time, nearly in the order
/// they're stored, and so are audio blocks, but a call for each can overlap.
///
/// `worker_count` is how many threads to use, or 0 for one per core. The
/// calling thread rebuilds and writes the sectors; data chunks and audio
/// blocks are each decoded by `worker_count - 1` threads (at least one).
/// On a disc with audio, one more thread reads the audio blocks.
/// A disc keeps its data and audio in separate regions, so the two rarely
/// need the CPU at once, and a worker with nothing to decode waits.
///
/// `is_cancelled` is called before each sector. Once it returns `true`,
/// writing stops and the error is a `SpriteShrinkError::Cancelled`, for which
/// `is_cancelled()` holds. Pass `|| false` to never cancel.
///
/// `progress` is called with the bytes written since its last call, after
/// each batch of up to 256 sectors is written. Its calls add up to the
/// disc's size once the disc is written.
///
/// # Errors
///
/// Returns an error if the manifest fails its checks
/// (`ReconstructionError::Manifest`), `indices` doesn't list a chunk or
/// audio block the disc uses, `read_stored` fails or returns the wrong
/// number of bytes, a chunk or audio block can't be decompressed, they hold
/// less data than the sectors need, a sector can't be rebuilt, writing
/// fails, the rebuilt disc doesn't match the integrity hash, or
/// `is_cancelled` returns `true`. The first two are found before anything is
/// read or written; after any other error, `writer` may hold part of the
/// disc.
#[expect(
    clippy::too_many_arguments,
    reason = "each archive section is a separate borrow; grouping them is \
              an API change of its own"
)]
pub fn write_disc<H, W, C, R, E, P>(
    manifest: &DiscManifest<H>,
    indices: &SSMDIndices<H>,
    dictionary: &[u8],
    read_stored: R,
    exception_blob: &[u8],
    subheader_table: &[[u8; 8]],
    writer: &mut BufWriter<W>,
    worker_count: usize,
    is_cancelled: C,
    mut progress: P,
) -> Result<(), SpriteShrinkCDError>
where
    H: Hashable + Display,
    W: Write,
    C: Fn() -> bool,
    R: Fn(ChunkLocation) -> Result<Vec<u8>, E> + Sync,
    E: std::error::Error + Send + Sync + 'static,
    P: FnMut(u64),
{
    check_manifest(manifest).map_err(ReconstructionError::from)?;

    let tables = SectorTables::new(
        manifest,
        &indices.exception_index,
        exception_blob,
        subheader_table,
    )?;
    let mut msf_offsets = MsfOffsets::new(&manifest.lba_map);

    let mut hasher = Xxh3::new();

    let decoders = match worker_count {
        0 => std::thread::available_parallelism().map_or(1, NonZeroUsize::get),
        count => count,
    }
    .saturating_sub(1)
    .max(1);

    let data_items = data_items(manifest, indices)?;
    let audio_items = audio_items(manifest, indices)?;
    let read = |run: &[StoredItem]| read_run(run, &read_stored);

    let external =
        |e: SpriteShrinkError| SpriteShrinkCDError::External(Box::new(e));

    /*One chunk decoder per worker: setting one up and loading the
    dictionary takes longer than decoding a 2 KiB chunk.*/
    let new_decompressor =
        || ChunkDecompressor::new(dictionary).map_err(external);
    let decode_chunk =
        |decompressor: &mut ChunkDecompressor, stored: &[u8], len: usize| {
            decompressor.decompress(stored, len).map_err(external)
        };

    let no_state = || Ok(());
    let decode_block = |_state: &mut (), stored: &[u8], len: usize| {
        decompress_flac_block(stored, len)
    };

    let rebuild = |batch| rebuild_batch(batch);
    /*Half as many rebuilders as decoders: rebuilding a data sector costs
    about what decoding it does, and on an audio disc they have little to
    do but would still hold cores the FLAC decoders need.*/
    let rebuilders = decoders.div_ceil(2);

    scope(|scope| -> Result<(), SpriteShrinkCDError> {
        /*The streams and the rebuild pool are dropped on any early return
        from this closure, which closes their channels, so workers waiting
        to send or receive stop before `scope` joins them.*/
        let (mut data_stream, data_workers) = spawn_ordered_decoders(
            scope,
            data_items,
            DATA_STREAM,
            decoders,
            &new_decompressor,
            &read,
            &decode_chunk,
        );

        let (mut audio_stream, audio_workers) = spawn_ordered_decoders(
            scope,
            audio_items,
            AUDIO_STREAM,
            decoders,
            &no_state,
            &read,
            &decode_block,
        );

        /*The sectors are rebuilt on workers in batches; this thread
        gathers each batch's input in disc order, and hashes and writes the
        rebuilt batches in the same order.*/
        let (mut rebuilds, rebuild_workers) =
            spawn_ordered_pool(scope, rebuilders, &rebuild);
        /*Writes a rebuilt batch and returns it emptied, for reuse.*/
        let write_rebuilt = |rebuilt: Result<_, SpriteShrinkCDError>| {
            let mut batch: RebuildBatch = rebuilt?;
            hasher.update(&batch.sectors);
            /*A batch is a few hundred KiB, too little for `BufWriter` to
            pass straight through, so it would copy it first. Nothing else
            is buffered, so write it directly.*/
            writer.flush()?;
            writer.get_mut().write_all(&batch.sectors)?;
            progress(batch.sectors.len() as u64);
            batch.clear();
            Ok::<_, SpriteShrinkCDError>(batch)
        };
        gather_sectors(
            &tables,
            &mut msf_offsets,
            &mut data_stream,
            &mut audio_stream,
            &mut rebuilds,
            &is_cancelled,
            write_rebuilt,
        )?;

        drop(rebuilds);
        join_workers(rebuild_workers, "A sector rebuilding thread panicked.")?;

        /*Every sector is written, so close the streams before joining the
        workers. One with data left over, from a manifest that lists more
        than the sectors use, would otherwise wait to send forever.*/
        drop(data_stream);
        drop(audio_stream);

        join_workers(data_workers, "A chunk decoding thread panicked.")?;
        join_workers(audio_workers, "An audio decoding thread panicked.")?;

        Ok(())
    })?;

    check_integrity_hash(manifest.integrity_hash, hasher.finish())?;
    writer.flush()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    };

    use proptest::{prelude::*, sample::Index};

    use super::*;
    use crate::{
        analyze::analyze_data_sector,
        lib_structs::{ContentBlock, DataChunkLayout},
        mapper::from_bcd,
    };

    const SECTOR_SIZE: usize = 2352;

    /// First frame of the program area in MSF terms (00:02:00). The rebuild
    /// functions take this absolute frame count, not a 0-based LBA, because
    /// the mapper derives its offsets from the MSF header.
    const LEAD_IN_FRAMES: u32 = 150;

    /// Last frame an MSF header can hold (99:59:74).
    const MAX_FRAME: u32 = 100 * 60 * 75 - 1;

    /// Mode 2 subheader bit that marks a Form 2 sector (submode byte 18).
    const FORM2_BIT: u8 = 0x20;

    #[derive(Clone, Copy, Debug)]
    enum Layout {
        Mode1,
        Mode2Form1,
        Mode2Form2,
    }

    impl Layout {
        const ALL: [Layout; 3] =
            [Layout::Mode1, Layout::Mode2Form1, Layout::Mode2Form2];

        fn user_data_len(self) -> usize {
            match self {
                Layout::Mode1 | Layout::Mode2Form1 => 2048,
                Layout::Mode2Form2 => 2324,
            }
        }

        /// Bytes an analysis turns into exception data when the EDC or ECC
        /// doesn't match.
        fn check_bytes(self) -> Vec<usize> {
            match self {
                Layout::Mode1 => {
                    (2064..2068).chain(2076..SECTOR_SIZE).collect()
                }
                Layout::Mode2Form1 => (2072..SECTOR_SIZE).collect(),
                Layout::Mode2Form2 => (2348..SECTOR_SIZE).collect(),
            }
        }
    }

    fn msf_bcd(sector_num: u32) -> [u8; 3] {
        let msf = MsfTime::from_total_frames(sector_num);
        [to_bcd(msf.minute), to_bcd(msf.second), to_bcd(msf.frame)]
    }

    /// Builds a valid sector field by field from the ECMA-130 layout, without
    /// going through the rebuild functions under test. `metadata` is the
    /// Mode 1 reserved area or the Mode 2 subheader; for Mode 2 its form bit
    /// is set to match `layout`.
    fn valid_sector(
        layout: Layout,
        sector_num: u32,
        user_data: &[u8],
        metadata: [u8; 8],
    ) -> [u8; SECTOR_SIZE] {
        let mut sector = [0_u8; SECTOR_SIZE];
        sector[..12].copy_from_slice(&SYNC_PATTERN);
        let header = msf_bcd(sector_num);

        match layout {
            Layout::Mode1 => {
                sector[12..15].copy_from_slice(&header);
                sector[15] = 1;
                sector[16..2064].copy_from_slice(user_data);
                let edc = calculate_edc(&sector, EdcSpan::Mode1);
                sector[2064..2068].copy_from_slice(&edc);
                sector[2068..2076].copy_from_slice(&metadata);
                calc_ecc_bitwise(&mut sector);
            }
            Layout::Mode2Form1 => {
                let mut subheader = metadata;
                subheader[2] &= !FORM2_BIT;
                sector[16..24].copy_from_slice(&subheader);
                sector[24..2072].copy_from_slice(user_data);
                let edc = calculate_edc(&sector, EdcSpan::Mode2Form1);
                sector[2072..2076].copy_from_slice(&edc);
                // Form 1 parity is computed with the header zeroed.
                calc_ecc_bitwise(&mut sector);
                sector[12..15].copy_from_slice(&header);
                sector[15] = 2;
            }
            Layout::Mode2Form2 => {
                sector[12..15].copy_from_slice(&header);
                sector[15] = 2;
                let mut subheader = metadata;
                subheader[2] |= FORM2_BIT;
                sector[16..24].copy_from_slice(&subheader);
                sector[24..2348].copy_from_slice(user_data);
                let edc = calculate_edc(&sector, EdcSpan::Mode2Form2);
                sector[2348..].copy_from_slice(&edc);
            }
        }

        sector
    }

    /// The bytes the stream stores for each sector type (as in
    /// `UserDataStream`).
    fn user_data_of(
        sector: &[u8; SECTOR_SIZE],
        sector_type: SectorType,
    ) -> &[u8] {
        match sector_type {
            SectorType::Mode1
            | SectorType::Mode1Exception
            | SectorType::PregapMode1
            | SectorType::PregapMode1Exception => &sector[16..2064],
            SectorType::Mode2Form1
            | SectorType::Mode2Form1Exception
            | SectorType::PregapMode2
            | SectorType::PregapMode2Exception => &sector[24..2072],
            SectorType::Mode2Form2 | SectorType::Mode2Form2Exception => {
                &sector[24..2348]
            }
            SectorType::ZeroedMode1Data | SectorType::ZeroedMode2Data => {
                &sector[..]
            }
            other => panic!("{other:?} has no user data"),
        }
    }

    /// The 8 bytes the rebuild functions take as `metadata_bytes`: the
    /// reserved area for Mode 1, the subheader for Mode 2.
    fn metadata_of(
        sector: &[u8; SECTOR_SIZE],
        sector_type: SectorType,
    ) -> [u8; 8] {
        let range = match sector_type {
            SectorType::Mode1
            | SectorType::Mode1Exception
            | SectorType::PregapMode1
            | SectorType::PregapMode1Exception => 2068..2076,
            _ => 16..24,
        };
        sector[range].try_into().unwrap()
    }

    /// Analyzes `raw` as the mapper would with `sector_num`, checks the
    /// exception data size, then rebuilds it both ways from what an archive
    /// stores and checks both give `raw` back. Returns the type it was
    /// analyzed as.
    fn assert_rebuilds_from_analysis(
        raw: &[u8; SECTOR_SIZE],
        hint: SectorType,
        sector_num: Option<u32>,
    ) -> SectorType {
        let analysis = analyze_data_sector(raw, hint, sector_num);
        let sector_type = analysis.sector_type;

        let exception = analysis.exception_data.as_deref();
        assert_eq!(
            exception.map_or(0, <[u8]>::len),
            sector_type.excep_size(),
            "{sector_type:?} exception data size"
        );

        let user_data = user_data_of(raw, sector_type);
        let metadata = metadata_of(raw, sector_type);
        // Without a number, the sector is an exception, which keeps its
        // own header and doesn't use one.
        let number = sector_num.unwrap_or(0);

        for (name, rebuild) in REBUILDERS {
            let rebuilt =
                rebuild(user_data, &metadata, sector_type, number, exception)
                    .unwrap();
            assert!(
                rebuilt == *raw,
                "{sector_type:?} (hint {hint:?}): {name} rebuild differs"
            );
        }
        sector_type
    }

    /// Like `assert_rebuilds_from_analysis`, and checks the type.
    fn assert_round_trip(
        raw: &[u8; SECTOR_SIZE],
        hint: SectorType,
        sector_num: u32,
        expected: SectorType,
    ) {
        let sector_type =
            assert_rebuilds_from_analysis(raw, hint, Some(sector_num));
        assert_eq!(sector_type, expected, "hint {hint:?}");
    }

    /// Every type the mapper analyzes a data sector as.
    const HINTS: [SectorType; 4] = [
        SectorType::Mode1,
        SectorType::Mode2Form1,
        SectorType::PregapMode1,
        SectorType::PregapMode2,
    ];

    fn sector_num() -> impl Strategy<Value = u32> {
        LEAD_IN_FRAMES..=MAX_FRAME
    }

    fn user_data(layout: Layout) -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(any::<u8>(), layout.user_data_len())
    }

    fn layout_and_data() -> impl Strategy<Value = (Layout, Vec<u8>)> {
        proptest::sample::select(Layout::ALL.to_vec())
            .prop_flat_map(|layout| (Just(layout), user_data(layout)))
    }

    /// Expected analysis of a valid sector of `layout` under each hint the
    /// mapper passes for that track type.
    fn valid_cases(layout: Layout) -> &'static [(SectorType, SectorType)] {
        match layout {
            Layout::Mode1 => &[
                (SectorType::Mode1, SectorType::Mode1),
                (SectorType::PregapMode1, SectorType::PregapMode1),
            ],
            Layout::Mode2Form1 => &[
                (SectorType::Mode2Form1, SectorType::Mode2Form1),
                (SectorType::PregapMode2, SectorType::PregapMode2),
            ],
            Layout::Mode2Form2 => &[
                (SectorType::Mode2Form1, SectorType::Mode2Form2),
                (SectorType::PregapMode2, SectorType::Mode2Form2),
            ],
        }
    }

    /// Like `valid_cases`, for a sector whose EDC or ECC doesn't match.
    fn exception_cases(layout: Layout) -> &'static [(SectorType, SectorType)] {
        match layout {
            Layout::Mode1 => &[
                (SectorType::Mode1, SectorType::Mode1Exception),
                (SectorType::PregapMode1, SectorType::PregapMode1Exception),
            ],
            Layout::Mode2Form1 => &[
                (SectorType::Mode2Form1, SectorType::Mode2Form1Exception),
                (SectorType::PregapMode2, SectorType::PregapMode2Exception),
            ],
            Layout::Mode2Form2 => &[
                (SectorType::Mode2Form1, SectorType::Mode2Form2Exception),
                (SectorType::PregapMode2, SectorType::Mode2Form2Exception),
            ],
        }
    }

    proptest! {
        #[test]
        fn a_valid_sector_rebuilds_to_the_same_bytes(
            (layout, data) in layout_and_data(),
            metadata in any::<[u8; 8]>(),
            sector_num in sector_num(),
        ) {
            let raw = valid_sector(layout, sector_num, &data, metadata);
            for &(hint, expected) in valid_cases(layout) {
                assert_round_trip(&raw, hint, sector_num, expected);
            }
        }

        #[test]
        fn a_sector_with_a_bad_edc_or_ecc_rebuilds_from_its_exception_data(
            (layout, data) in layout_and_data(),
            metadata in any::<[u8; 8]>(),
            sector_num in sector_num(),
            position in any::<Index>(),
            flip in 1..=u8::MAX,
        ) {
            // libcrypt protection is a valid sector with
            // deliberately wrong check bytes.
            let mut raw = valid_sector(layout, sector_num, &data, metadata);
            raw[*position.get(&layout.check_bytes())] ^= flip;

            for &(hint, expected) in exception_cases(layout) {
                assert_round_trip(&raw, hint, sector_num, expected);
            }
        }

        #[test]
        fn a_form2_sector_with_a_zero_edc_is_an_exception(
            data in user_data(Layout::Mode2Form2),
            metadata in any::<[u8; 8]>(),
            sector_num in sector_num(),
        ) {
            // Form 2 EDC is optional. Some older PS1 discs leave it zeroed
            // across their Form 2 sectors, while later discs store valid EDC.
            let mut raw = valid_sector(
                Layout::Mode2Form2, sector_num, &data, metadata
            );
            prop_assume!(raw[2348..] != [0; 4]);
            raw[2348..].fill(0);

            assert_round_trip(
                &raw,
                SectorType::Mode2Form1,
                sector_num,
                SectorType::Mode2Form2Exception,
            );
        }

        #[test]
        fn a_sector_rebuilds_exactly_whatever_its_sync_header_or_number(
            (layout, data) in layout_and_data(),
            metadata in any::<[u8; 8]>(),
            header in sector_num(),
            position in 0..16_usize,
            flip in any::<u8>(),
            other_number in proptest::option::of(sector_num()),
            use_header in any::<bool>(),
        ) {
            // EDC and ECC don't cover a Mode 2 sector's sync and header,
            // and nothing checks a header against the number extraction
            // gives it. Changing the sync, the header digits or the mode
            // byte, or numbering the sector differently, must still give
            // back the same bytes.
            let mut raw = valid_sector(layout, header, &data, metadata);
            raw[position] ^= flip;
            let number = if use_header { Some(header) } else { other_number };

            for hint in HINTS {
                assert_rebuilds_from_analysis(&raw, hint, number);
            }
        }

        #[test]
        fn a_sector_whose_header_isnt_its_number_is_an_exception(
            (layout, data) in layout_and_data(),
            metadata in any::<[u8; 8]>(),
            header in sector_num(),
            number in proptest::option::of(sector_num()),
        ) {
            // Extraction would write `number` into the header, so only an
            // exception, which keeps the header, gives the sector back.
            prop_assume!(number != Some(header));
            let raw = valid_sector(layout, header, &data, metadata);
            for &(hint, expected) in exception_cases(layout) {
                let sector_type = assert_rebuilds_from_analysis(&raw, hint, number);
                prop_assert_eq!(sector_type, expected, "hint {:?}", hint);
            }
        }

        #[test]
        fn a_sector_of_no_known_mode_is_a_mode1_exception(
            mode in prop_oneof![Just(0_u8), 3..=u8::MAX],
            data in user_data(Layout::Mode1),
            sector_num in sector_num(),
        ) {
            // Mode 0 with anything but zeros, or a mode no disc defines.
            let mut raw = valid_sector(Layout::Mode1, sector_num, &data, [0; 8]);
            raw[15] = mode;
            for hint in HINTS {
                let expected = if hint.is_pregap() {
                    SectorType::PregapMode1Exception
                } else {
                    SectorType::Mode1Exception
                };
                assert_round_trip(&raw, hint, sector_num, expected);
            }
        }
    }

    #[test]
    fn an_all_zero_sector_is_zeroed_data_of_the_hinted_mode() {
        let raw = [0_u8; SECTOR_SIZE];
        for (hint, expected) in [
            (SectorType::Mode1, SectorType::ZeroedMode1Data),
            (SectorType::PregapMode1, SectorType::ZeroedMode1Data),
            (SectorType::Mode2Form1, SectorType::ZeroedMode2Data),
            (SectorType::PregapMode2, SectorType::ZeroedMode2Data),
        ] {
            assert_round_trip(&raw, hint, LEAD_IN_FRAMES, expected);
        }
    }

    #[test]
    fn exception_data_sizes() {
        for (sector_type, size) in [
            (SectorType::Mode1Exception, 296),
            (SectorType::Mode2Form1Exception, 296),
            (SectorType::Mode2Form2Exception, 20),
            (SectorType::PregapMode1Exception, 296),
            (SectorType::PregapMode2Exception, 296),
        ] {
            assert_eq!(sector_type.excep_size(), size, "{sector_type:?}");
        }
    }

    type Rebuild = fn(
        &[u8],
        &[u8; 8],
        SectorType,
        u32,
        Option<&[u8]>,
    ) -> Result<[u8; SECTOR_SIZE], SpriteShrinkCDError>;

    const REBUILDERS: [(&str, Rebuild); 2] =
        [("bitwise", rebuild_sector_bitwise), ("simd", rebuild_sector_simd)];

    #[test]
    fn rebuild_rejects_user_data_of_the_wrong_length() {
        let buffer = [0_u8; SECTOR_SIZE + 1];
        let exception = [0_u8; 296];

        for (name, rebuild) in REBUILDERS {
            for sector_type in [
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
                SectorType::ZeroedMode1Data,
                SectorType::ZeroedMode2Data,
            ] {
                let expected = usize::from(sector_type.data_size());
                let exception = &exception[..sector_type.excep_size()];
                for len in [0, expected - 1, expected + 1] {
                    let result = rebuild(
                        &buffer[..len],
                        &[0; 8],
                        sector_type,
                        LEAD_IN_FRAMES,
                        Some(exception),
                    );
                    assert!(
                        matches!(
                            result,
                            Err(SpriteShrinkCDError::Reconstruction(
                                ReconstructionError::DataLengthMismatch {
                                    expected: e, actual, ..
                                }
                            )) if e == expected && actual == len
                        ),
                        "{name} {sector_type:?} with {len} bytes"
                    );
                }
            }
        }
    }

    #[test]
    fn rebuild_rejects_types_without_a_data_layout() {
        for (name, rebuild) in REBUILDERS {
            for sector_type in [
                SectorType::Audio,
                SectorType::PregapAudio,
                SectorType::ZeroedAudio,
                SectorType::None,
            ] {
                let result = rebuild(
                    &[0; 2352],
                    &[0; 8],
                    sector_type,
                    LEAD_IN_FRAMES,
                    None,
                );
                assert!(
                    matches!(
                        result,
                        Err(SpriteShrinkCDError::Reconstruction(
                            ReconstructionError::UnsupportedType(t)
                        )) if t == sector_type
                    ),
                    "{name} {sector_type:?}"
                );
            }
        }
    }

    #[test]
    fn rebuild_of_an_exception_type_needs_exception_data_of_its_length() {
        for (name, rebuild) in REBUILDERS {
            for sector_type in [
                SectorType::Mode1Exception,
                SectorType::Mode2Form1Exception,
                SectorType::Mode2Form2Exception,
            ] {
                let user_data = vec![0; usize::from(sector_type.data_size())];
                let result = rebuild(
                    &user_data,
                    &[0; 8],
                    sector_type,
                    LEAD_IN_FRAMES,
                    None,
                );
                assert!(
                    matches!(
                        result,
                        Err(SpriteShrinkCDError::Reconstruction(
                            ReconstructionError::MissingExceptionData
                        ))
                    ),
                    "{name} {sector_type:?}"
                );

                let result = rebuild(
                    &user_data,
                    &[0; 8],
                    sector_type,
                    LEAD_IN_FRAMES,
                    Some(&[0; 1]),
                );
                assert!(
                    matches!(
                        result,
                        Err(SpriteShrinkCDError::Reconstruction(
                            ReconstructionError::DataLengthMismatch { expected, actual: 1, .. }
                        )) if expected == sector_type.excep_size()
                    ),
                    "{name} {sector_type:?} with 1 byte of exception data"
                );
            }
        }
    }

    #[test]
    fn the_header_holds_the_msf_of_the_absolute_frame() {
        // LBA 0 is MSF 00:02:00, after the 150-frame lead-in.
        for (lba, msf) in [
            (0, [0x00, 0x02, 0x00]),
            (74, [0x00, 0x02, 0x74]),
            (75, [0x00, 0x03, 0x00]),
            (4499, [0x01, 0x01, 0x74]),
            (4500, [0x01, 0x02, 0x00]),
        ] {
            for (sector_type, mode) in [
                (SectorType::Mode1, 1),
                (SectorType::Mode2Form1, 2),
                (SectorType::Mode2Form2, 2),
            ] {
                let user_data = vec![0; usize::from(sector_type.data_size())];
                for (name, rebuild) in REBUILDERS {
                    let sector = rebuild(
                        &user_data,
                        &[0; 8],
                        sector_type,
                        LEAD_IN_FRAMES + lba,
                        None,
                    )
                    .unwrap();
                    assert_eq!(
                        sector[12..16],
                        [msf[0], msf[1], msf[2], mode],
                        "{name} {sector_type:?} LBA {lba}"
                    );
                }
            }
        }
    }

    #[test]
    fn bcd_round_trips_0_to_99() {
        for value in 0..=99 {
            let bcd = to_bcd(value);
            assert_eq!(bcd >> 4, value / 10);
            assert_eq!(bcd & 0x0F, value % 10);
            assert_eq!(from_bcd(bcd), value);
        }
    }

    #[test]
    fn stream_offsets_advance_by_the_bytes_the_data_stream_holds() {
        let rle = RleSectorMap {
            runs: vec![
                (2, SectorType::Mode1),
                (1, SectorType::Audio),
                (1, SectorType::Mode2Form2),
                (2, SectorType::PregapAudio),
                (1, SectorType::ZeroedMode1Data),
                (1, SectorType::None),
                (1, SectorType::Mode2Form1Exception),
            ],
        };
        let offsets: Vec<(SectorType, u64)> = build_decoded_map(&rle)
            .iter()
            .map(|info| (info.sector_type, info.stream_offset))
            .collect();

        assert_eq!(
            offsets,
            [
                (SectorType::Mode1, 0),
                (SectorType::Mode1, 2048),
                (SectorType::Audio, 4096),
                (SectorType::Mode2Form2, 4096),
                (SectorType::PregapAudio, 6420),
                (SectorType::PregapAudio, 6420),
                (SectorType::ZeroedMode1Data, 6420),
                (SectorType::None, 8772),
                (SectorType::Mode2Form1Exception, 8772),
            ]
        );
    }

    #[test]
    fn subheader_entries_past_the_disc_are_skipped() {
        let entry = |start_lba, count, data_id| SubHeaderEntry {
            start_lba,
            count,
            data_id,
        };
        let map = expand_subheader_map(
            &[
                entry(0, 2, 7),
                entry(3, 4, 8),
                entry(9, 1, 9),
                entry(u32::MAX, 2, 10),
            ],
            5,
        );
        assert_eq!(map, [Some(7), Some(7), None, Some(8), Some(8)]);
    }

    #[test]
    fn exception_entries_expand_to_their_sectors() {
        let map = expand_exception_index(&[(1, 4), (3, 0)], 4).unwrap();
        assert_eq!(map, [None, Some(4), None, Some(0)]);
    }

    #[test]
    fn an_exception_entry_past_the_disc_is_an_error() {
        let result = expand_exception_index(&[(1, 0), (4, 1)], 4);
        assert!(matches!(
            result,
            Err(SpriteShrinkCDError::Reconstruction(
                ReconstructionError::ExceptionSectorOutOfRange {
                    sector: 4,
                    total_sectors: 4
                }
            ))
        ));
    }

    #[test]
    fn exception_data_is_looked_up_through_the_index() {
        let blob: Vec<u8> = (0..60).collect();
        let index = [0, 20, 40];

        assert_eq!(
            exception_data_for(&index, &blob, 1, 20).unwrap(),
            &blob[20..40]
        );
        assert_eq!(
            exception_data_for(&index, &blob, 2, 20).unwrap(),
            &blob[40..]
        );
    }

    #[test]
    fn exception_lookups_with_bad_archive_values_are_errors() {
        let blob = [0_u8; 60];
        let index = [0, 50, u64::MAX];

        assert!(matches!(
            exception_data_for(&index, &blob, 3, 20),
            Err(ReconstructionError::UnknownException(3))
        ));
        assert!(matches!(
            exception_data_for(&index, &blob, 1, 20),
            Err(ReconstructionError::ExceptionDataOutOfRange {
                offset: 50,
                size: 20,
                blob_len: 60
            })
        ));
        assert!(matches!(
            exception_data_for(&index, &blob, 2, 20),
            Err(ReconstructionError::ExceptionDataOutOfRange {
                offset: u64::MAX,
                ..
            })
        ));
    }

    #[test]
    fn an_unknown_subheader_id_is_an_error() {
        let table = [[1_u8; 8], [2; 8]];
        assert_eq!(subheader_for(&table, 1).unwrap(), &[2; 8]);
        assert!(matches!(
            subheader_for(&table, 2),
            Err(ReconstructionError::UnknownSubheader(2))
        ));
    }

    #[test]
    fn msf_offsets_start_at_0_without_an_lba_map() {
        let mut offsets = MsfOffsets::new(&[]);
        assert_eq!(offsets.sector_num(0), 0);
        assert_eq!(offsets.sector_num(10), 10);
    }

    #[test]
    fn msf_offsets_apply_the_first_entry_from_sector_0() {
        let mut offsets = MsfOffsets::new(&[(0, LEAD_IN_FRAMES)]);
        assert_eq!(offsets.sector_num(0), LEAD_IN_FRAMES);
        assert_eq!(offsets.sector_num(500), 500 + LEAD_IN_FRAMES);
        assert_eq!(offsets.sector_num(u32::MAX), u32::MAX);
    }

    #[test]
    fn msf_offsets_switch_at_the_sector_an_entry_starts() {
        let jump = LEAD_IN_FRAMES + 10_000;
        let map = [(0, LEAD_IN_FRAMES), (400, jump)];
        let mut offsets = MsfOffsets::new(&map);
        assert_eq!(offsets.sector_num(0), LEAD_IN_FRAMES);
        assert_eq!(offsets.sector_num(399), 399 + LEAD_IN_FRAMES);
        assert_eq!(offsets.sector_num(400), 400 + jump);
        assert_eq!(offsets.sector_num(401), 401 + jump);
    }

    #[test]
    fn msf_offsets_pass_entries_a_jump_skips() {
        // A random read starts a fresh walk, which may cross several
        // entries at once.
        let map = [(0, 150), (100, 1_000), (200, 2_000), (300, 3_000)];
        assert_eq!(MsfOffsets::new(&map).sector_num(250), 2_250);
        assert_eq!(MsfOffsets::new(&map).sector_num(300), 3_300);
    }

    /// The fetch callback `verify_disc_integrity` takes: returns `blocks`
    /// for the hashes in `hashes`, in order.
    fn fetch_from(
        blocks: Vec<(u64, Vec<u8>)>,
    ) -> impl Fn(&[u64]) -> Result<Vec<Vec<u8>>, std::io::Error>
    + Send
    + Sync
    + 'static {
        move |hashes| {
            hashes
                .iter()
                .map(|hash| {
                    blocks
                        .iter()
                        .find(|(h, _)| h == hash)
                        .map(|(_, data)| data.clone())
                        .ok_or_else(|| std::io::Error::other("unknown hash"))
                })
                .collect()
        }
    }

    fn empty_manifest() -> DiscManifest<u64> {
        DiscManifest {
            files: crate::lib_structs::one_file(0),
            lba_map: Vec::new(),
            rle_sector_map: RleSectorMap { runs: Vec::new() },
            audio_block_map: Vec::new(),
            data_stream_layout: Vec::new(),
            subheader_index: Vec::new(),
            disc_exception_index: Vec::new(),
            integrity_hash: 0,
        }
    }

    #[test]
    fn an_audio_only_disc_verifies() {
        // An audio-only disc has no data sector headers, so its LBA map is
        // empty. Verification used to index `lba_map[0]` and panic.
        let audio: Vec<u8> = (0..2 * SECTOR_SIZE)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let manifest = DiscManifest {
            files: crate::lib_structs::one_file(2),
            rle_sector_map: RleSectorMap { runs: vec![(2, SectorType::Audio)] },
            audio_block_map: vec![ContentBlock {
                start_sector: 0,
                sector_count: 2,
                content_hash: 1,
                sector_type: SectorType::Audio,
            }],
            integrity_hash: xxhash_rust::xxh3::xxh3_64(&audio),
            ..empty_manifest()
        };

        verify_disc_integrity(
            &manifest,
            &[],
            &[],
            &[],
            fetch_from(Vec::new()),
            fetch_from(vec![(1, audio)]),
            |_| {},
        )
        .unwrap();
    }

    /// A disc of one silent audio sector, in block 1.
    fn one_audio_sector() -> DiscManifest<u64> {
        DiscManifest {
            files: crate::lib_structs::one_file(1),
            rle_sector_map: RleSectorMap { runs: vec![(1, SectorType::Audio)] },
            audio_block_map: vec![ContentBlock {
                start_sector: 0,
                sector_count: 1,
                content_hash: 1,
                sector_type: SectorType::Audio,
            }],
            integrity_hash: xxhash_rust::xxh3::xxh3_64(&[0; SECTOR_SIZE]),
            ..empty_manifest()
        }
    }

    #[test]
    fn a_manifest_listing_more_than_the_sectors_use_verifies() {
        // Far more batches than a fetch thread's channel holds. Verification
        // used to join the thread while it waited to send the rest.
        let mut manifest = one_audio_sector();
        let block = manifest.audio_block_map.remove(0);
        manifest.audio_block_map = vec![block; 1000];
        manifest.data_stream_layout =
            vec![DataChunkLayout { hash: 1, uncomp_len: 1 }; 1000];

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = verify_disc_integrity(
                &manifest,
                &[],
                &[],
                &[],
                fetch_from(vec![(1, vec![0])]),
                fetch_from(vec![(1, vec![0; SECTOR_SIZE])]),
                |_| {},
            );
            // Fails only if the test already gave up waiting.
            let _unsent = done_tx.send(result);
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("verification hung")
            .unwrap();
    }

    #[test]
    fn no_fetch_outlives_a_failed_verification() {
        // The audio fetch fails while the data fetch is running.
        let mut manifest = one_audio_sector();
        manifest.data_stream_layout =
            vec![DataChunkLayout { hash: 1, uncomp_len: 1 }];
        let both_running = Arc::new(Barrier::new(2));
        let data_fetched = Arc::new(AtomicBool::new(false));

        let data = {
            let both_running = Arc::clone(&both_running);
            let data_fetched = Arc::clone(&data_fetched);
            move |_: &[u64]| {
                both_running.wait();
                std::thread::sleep(std::time::Duration::from_millis(100));
                data_fetched.store(true, Ordering::SeqCst);
                Ok(vec![vec![0]])
            }
        };
        let audio = move |_: &[u64]| {
            both_running.wait();
            Err(std::io::Error::other("the read failed"))
        };
        verify_disc_integrity(&manifest, &[], &[], &[], data, audio, |_| {})
            .unwrap_err();

        assert!(
            data_fetched.load(Ordering::SeqCst),
            "a fetch was still running"
        );
    }

    /// The message verifying a one-sector audio disc fails with when
    /// `fetch` gets its audio.
    fn audio_fetch_error(
        fetch: impl Fn(&[u64]) -> Result<Vec<Vec<u8>>, std::io::Error>
        + Send
        + Sync
        + 'static,
    ) -> String {
        verify_disc_integrity(
            &one_audio_sector(),
            &[],
            &[],
            &[],
            fetch_from(Vec::new()),
            fetch,
            |_| {},
        )
        .unwrap_err()
        .to_string()
    }

    #[test]
    fn verification_tells_missing_data_from_a_panicked_fetch() {
        let err = audio_fetch_error(|_| Ok(vec![vec![0; 100]]));
        assert!(err.contains("Data for sector 0 is missing"), "{err}");

        let err = audio_fetch_error(|_| panic!("the fetch panics"));
        assert!(err.contains("Audio fetching thread panicked"), "{err}");
    }

    /// Verifies a one-sector Mode 1 Exception disc whose exception index
    /// and subheader tables are given, and returns the error.
    fn verify_one_exception_sector(
        disc_exception_index: Vec<(u32, u32)>,
        exception_index: &[u64],
        subheader_id: u16,
    ) -> SpriteShrinkCDError {
        let manifest = DiscManifest {
            files: crate::lib_structs::one_file(1),
            rle_sector_map: RleSectorMap {
                runs: vec![(1, SectorType::Mode1Exception)],
            },
            data_stream_layout: vec![DataChunkLayout {
                hash: 1,
                uncomp_len: 2048,
            }],
            subheader_index: vec![SubHeaderEntry {
                start_lba: 0,
                count: 1,
                data_id: subheader_id,
            }],
            disc_exception_index,
            ..empty_manifest()
        };

        verify_disc_integrity(
            &manifest,
            exception_index,
            &[0; 296],
            &[[0; 8]],
            fetch_from(vec![(1, vec![0; 2048])]),
            fetch_from(Vec::new()),
            |_| {},
        )
        .unwrap_err()
    }

    #[test]
    fn verification_reports_corrupt_exception_and_subheader_ids() {
        assert!(matches!(
            verify_one_exception_sector(vec![(1, 0)], &[0], 0),
            SpriteShrinkCDError::Reconstruction(
                ReconstructionError::ExceptionSectorOutOfRange {
                    sector: 1,
                    ..
                }
            )
        ));
        assert!(matches!(
            verify_one_exception_sector(vec![(0, 5)], &[0], 0),
            SpriteShrinkCDError::Reconstruction(
                ReconstructionError::UnknownException(5)
            )
        ));
        assert!(matches!(
            verify_one_exception_sector(vec![(0, 0)], &[100], 0),
            SpriteShrinkCDError::Reconstruction(
                ReconstructionError::ExceptionDataOutOfRange {
                    offset: 100,
                    ..
                }
            )
        ));
        assert!(matches!(
            verify_one_exception_sector(vec![(0, 0)], &[0], 3),
            SpriteShrinkCDError::Reconstruction(
                ReconstructionError::UnknownSubheader(3)
            )
        ));
        // The same disc with valid tables gets as far as the hash check.
        assert!(matches!(
            verify_one_exception_sector(vec![(0, 0)], &[0], 0),
            SpriteShrinkCDError::Reconstruction(
                ReconstructionError::HashMismatchError { .. }
            )
        ));
    }
}
