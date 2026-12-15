//! The statuses this crate's errors reach C as. The status enums are
//! `sprite_shrink`'s, shared by both libraries; this maps the errors only
//! this crate has, and hands `sprite_shrink`'s to its own mapping.

use std::{error::Error as StdError, io};

use sprite_shrink::{
    IsCancelled, SpriteShrinkError,
    ffi::{SsCallbackStatus, SsStatus},
};
use thiserror::Error;

use crate::{
    analyze::AnalysisError, compress::CompressError,
    lib_error_handling::SpriteShrinkCDError, mapper::MapperError,
    reconstruction::ReconstructionError, util::UtilError,
};

/// Errors from the C layer's own code, carried through the library's
/// errors so the status can be recovered.
#[derive(Debug, Error)]
pub(crate) enum FfiError {
    #[error("a host callback cancelled the operation")]
    Cancelled,

    #[error("a host callback returned error code {0}")]
    Callback(i32),

    #[error(
        "the {length} bytes stored at offset {offset} run past the end \
        of the archive"
    )]
    PastEnd { offset: u64, length: usize },

    #[error("the disc's data runs past the end of its last file")]
    PastLastFile,

    #[error("the disc's data ended in file {file}, before its last file")]
    ShortOfLastFile { file: usize },
}

impl FfiError {
    /// Reads a host callback's return value. Any value other than
    /// `SS_CALLBACK_STATUS_OK` or `SS_CALLBACK_STATUS_CANCELLED` is an error.
    pub(crate) fn check(code: i32) -> Result<(), Self> {
        match code {
            code if code == SsCallbackStatus::Ok as i32 => Ok(()),
            code if code == SsCallbackStatus::Cancelled as i32 => {
                Err(Self::Cancelled)
            }
            code => Err(Self::Callback(code)),
        }
    }

    fn status(&self) -> SsStatus {
        match self {
            Self::Cancelled => SsStatus::Cancelled,
            Self::Callback(_) => SsStatus::CallbackError,
            Self::PastEnd { .. }
            | Self::PastLastFile
            | Self::ShortOfLastFile { .. } => SsStatus::DamagedData,
        }
    }
}

