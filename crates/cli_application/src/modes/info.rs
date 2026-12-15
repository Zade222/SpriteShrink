//! Implements the metadata retrieval mode for the command-line application.
//!
//! This module contains the `run_info` function, which reads the header
//! and file manifest from a sprite-shrink multicart archive. It then displays
//! a summary of the archive's contents, such as the names and indices of
//! all contained files, to the console.

use std::{
    path::Path,
};

use crate::archive_parser::{
    get_file_header, get_toc, ssmc_metadata_end, ssmd_metadata_end
};

use human_bytes::human_bytes;
use serde_json::{self, json, Value, to_string_pretty};

use sprite_shrink::{
    SSMC_UID,
    FileHeader, SSMCTocEntry,
    parse_file_toc
};

use sprite_shrink_cd::{
    NO_COLLECTION, SSMD_UID,
    SSMDTocEntry,
    parse_ssmd_toc
};

use crate::error_handling::CliError;

/// Displays metadata about the contents of an archive file.
///
/// This function serves as the entry point for the metadata retrieval
/// mode. It reads the archive's header to locate the file manifest, then
/// parses the manifest to get a list of all files contained within the
/// archive. Finally, it prints a formatted table to the console showing
/// the 1-based index and filename for each file.
///
/// # Arguments
///
/// * `file_path`: A `Path` pointing to the archive file whose
///   metadata or info is to be displayed.
/// * `list`: A user provided boolean flag that determines the plain text
///   output format. If `true`, the output will be a plain text table.
/// * `metadata`: A user provided boolean flag that determines the json
///   output format. If `true`, the output will be JSON.
///
/// # Returns
///
/// A `Result` which is:
/// - `Ok(())` if the metadata is successfully read and displayed.
/// - `Err(CliError)` if reading the file header or manifest fails.
///
/// # Panics
///
/// This function does not panic but prints directly to standard output.
pub fn run_info(
    file_path: &Path,
    metadata: bool
) -> Result<(), CliError> {
    /*Get and store the parsed header from the target archive file.*/
    let header = get_file_header(file_path)?;

    dispatch_print_info(file_path, &header, metadata, header.format_id)?;

    Ok(())
}

/// Dispatches the print operation to the appropriate output format function.
///
/// This function acts as a router, taking the parsed file manifest and a
/// format specifier. Based on the `json` flag, it delegates the final
/// output to either a human-readable table format or a machine-readable
/// JSON format. This approach allows for easy extension with additional
/// output formats in the future.
///
/// # Arguments
///
/// * `file_path`: A `Path` pointing to the archive file whose
///   metadata or info is to be displayed.
/// * `file_manifest`: A vector of `FileManifestParent` structs, where each
///   struct contains the metadata for a single file in the archive.
/// * `metadata`: A user provided boolean flag that determines the json
///   output format. If `true`, the output will be JSON.
fn dispatch_print_info(
    file_path: &Path,
    header: &FileHeader,
    metadata: bool,
    format_id: u16
) -> Result<(), CliError> {
    match format_id {
        SSMC_UID => {
            /*Refuses a TOC length that runs into the stored data before
            the TOC is read, as opening does.*/
            ssmc_metadata_end(file_path, header)?;
            let toc: Vec<SSMCTocEntry> = get_toc(
                file_path,
                header.enc_toc_offset,
                header.enc_toc_length as usize,
                parse_file_toc
            )?;

            if metadata {
                ssmc_print_info_json(&toc)?;
            } else {
                ssmc_print_info_table(&toc);
            }
        },
        SSMD_UID => {
            /*Refuses a TOC length that runs into the audio or data before
            the TOC is read, as opening does.*/
            ssmd_metadata_end(file_path, header)?;
            let toc: Vec<SSMDTocEntry> = get_toc(
                file_path,
                header.enc_toc_offset,
                header.enc_toc_length as usize,
                parse_ssmd_toc
            )?;

            if metadata {
                ssmd_print_info_json(&toc)?;
            } else {
                ssmd_print_info_table(&toc);
            }
        },
        _ => {
            return Err(CliError::InvalidFormatID(format_id))
        }
    }


    Ok(())
}

