use std::time::{Duration, Instant};

use indicatif::{ProgressBar, ProgressStyle};
use sprite_shrink::MAX_WINDOW_SIZE;
use tracing::{debug, warn};

use crate::{arg_handling::Args, error_handling::CliError};

/// The largest dictionary size, in bytes, that auto-tune tries.
const MAX_TUNED_DICTIONARY_SIZE: u64 = 1024 * 1024;

/// The smallest window size, in bytes, that auto-tune tries.
const MIN_TUNED_WINDOW_SIZE: u64 = 512;

/// The smallest dictionary size, in bytes, that auto-tune tries.
const MIN_TUNED_DICTIONARY_SIZE: u64 = 8 * 1024;

/// Where [`tune`] starts, and which way it may go.
#[derive(Clone, Copy, Debug)]
pub struct Search {
    /// The first size measured.
    start: u64,
    /// The size used without auto-tune. If tuning stops before measuring
    /// it, it's the result. Doubling from `start` reaches it.
    default: u64,
    /// The smallest size tried, at least 1.
    min: u64,
    /// The largest size tried, at least `default`.
    max: u64,
    /// Whether to try sizes below `start` when the one above it isn't
    /// better.
    downwards: bool,
}

impl Search {
    /// From the default size, up first, then down if up didn't help.
    fn around(default: u64, min: u64, max: u64) -> Self {
        debug_assert!(
            0 < min && min <= default && default <= max,
            "{min} {default} {max}"
        );
        Self { start: default, default, min, max, downwards: true }
    }

    /// From the size below the default, up only.
    fn up_from_below(default: u64, max: u64) -> Self {
        let start = default / 2;
        debug_assert!(
            start > 0 && start * 2 == default && default <= max,
            "{default} {max}"
        );
        Self { start, default, min: start, max, downwards: false }
    }

    /// Default mode's window sizes, around the default.
    pub fn default_window(default: u64) -> Self {
        Self::around(default, MIN_TUNED_WINDOW_SIZE, MAX_WINDOW_SIZE)
    }

    /// Default mode's dictionary sizes, around the default.
    pub fn default_dictionary(default: u64) -> Self {
        Self::around(
            default,
            MIN_TUNED_DICTIONARY_SIZE,
            MAX_TUNED_DICTIONARY_SIZE,
        )
    }

    /// Optical mode's window sizes: disc data is expected to want larger
    /// sizes than ROM sets, so from the size below the default, upwards.
    pub fn optical_window(default: u64) -> Self {
        Self::up_from_below(default, MAX_WINDOW_SIZE)
    }

    /// The first size measured.
    pub fn start(&self) -> u64 {
        self.start
    }

    /// Optical mode's dictionary sizes, from the size below the default,
    /// upwards.
    pub fn optical_dictionary(default: u64) -> Self {
        Self::up_from_below(default, MAX_TUNED_DICTIONARY_SIZE)
    }
}

/// How a measurement compared with the best so far.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    /// Smaller than any before: try the next size the same way.
    Better,
    /// Not smaller: stop going this way.
    Worse,
    /// Took longer than the timeout: stop tuning. Its result still counts
    /// if it was better, since it has already finished.
    Slow,
}

/// The measurements so far, for [`tune`].
struct Tuner<'a, E, M: FnMut(u64) -> Result<u64, E>> {
    measure: M,
    timeout: Option<Duration>,
    what: &'a str,
    default: u64,
    measured_default: bool,
    best: Option<(u64, u64)>,
}

impl<E, M: FnMut(u64) -> Result<u64, E>> Tuner<'_, E, M> {
    fn try_size(&mut self, size: u64) -> Result<Step, E> {
        debug!("Testing {} size: {size}", self.what);
        let start_time = Instant::now();
        let result = (self.measure)(size)?;
        let elapsed = start_time.elapsed();
        debug!("Estimated size = {result}, best so far = {:?}", self.best);

        self.measured_default |= size == self.default;
        let better = self.best.is_none_or(|(_, best)| result < best);
        if better {
            self.best = Some((size, result));
        }
        if let Some(timeout) = self.timeout
            && elapsed > timeout
        {
            warn!(
                "Auto-tune for {} size {size} took longer than {timeout:?}. \
                 Stopping with the best result so far.",
                self.what
            );
            return Ok(Step::Slow);
        }
        Ok(if better { Step::Better } else { Step::Worse })
    }

    /// The best size measured, or the default if tuning stopped before
    /// measuring it.
    fn finish(self) -> u64 {
        let size = match self.best {
            Some((size, _)) if self.measured_default => size,
            _ => self.default,
        };
        debug!("Optimal {} size found to be {size} bytes.", self.what);
        size
    }
}

