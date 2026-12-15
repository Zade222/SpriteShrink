//! Provides all file system input/output operations for the application.
//!
//! This module abstracts the complexities of interacting with the file
//! system. It includes functions for reading from and writing to files,
//! checking for file and directory existence, organizing input paths,
//! and collecting all files from a set of directories. All functions are
//! designed to be robust and provide clear error handling.

use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, DirEntry, File, TryLockError, metadata, read_dir, remove_file},
    io::{self, BufWriter, Seek, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use bytesize::ByteSize;
use directories::ProjectDirs;
use tempfile::{Builder, NamedTempFile};
use tracing::{debug, warn};

use crate::{
    cli_types::{APPIDENTIFIER, SpriteShrinkConfig},
    error_handling::CliError,
};

/// The default, commented configuration file, from `default_config.toml`
/// next to this file.
///
/// It is written to the config path when the application runs for the
/// first time and no configuration exists, so each option is explained
/// for users to customize. Its values must match
/// `SpriteShrinkConfig::default()`.
const DEFAULT_CONFIG_WITH_COMMENTS: &str = include_str!("default_config.toml");

/// Why `files_from_dirs` skips a directory entry of type `file_type`, for
/// the warning it logs. `None` for a regular file, which isn't skipped.
///
/// `DirEntry::file_type` doesn't follow symbolic links, so a link reports
/// as a link even when it points at a file or a folder.
fn skip_reason(file_type: fs::FileType) -> Option<&'static str> {
    if file_type.is_file() {
        None
    } else if file_type.is_symlink() {
        Some("symbolic links aren't followed")
    } else if file_type.is_dir() {
        Some("folders inside an input folder aren't searched")
    } else {
        Some("it isn't a regular file")
    }
}

/// Sorts input paths into separate vectors of files and directories.
///
/// This function iterates over a slice of `PathBuf`s and categorizes
/// each path based on whether it points to a file or a directory. Paths
/// that do not exist or are not files or directories are ignored.
///
/// # Arguments
///
/// * `input_paths`: A slice of `PathBuf` objects to be organized.
///
/// # Returns
///
/// A tuple with two `Vec<PathBuf>`:
/// - The first vector contains all valid paths to files.
/// - The second vector contains all valid paths to directories.
pub fn organize_paths(input_paths: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    //Create vector to store file paths.
    let mut file_paths = Vec::new();

    //Create vector to store directory paths.
    let mut dir_paths = Vec::new();

    /*For each path in the provided input_paths variable:
    - If path is a directory, add that path to the directory paths vector.
    - If path is a file, add that path to the file paths vector.*/
    for path in input_paths {
        if path.is_dir() {
            dir_paths.push(path.clone());
        } else if path.is_file() {
            file_paths.push(path.clone());
        }
    }

    /*Return tuple containing the file and directory path vectors. */
    (file_paths, dir_paths)
}

/// The name of the entry an input file becomes inside an SSMC archive,
/// which is the input's file name without its folder, so `x/a.bin` and
/// `y/a.bin` both become `a.bin`.
pub fn entry_name(path: &Path) -> Option<String> {
    path.file_name().map(|name| name.to_string_lossy().into_owned())
}

/// Whether `path`'s extension is `extension` in any case, so `B.CUE` is a
/// CUE sheet as much as `a.cue`. `extension` is given without the dot.
pub fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|found| found.eq_ignore_ascii_case(extension))
}

/// The path compression writes its archive to: `output` with `.ssmc`
/// appended, or `.ssmd` in optical mode, unless it already ends in that
/// extension in any case. Any other extension is kept, so `roms.v2` gives
/// `roms.v2.ssmc`.
///
/// # Errors
///
/// Returns `CliError::InvalidPath` if `output` has no file name to add
/// the extension to, such as `..` or `/`.
pub fn archive_path(output: &Path, mode: &str) -> Result<PathBuf, CliError> {
    let extension = if mode == "optical" { "ssmd" } else { "ssmc" };
    if has_extension(output, extension) {
        return Ok(output.to_path_buf());
    }
    let Some(name) = output.file_name() else {
        return Err(CliError::InvalidPath(format!(
            "The output path {} has no file name for the archive.",
            output.display()
        )));
    };
    let mut name = name.to_owned();
    name.push(".");
    name.push(extension);
    Ok(output.with_file_name(name))
}

/// The title a disc is stored under in an SSMD archive: its CUE file's stem,
/// cut to the 255 characters `parse_cue` keeps. `None` for a file that
/// isn't a CUE sheet, since only CUE sheets become discs.
pub fn disc_title(path: &Path) -> Option<String> {
    if !has_extension(path, "cue") {
        return None;
    }
    path.file_stem()
        .map(|stem| stem.to_string_lossy().chars().take(255).collect())
}

/// Finds input files that would be stored under the same name, as `name_of`
/// names them, and returns each shared name with its paths, sorted by name.
/// The archive keeps one entry per name, so all but one would be lost.
///
/// Names that differ only in case count as the same: Windows and macOS
/// would extract them to one file. A group is reported under the first
/// name seen, and every path in it is listed.
///
/// The same file given twice, such as through its folder and on its own,
/// isn't a conflict: both paths lead to one file.
pub fn duplicate_names(
    paths: &[PathBuf],
    name_of: impl Fn(&Path) -> Option<String>,
) -> Vec<(String, Vec<PathBuf>)> {
    /*Keyed by the lowercase name, holding the first spelling seen and each
    path with where it leads.*/
    let mut by_name: BTreeMap<String, (String, Vec<(PathBuf, PathBuf)>)> =
        BTreeMap::new();

    for path in paths {
        let Some(name) = name_of(path) else { continue };
        /*Compare where paths lead, not how they're spelled. A path that
        can't be resolved is compared as given.*/
        let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        let (_, same_name) = by_name
            .entry(name.to_lowercase())
            .or_insert_with(|| (name, Vec::new()));
        if !same_name.iter().any(|(_, other)| *other == resolved) {
            same_name.push((path.clone(), resolved));
        }
    }

    by_name
        .into_values()
        .filter(|(_, same_name)| same_name.len() > 1)
        .map(|(name, same_name)| {
            (name, same_name.into_iter().map(|(path, _)| path).collect())
        })
        .collect()
}

/// Collects all regular file paths from a slice of directories.
///
/// This function iterates over a list of directory paths and gathers
/// all entries that are regular files. It performs a shallow search,
/// meaning it does not recurse into subdirectories. Symbolic links are
/// ignored to prevent duplicate processing. Each skipped entry is logged
/// with the reason it was skipped.
///
/// # Arguments
///
/// * `dir_paths`: A slice of `PathBuf`s for directories to scan.
///
/// # Returns
///
/// A `Result` which is:
/// - `Ok(Vec<PathBuf>)` containing a list of all regular files found.
/// - `Err(CliError)` if reading any of the directories fails.
pub fn files_from_dirs(
    dir_paths: &[PathBuf],
) -> Result<Vec<PathBuf>, CliError> {
    /*Create mutable vector file_paths and then for each path in dir_paths:
    - Read the directory for entries. or each entry found:
        - Check if each entry is a file.
        - If yes add that path to the file_path vector.*/
    dir_paths.iter().try_fold(Vec::new(), |mut file_paths, dir_path| {
        for entry_result in fs::read_dir(dir_path)? {
            let entry = entry_result?;
            let path = entry.path();
            match entry.file_type() {
                Ok(file_type) => match skip_reason(file_type) {
                    None => file_paths.push(path),
                    Some(reason) => {
                        warn!("Ignoring {}: {reason}", path.display());
                    }
                },
                Err(err) => warn!(
                    "Ignoring {}: its type couldn't be read: {err}",
                    path.display()
                ),
            }
        }
        //Return vector of file paths.
        Ok(file_paths)
    })
}

