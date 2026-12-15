//! Declares the error handling types for the command-line application.
//!
//! This module defines the custom `CliError` enum, which encapsulates
//! all possible failure conditions that can occur within the CLI
//! application. By centralizing error definitions here, the tool
//! provides a clear and consistent error-handling mechanism for all
//! of its command-line operations.

use std::{
    io,
    ops::Range,
    path::{Path, PathBuf},
};

use sprite_shrink::{
    MAX_WINDOW_SIZE, MIN_WINDOW_SIZE, IsCancelled, SpriteShrinkError,
};
use sprite_shrink_cd::{NO_COLLECTION, SpriteShrinkCDError};
use range_parser::RangeError;
use thiserror::Error;
use tracing::{Level, level_filters::LevelFilter, debug, warn};
use tracing_appender::{
    non_blocking::WorkerGuard,
    rolling::{RollingFileAppender, Rotation},
};
use tracing_subscriber::{
    Layer,
    filter::filter_fn,
    fmt::{self, writer::MakeWriterExt},
    prelude::*,
    registry,
};

/// Represents all possible errors that can occur in the application.
///
/// This enum uses `thiserror` to derive the `Error` trait, providing a
/// centralized and descriptive way to handle various failure modes,
/// from I/O issues to invalid arguments and internal logic failures.
/// Each variant corresponds to a specific error condition encountered
/// during the application's runtime.
#[derive(Error, Debug)]
pub enum CliError {
    #[error("I/O Error")]
    IoError(#[from] io::Error),

    #[error("Provided path does not exist. {0}")]
    InvalidPath(String),

    #[error(
        "Provided output path does not exist. \
        Use force flag to create parent directory."
    )]
    InvalidOutputPath,

    #[error("Invalid ROM index range format. {0}")]
    InvalidFormRomRange(String),

    #[error("Invalid ROM index range. {0}")]
    InvalidRomIndex(String),

    #[error("Required flag missing. {0}")]
    MissingFlag(String),

    #[error("The provided input paths contain no files.")]
    NoFilesFound,

    #[error(
        "Optical mode needs a .cue file for each disc; none were found \
        in the input paths."
    )]
    NoCueFiles,

    #[error(
        "{} would be playlist {max_plus_one}, but an archive holds at most \
         {max} playlists.",
        .0.display(),
        max = NO_COLLECTION,
        max_plus_one = u16::from(NO_COLLECTION) + 1
    )]
    TooManyPlaylists(PathBuf),

    #[error(
        "Can't read the CUE sheet {path}: {err}",
        path = .0.display(),
        err = .1
    )]
    CueRead(PathBuf, #[source] io::Error),

    #[error(
        "Can't find the size of the disc file {path}: {err}",
        path = .0.display(),
        err = .1
    )]
    BinSize(PathBuf, #[source] io::Error),

    #[error(
        "Can't read the playlist {path}: {err}",
        path = .0.display(),
        err = .1
    )]
    PlaylistRead(PathBuf, #[source] io::Error),

    #[error("Files with duplicate file names aren't allowed.\n{0}")]
    DuplicateNames(String),

    #[error(
        "The archive would write two files to one name: {0}. The \
    archive may be damaged."
    )]
    ClashingNames(String),

    #[error(
        "Two files would be written to one name: {0}. A disc's \
    original files can share names with another disc's; extract each disc \
    into its own folder, one -e at a time."
    )]
    ClashingDiscFiles(String),

    #[error(
        "These files are already in the output folder:\n{0}\nUse \
    --force to replace them."
    )]
    FilesExist(String),

    #[error("{0} can't be archived. {1}")]
    UnusableName(String, String),

    #[error(
        "{disc} can't be extracted as its original files. {reason} \
    {hint}"
    )]
    UnsplittableDisc { disc: String, reason: String, hint: &'static str },

    #[error("This operation requires at least two input files.")]
    NotEnoughFiles,

    #[error("Too many input files: {0}")]
    TooManyFiles(String),

    #[error("File already exists: {0}. Use --force to overwrite.")]
    FileExistsError(PathBuf),

    #[error("Directories are not supported for this operation: {0}")]
    DirectoryNotSupported(String),

    #[error("Conflicting arguments provided: {0}")]
    ConflictingArguments(String),

    #[error("An internal logic error occurred: {0}")]
    InternalError(String),

    #[error("Library error: {0}")]
    SpriteShrinkError(SpriteShrinkError),

    #[error("Library error: {0}")]
    SpriteShrinkCDError(#[from] SpriteShrinkCDError),

    #[error("Range parse error {0}")]
    RangeParse(#[from] RangeError),

    #[error("Failed to set thread priority: {0}")]
    ThreadPriority(#[from] thread_priority::Error),

    #[error("Hash bit length error {0}")]
    InvalidHashBitLength(String),

    #[error("Confy config error {0}")]
    ConfigError(#[from] confy::ConfyError),

    #[error("Couldn't create the configuration file {0}: {1}")]
    ConfigCreate(PathBuf, #[source] io::Error),

    #[error(
        "Not enough space in {}: {} ({needed} bytes) needed, {} ({available} \
        bytes) free.",
        dir.display(),
        bytesize::ByteSize::b(*needed),
        bytesize::ByteSize::b(*available)
    )]
    NotEnoughSpace { dir: PathBuf, needed: u64, available: u64 },

    #[error("Argument parsing error: {0}")]
    ArgumentParsing(#[from] clap::Error),

    #[error(
        "Data integrity check failed: {0}. \
    The archive file may be corrupt."
    )]
    DataIntegrity(String),

    #[error("{0} failed verification: {1}")]
    VerificationFailed(String, Box<CliError>),

    #[error("Logging Error {0}")]
    LoggingError(#[from] tracing::dispatcher::SetGlobalDefaultError),

    #[error("Logging Subscriber Error {0}")]
    LoggingSubscriberError(#[from] tracing_subscriber::util::TryInitError),

    #[error("Serde json error {0}")]
    SerdeJsonError(#[from] serde_json::Error),

    #[error("Operation cancelled by user.")]
    Cancelled,

    #[error("Invalid mode specified. {0}")]
    InvalidMode(String),

    #[error("Unsupported format ID {0} in the archive header")]
    InvalidFormatID(u16),

    #[error(
        "Window size {0} is outside the supported range of {min} to {max} \
         bytes",
        min = MIN_WINDOW_SIZE,
        max = MAX_WINDOW_SIZE
    )]
    InvalidWindowSize(u64),
}

/// Converts a library-level `SpriteShrinkError` into a `CliError`.
///
/// This implementation allows for the ergonomic propagation of errors from the
/// core `sprite_shrink` library up to the command-line application layer. It
/// ensures that library-specific errors are wrapped in a `CliError` variant,
/// making them easy to handle within the application's main error-handling
/// logic.
///
/// A special case is handled for `SpriteShrinkError::Cancelled` to ensure that
/// user-initiated cancellations are correctly propagated as
/// `CliError::Cancelled`.
impl From<SpriteShrinkError> for CliError {
    fn from(err: SpriteShrinkError) -> Self {
        match err {
            SpriteShrinkError::Cancelled => CliError::Cancelled,
            _ => CliError::SpriteShrinkError(err),
        }
    }
}

/// The only archive format the `2.0.0-alpha1` release wrote, which this
/// version no longer reads.
const FORMAT_2_0: u32 = 0x0002_0000;

impl CliError {
    /// What to do about an archive in a format this version no longer
    /// reads, to print after the error: format 2.0, written only by
    /// the `2.0.0-alpha1` release.
    #[must_use]
    pub fn recovery_hint(&self) -> Option<&'static str> {
        let (CliError::SpriteShrinkError(error)
        | CliError::SpriteShrinkCDError(SpriteShrinkCDError::SpriteShrink(
            error,
        ))) = self
        else {
            return None;
        };
        (error.unsupported_version()? == FORMAT_2_0).then_some(
            "This archive was made by SpriteShrink 2.0.0-alpha1. Extract it \
            with that version, then compress the files again with this one.",
        )
    }
}

/// Checks if the error represents a user-initiated cancellation.
///
/// This implementation of the `IsCancelled` trait allows the application to
/// distinguish between regular errors and a cancellation event (e.g., the user
/// pressing Ctrl+C). It is used to ensure that the application can shut down
/// gracefully without treating a cancellation as a critical failure.
///
/// # Returns
///
/// * `true` for `CliError::Cancelled`, and for a library error that is
///   itself a cancellation. Optical compression returns a cancelled FLAC
///   step as `SpriteShrinkCDError::SpriteShrink(Cancelled)`.
/// * `false` for all other errors.
impl IsCancelled for CliError {
    fn is_cancelled(&self) -> bool {
        match self {
            CliError::Cancelled => true,
            CliError::SpriteShrinkError(err) => err.is_cancelled(),
            CliError::SpriteShrinkCDError(err) => err.is_cancelled(),
            _ => false,
        }
    }
}

/// This function sets up a dual-layered logging system using the `tracing`
/// crate. It is responsible for:
///
/// 1.  **Console Logging**: A layer that writes warnings and errors to
///     standard error and other messages to standard output, so `--list`
///     and `--metadata` output stays parseable. `quiet` turns it off.
///     Events with the target [`LOG_FILE_ONLY`] are left out.
/// 2.  **File Logging**: A layer that writes logs in JSON format to a
///     rolling daily log file (`debug.log`). This file is stored in a
///     platform specific local data directory, at `file_log_level`.
///
/// The file logger uses a non-blocking writer to minimize performance
/// impact. The returned `WorkerGuard`, if any, must be kept in scope for the
/// duration of the application's life to ensure that all log messages
/// are flushed to disk before the program exits.
///
/// # Arguments
///
/// * `quiet`: If `true`, console logging is off; otherwise it shows
///   `INFO` and above.
/// * `file_log_level`: `"error"`, `"warning"`, `"info"`, `"debug"` or
///   `"off"` (no log file). Anything else logs errors and warns about it.
/// * `log_dir`: The folder for the log file, or `None` if there is no home
///   directory to find it from. Then there is no log file, and a warning
///   says so unless `file_log_level` is `"off"`.
///
/// # Returns
///
/// A `Result` which is:
/// - `Ok(Some(guard))` when the log file is on: the guard for the
///   non-blocking file writer, which the caller must hold onto.
/// - `Ok(None)` when it's off.
/// - `Err(CliError)` if the logging system cannot be initialized.
///
/// # Errors
///
/// This function will return an error if another global logging subscriber
/// has already been set, or if there is an issue initializing the tracing
/// dispatcher.
pub fn initiate_logging(
    quiet: bool,
    file_log_level: &str,
    log_dir: Option<&Path>,
) -> Result<Option<WorkerGuard>, CliError> {
    let console_level =
        if quiet { LevelFilter::OFF } else { LevelFilter::INFO };

    /*Warnings and errors go to stderr: `--list` and `--metadata` print
    JSON on stdout, which must parse.*/
    /*One filter, not two `with_filter` calls: nested per-layer filters lose
    the level hint, so tracing could no longer skip a disabled `debug!` at
    its call site. The hint only informs tracing; the closure still has to
    check the level.*/
    let console_filter = filter_fn(move |metadata| {
        *metadata.level() <= console_level && metadata.target() != LOG_FILE_ONLY
    })
    .with_max_level_hint(console_level);
    let console_layer = fmt::layer()
        .with_writer(
            std::io::stderr
                .with_max_level(Level::WARN)
                .or_else(std::io::stdout),
        )
        .without_time()
        .with_level(false)
        .with_target(false)
        .with_filter(console_filter);

    /*Decided once: no log file (off), one that can't be made (no folder,
    or the folder or file can't be created), or one to write. `build`
    creates the folder and the first file, and returns the error that
    `rolling::daily` would panic with.*/
    let appender = match (file_log_level, log_dir) {
        ("off", _) => Ok(None),
        (_, None) => Err("no home directory".to_owned()),
        (_, Some(dir)) => RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("debug.log")
            .build(dir)
            .map(Some)
            .map_err(|e| format!("{}: {e}", dir.display())),
    };
    let file_appender = match appender {
        Ok(Some(file_appender)) => file_appender,
        no_file => {
            registry().with(console_layer).try_init()?;
            if let Err(why) = no_file {
                warn!(
                    "Couldn't use a folder for the log file ({why}), so nothing \
                    is logged to a file."
                );
            } else {
                debug!("Log file disabled.");
            }
            return Ok(None);
        }
    };

    let (non_blocking_writer, guard) =
        tracing_appender::non_blocking(file_appender);

    let mut warning_flag = false;

    let log_file_level = match file_log_level {
        "error" => LevelFilter::ERROR,
        "warning" => LevelFilter::WARN,
        "info" => LevelFilter::INFO,
        "debug" => LevelFilter::DEBUG,
        _ => {
            warning_flag = true;
            LevelFilter::ERROR
        }
    };

    let file_layer = fmt::layer()
        .json()
        .with_writer(non_blocking_writer)
        .with_filter(log_file_level);

    //The console layer goes first in both branches, so it has one type.
    registry().with(console_layer).with(file_layer).try_init()?;

    if warning_flag {
        warn!(
            "Invalid log level provided in config. \
        Defaulting level to ERROR."
        );
    } else {
        debug!("Log file enabled.");
    }

    Ok(Some(guard))
}

/// The target for log events meant only for the log file, such as an
/// error that is also printed to stderr directly (which `--quiet` doesn't
/// hide). The console layer skips them.
pub const LOG_FILE_ONLY: &str = "sprite_shrink::log_file_only";

/// The report for a configuration file at `path` that doesn't load:
/// `message` is the parser's reason, and `span` the bytes of `contents`
/// (the file, if it could be read) it points at. The line it's on is shown
/// with a caret under the column. Printed to stderr before logging starts.
pub fn config_error_report(
    path: &Path,
    contents: Option<&str>,
    message: &str,
    span: Option<Range<usize>>,
) -> String {
    let location = contents
        .zip(span)
        .and_then(|(contents, span)| {
            let (line, col) = offset_to_line_col(contents, span.start);
            /*`split` rather than `lines`, which drops the empty line after
            a final newline: an error at the end of the file points there.*/
            let text = contents.split('\n').nth(line.checked_sub(1)?)?;
            let text = text.strip_suffix('\r').unwrap_or(text);
            let caret = " ".repeat(col.saturating_sub(1));
            Some(format!(
                "Error is on line {line}, column {col}:\n\n  \
                \x1b[93m{text}\x1b[0m\n  \x1b[91;1m{caret}^\x1b[0m\n"
            ))
        })
        .unwrap_or_default();
    format!(
        "There's an issue with your configuration file.\nFile: {}\n{location}{}",
        path.display(),
        message.trim_end()
    )
}

/// Converts a byte offset within a string slice to a 1-based line and column
/// number.
///
/// This utility function is useful for creating human-readable error messages
/// that point to a specific location in a text file, such as a configuration
/// file. It iterates through the string's characters to calculate the line and
/// column corresponding to the given byte offset.
///
/// # Arguments
///
/// * `contents`: A string slice representing the full content of the file or
///   text.
/// * `offset`: The byte offset (`usize`) from the beginning of the string to
///   find the location of.
///
/// # Returns
///
/// A tuple `(usize, usize)` containing the 1-based line number and column
/// number.
pub fn offset_to_line_col(contents: &str, offset: usize) -> (usize, usize) {
    let mut line = 1;
    let mut col = 1;

    for (i, char) in contents.char_indices() {
        if i >= offset {
            break;
        }
        if char == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_of_the_input_is_line_1_column_1() {
        assert_eq!(offset_to_line_col("abc", 0), (1, 1));
        assert_eq!(offset_to_line_col("", 0), (1, 1));
    }

    #[test]
    fn columns_count_within_a_line() {
        assert_eq!(offset_to_line_col("abc", 2), (1, 3));
    }

    #[test]
    fn a_newline_starts_the_next_line() {
        let text = "ab\ncd";
        assert_eq!(offset_to_line_col(text, 2), (1, 3));
        assert_eq!(offset_to_line_col(text, 3), (2, 1));
        assert_eq!(offset_to_line_col(text, 4), (2, 2));
    }

    #[test]
    fn a_crlf_ending_starts_the_next_line() {
        // The `\r` is the last column of its line.
        let text = "ab\r\ncd";
        assert_eq!(offset_to_line_col(text, 2), (1, 3));
        assert_eq!(offset_to_line_col(text, 4), (2, 1));
    }

    #[test]
    fn the_end_of_the_input_is_just_past_its_last_character() {
        assert_eq!(offset_to_line_col("ab\ncd", 5), (2, 3));
        assert_eq!(offset_to_line_col("ab\n", 3), (2, 1));
        // An offset past the end stops there too.
        assert_eq!(offset_to_line_col("ab", 99), (1, 3));
    }

    #[test]
    fn a_multibyte_character_is_one_column() {
        // `é` is 2 bytes, so `x` starts at byte 2.
        assert_eq!(offset_to_line_col("éx", 2), (1, 2));
    }

    #[test]
    fn an_error_at_the_end_of_the_file_still_shows_its_line() {
        let contents = "compression_level = [\n";
        let len = contents.len();
        let report = config_error_report(
            Path::new("c.toml"),
            Some(contents),
            "unclosed",
            Some(len..len),
        );
        assert!(report.contains("Error is on line 2, column 1:"), "{report}");
    }
}
