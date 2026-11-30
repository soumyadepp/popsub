//! Combines repeated runs of one scenario into a single result of medians.
//!
//! `--runs` runs each scenario several times in a row. A single run can be thrown off by the
//! disk, a background program or the scheduler, so the report shows the median of every
//! number, and a range for deliveries a second and the 99th percentile to say how far the runs
//! disagreed.

use crate::scenario::{GroupResult, Latency, ScenarioResult, Spread};

/// Finds the middle of some readings.
///
/// Args:
///     values: The readings, in any order.
///
/// Returns:
///     The middle reading, or the mean of the two middle ones when there is an even number of
///     them. `None` when there are no readings.
pub fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    match sorted.len() {
        0 => None,
        count if count % 2 == 1 => Some(sorted[middle]),
        _ => Some((sorted[middle - 1] + sorted[middle]) / 2.0),
    }
}

/// Measures how far readings disagree, relative to their median.
///
/// Args:
///     values: The readings, in any order.
///
/// Returns:
///     The largest reading minus the smallest, as a percentage of the median. `None` with
///     fewer than two readings or a median that isn't above zero, where a percentage means
///     nothing.
pub fn range_percent(values: &[f64]) -> Option<f64> {
    if values.len() < 2 {
        return None;
    }
    let middle = median(values).filter(|m| *m > 0.0)?;
    let largest = values.iter().copied().fold(f64::MIN, f64::max);
    let smallest = values.iter().copied().fold(f64::MAX, f64::min);
    Some((largest - smallest) / middle * 100.0)
}

/// Takes the median of some optional readings, ignoring the missing ones.
///
/// Args:
///     values: One reading per run, `None` where a run had none.
///
/// Returns:
///     The median of the readings present, or `None` when no run had one.
fn median_present(values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    median(&values.flatten().collect::<Vec<_>>())
}

/// Combines one group's measurements from several runs.
///
/// Args:
///     groups: The same group from each run, at least one.
///
/// Returns:
///     The group with the median of every rate and percentile, the errors of every run added
///     up, complete only if every run was, and a spread when there was more than one run.
fn combine_group(groups: &[&GroupResult]) -> GroupResult {
    let first = groups[0];
    let publishes: Vec<f64> = groups.iter().map(|g| g.publishes_per_sec).collect();
    let deliveries: Vec<f64> = groups.iter().map(|g| g.deliveries_per_sec).collect();
    let latencies: Vec<Latency> = groups.iter().filter_map(|g| g.latency).collect();
    let p50: Vec<f64> = latencies.iter().map(|l| l.p50_ms).collect();
    let p99: Vec<f64> = latencies.iter().map(|l| l.p99_ms).collect();
    let max: Vec<f64> = latencies.iter().map(|l| l.max_ms).collect();
    let latency = match (median(&p50), median(&p99), median(&max)) {
        (Some(p50_ms), Some(p99_ms), Some(max_ms)) => Some(Latency {
            p50_ms,
            p99_ms,
            max_ms,
        }),
        _ => None,
    };
    GroupResult {
        label: first.label,
        load: first.load.clone(),
        mode: first.mode.clone(),
        publishes_per_sec: median(&publishes).unwrap_or(0.0),
        deliveries_per_sec: median(&deliveries).unwrap_or(0.0),
        latency,
        errors: groups.iter().map(|g| g.errors).sum(),
        complete: groups.iter().all(|g| g.complete),
        spread: (groups.len() > 1).then(|| Spread {
            deliveries_percent: range_percent(&deliveries),
            p99_percent: range_percent(&p99),
        }),
    }
}

/// Combines several runs of one scenario into one result.
///
/// A run that stopped early at the memory limit has no groups. The medians come from the runs
/// that finished; only when none did do the stopped runs' readings count. Every run's notes
/// are kept, numbered when there is more than one run.
///
/// Args:
///     runs: The scenario's results, in the order they ran.
///
/// Returns:
///     A single run unchanged, the combined result of several, or `None` when there are none.
pub fn combine(runs: Vec<ScenarioResult>) -> Option<ScenarioResult> {
    let first = runs.first()?;
    let count = runs.len();
    if count == 1 {
        return runs.into_iter().next();
    }
    let finished: Vec<&ScenarioResult> = runs.iter().filter(|r| !r.groups.is_empty()).collect();
    let measured: Vec<&ScenarioResult> = if finished.is_empty() {
        runs.iter().collect()
    } else {
        finished
    };
    let groups = (0..measured[0].groups.len())
        .map(|index| {
            let same: Vec<&GroupResult> = measured
                .iter()
                .filter_map(|run| run.groups.get(index))
                .collect();
            combine_group(&same)
        })
        .collect();
    let notes = runs
        .iter()
        .enumerate()
        .flat_map(|(index, run)| {
            run.notes
                .iter()
                .map(move |note| format!("run {} of {count}: {note}", index + 1))
        })
        .collect();
    Some(ScenarioResult {
        name: first.name,
        groups,
        server_cores: median_present(measured.iter().map(|r| r.server_cores)),
        loadgen_cores: median_present(measured.iter().map(|r| r.loadgen_cores)),
        server_rss_mib: median_present(measured.iter().map(|r| r.server_rss_mib)),
        notes,
    })
}
