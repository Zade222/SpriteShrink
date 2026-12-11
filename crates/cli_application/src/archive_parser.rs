//! Parses and extracts data from sprite-shrink archive files.
//!
//! This module provides functions to read and interpret the binary
//! structure of an archive. It is responsible for reading the file
//! header and the metadata before the compressed data, which are the
//! core components needed to locate and extract the contained files.

use std::{
    hash::Hash,
    path::Path,
};

use bitcode::Decode;
use serde::Deserialize;

use sprite_shrink::{
    FileHeader, ParsedSSMC, SSMCFormatData,
    parse_file_header, parse_format_data, parse_ssmc_prefix,
};
use sprite_shrink_cd::{
    ParsedSSMD, SSMDFormatData,
    decode_ssmd_format_data, parse_ssmd_prefix,
};

use crate::error_handling::CliError;
use crate::storage_io::read_file_data;

/// Reads and parses the header from an archive file.
///
/// This function reads a fixed-size block of data from the start of the
/// specified file. It then parses this binary data into a `FileHeader`
/// struct, which contains essential metadata about the archive, such as
/// file counts and the locations of other critical data sections.
///
/// # Arguments
///
/// * `file_path`: A `PathBuf` pointing to the archive file.
///
/// # Returns
///
/// A `Result` which is:
/// - `Ok(FileHeader)` containing the parsed file header data.
/// - `Err(CliError)` if reading the file fails or if the header
///   data cannot be correctly parsed.
pub fn get_file_header(file_path: &Path) -> Result<FileHeader, CliError> {
    let header_size = FileHeader::HEADER_SIZE as usize;

    let byte_header_data: Vec<u8> = read_file_data(
        file_path,
        0,
        header_size
    )?;

    let header: FileHeader = parse_file_header(&byte_header_data)?;

    Ok(header)
}

/// Parses an `--extract` range such as `1,3,5-7` into zero-based positions
/// in the table of contents of an archive holding `file_count` files.
///
/// The user's indices are 1-based, as `--list` prints them, and `u32` like
/// the header's file count.
///
/// # Errors
///
/// - `CliError::RangeParse` if `range` isn't a list of numbers and ranges.
/// - `CliError::InvalidRomIndex` if an index is 0 or greater than
///   `file_count`.
pub fn parse_rom_indices(range: &str, file_count: u32)
    -> Result<Vec<usize>, CliError>
{
    let indices = range_parser::parse::<u32>(range)?;

    if indices.contains(&0) {
        return Err(CliError::InvalidRomIndex(
            "ROM indexes start at 1, so 0 names no file.".to_string()
        ));
    }
    if let Some(&max) = indices.iter().max() && max > file_count {
        return Err(CliError::InvalidRomIndex(format!(
            "One or more ROM indexes are invalid. The requested index \
            {max} is out of the valid range (1-{file_count})."
        )));
    }

    /*A repeated index would extract the same file twice, and the second
    write would find the first one already there. Keep the first of each.*/
    let mut seen = std::collections::HashSet::new();
    /*Every index is now at least 1, so `index - 1` can't underflow.*/
    Ok(indices
        .into_iter()
        .filter(|&index| seen.insert(index))
        .map(|index| (index - 1) as usize)
        .collect())
}

/// Reads and parses every part of an SSMC archive's metadata.
///
/// Reads the format data to find where the last metadata section ends,
/// then reads the archive up to there and parses it with
/// `parse_ssmc_prefix`. The chunk index it returns holds absolute file
/// offsets.
///
/// # Errors
///
/// Returns `ParsingError::SectionOutOfBounds` (inside the library error)
/// if a metadata section ends past the start of the stored data,
/// `CliError::DataIntegrity` if the metadata ends past the end of the
/// file, or an error from reading the file or parsing the metadata.
pub fn get_ssmc_prefix<H>(
    file_path: &Path,
    header: &FileHeader,
) -> Result<ParsedSSMC<H>, CliError>
where
    for<'de> H: Eq + Hash + Deserialize<'de> + Decode<'de>,
{
    let end = ssmc_metadata_end(file_path, header)?;
    let prefix = read_archive_prefix(file_path, end)?;

    Ok(parse_ssmc_prefix(&prefix)?)
}

/// Reads an SSMC archive's format data and returns where its metadata
/// ends, checking that every metadata section ends before the stored data
/// (`SSMCFormatData::metadata_end`). Called before any variable-length
/// section is read.
///
/// # Errors
///
/// Returns `ParsingError::SectionOutOfBounds` (inside the library error)
/// if a metadata section ends past the start of the stored data, or an
/// error from reading or parsing the format data.
pub fn ssmc_metadata_end(file_path: &Path, header: &FileHeader) -> Result<u64, CliError> {
    let bin_format_data = read_file_data(
        file_path,
        header.format_data_offset.into(),
        size_of::<SSMCFormatData>()
    )?;
    let format_data = parse_format_data(&bin_format_data)?;
    Ok(format_data.metadata_end(header)?)
}

