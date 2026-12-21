//! Defines the core data structures used throughout the sprite-shrink library.
//!
//! This module contains all fundamental structs that represent the various
//! components of a sprite-shrink archive. These structures are used for
//! everything from in-memory representation of files to the final
//! serialized format on disk. They are designed to be efficient for both
//! compression and extraction operations.

use std::{
    collections::HashMap,
    hash::{BuildHasher, Hasher},
    mem,
};

use bitcode::{Decode, Encode};
use bytemuck::{Pod, Zeroable};

use crate::{
    MAGIC_NUMBER, SUPPORTED_VERSION,
    lib_error_handling::SpriteShrinkError,
    parsing::{CheckedManifest, ParsingError},
    processing::Hashable,
    serialization::SerializationError,
};

pub const SSMC_UID: u16 = 0x0000;

/// The `algorithm` value in [`FileHeader`] for archives whose data is
/// compressed with zstd.
pub const ALGORITHM_ZSTD: u16 = 98;

/// The `hash_type` value in [`FileHeader`] for archives whose chunks are
/// identified by 64-bit xxHash3 hashes (`u64`).
pub const HASH_TYPE_XXH3_64: u8 = 1;

/// The `hash_type` value in [`FileHeader`] for archives whose chunks are
/// identified by 128-bit xxHash3 hashes (`u128`).
pub const HASH_TYPE_XXH3_128: u8 = 2;

/// A hash type this version can read and write, as recorded in the
/// [`FileHeader`] `hash_type` byte.
///
/// The header keeps the raw `u8`: a corrupt archive or a C host can put any
/// value there, which an enum field can't hold. Use `HashType::try_from` to
/// check it. A new variant must also be added to [`HashType::ALL`], which
/// the checks and error messages are built from.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashType {
    /// 64-bit xxHash3, for `u64` chunk hashes.
    Xxh3_64 = HASH_TYPE_XXH3_64,
    /// 128-bit xxHash3, for `u128` chunk hashes.
    Xxh3_128 = HASH_TYPE_XXH3_128,
}

impl HashType {
    /// Every supported hash type, in ID order.
    pub const ALL: [Self; 2] = [Self::Xxh3_64, Self::Xxh3_128];

    /// The value stored in the header's `hash_type` byte.
    #[must_use]
    pub const fn id(self) -> u8 {
        self as u8
    }

    /// The hash's name, for messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Xxh3_64 => "xxh3_64",
            Self::Xxh3_128 => "xxh3_128",
        }
    }
}

/// Checks a header `hash_type` byte.
///
/// # Errors
///
/// Returns `ParsingError::UnsupportedHashType` if `id` isn't the ID of any
/// [`HashType`].
impl TryFrom<u8> for HashType {
    type Error = SpriteShrinkError;

    fn try_from(id: u8) -> Result<Self, Self::Error> {
        Self::ALL
            .into_iter()
            .find(|hash_type| hash_type.id() == id)
            .ok_or_else(|| ParsingError::UnsupportedHashType(id).into())
    }
}

/// A map keyed by chunk hash, using [`ChunkHasher`].
pub type ChunkMap<K, V> = HashMap<K, V, ChunkHasher>;

/// The hasher for maps keyed by chunk hash, such as [`ChunkMap`].
///
/// Chunk hashes are already xxh3 output, so the standard library's `SipHash`
/// does far more work than they need. This uses foldhash, which mixes a
/// 64- or 128-bit key with secret seeds in one multiply.
///
/// The keys of an index read from an archive are chosen by whoever made
/// it, so passing them through unhashed would let a crafted archive put
/// every key in one bucket and make parsing take quadratic time. The seeds
/// are random per process (from address space layout, the time and an
/// allocator address) and differ per map, so an archive can't be built to
/// collide. Iteration order differs from run to run, as with the standard
/// library's hasher; lookups don't.
#[derive(Clone, Debug, Default)]
pub struct ChunkHasher(foldhash::fast::RandomState);

impl BuildHasher for ChunkHasher {
    type Hasher = ChunkHashState;