/// The most bytes of the final file name that go into its temp file's
/// name. File systems commonly allow 255 bytes per name, and an entry name
/// can use all of them, so the temp name can't hold the whole of it.
const TEMP_NAME_MAX: usize = 64;

/// The random characters in a temp file's name, between the final name
/// and `.tmp`.
const TEMP_RANDOM_LEN: usize = 6;

/// Writes the file at `final_path` through a temp file in the same folder,
/// so `final_path` is either left as it was or replaced by the complete
/// new file.
///
/// `write` gets a `BufWriter` with `buffer_size` bytes of buffer over the
/// temp file. When it returns `Ok`, the buffer is flushed, and only then is
/// the temp file renamed over `final_path`. On any error, from `write`,
/// the flush or the rename, the temp file is deleted.
///
/// The temp file is named `.<final name>.<random>.tmp`, with the final name
/// cut to [`TEMP_NAME_MAX`] bytes, and is opened with create-new. It never
/// replaces or writes through a file that is already there, a symbolic
/// link included. A process killed outright leaves its temp file behind.
///
/// With [`ExistingFile::Refuse`], the rename fails if `final_path` exists
/// by then, even if it appeared while `write` ran, so a file is never
/// replaced without `--force`. See [`persist`].
///
/// The data isn't synced to disk before the rename, so after a power cut
/// the file may be empty or short, depending on the file system.
///
/// # Errors
///
/// Returns `write`'s error, `CliError::FileExistsError` if `final_path`
/// exists and `existing` is `Refuse`, or the I/O error if the temp file
/// can't be created, flushed or renamed.
pub fn write_via_temp<E>(
    final_path: &Path,
    existing: ExistingFile,
    buffer_size: usize,
    write: impl FnOnce(&mut BufWriter<NamedTempFile>) -> Result<(), E>,
) -> Result<(), E>
where
    E: From<io::Error> + From<CliError>,
{
    let tmp = create_temp(final_path)?;
    let tmp = write_buffered(tmp, buffer_size, write)?;
    persist(tmp, final_path, existing)
}

/// [`write_via_temp`] for data split across several files: `parts` gives
/// each file's final path and length in bytes, in order.
///
/// `write` gets a `BufWriter` over a [`SplitWriter`], which fills each
/// temp file with its length before moving to the next. Once `write`
/// returns `Ok` and every file has its full length, the temp files are
/// renamed in order. If a rename fails, the files renamed before it stay;
/// the rest are deleted, as are all of them on any earlier error.
///
/// # Errors
///
/// Returns `write`'s error; `CliError::DataIntegrity` if `write` wrote
/// fewer bytes than the parts add up to, or an I/O error of kind
/// `InvalidData` if it wrote more; or [`write_via_temp`]'s errors for any
/// of the files.
pub fn write_split_via_temp<E>(
    parts: &[(PathBuf, u64)],
    existing: ExistingFile,
    buffer_size: usize,
    write: impl FnOnce(&mut BufWriter<SplitWriter>) -> Result<(), E>,
) -> Result<(), E>
where
    E: From<io::Error> + From<CliError>,
{
    let files = parts
        .iter()
        .map(|(path, len)| Ok((create_temp(path)?, *len)))
        .collect::<io::Result<Vec<_>>>()?;
    let split =
        write_buffered(SplitWriter { files, current: 0 }, buffer_size, write)?;
    if let Some((tmp, left)) = split.files.iter().find(|(_, left)| *left > 0) {
        return Err(CliError::DataIntegrity(format!(
            "{} was {left} bytes short",
            tmp.path().display()
        ))
        .into());
    }
    for ((tmp, _), (final_path, _)) in split.files.into_iter().zip(parts) {
        persist::<E>(tmp, final_path, existing)?;
    }
    Ok(())
}

/// Writes across a list of temp files, filling each with its length before
/// moving to the next. See [`write_split_via_temp`].
#[derive(Debug)]
pub struct SplitWriter {
    /// Each temp file, with the bytes it still needs.
    files: Vec<(NamedTempFile, u64)>,
    /// The file being written.
    current: usize,
}

impl Write for SplitWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        //Files that are full, including any of length 0, are skipped.
        while let Some((_, 0)) = self.files.get(self.current) {
            self.current += 1;
        }
        let Some((file, left)) = self.files.get_mut(self.current) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "more data than the files' lengths add up to",
            ));
        };
        /*A u64 that doesn't fit in usize is larger than buf, so min picks
        buf's length.*/
        let len = usize::try_from(*left)
            .map_or(buf.len(), |left| left.min(buf.len()));
        //len is at most buf's length, so this is all of the slice it names.
        let written = file.write(buf.get(..len).unwrap_or(buf))?;
        *left -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.files.iter_mut().try_for_each(|(file, _)| file.flush())
    }
}

/// Creates the temp file that [`write_via_temp`] writes `final_path`
/// through, in the same folder.
fn create_temp(final_path: &Path) -> io::Result<NamedTempFile> {
    /*The temp file has to be on the same file system as final_path for the
    rename to replace it in one step.*/
    let dir = parent_dir(final_path);

    let prefix = temp_prefix(final_path);
    let mut builder = Builder::new();
    builder.prefix(&prefix).suffix(".tmp").rand_bytes(TEMP_RANDOM_LEN);
    /*tempfile creates files only the owner can read (0o600). Ask for what
    File::create asks for, so the finished file gets the usual permissions
    (0o666 less the umask).*/
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));

    let tmp = builder.tempfile_in(dir)?;
    /*Held until the file is renamed or deleted, so `leftover_temps` in
    another run can tell this one is still writing it. `lock` waits rather
    than failing if such a run is probing the file at this moment; a probe
    holds its lock only to read the size. On a file system that can't lock
    files, only that check is lost.*/
    if let Err(e) = tmp.as_file().lock() {
        debug!("Couldn't lock {}: {e}", tmp.path().display());
    }
    Ok(tmp)
}

/// A temp file found by [`leftover_temps`].
#[derive(Debug, PartialEq, Eq)]
pub struct LeftoverTemp {
    pub path: PathBuf,
    pub size: u64,
    pub ownership: Ownership,
}

/// What the lock check says about a [`LeftoverTemp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ownership {
    /// Its lock was free, so no run on this machine is writing it.
    Abandoned,
    /// It couldn't be locked, so a live run may still be writing it.
    Unknown,
}

