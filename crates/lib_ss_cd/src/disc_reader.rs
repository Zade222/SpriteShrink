//! Reading sectors of a stored disc in any order.

use std::{
    collections::VecDeque,
    fmt::{self, Debug, Display, Formatter},
    marker::PhantomData,
};

use sprite_shrink::{ChunkDecompressor, ChunkLocation, Hashable};

use crate::{
    flac::{audio_block_len, decompress_flac_block},
    manifest_check::check_manifest,
    lib_error_handling::SpriteShrinkCDError,
    lib_structs::{
        DataChunkLayout, DecodedSectorInfo, DiscManifest, SSMDIndices,
        SectorType,
    },
    reconstruction::{
        ReconstructionError, build_decoded_map, exception_data_for,
        expand_subheader_map, rebuild_sector_simd, subheader_for,
    },
    util::read_by_hash,
};

/// A raw sector's length.
pub const SECTOR_LEN: usize = 2352;

/// Chunks between two of the reader's chunk marks. Finding a sector's first
/// chunk is a binary search over the marks, then a walk over at most this
/// many chunk records.
const CHUNK_MARK_STRIDE: usize = 64;

/// The most decoded chunks a reader keeps, and the most bytes they may take
/// together. A sector's data is copied out of each chunk as soon as it's
/// decoded, so the cache only saves decoding a chunk again for the next
/// sector, which usually starts in the chunk the last one ended in. The
/// byte limit keeps an archive made with a large window, whose chunks can be
/// megabytes long, from holding many of them.
const CACHED_CHUNKS: usize = 16;
const CACHED_CHUNK_BYTES: usize = 1 << 20;
/// The fewest decoded chunks a reader keeps, whatever their size, so a
/// sector split across two large chunks, or a game reading two places on
/// the disc in turn, doesn't decode a chunk on every read.
const MIN_CACHED_CHUNKS: usize = 2;

/// Reads sectors of a disc from an archive, in any order.
///
/// `read_stored` returns the `compressed_length` bytes stored at a location
/// in the archive, as for [`write_disc`]. `E` is its error type.
///
/// Opening a disc builds tables with an entry for each sector, about 20
/// bytes a sector. Reading keeps the last decoded audio block and the last
/// few decoded data chunks, so reading the disc in order decodes each once.
/// A reader is for one thread at a time; threads reading the same disc each
/// open their own.
///
/// [`write_disc`]: crate::write_disc
pub struct DiscReconstructor<'a, H, R, E> {
    manifest: &'a DiscManifest<H>,
    indices: &'a SSMDIndices<H>,
    dictionary: &'a [u8],
    read_stored: R,
    exception_blob: &'a [u8],
    subheader_table: &'a [[u8; 8]],

    /// Each sector's type and where its user data starts in the data
    /// stream.
    sectors: Vec<DecodedSectorInfo>,
    subheaders: Vec<Option<u16>>,
    /// The data stream offset of every `CHUNK_MARK_STRIDE`th chunk.
    chunk_marks: Vec<u64>,

    /// Made on the first data sector read, so a reader that only reads
    /// audio never loads the dictionary.
    decompressor: Option<ChunkDecompressor>,
    /// Decoded chunks by their hash and length, least recently used first.
    /// The same data stored twice on a disc is decoded once.
    chunks: VecDeque<(H, u32, Vec<u8>)>,
    chunk_bytes: usize,
    /// The last decoded audio block, by its hash and sector count.
    audio_block: Option<(H, u32, Vec<u8>)>,

    _error_type: PhantomData<fn() -> E>,
}

impl<H, R, E> Debug for DiscReconstructor<'_, H, R, E> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscReconstructor")
            .field("sectors", &self.sectors.len())
            .field("cached_chunks", &self.chunks.len())
            .finish_non_exhaustive()
    }
}