    #[inline]
    fn build_hasher(&self) -> ChunkHashState {
        ChunkHashState(self.0.build_hasher())
    }
}

/// The state [`ChunkHasher`] hashes one key with. Every `write` method
/// passes through, so a `u64` or `u128` key takes foldhash's one-multiply
/// path.
#[derive(Clone)]
pub struct ChunkHashState(foldhash::fast::FoldHasher<'static>);

impl Hasher for ChunkHashState {
    #[inline]
    fn finish(&self) -> u64 {
        self.0.finish()
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0.write(bytes);
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0.write_u8(i);
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.0.write_u16(i);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0.write_u32(i);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0.write_u64(i);
    }

    #[inline]
    fn write_u128(&mut self, i: u128) {
        self.0.write_u128(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0.write_usize(i);
    }
}

impl std::fmt::Debug for ChunkHashState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkHashState").finish_non_exhaustive()
    }
}

/// Represents the location of a data chunk within the archive.
///
/// This struct is used to pinpoint the exact position and size of a
/// compressed data chunk in the final archive file. It contains the
/// starting offset and the total length of the chunk in bytes. An index
/// of these structs is used during extraction to quickly find data.
///
/// # Fields
///
/// * `offset`: The starting position of the chunk in bytes, relative
///   to the beginning of the archive's data section.
/// * `compressed_length`: The size of the compressed chunk in bytes.
#[derive(Clone, Copy, Debug, Decode, Encode)]
pub struct ChunkLocation {
    pub offset: u64,
    pub compressed_length: u32,
}

/// The compressed sections that [`ArchiveBuilder::build`] produces, ready to
/// be placed in an archive's metadata prefix.
///
/// The compressed chunk data isn't included: `build` hands it to the
/// caller's write callback as it's produced.
///
/// # Fields
///
/// * `dictionary`: The zstd dictionary the chunks were compressed with.
///   Empty when no dictionary could be trained from the input.
/// * `dictionary_size`: The length of `dictionary` in bytes.
/// * `enc_chunk_index`: The bitcode-encoded chunk index, mapping each chunk
///   hash to its location in the compressed data.
/// * `enc_chunk_index_size`: The length of `enc_chunk_index` in bytes.
///
/// [`ArchiveBuilder::build`]: crate::ArchiveBuilder::build
#[derive(Clone, Debug)]
pub struct CompressionResult {
    pub dictionary: Vec<u8>,
    pub dictionary_size: u64,
    pub enc_chunk_index: Vec<u8>,
    pub enc_chunk_index_size: u64,
}

/// Defines the header structure for an archive file.
///
/// This struct represents the first block of data in an archive. It acts
/// as a primary index, providing metadata required to parse the rest of
/// the file. It includes a magic number, version, and the offsets and
/// lengths of all major data sections, such as the file manifest, chunk
/// index, and compressed data.
///
/// # Fields
///
/// * `magic_num`: A 4-byte array to identify the file as a valid archive.
/// * `file_version`: The version number of the archive format.
/// * `file_count`: The total number of files stored in the archive.
/// * `algorithm`: Numerical value representing the compression used on the
///   compressed data.
/// * `hash_type`: Numerical value representing the hash type used when
///   the data was hashed: [`HASH_TYPE_XXH3_64`] or [`HASH_TYPE_XXH3_128`].
/// * `_pad1`: Empty data padding to keep data aligned. Must be zero.
/// * `pub format_id`: Field for specifying the ID of the format specific
///   comrpession that was used for making the archive.
/// * `_pad2`: Empty data padding to keep data aligned. Must be zeros.
/// * `man_offset`: The byte offset where the file manifest begins.
/// * `man_length`: The total length of the file manifest in bytes.
/// * `dict_offset`: The starting offset of the compression dictionary.
/// * `dict_length`: The total length of the dictionary in bytes.
/// * `chunk_index_offset`: The byte offset for the chunk index.
/// * `chunk_index_length`: The total length of the chunk index.
/// * `data_offset`: The starting offset of the compressed file data.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileHeader {
    pub magic_num: [u8; 8],
    pub file_version: u32,
    pub file_count: u32,
    pub algorithm: u16,
    pub hash_type: u8,
    #[expect(
        clippy::pub_underscore_fields,
        reason = "padding in the on-disk layout; public so the header can be \
                  built as a struct literal, and renaming it breaks callers"
    )]
    pub _pad1: u8,
    pub format_id: u16,
    #[expect(
        clippy::pub_underscore_fields,
        reason = "padding in the on-disk layout; public so the header can be \
                  built as a struct literal, and renaming it breaks callers"
    )]
    pub _pad2: [u8; 2],
    pub enc_toc_offset: u32,
    pub enc_toc_length: u32,
    pub format_data_offset: u32,
}