/// Finds the size with the smallest `measure` result, and returns it.
/// `what` names the setting in log messages.
///
/// Measures `search.start`, then doubles while each result is smaller than
/// the best so far. If the first size above `start` isn't smaller and
/// `search.downwards` is set, it halves from `start` the same way instead.
/// Sizes stay within `search.min` and `search.max`.
///
/// A measurement that took longer than `timeout` stops tuning; its result
/// still counts. If that happens before `search.default` was measured, the
/// default is returned: the best measured so far might be worse than it,
/// so tuning never does worse than not tuning.
///
/// # Errors
///
/// Returns the first error from `measure`.
fn tune<E>(
    search: Search,
    timeout: Option<Duration>,
    what: &str,
    measure: impl FnMut(u64) -> Result<u64, E>,
) -> Result<u64, E> {
    let mut tuner = Tuner {
        measure,
        timeout,
        what,
        default: search.default,
        measured_default: false,
        best: None,
    };

    if tuner.try_size(search.start)? == Step::Slow {
        return Ok(tuner.finish());
    }

    let mut size = search.start;
    let mut went_up = false;
    while let Some(next) =
        size.checked_mul(2).filter(|&next| next <= search.max)
    {
        match tuner.try_size(next)? {
            Step::Better => {
                went_up = true;
                size = next;
            }
            Step::Worse => break,
            Step::Slow => return Ok(tuner.finish()),
        }
    }

    if search.downwards && !went_up {
        size = search.start;
        /*`min` is at least 1, so each step is smaller and this ends.*/
        loop {
            let next = size / 2;
            if next < search.min {
                break;
            }
            match tuner.try_size(next)? {
                Step::Better => size = next,
                Step::Worse => break,
                Step::Slow => return Ok(tuner.finish()),
            }
        }
    }

    Ok(tuner.finish())
}