impl<'a, H, R, E> DiscReconstructor<'a, H, R, E>
where
    H: Hashable + Display + Copy + Eq,
    R: Fn(ChunkLocation) -> Result<Vec<u8>, E>,
    E: std::error::Error + Send + Sync + 'static,
{
    /// `manifest` is checked before anything is built from it, as
    /// `parse_ssmd_prefix` checks it, except for its chunk lengths, which
    /// decoding a chunk checks: a manifest built or decoded some other way
    /// gets an error, not an allocation of its sector count.
    ///
    /// # Errors
    /// - `ReconstructionError::Manifest` when the manifest lists no
    ///   files or more than `MAX_DISC_FILES`, has more sectors than a
    ///   disc, or has an audio block or subheader run that's
    ///   empty, too long, out of order or past the end of the disc.
    /// - `ReconstructionError::ExceptionSectorOutOfRange` when the
    ///   manifest's exception index names a sector past the end of the
    ///   disc.
    /// - `ReconstructionError::UnorderedIndex` when its audio blocks
    ///   aren't in sector order or overlap, its LBA map isn't in sector
    ///   order, or its exception index isn't in sector order or lists a
    ///   sector twice. The reader finds entries by binary search, which
    ///   needs the order; the archive is damaged without it.
    pub fn new(
        manifest: &'a DiscManifest<H>,
        indices: &'a SSMDIndices<H>,
        dictionary: &'a [u8],
        read_stored: R,
        exception_blob: &'a [u8],
        subheader_table: &'a [[u8; 8]],
    ) -> Result<Self, SpriteShrinkCDError> {
        check_manifest(manifest).map_err(ReconstructionError::from)?;
        let sectors = build_decoded_map(&manifest.rle_sector_map);
        check_order(manifest, sectors.len())?;
        let subheaders =
            expand_subheader_map(&manifest.subheader_index, sectors.len());

        Ok(Self {
            manifest,
            indices,
            dictionary,
            read_stored,
            exception_blob,
            subheader_table,
            chunk_marks: chunk_marks(&manifest.data_stream_layout),
            sectors,
            subheaders,
            decompressor: None,
            chunks: VecDeque::new(),
            chunk_bytes: 0,
            audio_block: None,
            _error_type: PhantomData,
        })
    }

    /// The number of sectors on the disc.
    #[must_use]
    pub fn sector_count(&self) -> usize {
        self.sectors.len()
    }

    /// Reads and rebuilds the sector at `sector_idx`, counted from the
    /// start of the disc from 0.
    ///
    /// # Errors
    /// See [`read_sectors`](Self::read_sectors).
    pub fn get_sector_data(
        &mut self,
        sector_idx: u32,
    ) -> Result<[u8; SECTOR_LEN], SpriteShrinkCDError> {
        let mut sector = [[0; SECTOR_LEN]];
        self.read_sectors(sector_idx, &mut sector)?;
        let [sector] = sector;
        Ok(sector)
    }

    /// Reads and rebuilds `out.len()` sectors in order, from
    /// `first_sector`, counted from the start of the disc from 0.
    ///
    /// # Errors
    /// - `ReconstructionError::SectorOutOfRange` if the sectors run past
    ///   the end of the disc, before anything is read.
    /// - An error saying the archive's data for a sector is damaged or
    ///   missing, or `read_stored`'s error. The sectors before it have been
    ///   written to `out`.
    pub fn read_sectors(
        &mut self,
        first_sector: u32,
        out: &mut [[u8; SECTOR_LEN]],
    ) -> Result<(), SpriteShrinkCDError> {
        let in_range = (first_sector as usize)
            .checked_add(out.len())
            .is_some_and(|end| end <= self.sectors.len());
        if !in_range {
            return Err(ReconstructionError::SectorOutOfRange {
                first: first_sector,
                count: out.len(),
                total_sectors: self.sectors.len(),
            }
            .into());
        }
        let count = out.len();
        for (i, sector) in out.iter_mut().enumerate() {
            // A disc has far fewer than `u32::MAX` sectors.
            let sector_idx = u32::try_from(i)
                .ok()
                .and_then(|i| first_sector.checked_add(i))
                .ok_or(ReconstructionError::SectorOutOfRange {
                    first: first_sector,
                    count,
                    total_sectors: self.sectors.len(),
                })?;
            self.read_sector(sector_idx, sector)?;
        }
        Ok(())
    }

    fn read_sector(
        &mut self,
        sector_idx: u32,
        out: &mut [u8; SECTOR_LEN],
    ) -> Result<(), SpriteShrinkCDError> {
        let sector_idx_usize = sector_idx as usize;
        let info = *self.sectors.get(sector_idx_usize).ok_or(
            ReconstructionError::SectorOutOfRange {
                first: sector_idx,
                count: 1,
                total_sectors: self.sectors.len(),
            },
        )?;
        let sector_type = info.sector_type;
        // Every type's user data fits in a sector; `min` makes that plain.
        let user_len = usize::from(sector_type.data_size()).min(SECTOR_LEN);

        let mut sector_data = [0u8; SECTOR_LEN];
        match sector_type {
            SectorType::Audio | SectorType::PregapAudio => {
                return self.read_audio(sector_idx, out);
            }
            SectorType::Mode1
            | SectorType::Mode1Exception
            | SectorType::Mode2Form1
            | SectorType::Mode2Form1Exception
            | SectorType::Mode2Form2
            | SectorType::Mode2Form2Exception
            | SectorType::PregapMode1
            | SectorType::PregapMode1Exception
            | SectorType::PregapMode2
            | SectorType::PregapMode2Exception => {
                let (user_data, _) = sector_data.split_at_mut(user_len);
                self.read_user_data(sector_idx, info.stream_offset, user_data)?;
            }
            /*Archiving gives a sector a zeroed type only when every byte
            of it is zero, so it's rebuilt from zeros without reading the
            copy the archive stores. A sector of type `None` fails the
            rebuild below.*/
            SectorType::ZeroedAudio => {
                *out = [0; SECTOR_LEN];
                return Ok(());
            }
            SectorType::ZeroedMode1Data
            | SectorType::ZeroedMode2Data
            | SectorType::None => {}
        }

        /*Only the exception types store exception data, and few sectors
        have one, so the index is searched for those alone. `new` checked
        it's in sector order.*/
        let exceptions = &self.manifest.disc_exception_index;
        let exception = (sector_type.excep_size() > 0)
            .then(|| {
                exceptions
                    .binary_search_by_key(&sector_idx, |&(sector, _)| sector)
                    .ok()
            })
            .flatten()
            .and_then(|entry| exceptions.get(entry))
            .map(|&(_, excep_id)| {
                exception_data_for(
                    &self.indices.exception_index,
                    self.exception_blob,
                    excep_id,
                    sector_type.excep_size(),
                )
            })
            .transpose()?;

        let data_id =
            self.subheaders.get(sector_idx_usize).copied().flatten().ok_or(
                ReconstructionError::MissingSubheader(sector_idx_usize),
            )?;
        let metadata = subheader_for(self.subheader_table, data_id)?;

        *out = rebuild_sector_simd(
            sector_data.split_at(user_len).0,
            metadata,
            sector_type,
            frame_number(&self.manifest.lba_map, sector_idx),
            exception,
        )?;
        Ok(())
    }

    /// Fills `out` with the user data of `sector_idx`, which starts at
    /// `stream_offset` in the data stream.
    fn read_user_data(
        &mut self,
        sector_idx: u32,
        stream_offset: u64,
        out: &mut [u8],
    ) -> Result<(), SpriteShrinkCDError> {
        // The layout is borrowed from the manifest, not from `self`, so the
        // chunk cache can change while it's walked.
        let layout = &self.manifest.data_stream_layout;
        let mark = self
            .chunk_marks
            .partition_point(|&start| start <= stream_offset)
            .saturating_sub(1);
        let mut position = mark * CHUNK_MARK_STRIDE;
        let mut chunk_start = self.chunk_marks.get(mark).copied().unwrap_or(0);
        let mut offset = stream_offset;
        let mut rest = out;

        /*The data stream may end early or have a gap the layout doesn't
        cover. The sector then comes up short, and is refused rather than
        returned with zeros it never held.*/
        while !rest.is_empty() {
            let chunk = layout
                .get(position)
                .ok_or(ReconstructionError::MissingSectorData(sector_idx))?;
            let chunk_end =
                chunk_start.saturating_add(u64::from(chunk.uncomp_len));

            if chunk_end > offset {
                let data = self.chunk(chunk)?;
                // `offset` is in this chunk, so the skip is below its length.
                let skip =
                    usize::try_from(offset - chunk_start).unwrap_or(usize::MAX);
                let available = data.get(skip..).ok_or_else(|| {
                    ReconstructionError::InternalError(
                        "Data chunk too short for requested slice".into(),
                    )
                })?;
                let len = available.len().min(rest.len());
                let (now, later) = rest.split_at_mut(len);
                now.copy_from_slice(available.split_at(len).0);
                rest = later;
                offset += len as u64;
            }

            chunk_start = chunk_end;
            position += 1;
        }
        Ok(())
    }

    /// The decoded data of `chunk`, from the cache or read and decoded now.
    fn chunk(
        &mut self,
        chunk: &DataChunkLayout<H>,
    ) -> Result<&[u8], SpriteShrinkCDError> {
        /*The chunk just read is the likeliest, and it's at the back. A hit
        moves to the back, so the chunk evicted is the least recently used:
        one a game keeps returning to, such as a directory, stays.*/
        let cached = self.chunks.iter().rposition(|(hash, len, _)| {
            *hash == chunk.hash && *len == chunk.uncomp_len
        });
        if let Some(cached) = cached {
            if let Some(hit) = self.chunks.remove(cached) {
                self.chunks.push_back(hit);
            }
            return self
                .chunks
                .back()
                .map(|(_, _, data)| data.as_slice())
                .ok_or_else(|| {
                    ReconstructionError::InternalError(
                        "Cached chunk missing".into(),
                    )
                    .into()
                });
        }

        let compressed = read_by_hash(
            &self.indices.chunk_index,
            &chunk.hash,
            &self.read_stored,
        )?;
        let decompressor = match &mut self.decompressor {
            Some(decompressor) => decompressor,
            empty @ None => {
                empty.insert(ChunkDecompressor::new(self.dictionary)?)
            }
        };
        let data = decompressor.decompress_checked(
            &compressed,
            chunk.hash,
            chunk.uncomp_len as usize,
        )?;

        while self.chunks.len() >= CACHED_CHUNKS
            || (self.chunks.len() >= MIN_CACHED_CHUNKS
                && self.chunk_bytes + data.len() > CACHED_CHUNK_BYTES)
        {
            if let Some((_, _, evicted)) = self.chunks.pop_front() {
                self.chunk_bytes -= evicted.len();
            }
        }
        self.chunk_bytes += data.len();
        self.chunks.push_back((chunk.hash, chunk.uncomp_len, data));
        Ok(self.chunks.back().map_or(&[], |(_, _, data)| data.as_slice()))
    }

    /// Copies audio sector `sector_idx` out of its decoded block.
    fn read_audio(
        &mut self,
        sector_idx: u32,
        out: &mut [u8; SECTOR_LEN],
    ) -> Result<(), SpriteShrinkCDError> {
        let blocks = &self.manifest.audio_block_map;
        // `new` checked the blocks are in order and don't overlap.
        let block = blocks
            .partition_point(|block| block.start_sector <= sector_idx)
            .checked_sub(1)
            .and_then(|at| blocks.get(at))
            .filter(|block| {
                sector_idx - block.start_sector < block.sector_count
            })
            .ok_or(ReconstructionError::MissingSectorData(sector_idx))?;

        let cached =
            self.audio_block.as_ref().is_some_and(|(hash, count, _)| {
                *hash == block.content_hash && *count == block.sector_count
            });
        if !cached {
            let decoded =
                self.read_audio_block(block.content_hash, block.sector_count)?;
            self.audio_block =
                Some((block.content_hash, block.sector_count, decoded));
        }

        /*`new` checked a block holds at most `MAX_AUDIO_BLOCK_SECTORS`
        sectors, so this fits even a 32-bit `usize`.*/
        let start = (sector_idx - block.start_sector) as usize * SECTOR_LEN;
        let sector = self
            .audio_block
            .as_ref()
            .and_then(|(_, _, decoded)| decoded.get(start..start + SECTOR_LEN))
            .ok_or_else(|| {
                ReconstructionError::InternalError(
                    "Audio block too short for requested sector".into(),
                )
            })?;
        out.copy_from_slice(sector);
        Ok(())
    }

    /// Reads and decodes the audio block stored under `content_hash`, which
    /// holds `sector_count` sectors, and checks that it decodes to the PCM
    /// that hash was taken from. FLAC can decode some damage without an
    /// error.
    fn read_audio_block(
        &self,
        content_hash: H,
        sector_count: u32,
    ) -> Result<Vec<u8>, SpriteShrinkCDError> {
        let comp_data = read_by_hash(
            &self.indices.audio_block_index,
            &content_hash,
            &self.read_stored,
        )?;
        let block_len = audio_block_len(sector_count);
        let decomp = decompress_flac_block(&comp_data, block_len)?;
        /*Decoding stops at the block's length, but a shorter block, such as
        a track's last, can carry the right hash under a record that's too
        long.*/
        if decomp.len() != block_len {
            return Err(ReconstructionError::DataLengthMismatch {
                sector_type: "Audio block".into(),
                expected: block_len,
                actual: decomp.len(),
            }
            .into());
        }

        let actual = H::from_bytes_with_seed(&decomp);
        if actual != content_hash {
            return Err(ReconstructionError::AudioBlockHashMismatch {
                expected: content_hash.to_string(),
                actual: actual.to_string(),
            }
            .into());
        }
        Ok(decomp)
    }
}