/// [`FileHeader`] as it's stored: the same fields, every integer
/// little-endian. A type of its own, so the public one doesn't implement
/// `bytemuck`'s traits, which would let a caller skip the byte order.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct StoredHeader {
    magic_num: [u8; 8],
    file_version: u32,
    file_count: u32,
    algorithm: u16,
    hash_type: u8,
    _pad1: u8,
    format_id: u16,
    _pad2: [u8; 2],
    enc_toc_offset: u32,
    enc_toc_length: u32,
    format_data_offset: u32,
}

impl FileHeader {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the header is 36 bytes; `TryFrom` can't be used in a const"
    )]
    pub const HEADER_SIZE: u32 = mem::size_of::<FileHeader>() as u32;

    /// Builds the header for an archive of `file_count` files whose encoded
    /// table of contents is `enc_toc_length` bytes. The TOC directly follows
    /// the header, and the format data directly follows the TOC.
    ///
    /// The counts are taken as `usize`, the lengths of the caller's buffers,
    /// so the checks against the header's 32-bit fields happen here.
    ///
    /// # Errors
    ///
    /// Returns `ParsingError::UnsupportedHashType` if `hash_type` isn't a
    /// [`HashType`] ID, since no reader would accept the archive.
    ///
    /// Returns `SerializationError::ArchiveTooLarge` if `file_count` doesn't
    /// fit in a `u32`, or the format data offset,
    /// `HEADER_SIZE + enc_toc_length`, doesn't.
    pub fn build_file_header(
        file_count: usize,
        algorithm_code: u16,
        hash_type: u8,
        format_id: u16,
        enc_toc_length: usize,
    ) -> Result<FileHeader, SpriteShrinkError> {
        HashType::try_from(hash_type)?;

        let file_count = u32::try_from(file_count).ok().ok_or_else(|| {
            SerializationError::ArchiveTooLarge(format!("{file_count} files"))
        })?;

        let toc_too_large = || {
            SerializationError::ArchiveTooLarge(format!(
                "the table of contents is {enc_toc_length} bytes"
            ))
        };
        let enc_toc_length =
            u32::try_from(enc_toc_length).ok().ok_or_else(toc_too_large)?;
        let format_data_offset = Self::HEADER_SIZE
            .checked_add(enc_toc_length)
            .ok_or_else(toc_too_large)?;

        Ok(FileHeader {
            magic_num: MAGIC_NUMBER,
            file_version: SUPPORTED_VERSION,
            file_count,
            algorithm: algorithm_code,
            hash_type,
            _pad1: 0,
            format_id,
            _pad2: [0, 0],
            enc_toc_offset: Self::HEADER_SIZE,
            enc_toc_length,
            format_data_offset,
        })
    }

    /// Checks that the archive's chunk hashes are `H`.
    ///
    /// # Errors
    ///
    /// `SpriteShrinkError::Parsing` if they're of another type, or one this
    /// library doesn't know.
    pub fn check_hash_type<H: Hashable>(
        &self,
    ) -> Result<(), SpriteShrinkError> {
        let archive = HashType::try_from(self.hash_type)?;
        if archive != H::HASH_TYPE {
            return Err(ParsingError::HashTypeMismatch {
                archive,
                asked: H::HASH_TYPE,
            }
            .into());
        }
        Ok(())
    }

    /// Returns the header as it's stored in an archive: the fields in
    /// declaration order, with every multi-byte integer little-endian
    /// whatever the host's byte order. The padding bytes are always written
    /// as zero.
    #[must_use]
    pub fn to_le_bytes(&self) -> [u8; size_of::<Self>()] {
        bytemuck::cast(StoredHeader {
            magic_num: self.magic_num,
            file_version: self.file_version.to_le(),
            file_count: self.file_count.to_le(),
            algorithm: self.algorithm.to_le(),
            hash_type: self.hash_type,
            _pad1: 0,
            format_id: self.format_id.to_le(),
            _pad2: [0; 2],
            enc_toc_offset: self.enc_toc_offset.to_le(),
            enc_toc_length: self.enc_toc_length.to_le(),
            format_data_offset: self.format_data_offset.to_le(),
        })
    }

    /// Reads a header written by [`FileHeader::to_le_bytes`]. The bytes are
    /// copied, so `bytes` needs no particular alignment.
    ///
    /// This only converts the bytes, and ignores the padding.
    /// [`parse_file_header`] also checks the magic number and version.
    ///
    /// [`parse_file_header`]: crate::parse_file_header
    #[must_use]
    pub fn from_le_bytes(bytes: &[u8; size_of::<Self>()]) -> Self {
        let raw: StoredHeader = bytemuck::cast(*bytes);
        FileHeader {
            magic_num: raw.magic_num,
            file_version: u32::from_le(raw.file_version),
            file_count: u32::from_le(raw.file_count),
            algorithm: u16::from_le(raw.algorithm),
            hash_type: raw.hash_type,
            _pad1: 0,
            format_id: u16::from_le(raw.format_id),
            _pad2: [0; 2],
            enc_toc_offset: u32::from_le(raw.enc_toc_offset),
            enc_toc_length: u32::from_le(raw.enc_toc_length),
            format_data_offset: u32::from_le(raw.format_data_offset),
        }
    }
}