/// A host callback that returned `SS_CALLBACK_STATUS_CANCELLED` cancels
/// the run; no other variant does.
impl IsCancelled for FfiError {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

impl From<FfiError> for SsStatus {
    fn from(err: FfiError) -> Self {
        err.status()
    }
}

// These matches list every variant instead of ending in `_`, so adding an
// error doesn't compile until it has been given a status.
impl From<SpriteShrinkCDError> for SsStatus {
    fn from(err: SpriteShrinkCDError) -> Self {
        match err {
            SpriteShrinkCDError::Decode(_) => SsStatus::InvalidArchive,
            SpriteShrinkCDError::SpriteShrink(e) => e.into(),
            SpriteShrinkCDError::External(e) => external_status(e),
            SpriteShrinkCDError::Io(e) => io_status(&e),
            SpriteShrinkCDError::Reconstruction(e) => e.into(),
            SpriteShrinkCDError::Flac(_) => SsStatus::DamagedData,
            SpriteShrinkCDError::Util(e) => match e {
                UtilError::MissingHash(_)
                | UtilError::WrongReadLength { .. } => SsStatus::DamagedData,
                UtilError::WorkerStopped => SsStatus::InternalError,
            },
            SpriteShrinkCDError::Compress(e) => e.into(),
            SpriteShrinkCDError::Parse(_) => SsStatus::InvalidCueSheet,
            SpriteShrinkCDError::Mapper(e) => e.into(),
            SpriteShrinkCDError::Analysis(e) => match e {
                AnalysisError::MalformedBin(_)
                | AnalysisError::NotACueFilePath(_)
                | AnalysisError::TooManySectors(_) => SsStatus::InvalidArgument,
                AnalysisError::SliceConversion(_)
                | AnalysisError::FileSizeError(..) => SsStatus::InternalError,
            },
        }
    }
}

impl From<CompressError> for SsStatus {
    fn from(err: CompressError) -> Self {
        match err {
            CompressError::InvalidWindowSize(_) => SsStatus::InvalidWindowSize,
            CompressError::InvalidDictionarySize(_)
            | CompressError::FileCountMismatch { .. } => {
                SsStatus::InvalidArgument
            }
            CompressError::DuplicateDiscName(_)
            | CompressError::UnusableFileNames { .. } => SsStatus::InvalidName,
            CompressError::InputChanged(_)
            | CompressError::DiscDoesNotRebuild { .. } => {
                SsStatus::VerificationFailed
            }
            CompressError::WorkerPanicked | CompressError::Internal(_) => {
                SsStatus::InternalError
            }
        }
    }
}

/// A sheet that doesn't fit its disc's files is a bad CUE sheet, and more
/// subheaders or exceptions than the format can number is too large an
/// archive; the rest are the library's own bookkeeping. A failed read of the disc
/// comes back as the read callback's error, not as a `MapperError`.
impl From<MapperError> for SsStatus {
    fn from(err: MapperError) -> Self {
        match err {
            MapperError::MissingIndex01(_) | MapperError::EmptyCueSheet => {
                SsStatus::InvalidCueSheet
            }
            MapperError::FileCountMismatch(..) => SsStatus::InvalidArgument,
            /*The discs hold more different subheaders or exceptions than
            the format can number.*/
            MapperError::TooManyExceptions | MapperError::TooManySubheaders => {
                SsStatus::ArchiveTooLarge
            }
            MapperError::UnregisteredException(_)
            | MapperError::UnregisteredSubheader(_) => SsStatus::InternalError,
        }
    }
}

/// The status of an error the library carries as `External`: the C
/// layer's own, or `sprite_shrink`'s from decompressing a chunk.
fn external_status(err: Box<dyn StdError + Send + Sync>) -> SsStatus {
    match err.downcast::<FfiError>() {
        Ok(ffi) => ffi.status(),
        Err(err) => match err.downcast::<SpriteShrinkError>() {
            Ok(library) => (*library).into(),
            Err(_) => SsStatus::InternalError,
        },
    }
}

/// The status of a failed write. The only writer is the C layer's, which
/// wraps an `FfiError` in every error it returns.
fn io_status(err: &io::Error) -> SsStatus {
    err.get_ref()
        .and_then(|inner| inner.downcast_ref::<FfiError>())
        .map_or(SsStatus::InternalError, FfiError::status)
}

impl From<ReconstructionError> for SsStatus {
    fn from(err: ReconstructionError) -> Self {
        match err {
            ReconstructionError::InternalError(_)
            | ReconstructionError::ThreadPanic(_)
            | ReconstructionError::ReconstructionFailure => {
                SsStatus::InternalError
            }
            ReconstructionError::SectorOutOfRange { .. } => {
                SsStatus::ReadOutOfRange
            }
            ReconstructionError::HashMismatchError { .. }
            | ReconstructionError::UnsupportedType(_)
            | ReconstructionError::DataLengthMismatch { .. }
            | ReconstructionError::MissingSubheader(_)
            | ReconstructionError::MissingSectorData(_)
            | ReconstructionError::MissingExceptionData
            | ReconstructionError::ExceptionSectorOutOfRange { .. }
            | ReconstructionError::UnknownException(_)
            | ReconstructionError::ExceptionDataOutOfRange { .. }
            | ReconstructionError::UnknownSubheader(_)
            | ReconstructionError::UnorderedIndex(_)
            | ReconstructionError::Manifest(_)
            | ReconstructionError::AudioBlockHashMismatch { .. } => {
                SsStatus::DamagedData
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use sprite_shrink::{check_entry_name, decompress_chunk};

    use super::*;
    use crate::decode::DecodeError;

    fn assert_statuses(cases: Vec<(SpriteShrinkCDError, SsStatus)>) {
        for (error, expected) in cases {
            let message = error.to_string();
            assert_eq!(SsStatus::from(error), expected, "{message}");
        }
    }

    #[test]
    fn errors_reach_c_as_their_status_however_they_are_wrapped() {
        let boxed =
            |e: SpriteShrinkError| SpriteShrinkCDError::External(Box::new(e));
        let host = |e: FfiError| SpriteShrinkCDError::External(Box::new(e));
        let written =
            |e: FfiError| SpriteShrinkCDError::Io(io::Error::other(e));
        // zstd's error for a damaged chunk.
        let damaged =
            || decompress_chunk(b"not a zstd frame", &[], 16).unwrap_err();
        assert_statuses(vec![
            (
                DecodeError::InvalidFormatData(String::new()).into(),
                SsStatus::InvalidArchive,
            ),
            (
                check_entry_name("../disc.bin")
                    .map_err(SpriteShrinkError::from)
                    .unwrap_err()
                    .into(),
                SsStatus::InvalidName,
            ),
            (
                boxed(SpriteShrinkError::External("read failed".into())),
                SsStatus::CallbackError,
            ),
            (boxed(SpriteShrinkError::Cancelled), SsStatus::Cancelled),
            // Boxed as `write_disc` does, and wrapped as a sector read does.
            (boxed(damaged()), SsStatus::DamagedData),
            (damaged().into(), SsStatus::DamagedData),
            (
                ReconstructionError::UnorderedIndex("LBA map").into(),
                SsStatus::DamagedData,
            ),
            (
                ReconstructionError::DataLengthMismatch {
                    sector_type: String::new(),
                    expected: 2,
                    actual: 1,
                }
                .into(),
                SsStatus::DamagedData,
            ),
            (
                ReconstructionError::Manifest(
                    crate::manifest_check::ManifestError::TooManyFiles {
                        files: 100,
                    },
                )
                .into(),
                SsStatus::DamagedData,
            ),
            (
                ReconstructionError::SectorOutOfRange {
                    first: 5,
                    count: 1,
                    total_sectors: 5,
                }
                .into(),
                SsStatus::ReadOutOfRange,
            ),
            (host(FfiError::Cancelled), SsStatus::Cancelled),
            (host(FfiError::Callback(7)), SsStatus::CallbackError),
            (
                host(FfiError::PastEnd { offset: 0, length: 1 }),
                SsStatus::DamagedData,
            ),
            (written(FfiError::Cancelled), SsStatus::Cancelled),
            (written(FfiError::Callback(-1)), SsStatus::CallbackError),
            (written(FfiError::PastLastFile), SsStatus::DamagedData),
            (
                ReconstructionError::HashMismatchError {
                    orig_hash: String::new(),
                    calc_hash: String::new(),
                }
                .into(),
                SsStatus::DamagedData,
            ),
            (
                ReconstructionError::ThreadPanic(String::new()).into(),
                SsStatus::InternalError,
            ),
        ]);
    }

    #[test]
    fn compression_errors_reach_c_as_their_status() {
        assert_statuses(vec![
            (
                CompressError::InputChanged(String::new()).into(),
                SsStatus::VerificationFailed,
            ),
            (
                CompressError::DuplicateDiscName(String::new()).into(),
                SsStatus::InvalidName,
            ),
            (
                crate::parse_cue_sheet("disc", "TRACK 01 AUDIO\n").unwrap_err(),
                SsStatus::InvalidCueSheet,
            ),
            (MapperError::MissingIndex01(1).into(), SsStatus::InvalidCueSheet),
            (MapperError::TooManySubheaders.into(), SsStatus::ArchiveTooLarge),
            (
                AnalysisError::MalformedBin(String::new()).into(),
                SsStatus::InvalidArgument,
            ),
        ]);
    }

    #[test]
    fn a_callback_value_other_than_ok_or_cancelled_is_an_error() {
        FfiError::check(0).unwrap();
        assert!(matches!(FfiError::check(-2), Err(FfiError::Cancelled)));
        for code in [-1, 1, 42, i32::MIN] {
            assert!(
                matches!(FfiError::check(code), Err(FfiError::Callback(c)) if c == code)
            );
        }
    }
}
