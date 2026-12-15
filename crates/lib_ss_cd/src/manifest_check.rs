//! Checks of a disc manifest's tables that every reader of the disc relies
//! on.

use thiserror::Error;

use crate::lib_structs::{
    MAX_AUDIO_BLOCK_SECTORS, MAX_DISC_FILES, MAX_DISC_SECTORS, DiscManifest,
};

/// A disc manifest that no archive writes: it's damaged, or wasn't read
/// from an archive.
#[derive(Error, Debug)]
pub enum ManifestError {
    #[error("The disc lists {sectors} sectors, more than the {max} a CD or \
        GD-ROM can hold.", max = MAX_DISC_SECTORS)]
    TooManySectors { sectors: u64 },

    #[error("The disc lists {files} files, more than the {max} a disc can \
        have.", max = MAX_DISC_FILES)]
    TooManyFiles { files: usize },

    #[error("The disc lists no files.")]
    NoFiles,

    #[error("The disc lists an audio block of {sectors} sectors, more than \
        the {max} a block can hold.", max = MAX_AUDIO_BLOCK_SECTORS)]
    AudioBlockTooLong { sectors: u32 },

    #[error(
        "The disc lists an audio block of {sector_count} sectors at \
        sector {start_sector}, past the disc's {disc_sectors} sectors."
    )]
    AudioBlockOutOfRange {
        start_sector: u32,
        sector_count: u32,
        disc_sectors: u64,
    },

    #[error(
        "The disc's subheader index has an entry at sector {start_lba} \
        that overlaps or comes before the one before it."
    )]
    UnorderedSubheaders { start_lba: u32 },

    #[error(
        "The disc's subheader index has an entry of {count} sectors at \
        sector {start_lba}, past the disc's {disc_sectors} sectors."
    )]
    SubheaderOutOfRange { start_lba: u32, count: u32, disc_sectors: u64 },

    #[error(
        "The disc's {table} has an entry of no sectors at sector \
        {start}."
    )]
    EmptyEntry { table: &'static str, start: u32 },

    #[error("Track {track} lists a time of {sectors} sectors, longer than \
        the {max} a CD or GD-ROM can hold.", max = MAX_DISC_SECTORS)]
    TimeTooLong { track: u8, sectors: u32 },
}