/// Describes the structure of a single file within the archive.
///
/// This struct holds all metadata needed to reconstruct a file from its
/// constituent data chunks. It includes the original filename, a count
/// of how many chunks the file is made of, and a vector of `SSAChunkMeta`
/// structs. Each of these contains the hash needed to locate the chunk's
/// data within the main archive.
///
/// # Fields
///
/// * `filename`: The original name of the file.
/// * `chunk_count`: The total number of chunks that make up the file.
/// * `chunk_metadata`: A vector of metadata for each chunk, sorted in
///   the order needed for reconstruction.
#[derive(Clone, Debug, Decode, Encode)]
pub struct FileManifestParent<H> {
    pub chunk_count: u64,
    pub chunk_metadata: Vec<SSAChunkMeta<H>>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileRegion {
    pub offset: u64,
    pub length: u64,
}

impl FileRegion {
    /// The offset, then the length, as format data stores them: both
    /// little-endian.
    #[must_use]
    pub fn to_le_bytes(self) -> [u8; size_of::<Self>()] {
        bytemuck::cast([self.offset.to_le_bytes(), self.length.to_le_bytes()])
    }

    /// Reads a region written by [`FileRegion::to_le_bytes`].
    #[must_use]
    pub fn from_le_bytes(bytes: [u8; size_of::<Self>()]) -> Self {
        let [offset, length]: [[u8; 8]; 2] = bytemuck::cast(bytes);
        Self {
            offset: u64::from_le_bytes(offset),
            length: u64::from_le_bytes(length),
        }
    }

    /// The furthest end of `regions`, the metadata sections of an archive
    /// whose stored data starts at `data_start`. 0 for no regions.
    ///
    /// # Errors
    ///
    /// `ParsingError::SectionOutOfBounds` if a region's end doesn't fit in
    /// a `u64` or is past `data_start`: the metadata comes before the data.
    pub fn metadata_end(
        regions: &[Self],
        data_start: u64,
    ) -> Result<u64, SpriteShrinkError> {
        let end = regions
            .iter()
            .try_fold(0, |end, region| {
                Some(end.max(region.offset.checked_add(region.length)?))
            })
            .ok_or_else(|| {
                ParsingError::SectionOutOfBounds(
            "A metadata section ends past the largest possible file size."
                .to_string()
        )
            })?;
        if end > data_start {
            return Err(ParsingError::SectionOutOfBounds(format!(
                "The metadata ends at {end}, past the start of the stored \
                data at {data_start}."
            ))
            .into());
        }
        Ok(end)
    }

