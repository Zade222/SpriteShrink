use std::{
    error::Error as StdError,
    ops::Range,
    sync::Arc,
    thread,
    thread::{Scope, ScopedJoinHandle},
};

use sprite_shrink::{ChunkLocation, ChunkMap, Hashable};
use thiserror::Error;

use crate::lib_error_handling::SpriteShrinkCDError;

#[derive(Error, Debug)]
pub enum UtilError {
    #[error("Hash not found for {0} chunk")]
    MissingHash(String),

    #[error(
        "Reading the {expected} bytes stored at offset {offset} \
        returned {actual} bytes."
    )]
    WrongReadLength { offset: u64, expected: u32, actual: usize },

    #[error("A chunk's stored bytes are missing from the batch read for it.")]
    MissingStoredBytes,

    #[error("A worker thread stopped before sending its result.")]
    WorkerStopped,
}

/// Reads the stored bytes of the chunk or audio block that `index` lists
/// under `hash`.
///
/// # Errors
///
/// Returns `UtilError::MissingHash` if `index` doesn't list `hash`, or an
/// error from [`read_stored_at`].
pub fn read_by_hash<H, R, E>(
    index: &ChunkMap<H, ChunkLocation>,
    hash: &H,
    read_stored: &R,
) -> Result<Vec<u8>, SpriteShrinkCDError>
where
    H: Hashable,
    R: Fn(ChunkLocation) -> Result<Vec<u8>, E>,
    E: StdError + Send + Sync + 'static,
{
    read_stored_at(read_stored, find_location(index, hash)?)
}

/// Where `index` says the chunk or audio block under `hash` is stored.
///
/// # Errors
///
/// Returns `UtilError::MissingHash` if `index` doesn't list `hash`.
fn find_location<H: Hashable>(
    index: &ChunkMap<H, ChunkLocation>,
    hash: &H,
) -> Result<ChunkLocation, UtilError> {
    index
        .get(hash)
        .copied()
        .ok_or_else(|| UtilError::MissingHash(hash.to_string()))
}

/// Calls the host's `read_stored` for the bytes at `location` and checks
/// it returned all of them. An error from the host is kept as
/// `SpriteShrinkCDError::External`.
///
/// # Errors
///
/// Returns the host's error, or `UtilError::WrongReadLength` if it
/// returned more or fewer bytes than `location` records.
fn read_stored_at<R, E>(
    read_stored: &R,
    location: ChunkLocation,
) -> Result<Vec<u8>, SpriteShrinkCDError>
where
    R: Fn(ChunkLocation) -> Result<Vec<u8>, E>,
    E: StdError + Send + Sync + 'static,
{
    let data = read_stored(location)
        .map_err(|e| SpriteShrinkCDError::External(Box::new(e)))?;
    if data.len() != location.compressed_length as usize {
        return Err(UtilError::WrongReadLength {
            offset: location.offset,
            expected: location.compressed_length,
            actual: data.len(),
        }
        .into());
    }
    Ok(data)
}

/// A data chunk or audio block for `spawn_ordered_decoders` to read and
/// decode.
#[derive(Clone, Copy, Debug)]
pub struct StoredItem {
    location: ChunkLocation,
    decoded_len: usize,
}

impl StoredItem {
    /// The item `index` lists under `hash`, which decodes to `decoded_len`
    /// bytes.
    ///
    /// # Errors
    ///
    /// Returns `UtilError::MissingHash` if `index` doesn't list `hash`.
    pub fn new<H: Hashable>(
        index: &ChunkMap<H, ChunkLocation>,
        hash: &H,
        decoded_len: usize,
    ) -> Result<Self, UtilError> {
        let location = find_location(index, hash)?;
        Ok(Self { location, decoded_len })
    }

    /// What the item counts for in a run. A chunk is stored in fewer bytes
    /// than it decodes to, give or take a frame header, but a damaged index
    /// can record any length.
    fn size(&self) -> usize {
        self.decoded_len.max(self.location.compressed_length as usize)
    }
}

/// The most bytes a read that covers several items asks for. A run is
/// usually stored in far less, but a damaged index can record any length.
const MERGED_READ_LIMIT: u32 = 1024 * 1024;

/// The widest gap between two items that one read still covers.
///
/// A disc that shares most of its chunks with others in the archive skips
/// the chunks only they use. Many of those gaps are just under 16 KiB, and
/// slow storage reads through one sooner than it starts another read.
const MERGED_GAP_LIMIT: u32 = 16 * 1024;

/// The stored bytes of a run's items, as `read_run` read them.
#[derive(Debug)]
pub struct StoredRun {
    reads: Vec<Vec<u8>>,
    /// For each item, in the run's order: the read that covers it, and its
    /// bytes there.
    places: Vec<(usize, Range<usize>)>,
}

impl StoredRun {
    /// The stored bytes of the run's item at `position`.
    ///
    /// # Errors
    ///
    /// Returns `UtilError::MissingStoredBytes` if the run wasn't read with
    /// that item.
    fn item(&self, position: usize) -> Result<&[u8], UtilError> {
        self.places
            .get(position)
            .and_then(|(read, range)| self.reads.get(*read)?.get(range.clone()))
            .ok_or(UtilError::MissingStoredBytes)
    }
}

