//! Implements optical compression mode for the command-line application.
//!
//! This module contains `compress_optical_mode`, which reads the CUE sheets
//! and playlists, finds each disc's files, and runs the library's disc
//! compression pipeline over them: analysing and chunking every disc,
//! checking that each rebuilds, and compressing the audio and data.

use std::{
    collections::HashMap,
    fmt::{Debug, Display},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use bitcode::Encode;
use indicatif::ProgressBar;
use sprite_shrink::{
    ChunkOptions, ChunkStorage, CompressOptions, HashType, Hashable, Progress,
    SpriteShrinkError,
};
use sprite_shrink_cd::{
    NO_COLLECTION, CueSheet, DiscInput, SpriteShrinkCDError, SsmdProgress,
    analyse_discs, parse_cue_sheet, split_bins_problem,
};
use tracing::{debug, warn};

use crate::{
    arg_handling::Args,
    auto_tune::{Search, auto_tune_dict},
    error_handling::CliError,
    progress::{CompressionProgress, byte_bar, count_bar, shows_progress},
    storage_io::{InputFiles, has_extension, warn_about_leftover_temps},
    utils::set_priority,
};

/// The window size without `--window` or auto-tune, in bytes.
const DEFAULT_WINDOW_SIZE: u64 = 8 * 1024;

/// The dictionary size without `--dictionary` or auto-tune, in bytes.
const DEFAULT_DICTIONARY_SIZE: u64 = 128 * 1024;

/// Compresses the discs whose CUE sheets are among `file_paths` into the
/// archive at `final_output_path`.
///
/// Each disc is read twice, to sort its sectors and to cut it into chunks
/// and audio blocks. The unique chunks and blocks are kept in memory when
/// the discs fit, as the free-memory check decides; otherwise, or with
/// `--low-memory`, only where each was found is kept, and they're read
/// again from the disc files when they're needed. Every disc is then
/// rebuilt and checked against its hash before anything is compressed.
///
/// `--threads` limits analysis, checking and compression.
///
/// # Errors
///
/// Returns an error if a CUE sheet, playlist or disc file can't be read or
/// is malformed, a disc's files can't be extracted under their names, a
/// disc doesn't rebuild, a disc file changes while it's being compressed,
/// the run is cancelled, or the archive can't be written.
pub(super) fn compress_optical_mode<H>(
    file_paths: Vec<PathBuf>,
    final_output_path: &Path,
    args: &Args,
    hash_type: HashType,
    running: Arc<AtomicBool>,
) -> Result<(), CliError>
where
    H: Hashable + Debug + Display + Encode + Ord,
{
    debug!("Running optical bin/cue compression mode.");

    //Before this run makes a temp file of its own.
    warn_about_leftover_temps([final_output_path]);

    set_priority()?;

    let Discs { inputs: discs, bin_paths, first_file } =
        read_discs(file_paths)?;
    /*Only used to decide whether the discs fit in memory, which a total
    past u64::MAX doesn't.*/
    let total_data_size = discs
        .iter()
        .flat_map(|disc| disc.file_sizes.iter())
        .fold(0_u64, |total, &size| total.saturating_add(size));
    let storage = super::chunk_storage(args, total_data_size);

    let read = disc_reader(bin_paths, first_file);
    let cancelled = move || !running.load(Ordering::SeqCst);

    let threads = args.threads.unwrap_or(0);
    let level = i32::from(args.compression_level);
    let mut window_size =
        args.window.map_or(DEFAULT_WINDOW_SIZE, |size| size.as_u64());
    let mut dictionary_size =
        args.dictionary.map_or(DEFAULT_DICTIONARY_SIZE, |size| size.as_u64());
    let show_progress = shows_progress(args);

    let classifying_bar = byte_bar(
        show_progress,
        total_data_size,
        "Hashing and classifying sectors...",
    );
    let analysed = analyse_discs(discs, read, cancelled, threads, |bytes| {
        classifying_bar.inc(bytes);
    })?;
    classifying_bar.finish_with_message("Sectors hashed and classified.");

    /*Every window trial reuses the classification.*/
    let mut kept = None;
    if args.auto_tune && args.window.is_none() {
        let search = Search::optical_window(DEFAULT_WINDOW_SIZE);
        (window_size, kept) =
            super::tune_window(args, search, storage, |window_size| {
                let options = ChunkOptions {
                    window_size,
                    worker_threads: threads,
                    storage: ChunkStorage::Source,
                };
                let trial = analysed.chunk::<H, _>(options, |_| {})?;
                Ok((
                    trial.test_compression(level, dictionary_size, threads)?,
                    trial,
                ))
            })?;
    }

    let chunked = if let Some(trial) = kept {
        trial
    } else {
        let chunking_bar =
            byte_bar(show_progress, total_data_size, "Chunking discs...");
        let chunked = analysed.chunk::<H, _>(
            ChunkOptions { window_size, worker_threads: threads, storage },
            |bytes| chunking_bar.inc(bytes),
        )?;
        chunking_bar.finish_with_message("Disc chunking complete.");
        chunked
    };
    drop(analysed);

    if args.auto_tune && args.dictionary.is_none() {
        dictionary_size = auto_tune_dict(
            args,
            Search::optical_dictionary(DEFAULT_DICTIONARY_SIZE),
            |dictionary_size| {
                Ok(chunked.test_compression(level, dictionary_size, threads)?)
            },
        )?;
    }

    let verification_bar = byte_bar(
        show_progress,
        chunked.toc().iter().map(|toc| toc.uncompressed_size).sum(),
        "Verifying discs...",
    );
    disc_verification(
        chunked.verify(threads, |bytes| verification_bar.inc(bytes)),
    )?;
    verification_bar.finish_with_message("Disc verification passed!");
    debug!("Disc verification passed!");

    let mut writer = super::temp_writer(final_output_path)?;
    let compression_progress = CompressionProgress::new(args);
    let compressed = chunked.compress(
        CompressOptions {
            compression_level: level,
            dictionary_size,
            dictionary_training: args.dictionary_training.into(),
            worker_threads: threads,
            hash_type: hash_type.id(),
        },
        /*An I/O error, not CliError's, which shows only "I/O Error": the
        compressor passes a write error on as text, and this keeps the
        cause, such as a full disk.*/
        |bytes: &[u8]| writer.write_all(bytes).map_err(SpriteShrinkError::from),
        ssmd_progress(show_progress, compression_progress.callback()),
    )?;
    compression_progress.finish();
    super::note_if_no_dictionary(dictionary_size, compressed.dictionary_size);

    super::finish_archive(
        final_output_path,
        args,
        writer,
        &compressed.prefix,
        total_data_size,
    )
}

/// The discs whose CUE sheets are among the input paths, and their files.
struct Discs {
    /// Each disc's sheet, file sizes and playlist group.
    inputs: Vec<DiscInput>,
    /// Every disc's files, disc by disc.
    bin_paths: Vec<PathBuf>,
    /// Where each disc's files start in `bin_paths`. The library asks for a
    /// file by its disc and its place in the sheet; this turns that into
    /// its place in `bin_paths`.
    first_file: Vec<usize>,
}

/// Returns the callback that reads a disc's file at an offset, given
/// `Discs::bin_paths` and `Discs::first_file`. It can be called from
/// several threads at once, and keeps only a few files open.
fn disc_reader(
    bin_paths: Vec<PathBuf>,
    first_file: Vec<usize>,
) -> impl Fn(usize, usize, u64, &mut [u8]) -> Result<(), CliError>
+ Send
+ Sync
+ 'static {
    let files = InputFiles::new(bin_paths, InputFiles::OPEN_LIMIT);
    move |disc, file, offset, buf| {
        let first = first_file.get(disc).ok_or_else(|| {
            CliError::InternalError(format!("no disc {disc}"))
        })?;
        files.read(first + file, offset, buf)
    }
}