/// Prints a formatted table of the file manifest's contents in an ssmc
/// archive.
///
/// # Arguments
///
/// * `ssmc_toc`: The archive's table of contents.
///
/// # Examples
///
/// An example of the output format printed to the console:
///
/// ```text
/// Index   | Filesize      | Filename
/// ----------------------------------
/// 1       | 4.00 MiB      | file_a.rom
/// 2       | 8.00 MiB      | file_b.rom
/// 3       | 8.00 MiB      | file_c.rom
/// ```
fn ssmc_print_info_table(
    ssmc_toc: &[SSMCTocEntry]
){
    println!("Index\t| Filesize\t| Filename");
    println!("----------------------------------");

    /*For each FileManifestParent in the file manifest print the index
    + 1 to be easily understood by the user and the filename of that index.*/
    ssmc_toc.iter().enumerate().for_each(|(index, toc_entry)|{
        let file_size = toc_entry.uncompressed_size;
        println!("{}\t| {}\t| {}",
            index + 1,
            display_size(file_size),
            toc_entry.filename
        );
    });

}

/// Prints a json formatted table of the file manifest's contents for ssmc
/// archives.
///
/// # Arguments
///
/// * `file_manifest`: The archive's table of contents.
fn ssmc_print_info_json(
    file_manifest: &[SSMCTocEntry]
) -> Result<(), CliError>{
    let files_json: Vec<Value> = file_manifest.iter()
        .enumerate()
        .map(|(index, toc_entry)| {
            let file_size = toc_entry.uncompressed_size;

            json!({
                "index": index + 1,
                "filename": &toc_entry.filename,
                "size(bytes)": file_size
            })
        })
        .collect();


    let output = json!(files_json);

    let pretty_json = to_string_pretty(&output)
        .map_err(
            |e| CliError::InternalError(e.to_string())
        )?;

    println!("{pretty_json}");

    Ok(())
}


fn ssmd_print_info_table(
    ssmd_toc: &[SSMDTocEntry]
){
    println!("Index\t| Grp\t| Filesize | Filename");
    println!("-------------------------------------");

    ssmd_toc.iter().enumerate().for_each(|(index, toc_entry)|{
        let file_size = toc_entry.uncompressed_size;
        let collection_id = ssmd_group(toc_entry.collection_id)
            .map_or_else(|| "-".to_string(), |group| group.to_string());

        println!("{}\t| {}\t| {} | {}",
            index + 1,
            collection_id,
            display_size(file_size),
            toc_entry.filename
        );
    });
}

/// `bytes` for the info table, such as "4 MiB".
#[expect(
    clippy::cast_precision_loss,
    reason = "only sizes past 2^53 bytes lose precision, far more than the \
              table's two decimals show"
)]
fn display_size(bytes: u64) -> String {
    human_bytes(bytes as f64)
}

/// The 1-based group number of a disc in a collection, or `None` for a disc
/// in no collection, which the TOC marks with [`NO_COLLECTION`].
fn ssmd_group(collection_id: u8) -> Option<u16> {
    (collection_id != NO_COLLECTION).then(|| u16::from(collection_id) + 1)
}

/// Prints the discs in an ssmd archive as JSON: the same keys as for an ssmc
/// archive, plus `group`, which is `null` for a disc in no collection.
fn ssmd_print_info_json(ssmd_toc: &[SSMDTocEntry]) -> Result<(), CliError> {
    let discs: Vec<Value> = ssmd_toc
        .iter()
        .enumerate()
        .map(|(index, toc_entry)| {
            json!({
                "index": index + 1,
                "filename": &toc_entry.filename,
                "group": ssmd_group(toc_entry.collection_id),
                "size(bytes)": toc_entry.uncompressed_size
            })
        })
        .collect();

    let pretty_json = to_string_pretty(&discs)
        .map_err(|e| CliError::InternalError(e.to_string()))?;
    println!("{pretty_json}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disc_in_no_collection_has_no_group() {
        assert_eq!(ssmd_group(255), None);
        assert_eq!(ssmd_group(0), Some(1));
        assert_eq!(ssmd_group(254), Some(255));
    }
}