/// Reads the stored bytes of a run's items, in the order they're stored.
/// Items stored close together are read together, and an item the run
/// repeats is read once, so a run usually takes one or two reads.
///
/// # Errors
///
/// Returns an error from [`read_stored_at`].
pub fn read_run<R, E>(
    run: &[StoredItem],
    read_stored: &R,
) -> Result<StoredRun, SpriteShrinkCDError>
where
    R: Fn(ChunkLocation) -> Result<Vec<u8>, E>,
    E: StdError + Send + Sync + 'static,
{
    let mut wanted: Vec<(ChunkLocation, usize)> = run
        .iter()
        .enumerate()
        .map(|(position, item)| (item.location, position))
        .collect();
    wanted.sort_unstable_by_key(|(location, _)| {
        (location.offset, location.compressed_length)
    });

    let mut locations: Vec<ChunkLocation> = Vec::new();
    let mut places = vec![(0, 0..0); run.len()];
    for (location, position) in wanted {
        let range = locations
            .last_mut()
            .and_then(|read| cover(read, location))
            .unwrap_or_else(|| {
                locations.push(location);
                0..location.compressed_length as usize
            });
        *places.get_mut(position).ok_or(UtilError::MissingStoredBytes)? =
            (locations.len() - 1, range);
    }

    let reads = locations
        .into_iter()
        .map(|location| read_stored_at(read_stored, location))
        .collect::<Result<_, _>>()?;
    Ok(StoredRun { reads, places })
}

/// Makes `read` cover `item` too and returns where `item` is in it. `item`
/// must not start before `read`. One inside `read` is covered already; one
/// that starts within `MERGED_GAP_LIMIT` of its end extends it, up to
/// `MERGED_READ_LIMIT`. Returns `None`, with `read` unchanged, for any
/// other.
fn cover(
    read: &mut ChunkLocation,
    item: ChunkLocation,
) -> Option<Range<usize>> {
    let start = u32::try_from(item.offset.checked_sub(read.offset)?).ok()?;
    let end = start.checked_add(item.compressed_length)?;
    if end > read.compressed_length {
        let gap = start.saturating_sub(read.compressed_length);
        if gap > MERGED_GAP_LIMIT || end > MERGED_READ_LIMIT {
            return None;
        }
        read.compressed_length = end;
    }
    Some(start as usize..end as usize)
}

/// A fetch batch ends at this many chunks or blocks: enough to keep the
/// overhead of calling `get_data` low, and a limit that holds whatever
/// lengths a manifest records.
const FETCH_BATCH_ITEMS: usize = 64;

/// A fetch batch also ends once its recorded length reaches this many
/// bytes, so large chunks don't fill memory. Chunks read back from the
/// disc files are read at most 1 MiB at a time, so larger batches wouldn't
/// make the reads any larger.
const FETCH_BATCH_BYTES: usize = 1024 * 1024;

/// Starts a thread that calls `get_data` for the hashes in `items`, each
/// given with its recorded length, and sends each batch to `tx` in order.
/// It stops after an error, which it sends too, or once the receiver is
/// dropped.
pub fn spawn_data_fetcher<H, D, E>(
    items: Vec<(H, usize)>,
    get_data: D,
    tx: flume::Sender<Result<Vec<Vec<u8>>, SpriteShrinkCDError>>,
) -> thread::JoinHandle<()>
where
    H: Hashable,
    D: Fn(&[H]) -> Result<Vec<Vec<u8>>, E> + Send + Sync + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    thread::spawn(move || {
        let batches = split_runs(
            items,
            FETCH_BATCH_ITEMS,
            FETCH_BATCH_BYTES,
            |(_, len)| *len,
        );
        for batch in batches {
            let hashes: Vec<H> =
                batch.into_iter().map(|(hash, _)| hash).collect();
            match get_data(&hashes) {
                Ok(data) => {
                    if tx.send(Ok(data)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    //Returned to the caller, which reports it.
                    tracing::debug!("Data fetcher callback error: {}", e);
                    if tx
                        .send(Err(SpriteShrinkCDError::External(Box::new(e))))
                        .is_err()
                    {
                        tracing::debug!(
                            "The reader stopped before the error could reach it."
                        );
                    }
                    break;
                }
            }
        }
    })
}

/// How a stream's items are shared out among its workers and read.
#[derive(Clone, Copy, Debug)]
pub struct StreamPlan {
    /// A run ends at this many items.
    max_run_items: usize,
    /// How far ahead of the reader the workers decode, in decoded bytes,
    /// shared among them.
    read_ahead: usize,
    reading: Reading,
}

/// Who reads a stream's runs. Either way they're read one call at a time,
/// in order: read by many workers at once, they reach the storage out of
/// order, and an SD card can take far longer to return them.
#[derive(Clone, Copy, Debug)]
enum Reading {
    /// The workers, taking turns. Each reads a run, then decodes it.
    InTurn,
    /// A thread of its own, which reads about `batch_bytes` at a time and
    /// queues the runs for the workers.
    OwnThread { batch_bytes: usize },
}

impl Reading {
    /// The fewest runs a worker holds: one decoding and one waiting to be
    /// taken, and with a thread of its own, one waiting to be decoded.
    fn runs_per_worker(self) -> usize {
        match self {
            Self::InTurn => 2,
            Self::OwnThread { .. } => 3,
        }
    }
}

/// The plan for data chunks.
///
/// A chunk decodes in about 2 µs, about what handing it to another thread
/// costs, so workers get chunks in runs. zstd decodes much faster than the
/// sector loop rebuilds sectors, so a few runs refill quickly; decoding
/// further ahead only keeps more cores busy, which lowers the clock and the
/// cache hits of the sector loop.
///
/// Workers take turns reading, which costs little on fast storage, where a
/// run is read much faster than it's decoded. A thread of its own for the
/// reads was slower with many workers.
//
// The plans aren't `pub`: cbindgen would list `StreamPlan` in the C header.
pub(crate) const DATA_STREAM: StreamPlan = StreamPlan {
    max_run_items: 64,
    read_ahead: 2 * 1024 * 1024,
    reading: Reading::InTurn,
};