/// Checks the manifest's tables the reader searches are in sector order,
/// and that the exception index lists only sectors of the disc's
/// `total_sectors`.
fn check_order<H>(
    manifest: &DiscManifest<H>,
    total_sectors: usize,
) -> Result<(), ReconstructionError> {
    let blocks_in_order =
        manifest.audio_block_map.windows(2).all(|pair| match pair {
            [block, next] => block
                .start_sector
                .checked_add(block.sector_count)
                .is_some_and(|end| end <= next.start_sector),
            _ => true,
        });
    if !blocks_in_order {
        return Err(ReconstructionError::UnorderedIndex("audio block map"));
    }
    if !manifest.lba_map.is_sorted_by_key(|&(start, _)| start) {
        return Err(ReconstructionError::UnorderedIndex("LBA map"));
    }
    let exceptions = &manifest.disc_exception_index;
    if !exceptions
        .windows(2)
        .all(|pair| matches!(pair, [(sector, _), (next, _)] if sector < next))
    {
        return Err(ReconstructionError::UnorderedIndex("exception index"));
    }
    // In order, so the last entry has the highest sector.
    if let Some(&(sector, _)) = exceptions.last()
        && sector as usize >= total_sectors
    {
        return Err(ReconstructionError::ExceptionSectorOutOfRange {
            sector,
            total_sectors,
        });
    }
    Ok(())
}