/// The temp files [`write_via_temp`] made for any of `final_paths` that no
/// run seems to be writing: in each path's folder, named as
/// [`create_temp`] names them, not empty, and not locked. A run holds the
/// lock on its temp files until it renames or deletes them, so where the
/// file system supports locks, these were left by a run that was killed.
/// A matching file that can't be locked at all is listed as
/// [`Ownership::Unknown`].
///
/// Limits:
/// - Temp names keep only the first [`TEMP_NAME_MAX`] bytes of the final
///   name, so outputs whose names share those bytes match each other's
///   temp files.
/// - NFS mounted with `local_lock` keeps locks on each machine, so a temp
///   file another machine is writing looks abandoned.
/// - A temp file is locked just after it's created. Empty files are
///   skipped, which covers that moment.
///
/// Call it before the run creates any temp file, so none of its own can be
/// listed. Each folder is listed once; a folder that doesn't exist has
/// none. A file that can't be checked is skipped (logged at debug level).
/// The files are sorted by path.
///
/// # Errors
///
/// An I/O error if a folder that exists can't be listed.
pub fn leftover_temps<'a>(
    final_paths: impl IntoIterator<Item = &'a Path>,
) -> io::Result<Vec<LeftoverTemp>> {
    let mut prefixes: BTreeMap<&Path, HashSet<String>> = BTreeMap::new();
    for path in final_paths {
        prefixes.entry(parent_dir(path)).or_default().insert(temp_prefix(path));
    }

    let mut found = Vec::new();
    for (dir, prefixes) in prefixes {
        let entries = match read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    debug!("Couldn't read an entry in {}: {e}", dir.display());
                    continue;
                }
            };
            if let Some(temp) = check_candidate(&entry, &prefixes) {
                found.push(temp);
            }
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// `entry` as a [`LeftoverTemp`], or `None` if it isn't a temp file for
/// one of `prefixes`, is empty, is locked by a live run, or can't be
/// checked (logged at debug level). See [`leftover_temps`].
fn check_candidate(
    entry: &DirEntry,
    prefixes: &HashSet<String>,
) -> Option<LeftoverTemp> {
    let name = entry.file_name();
    let stem = name.to_str()?.strip_suffix(".tmp")?;
    let split = stem.len().checked_sub(TEMP_RANDOM_LEN)?;
    let (prefix, random) = (stem.get(..split)?, stem.get(split..)?);
    if !random.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || !prefixes.contains(prefix)
    {
        return None;
    }

    let path = entry.path();
    let checked = (|| {
        if !entry.file_type()?.is_file() {
            return Ok(None);
        }
        let file = File::open(&path)?;
        /*Shared, so the file can stay open read-only: NFS turns these locks
        into fcntl locks, where an exclusive one needs write access. It
        still can't be taken while the writer holds its exclusive lock. It's
        released when `file` is dropped.*/
        let ownership = match file.try_lock_shared() {
            Ok(()) => Ownership::Abandoned,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => {
                debug!("Couldn't lock {}: {e}", path.display());
                Ownership::Unknown
            }
        };
        let size = file.metadata()?.len();
        Ok::<_, io::Error>((size > 0).then_some((size, ownership)))
    })();
    match checked {
        Ok(Some((size, ownership))) => {
            Some(LeftoverTemp { path, size, ownership })
        }
        Ok(None) => None,
        Err(e) => {
            debug!("Couldn't check {}: {e}", path.display());
            None
        }
    }
}

/// Warns about each of [`leftover_temps`] for `final_paths`, naming it and
/// its size. A failure to look is only logged at debug level: it doesn't
/// stop the run.
pub fn warn_about_leftover_temps<'a>(
    final_paths: impl IntoIterator<Item = &'a Path>,
) {
    match leftover_temps(final_paths) {
        Ok(found) => {
            for temp in found {
                warn!("{}", leftover_warning(&temp));
            }
        }
        Err(e) => debug!("Couldn't look for leftover temporary files: {e}"),
    }
}

/// The warning for `temp`.
fn leftover_warning(temp: &LeftoverTemp) -> String {
    let found = format!(
        "Found {} ({}), a temporary file",
        temp.path.display(),
        ByteSize::b(temp.size)
    );
    match temp.ownership {
        Ownership::Abandoned => format!(
            "{found} left by an interrupted SpriteShrink run. This run isn't \
            using it; delete it to free the space."
        ),
        Ownership::Unknown => format!(
            "{found} from a SpriteShrink run. This run isn't using it, but \
            the file couldn't be locked to tell whether another run is \
            still writing it; delete it only if none is."
        ),
    }
}

/// Checks that the file system holding `dir` has room for `needed` more
/// bytes, as far as it says. `dir` may not exist yet (extraction with `-f`
/// creates it); its nearest existing parent is asked instead.
///
/// The answer can be stale by the time the bytes are written, so callers
/// check before each file as well as up front. If the free space can't be
/// read (an error from the file system, or one that reports no size), the
/// check is skipped and logged at debug level: a write that then runs out
/// of space still fails as it would without the check.
///
/// # Errors
///
/// `CliError::NotEnoughSpace` if the file system reports less than
/// `needed` bytes free.
pub fn check_free_space(dir: &Path, needed: u64) -> Result<(), CliError> {
    let Some(existing) = nearest_existing(dir) else {
        debug!(
            "No existing folder above {} to read free space from.",
            dir.display()
        );
        return Ok(());
    };
    match fs4::statvfs(existing) {
        /*A file system that doesn't report its size, such as a FUSE one
        without statfs, gives 0 for every figure: unknown, not full.*/
        Ok(stats) if stats.total_space() == 0 => {
            debug!(
                "{} reports no size, so its free space is unknown.",
                existing.display()
            );
            Ok(())
        }
        Ok(stats) => enough_space(existing, needed, stats.available_space()),
        Err(e) => {
            debug!(
                "Couldn't read the free space in {}: {e}",
                existing.display()
            );
            Ok(())
        }
    }
}

/// `dir`, or its nearest parent that exists. A relative path's last
/// parent is the empty path, which means the current folder (as in
/// [`parent_dir`]); `Path::new("").exists()` is always false, so it's
/// asked about as `.`.
fn nearest_existing(dir: &Path) -> Option<&Path> {
    dir.ancestors()
        .map(
            |dir| if dir.as_os_str().is_empty() { Path::new(".") } else { dir },
        )
        .find(|dir| dir.exists())
}

/// [`check_free_space`]'s comparison: an error if `available` bytes in
/// `dir` are fewer than `needed`.
fn enough_space(
    dir: &Path,
    needed: u64,
    available: u64,
) -> Result<(), CliError> {
    if available < needed {
        return Err(CliError::NotEnoughSpace {
            dir: dir.to_path_buf(),
            needed,
            available,
        });
    }
    Ok(())
}

/// What a write does when its final path already exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExistingFile {
    /// Replace it, as `--force` asks.
    Replace,
    /// Leave it and fail with `CliError::FileExistsError`.
    Refuse,
}

impl ExistingFile {
    /// `Replace` with `--force`, `Refuse` without.
    pub fn from_force(force: bool) -> Self {
        if force { Self::Replace } else { Self::Refuse }
    }
}

