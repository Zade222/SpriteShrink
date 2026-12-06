//! Manages the serialization of archive data and metadata.
//!
//! This module provides the functions needed to convert in-memory data
//! structures into a binary format suitable for writing to a final
//! archive file. It handles the serialization of the file manifest, the
//! chunk index, and the compressed data store, ensuring all components
//! are correctly ordered and formatted.

use std::cmp::Reverse;

use bitcode::{Encode, encode};
use dashmap::DashMap;
use thiserror::Error;

use crate::lib_error_handling::SpriteShrinkError;
use crate::parsing::check_entry_name;
use crate::lib_structs::{
    ALGORITHM_ZSTD, SSMC_UID,
    ChunkMap, CompressionResult, FileHeader,
    FileManifestParent, SerializedData, SSMCFormatData, SSMCTocEntry
};

#[derive(Error, Debug)]
pub enum SerializationError {
    #[error("Archive is too large for the format: {0}")]
    ArchiveTooLarge(String),

    #[error("Chunk missing: {0}")]
    MissingChunk(String),

    #[error("An error occurred in an external callback: {0}")]
    External(String),

    #[error("Operation cancelled by user.")]
    Cancelled,
}

/// Extracts all values from a DashMap into a vector.
///
/// This utility function iterates over a `DashMap`, clones each value,
/// and collects them into a new `Vec`. This is a convenient way to get a
/// snapshot of all values in the map for further processing, such as
/// sorting or serialization.
///
/// # Arguments
///
/// * `input_dash`: A reference to the `DashMap` to extract values from.
///
/// # Returns
///
/// A `Vec` containing clones of all the values from the input map.
pub fn dashmap_values_to_vec<T, R>(
    input_dash: &DashMap<T, R>
) -> Vec<R>
where
    T: Eq + std::hash::Hash,
    R: Clone,
{
    // .iter() creates an iterator over the DashMap's entries.
    // .map() iterates through each entry and extracts a clone of the value.
    // .collect() assembles the cloned values into a Vec.
    input_dash.iter().map(|entry| entry.value().clone()).collect()
}

/// Prepares and serializes all data necessary for the final archive assembly.
///
/// This function acts as a final preparation step before the archive is
/// constructed. It takes the collected file metadata and organizes it into a
/// consistent, serializable format. It only reads the manifests: no chunk
/// data is needed.
///
/// The key operations performed are:
/// 1.  **Sorting the File Manifest**: The file manifest is sorted
///     alphabetically by filename. This provides a deterministic,
///     user friendly order for the logical file listing within the archive.
/// 2.  **Sorting Chunk Metadata**: For each file in the manifest, its
///     constituent chunks are sorted by their original byte offset. This is
///     critical for ensuring files can be correctly reconstructed during
///     extraction.
/// 3.  **Laying Out the Chunks**: `sorted_hashes` comes from
///     [`chunk_layout_order`], so each file's chunks are stored in the order
///     the file uses them, and the most shared ones first.
///
/// # Arguments
///
/// * `file_manifest`: A thread-safe `DashMap` where each key is a filename and
///   the value is the corresponding `FileManifestParent` struct containing all
///   of its metadata.
///
/// # Returns
///
/// The table of contents and file manifests, both sorted by filename, and
/// every chunk hash the files use, once each, in the order to lay the
/// chunks out in.
///
/// # Type Parameters
///
/// * `H`: The generic hash type, which must be `Copy`, `Ord`, `Eq` and
///   `Hash`.
#[must_use]
pub fn serialize_uncompressed_data<H>(
    file_manifest: &DashMap<String, FileManifestParent<H>>,
) -> SerializedData<H>
where
    H: Copy + Ord + Eq + std::hash::Hash,
{
    let entries: Vec<(String, FileManifestParent<H>)> = file_manifest
        .iter()
        .map(|entry| (entry.key().clone(), entry.value().clone()))
        .collect();

    serialize_manifests(entries)
}