    /// Returns the bytes this region covers in `bytes`, which must start at
    /// the beginning of the archive. `section` names the region in the
    /// error message.
    ///
    /// # Errors
    ///
    /// Returns `ParsingError::SectionOutOfBounds` if the region ends past
    /// the end of `bytes`, or its end doesn't fit in a `u64`.
    pub fn bytes_in<'a>(
        &self,
        bytes: &'a [u8],
        section: &str,
    ) -> Result<&'a [u8], SpriteShrinkError> {
        let range = self.offset.checked_add(self.length).and_then(|end| {
            Some(
                usize::try_from(self.offset).ok()?
                    ..usize::try_from(end).ok()?,
            )
        });

        range.and_then(|range| bytes.get(range)).ok_or_else(|| {
            ParsingError::SectionOutOfBounds(format!(
                "The {section} at offset {} with length {} doesn't fit in \
                {} bytes.",
                self.offset,
                self.length,
                bytes.len()
            ))
            .into()
        })
    }
}

/// The metadata of an SSMC archive, read from its prefix by
/// [`parse_ssmc_prefix`].
///
/// [`parse_ssmc_prefix`]: crate::parse_ssmc_prefix
#[derive(Clone, Debug)]
pub struct ParsedSSMC<H> {
    pub header: FileHeader,
    pub format_data: SSMCFormatData,
    pub toc: Vec<SSMCTocEntry>,
    /// One per file, in table of contents order, each checked to describe
    /// its file.
    pub manifests: Vec<CheckedManifest<H>>,
    pub dictionary: Vec<u8>,
    /// Where each chunk is stored. Unlike the encoded index, each `offset`
    /// is a position in the archive file, so a host can seek straight to
    /// it.
    pub chunk_index: ChunkMap<H, ChunkLocation>,
}

/// Represents the state of a long-running operation in the library.
///
/// This enum is used with a callback function to report the progress of
/// time-consuming tasks, such as compression or dictionary creation. It
/// allows the calling application to provide detailed feedback to the user.
///
/// # Variants
///
/// * `GeneratingDictionary` - Indicates that the compression dictionary
///   generation process has started.
/// * `DictionaryDone` - Signals that the dictionary has been successfully
///   created.
/// * `Compressing` - Reports that the data chunk compression phase has
///   begun. It includes the total number of chunks to be processed.
/// * `ChunkCompressed` - Sent after each individual data chunk is
///   compressed. This is useful for incrementing a progress bar.
/// * `Finalizing` - Indicates that the final archive assembly is in
///   progress.
#[derive(Debug, Clone)]
pub enum Progress {
    /// Dictionary generation has started.
    GeneratingDictionary,
    /// Dictionary generation is complete.
    DictionaryDone,
    /// Compression has started, reports total chunks to compress.
    Compressing { total_chunks: u64 },
    /// Reports that a single chunk has been compressed.
    ChunkCompressed,
    /// Finalizing the archive file.
    Finalizing,
}

/// Metadata describing a single chunk that must be read for a seek request.
///
/// `SeekMetadata` is produced by [`CheckedManifest::seek_chunks`]. It
/// contains the hash of the required chunk together with the byte range
/// (relative to the start of that chunk) that should be copied after the
/// chunk has been decompressed.
///
/// The `start_offset` is inclusive and the `end_offset` is exclusive,
/// mirroring the semantics used throughout the library for slice ranges.
///
/// # Fields
/// * `hash`: The unique identifier for the data chunk.
/// * `start_offset`:  Inclusive start offset within the chunk where the
///   requested data begins.
/// * `end_offset`: Exclusive end offset within the chunk where the needed data
///   ends.
///
/// # Type parameters
///
/// * `H` – The hash type used by the archive (e.g. `u64` or `u128`). It must
///   implement the traits required by the surrounding APIs (`Copy`, `Eq`,
///   etc.).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeekMetadata<H> {
    pub hash: H,
    pub start_offset: u64,
    pub end_offset: u64,
}