/// Reads the CUE sheets among `file_paths`, and the M3U playlists there
/// that group them, and finds the size of each file a sheet lists.
///
/// # Errors
///
/// Returns an error if a sheet or playlist can't be read, a sheet is
/// malformed, a disc's files can't be extracted under their names, a
/// listed file's size can't be read, or there's no CUE sheet.
fn read_discs(file_paths: Vec<PathBuf>) -> Result<Discs, CliError> {
    let collection_map = playlist_groups(&file_paths)?;

    let mut discs = Vec::new();
    let mut bin_paths = Vec::new();
    let mut first_file = Vec::new();
    for cue_path in
        file_paths.into_iter().filter(|path| has_extension(path, "cue"))
    {
        /*Sheets are decoded lossily. Ones saved as Shift-JIS or Windows-1252
        usually have non-ASCII text only in TITLE, PERFORMER or REM lines,
        which the parser drops. A FILE name that isn't UTF-8 decodes with
        U+FFFD and is then reported as a file that can't be found.*/
        let bytes = fs::read(&cue_path)
            .map_err(|err| CliError::CueRead(cue_path.clone(), err))?;
        let name = cue_path.file_stem().ok_or_else(|| {
            CliError::UnusableName(
                cue_path.display().to_string(),
                "it has no file name".to_string(),
            )
        })?;
        let sheet = parse_cue_sheet(
            &name.to_string_lossy(),
            &String::from_utf8_lossy(&bytes),
        )?;
        check_original_names(&sheet, &cue_path)?;

        /*A sheet's FILE paths are relative to its CUE file's folder.*/
        let cue_dir = cue_path.parent().ok_or_else(|| {
            CliError::InternalError(format!(
                "Could not determine base directory from CUE path: {}",
                cue_path.display()
            ))
        })?;
        first_file.push(bin_paths.len());
        let mut file_sizes = Vec::with_capacity(sheet.files.len());
        for file in &sheet.files {
            let path = cue_dir.join(&file.name);
            let size = fs::metadata(&path)
                .map_err(|err| CliError::BinSize(path.clone(), err))?
                .len();
            file_sizes.push(size);
            bin_paths.push(path);
        }
        let collection_id = collection_map
            .get(&playlist_key(&sheet.source_filename))
            .copied()
            .unwrap_or(NO_COLLECTION);
        discs.push(DiscInput { sheet, file_sizes, collection_id });
    }
    if discs.is_empty() {
        return Err(CliError::NoCueFiles);
    }
    Ok(Discs { inputs: discs, bin_paths, first_file })
}