/// The plan for audio blocks.
///
/// Decoding a block takes far longer than handing it over, and single
/// blocks spread the work most evenly. FLAC decodes slower than the sector
/// loop consumes audio, so blocks decoded while the loop is in a data
/// region are time saved when it reaches the audio.
///
/// A thread of their own reads them. With one block to a run, taking turns
/// for each would hold back the decoders on fast storage.
pub(crate) const AUDIO_STREAM: StreamPlan = StreamPlan {
    max_run_items: 1,
    read_ahead: 16 * 1024 * 1024,
    reading: Reading::OwnThread { batch_bytes: 256 * 1024 },
};

/// A run also ends once its items' sizes add up to this many bytes, so
/// large chunks still spread across the workers.
const RUN_BYTE_TARGET: usize = 128 * 1024;

/// The most bytes the workers of one stream may hold, whatever the
/// read-ahead: the worker count is lowered so that the runs each one holds
/// (see `Reading::runs_per_worker`) fit, which only matters for large
/// chunks.
const IN_FLIGHT_BYTE_BUDGET: usize = 64 * 1024 * 1024;

/// A batch that a thread of its own reads ends at this many runs, whatever
/// stored lengths a damaged index records.
const BATCH_RUNS: usize = 64;

/// The most runs that wait to be decoded, for each worker, when a thread of
/// its own reads them. With only a few, one slow worker fills its queue and
/// holds up the reads the others are waiting for.
const QUEUED_RUNS: usize = 16;

/// What a worker sends back for a run: its items' decoded bytes, one
/// after another, or the error that stopped it. One buffer per run, so
/// the reader frees one buffer per run rather than one per item.
type RunResult = Result<Vec<u8>, SpriteShrinkCDError>;

/// Splits `items` into runs of at most `max_items` items, ending a run
/// early once its items' sizes, as `size` gives them, reach `byte_target`.
/// Every run holds at least one item.
fn split_runs<T>(
    items: Vec<T>,
    max_items: usize,
    byte_target: usize,
    size: impl Fn(&T) -> usize,
) -> Vec<Vec<T>> {
    let mut runs = Vec::new();
    let mut run = Vec::new();
    let mut run_bytes = 0usize;
    for item in items {
        run_bytes = run_bytes.saturating_add(size(&item));
        run.push(item);
        if run.len() >= max_items || run_bytes >= byte_target {
            runs.push(std::mem::take(&mut run));
            run_bytes = 0;
        }
    }
    if !run.is_empty() {
        runs.push(run);
    }
    runs
}

/// The size of the largest run in `runs`.
fn largest_run(runs: &[Vec<StoredItem>]) -> usize {
    runs.iter()
        .map(|run| {
            run.iter()
                .fold(0usize, |total, item| total.saturating_add(item.size()))
        })
        .max()
        .unwrap_or(0)
}

/// How many workers to start for `runs`: `requested` (at least 1), no
/// more than there are runs, and few enough that `runs_per_worker` runs for
/// each fit in `IN_FLIGHT_BYTE_BUDGET`.
fn worker_count_for(
    runs: &[Vec<StoredItem>],
    requested: usize,
    runs_per_worker: usize,
) -> usize {
    let per_worker = largest_run(runs).saturating_mul(runs_per_worker).max(1);
    let affordable = IN_FLIGHT_BYTE_BUDGET / per_worker;
    requested.min(affordable).min(runs.len()).max(1)
}

/// How many runs each of `workers` workers' channels holds: each worker's
/// share of `read_ahead`, in runs, less the one it's decoding. At least 1.
fn channel_depth_for(
    runs: &[Vec<StoredItem>],
    workers: usize,
    read_ahead: usize,
) -> usize {
    let per_worker = read_ahead / workers.max(1);
    (per_worker / largest_run(runs).max(1)).saturating_sub(1).max(1)
}

/// How many read runs each of `workers` workers' queues holds:
/// `QUEUED_RUNS`, or fewer if large runs would take the workers past
/// `IN_FLIGHT_BYTE_BUDGET`, counting the two other runs each holds. At
/// least 1.
fn queue_depth_for(runs: &[Vec<StoredItem>], workers: usize) -> usize {
    let per_worker = IN_FLIGHT_BYTE_BUDGET / workers.max(1);
    (per_worker / largest_run(runs).max(1))
        .saturating_sub(2)
        .clamp(1, QUEUED_RUNS)
}

/// A worker's place in the ring that passes the turn to read round a
/// stream's workers. There's one turn, so one worker reads at a time.
struct Turns {
    mine: flume::Receiver<()>,
    next: flume::Sender<()>,
}

impl Turns {
    /// The places of `workers` workers, in order. The first has the turn.
    fn ring(workers: usize) -> Vec<Self> {
        let (mut senders, receivers): (Vec<_>, Vec<_>) =
            (0..workers).map(|_| flume::bounded(1)).unzip();
        if let Some(first) = senders.first() {
            //The channel is empty and its receiver is in `receivers`.
            let _sent = first.send(());
            //Each worker passes the turn to the one after it.
            senders.rotate_left(1);
        }
        receivers
            .into_iter()
            .zip(senders)
            .map(|(mine, next)| Self { mine, next })
            .collect()
    }