/// Reads and parses every part of an SSMD archive's metadata.
///
/// Reads the format data to find where the last metadata section ends,
/// then reads the archive up to there and parses it with
/// `parse_ssmd_prefix`. The chunk and audio block indexes it returns hold
/// absolute file offsets.
///
/// # Errors
///
/// Returns `ParsingError::SectionOutOfBounds` (inside the library error)
/// if a metadata section ends past the start of the stored data,
/// `CliError::DataIntegrity` if the metadata ends past the end of the
/// file, or an error from reading the file or parsing the metadata.
pub fn get_ssmd_prefix<H>(
    file_path: &Path,
    header: &FileHeader,
) -> Result<ParsedSSMD<H>, CliError>
where
    for<'de> H: Eq + Hash + Decode<'de>,
{
    let end = ssmd_metadata_end(file_path, header)?;
    let prefix = read_archive_prefix(file_path, end)?;

    Ok(parse_ssmd_prefix(&prefix)?)
}

/// [`ssmc_metadata_end`] for an SSMD archive
/// (`SSMDFormatData::metadata_end`).
///
/// # Errors
///
/// As [`ssmc_metadata_end`].
pub fn ssmd_metadata_end(file_path: &Path, header: &FileHeader) -> Result<u64, CliError> {
    let bin_format_data = read_file_data(
        file_path,
        header.format_data_offset.into(),
        size_of::<SSMDFormatData>()
    )?;
    let format_data = decode_ssmd_format_data(&bin_format_data)?;
    Ok(format_data.metadata_end(header)?)
}

/// Reads the first `prefix_end` bytes of an archive. `read_file_data`
/// checks the length against the file size before allocating.
fn read_archive_prefix(
    file_path: &Path,
    prefix_end: u64,
) -> Result<Vec<u8>, CliError> {
    let Ok(prefix_len) = usize::try_from(prefix_end) else {
        return Err(CliError::InternalError(format!(
            "The archive's {prefix_end}-byte metadata is too large to read \
            on this platform."
        )));
    };

    read_file_data(file_path, 0, prefix_len)
}

/// Reads the table of contents at `toc_offset` and decodes it with
/// `parse_toc`, which also checks each entry's name.
///
/// # Errors
///
/// Returns an I/O error if the bytes can't be read, or the error from
/// `parse_toc`.
pub fn get_toc<T, E>(
    file_path: &Path,
    toc_offset: u32,
    toc_length: usize,
    parse_toc: impl FnOnce(&[u8]) -> Result<Vec<T>, E>,
) -> Result<Vec<T>, CliError>
where
    CliError: From<E>,
{
    let enc_toc_data = read_file_data(
        file_path,
        toc_offset.into(),
        toc_length
    )?;

    Ok(parse_toc(&enc_toc_data)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indices_become_zero_based_positions() {
        assert_eq!(parse_rom_indices("1", 1).unwrap(), [0]);
        assert_eq!(
            parse_rom_indices("1,3-5", 5).unwrap(),
            [0, 2, 3, 4]
        );
    }

    #[test]
    fn indices_past_255_are_accepted() {
        assert_eq!(parse_rom_indices("255-256", 256).unwrap(), [254, 255]);
        // A repeat is dropped, so a file isn't extracted over itself.
        assert_eq!(parse_rom_indices("2,1,2,1-2", 2).unwrap(), [1, 0]);
        assert_eq!(
            parse_rom_indices("70000", 70_000).unwrap(),
            [69_999]
        );
    }

    #[test]
    fn index_zero_is_rejected() {
        for range in ["0", "0-2", "2,0"] {
            let err = parse_rom_indices(range, 3).unwrap_err();
            assert!(
                matches!(err, CliError::InvalidRomIndex(_)),
                "{range}: {err}"
            );
        }
    }

    #[test]
    fn an_index_past_the_file_count_is_rejected() {
        let err = parse_rom_indices("2-4", 3).unwrap_err();
        assert!(
            err.to_string().contains("requested index 4 is out of the valid \
                range (1-3)"),
            "{err}"
        );
        assert!(matches!(
            parse_rom_indices("1", 0),
            Err(CliError::InvalidRomIndex(_))
        ));
    }

    #[test]
    fn a_malformed_range_is_a_parse_error() {
        assert!(matches!(
            parse_rom_indices("one", 3),
            Err(CliError::RangeParse(_))
        ));
    }
}