/// The data stream offset of every `CHUNK_MARK_STRIDE`th chunk in `layout`.
fn chunk_marks<H>(layout: &[DataChunkLayout<H>]) -> Vec<u64> {
    let mut marks =
        Vec::with_capacity(layout.len().div_ceil(CHUNK_MARK_STRIDE));
    let mut offset = 0u64;
    for (position, chunk) in layout.iter().enumerate() {
        if position % CHUNK_MARK_STRIDE == 0 {
            marks.push(offset);
        }
        /*A disc's data stream is under 2 GB, so only a damaged layout gets
        near the limit, and offsets past any sector's don't matter.*/
        offset = offset.saturating_add(u64::from(chunk.uncomp_len));
    }
    marks
}

/// The frame number the header of `sector_idx` holds: its index plus the
/// offset of the last `lba_map` entry starting at or before it, or of the
/// first entry for a sector before them all. `MsfOffsets` gives the same
/// numbers walking the disc in order.
fn frame_number(lba_map: &[(u32, u32)], sector_idx: u32) -> u32 {
    let offset = lba_map
        .partition_point(|&(start, _)| start <= sector_idx)
        .checked_sub(1)
        .and_then(|entry| lba_map.get(entry))
        .or(lba_map.first())
        .map_or(0, |&(_, offset)| offset);
    sector_idx.saturating_add(offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        manifest_check::ManifestError,
        lib_structs::{ContentBlock, RleSectorMap},
        reconstruction::MsfOffsets,
    };

    #[test]
    fn frame_numbers_match_a_walk_in_order() {
        for lba_map in [
            vec![],
            vec![(10, 150)],
            vec![(0, 150), (100, 250), (100, 300), (200, 1000)],
        ] {
            let mut walk = MsfOffsets::new(&lba_map);
            for sector in 0..300 {
                assert_eq!(
                    frame_number(&lba_map, sector),
                    walk.sector_num(sector),
                    "sector {sector} of {lba_map:?}"
                );
            }
        }
    }

    fn block(start_sector: u32, sector_count: u32) -> ContentBlock<u64> {
        ContentBlock {
            start_sector,
            sector_count,
            content_hash: 0,
            sector_type: SectorType::Audio,
        }
    }

    #[test]
    fn tables_out_of_order_are_refused() {
        let manifest = DiscManifest {
            files: crate::lib_structs::one_file(100),
            lba_map: vec![(0, 150), (50, 150)],
            rle_sector_map: RleSectorMap {
                runs: vec![(100, SectorType::Audio)],
            },
            audio_block_map: vec![block(0, 16), block(16, 16)],
            data_stream_layout: Vec::new(),
            subheader_index: Vec::new(),
            disc_exception_index: Vec::new(),
            integrity_hash: 0,
        };
        check_order(&manifest, 100).unwrap();

        for (audio_block_map, lba_map, table) in [
            (
                vec![block(0, 16), block(15, 16)],
                manifest.lba_map.clone(),
                "audio block map",
            ),
            (
                vec![block(16, 16), block(0, 16)],
                manifest.lba_map.clone(),
                "audio block map",
            ),
            (
                vec![block(u32::MAX, 2), block(0, 1)],
                manifest.lba_map.clone(),
                "audio block map",
            ),
            (
                manifest.audio_block_map.clone(),
                vec![(50, 150), (0, 150)],
                "LBA map",
            ),
        ] {
            let unordered =
                DiscManifest { lba_map, audio_block_map, ..manifest.clone() };
            assert!(
                matches!(check_order(&unordered, 100), Err(ReconstructionError::UnorderedIndex(t)) if t == table),
                "{table}"
            );
        }

        for exceptions in [vec![(5, 0), (3, 1)], vec![(3, 0), (3, 1)]] {
            let unordered = DiscManifest {
                disc_exception_index: exceptions,
                ..manifest.clone()
            };
            assert!(matches!(
                check_order(&unordered, 100),
                Err(ReconstructionError::UnorderedIndex("exception index"))
            ));
        }
        let past_the_end = DiscManifest {
            disc_exception_index: vec![(3, 0), (100, 1)],
            ..manifest
        };
        assert!(matches!(
            check_order(&past_the_end, 100),
            Err(ReconstructionError::ExceptionSectorOutOfRange {
                sector: 100,
                total_sectors: 100
            })
        ));
    }

    /// A manifest built or decoded without `parse_ssmd_prefix` is checked
    /// before its sector count is allocated.
    #[test]
    fn a_manifest_with_more_sectors_than_a_disc_is_refused() {
        let manifest = DiscManifest::<u64> {
            files: crate::lib_structs::one_file(u32::MAX),
            lba_map: Vec::new(),
            rle_sector_map: RleSectorMap {
                runs: vec![(u32::MAX, SectorType::Mode1)],
            },
            audio_block_map: Vec::new(),
            data_stream_layout: Vec::new(),
            subheader_index: Vec::new(),
            disc_exception_index: Vec::new(),
            integrity_hash: 0,
        };
        let indices = SSMDIndices {
            chunk_index: sprite_shrink::ChunkMap::default(),
            audio_block_index: sprite_shrink::ChunkMap::default(),
            exception_index: Vec::new(),
        };
        let read_stored = |_| Ok::<_, std::io::Error>(Vec::new());
        assert!(matches!(
            DiscReconstructor::new(
                &manifest,
                &indices,
                &[],
                read_stored,
                &[],
                &[]
            ),
            Err(SpriteShrinkCDError::Reconstruction(
                ReconstructionError::Manifest(
                    ManifestError::TooManySectors { .. }
                )
            ))
        ));
    }

    /// Two chunks too large to fit the byte limit together. A sector split
    /// across them used to evict the first to keep the second, and so
    /// decoded both again on every read.
    #[test]
    fn a_sector_split_across_two_large_chunks_is_decoded_once() {
        const CHUNK_LEN: u32 = 600_000;
        let mut stored = Vec::new();
        let mut indices = SSMDIndices {
            chunk_index: sprite_shrink::ChunkMap::default(),
            audio_block_index: sprite_shrink::ChunkMap::default(),
            exception_index: Vec::new(),
        };
        let mut data_stream_layout = Vec::new();
        for fill in [1_u8, 2] {
            let data = vec![fill; CHUNK_LEN as usize];
            let hash = u64::from_bytes_with_seed(&data);
            let compressed = zstd::bulk::compress(&data, 3).unwrap();
            indices.chunk_index.insert(
                hash,
                ChunkLocation {
                    offset: stored.len() as u64,
                    compressed_length: u32::try_from(compressed.len()).unwrap(),
                },
            );
            stored.extend_from_slice(&compressed);
            data_stream_layout
                .push(DataChunkLayout { hash, uncomp_len: CHUNK_LEN });
        }
        let manifest = DiscManifest {
            files: crate::lib_structs::one_file(0),
            lba_map: Vec::new(),
            rle_sector_map: RleSectorMap { runs: Vec::new() },
            audio_block_map: Vec::new(),
            data_stream_layout,
            subheader_index: Vec::new(),
            disc_exception_index: Vec::new(),
            integrity_hash: 0,
        };
        let reads = std::cell::Cell::new(0);
        let read_stored = |location: ChunkLocation| {
            reads.set(reads.get() + 1);
            let start = usize::try_from(location.offset).unwrap();
            Ok::<_, std::io::Error>(
                stored[start..start + location.compressed_length as usize]
                    .to_vec(),
            )
        };
        let mut reader = DiscReconstructor::new(
            &manifest,
            &indices,
            &[],
            read_stored,
            &[],
            &[],
        )
        .unwrap();

        let mut user_data = [0; 2048];
        for _ in 0..2 {
            reader
                .read_user_data(0, u64::from(CHUNK_LEN) - 1000, &mut user_data)
                .unwrap();
            assert_eq!((user_data[999], user_data[1000]), (1, 2));
        }
        assert_eq!(reads.get(), 2);
    }
}