/// The progress callback for compressing the discs: a bar for the audio
/// blocks, made once the library reports how many there are, and
/// `data_progress` for the data chunks. The audio is compressed first, so
/// the first data report finishes the audio bar.
fn ssmd_progress(
    show_progress: bool,
    data_progress: impl Fn(Progress) + Send + Sync + 'static,
) -> impl Fn(SsmdProgress) + Send + Sync + 'static {
    let audio_bar: OnceLock<ProgressBar> = OnceLock::new();
    move |report| match report {
        SsmdProgress::Audio { total_blocks } => {
            audio_bar.get_or_init(|| {
                count_bar(
                    show_progress,
                    total_blocks,
                    "Compressing audio blocks...",
                )
            });
        }
        SsmdProgress::AudioBlockCompressed => {
            if let Some(bar) = audio_bar.get() {
                bar.inc(1);
            }
        }
        SsmdProgress::Data(report) => {
            if let Some(bar) = audio_bar.get()
                && !bar.is_finished()
            {
                bar.finish_with_message("Audio compression complete.");
            }
            data_progress(report);
        }
    }
}

/// `result`, the discs' verification, as the run reports it: for a disc
/// that doesn't rebuild, the details are printed and the error is "Disc
/// verification failed".
fn disc_verification(
    result: Result<(), SpriteShrinkCDError>,
) -> Result<(), CliError> {
    match result {
        Ok(()) => Ok(()),
        Err(err) if err.is_integrity_mismatch() => {
            eprintln!("Integrity check failed: {err}");
            Err(CliError::InternalError("Disc verification failed".to_string()))
        }
        Err(err) => Err(err.into()),
    }
}

/// Reads the M3U playlists among `file_paths` and returns the group each
/// listed disc belongs to, keyed by [`playlist_key`] of its CUE file stem.
///
/// Each playlist that lists at least one entry gets the next group ID, from
/// 0. Blank lines and `#` comments aren't entries. Playlists are decoded
/// lossily, as CUE sheets are: one saved as Shift-JIS or Windows-1252
/// still groups the discs whose names are ASCII.
///
/// # Errors
///
/// - `CliError::PlaylistRead` for a playlist that can't be read.
/// - `CliError::TooManyPlaylists` for a playlist with entries after the
///   255th: the IDs left are taken by [`NO_COLLECTION`].
fn playlist_groups(
    file_paths: &[PathBuf],
) -> Result<HashMap<String, u8>, CliError> {
    let mut groups = HashMap::new();
    let mut next_id = 0u8;

    for path in file_paths {
        if !(has_extension(path, "m3u") || has_extension(path, "m3u8")) {
            continue;
        }
        let bytes = fs::read(path)
            .map_err(|err| CliError::PlaylistRead(path.clone(), err))?;
        let content = String::from_utf8_lossy(&bytes);
        let keys: Vec<String> = content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| Path::new(line).file_stem())
            .map(|stem| playlist_key(&stem.to_string_lossy()))
            .collect();

        if keys.is_empty() {
            continue;
        }
        if next_id == NO_COLLECTION {
            return Err(CliError::TooManyPlaylists(path.clone()));
        }
        for key in keys {
            groups.insert(key, next_id);
        }
        next_id += 1;
    }

    Ok(groups)
}