/// [`serialize_uncompressed_data`] for manifests the caller owns, which it
/// consumes instead of copying.
pub(crate) fn serialize_manifests<H>(
    mut entries: Vec<(String, FileManifestParent<H>)>,
) -> SerializedData<H>
where
    H: Copy + Ord + Eq + std::hash::Hash,
{
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut toc = Vec::with_capacity(entries.len());
    let mut manifests = Vec::with_capacity(entries.len());

    for (filename, mut manifest) in entries {
        /*Put each file's chunks in order from the beginning of the file to
        the end, to aid in processing when rebuilding the file. The size is
        read after sorting: the last chunk by offset is the one that ends
        the file, whatever order the chunks arrived in.*/
        manifest.chunk_metadata.sort_by_key(|metadata| metadata.offset);

        let uncomp_size = manifest.chunk_metadata.last().map_or(0, |chunk| {
            chunk.offset + u64::from(chunk.length)
        });

        toc.push(SSMCTocEntry {
            filename,
            uncompressed_size: uncomp_size,
        });

        manifests.push(manifest);
    }

    let sorted_hashes = chunk_layout_order(&manifests, |fmp| {
        fmp.chunk_metadata.iter().map(|chunk| chunk.hash)
    });

    SerializedData {
        ser_file_manifest: manifests,
        archive_toc: toc,
        sorted_hashes,
    }
}

