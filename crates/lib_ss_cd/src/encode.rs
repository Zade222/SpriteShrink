//! Builds the metadata prefix of an SSMD archive.
//!
//! This is the counterpart of `decode.rs`: it writes the sections that
//! `parse_ssmd_prefix` reads back, in the order the specification lays
//! them out.

use bitcode::{Encode, encode};
use sprite_shrink::{
    ALGORITHM_ZSTD, ChunkLocation, CompressionResult, FileHeader,
    SpriteShrinkError, check_entry_name, chunk_layout_order,
};

use crate::{
    lib_error_handling::SpriteShrinkCDError,
    lib_structs::{
        SSMD_UID, DiscManifest, SSMDFormatData, SSMDSectionLengths,
        SSMDTocEntry,
    },
};

/// Everything [`build_ssmd_prefix`] needs to lay out an SSMD archive's
/// metadata.
///
/// # Fields
///
/// * `toc`: One entry per disc, in the order the discs are numbered.
/// * `disc_manifests`: One manifest per disc, in the same order as `toc`.
/// * `comp`: The dictionary and encoded chunk index from
///   `ArchiveBuilder::build`.
/// * `audio_block_index`: The hash and location of each compressed audio
///   block, relative to the start of the audio data. Empty for discs without
///   audio.
/// * `exception_index`: The exception index from the exception registry.
/// * `subheader_table`: The Mode 2 subheaders shared by all discs.
/// * `exception_blob`: The stored data of every exception sector.
/// * `audio_blob_size`: The total size of the compressed audio blocks,
///   which the host writes after the prefix and before the data chunks.
/// * `hash_type`: The hash used for the chunk hashes:
///   [`HASH_TYPE_XXH3_64`] or [`HASH_TYPE_XXH3_128`].
///
/// [`HASH_TYPE_XXH3_64`]: sprite_shrink::HASH_TYPE_XXH3_64
/// [`HASH_TYPE_XXH3_128`]: sprite_shrink::HASH_TYPE_XXH3_128
#[derive(Debug)]
pub struct SSMDPrefix<'a, H> {
    pub toc: &'a [SSMDTocEntry],
    pub disc_manifests: &'a [DiscManifest<H>],
    pub comp: &'a CompressionResult,
    pub audio_block_index: &'a [(H, ChunkLocation)],
    pub exception_index: &'a [u64],
    pub subheader_table: &'a [[u8; 8]],
    pub exception_blob: &'a [u8],
    pub audio_blob_size: u64,
    pub hash_type: u8,
}

/// The bytes of an SSMD prefix other than the dictionary, chunk index and
/// audio index: the header and format data, and the encoded table of
/// contents, disc manifests and exception index, the subheader table and
/// the exception data, `toc_len` to `blob_len` bytes.
fn metadata_len(
    toc_len: usize,
    manifest_len: usize,
    exception_index_len: usize,
    subheader_len: usize,
    blob_len: usize,
) -> usize {
    size_of::<FileHeader>()
        + toc_len
        + size_of::<SSMDFormatData>()
        + manifest_len
        + exception_index_len
        + subheader_len
        + blob_len
}

/// The bytes [`build_ssmd_prefix`] gives these parts, which is all of the
/// prefix but the dictionary, chunk index and audio index, without
/// building it.
pub(crate) fn ssmd_metadata_len<H: Encode>(
    toc: &[SSMDTocEntry],
    disc_manifests: &[DiscManifest<H>],
    exception_index: &[u64],
    subheader_table: &[[u8; 8]],
    exception_blob: &[u8],
) -> u64 {
    metadata_len(
        encode(toc).len(),
        encode(disc_manifests).len(),
        encode(exception_index).len(),
        subheader_table.as_flattened().len(),
        exception_blob.len(),
    ) as u64
}