/// Renames the finished temp file to `final_path`. On an error the temp
/// file is dropped, which deletes it.
///
/// `Refuse` uses tempfile's no-replace rename, which is one atomic step on
/// Linux, macOS and Windows: an existing file, or one created after any
/// earlier check, is never replaced. Elsewhere tempfile hard-links the
/// file to its name instead. On a file system that supports neither, such
/// as some network shares, the no-replace rename fails for that reason
/// and the file is renamed after checking that nothing is there. That
/// leaves a short window in which a file created by another program could
/// be replaced.
fn persist<E>(
    tmp: NamedTempFile,
    final_path: &Path,
    existing: ExistingFile,
) -> Result<(), E>
where
    E: From<io::Error> + From<CliError>,
{
    let exists = || CliError::FileExistsError(final_path.to_path_buf());
    let result = match existing {
        ExistingFile::Replace => tmp.persist(final_path),
        ExistingFile::Refuse => match tmp.persist_noclobber(final_path) {
            /*Whatever the error, a name already at final_path is the
            reason to report. symlink_metadata checks the link itself, so
            a dangling symbolic link counts as there.*/
            Err(_) if fs::symlink_metadata(final_path).is_ok() => {
                return Err(exists().into());
            }
            Err(err) => err.file.persist(final_path),
            Ok(file) => Ok(file),
        },
    };
    result.map(drop).map_err(|err| E::from(err.error))
}

/// Runs `write` on a `BufWriter` over `inner`, then flushes it and returns
/// `inner`.
///
/// A `BufWriter` flushes itself when dropped but discards any error, so
/// the end of the data could go missing without notice.
/// `into_inner` flushes and returns that error.
fn write_buffered<W, E>(
    inner: W,
    buffer_size: usize,
    write: impl FnOnce(&mut BufWriter<W>) -> Result<(), E>,
) -> Result<W, E>
where
    W: Write,
    E: From<io::Error>,
{
    let mut writer = BufWriter::with_capacity(buffer_size, inner);
    write(&mut writer)?;
    writer.into_inner().map_err(|err| E::from(err.into_error()))
}

/// Returns `.<final name>.`, the start of a temp file's name, with the
/// final name cut to at most [`TEMP_NAME_MAX`] bytes on a character
/// boundary.
fn temp_prefix(final_path: &Path) -> String {
    let name = final_path.file_name().unwrap_or_default().to_string_lossy();
    let mut prefix = String::from(".");
    for c in name.chars() {
        if prefix.len() + c.len_utf8() > TEMP_NAME_MAX + 1 {
            break;
        }
        prefix.push(c);
    }
    prefix.push('.');
    prefix
}

/// Reads `data_length` bytes of a file, starting at `data_index`. See
/// [`ArchiveFile::read`].
///
/// # Errors
///
/// Returns `CliError::DataIntegrity` if the bytes run past the end of the
/// file, or `CliError::Io` if the file can't be opened or read.
pub fn read_file_data(
    filepath: &Path,
    data_index: u64,
    data_length: usize,
) -> Result<Vec<u8>, CliError> {
    ArchiveFile::open(filepath)?.read(data_index, data_length)
}

/// An archive opened for reading, with its length read once.
///
/// Reads don't move a shared file position, so several threads can read
/// through one `&ArchiveFile` at once.
#[derive(Debug)]
pub struct ArchiveFile {
    file: File,
    len: u64,
}

impl ArchiveFile {
    /// # Errors
    ///
    /// Returns `CliError::Io` if the file can't be opened or its length
    /// can't be read.
    pub fn open(path: &Path) -> Result<Self, CliError> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }

    /// Reads `length` bytes starting at `offset`.
    ///
    /// The offset and length usually come from the archive itself, so
    /// they're checked against the file's length before a buffer that large
    /// is allocated.
    ///
    /// # Errors
    ///
    /// Returns `CliError::DataIntegrity` if the bytes run past the end of
    /// the file, or `CliError::Io` if they can't be read.
    pub fn read(
        &self,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, CliError> {
        let end = u64::try_from(length)
            .ok()
            .and_then(|length| offset.checked_add(length));
        if end.is_none_or(|end| end > self.len) {
            return Err(CliError::DataIntegrity(format!(
                "{length} bytes at offset {offset} run past the end of the \
                {}-byte file",
                self.len
            )));
        }

        let mut buf = vec![0; length];
        read_exact_at(&self.file, &mut buf, offset)?;
        Ok(buf)
    }
}

/// The input files of a compression run. Each is opened when it's first
/// read and kept open, up to `limit` files, closing the one read longest
/// ago first, so a run over thousands of files stays under the system's
/// limit on open files (256 by default on macOS, often 1,024 on Linux).
///
/// Reads are positioned, so several threads can read at once; the lock
/// covers only the list of open files, not the reads.
#[derive(Debug)]
pub struct InputFiles {
    paths: Vec<PathBuf>,
    /// The open files by input index, most recently read first.
    open: Mutex<Vec<(usize, Arc<File>)>>,
    limit: usize,
}

impl InputFiles {
    /// How many inputs a compression run keeps open at once.
    pub const OPEN_LIMIT: usize = 64;

    /// Inputs at `paths`, keeping at most `limit` (at least 1) open.
    pub fn new(paths: Vec<PathBuf>, limit: usize) -> Self {
        Self { paths, open: Mutex::new(Vec::new()), limit: limit.max(1) }
    }

    /// The list of open files. A thread that panicked while holding the
    /// lock left it a valid list, at worst missing a file, which is then
    /// opened again.
    fn open_files(&self) -> std::sync::MutexGuard<'_, Vec<(usize, Arc<File>)>> {
        self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Input `input`, opened if it isn't open, and moved to the front of
    /// the list.
    fn file(&self, input: usize) -> Result<Arc<File>, CliError> {
        let reuse = |open: &mut Vec<(usize, Arc<File>)>| {
            let position =
                open.iter().position(|(index, _)| *index == input)?;
            let entry = open.remove(position);
            let file = Arc::clone(&entry.1);
            open.insert(0, entry);
            Some(file)
        };
        if let Some(file) = reuse(&mut self.open_files()) {
            return Ok(file);
        }

        /*Opened without the lock, so other threads' reads don't wait for
        it. Another thread may open the same file meanwhile; the first one
        listed is kept.*/
        let path = self.paths.get(input).ok_or_else(|| {
            CliError::InternalError(format!("no input {input}"))
        })?;
        let file = Arc::new(File::open(path)?);
        let mut open = self.open_files();
        if let Some(listed) = reuse(&mut open) {
            return Ok(listed);
        }
        open.insert(0, (input, Arc::clone(&file)));
        /*A file dropped here closes once any read still using it ends.*/
        open.truncate(self.limit);
        Ok(file)
    }

