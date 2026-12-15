//! Writing a disc through the host's write callback.

use std::{
    ffi::c_void,
    fmt::Display,
    io::{self, BufWriter, Write},
    ptr,
};

use sprite_shrink::{ChunkLocation, Hashable, ffi::SsStatus};

use crate::{
    ffi::{
        archive::{Parsed, SsmdArchive, Source},
        status::FfiError,
    },
    lib_error_handling::SpriteShrinkCDError,
    lib_structs::ParsedSSMD,
    reconstruction::write_disc,
};

/// Takes `length` bytes of file `file_index` of the disc being written.
///
/// The calls come in file order, all of file 0 first, and each one's bytes
/// lie in one file, following on from the previous call's. Every file gets
/// at least one call: an empty file gets one with `length` 0 and `data`
/// null. When a disc is written as one file, `file_index` is always 0.
///
/// It returns `SS_CALLBACK_STATUS_OK` to go on, or another value to stop
/// the write: `SS_CALLBACK_STATUS_CANCELLED` to cancel it, anything else
/// for an error. It's called on the thread that called `ssmd_disc_write`.
//
// `Option` so a null pointer from C is a `None` to check, not undefined
// behaviour; cbindgen writes it as a plain function pointer. It spells the
// signature out, as cbindgen doesn't follow an alias inside `Option`.
pub type SsmdWriteFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        file_index: usize,
        data: *const u8,
        length: usize,
    ) -> i32,
>;

/// [`SsmdWriteFn`] once checked not to be null.
type WriteCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    file_index: usize,
    data: *const u8,
    length: usize,
) -> i32;

/// `write_disc` writes its sectors in batches of a few hundred KiB straight
/// through the buffer, so it only holds the odd small write.
const WRITE_BUFFER_SIZE: usize = 64 * 1024;

/// Hands the disc's bytes to the host's callback, cut where each file ends.
struct FileSplitter {
    write: WriteCallback,
    user_data: *mut c_void,
    /// Each file's length in bytes.
    sizes: Vec<u64>,
    /// The file being written.
    file: usize,
    /// Bytes still to come in `file`.
    remaining: u64,
    /// Whether the host has had a call for `file` yet.
    called: bool,
}

impl FileSplitter {
    fn new(
        write: WriteCallback,
        user_data: *mut c_void,
        sizes: Vec<u64>,
    ) -> Self {
        let remaining = sizes.first().copied().unwrap_or(0);
        Self { write, user_data, sizes, file: 0, remaining, called: false }
    }

    fn call(&mut self, data: &[u8]) -> Result<(), FfiError> {
        let data_ptr =
            if data.is_empty() { ptr::null() } else { data.as_ptr() };
        // SAFETY: `data_ptr` is null with length 0, or points to
        // `data.len()` readable bytes for the call. `ssmd_disc_write`'s
        // contract makes `write` safe to call with `user_data` on this
        // thread, the one that called it.
        let code = unsafe {
            (self.write)(self.user_data, self.file, data_ptr, data.len())
        };
        self.called = true;
        FfiError::check(code)
    }

    /// Moves to the next file, first giving the current one its call if
    /// it's empty.
    fn next_file(&mut self) -> Result<(), FfiError> {
        if !self.called {
            self.call(&[])?;
        }
        self.file += 1;
        self.remaining =
            *self.sizes.get(self.file).ok_or(FfiError::PastLastFile)?;
        self.called = false;
        Ok(())
    }

    /// Gives the files after the last byte, all empty, their calls, and
    /// checks every file got all its bytes.
    fn finish(mut self) -> Result<(), FfiError> {
        loop {
            if self.remaining != 0 {
                return Err(FfiError::ShortOfLastFile { file: self.file });
            }
            if self.file + 1 == self.sizes.len() {
                return if self.called { Ok(()) } else { self.call(&[]) };
            }
            self.next_file()?;
        }
    }
}