/// The key a disc's CUE file stem is grouped by: lowercase, so a playlist
/// line `ONE.cue` groups the disc from `one.cue`, as Windows would open
/// that file from the same line.
fn playlist_key(stem: &str) -> String {
    stem.to_lowercase()
}

/// Checks that a disc's files can be extracted under their own names, as
/// `--split-bins` writes them, before anything is compressed.
///
/// A GD-ROM or a disc with sessions is only extracted that way (see
/// `CueSheet::keeps_layout`), so if its names can't be written back it is
/// refused: it could be archived but never extracted. For any other disc,
/// a warning says it can't be extracted with `--split-bins`.
///
/// # Errors
///
/// Returns `CliError::UnusableName` for a GD-ROM or disc with sessions
/// whose files can't be written back under their names.
fn check_original_names(
    sheet: &CueSheet,
    cue_path: &Path,
) -> Result<(), CliError> {
    let Some(problem) = split_bins_problem(sheet) else {
        return Ok(());
    };
    if sheet.keeps_layout() {
        return Err(CliError::UnusableName(
            cue_path.display().to_string(),
            format!(
                "{problem} GD-ROMs and discs with sessions are only \
                extracted as their original files."
            ),
        ));
    }
    warn!(
        "{}: {problem} It can only be extracted as one BIN, not with \
        --split-bins.",
        cue_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /*Group IDs are a u8 and 255 means no group, so 255 playlists fit. The
    old code wrapped: the 256th got 255 and the 257th shared group 0.*/
    #[test]
    fn playlists_past_the_255th_are_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut paths = Vec::new();
        // Comments and blank lines aren't entries, so this takes no group.
        let comments = tmp.path().join("comments.m3u");
        fs::write(&comments, "#EXTM3U\n\n").unwrap();
        paths.push(comments);
        for set in 0..255 {
            let path = tmp.path().join(format!("set{set}.m3u"));
            fs::write(&path, format!("# set {set}\nset{set}.cue\n")).unwrap();
            paths.push(path);
        }

        let groups = playlist_groups(&paths).unwrap();
        assert_eq!(groups.len(), 255);
        for set in 0..255_u8 {
            assert_eq!(groups[&format!("set{set}")], set);
        }

        let extra = tmp.path().join("SET255.M3U8");
        fs::write(&extra, "set255.cue\n").unwrap();
        paths.push(extra.clone());
        assert!(matches!(
            playlist_groups(&paths),
            Err(CliError::TooManyPlaylists(path)) if path == extra
        ));
    }

    /*Stems were matched exactly, so this line didn't group one.cue,
    though Windows opens one.cue from it.*/
    #[test]
    fn a_playlist_line_groups_its_disc_whatever_the_case() {
        let tmp = tempfile::TempDir::new().unwrap();
        let playlist = tmp.path().join("set.m3u");
        fs::write(
            &playlist,
            "ONE.cue
Two.CUE
",
        )
        .unwrap();

        let groups = playlist_groups(&[playlist]).unwrap();
        assert_eq!(groups.get(&playlist_key("one")), Some(&0));
        assert_eq!(groups.get(&playlist_key("two")), Some(&0));
    }

    /*A playlist that wasn't UTF-8, or couldn't be read, was skipped without
    a word, and its discs weren't grouped.*/
    #[test]
    fn a_playlist_that_isnt_utf8_groups_its_discs_and_one_that_cant_be_read_is_an_error()
     {
        let tmp = tempfile::TempDir::new().unwrap();
        let shift_jis = tmp.path().join("set.m3u");
        // A comment in Shift-JIS ("disc" in katakana), then an ASCII entry.
        fs::write(
            &shift_jis,
            b"# \x83\x66\x83\x42\x83\x58\x83\x4e\ndisc.cue\n",
        )
        .unwrap();
        let groups = playlist_groups(std::slice::from_ref(&shift_jis)).unwrap();
        assert_eq!(groups.get(&playlist_key("disc")), Some(&0));

        // A folder can't be read as a file, on every OS.
        let unreadable = tmp.path().join("folder.m3u");
        fs::create_dir(&unreadable).unwrap();
        assert!(matches!(
            playlist_groups(&[shift_jis, unreadable.clone()]),
            Err(CliError::PlaylistRead(path, _)) if path == unreadable
        ));
    }
}