    /// Fills `buf` from input `input`, starting at `offset`.
    ///
    /// # Errors
    ///
    /// `CliError::Io` if the input can't be opened or read, or holds fewer
    /// bytes than asked for.
    pub fn read(
        &self,
        input: usize,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<(), CliError> {
        let file = self.file(input)?;
        Ok(read_exact_at(&file, buf, offset)?)
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

/// Fills `buf` from `offset`. `seek_read`, like `read`, can return fewer
/// bytes than asked for, and Windows has no `read_exact_at`, so this calls
/// it until `buf` is full.
#[cfg(windows)]
fn read_exact_at(
    file: &File,
    mut buf: &mut [u8],
    mut offset: u64,
) -> io::Result<()> {
    use std::os::windows::fs::FileExt;

    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                //`seek_read` reads at most `buf.len()` bytes.
                let rest = buf;
                buf = rest.get_mut(read..).ok_or(io::ErrorKind::InvalidData)?;
                offset += read as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Returns the folder `path` is in, or `.` when `path` is a bare file name
/// (or has no parent at all, as `/` and the empty path don't).
pub fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// Writes an archive to `final_path`: `prefix` (the header and all
/// metadata), then the whole of `data`, the compressed data the compress
/// modes collected in a temp file.
///
/// The archive is written through [`write_via_temp`], so an existing
/// archive at `final_path` is replaced only once the new one is complete,
/// and only with [`ExistingFile::Replace`]. A failure leaves it as it was.
///
/// # Errors
///
/// Returns `CliError::FileExistsError` if `final_path` exists and
/// `existing` is `Refuse`, or the I/O error if `data` can't be read or the
/// archive can't be written.
pub fn write_archive(
    final_path: &Path,
    existing: ExistingFile,
    prefix: &[u8],
    data: &mut File,
) -> Result<(), CliError> {
    data.rewind()?;
    write_via_temp(final_path, existing, 64 * 1024, |writer| {
        writer.write_all(prefix)?;
        /*Copy file to file, past the buffer, so std can use the system's
        file copy (copy_file_range on Linux). The buffer has to be empty
        first, or the prefix would land after the data.*/
        writer.flush()?;
        io::copy(data, writer.get_mut().as_file_mut())?;
        Ok(())
    })
}

/// The configuration file's path, in the platform's config folder, or
/// `None` if there's no home directory to find that folder from.
///
/// # Errors
///
/// `CliError::ConfigError` for any other error confy returns (none in
/// confy 2.0).
pub fn config_path() -> Result<Option<PathBuf>, CliError> {
    match confy::get_configuration_file_path(
        APPIDENTIFIER.application,
        APPIDENTIFIER.config_name,
    ) {
        Ok(path) => Ok(Some(path)),
        /*confy 2.0 returns this only when etcetera can't find the home
        directory.*/
        Err(confy::ConfyError::BadConfigDirectory(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The configuration file's settings, with the keys in it that no
/// setting has, from [`load_config`].
pub struct LoadedConfig {
    pub config: SpriteShrinkConfig,
    /// Keys the file sets that aren't settings, such as a misspelt or a
    /// removed one. Their values are ignored.
    pub unknown_keys: Vec<String>,
}

/// Loads the configuration file at `path`, first writing the default,
/// commented one there if there's none.
///
/// Settings the file leaves out take their defaults. Keys that aren't
/// settings are ignored, and listed in the result so they can be reported.
///
/// # Errors
///
/// - `CliError::ConfigCreate` if there's no file and the configuration
///   folder can't be created or the default file can't be written. The
///   file would have held only the defaults.
/// - The file can't be read, or isn't valid TOML, or a setting has a value
///   of the wrong type (`ConfyError::BadTomlData`).
pub fn load_config(path: &Path) -> Result<LoadedConfig, CliError> {
    if !path.exists() {
        let create = || {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, DEFAULT_CONFIG_WITH_COMMENTS)
        };
        create().map_err(|e| CliError::ConfigCreate(path.to_path_buf(), e))?;
    }

    let config = confy::load_path(path)?;
    Ok(LoadedConfig { config, unknown_keys: unknown_config_keys(path)? })
}

/// A configuration value of any type, read and thrown away, for listing a
/// file's keys without keeping their values.
///
/// It reads through `serde::de::IgnoredAny`, which accepts every value,
/// including integers too large for `serde_json::Value`. `confy::load_path`
/// also requires `Serialize`, because it writes the type's default when
/// the file is missing; the default of a map of these is empty, so no value
/// is ever written.
struct AnyValue;

impl<'de> serde::Deserialize<'de> for AnyValue {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer).map(|_| AnyValue)
    }
}

impl serde::Serialize for AnyValue {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_unit()
    }
}

/// The top-level keys of the configuration file at `path` that aren't
/// settings of [`SpriteShrinkConfig`], sorted.
///
/// The file is read a second time as a table of [`AnyValue`]s. The
/// settings' names come from the struct itself, serialized, so they can't
/// drift from it.
///
/// confy has no way to parse text already read, so the file is opened
/// twice. If it's deleted between the two reads, confy writes an empty file
/// in its place, which loads as the defaults; the first read has the same
/// window, so this second one isn't guarded against.
///
/// # Errors
///
/// The file can't be read again. It has already parsed as a config, so it
/// parses as a table.
#[expect(
    clippy::zero_sized_map_values,
    reason = "a TOML table only reads into a map; its values are thrown away"
)]
fn unknown_config_keys(path: &Path) -> Result<Vec<String>, CliError> {
    let file: BTreeMap<String, AnyValue> = confy::load_path(path)?;
    let settings: serde_json::Map<String, serde_json::Value> =
        serde_json::from_value(serde_json::to_value(
            SpriteShrinkConfig::default(),
        )?)?;
    Ok(file.into_keys().filter(|key| !settings.contains_key(key)).collect())
}

/// The most unknown keys named one by one; from one more, they're counted
/// in a single line, so a file full of them can't flood the console or
/// the logs.
const MAX_NAMED_UNKNOWN_KEYS: usize = 4;

/// The warnings for the configuration file at `path` setting
/// `unknown_keys`: one line per key, or a single line with the count when
/// there are more than [`MAX_NAMED_UNKNOWN_KEYS`].
pub fn unknown_key_warnings(
    path: &Path,
    unknown_keys: &[String],
) -> Vec<String> {
    if unknown_keys.len() > MAX_NAMED_UNKNOWN_KEYS {
        return vec![format!(
            "Ignoring {} unknown settings in {}.",
            unknown_keys.len(),
            path.display()
        )];
    }
    unknown_keys
        .iter()
        .map(|key| {
            format!("Ignoring unknown setting {key:?} in {}.", path.display())
        })
        .collect()
}

/// The folder log files go in: `logs` in the platform's local data folder.
/// `None` if there is no home directory to find that folder from.
pub fn log_dir() -> Option<PathBuf> {
    ProjectDirs::from(
        APPIDENTIFIER.qualifier,
        APPIDENTIFIER.organization,
        APPIDENTIFIER.application,
    )
    .map(|dirs| dirs.data_local_dir().join("logs"))
}

/// Manages log file retention by deleting old log files.
///
/// This function removes the logs in `log_dir` (see [`log_dir`]) that are
/// older than the retention period, as [`remove_old_logs`] describes.
///
/// A special value of `0` for `retention_days` will disable the cleanup
/// process, effectively keeping all log files indefinitely.
///
/// # Arguments
///
/// * `log_dir`: The folder the log files are in.
/// * `retention_days`: The maximum age of log files to keep, in days. Files
///   older than this will be deleted. A value of 0 disables log cleanup.
///
/// # Returns
///
/// A `Result` which is:
/// - `Ok(())` if the cleanup process completes successfully or if no logs
///   need to be deleted.
/// - `Err(CliError)` if an I/O error occurs while reading the log
///   directory or removing a file.
///
/// # Errors
///
/// This function can return an error if it encounters issues with file
/// system operations, such as a lack of permissions to read the log
/// directory or delete files within it.
pub fn cleanup_old_logs(
    log_dir: &Path,
    retention_days: u16,
) -> Result<(), CliError> {
    remove_old_logs(log_dir, retention_days, SystemTime::now())
}

/// Removes the log files in `log_dir` (named like `debug.log.<date>`) whose
/// last modification is more than `retention_days` before `now`. A log
/// exactly that old is kept. `0` keeps every log, and a missing `log_dir`
/// has nothing to remove.
///
/// `now` is a parameter so tests can place files at exact ages.
///
/// # Errors
///
/// Returns `CliError::IoError` if `log_dir` can't be read or a log can't be
/// removed.
fn remove_old_logs(
    log_dir: &Path,
    retention_days: u16,
    now: SystemTime,
) -> Result<(), CliError> {
    if retention_days == 0 {
        //A value of 0 means logs are retained indefinitely.
        return Ok(());
    }

    if !log_dir.exists() {
        return Ok(());
    }

    let retention_duration = std::time::Duration::from_secs(
        u64::from(retention_days) * 24 * 60 * 60, //Convert to secs
    );

    for log in read_dir(log_dir)? {
        let log = log?;
        let path = log.path();

        if path.is_file()
            && path.to_string_lossy().contains("debug.log")
            && let Ok(metadata) = metadata(&path)
            && let Ok(created_time) = metadata.modified()
            && let Ok(age) = now.duration_since(created_time)
            && age > retention_duration
        {
            remove_file(&path)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn a_file_read_must_end_inside_the_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("data");
        fs::write(&path, [1, 2, 3, 4]).unwrap();

        assert_eq!(read_file_data(&path, 2, 2).unwrap(), [3, 4]);

        for (offset, length) in [(2, 3), (u64::MAX, 1)] {
            let Err(CliError::DataIntegrity(message)) =
                read_file_data(&path, offset, length)
            else {
                panic!("{length} bytes at {offset} were read");
            };
            assert!(message.contains("4-byte file"), "{message}");
        }
    }

    #[test]
    fn the_default_config_file_holds_the_default_config() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(&path, DEFAULT_CONFIG_WITH_COMMENTS).unwrap();
        let loaded: SpriteShrinkConfig = confy::load_path(&path).unwrap();

        // The config has no `PartialEq`, so compare it as JSON.
        let defaults =
            serde_json::to_value(SpriteShrinkConfig::default()).unwrap();
        assert_eq!(serde_json::to_value(&loaded).unwrap(), defaults);

        /*Missing keys load as their defaults, so the comparison above can't
        catch one the file leaves out.*/
        for key in defaults.as_object().unwrap().keys() {
            let line = format!("\n{key} = ");
            assert!(
                DEFAULT_CONFIG_WITH_COMMENTS.contains(&line),
                "the default config file has no {key}"
            );
        }
    }

    #[test]
    fn keys_that_are_not_settings_are_reported() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        let file = format!(
            "{DEFAULT_CONFIG_WITH_COMMENTS}\ncompresion_level = 5\n\
            optimize_dictionary = 99999999999999999999\n"
        );
        fs::write(&path, file).unwrap();

        assert_eq!(
            unknown_config_keys(&path).unwrap(),
            ["compresion_level", "optimize_dictionary"]
        );
    }

    /// A folder that doesn't exist yet is checked through its nearest
    /// existing parent, against the free space the file system reports.
    #[test]
    fn free_space_is_checked_on_the_nearest_existing_folder() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("out/discs");

        enough_space(tmp.path(), 5, 5).unwrap();
        assert!(matches!(
            enough_space(tmp.path(), 6, 5),
            Err(CliError::NotEnoughSpace { .. })
        ));
        let result = check_free_space(&missing, u64::MAX);
        let Err(CliError::NotEnoughSpace { dir, needed, .. }) = result else {
            panic!(
                "expected NotEnoughSpace for {}: {result:?}",
                tmp.path().display()
            );
        };
        assert_eq!((dir.as_path(), needed), (tmp.path(), u64::MAX));
    }