/// Orders chunk hashes for storage, so that each entry's chunks lie in the
/// order the entry uses them and an entry reads mostly forward.
///
/// Each hash is counted once for every use in every entry. An entry scores
/// the sum of its chunks' counts, so the entry sharing the most with the
/// others scores highest. Entries are walked from the highest score, ties
/// in the order given, and each hash is listed the first time it's used.
/// The first entry's chunks are then stored in its own order; a later
/// entry finds the chunks it shares where an earlier entry put them, and
/// its other chunks in its own order after them.
///
/// # Arguments
///
/// * `entries`: The files or discs, in the order that breaks ties.
/// * `hashes_of`: The chunk hashes of one entry, in the order the entry
///   uses them, repeats included. Called up to three times per entry, and
///   must give the same hashes each time.
///
/// # Returns
///
/// Every hash the entries use, once each, in the order to store the
/// chunks in.
#[must_use]
pub fn chunk_layout_order<'a, T, H, F, I>(
    entries: &'a [T],
    hashes_of: F,
) -> Vec<H>
where
    H: Copy + Eq + std::hash::Hash,
    /*Tied to the slice's lifetime, so the iterator can borrow from the
    entry it was given.*/
    F: Fn(&'a T) -> I,
    I: IntoIterator<Item = H>,
{
    let mut chunk_freq: ChunkMap<H, u32> = ChunkMap::default();
    for entry in entries {
        for hash in hashes_of(entry) {
            *chunk_freq.entry(hash).or_insert(0) += 1;
        }
    }

    /*A score is summed in u64: a file whose n chunks share one hash scores
    n squared, which passes u32::MAX at 65,536 chunks (a 1 GiB run of zeros
    at 16 KiB chunks). A count can't pass u32::MAX: that many chunks
    wouldn't fit in memory.*/
    let mut scored: Vec<(&'a T, u64)> = entries
        .iter()
        .map(|entry| {
            let score: u64 = hashes_of(entry)
                .into_iter()
                .map(|hash| u64::from(chunk_freq.get(&hash).copied().unwrap_or(0)))
                .sum();
            (entry, score)
        }).collect();

    /*Sorts the entries in descending order of the score: Reverse flips
    the key's ordering, so the highest score sorts first. The sort is
    stable, so ties keep the order given.*/
    scored.sort_by_key(|&(_, score)| Reverse(score));

    /*chunk_freq has one entry per hash the entries use, and every count is
    at least 1, so a count set to 0 marks a hash already listed. The value
    is changed rather than the key removed: removing leaves markers in the
    table that slow later lookups.*/
    let unique = chunk_freq.len();
    let mut order = Vec::with_capacity(unique);

    'entries: for (entry, _score) in scored {
        for hash in hashes_of(entry) {
            if let Some(count) = chunk_freq.get_mut(&hash) && *count != 0 {
                *count = 0;
                order.push(hash);
                /*Every hash is listed; the entries left can only repeat
                them.*/
                if order.len() == unique {
                    break 'entries;
                }
            }
        }
    }

    order
}

/// Builds every byte of an SSMC archive that comes before the compressed
/// data: the file header, table of contents, format data, file manifest,
/// dictionary and chunk index, in the order the specification lays them out.
///
/// The host writes the returned prefix and then appends the compressed chunk
/// data that [`ArchiveBuilder::build`] passed to its write callback. The
/// prefix is always `metadata_prefix_end()` bytes long, so the compressed
/// data starts exactly where the format data says it does.
///
/// # Arguments
///
/// * `toc`: One entry per file, in the order the files are numbered.
/// * `manifests`: One manifest per file, in the same order as `toc`.
/// * `comp`: The dictionary and encoded chunk index from
///   [`ArchiveBuilder::build`].
/// * `hash_type`: The hash used for the chunk hashes:
///   [`HASH_TYPE_XXH3_64`] or [`HASH_TYPE_XXH3_128`].
///
/// # Errors
///
/// Returns `ParsingError::InvalidEntryName` if a file name fails
/// [`check_entry_name`], since readers would refuse the archive, or
/// `SerializationError::ArchiveTooLarge` if there are more than `u32::MAX`
/// files, or the encoded table of contents is too large for the header's
/// 32-bit offsets.
///
/// [`check_entry_name`]: crate::check_entry_name
/// [`ArchiveBuilder::build`]: crate::ArchiveBuilder::build
/// [`HASH_TYPE_XXH3_64`]: crate::HASH_TYPE_XXH3_64
/// [`HASH_TYPE_XXH3_128`]: crate::HASH_TYPE_XXH3_128
pub fn build_ssmc_prefix<H>(
    toc: &[SSMCTocEntry],
    manifests: &[FileManifestParent<H>],
    comp: &CompressionResult,
    hash_type: u8,
) -> Result<Vec<u8>, SpriteShrinkError>
where
    H: Encode,
{
    for entry in toc {
        check_entry_name(&entry.filename)?;
    }

    let enc_toc = encode(toc);
    let enc_manifest = encode(manifests);

    let file_header = FileHeader::build_file_header(
        toc.len(),
        ALGORITHM_ZSTD,
        hash_type,
        SSMC_UID,
        enc_toc.len(),
    )?;

    /*Offsets come from the lengths of the bytes actually written, so the
    format data always matches the prefix.*/
    let format_data = SSMCFormatData::build_format_data(
        file_header.format_data_offset as usize,
        enc_manifest.len(),
        comp.dictionary.len() as u64,
        comp.enc_chunk_index.len() as u64,
    );

    let mut prefix = Vec::with_capacity(
        size_of::<FileHeader>() + enc_toc.len() +
            size_of::<SSMCFormatData>() + enc_manifest.len() +
            comp.dictionary.len() + comp.enc_chunk_index.len()
    );

    prefix.extend_from_slice(&file_header.to_le_bytes());
    prefix.extend_from_slice(&enc_toc);
    prefix.extend_from_slice(&format_data.to_le_bytes());
    prefix.extend_from_slice(&enc_manifest);
    prefix.extend_from_slice(&comp.dictionary);
    prefix.extend_from_slice(&comp.enc_chunk_index);

    Ok(prefix)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::lib_structs::SSAChunkMeta;

    /// A manifest for `chunks`, given as (hash, length) in file order, with
    /// each chunk's offset where the previous one ended.
    fn manifest(chunks: &[(u64, u32)]) -> FileManifestParent<u64> {
        let mut offset = 0;
        let chunk_metadata = chunks
            .iter()
            .map(|&(hash, length)| {
                let meta = SSAChunkMeta { hash, offset, length };
                offset += u64::from(length);
                meta
            })
            .collect();
        FileManifestParent {
            chunk_count: chunks.len() as u64,
            chunk_metadata,
        }
    }

    /// The files' manifests, keyed by name.
    fn manifests(
        files: &[(&str, FileManifestParent<u64>)],
    ) -> DashMap<String, FileManifestParent<u64>> {
        files
            .iter()
            .map(|(name, manifest)| ((*name).to_owned(), manifest.clone()))
            .collect()
    }

    #[test]
    fn the_toc_is_sorted_by_filename_and_lines_up_with_the_manifests() {
        let manifests = manifests(&[
            ("c.bin", manifest(&[(1, 10)])),
            ("a.bin", manifest(&[(2, 10), (3, 10)])),
            ("b.bin", manifest(&[(4, 10), (5, 10), (6, 10)])),
        ]);
        let data = serialize_uncompressed_data(&manifests);

        let names: Vec<&str> = data
            .archive_toc
            .iter()
            .map(|entry| entry.filename.as_str())
            .collect();
        assert_eq!(names, ["a.bin", "b.bin", "c.bin"]);

        // Each TOC entry's manifest is the one at the same index.
        for (entry, manifest) in data.archive_toc.iter().zip(&data.ser_file_manifest) {
            assert_eq!(
                manifest.chunk_count,
                manifests.get(&entry.filename).unwrap().chunk_count,
                "{}",
                entry.filename
            );
            assert_eq!(entry.uncompressed_size, manifest.chunk_count * 10);
        }
    }

    #[test]
    fn unordered_chunk_metadata_gets_the_right_size_and_order() {
        // The size used to be read from the last chunk before the chunks
        // were sorted, so it was only right if they arrived in order.
        let mut shuffled = manifest(&[(1, 100), (2, 30), (3, 7), (4, 50)]);
        shuffled.chunk_metadata.swap(0, 3);
        shuffled.chunk_metadata.swap(1, 2);
        let manifests = manifests(&[("file.bin", shuffled)]);

        let data = serialize_uncompressed_data(&manifests);

        assert_eq!(data.archive_toc[0].uncompressed_size, 187);
        let offsets: Vec<u64> = data.ser_file_manifest[0]
            .chunk_metadata
            .iter()
            .map(|chunk| chunk.offset)
            .collect();
        assert_eq!(offsets, [0, 100, 130, 137]);
    }

    #[test]
    fn an_empty_file_has_size_zero() {
        let manifests = manifests(&[("empty.bin", manifest(&[])), ("a.bin", manifest(&[(1, 5)]))]);
        let data = serialize_uncompressed_data(&manifests);
        assert_eq!(data.archive_toc[1].filename, "empty.bin");
        assert_eq!(data.archive_toc[1].uncompressed_size, 0);
    }

    #[test]
    fn sorted_hashes_holds_each_used_hash_once() {
        // Chunk 1 is in every file, and twice in a.bin.
        let manifests = manifests(&[
            ("a.bin", manifest(&[(1, 10), (2, 10), (1, 10)])),
            ("b.bin", manifest(&[(1, 10), (3, 10)])),
            ("c.bin", manifest(&[(4, 10), (1, 10)])),
        ]);
        let data = serialize_uncompressed_data(&manifests);

        assert_eq!(data.sorted_hashes.len(), 4);
        let unique: HashSet<u64> = data.sorted_hashes.iter().copied().collect();
        assert_eq!(unique, HashSet::from([1, 2, 3, 4]));
    }

    #[test]
    fn the_file_sharing_the_most_chunks_is_laid_out_first() {
        // Similar files, as the archive is meant for. Chunks 1 to 3 are
        // shared: 1 by every file, 2 by z and m, 3 by z and a. z shares
        // the most, so its chunks come first, then each later file adds
        // only the chunks not yet laid out. a and m tie, and keep filename
        // order. Filename order alone would start with a.
        let manifests = manifests(&[
            ("a.bin", manifest(&[(1, 10), (3, 10), (20, 10), (21, 10)])),
            ("m.bin", manifest(&[(1, 10), (2, 10), (30, 10), (31, 10)])),
            ("z.bin", manifest(&[(1, 10), (2, 10), (3, 10), (10, 10)])),
        ]);
        let data = serialize_uncompressed_data(&manifests);

        assert_eq!(data.sorted_hashes, [1, 2, 3, 10, 20, 21, 30, 31]);
    }

    #[test]
    fn a_file_scoring_past_u32_max_is_still_laid_out_first() {
        // a.bin is 65,536 copies of one chunk, as a long run of zeros
        // would be, so it scores 65,536 squared, 2^32. The u32 score
        // overflowed: a panic in debug builds, and in release a score of 0
        // that put b.bin first.
        let zeros = vec![(1, 10); 1 << 16];
        let manifests = manifests(&[("a.bin", manifest(&zeros)), ("b.bin", manifest(&[(2, 10)]))]);
        let data = serialize_uncompressed_data(&manifests);

        assert_eq!(data.sorted_hashes, [1, 2]);
    }

    #[test]
    fn dashmap_values_to_vec_returns_every_value() {
        let map = DashMap::new();
        map.insert("a", 1);
        map.insert("b", 2);
        map.insert("c", 3);

        let mut values = dashmap_values_to_vec(&map);
        values.sort_unstable();
        assert_eq!(values, [1, 2, 3]);
    }
}