/// Implementation of helper method for [`SeekMetadata`].
///
/// This `impl` provides a convenient constructor that creates a
/// fully‑initialized `SeekMetadata` value in a single call. Using the
/// constructor makes call‑sites clearer and avoids having to repeat the
/// field names each time a new instance is needed.
///
/// # Type parameter
///
/// * `H` – The hash type used by the archive (e.g. `u64`, `u128`). The type is
///   generic so the same struct can be used with any hash algorithm that the
///   library supports.
impl<H> SeekMetadata<H> {
    pub fn new(hash: H, start_offset: u64, end_offset: u64) -> Self {
        Self { hash, start_offset, end_offset }
    }
}

/// Holds all data produced by a single *uncompressed* serialization pass.
/// The three fields together constitute the complete description of an
/// archive before the actual byte payload is written.
///
/// # Type Parameters
/// * `H` – The hash type used to identify a chunk. It must implement
///   `Copy`, `Ord`, `Eq`, `Hash` and `Display`.
///
/// # Fields
/// * `ser_file_manifest` – A vector of `FileManifestParent<H>` records, one
///   per file in the archive. The vector is sorted by filename and each
///   file’s `chunk_metadata` slice is sorted by the original byte offset,
///   making it easy to rebuild files during extraction.
/// * `sorted_hashes` – Every unique chunk hash, in the order
///   [`chunk_layout_order`] gives. The compression step writes the chunks
///   in this order.
///
/// [`chunk_layout_order`]: crate::chunk_layout_order
#[derive(Debug)]
pub struct SerializedData<H> {
    pub ser_file_manifest: Vec<FileManifestParent<H>>,
    pub archive_toc: Vec<SSMCTocEntry>,
    pub sorted_hashes: Vec<H>,
}

/// Implements a `Default` value for `SerializedData<H>`.
///
/// This implementation allows callers to create an empty `SerializedData`
/// instance without having to manually initialise each field. The generic type
/// `H` represents the hash type used throughout the archive and does not need
/// to implement `Default` because the default instance only contains empty
/// collections.
///
/// # Fields
/// * `ser_file_manifest`: an empty `Vec<FileManifestParent<H>>`.
///   This will later hold a sorted list of file manifests needed to
///   reconstruct a file.
/// * `sorted_hashes`: an empty `Vec<H>`.
///   This vector will be populated with all unique chunk hashes in a
///   deterministic order.
impl<H> Default for SerializedData<H> {
    fn default() -> Self {
        SerializedData {
            ser_file_manifest: Vec::new(),
            archive_toc: Vec::new(),
            sorted_hashes: Vec::new(),
        }
    }
}

/// Contains metadata for a single chunk in a file's manifest.
///
/// This struct stores essential information used to identify and place a
/// data chunk during file reconstruction. It holds the unique hash of
/// the chunk, which is used to look up its compressed data, and the
/// chunk's original offset and length within the uncompressed file.
///
/// # Fields
///
/// * `hash`: The unique identifier for the data chunk.
/// * `offset`: The starting position of this chunk in bytes within the
///   original, uncompressed file.
/// * `length`: The size of the chunk in bytes.
#[derive(Clone, Copy, Debug, Decode, Encode)]
pub struct SSAChunkMeta<H> {
    pub hash: H,
    pub offset: u64,
    pub length: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SSMCFormatData {
    pub enc_manifest: FileRegion,
    pub data_dictionary: FileRegion,
    pub enc_chunk_index: FileRegion,
    pub data_offset: u64,
}

/// [`SSMCFormatData`] as it's stored, for the reason `StoredHeader` gives.
/// Each region is its offset, then its length.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct StoredFormatData {
    enc_manifest: [u8; size_of::<FileRegion>()],
    data_dictionary: [u8; size_of::<FileRegion>()],
    enc_chunk_index: [u8; size_of::<FileRegion>()],
    data_offset: [u8; 8],
}

impl SSMCFormatData {
    pub const SIZE: u64 = mem::size_of::<SSMCFormatData>() as u64;