    /*A relative path's last parent is "", which never exists, so a
    relative output folder that didn't exist yet skipped the check.*/
    #[test]
    fn a_relative_missing_folder_is_checked_on_the_current_folder() {
        assert_eq!(
            nearest_existing(Path::new("no_such_folder/discs")),
            Some(Path::new("."))
        );
    }

    #[test]
    fn only_temp_files_named_for_the_output_are_leftovers() {
        let tmp = TempDir::new().unwrap();
        let output = tmp.path().join("game.ssmc");
        let leftover = tmp.path().join(".game.ssmc.a1B2c3.tmp");
        fs::write(&leftover, [0_u8; 10]).unwrap();
        // Empty, as a temp file is just before its writer locks it.
        fs::write(tmp.path().join(".game.ssmc.e4F5g6.tmp"), b"").unwrap();
        // Close to the pattern, but not what `create_temp` makes for it.
        for name in [
            ".game.ssmc.tmp",
            ".game.ssmc.a1B2c.tmp",
            ".game.ssmc.a1-2c3.tmp",
            "game.ssmc.a1B2c3.tmp",
            ".other.ssmc.a1B2c3.tmp",
        ] {
            fs::write(tmp.path().join(name), b"x").unwrap();
        }

        assert_eq!(
            leftover_temps([output.as_path()]).unwrap(),
            [LeftoverTemp {
                path: leftover,
                size: 10,
                ownership: Ownership::Abandoned
            }]
        );
        // A folder that doesn't exist yet has none.
        let missing = tmp.path().join("missing/game.ssmc");
        assert_eq!(leftover_temps([missing.as_path()]).unwrap(), []);
    }

    #[test]
    fn a_temp_file_a_run_is_writing_isnt_a_leftover() {
        let tmp = TempDir::new().unwrap();
        let output = tmp.path().join("game.ssmc");
        let mut writing = create_temp(&output).unwrap();
        // Not empty, so only the lock keeps it off the list.
        writing.write_all(b"x").unwrap();

        assert_eq!(leftover_temps([output.as_path()]).unwrap(), []);
        drop(writing);
    }

    #[test]
    fn more_than_four_unknown_keys_are_counted_in_one_warning() {
        let path = Path::new("config.toml");
        let keys: Vec<String> =
            (1..=5).map(|key| format!("key{key}")).collect();

        let named = unknown_key_warnings(path, &keys[..4]);
        assert_eq!(named.len(), 4);
        assert!(named[3].contains("\"key4\""), "{named:?}");

        assert_eq!(
            unknown_key_warnings(path, &keys),
            ["Ignoring 5 unknown settings in config.toml."]
        );
    }

    /// A folder holding `a.bin`, `b.bin` and a subfolder with `c.bin`.
    fn input_folder() -> TempDir {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.bin"), b"a").unwrap();
        fs::write(tmp.path().join("b.bin"), b"b").unwrap();
        fs::create_dir(tmp.path().join("nested")).unwrap();
        fs::write(tmp.path().join("nested/c.bin"), b"c").unwrap();
        tmp
    }

    fn file_type_of(path: &Path) -> fs::FileType {
        fs::symlink_metadata(path).unwrap().file_type()
    }