/// Builds every byte of an SSMD archive that comes before the compressed
/// audio and data: the file header, table of contents, format data, disc
/// manifest, dictionary, chunk index, audio index, exception index,
/// subheader table and exception data.
///
/// The host writes the returned prefix, then the compressed audio blocks,
/// then the compressed data chunks. The prefix is always
/// `metadata_prefix_end()` bytes long, so the audio starts exactly where the
/// format data says it does.
///
/// An empty audio index is left out entirely and recorded with length 0.
///
/// # Errors
///
/// Returns `SpriteShrinkCDError::SpriteShrink` if a disc's name fails
/// `check_entry_name`, since readers would refuse the archive, there are
/// more than `u32::MAX` discs, or the encoded table of contents is too
/// large for the header's 32-bit offsets.
pub fn build_ssmd_prefix<H>(
    parts: &SSMDPrefix<H>,
) -> Result<Vec<u8>, SpriteShrinkCDError>
where
    H: Encode,
{
    for entry in parts.toc {
        check_entry_name(&entry.filename).map_err(SpriteShrinkError::from)?;
    }

    let enc_toc = encode(parts.toc);
    let enc_disc_manifest = encode(parts.disc_manifests);
    let enc_audio_index = if parts.audio_block_index.is_empty() {
        Vec::new()
    } else {
        encode(parts.audio_block_index)
    };
    let enc_excep_index = encode(parts.exception_index);
    let subheader_bytes = parts.subheader_table.as_flattened();

    let file_header = FileHeader::build_file_header(
        parts.toc.len(),
        ALGORITHM_ZSTD,
        parts.hash_type,
        SSMD_UID,
        enc_toc.len(),
    )?;

    /*Offsets come from the lengths of the bytes actually written, so the
    format data always matches the prefix.*/
    let format_data = SSMDFormatData::build_format_data(
        u64::from(file_header.format_data_offset),
        &SSMDSectionLengths {
            disc_manifest: enc_disc_manifest.len() as u64,
            data_dictionary: parts.comp.dictionary.len() as u64,
            chunk_index: parts.comp.enc_chunk_index.len() as u64,
            audio_index: enc_audio_index.len() as u64,
            exception_index: enc_excep_index.len() as u64,
            subheader_table: subheader_bytes.len() as u64,
            exception_data: parts.exception_blob.len() as u64,
            audio_data: parts.audio_blob_size,
        },
    );

    let mut prefix = Vec::with_capacity(
        metadata_len(
            enc_toc.len(),
            enc_disc_manifest.len(),
            enc_excep_index.len(),
            subheader_bytes.len(),
            parts.exception_blob.len(),
        ) + parts.comp.dictionary.len()
            + parts.comp.enc_chunk_index.len()
            + enc_audio_index.len(),
    );

    prefix.extend_from_slice(&file_header.to_le_bytes());
    prefix.extend_from_slice(&enc_toc);
    prefix.extend_from_slice(&format_data.to_le_bytes());
    prefix.extend_from_slice(&enc_disc_manifest);
    prefix.extend_from_slice(&parts.comp.dictionary);
    prefix.extend_from_slice(&parts.comp.enc_chunk_index);
    prefix.extend_from_slice(&enc_audio_index);
    prefix.extend_from_slice(&enc_excep_index);
    prefix.extend_from_slice(subheader_bytes);
    prefix.extend_from_slice(parts.exception_blob);

    Ok(prefix)
}

/// The order to store the data chunks of `disc_manifests` in, every hash
/// once: what `ArchiveBuilder::new` takes. Ordered as
/// [`chunk_layout_order`] orders a default-mode archive's chunks: each
/// disc's chunks lie in the order the disc uses them, and the most shared
/// ones first.
///
/// Extraction reads a disc's data chunks in `data_stream_layout` order and
/// its audio blocks in `audio_block_map` order, as two streams, so each
/// region is ordered on its own ([`ssmd_audio_order`]). Exception data and
/// subheaders are in the metadata, so their order doesn't affect reads.
///
/// # Arguments
///
/// * `disc_manifests`: One manifest per disc, in table of contents order,
///   which breaks ties.
#[must_use]
pub(crate) fn ssmd_data_order<H>(disc_manifests: &[DiscManifest<H>]) -> Vec<H>
where
    H: Copy + Eq + std::hash::Hash,
{
    chunk_layout_order(disc_manifests, |manifest| {
        manifest.data_stream_layout.iter().map(|chunk| chunk.hash)
    })
}

/// The order to store the audio blocks of `disc_manifests` in, every hash
/// once: what [`compress_audio_blocks`] takes. Ordered as
/// [`ssmd_data_order`] orders the data chunks, on their own.
///
/// [`compress_audio_blocks`]: crate::flac::compress_audio_blocks
#[must_use]
pub(crate) fn ssmd_audio_order<H>(disc_manifests: &[DiscManifest<H>]) -> Vec<H>
where
    H: Copy + Eq + std::hash::Hash,
{
    chunk_layout_order(disc_manifests, |manifest| {
        manifest.audio_block_map.iter().map(|block| block.content_hash)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ContentBlock, DataChunkLayout, RleSectorMap, SectorType};

    /// A disc whose data stream uses `data` and whose audio uses `audio`,
    /// in that order.
    fn disc(data: &[u64], audio: &[u64]) -> DiscManifest<u64> {
        DiscManifest {
            files: Vec::new(),
            lba_map: Vec::new(),
            rle_sector_map: RleSectorMap { runs: Vec::new() },
            audio_block_map: audio
                .iter()
                .zip(0..)
                .map(|(&hash, i)| ContentBlock {
                    start_sector: i * 16,
                    sector_count: 16,
                    content_hash: hash,
                    sector_type: SectorType::Audio,
                })
                .collect(),
            data_stream_layout: data
                .iter()
                .map(|&hash| DataChunkLayout { hash, uncomp_len: 4096 })
                .collect(),
            subheader_index: Vec::new(),
            disc_exception_index: Vec::new(),
            integrity_hash: 0,
        }
    }

    #[test]
    fn each_region_is_stored_in_the_order_its_discs_use_it() {
        // Data: chunk 1 is used three times, twice by the second disc, so
        // that disc scores higher (8 to 5) and its chunks come first; the
        // first disc adds only 5 and 4. Audio is scored on its own: the
        // first disc uses the shared block 20 twice and scores higher (7
        // to 4). Hash order would give [1, 2, 3, 4, 5] and [20, 21, 22].
        let discs =
            [disc(&[5, 1, 4], &[21, 20, 20]), disc(&[1, 3, 1, 2], &[20, 22])];
        assert_eq!(ssmd_data_order(&discs), [1, 3, 2, 5, 4]);
        assert_eq!(ssmd_audio_order(&discs), [21, 20, 22]);
    }
}