/// Checks the tables of `manifest` that readers size their memory and
/// work from, against what archiving writes. Each is a short table, so
/// this is cheap enough to run on every opening of a disc.
///
/// - The disc's sectors, and its files, are at most what a disc holds:
///   readers allocate a table entry for each sector, so a damaged count
///   could ask for gigabytes, and extraction opens a file for each file.
/// - The disc lists at least one file: every archive writes the CUE
///   sheet's files, and readers build the extracted CUE sheet from them.
/// - Each audio block holds 1 to `MAX_AUDIO_BLOCK_SECTORS` sectors and
///   lies inside the disc, or reading it would index past the sector map.
///   An empty block would be skipped by a sector read but decoded by
///   `write_disc`.
/// - The subheader index's runs aren't empty, are in sector order, don't
///   overlap and end inside the disc. Readers fill a table entry for each
///   sector a run covers, so overlapping runs could make opening a disc
///   fill the table once per run.
pub(crate) fn check_manifest<H>(
    manifest: &DiscManifest<H>,
) -> Result<(), ManifestError> {
    let disc_sectors = manifest
        .rle_sector_map
        .runs
        .iter()
        .fold(0_u64, |total, &(count, _)| total.saturating_add(count.into()));
    if disc_sectors > MAX_DISC_SECTORS {
        return Err(ManifestError::TooManySectors { sectors: disc_sectors });
    }

    if manifest.files.len() > MAX_DISC_FILES {
        return Err(ManifestError::TooManyFiles {
            files: manifest.files.len(),
        });
    }
    if manifest.files.is_empty() {
        return Err(ManifestError::NoFiles);
    }

    for block in &manifest.audio_block_map {
        if block.sector_count == 0 {
            return Err(ManifestError::EmptyEntry {
                table: "audio block map",
                start: block.start_sector,
            });
        }
        if block.sector_count > MAX_AUDIO_BLOCK_SECTORS {
            return Err(ManifestError::AudioBlockTooLong {
                sectors: block.sector_count,
            });
        }
        // Both are u32, so the sum fits in a u64.
        let block_end =
            u64::from(block.start_sector) + u64::from(block.sector_count);
        if block_end > disc_sectors {
            return Err(ManifestError::AudioBlockOutOfRange {
                start_sector: block.start_sector,
                sector_count: block.sector_count,
                disc_sectors,
            });
        }
    }

    /*The CUE sheet writes these as MM:SS:FF, whose minutes are a u8, so a
    time far beyond any disc would come out wrong.*/
    for track in manifest.files.iter().flat_map(|file| &file.tracks) {
        let session = &track.session;
        let too_long = [
            track.pregap,
            track.postgap,
            session.lead_in,
            session.pregap,
            session.lead_out,
        ]
        .into_iter()
        .chain(track.indices.iter().map(|index| index.sector))
        .find(|&sectors| u64::from(sectors) > MAX_DISC_SECTORS);
        if let Some(sectors) = too_long {
            return Err(ManifestError::TimeTooLong {
                track: track.number,
                sectors,
            });
        }
    }

    let subheaders = &manifest.subheader_index;
    let overlap = subheaders.windows(2).find_map(|pair| match pair {
        [entry, next] => entry
            .start_lba
            .checked_add(entry.count)
            .is_none_or(|end| end > next.start_lba)
            .then_some(next.start_lba),
        _ => None,
    });
    if let Some(start_lba) = overlap {
        return Err(ManifestError::UnorderedSubheaders { start_lba });
    }
    if let Some(entry) = subheaders.iter().find(|entry| entry.count == 0) {
        return Err(ManifestError::EmptyEntry {
            table: "subheader index",
            start: entry.start_lba,
        });
    }
    // In order and not overlapping, so the last run ends last.
    if let Some(last) = subheaders.last()
        && u64::from(last.start_lba) + u64::from(last.count) > disc_sectors
    {
        return Err(ManifestError::SubheaderOutOfRange {
            start_lba: last.start_lba,
            count: last.count,
            disc_sectors,
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lib_structs::{
        ContentBlock, DiscArea, DiscIndex, DiscTrack, RleSectorMap, SectorType,
        SubHeaderEntry, TrackSession, TrackType,
    };

    fn manifest() -> DiscManifest<u64> {
        DiscManifest {
            files: crate::lib_structs::one_file(100),
            lba_map: Vec::new(),
            rle_sector_map: RleSectorMap {
                runs: vec![(100, SectorType::Mode1)],
            },
            audio_block_map: Vec::new(),
            data_stream_layout: Vec::new(),
            subheader_index: Vec::new(),
            disc_exception_index: Vec::new(),
            integrity_hash: 0,
        }
    }

    /*A 2.0 archive's discs had no files and their CUE sheets were
    inferred; 2.0 is no longer read, so a disc without files is damaged.*/
    #[test]
    fn a_disc_without_files_is_refused() {
        let manifest = DiscManifest { files: Vec::new(), ..manifest() };
        assert!(matches!(
            check_manifest(&manifest),
            Err(ManifestError::NoFiles)
        ));
    }

    #[test]
    fn a_time_longer_than_a_disc_is_refused() {
        let track = DiscTrack {
            number: 1,
            track_type: TrackType::Audio,
            indices: vec![DiscIndex { number: 1, sector: 0 }],
            pregap: 0,
            postgap: 0,
            area: DiscArea::default(),
            session: TrackSession::default(),
        };
        let with = |track: DiscTrack| {
            let mut manifest = manifest();
            manifest.files[0].tracks = vec![track];
            check_manifest(&manifest)
        };
        let max = u32::try_from(MAX_DISC_SECTORS).unwrap();

        with(DiscTrack { postgap: max, ..track.clone() }).unwrap();
        let session =
            TrackSession { lead_out: max + 1, ..TrackSession::default() };
        assert!(matches!(
            with(DiscTrack { session, ..track.clone() }),
            Err(ManifestError::TimeTooLong { track: 1, sectors }) if sectors == max + 1
        ));
        let indices = vec![DiscIndex { number: 1, sector: u32::MAX }];
        assert!(matches!(
            with(DiscTrack { indices, ..track }),
            Err(ManifestError::TimeTooLong { .. })
        ));
    }

    #[test]
    fn subheader_runs_out_of_order_empty_or_past_the_disc_are_refused() {
        let entry =
            |start_lba, count| SubHeaderEntry { start_lba, count, data_id: 0 };
        let mut manifest = manifest();
        manifest.subheader_index = vec![entry(0, 10), entry(10, 90)];
        check_manifest(&manifest).unwrap();

        for (index, overlap_at) in [
            (vec![entry(0, 10), entry(9, 5)], 9),
            (vec![entry(10, 5), entry(0, 5)], 0),
            (vec![entry(u32::MAX, 2), entry(0, 1)], 0),
        ] {
            manifest.subheader_index = index;
            assert!(matches!(
                check_manifest(&manifest),
                Err(ManifestError::UnorderedSubheaders { start_lba }) if start_lba == overlap_at
            ));
        }

        manifest.subheader_index = vec![entry(0, 10), entry(10, 0)];
        assert!(matches!(
            check_manifest(&manifest),
            Err(ManifestError::EmptyEntry {
                table: "subheader index",
                start: 10
            })
        ));
        for index in
            [vec![entry(0, 10), entry(10, 91)], vec![entry(u32::MAX, 2)]]
        {
            manifest.subheader_index = index;
            assert!(matches!(
                check_manifest(&manifest),
                Err(ManifestError::SubheaderOutOfRange { .. })
            ));
        }
    }

    #[test]
    fn an_empty_audio_block_is_refused() {
        let mut manifest = manifest();
        manifest.audio_block_map = vec![ContentBlock {
            start_sector: 5,
            sector_count: 0,
            content_hash: 0,
            sector_type: SectorType::Audio,
        }];
        assert!(matches!(
            check_manifest(&manifest),
            Err(ManifestError::EmptyEntry {
                table: "audio block map",
                start: 5
            })
        ));
    }
}