    #[test]
    fn input_paths_are_split_into_files_and_folders_in_order() {
        let tmp = input_folder();
        let at = |name: &str| tmp.path().join(name);

        let (files, folders) = organize_paths(&[
            at("b.bin"),
            at("nested"),
            at("missing.bin"),
            at("a.bin"),
            tmp.path().to_path_buf(),
        ]);

        // `validate_args` has already rejected a missing path, so one here
        // is dropped.
        assert_eq!(files, [at("b.bin"), at("a.bin")]);
        assert_eq!(folders, [at("nested"), tmp.path().to_path_buf()]);
    }

    #[test]
    fn only_top_level_regular_files_are_collected() {
        let tmp = input_folder();

        let mut files = files_from_dirs(&[tmp.path().to_path_buf()]).unwrap();
        files.sort();
        assert_eq!(files, [tmp.path().join("a.bin"), tmp.path().join("b.bin")]);
    }

    #[test]
    fn a_subfolder_is_skipped_as_a_folder() {
        let tmp = input_folder();

        assert_eq!(skip_reason(file_type_of(&tmp.path().join("a.bin"))), None);
        assert_eq!(
            skip_reason(file_type_of(&tmp.path().join("nested"))),
            Some("folders inside an input folder aren't searched")
        );
    }

    #[test]
    fn duplicate_names_lists_each_shared_name_with_its_paths() {
        let tmp = TempDir::new().unwrap();
        let mut paths = Vec::new();
        for dir in ["x", "y"] {
            fs::create_dir(tmp.path().join(dir)).unwrap();
            for name in ["a.bin", "b.bin"] {
                let path = tmp.path().join(dir).join(name);
                fs::write(&path, name).unwrap();
                paths.push(path);
            }
        }
        fs::write(tmp.path().join("x/c.bin"), b"c").unwrap();
        paths.push(tmp.path().join("x/c.bin"));

        let duplicates = duplicate_names(&paths, entry_name);
        let at = |dir: &str, name: &str| tmp.path().join(dir).join(name);
        assert_eq!(
            duplicates,
            [
                ("a.bin".to_string(), vec![at("x", "a.bin"), at("y", "a.bin")]),
                ("b.bin".to_string(), vec![at("x", "b.bin"), at("y", "b.bin")]),
            ]
        );
    }

    /*One folder on Windows or macOS can't hold both, so the second would
    replace the first when extracted. The disc titles come from the CUE
    stems.*/
    #[test]
    fn names_that_differ_only_in_case_are_duplicates() {
        let rom_a = PathBuf::from("x/a.bin");
        let rom_b = PathBuf::from("y/A.BIN");
        assert_eq!(
            duplicate_names(&[rom_a.clone(), rom_b.clone()], entry_name),
            [("a.bin".to_string(), vec![rom_a, rom_b])]
        );

        let disc_a = PathBuf::from("x/Game.cue");
        let disc_b = PathBuf::from("y/GAME.cue");
        assert_eq!(
            duplicate_names(&[disc_a.clone(), disc_b.clone()], disc_title),
            [("Game".to_string(), vec![disc_a, disc_b])]
        );

        let accented = [PathBuf::from("x/É.bin"), PathBuf::from("y/é.bin")];
        assert_eq!(duplicate_names(&accented, entry_name).len(), 1);
    }

    #[test]
    fn one_file_reached_two_ways_is_not_a_duplicate() {
        let tmp = input_folder();
        let direct = tmp.path().join("a.bin");
        let roundabout = tmp.path().join("nested/../a.bin");

        assert_eq!(
            duplicate_names(&[direct, roundabout], entry_name),
            Vec::new()
        );
    }

    #[test]
    fn the_archive_path_keeps_the_output_and_adds_the_extension() {
        let cases = [
            ("roms", "default", "roms.ssmc"),
            ("roms", "optical", "roms.ssmd"),
            ("out/roms.ssmc", "default", "out/roms.ssmc"),
            ("out/roms.SSMC", "default", "out/roms.SSMC"),
            ("roms.v2", "default", "roms.v2.ssmc"),
            ("roms.ssmd", "default", "roms.ssmd.ssmc"),
            ("out/", "default", "out.ssmc"),
        ];
        for (output, mode, expected) in cases {
            assert_eq!(
                archive_path(Path::new(output), mode).unwrap(),
                Path::new(expected),
                "{output} in {mode} mode"
            );
        }

        for output in ["..", "/"] {
            assert!(
                matches!(
                    archive_path(Path::new(output), "default"),
                    Err(CliError::InvalidPath(_))
                ),
                "{output}"
            );
        }
    }

