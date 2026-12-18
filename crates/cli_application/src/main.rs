//! The primary entry point and dispatcher for the command-line interface.
//!
//! This module orchestrates the entire lifecycle of the application. It is
//! responsible for parsing and validating command-line arguments,
//! organizing input paths, and then dispatching execution to the
//! appropriate operational mode—be it compression, extraction, or
//! metadata retrieval. It serves as the central hub that connects all
//! other components of the CLI application.

use std::{
    fs::{self, create_dir_all},
    path::PathBuf,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use clap::{CommandFactory, FromArgMatches};
use ctrlc::set_handler;
use sprite_shrink::{IsCancelled, check_entry_name};
use tracing::{debug, error, warn};

mod modes;
use modes::{
    compress_modes::run_default_compression, run_extraction, run_info,
    run_verify,
};

mod archive_parser;
use archive_parser::{get_file_header, parse_rom_indices};
mod arg_handling;
use arg_handling::{Args, merge_config_and_args, validate_args};
mod auto_tune;
mod cli_types;
mod error_handling;
use error_handling::{
    LOG_FILE_ONLY, CliError, config_error_report, initiate_logging,
};
mod progress;
mod storage_io;
use crate::{
    cli_types::{Priority, SpriteShrinkConfig},
    modes::compress_modes::run_optical_compression,
    storage_io::{
        LoadedConfig, cleanup_old_logs, config_path, disc_title,
        duplicate_names, entry_name, files_from_dirs, load_config, log_dir,
        organize_paths, parent_dir, unknown_key_warnings,
    },
};
mod utils;
use utils::lower_priority;

#[cfg(feature = "dhat-heap")]
use dhat::Profiler;

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

/// Exit status for a run the user cancelled: 128 plus SIGINT's number, which
/// is what shells report for a command stopped with Ctrl+C.
const EXIT_CANCELLED: u8 = 130;

/// Dispatches the primary application logic based on parsed arguments.
///
/// This function serves as the central controller for the application. It
/// takes the validated command-line arguments and determines which
/// operational mode to execute: compression, extraction, verification or
/// metadata retrieval. It is also responsible for the initial processing of input
/// paths, expanding directories into a list of files to be processed.
///
/// # Arguments
///
/// * `args`: A reference to the `Args` struct, which contains all the
///   user-provided settings and flags that dictate the application's behavior.
/// * `priority`: The priority to compress, extract and verify at.
/// * `running`: An `Arc<AtomicBool>` that is used as a cancellation token.
///   Long-running operations, like compression, will monitor this flag to
///   allow for a graceful shutdown if the user issues a termination signal
///   (e.g., Ctrl+C).
///
/// # Returns
///
/// A `Result` which is:
/// - `Ok(())` if the selected operation completes successfully.
/// - `Err(CliError)` if any part of the process fails, such as invalid path
///   handling, an error within a specific run mode, or invalid argument
///   combinations.
///
/// # Errors
///
/// This function can return an error in several cases, including:
/// - An invalid combination of arguments is provided (e.g., requesting
///   extraction on more than one archive).
/// - An I/O error occurs while collecting files from input directories.
/// - A required argument for a specific mode is missing (e.g., no output
///   path for extraction).a
/// - Any error propagated from the underlying `run_compression`,
///   `run_extraction`, or `run_info` functions.
fn run(
    args: &Args,
    priority: Priority,
    running: Arc<AtomicBool>,
) -> Result<(), CliError> {
    let (mut file_paths, dir_paths) = organize_paths(&args.input);

    if !dir_paths.is_empty() {
        file_paths.extend(files_from_dirs(&dir_paths)?);
    }

    //Listing takes no time worth lowering the priority for.
    if !(args.list || args.metadata) {
        lower_priority(priority);
    }

    if args.verify {
        return verify(&file_paths, args, &running);
    }

    match (args.extract.as_ref(), (args.list || args.metadata)) {
        (Some(extract_str), false) => {
            if file_paths.len() > 1 {
                return Err(CliError::TooManyFiles(
                    "Only one input file is supported for extraction."
                        .to_string(),
                ));
            }
            let file_path = file_paths.first().ok_or(CliError::NoFilesFound)?;

            let file_count = get_file_header(file_path)?.file_count;
            let indices = parse_rom_indices(extract_str, file_count)?;

            let output_path = args.output.as_ref().ok_or_else(|| {
                CliError::MissingFlag(
                    "Output path (-o, --output) is required \
                    for extraction."
                        .to_string(),
                )
            })?;

            debug!("Mode: Extract");
            run_extraction(file_path, output_path, &indices, args, &running)?;
        }

        (None, true) => match file_paths.as_slice() {
            [file_path] => {
                debug!("Mode: Info");
                run_info(file_path, args.metadata || args.json_output)?;
            }
            [] => return Err(CliError::NoFilesFound),
            _ => {
                if !dir_paths.is_empty() {
                    return Err(CliError::DirectoryNotSupported(
                        "Metadata flag does not support ingesting \
                            directories."
                            .to_string(),
                    ));
                }
                return Err(CliError::TooManyFiles(
                    "Only one file is supported with metadata flag."
                        .to_string(),
                ));
            }
        },
        (None, false) => {
            debug!("Mode: Compress");

            /*Verify if the list of files paths is empty, throw error if true. */
            if file_paths.is_empty() {
                return Err(CliError::NoFilesFound);
            }

            check_input_names(&file_paths, &args.mode)?;

            let archive_path = args.archive_path()?;
            /*A bare name like `roms` has an empty parent, which
            parent_dir reads as the current folder.*/
            let out_dir = parent_dir(&archive_path);

            if !out_dir.exists() && !args.force {
                return Err(CliError::InvalidOutputPath);
            }
            create_dir_all(out_dir)?;

            let hash_bit_length = args.hash_bit_length.unwrap_or(64);

            match args.mode.as_str() {
                "optical" => {
                    run_optical_compression(
                        file_paths,
                        &archive_path,
                        args,
                        hash_bit_length,
                        running,
                    )?;
                }
                "default" => {
                    run_default_compression(
                        file_paths,
                        &archive_path,
                        args,
                        hash_bit_length,
                        running,
                    )?;
                }
                _ => return Err(CliError::InvalidMode(args.mode.clone())),
            }
        }

        (Some(_), true) => {
            /*This case is already handled by validate_args.*/
            return Err(CliError::ConflictingArguments(
                "Metadata and extraction modes cannot be used simultaneously."
                    .to_string(),
            ));
        }
    }

    Ok(())
}

/// Runs verify mode on the one archive in `file_paths`.
///
/// # Errors
///
/// Returns `CliError::NoFilesFound` or `CliError::TooManyFiles` unless
/// there is exactly one path, or [`run_verify`]'s errors.
fn verify(
    file_paths: &[PathBuf],
    args: &Args,
    running: &AtomicBool,
) -> Result<(), CliError> {
    let file_path = match file_paths {
        [file_path] => file_path,
        [] => return Err(CliError::NoFilesFound),
        _ => {
            return Err(CliError::TooManyFiles(
                "Only one archive can be verified at a time.".to_string(),
            ));
        }
    };
    debug!("Mode: Verify");
    run_verify(file_path, args, running)
}

/// Checks the names inputs would be stored under: the file name in default
/// mode, the CUE file's stem in optical mode. Each name must pass
/// `check_entry_name`, which the archive writer applies too, so a bad name
/// fails here instead of after compression. And no two inputs may share a
/// name: each archive entry is keyed by name, so all but one would be lost.
///
/// # Errors
///
/// Returns `CliError::UnusableName` for the first input whose name fails
/// `check_entry_name`, or `CliError::DuplicateNames`, listing each shared
/// name and the paths that share it, one name per line.
fn check_input_names(
    file_paths: &[PathBuf],
    mode: &str,
) -> Result<(), CliError> {
    let name_of = if mode == "optical" { disc_title } else { entry_name };
    for path in file_paths {
        if let Some(name) = name_of(path) {
            check_entry_name(&name).map_err(|err| {
                CliError::UnusableName(
                    path.display().to_string(),
                    err.to_string(),
                )
            })?;
        }
    }

    let duplicates = duplicate_names(file_paths, name_of);
    if duplicates.is_empty() {
        return Ok(());
    }

    let lines: Vec<String> = duplicates
        .iter()
        .map(|(name, paths)| {
            let paths: Vec<String> =
                paths.iter().map(|path| path.display().to_string()).collect();
            format!("  {name}: {}", paths.join(", "))
        })
        .collect();
    Err(CliError::DuplicateNames(lines.join("\n")))
}

/// Sets up a handler to gracefully shut down the application on Ctrl+C.
///
/// This function registers a handler that listens for the Ctrl+C signal. When
/// the signal is received, it flips a shared atomic boolean flag from `true`
/// to `false`. This flag can be passed to long-running tasks, allowing them to
/// check for a cancellation request and terminate gracefully instead of
/// abruptly exiting.
///
/// # Returns
///
/// An `Arc<AtomicBool>` that serves as a shared "running" flag. It is
/// initially `true` and will be set to `false` when the user presses Ctrl+C.
fn setup_ctrlc_handler() -> Arc<AtomicBool> {
    let running = Arc::new(AtomicBool::new(true));
    let r = Arc::clone(&running);

    set_handler(move || {
        r.store(false, Ordering::SeqCst);
    })
    .expect("Error setting Ctrl-C handler");

    running
}

/// Reports how `run` ended and picks the process's exit status: success,
/// [`EXIT_CANCELLED`] for a cancellation (including one wrapped in a library
/// error), or failure for any other error.
fn finish(result: Result<(), CliError>) -> ExitCode {
    match result {
        Ok(()) => {
            debug!("Application completed task successfully.");
            ExitCode::SUCCESS
        }
        Err(e) if e.is_cancelled() => {
            warn!("Operation cancelled by user.");
            ExitCode::from(EXIT_CANCELLED)
        }
        Err(e) => {
            //Printed directly, so `--quiet` doesn't hide it.
            error!(target: LOG_FILE_ONLY, "Application encountered an error \
                and has exited. Error: {}", e
            );
            eprintln!("\nError: {e}");
            if let Some(hint) = e.recovery_hint() {
                eprintln!("{hint}");
            }
            ExitCode::FAILURE
        }
    }
}

/// The warning when the config folder can't be found. Windows doesn't read
/// `XDG_CONFIG_HOME`, so the second sentence is for other systems only.
const NO_CONFIG_FOLDER: &str = if cfg!(windows) {
    "Couldn't find the configuration folder (no home directory), so the \
    default settings are used. --ignore-config turns this warning off."
} else {
    "Couldn't find the configuration folder (no home directory), so the \
    default settings are used. A configuration file under $XDG_CONFIG_HOME \
    isn't read either, as finding it needs the home directory. \
    --ignore-config turns this warning off."
};

/// The main entry point for the command-line application.
///
/// This function initializes the application by parsing and validating
/// the command-line arguments provided by the user. Once the
/// arguments are confirmed to be valid, it calls the main `run`
/// function to execute the requested operation, such as compression,
/// extraction, or metadata retrieval.
///
/// # Returns
///
/// A `Result` which is:
/// - `Ok(ExitCode)` once the selected operation has run, with the status
///   [`finish`] picked: non-zero if the operation failed or was cancelled.
/// - `Err(CliError)` if argument parsing, loading the config or starting
///   logging fails. Rust prints the error and exits with status 1.
fn main() -> Result<ExitCode, CliError> {
    #[cfg(feature = "dhat-heap")]
    let _dhat = Profiler::new_heap();

    let running = setup_ctrlc_handler();

    //Receive and validate user specified arguments/flags where applicable.
    let matches = Args::command().get_matches();
    let args = Args::from_arg_matches(&matches)?;

    //Load config from disk if the ignore_config flag isn't provided.
    let (file_cfg, config_warnings) = if args.ignore_config {
        debug!("Ignoring config.");
        (SpriteShrinkConfig::default(), Vec::new())
    } else if let Some(path) = config_path()? {
        match load_config(&path) {
            Ok(LoadedConfig { config, unknown_keys }) => {
                (config, unknown_key_warnings(&path, &unknown_keys))
            }
            Err(CliError::ConfigError(confy::ConfyError::BadTomlData(e))) => {
                //The logger isn't started yet, so this goes straight to stderr.
                let contents = fs::read_to_string(&path).ok();
                eprintln!(
                    "{}",
                    config_error_report(
                        &path,
                        contents.as_deref(),
                        e.message(),
                        e.span()
                    )
                );
                return Ok(ExitCode::FAILURE);
            }
            Err(e @ CliError::ConfigCreate(..)) => {
                /*There was no file, and the one that couldn't be written
                would have held only the defaults.*/
                (
                    SpriteShrinkConfig::default(),
                    vec![format!(
                        "{e}. The default settings are used; --ignore-config \
                    turns this warning off."
                    )],
                )
            }
            Err(e) => {
                //The logger isn't started yet, so this goes straight to stderr.
                eprintln!(
                    "Couldn't load the configuration file {}: {e}",
                    path.display()
                );
                return Ok(ExitCode::FAILURE);
            }
        }
    } else {
        /*No home directory, so there is no config file to find. Use the
        defaults, as --ignore-config does, and say why.*/
        (SpriteShrinkConfig::default(), vec![NO_CONFIG_FOLDER.to_string()])
    };

    /*Determine which options supersede others between the user provided
    flags and the on disk config.*/
    let final_args = merge_config_and_args(&file_cfg, args, &matches);

    let log_level = if final_args.disable_logging {
        "off"
    } else {
        file_cfg.log_level.as_str()
    };

    //Found once: logging and the old-log cleanup both use it.
    let log_dir = log_dir();

    //Initiate logging
    let _guard =
        initiate_logging(final_args.quiet, log_level, log_dir.as_deref())?;

    /*These were found before logging started, so they're printed
    directly, to stderr like the logger's warnings: `--metadata` and
    `--list` print JSON on stdout that must parse.*/
    if !final_args.quiet {
        for warning in &config_warnings {
            eprintln!("{warning}");
        }
    }

    //Cleanup old log files according to retention policy.
    if let Some(log_dir) = &log_dir
        && let Err(e) = cleanup_old_logs(log_dir, file_cfg.log_retention_days)
    {
        warn!("Failed to clean up old log files. Error: {}", e);
    }

    //Further validate and check for conflicting options.
    match validate_args(&final_args, &matches) {
        Ok(()) => {
            debug!("Command-line arguments are valid.");
        }
        Err(e) => {
            //Printed directly, so `--quiet` doesn't hide it.
            error!(target: LOG_FILE_ONLY, error = %e, "Invalid command-line \
                arguments. Please verify input."
            );
            eprintln!("\nError: {e}");

            /*Returned rather than `process::exit`, so `_guard` is dropped
            and the log file gets the error above.*/
            return Ok(ExitCode::FAILURE);
        }
    }

    //Begin application logic.
    Ok(finish(run(&final_args, file_cfg.priority, running)))
}

#[cfg(test)]
mod tests {
    use sprite_shrink::SpriteShrinkError;
    use sprite_shrink_cd::SpriteShrinkCDError;

    use super::*;

    #[test]
    fn a_finished_run_exits_successfully() {
        assert_eq!(finish(Ok(())), ExitCode::SUCCESS);
    }

    #[test]
    fn a_cancelled_run_exits_with_the_cancel_status() {
        let cancelled = [
            CliError::Cancelled,
            CliError::from(SpriteShrinkError::Cancelled),
            CliError::from(SpriteShrinkCDError::from(
                SpriteShrinkError::Cancelled,
            )),
        ];
        for err in cancelled {
            let shown = err.to_string();
            assert_eq!(
                finish(Err(err)),
                ExitCode::from(EXIT_CANCELLED),
                "{shown}"
            );
        }
    }

    #[test]
    fn a_failed_run_exits_with_failure() {
        let failed = [
            CliError::NoFilesFound,
            CliError::from(SpriteShrinkError::External("read".into())),
            CliError::from(SpriteShrinkCDError::from(
                SpriteShrinkError::External("read".into()),
            )),
        ];
        for err in failed {
            let shown = err.to_string();
            assert_eq!(finish(Err(err)), ExitCode::FAILURE, "{shown}");
        }
    }
}