    #[must_use]
    pub fn build_format_data(
        format_data_offset: usize,
        enc_man_length: usize,
        data_dict_length: u64,
        enc_chunk_idx_length: u64,
    ) -> Self {
        let enc_man_offset = format_data_offset as u64 + Self::SIZE;
        let data_dict_offset = enc_man_offset + enc_man_length as u64;
        let enc_chunk_idx_offset = data_dict_offset + data_dict_length;
        let data_offset = enc_chunk_idx_offset + enc_chunk_idx_length;

        SSMCFormatData {
            enc_manifest: FileRegion {
                offset: enc_man_offset,
                length: enc_man_length as u64,
            },
            data_dictionary: FileRegion {
                offset: data_dict_offset,
                length: data_dict_length,
            },
            enc_chunk_index: FileRegion {
                offset: enc_chunk_idx_offset,
                length: enc_chunk_idx_length,
            },
            data_offset,
        }
    }

    /// Where the archive's metadata ends and the compressed data begins.
    /// Every byte before this offset is part of the prefix that
    /// [`build_ssmc_prefix`] returns, so a host that reads this far has
    /// everything it needs to locate any chunk.
    ///
    /// [`build_ssmc_prefix`]: crate::build_ssmc_prefix
    #[must_use]
    pub fn metadata_prefix_end(&self) -> u64 {
        self.data_offset
    }

    /// How much of the archive a reader loads to open it: the furthest end
    /// of the sections [`parse_ssmc_prefix`] reads (the header, the table
    /// of contents `header` records, the format data, the manifest, the
    /// dictionary and the chunk index).
    ///
    /// The writer puts the data straight after these, so this equals
    /// [`Self::metadata_prefix_end`] for an archive it wrote. Readers use
    /// this instead, so a damaged `data_offset` can't make them load the
    /// whole archive. Every section must end by `data_offset`, so one
    /// damaged section length or offset is refused here, before anything
    /// is read. A length and `data_offset` damaged to match still pass, and
    /// the read is then bounded only by the archive's size.
    ///
    /// # Errors
    ///
    /// `ParsingError::SectionOutOfBounds` if a section's end doesn't fit in
    /// a `u64` or is past `data_offset`.
    ///
    /// [`parse_ssmc_prefix`]: crate::parse_ssmc_prefix
    pub fn metadata_end(
        &self,
        header: &FileHeader,
    ) -> Result<u64, SpriteShrinkError> {
        FileRegion::metadata_end(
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
                self.enc_manifest,
                self.data_dictionary,
                self.enc_chunk_index,
            ],
            self.data_offset,
        )
    }

    /// Returns the format data as it's stored in an archive, with every
    /// integer little-endian whatever the host's byte order.
    #[must_use]
    pub fn to_le_bytes(&self) -> [u8; size_of::<Self>()] {
        bytemuck::cast(StoredFormatData {
            enc_manifest: self.enc_manifest.to_le_bytes(),
            data_dictionary: self.data_dictionary.to_le_bytes(),
            enc_chunk_index: self.enc_chunk_index.to_le_bytes(),
            data_offset: self.data_offset.to_le_bytes(),
        })
    }

    /// Reads format data written by [`SSMCFormatData::to_le_bytes`]. The
    /// bytes are copied, so `bytes` needs no particular alignment.
    #[must_use]
    pub fn from_le_bytes(bytes: &[u8; size_of::<Self>()]) -> Self {
        let raw: StoredFormatData = bytemuck::cast(*bytes);
        SSMCFormatData {
            enc_manifest: FileRegion::from_le_bytes(raw.enc_manifest),
            data_dictionary: FileRegion::from_le_bytes(raw.data_dictionary),
            enc_chunk_index: FileRegion::from_le_bytes(raw.enc_chunk_index),
            data_offset: u64::from_le_bytes(raw.data_offset),
        }
    }
}

#[derive(Decode, Encode, Debug, Clone, PartialEq, Eq)]
pub struct SSMCTocEntry {
    pub filename: String,
    pub uncompressed_size: u64,
}