    #[test]
    fn a_disc_title_is_the_cue_stem_cut_to_255_characters() {
        assert_eq!(
            disc_title(Path::new("x/game.cue")).as_deref(),
            Some("game")
        );
        assert_eq!(disc_title(Path::new("x/game.bin")), None);
        assert_eq!(
            disc_title(Path::new("x/GAME.CUE")).as_deref(),
            Some("GAME")
        );

        // Before extensions were compared in any case, `game.CUE` wasn't a
        // disc, so the clash went unreported and that disc was left out.
        let lower = PathBuf::from("x/game.cue");
        let upper = PathBuf::from("y/game.CUE");
        assert_eq!(
            duplicate_names(&[lower.clone(), upper.clone()], disc_title),
            [("game".to_string(), vec![lower, upper])]
        );

        // Two long names that only differ past 255 characters get the same
        // title, as `parse_cue` keeps only the first 255.
        let long = "é".repeat(255);
        let first = PathBuf::from(format!("x/{long}1.cue"));
        let second = PathBuf::from(format!("y/{long}2.cue"));
        assert_eq!(disc_title(&first), Some(long.clone()));
        assert_eq!(
            duplicate_names(&[first.clone(), second.clone()], disc_title),
            [(long, vec![first, second])]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_skipped_as_a_link() {
        let tmp = input_folder();
        let to_file = tmp.path().join("link_to_file");
        let to_folder = tmp.path().join("link_to_folder");
        std::os::unix::fs::symlink(tmp.path().join("a.bin"), &to_file).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("nested"), &to_folder)
            .unwrap();

        for link in [&to_file, &to_folder] {
            assert_eq!(
                skip_reason(file_type_of(link)),
                Some("symbolic links aren't followed"),
                "{}",
                link.display()
            );
        }
        let mut files = files_from_dirs(&[tmp.path().to_path_buf()]).unwrap();
        files.sort();
        assert_eq!(files, [tmp.path().join("a.bin"), tmp.path().join("b.bin")]);
    }

    #[test]
    fn only_debug_logs_past_the_retention_are_removed() {
        const DAY: Duration = Duration::from_hours(24);
        let now = SystemTime::now();
        let tmp = TempDir::new().unwrap();
        let file_aged = |name: &str, age: Duration| {
            let path = tmp.path().join(name);
            File::create(&path).unwrap().set_modified(now - age).unwrap();
            path
        };
        let expired =
            file_aged("debug.log.2026-01-01", 7 * DAY + Duration::from_secs(1));
        let at_limit = file_aged("debug.log.2026-01-02", 7 * DAY);
        let recent = file_aged("debug.log.2026-01-07", DAY);
        let not_a_log = file_aged("notes.txt", 30 * DAY);

        // 0 keeps every log, however old.
        remove_old_logs(tmp.path(), 0, now).unwrap();
        assert!(expired.exists());

        remove_old_logs(tmp.path(), 7, now).unwrap();
        assert!(!expired.exists());
        for kept in [&at_limit, &recent, &not_a_log] {
            assert!(kept.exists(), "{}", kept.display());
        }

        remove_old_logs(&tmp.path().join("missing"), 7, now).unwrap();
    }

    /// Many inputs are read through no more open files than the limit, so
    /// a large set stays under the system's limit on open files.
    #[test]
    fn input_files_keep_at_most_the_limit_open() {
        let tmp = TempDir::new().unwrap();
        let paths: Vec<PathBuf> = (0_u8..10)
            .map(|i| {
                let path = tmp.path().join(format!("{i}.bin"));
                fs::write(&path, [i; 4]).unwrap();
                path
            })
            .collect();
        let inputs = InputFiles::new(paths, 3);

        for i in 0_u8..10 {
            let mut buf = [0; 2];
            inputs.read(usize::from(i), 1, &mut buf).unwrap();
            assert_eq!(buf, [i; 2]);
            assert!(inputs.open_files().len() <= 3);
        }
    }

    /// A writer that fails every write, as a full disk does.
    struct FullDisk;

    impl Write for FullDisk {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("disk full"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /*The data fits in the buffer, so the closure's writes succeed and only
    the final flush reaches the disk.*/
    #[test]
    fn a_failed_final_flush_is_reported() {
        let result = write_buffered(FullDisk, 64, |writer| {
            writer.write_all(b"the last bytes")
        });

        assert_eq!(result.err().unwrap().to_string(), "disk full");
    }

    #[test]
    fn a_failed_write_leaves_the_old_file_and_no_temp_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("game.bin");
        fs::write(&path, b"old").unwrap();

        let result =
            write_via_temp(&path, ExistingFile::Replace, 64, |writer| {
                writer.write_all(b"new")?;
                Err(CliError::DataIntegrity("hash mismatch".to_string()))
            });

        assert!(
            matches!(&result, Err(CliError::DataIntegrity(m)) if m == "hash mismatch"),
            "{result:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn split_data_fills_each_file_with_its_length() {
        let tmp = TempDir::new().unwrap();
        let parts = |lengths: &[u64]| -> Vec<(PathBuf, u64)> {
            lengths
                .iter()
                .enumerate()
                .map(|(i, &len)| (tmp.path().join(format!("{i}.bin")), len))
                .collect()
        };
        // A file of length 0, and a write that spans two files, with a
        // buffer smaller than the data.
        write_split_via_temp::<CliError>(
            &parts(&[3, 0, 4]),
            ExistingFile::Refuse,
            2,
            |writer| Ok(writer.write_all(b"abcdefg")?),
        )
        .unwrap();
        let read =
            |i: usize| fs::read(tmp.path().join(format!("{i}.bin"))).unwrap();
        assert_eq!(
            (read(0), read(1), read(2)),
            (b"abc".to_vec(), Vec::new(), b"defg".to_vec())
        );

        // Too little data or too much: nothing is written.
        let new = parts(&[3, 4])
            .into_iter()
            .map(|(path, len)| (path.with_extension("new"), len))
            .collect::<Vec<_>>();
        let split = |data: &[u8]| {
            write_split_via_temp::<CliError>(
                &new,
                ExistingFile::Refuse,
                64,
                |writer| Ok(writer.write_all(data)?),
            )
        };
        let short = split(b"abc");
        assert!(matches!(short, Err(CliError::DataIntegrity(_))), "{short:?}");
        let long = split(b"abcdefgh");
        assert!(
            matches!(&long, Err(CliError::IoError(e)) if e.kind() == io::ErrorKind::InvalidData),
            "{long:?}"
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 3);
    }

    /*The file appears while the data is written, after any check made
    before the write started. Without --force it must survive.*/
    #[test]
    fn a_file_that_appears_during_the_write_is_kept_without_force() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("game.bin");

        let result =
            write_via_temp(&path, ExistingFile::Refuse, 64, |writer| {
                fs::write(&path, b"theirs")?;
                Ok::<_, CliError>(writer.write_all(b"ours")?)
            });

        assert!(
            matches!(&result, Err(CliError::FileExistsError(p)) if *p == path),
            "{result:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);

        write_via_temp::<CliError>(
            &path,
            ExistingFile::Replace,
            64,
            |writer| Ok(writer.write_all(b"ours")?),
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"ours");
    }

    /*A link to nothing is still a name in the folder, and the link must
    stay as it was.*/
    #[cfg(unix)]
    #[test]
    fn a_dangling_link_is_not_replaced_without_force() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("game.bin");
        std::os::unix::fs::symlink(tmp.path().join("missing"), &path).unwrap();

        let result = write_via_temp::<CliError>(
            &path,
            ExistingFile::Refuse,
            64,
            |writer| Ok(writer.write_all(b"ours")?),
        );

        assert!(
            matches!(result, Err(CliError::FileExistsError(_))),
            "{result:?}"
        );
        assert!(path.is_symlink());
        assert!(!tmp.path().join("missing").exists());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    /*The data file is opened write-only, so reading it fails after the
    prefix is written. The archive already there must survive.*/
    #[test]
    fn a_failed_archive_write_leaves_the_old_archive() {
        let tmp = TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");
        fs::create_dir(&out_dir).unwrap();
        let archive = out_dir.join("roms.ssmc");
        fs::write(&archive, b"old archive").unwrap();
        let mut data = File::create(tmp.path().join("data")).unwrap();

        assert!(
            write_archive(
                &archive,
                ExistingFile::Replace,
                b"prefix",
                &mut data
            )
            .is_err()
        );

        assert_eq!(fs::read(&archive).unwrap(), b"old archive");
        assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 1);
    }

    /*An entry name can use all 255 bytes a file system allows, so the temp
    name can't be the whole name plus more. The name is cut inside a
    two-byte character to check the cut lands on a character boundary.*/
    #[test]
    fn a_255_byte_name_can_be_written() {
        let tmp = TempDir::new().unwrap();
        let name = format!("x{}", "é".repeat(127));
        assert_eq!(name.len(), 255);
        let path = tmp.path().join(&name);

        write_via_temp::<CliError>(&path, ExistingFile::Refuse, 64, |writer| {
            Ok(writer.write_all(b"data")?)
        })
        .unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"data");
        // 1 + 31 × 2 = 63 bytes; the 32nd "é" would pass TEMP_NAME_MAX.
        assert_eq!(temp_prefix(&path), format!(".x{}.", "é".repeat(31)));
    }

    /*tempfile makes owner-only files by default; the extracted file should
    get the permissions any other new file gets.*/
    #[cfg(unix)]
    #[test]
    fn a_written_file_gets_the_usual_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let reference = tmp.path().join("reference");
        File::create(&reference).unwrap();
        let path = tmp.path().join("game.bin");

        write_via_temp::<CliError>(&path, ExistingFile::Refuse, 64, |writer| {
            Ok(writer.write_all(b"data")?)
        })
        .unwrap();

        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode();
        assert_eq!(mode(&path), mode(&reference));
    }
}