impl Write for FileSplitter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut rest = buf;
        while !rest.is_empty() {
            if self.remaining == 0 {
                self.next_file().map_err(io::Error::other)?;
                continue;
            }
            let take = usize::try_from(self.remaining)
                .map_or(rest.len(), |left| left.min(rest.len()));
            let (now, later) = rest.split_at(take);
            self.call(now).map_err(io::Error::other)?;
            self.remaining -= take as u64;
            rest = later;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Rebuilds disc `disc` and hands its bytes to `write`.
///
/// With `split` false the disc is written as one file, `file_index` 0;
/// with `split` true, as the files `ssmd_disc_file_count`,
/// `ssmd_disc_file_name` and `ssmd_disc_file_size` describe, in that
/// order. Pair it with the matching `ssmd_disc_cue_sheet`.
///
/// `worker_count` is how many threads to use, 0 for one per core. It
/// starts at least one decoding thread for the data and one for the audio
/// besides the calling thread, whatever the count.
///
/// The disc is checked against the hash it was archived with only once all
/// of it has been written. On any status but `SS_STATUS_OK`, the files
/// written so far are incomplete or wrong and should be deleted.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if `archive` or `write` is null.
/// * `SS_STATUS_DISC_OUT_OF_RANGE`.
/// * `SS_STATUS_SPLIT_REQUIRED` with `split` false, for a disc that
///   can only be written as its files (see `ssmd_disc_keeps_layout`).
/// * With `split` true, before anything is written:
///   `SS_STATUS_INVALID_NAME` if a file's name can't be used (see
///   `ssmd_disc_file_name`) or two names differ only in case, and
///   `SS_STATUS_DAMAGED_DATA` if the files' lengths don't add up to the
///   disc's.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if `write`,
///   or the archive's read callback, returns that.
/// * `SS_STATUS_DAMAGED_DATA` if the stored data doesn't rebuild the
///   disc.
///
/// # Safety
///
/// - `archive` must be a live handle.
/// - `write` must be safe to call with `user_data` on the calling thread,
///   and must only read the `length` bytes it's given.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_write(
    archive: *const SsmdArchive,
    disc: usize,
    split: bool,
    write: SsmdWriteFn,
    user_data: *mut c_void,
    worker_count: usize,
) -> SsStatus {
    let Some(write) = write else {
        return SsStatus::NullArgument;
    };
    // SAFETY: the caller guarantees a non-null `archive` is a live handle,
    // which nothing mutates; the reference ends with this call.
    let Some(archive) = (unsafe { archive.as_ref() }) else {
        return SsStatus::NullArgument;
    };
    let info = match archive.disc(disc) {
        Ok(info) => info,
        Err(status) => return status,
    };
    let sizes = if split {
        if let Some(status) = info.unsplittable {
            return status;
        }
        info.files.iter().map(|file| file.size).collect()
    } else if info.keeps_layout {
        return SsStatus::SplitRequired;
    } else {
        vec![info.size]
    };
    let splitter = FileSplitter::new(write, user_data, sizes);

    let written = match &archive.parsed {
        Parsed::U64(parsed) => {
            write_with(parsed, &archive.source, disc, splitter, worker_count)
        }
        Parsed::U128(parsed) => {
            write_with(parsed, &archive.source, disc, splitter, worker_count)
        }
    };
    match written {
        Ok(()) => SsStatus::Ok,
        Err(status) => status,
    }
}

fn write_with<H: Hashable + Display>(
    parsed: &ParsedSSMD<H>,
    source: &Source,
    disc: usize,
    splitter: FileSplitter,
    worker_count: usize,
) -> Result<(), SsStatus> {
    let manifest =
        parsed.disc_manifests.get(disc).ok_or(SsStatus::DiscOutOfRange)?;
    let read_stored = |location: ChunkLocation| {
        source.read(location.offset, location.compressed_length as usize)
    };
    let mut writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, splitter);

    write_disc(
        manifest,
        &parsed.indices,
        &parsed.data_dictionary,
        read_stored,
        &parsed.exception_blob,
        &parsed.subheader_table,
        &mut writer,
        worker_count,
        || false,
        |_| {},
    )?;
    let splitter = writer.into_inner().map_err(|err| {
        SsStatus::from(SpriteShrinkCDError::Io(err.into_error()))
    })?;
    splitter.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// Each call the host got: the file and the bytes.
    type Calls = RefCell<Vec<(usize, Vec<u8>)>>;

    /// How a split went, and the calls the host got.
    type Outcome = (Result<(), FfiError>, Vec<(usize, Vec<u8>)>);

    unsafe extern "C" fn record(
        user_data: *mut c_void,
        file_index: usize,
        data: *const u8,
        length: usize,
    ) -> i32 {
        // SAFETY: these tests pass a `Calls` as `user_data`.
        let calls = unsafe { &*user_data.cast::<Calls>() };
        let bytes = if data.is_null() {
            assert_eq!(length, 0, "null data with a length");
            Vec::new()
        } else {
            // SAFETY: the splitter passes `length` readable bytes.
            unsafe { std::slice::from_raw_parts(data, length) }.to_vec()
        };
        calls.borrow_mut().push((file_index, bytes));
        0
    }

    /// Writes `pieces` through a splitter over files of `sizes`.
    fn split(sizes: &[u64], pieces: &[&[u8]]) -> Outcome {
        let calls = Calls::default();
        let user_data = ptr::from_ref(&calls).cast_mut().cast();
        let mut splitter = FileSplitter::new(record, user_data, sizes.to_vec());
        let mut result = Ok(());
        for piece in pieces {
            if let Err(err) = splitter.write_all(piece) {
                result = Err(*err
                    .into_inner()
                    .unwrap()
                    .downcast::<FfiError>()
                    .unwrap());
                break;
            }
        }
        if result.is_ok() {
            result = splitter.finish();
        }
        (result, calls.into_inner())
    }

    #[test]
    fn writes_are_cut_at_file_ends_and_empty_files_get_one_call() {
        let (result, calls) = split(&[0, 3, 0, 0, 2, 0], &[b"ab", b"cde"]);

        result.unwrap();
        assert_eq!(
            calls,
            vec![
                (0, vec![]),
                (1, b"ab".to_vec()),
                (1, b"c".to_vec()),
                (2, vec![]),
                (3, vec![]),
                (4, b"de".to_vec()),
                (5, vec![]),
            ]
        );
    }

    #[test]
    fn too_much_or_too_little_data_is_refused() {
        let (too_much, _) = split(&[2, 1], &[b"abcd"]);
        assert!(matches!(too_much, Err(FfiError::PastLastFile)));

        let (too_little, _) = split(&[2, 1], &[b"ab"]);
        assert!(matches!(
            too_little,
            Err(FfiError::ShortOfLastFile { file: 1 })
        ));
    }
}