/// A spinner showing `message` while tuning, if `--progress` is set.
fn tuning_spinner(args: &Args, message: &'static str) -> Option<ProgressBar> {
    if !args.progress {
        return None;
    }
    let bar = ProgressBar::new_spinner();
    bar.enable_steady_tick(Duration::from_millis(500));
    bar.set_style(
        ProgressStyle::with_template("{msg} {spinner}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner())
            .tick_strings(&["   ", ".  ", ".. ", "...", " ..", "  .", "   "]),
    );
    bar.set_message(message);
    Some(bar)
}

/// Finds the dictionary size giving the smallest archive, searching as
/// `search` says. `measure` returns the estimated archive size for a
/// dictionary size.
///
/// # Errors
///
/// Returns the first error from `measure`.
pub fn auto_tune_dict(
    args: &Args,
    search: Search,
    measure: impl FnMut(u64) -> Result<u64, CliError>,
) -> Result<u64, CliError> {
    let timeout_dur = args.autotune_timeout.map(Duration::from_secs);
    let dictionary_bar = tuning_spinner(args, "Tuning dictionary size");

    let best_dict_size = tune(search, timeout_dur, "dictionary", measure)?;

    if let Some(bar) = &dictionary_bar {
        bar.finish_with_message("Optimal dictionary size found.");
    }

    Ok(best_dict_size)
}

/// Finds the chunking window size giving the smallest archive, searching
/// as `search` says. `measure` chunks the input with a window size and
/// returns the estimated archive size.
///
/// # Errors
///
/// Returns the first error from `measure`.
pub fn auto_tune_win(
    args: &Args,
    search: Search,
    measure: impl FnMut(u64) -> Result<u64, CliError>,
) -> Result<u64, CliError> {
    let timeout_dur = args.autotune_timeout.map(Duration::from_secs);
    let window_bar = tuning_spinner(args, "Tuning window size");

    let best_window_size = tune(search, timeout_dur, "window", measure)?;

    if let Some(bar) = &window_bar {
        bar.finish_with_message("Optimal window size found.");
    }

    Ok(best_window_size)
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::HashMap, thread};

    use super::*;

    /// Runs `tune` with `results` as each size's measurement, sleeping
    /// `delay` in the sizes listed in `slow`, and returns the best size and
    /// the sizes measured, in order.
    fn run_tune(
        search: Search,
        timeout: Option<Duration>,
        slow: &[u64],
        results: &[(u64, u64)],
    ) -> (u64, Vec<u64>) {
        let results: HashMap<u64, u64> = results.iter().copied().collect();
        let measured = RefCell::new(Vec::new());
        let best = tune(search, timeout, "test", |size| {
            if slow.contains(&size) {
                thread::sleep(Duration::from_millis(5));
            }
            measured.borrow_mut().push(size);
            Ok::<_, CliError>(results[&size])
        })
        .unwrap();
        (best, measured.into_inner())
    }

    const AROUND_2K: Search = Search {
        start: 2048,
        default: 2048,
        min: 512,
        max: 1 << 20,
        downwards: true,
    };

    #[test]
    fn tuning_goes_up_from_the_default_while_it_improves() {
        let (best, measured) = run_tune(
            AROUND_2K,
            None,
            &[],
            &[(2048, 50), (4096, 40), (8192, 30), (16384, 35)],
        );
        assert_eq!(best, 8192);
        assert_eq!(measured, [2048, 4096, 8192, 16384]);
    }

    #[test]
    fn tuning_goes_down_when_the_size_above_the_default_is_worse() {
        let (best, measured) = run_tune(
            AROUND_2K,
            None,
            &[],
            &[(2048, 50), (4096, 60), (1024, 40), (512, 45)],
        );
        assert_eq!(best, 1024);
        assert_eq!(measured, [2048, 4096, 1024, 512]);
    }

    #[test]
    fn tuning_from_below_goes_up_only() {
        let search = Search::up_from_below(8192, 1 << 20);
        let (best, measured) =
            run_tune(search, None, &[], &[(4096, 50), (8192, 60)]);
        assert_eq!(best, 4096);
        assert_eq!(measured, [4096, 8192]);
    }

    #[test]
    fn tuning_stays_within_the_limits() {
        let search = Search { max: 4096, ..AROUND_2K };
        let (best, measured) =
            run_tune(search, None, &[], &[(2048, 40), (4096, 30)]);
        assert_eq!(best, 4096);
        assert_eq!(measured, [2048, 4096]);

        let search = Search { min: 1024, ..AROUND_2K };
        let (best, measured) =
            run_tune(search, None, &[], &[(2048, 40), (4096, 50), (1024, 30)]);
        assert_eq!(best, 1024);
        assert_eq!(measured, [2048, 4096, 1024]);
    }

    /*Tuning used to start at the smallest size, and a slow first trial
    kept it even when the default was better.*/
    #[test]
    fn a_slow_trial_before_the_default_keeps_the_default() {
        let search = Search::up_from_below(8192, 1 << 20);
        let (best, measured) = run_tune(
            search,
            Some(Duration::from_millis(1)),
            &[4096],
            &[(4096, 10), (8192, 20)],
        );
        assert_eq!(best, 8192);
        assert_eq!(measured, [4096]);
    }

    #[test]
    fn a_slow_trial_after_the_default_keeps_its_result() {
        let (best, measured) = run_tune(
            AROUND_2K,
            Some(Duration::from_millis(1)),
            &[4096],
            &[(2048, 50), (4096, 40), (8192, 30)],
        );
        assert_eq!(best, 4096);
        assert_eq!(measured, [2048, 4096]);
    }

    #[test]
    fn a_measurement_error_stops_tuning() {
        let result = tune(AROUND_2K, None, "test", |_| {
            Err::<u64, _>(CliError::Cancelled)
        });
        assert!(matches!(result, Err(CliError::Cancelled)));
    }
}