    /// Waits for the turn. Returns false if it won't come, because the
    /// worker before this one has stopped.
    fn wait(&self) -> bool {
        self.mine.recv().is_ok()
    }

    /// Passes the turn on.
    fn pass(&self) {
        /*This fails only if the next worker has stopped: it has no runs
        left, or the reader has stopped. Nobody needs the turn then.*/
        let _unneeded = self.next.send(());
    }
}

/// Reads and decodes `items` on several worker threads, and returns the
/// stream the caller reads the decoded bytes from, in item order, with the
/// workers' handles.
///
/// `items` are in the order their bytes are needed. They're split into
/// runs (see `split_runs`); run `r` goes to worker `r % workers`, and each
/// worker sends its runs back on its own channel, sized by
/// `channel_depth_for`. Reading the channels in turn returns the runs in
/// order without a reorder buffer.
///
/// Runs are read with `read`, one call at a time and in order, by the
/// workers or by a thread of their own (see `Reading`). A worker that takes
/// turns passes the turn on as soon as it has read its run, so decoding
/// still overlaps. Run `r + 1` belongs to the next worker, so the turns
/// follow the run order. A worker decodes each item from its stored bytes
/// with `decode`, which also gets the item's decoded length.
///
/// Each worker makes its state with `new_state` once, when it decodes its
/// first item, and passes it to every `decode` call. An error, from
/// any of the three, replaces its whole run and reaches the reader at that
/// run's turn: the bytes before it are those of the earlier runs, in order.
/// If one call reads several runs, its error replaces the first. Nothing
/// more is read after a failed read. Dropping the stream closes the
/// channels, so a thread waiting to send stops; join the handles after
/// that.
pub fn spawn_ordered_decoders<'scope, 'env, S, N, R, D>(
    scope: &'scope Scope<'scope, 'env>,
    items: Vec<StoredItem>,
    plan: StreamPlan,
    worker_count: usize,
    new_state: &'env N,
    read: &'env R,
    decode: &'env D,
) -> (OrderedStream, Vec<ScopedJoinHandle<'scope, ()>>)
where
    N: Fn() -> Result<S, SpriteShrinkCDError> + Sync,
    R: Fn(&[StoredItem]) -> Result<StoredRun, SpriteShrinkCDError> + Sync,
    D: Fn(&mut S, &[u8], usize) -> Result<Vec<u8>, SpriteShrinkCDError> + Sync,
{
    let runs = split_runs(
        items,
        plan.max_run_items,
        RUN_BYTE_TARGET,
        StoredItem::size,
    );
    let run_count = runs.len();
    let workers =
        worker_count_for(&runs, worker_count, plan.reading.runs_per_worker());
    let depth = channel_depth_for(&runs, workers, plan.read_ahead);

    let mut receivers = Vec::with_capacity(workers);
    let mut handles = Vec::with_capacity(workers + 1);
    match plan.reading {
        Reading::InTurn => {
            let mut assigned: Vec<Vec<Vec<StoredItem>>> =
                (0..workers).map(|_| Vec::new()).collect();
            for (run, slot) in runs.into_iter().zip((0..workers).cycle()) {
                if let Some(worker_runs) = assigned.get_mut(slot) {
                    worker_runs.push(run);
                }
            }
            for (worker_runs, turns) in
                assigned.into_iter().zip(Turns::ring(workers))
            {
                let (tx, rx) = flume::bounded::<RunResult>(depth);
                receivers.push(rx);
                handles.push(scope.spawn(move || {
                    let fetched = worker_runs.into_iter().map_while(|run| {
                        //Once the stream is dropped, don't read for nothing.
                        if !turns.wait() || tx.is_disconnected() {
                            return None;
                        }
                        let stored = read(&run);
                        if stored.is_ok() {
                            turns.pass();
                        }
                        Some(stored.map(|stored| FetchedRun {
                            items: run,
                            stored: Arc::new(stored),
                            first: 0,
                        }))
                    });
                    decode_runs(fetched, &tx, new_state, decode);
                }));
            }
        }
        Reading::OwnThread { batch_bytes } => {
            let queue = queue_depth_for(&runs, workers);
            let mut queues = Vec::with_capacity(workers);
            for _ in 0..workers {
                let (queue_tx, queue_rx) = flume::bounded(queue);
                let (tx, rx) = flume::bounded::<RunResult>(depth);
                queues.push(queue_tx);
                receivers.push(rx);
                handles.push(scope.spawn(move || {
                    decode_runs(queue_rx.into_iter(), &tx, new_state, decode);
                }));
            }
            if run_count > 0 {
                handles.push(scope.spawn(move || {
                    fetch_batches(runs, batch_bytes, &queues, read);
                }));
            }
        }
    }

    let stream = OrderedStream {
        receivers,
        next_run: 0,
        run_count,
        run: Vec::new(),
        start: 0,
        spanning: Vec::new(),
    };
    (stream, handles)
}

/// A run ready to decode. Its items' stored bytes are those at `first` and
/// on in `stored`, which other runs read with it share.
struct FetchedRun {
    items: Vec<StoredItem>,
    stored: Arc<StoredRun>,
    first: usize,
}

/// Reads `runs` in order, one batch at a time, and hands run `r` to
/// `queues[r % queues.len()]`. A batch ends once its items' stored lengths
/// reach `batch_bytes`, or at `BATCH_RUNS` runs. Stops after a failed read,
/// whose error takes the place of the batch's first run, or once a worker
/// has stopped.
fn fetch_batches<R>(
    runs: Vec<Vec<StoredItem>>,
    batch_bytes: usize,
    queues: &[flume::Sender<Result<FetchedRun, SpriteShrinkCDError>>],
    read: &R,
) where
    R: Fn(&[StoredItem]) -> Result<StoredRun, SpriteShrinkCDError>,
{
    let stored_len = |run: &Vec<StoredItem>| {
        run.iter().fold(0usize, |total, item| {
            total.saturating_add(item.location.compressed_length as usize)
        })
    };
    let mut queues = queues.iter().cycle();
    for batch in split_runs(runs, BATCH_RUNS, batch_bytes, stored_len) {
        let stored = match read(&batch.concat()) {
            Ok(stored) => Arc::new(stored),
            Err(error) => {
                if let Some(queue) = queues.next() {
                    //This fails only if nobody needs the error any more.
                    let _unneeded = queue.send(Err(error));
                }
                return;
            }
        };
        let mut first = 0;
        for (items, queue) in batch.into_iter().zip(&mut queues) {
            let count = items.len();
            let stored = Arc::clone(&stored);
            if queue.send(Ok(FetchedRun { items, stored, first })).is_err() {
                return;
            }
            first += count;
        }
    }
}

/// A worker's loop: decodes each of `runs` and sends it to `tx`, until they
/// end, one fails, or the stream is dropped.
fn decode_runs<S, N, D>(
    runs: impl Iterator<Item = Result<FetchedRun, SpriteShrinkCDError>>,
    tx: &flume::Sender<RunResult>,
    new_state: &N,
    decode: &D,
) where
    N: Fn() -> Result<S, SpriteShrinkCDError>,
    D: Fn(&mut S, &[u8], usize) -> Result<Vec<u8>, SpriteShrinkCDError>,
{
    let mut state = None;
    for run in runs {
        let result = run.and_then(|FetchedRun { items, stored, first }| {
            let state = match &mut state {
                Some(state) => state,
                None => state.insert(new_state()?),
            };
            let run_bytes = items.iter().fold(0usize, |total, item| {
                total.saturating_add(item.decoded_len)
            });
            let mut decoded = Vec::with_capacity(run_bytes);
            for (position, item) in (first..).zip(&items) {
                decoded.extend_from_slice(&decode(
                    state,
                    stored.item(position)?,
                    item.decoded_len,
                )?);
            }
            Ok(decoded)
        });
        let failed = result.is_err();
        /*A failed send means the stream was dropped, and after an error
        there's nothing more to do.*/
        if tx.send(result).is_err() || failed {
            break;
        }
    }
}

/// The decoded bytes of one stream, in order, from the workers
/// `spawn_ordered_decoders` started.
///
/// It lends bytes straight from the run it's reading; only a take that
/// spans two runs is copied, into `spanning`. It holds one run at a time,
/// so the workers' channels and runs bound its memory.
#[derive(Debug)]
pub struct OrderedStream {
    receivers: Vec<flume::Receiver<RunResult>>,
    /// The run to receive next; it comes from worker `next_run % workers`.
    next_run: usize,
    run_count: usize,
    /// The run being read; its bytes before `start` have been taken.
    run: Vec<u8>,
    start: usize,
    /// Holds the bytes of a take that spans runs.
    spanning: Vec<u8>,
}

impl OrderedStream {
    /// Takes the next `amount` bytes, receiving runs as needed, and lends
    /// them until the next call. Returns `None` if the stream ends before
    /// that many.
    ///
    /// # Errors
    ///
    /// The error a worker hit, at its run's turn, or
    /// `UtilError::WorkerStopped` if a worker stopped without sending its
    /// run (it panicked; joining it raises the panic).
    pub fn take(
        &mut self,
        amount: usize,
    ) -> Result<Option<&[u8]>, SpriteShrinkCDError> {
        let start = self.start;
        if self.run.len() - start >= amount {
            self.start = start + amount;
            return Ok(self.run.get(start..self.start));
        }

        /*The take spans the end of this run, so gather it from as many runs
        as it covers.*/
        self.spanning.clear();
        loop {
            let wanted = amount - self.spanning.len();
            let end = self.run.len().min(self.start.saturating_add(wanted));
            self.spanning.extend_from_slice(
                self.run.get(self.start..end).unwrap_or_default(),
            );
            self.start = end;
            if self.spanning.len() == amount {
                return Ok(Some(&self.spanning));
            }
            if self.next_run == self.run_count {
                return Ok(None);
            }
            self.run = self.receive_next()?;
            self.start = 0;
        }
    }

    /// Receives the next run, in turn.
    fn receive_next(&mut self) -> Result<Vec<u8>, SpriteShrinkCDError> {
        let run = self
            .receivers
            .get(self.next_run % self.receivers.len().max(1))
            .ok_or(UtilError::WorkerStopped)?
            .recv()
            .map_err(|_disconnected| UtilError::WorkerStopped)??;
        self.next_run += 1;
        Ok(run)
    }
}

/// Jobs each worker of an `OrderedPool` holds at once: one it's working on
/// and one waiting.
const POOL_JOBS_PER_WORKER: usize = 2;

/// Starts `worker_count` workers (at least 1) that each run `work` on the
/// jobs they're given, and returns the pool that hands them out with the
/// workers' handles.
///
/// Job `k` goes to worker `k % workers`, and each worker returns its
/// results on its own channel, so reading the channels in turn gives the
/// results in the order the jobs were submitted. Dropping the pool closes
/// the channels, so the workers stop; join the handles after that.
pub fn spawn_ordered_pool<'scope, 'env, I, O, F>(
    scope: &'scope Scope<'scope, 'env>,
    worker_count: usize,
    work: &'env F,
) -> (OrderedPool<I, O>, Vec<ScopedJoinHandle<'scope, ()>>)
where
    I: Send + 'scope,
    O: Send + 'scope,
    F: Fn(I) -> O + Sync,
{
    let workers = worker_count.max(1);
    let mut senders = Vec::with_capacity(workers);
    let mut receivers = Vec::with_capacity(workers);
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let (job_tx, job_rx) = flume::bounded::<I>(POOL_JOBS_PER_WORKER);
        let (result_tx, result_rx) = flume::bounded::<O>(POOL_JOBS_PER_WORKER);
        senders.push(job_tx);
        receivers.push(result_rx);
        handles.push(scope.spawn(move || {
            //Ends once the pool drops its sender and the queue is empty.
            for job in &job_rx {
                if result_tx.send(work(job)).is_err() {
                    break;
                }
            }
        }));
    }

    let pool = OrderedPool { senders, receivers, submitted: 0, received: 0 };
    (pool, handles)
}

/// Hands jobs to the workers `spawn_ordered_pool` started and returns their
/// results in submission order.
///
/// At most `POOL_JOBS_PER_WORKER` jobs per worker are out at once, which
/// both bounds memory and means a submit never waits on a full channel.
#[derive(Debug)]
pub struct OrderedPool<I, O> {
    senders: Vec<flume::Sender<I>>,
    receivers: Vec<flume::Receiver<O>>,
    submitted: usize,
    received: usize,
}

impl<I, O> OrderedPool<I, O> {
    /// Submits `job`. If as many jobs as the workers can hold are already
    /// out, first waits for the oldest one's result and returns it.
    ///
    /// # Errors
    ///
    /// `UtilError::WorkerStopped` if a worker has stopped (it panicked;
    /// joining it raises the panic).
    pub fn submit(&mut self, job: I) -> Result<Option<O>, UtilError> {
        let window = self.senders.len() * POOL_JOBS_PER_WORKER;
        let oldest = if self.submitted - self.received >= window {
            Some(self.receive_oldest()?)
        } else {
            None
        };

        self.senders
            .get(self.submitted % self.senders.len().max(1))
            .ok_or(UtilError::WorkerStopped)?
            .send(job)
            .map_err(|_disconnected| UtilError::WorkerStopped)?;
        self.submitted += 1;
        Ok(oldest)
    }

    /// The oldest result not yet returned, waiting for it if needed, or
    /// `None` once every submitted job's result has been returned.
    ///
    /// # Errors
    ///
    /// As `submit`.
    pub fn next_result(&mut self) -> Result<Option<O>, UtilError> {
        if self.received == self.submitted {
            return Ok(None);
        }
        self.receive_oldest().map(Some)
    }

    fn receive_oldest(&mut self) -> Result<O, UtilError> {
        let result = self
            .receivers
            .get(self.received % self.receivers.len().max(1))
            .ok_or(UtilError::WorkerStopped)?
            .recv()
            .map_err(|_disconnected| UtilError::WorkerStopped)?;
        self.received += 1;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        io,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use super::*;

    #[test]
    fn a_stored_read_must_return_every_byte_it_asks_for() {
        let location = ChunkLocation { offset: 8, compressed_length: 3 };
        let returning = |len: usize| {
            move |_: ChunkLocation| Ok::<_, io::Error>(vec![0; len])
        };

        assert_eq!(read_stored_at(&returning(3), location).unwrap(), [0; 3]);

        for len in [2, 4] {
            let Err(SpriteShrinkCDError::Util(UtilError::WrongReadLength {
                offset: 8,
                expected: 3,
                actual,
            })) = read_stored_at(&returning(len), location)
            else {
                panic!("a read returning {len} of 3 bytes was accepted");
            };
            assert_eq!(actual, len);
        }

        let failing = |_| Err(io::Error::other("host read failed"));
        let err = read_stored_at(&failing, location).unwrap_err();
        assert!(err.to_string().contains("host read failed"), "{err}");
    }

    #[test]
    fn a_run_is_read_in_stored_order_with_neighbours_merged() {
        const HALF: u32 = MERGED_READ_LIMIT / 2 + 1;
        const GAP: u64 = MERGED_GAP_LIMIT as u64;
        let index: ChunkMap<u64, ChunkLocation> = [
            (1, 10, 3),
            (2, 13, 4),
            // The widest gap that's read through, then one byte more.
            (3, 17 + GAP, 5),
            (4, 23 + 2 * GAP, HALF),
            // A neighbour too long to read together.
            (5, 23 + 2 * GAP + u64::from(HALF), HALF),
        ]
        .into_iter()
        .map(|(hash, offset, compressed_length)| {
            (hash, ChunkLocation { offset, compressed_length })
        })
        .collect();
        // Each stored byte is the low byte of its offset.
        let stored = |location: ChunkLocation| -> Vec<u8> {
            (location.offset..)
                .take(location.compressed_length as usize)
                .map(|offset| offset.to_le_bytes()[0])
                .collect()
        };
        let reads = RefCell::new(Vec::new());
        let read_stored = |location: ChunkLocation| {
            reads
                .borrow_mut()
                .push((location.offset, location.compressed_length));
            Ok::<_, io::Error>(stored(location))
        };

        let order = [5, 2, 3, 1, 4, 2];
        let run: Vec<StoredItem> = order
            .iter()
            .map(|hash| StoredItem::new(&index, hash, 1).unwrap())
            .collect();
        let read = read_run(&run, &read_stored).unwrap();
        for (position, hash) in order.iter().enumerate() {
            assert!(
                read.item(position).unwrap() == stored(index[hash]),
                "wrong bytes for item {hash}"
            );
        }
        read.item(order.len()).unwrap_err();
        let last = 23 + 2 * GAP;
        assert_eq!(
            reads.take(),
            [
                (10, 12 + MERGED_GAP_LIMIT),
                (last, HALF),
                (last + u64::from(HALF), HALF)
            ]
        );
    }

    /// What `take_all` got from a stream: the bytes before it ended or
    /// failed, the error, and every item read, in the order the reads were
    /// made.
    struct Taken {
        bytes: Vec<u8>,
        error: Option<SpriteShrinkCDError>,
        reads: Vec<u8>,
    }

    /// An item whose offset is `value`, for a test's `read` to go by.
    fn item(value: u8, decoded_len: usize) -> StoredItem {
        let location =
            ChunkLocation { offset: value.into(), compressed_length: 1 };
        StoredItem { location, decoded_len }
    }

    /// The value of an item `item` made.
    fn value(item: &StoredItem) -> u8 {
        item.location.offset.to_le_bytes()[0]
    }

    /// The stored bytes of `items`, each its value.
    fn stored(items: &[StoredItem]) -> StoredRun {
        StoredRun {
            reads: vec![items.iter().map(value).collect()],
            places: (0..items.len()).map(|at| (0, at..at + 1)).collect(),
        }
    }

    /// Decodes `items`, each a value and its length, with `workers` workers
    /// and takes the stream `step` bytes at a time until it ends or fails.
    /// Each item is stored as one byte, its value, and decodes to that
    /// repeated. Reading item 13 fails, or decoding it without `bad_read`.
    /// Odd items take longer to decode, and so do runs that start with one
    /// to read, so workers finish out of turn.
    fn take_all(
        items: &[(u8, usize)],
        plan: StreamPlan,
        workers: usize,
        step: usize,
        bad_read: bool,
    ) -> Taken {
        let pause = |item: u8| {
            if item % 2 == 1 {
                thread::sleep(std::time::Duration::from_micros(200));
            }
        };
        let failed = || UtilError::MissingHash("13".to_string());
        let reads = Mutex::new(Vec::new());
        let reading = AtomicBool::new(false);
        let read = |run: &[StoredItem]| {
            let overlaps = reading.swap(true, Ordering::SeqCst);
            assert!(!overlaps, "two reads at once");
            reads.lock().unwrap().extend(run.iter().map(value));
            pause(value(&run[0]));
            reading.store(false, Ordering::SeqCst);
            if bad_read && run.iter().any(|item| value(item) == 13) {
                return Err(failed().into());
            }
            Ok(stored(run))
        };
        let new_state = || Ok(());
        let decode = |(): &mut (), stored: &[u8], len: usize| {
            if stored == [13] {
                return Err(failed().into());
            }
            pause(stored[0]);
            Ok(vec![stored[0]; len])
        };
        let total: usize = items.iter().map(|(_, len)| len).sum();
        let items =
            items.iter().map(|&(value, len)| item(value, len)).collect();
        let (bytes, error) = thread::scope(|scope| {
            let (mut stream, handles) = spawn_ordered_decoders(
                scope, items, plan, workers, &new_state, &read, &decode,
            );
            let mut taken = Vec::new();
            let mut error = None;
            while taken.len() < total {
                match stream.take(step.min(total - taken.len())) {
                    Ok(Some(bytes)) => taken.extend_from_slice(bytes),
                    Ok(None) => break,
                    Err(e) => {
                        error = Some(e);
                        break;
                    }
                }
            }
            drop(stream);
            for handle in handles {
                handle.join().unwrap();
            }
            (taken, error)
        });
        Taken { bytes, error, reads: reads.into_inner().unwrap() }
    }

    /// Runs of `max_run_items`, read in turn, or by a thread of their own
    /// at least eight items at a time.
    fn plans(max_run_items: usize) -> [StreamPlan; 2] {
        [Reading::InTurn, Reading::OwnThread { batch_bytes: 8 }].map(
            |reading| StreamPlan { max_run_items, reading, ..AUDIO_STREAM },
        )
    }

    #[test]
    fn decoded_bytes_come_out_in_item_order_with_any_worker_count() {
        let items: Vec<(u8, usize)> = (0..12)
            .chain(14..60)
            .map(|item| (item, usize::from(item % 5) * 700 + 1))
            .collect();
        let expected: Vec<u8> =
            items.iter().flat_map(|&(item, len)| vec![item; len]).collect();

        for (run_items, workers, step) in
            [(1, 1, 2352), (1, 4, 2048), (64, 4, 2352), (3, 7, 1)]
        {
            let case = format!("runs of {run_items}, {workers} workers");
            let in_order: Vec<u8> = items.iter().map(|item| item.0).collect();
            for plan in plans(run_items) {
                let taken = take_all(&items, plan, workers, step, false);
                assert!(taken.error.is_none(), "{case}: {:?}", taken.error);
                assert!(taken.bytes == expected, "{case}");
                assert_eq!(taken.reads, in_order, "{case}");
            }
        }
    }

    #[test]
    fn an_error_comes_at_its_runs_turn_after_the_runs_before_it() {
        // Runs of two: item 13 fails, so the error replaces its run, items
        // 12 and 13, or the first run of the read that fails. A thread of
        // its own reads four runs at a time, here items 8 to 15.
        let items: Vec<(u8, usize)> = (0..30).map(|item| (item, 100)).collect();
        for (plan, bad_read) in
            plans(2).into_iter().flat_map(|plan| [(plan, false), (plan, true)])
        {
            let Taken { bytes, error, reads } =
                take_all(&items, plan, 4, 64, bad_read);
            let (error_at, last_read) = match plan.reading {
                Reading::OwnThread { .. } if bad_read => (8, 15),
                _ => (12, 13),
            };
            let before: Vec<u8> =
                (0..error_at).flat_map(|item| vec![item; 100]).collect();

            assert!(before.starts_with(&bytes), "{} bytes taken", bytes.len());
            assert!(
                bytes.len() > before.len() - 64,
                "{} bytes taken",
                bytes.len()
            );
            assert!(
                matches!(
                    error,
                    Some(SpriteShrinkCDError::Util(UtilError::MissingHash(_)))
                ),
                "{error:?}"
            );
            // Nothing is read after the read that fails.
            if bad_read {
                assert_eq!(reads, (0..=last_read).collect::<Vec<u8>>());
            }
        }
    }

    #[test]
    fn dropping_the_stream_early_stops_the_workers() {
        // No read-ahead, so each channel holds one run, and each worker has
        // more runs than that and its queue hold: every thread is waiting
        // to send, or for its turn to read, when the stream is dropped. The
        // joins would hang if a closed channel didn't stop them.
        let new_state = || Ok(());
        let items_read = AtomicUsize::new(0);
        let read = |run: &[StoredItem]| {
            items_read.fetch_add(run.len(), Ordering::SeqCst);
            Ok(stored(run))
        };
        let decode =
            |(): &mut (), stored: &[u8], len: usize| Ok(vec![stored[0]; len]);

        // A thread of its own ends a read at `BATCH_RUNS` runs if their
        // stored lengths don't.
        for reading in
            [Reading::InTurn, Reading::OwnThread { batch_bytes: usize::MAX }]
        {
            let plan = StreamPlan { max_run_items: 1, read_ahead: 0, reading };
            let items = (0..=255).map(|value| item(value, 64)).collect();
            thread::scope(|scope| {
                let (mut stream, handles) = spawn_ordered_decoders(
                    scope, items, plan, 4, &new_state, &read, &decode,
                );
                assert_eq!(stream.take(64).unwrap(), Some(&[0; 64][..]));
                drop(stream);
                for handle in handles {
                    handle.join().unwrap();
                }
            });
            // The rest of the items aren't read for nothing.
            let items_read = items_read.swap(0, Ordering::SeqCst);
            assert!(items_read < 256, "{items_read} items read");
        }
    }

    #[test]
    fn an_ordered_pool_returns_results_in_submission_order_and_stops_when_dropped()
     {
        // Odd jobs take longer, so workers finish out of turn; 200 jobs on
        // 3 workers go round the window many times.
        let work = |job: u32| {
            if job % 2 == 1 {
                thread::sleep(std::time::Duration::from_micros(100));
            }
            job * 10
        };
        thread::scope(|scope| {
            let (mut pool, handles) = spawn_ordered_pool(scope, 3, &work);
            let mut results = Vec::new();
            for job in 0..200 {
                results.extend(pool.submit(job).unwrap());
            }
            while let Some(result) = pool.next_result().unwrap() {
                results.push(result);
            }
            assert_eq!(
                results,
                (0..200).map(|job| job * 10).collect::<Vec<_>>()
            );
            drop(pool);
            for handle in handles {
                handle.join().unwrap();
            }
        });

        // Dropped with jobs out: the workers stop instead of waiting.
        thread::scope(|scope| {
            let (mut pool, handles) = spawn_ordered_pool(scope, 2, &work);
            for job in 0..4 {
                pool.submit(job).unwrap();
            }
            drop(pool);
            for handle in handles {
                handle.join().unwrap();
            }
        });
    }

    #[test]
    fn runs_end_at_their_item_or_byte_limit_and_cap_the_workers() {
        let runs =
            |count: usize, compressed_length: u32, decoded_len: usize| {
                let location = ChunkLocation { offset: 0, compressed_length };
                split_runs(
                    vec![StoredItem { location, decoded_len }; count],
                    DATA_STREAM.max_run_items,
                    RUN_BYTE_TARGET,
                    StoredItem::size,
                )
            };

        let small = runs(200, 1500, 2048);
        let lengths: Vec<usize> = small.iter().map(Vec::len).collect();
        // 64 chunks of 2 KiB reach the 128 KiB target together.
        assert_eq!(lengths, [64, 64, 64, 8]);
        assert_eq!(worker_count_for(&small, 23, 2), 4);
        assert_eq!(queue_depth_for(&small, 4), QUEUED_RUNS);

        // 16 MiB items: one per run, and two runs per worker in 64 MiB. A
        // damaged index can give small chunks a stored length like that.
        for large in [runs(10, 1500, 16 << 20), runs(10, 16 << 20, 2048)] {
            assert_eq!(large.len(), 10);
            assert_eq!(worker_count_for(&large, 23, 2), 2);
            // One worker, with three runs or four, stays within 64 MiB.
            assert_eq!(worker_count_for(&large, 23, 3), 1);
            assert_eq!(queue_depth_for(&large, 1), 2);
        }
        assert_eq!(worker_count_for(&[], 23, 2), 1);
    }
}
