//! AST → streaming-pipeline dispatcher.
//!
//! This is the only PromQL evaluator in the engine — every shape it
//! doesn't recognise becomes `QueryError::Unsupported`.
//!
//! Recognised AST shapes:
//!
//! * `metric{matchers}` — gauge VectorSelector at step grid.
//! * `rate(metric[range])` — the rate over `[t - range, t]`;
//!   `irate(metric[range])` — the rate over one step, or between consecutive
//!   samples in raw mode.
//! * `avg_over_time(metric[range])` / `idelta(metric[range])` — gauge
//!   producers; `deriv(metric[range])` — the slope of a gauge's or a
//!   counter's values; `delta`, `changes`, `resets` and
//!   `predict_linear(metric[range], s)` — of a gauge's or a counter's values
//!   ([`RangeFn`]); `absent_over_time(metric[range])` — 1 where no series
//!   has a sample in the window.
//! * `histogram_quantile(q, metric)` and `histogram_quantile(q, sum [by |
//!   without (..)] (metric))` — single-quantile histogram extraction, per
//!   group of summed series. Output is `Built::Materialized` since the
//!   streaming histogram pipeline emits ready-made `MatrixSample`s.
//! * `sum/avg/min/max/count/group/stddev/stdvar [by | without (..)] (...)`,
//!   `quantile(φ, ...)` and `count_values("label", ...)` — aggregators over
//!   any series-typed inner.
//! * `topk/bottomk(k, ...) [by | without (..)]` — the `k` series per group
//!   with the largest or smallest value at each step; `k` a number, or
//!   arithmetic on numbers.
//! * `-expr` — every value negated, a band flipped.
//! * `lhs OP rhs` where OP ∈ {`+`, `-`, `*`, `/`, `^`, `%`, `atan2`} — binary ops
//!   between two series sets or between a series set and a number
//!   literal. Honors `on(..)` and `ignoring(..)` matching modifiers.
//!   With no modifier, an unmatched left set is broadcast against a
//!   single unmatched right series (eager-engine parity). `group_left`
//!   and `group_right` match many series of one side to one of the other.
//! * `label_replace(v, dst, replacement, src, regex)` — sets or removes a
//!   label on each series of `v`.
//! * `label_join(v, dst, separator, src...)` — sets `dst` to the `src`
//!   values joined by `separator`.
//! * `abs`, `ceil`, `floor`, `round(v [, to_nearest])`, `clamp`, `clamp_min`,
//!   `clamp_max`, `sqrt`, `exp`, `ln`, `log2`, `log10`, `sgn`, `sin`, `cos`,
//!   `tan`, `asin`, `acos`, `atan`, `sinh`, `cosh`, `tanh`, `asinh`, `acosh`,
//!   `atanh`, `deg`, `rad` — the function of each point of an instant vector,
//!   without `__name__`; `timestamp(v)` — the time in seconds of the sample
//!   behind each point over a selector, else of the point.
//! * `day_of_week`, `day_of_month`, `days_in_month`, `day_of_year`, `hour`,
//!   `minute`, `month`, `year` — the UTC calendar field of each point of an
//!   instant vector of Unix seconds, without `__name__`; with no argument,
//!   of the evaluation time.
//! * `time()` and `pi()` — a scalar at each evaluation time.
//! * `sort(v)` and `sort_desc(v)` — order the series of an instant query by
//!   value; a range query is returned unchanged.
//! * `NumberLiteral` — produces a `Built::Scalar`; usable on either
//!   side of a binary op.
//! * Parenthesised expressions are unwrapped.
//! * `offset` and `@` on a selector, in a range function's argument or bare:
//!   the leaf is read in a context moved to the times it reads and its
//!   points stamped at the query's times ([`build_shifted`]).

use super::histogram::HistogramOps;
use super::per_source::{self, MemberSeries, SourceGroups, Tap, Window};
use promql_parser::parser::{self, Expr};

use crate::promql::streaming::{
    aggregate, braces, collect_to_matrix, count_values, distinct_label_sets, interval_binop,
    matrix_grouped_op, matrix_matrix_op, matrix_scalar_op, matrix_set_op, select_k, AggOp,
    AtPoints, BinOp, CounterGridRate, CounterPairwiseRate, GaugeDeriv, GaugeIdelta, GaugeOverTime,
    GaugeRangeFn, GaugeStepGrid, GroupBy, Join, LabeledSeries, MatchSpec, OneSide, OverTime, Pick,
    Point, RangeFn, Reducer, SeriesSet, SetOp, ValuesIrate,
};
use crate::promql::Selection;
use crate::promql::{nothing_read, MatrixSample, MetricKind, QueryError, QueryResult};
use crate::{DataSource, QueryOptions, RateMode};

/// Evaluate `expr` via the streaming pipeline. Returns
/// `QueryError::Unsupported` for any AST shape the dispatcher doesn't
/// recognise; this is now the only PromQL evaluator in the engine.
#[allow(clippy::too_many_arguments)]
pub fn try_streaming(
    source: &dyn DataSource,
    groups: Option<&SourceGroups>,
    recordings: Option<&SourceGroups>,
    expr: &Expr,
    start: f64,
    end: f64,
    step: f64,
    opts: &QueryOptions,
) -> Result<QueryResult, QueryError> {
    let ctx = make_ctx(source, (groups, recordings), expr, start, end, step, opts);
    let result = match build(&ctx, expr)? {
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        } => {
            let collected = collect_to_matrix(clip_raw(&ctx, series), metric_name);
            if collected.is_empty() {
                if let Some(name) = metric_name_for_error {
                    held_somewhere(source, &name)?;
                }
            }
            QueryResult::Matrix {
                result: collected,
                notices: Vec::new(),
            }
        }
        Built::Materialized { result, name } => {
            if result.is_empty() {
                held_somewhere(source, &name)?;
            }
            QueryResult::Matrix {
                result,
                notices: Vec::new(),
            }
        }
        Built::Scalar(v) => QueryResult::Scalar {
            result: (start, v),
            notices: Vec::new(),
        },
        // An instant query gives a scalar, as Prometheus does; a range one
        // gives the scalar's values as one series without labels.
        Built::ScalarAt(points) if opts.instant => QueryResult::Scalar {
            result: points
                .last()
                .map_or((start, f64::NAN), |p| (crate::time::secs(p.t), p.v)),
            notices: Vec::new(),
        },
        Built::ScalarAt(points) => QueryResult::Matrix {
            result: collect_to_matrix(clip_raw(&ctx, scalar_series(points)), None),
            notices: Vec::new(),
        },
    };
    Ok(result)
}

/// A [`Built::ScalarAt`]'s points as one series without labels.
fn scalar_series<'a>(points: Vec<Point>) -> SeriesSet<'a> {
    vec![LabeledSeries::new(
        crate::labels::Labels::default(),
        points.into_iter(),
    )]
}

/// The evaluation context for `[start, end]` at `step`.
fn make_ctx<'a>(
    source: &'a dyn DataSource,
    (groups, recordings): (Option<&'a SourceGroups>, Option<&'a SourceGroups>),
    expr: &Expr,
    start: f64,
    end: f64,
    step: f64,
    opts: &QueryOptions,
) -> Ctx<'a> {
    let rate_mode = opts.rate_mode;
    let step_ns = crate::time::nanos(step);
    let raw_start_ns = crate::promql::range_start_ns(start);
    // Grid mode fixes the evaluation-grid phase to the step boundary so two
    // recordings on the same step share a grid (A/B alignment) and gauge/rate
    // labels land on round step multiples. Raw keeps the caller's start, and
    // so does a range of one point (an instant query), which is evaluated at
    // the time asked for. Snap once here so every downstream producer
    // inherits the fixed phase.
    let start_ns = match rate_mode {
        RateMode::Grid if step_ns > 0 && end > start => (raw_start_ns / step_ns) * step_ns,
        _ => raw_start_ns,
    };
    Ctx {
        source,
        next_source: None,
        groups,
        recordings: groups.or(recordings),
        start_ns,
        end_ns: crate::promql::range_end_ns(end),
        step_ns,
        rate_mode,
        eval_timestamps: opts.eval_timestamps.clone(),
        per_series_rates: opts.per_series_rates,
        recording_keys: source.recording_label_keys(),
        raw_hold_ns: match rate_mode {
            RateMode::Raw => raw_hold(source, expr, step_ns),
            RateMode::Grid => 0,
        },
        raw_depth: join_depth(expr),
        instant: opts.instant,
        counter_values: CounterValues::Refused,
        // An instant query over a histogram function is read from a lookback
        // before the time asked for, which is `end`.
        query_bounds_ns: match opts.instant {
            true => (crate::time::nanos(end), crate::time::nanos(end)),
            false => (raw_start_ns, crate::time::nanos(end)),
        },
        hold_intervals: None,
    }
}

/// The longest a raw join holds a point ([`Join::Latest`]): two steps, or
/// two of the longest interval of a metric the query reads, whichever is
/// longer.
fn raw_hold(source: &dyn DataSource, expr: &Expr, step_ns: u64) -> u64 {
    let interval = metric_names(expr)
        .iter()
        .map(|n| {
            source
                .counter_interval(n)
                .max(source.gauge_interval(n))
                .max(source.histogram_interval(n))
        })
        .fold(source.interval(), f64::max);
    step_ns.saturating_mul(2).max((interval * 2e9) as u64)
}

/// The names of the metrics `expr`'s selectors read.
fn metric_names(expr: &Expr) -> Vec<String> {
    fn walk(expr: &Expr, names: &mut Vec<String>) {
        match expr {
            Expr::Aggregate(a) => walk(&a.expr, names),
            Expr::Unary(u) => walk(&u.expr, names),
            Expr::Binary(b) => {
                walk(&b.lhs, names);
                walk(&b.rhs, names);
            }
            Expr::Paren(p) => walk(&p.expr, names),
            Expr::Call(call) => {
                for arg in &call.args.args {
                    walk(arg, names);
                }
            }
            Expr::VectorSelector(sel) => names.extend(sel.name.clone()),
            Expr::MatrixSelector(sel) => names.extend(sel.vs.name.clone()),
            Expr::Subquery(s) => walk(&s.expr, names),
            Expr::NumberLiteral(_) | Expr::StringLiteral(_) | Expr::Extension(_) => {}
        }
    }
    let mut names = Vec::new();
    walk(expr, &mut names);
    names
}

/// The name of a histogram function other than `histogram_quantile`
/// called in `expr`, which a subquery does not evaluate.
fn histogram_call_besides_quantile(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Call(call) => {
            if call.func.name.starts_with("histogram_") && call.func.name != "histogram_quantile" {
                return Some(call.func.name);
            }
            call.args
                .args
                .iter()
                .find_map(|a| histogram_call_besides_quantile(a))
        }
        Expr::Aggregate(a) => histogram_call_besides_quantile(&a.expr),
        Expr::Unary(u) => histogram_call_besides_quantile(&u.expr),
        Expr::Binary(b) => histogram_call_besides_quantile(&b.lhs)
            .or_else(|| histogram_call_besides_quantile(&b.rhs)),
        Expr::Paren(p) => histogram_call_besides_quantile(&p.expr),
        Expr::Subquery(s) => histogram_call_besides_quantile(&s.expr),
        _ => None,
    }
}

/// How many joins (aggregations and operators between two series sets) are
/// nested in `expr`, at the deepest.
fn join_depth(expr: &Expr) -> u64 {
    match expr {
        Expr::Aggregate(a) => 1 + join_depth(&a.expr),
        Expr::Binary(b) => {
            let (l, r) = (join_depth(&b.lhs), join_depth(&b.rhs));
            fn scalar(e: &Expr) -> bool {
                match e {
                    Expr::NumberLiteral(_) => true,
                    Expr::Paren(p) => scalar(&p.expr),
                    _ => false,
                }
            }
            if scalar(&b.lhs) || scalar(&b.rhs) {
                l.max(r)
            } else {
                1 + l.max(r)
            }
        }
        Expr::Unary(u) => join_depth(&u.expr),
        Expr::Paren(p) => join_depth(&p.expr),
        // `scalar` and `absent` join their argument's series as an
        // aggregation does.
        Expr::Call(call) => {
            u64::from(matches!(call.func.name, "scalar" | "absent"))
                + call
                    .args
                    .args
                    .iter()
                    .map(|a| join_depth(a))
                    .max()
                    .unwrap_or(0)
        }
        Expr::Subquery(s) => join_depth(&s.expr),
        _ => 0,
    }
}

/// How far before the range a raw read starts, for points over `window_ns`:
/// twice the hold bound for each nested join, and the window. A series'
/// value at `t` in a join is its latest point, within the bound before `t`,
/// held for the gap from the point before it, which matters only within the
/// bound again: so a join's points from `t - 2L` need its operands' points
/// from `t - 4L`, and each join below adds `2L` more.
fn raw_read_back(ctx: &Ctx<'_>, window_ns: u64) -> u64 {
    ctx.raw_hold_ns
        .saturating_mul(2 * ctx.raw_depth)
        .saturating_add(window_ns)
}

/// How far before a `rate(name[range])` window's left edge a sample is
/// interpolated from, for a series that does not carry its table's
/// interval: two of `counter_interval`, which no series of the source
/// exceeds (`DataSource::counter_interval`). A window with no sample that
/// close before its left edge starts at the first sample after it
/// (`range_start`).
fn rate_reach(ctx: &Ctx<'_>, name: &str) -> u64 {
    crate::batch_rate::interval_reach(ctx.source.counter_interval(name))
}

/// The first sample after `after_ns` of each series of counter `name` in
/// `want`, read from `source` within `span` (inclusive), by labels: what a
/// grid `rate`/`irate` point between a series' last row at or before a
/// range's end and that end interpolates to, so that the point has the
/// value it has in a longer range.
///
/// The read is in windows ending 16, 32, 64, ... of the counter's interval
/// after `after_ns`, or after the start of `span` when that is later, each
/// starting after the last, until every series in `want` has a sample or a
/// window reaches the span's end or the source's last row; a series with no row
/// before then has none. A series in `want` with no row in that part of the
/// span makes the read go to that bound. A window pulls one sample from the
/// stream of each series still without one. `SegmentedSource` opens a series'
/// segments in a window in order until one yields a row, skipping those whose
/// footer statistics say its column is null throughout; a source using the
/// default `counter_streams` reads every row of the matched series in the
/// window.
fn next_samples(
    source: &dyn DataSource,
    name: &str,
    filter: &crate::labels::Labels,
    (lo, hi): (u64, u64),
    after_ns: u64,
    want: &std::collections::HashSet<&crate::labels::Labels>,
) -> std::collections::HashMap<crate::labels::Labels, crate::types::CounterSample> {
    let mut found = std::collections::HashMap::new();
    let Some((after, until)) = next_bounds(source, (lo, hi), after_ns) else {
        return found;
    };
    let mut from = after + 1;
    let mut width = ((source.counter_interval(name) * 1e9) as u64)
        .max(1)
        .saturating_mul(16);
    while from <= until && found.len() < want.len() {
        let to = after.saturating_add(width).min(until);
        if let Some(streams) = source.counter_streams(name, filter, from, to) {
            for mut stream in streams {
                if !want.contains(&stream.labels) || found.contains_key(&stream.labels) {
                    continue;
                }
                if let Some(first) = stream.samples.next() {
                    found.insert(stream.labels, first);
                }
            }
        }
        if to >= until {
            break;
        }
        from = to + 1;
        width = width.saturating_mul(2);
    }
    found
}

/// The bounds [`next_samples`] reads between: rows after the first and at
/// or before the second. `None` when no row can be there, which is the case
/// for a range that ends at or after the source's last row.
fn next_bounds(source: &dyn DataSource, (lo, hi): (u64, u64), after_ns: u64) -> Option<(u64, u64)> {
    let after = after_ns.max(lo.saturating_sub(1));
    let until = source.time_range().map_or(0, |(_, last)| last.min(hi));
    (after < until).then_some((after, until))
}

/// [`next_samples`] for a scan's series, in its order, as `grid_rates`
/// takes them.
fn next_for_scan(
    scan: &crate::scan::CounterScan<'_>,
    source: &dyn DataSource,
    name: &str,
    filter: &crate::labels::Labels,
    span: (u64, u64),
    after_ns: u64,
) -> Vec<Option<crate::batch_rate::Sample>> {
    // Without this, a range that ends at the source's last row still hashes
    // every series' labels twice to find nothing.
    if next_bounds(source, span, after_ns).is_none() {
        return vec![None; scan.series.len()];
    }
    let want = scan.series.iter().map(|s| &s.labels).collect();
    let mut next = next_samples(source, name, filter, span, after_ns, &want);
    scan.series
        .iter()
        .map(|s| {
            next.remove(&s.labels).map(|x| crate::batch_rate::Sample {
                ts: x.ts,
                value: x.value,
                window: x.window,
            })
        })
        .collect()
}

/// How far before a `rate(name[range])` point's time its read starts: the
/// `[range]`, the reach before it ([`rate_reach`]), and one reach more for
/// a point held past a series' last sample, whose window ends at that
/// sample, up to the series' typical spacing before the point.
fn rate_lookback(ctx: &Ctx<'_>, name: &str, range_ns: u64) -> u64 {
    range_ns.saturating_add(rate_reach(ctx, name).saturating_mul(2))
}

/// How far before the range's start a grid `irate(name[range])` reads:
/// [`rate_lookback`] over the span its first point is over (the step, a
/// reach to the row at or before the span's start, and a reach for a point
/// held past a series' last sample), or the `[range]` when that is further.
/// With explicit evaluation timestamps a point is over the gap from the
/// timestamp before it, so the span is from the last timestamp before the
/// range's start, when there is one, a timestamp falls in the range, and it
/// is further back than a step.
fn irate_lookback(ctx: &Ctx<'_>, name: &str, range_ns: u64) -> u64 {
    let before = ctx.eval_timestamps.as_deref().and_then(|ts| {
        let first = ts.partition_point(|t| *t < ctx.start_ns);
        ts.get(first).filter(|t| **t <= ctx.end_ns)?;
        first.checked_sub(1).map(|i| ctx.start_ns - ts[i])
    });
    let span = before.unwrap_or(0).max(ctx.step_ns);
    range_ns.max(rate_lookback(ctx, name, span))
}

/// In raw mode, `series` without the points before the range's start and
/// without timing points.
///
/// Raw producers emit a point at every sample they read, from before the
/// range, so that a join holds each point for the gap before it
/// (`Join::Latest`).
fn clip_raw<'a>(ctx: &Ctx<'_>, series: SeriesSet<'a>) -> SeriesSet<'a> {
    if !matches!(ctx.rate_mode, RateMode::Raw) {
        return series;
    }
    let start = ctx.start_ns;
    series
        .into_iter()
        .map(|ls| {
            LabeledSeries::new(
                ls.labels,
                ls.iter.filter(move |p| p.t >= start && !p.timing),
            )
        })
        .collect()
}

/// [`try_streaming`] in display form: each series is reduced per `display`
/// as it is collected (see `collect_to_display`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_streaming_display(
    source: &dyn DataSource,
    groups: Option<&SourceGroups>,
    recordings: Option<&SourceGroups>,
    expr: &Expr,
    start: f64,
    end: f64,
    step: f64,
    opts: &QueryOptions,
    display: &crate::DisplayOptions,
) -> Result<crate::DisplayResult, QueryError> {
    let ctx = make_ctx(source, (groups, recordings), expr, start, end, step, opts);
    if let Some(result) = batch_display(&ctx, expr, start, end, step, display)? {
        return Ok(result);
    }
    let result = match build(&ctx, expr)? {
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        } => {
            let collected = super::collect_to_display(
                clip_raw(&ctx, series),
                metric_name,
                start,
                end,
                step,
                display,
            );
            if collected.is_empty() {
                if let Some(name) = metric_name_for_error {
                    held_somewhere(source, &name)?;
                }
            }
            crate::DisplayResult::Series {
                result: collected,
                budget: display.budget as u32,
                notices: Vec::new(),
            }
        }
        Built::Materialized { result, name } => {
            if result.is_empty() {
                held_somewhere(source, &name)?;
            }
            crate::display::display_from_result(
                QueryResult::Matrix {
                    result,
                    notices: Vec::new(),
                },
                start,
                end,
                step,
                display,
            )
        }
        Built::Scalar(v) => crate::DisplayResult::Scalar {
            result: (start, v),
            notices: Vec::new(),
        },
        Built::ScalarAt(points) => crate::DisplayResult::Series {
            result: super::collect_to_display(
                clip_raw(&ctx, scalar_series(points)),
                None,
                start,
                end,
                step,
                display,
            ),
            budget: display.budget as u32,
            notices: Vec::new(),
        },
    };
    Ok(result)
}

#[derive(Clone)]
struct Ctx<'a> {
    source: &'a dyn DataSource,
    /// Where each series' first sample after the end is read
    /// ([`next_samples`]), and within what span; `None` for `source`, over
    /// all its rows.
    next_source: Option<(&'a dyn DataSource, (u64, u64))>,
    /// The process groups of more than one member among the sources, which
    /// each leaf reads per member and combines ([`per_source`]); `None` when
    /// there are none, and in the context a member is read in.
    groups: Option<&'a SourceGroups>,
    /// The sources as parts, for [`epoch_starts`]: `groups`, or, where the
    /// sources form no process group, each recording (an archive's) or label
    /// set (the files a `ParquetBuilder` is given with it) a part of its own.
    /// `None` for one source (one recording, the files of a `ParquetBuilder`
    /// given one label set, a `SegmentedParquetReader`, a `MemoryStore`, a
    /// `UnionMetricsSource`), and in the context a member is read in.
    recordings: Option<&'a SourceGroups>,
    start_ns: u64,
    end_ns: u64,
    step_ns: u64,
    rate_mode: RateMode,
    /// Explicit evaluation timestamps; see [`QueryOptions::eval_timestamps`].
    eval_timestamps: Option<std::sync::Arc<[u64]>>,
    /// See [`QueryOptions::per_series_rates`].
    per_series_rates: bool,
    /// See [`DataSource::recording_label_keys`].
    recording_keys: Vec<String>,
    /// In raw mode, the longest a join holds a point ([`raw_hold`]).
    raw_hold_ns: u64,
    /// How many joins the query nests ([`join_depth`]).
    raw_depth: u64,
    /// An instant query ([`QueryOptions::instant`]): one result per series,
    /// which `sort` and `sort_desc` order.
    instant: bool,
    /// The query's own start and end in nanoseconds, which `@ start()` and
    /// `@ end()` name ([`Shift::at_ns`]): the start as asked, not snapped to
    /// the step, and the end without [`crate::promql::RANGE_SLACK_NS`]; in
    /// an instant query, both the time asked for. A subquery's or an
    /// offset's context keeps them.
    query_bounds_ns: (u64, u64),
    /// Whether a bare selector of a counter reads its values
    /// ([`build_counter_values`]): inside a subquery, for a function of the
    /// subquery to take as samples. Elsewhere it is refused.
    counter_values: CounterValues,
    /// The counter intervals, by name, that set how long a bare counter's
    /// row is held ([`build_counter_values`]): the main evaluation's
    /// source's, which reads a bare counter as one whatever the process
    /// groups, when [`epoch_starts`] reads one part of it alone; read once
    /// there, as the whole source's interval can cost a plan of its own.
    /// `None`: `source`'s.
    hold_intervals: Option<std::sync::Arc<[(String, f64)]>>,
}

/// How a bare selector of a counter is read ([`Ctx::counter_values`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum CounterValues {
    /// Refused: a counter is read through `rate` and its kin.
    Refused,
    /// Its values, held past each sample as a gauge's are: inside the
    /// subquery of a `*_over_time`.
    Held,
    /// Its values at the points between its first and last samples with no
    /// gap wider than the hold around them: inside the subquery of `rate`,
    /// `increase`, `irate` or `deriv`, which take the points as samples, so
    /// a held value would read as a real sample with no increase.
    Unheld,
}

impl<'a> Ctx<'a> {
    /// This context over `source` alone, which forms no group.
    fn over<'s>(&self, source: &'s dyn DataSource) -> Ctx<'s>
    where
        'a: 's,
    {
        Ctx {
            source,
            next_source: None,
            groups: None,
            recordings: None,
            start_ns: self.start_ns,
            end_ns: self.end_ns,
            step_ns: self.step_ns,
            rate_mode: self.rate_mode,
            eval_timestamps: self.eval_timestamps.clone(),
            per_series_rates: self.per_series_rates,
            recording_keys: source.recording_label_keys(),
            raw_hold_ns: self.raw_hold_ns,
            raw_depth: self.raw_depth,
            instant: self.instant,
            counter_values: self.counter_values,
            query_bounds_ns: self.query_bounds_ns,
            hold_intervals: self.hold_intervals.clone(),
        }
    }

    /// Where each series' first sample after the end is read.
    fn next_from(&self) -> (&'a dyn DataSource, (u64, u64)) {
        self.next_source.unwrap_or((self.source, (0, u64::MAX)))
    }

    /// Apply the caller's explicit evaluation timestamps to a gauge producer,
    /// leaving its default placement alone when there are none.
    ///
    /// Every gauge producer goes through here, because a binary op joins its
    /// sides on timestamp: if one producer moved to the explicit points and
    /// another stayed on the grid, the two would stop intersecting and the
    /// query would return empty rather than wrong.
    fn place<P: AtPoints>(&self, producer: P) -> P {
        match &self.eval_timestamps {
            Some(points) => producer.at_points(points.clone()),
            None => producer,
        }
    }
}

/// `rate`/`irate`/`increase` of a matrix selector on the grid, computed by the source in
/// one pass when it can (see [`crate::batch_rate`]). `None` for any other
/// expression, for raw mode or explicit evaluation timestamps, and for a
/// source that does not compute it: the caller then builds the per-series
/// path.
fn batch_rates<'a>(
    ctx: &Ctx<'a>,
    call: &parser::Call,
    group: Option<(AggOp, GroupBy<'_>)>,
) -> Option<(SeriesSet<'a>, String)> {
    let (name, filter, request) = grid_request(ctx, call, group, None)?;
    let crate::batch_rate::GridRates::Points(results) =
        scan_rates(ctx, call, name, &filter, request)?
    else {
        return None;
    };
    #[cfg(any(test, feature = "fixtures"))]
    BATCH_RATES.with(|n| n.set(n.get() + 1));
    let series = results
        .into_iter()
        .map(|(labels, points)| LabeledSeries::new(labels, points.into_iter()))
        .collect();
    Some((series, name.to_string()))
}

/// `request` computed over the source's scan of `name`; over process groups,
/// over every recording's scan at once, each group's members combined per
/// point (`batch_rate::UnionPlan`). `None` where a scan is not available:
/// the caller then evaluates the query per series, or per member.
fn scan_rates(
    ctx: &Ctx<'_>,
    call: &parser::Call,
    name: &str,
    filter: &crate::labels::Labels,
    request: crate::batch_rate::GridRateRequest<'_>,
) -> Option<crate::batch_rate::GridRates> {
    let Some(groups) = ctx.groups else {
        let scan = ctx
            .source
            .counter_scan(name, filter, request.data_start, request.end_ns)?;
        let (from, span) = ctx.next_from();
        let next = next_for_scan(&scan, from, name, filter, span, request.end_ns);
        return crate::batch_rate::grid_rates(scan, &request, next);
    };
    // An increase over a group of several members sums its members' parts
    // of the window (`group_increase`), which the union of the scan does
    // not.
    if call.func.name == "increase"
        && groups
            .parts
            .iter()
            .any(|p| matches!(p, per_source::Part::Group(m) if m.len() > 1))
    {
        return None;
    }
    let range = matches!(call.func.name, "rate" | "increase");
    let range_ns = match call.args.args.first().map(|a| &**a) {
        Some(Expr::MatrixSelector(sel)) => sel.range.as_nanos() as u64,
        _ => return None,
    };
    // What a part's read starts at: as `grid_request` computes it over that
    // part alone.
    let data_start = |source: &dyn DataSource| -> u64 {
        let reach = crate::batch_rate::interval_reach(source.counter_interval(name));
        let lookback = if range {
            range_ns.saturating_add(reach.saturating_mul(2))
        } else {
            range_ns.max(ctx.step_ns.saturating_add(reach.saturating_mul(2)))
        };
        ctx.start_ns.saturating_sub(lookback)
    };
    let holds = |source: &dyn DataSource| source.counter_names().iter().any(|n| n == name);
    let mut scans = Vec::new();
    // Per scanned series, its first sample after the end (`next_samples`).
    let mut next = Vec::new();
    let mut unit = Vec::new();
    let mut units: Vec<crate::batch_rate::UnionUnit> = Vec::new();
    let mut series = Vec::new();
    for part in &groups.parts {
        match part {
            per_source::Part::Single(source) => {
                if !holds(source.as_ref()) {
                    continue;
                }
                let from = data_start(source.as_ref());
                let mut scan = source.counter_scan(name, filter, from, request.end_ns)?;
                next.extend(next_for_scan(
                    &scan,
                    source.as_ref(),
                    name,
                    filter,
                    (0, u64::MAX),
                    request.end_ns,
                ));
                let interval = source.counter_interval(name);
                for s in &mut scan.series {
                    s.interval.get_or_insert(interval);
                    unit.push(units.len());
                    units.push(crate::batch_rate::UnionUnit {
                        labels: s.labels.clone(),
                        combine: false,
                    });
                    series.push(crate::batch_rate::UnionMember {
                        data_start: from,
                        rows: (0, u64::MAX),
                        interval_ns: (interval * 1e9) as u64,
                        rank: 0,
                        before: Vec::new(),
                        after: Vec::new(),
                        source: None,
                    });
                }
                scans.push(scan);
            }
            per_source::Part::Group(members) => {
                let mut ranked: Vec<(u64, &per_source::Member)> = members
                    .iter()
                    .filter(|m| holds(m.source.as_ref()))
                    .map(|m| ((m.source.counter_interval(name) * 1e9) as u64, m))
                    .collect();
                ranked.sort_by(|(ia, a), (ib, b)| {
                    ia.cmp(ib).then_with(|| a.cmp_ties(b)).then(a.lo.cmp(&b.lo))
                });
                // Each group series' unit, by labels.
                let mut unit_of: std::collections::HashMap<crate::labels::Labels, usize> =
                    std::collections::HashMap::new();
                for (rank, (interval_ns, m)) in ranked.into_iter().enumerate() {
                    let from = data_start(m.source.as_ref());
                    // A member clipped to `[m.lo, m.hi]` (one producer
                    // epoch, a scope's span, or both) scans only the segments
                    // its rows can be in; the batch path drops the scan's
                    // rows outside the span (`UnionMember::rows`). When all
                    // its rows lie outside the read, `.max(scan_from)` keeps
                    // the range from inverting: the member scans one instant
                    // and contributes no rows.
                    let scan_from = from.max(m.lo);
                    let scan_to = request.end_ns.min(m.hi).max(scan_from);
                    let mut scan = m.raw.counter_scan(name, filter, scan_from, scan_to)?;
                    // The member's first row after the end, within its span.
                    next.extend(next_for_scan(
                        &scan,
                        m.raw.as_ref(),
                        name,
                        filter,
                        (m.lo, m.hi),
                        request.end_ns,
                    ));
                    let interval = m.source.counter_interval(name);
                    let labels: Vec<crate::labels::Labels> =
                        scan.series.iter().map(|s| s.labels.clone()).collect();
                    let tap = Tap::new(m.raw.clone(), m.lo, m.hi);
                    let (mut before, mut after) =
                        tap.context_rows(true, name, filter, (from, request.end_ns), &labels);
                    for s in &mut scan.series {
                        s.interval.get_or_insert(interval);
                        let u = *unit_of.entry(s.labels.clone()).or_insert_with(|| {
                            units.push(crate::batch_rate::UnionUnit {
                                labels: s.labels.clone(),
                                combine: true,
                            });
                            units.len() - 1
                        });
                        unit.push(u);
                        series.push(crate::batch_rate::UnionMember {
                            data_start: from,
                            rows: (m.lo, m.hi),
                            interval_ns,
                            rank,
                            before: before.remove(&s.labels).unwrap_or_default(),
                            after: after.remove(&s.labels).unwrap_or_default(),
                            source: Some((
                                m.source_name(),
                                if m.first_ns == u64::MAX {
                                    0
                                } else {
                                    m.first_ns
                                },
                            )),
                        });
                    }
                    scans.push(scan);
                }
            }
        }
    }
    if scans.is_empty() {
        return None;
    }
    let plan = crate::batch_rate::UnionPlan {
        unit,
        units,
        series,
        window: if range {
            crate::batch_rate::UnionWindow::Range(range_ns)
        } else {
            crate::batch_rate::UnionWindow::Step(ctx.step_ns)
        },
        conflicts: Some((std::sync::Arc::clone(&groups.conflicts), name.to_string())),
    };
    let request = crate::batch_rate::GridRateRequest {
        union: Some(&plan),
        ..request
    };
    crate::batch_rate::grid_rates(metriken_storage::scan::interleave(scans), &request, next)
}

/// The metric, filter and request for a batch `rate`/`irate`/`increase` of `call`, or
/// `None` where the batch path does not apply; see [`batch_rates`].
fn grid_request<'c, 'g>(
    ctx: &Ctx<'_>,
    call: &'c parser::Call,
    group: Option<(AggOp, GroupBy<'g>)>,
    display: Option<&'g crate::batch_rate::GridDisplay>,
) -> Option<(
    &'c str,
    crate::labels::Labels,
    crate::batch_rate::GridRateRequest<'g>,
)> {
    if ctx.per_series_rates
        || ctx.eval_timestamps.is_some()
        || !matches!(ctx.rate_mode, RateMode::Grid)
        || ctx.step_ns == 0
    {
        return None;
    }
    if !matches!(call.func.name, "rate" | "irate" | "increase") || call.args.args.len() != 1 {
        return None;
    }
    let Expr::MatrixSelector(sel) = &*call.args.args[0] else {
        return None;
    };
    if sel.vs.offset.is_some() || sel.vs.at.is_some() {
        return None;
    }
    let name = sel.vs.name.as_deref()?;
    // A scan reads the series its filter matches; the per-series path
    // applies the branches of a selector with `or`.
    let selection = Selection::new(Some(name), &sel.vs.matchers);
    if selection.has_branches() {
        return None;
    }
    let filter = selection.filter;
    let range_ns = sel.range.as_nanos() as u64;
    // `rate` and `increase` are over their `[range]`; `irate` over one step.
    let range = matches!(call.func.name, "rate" | "increase");
    let (lookback, span_ns) = if range {
        (rate_lookback(ctx, name, range_ns), range_ns)
    } else {
        (irate_lookback(ctx, name, range_ns), ctx.step_ns)
    };
    let request = crate::batch_rate::GridRateRequest {
        data_start: ctx.start_ns.saturating_sub(lookback),
        start_ns: ctx.start_ns,
        end_ns: ctx.end_ns,
        step_ns: ctx.step_ns,
        span_ns,
        range,
        increase: call.func.name == "increase",
        reach_ns: rate_reach(ctx, name),
        group,
        display,
        union: None,
    };
    Some((name, filter, request))
}

#[cfg(test)]
thread_local! {
    /// Display queries [`batch_display`] answered on this thread.
    pub(crate) static BATCH_DISPLAYS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "fixtures"))]
thread_local! {
    /// Queries [`batch_rates`] answered on this thread.
    pub(crate) static BATCH_RATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A display query computed by the source as it reads, holding one bucket
/// per series, or one accumulator per group and grid point for an
/// aggregate: `expr` must be `rate`/`irate` of a selector, or `sum`, `avg`,
/// `min`, `max` or `count` of one, optionally under scalar ops against
/// number literals. `None` for any other expression or where the batch path
/// does not apply; the caller then builds it and reduces each series as it
/// is collected.
fn batch_display(
    ctx: &Ctx<'_>,
    expr: &Expr,
    start: f64,
    end: f64,
    step: f64,
    display: &crate::DisplayOptions,
) -> Result<Option<crate::DisplayResult>, QueryError> {
    let mut ops = Vec::new();
    let mut e = expr;
    let call = loop {
        match e {
            Expr::Paren(p) => e = &p.expr,
            Expr::Binary(bin) if bin.modifier.is_none() => {
                // A comparison keeps or drops points, which the batched
                // display reduction does not.
                let Some(op) =
                    BinOp::from_token(&bin.op, false).filter(|op| !matches!(op, BinOp::Cmp { .. }))
                else {
                    return Ok(None);
                };
                match (&*bin.lhs, &*bin.rhs) {
                    (Expr::NumberLiteral(_), Expr::NumberLiteral(_)) => return Ok(None),
                    (Expr::NumberLiteral(n), other) => {
                        ops.push((op, n.val, true));
                        e = other;
                    }
                    (other, Expr::NumberLiteral(n)) => {
                        ops.push((op, n.val, false));
                        e = other;
                    }
                    _ => return Ok(None),
                }
            }
            Expr::Call(call) => break (call, None),
            Expr::Aggregate(agg) => {
                let op = match agg.op.to_string().as_str() {
                    "sum" => AggOp::Sum,
                    "avg" => AggOp::Avg,
                    "min" => AggOp::Min,
                    "max" => AggOp::Max,
                    "count" => AggOp::Count,
                    _ => return Ok(None),
                };
                let group_by: GroupBy<'_> = match &agg.modifier {
                    None => GroupBy::Include(&[]),
                    Some(parser::LabelModifier::Include(ls)) => {
                        GroupBy::Include(ls.labels.as_slice())
                    }
                    Some(parser::LabelModifier::Exclude(ls)) => {
                        GroupBy::Exclude(ls.labels.as_slice())
                    }
                };
                let mut inner: &Expr = &agg.expr;
                while let Expr::Paren(p) = inner {
                    inner = &p.expr;
                }
                let Expr::Call(call) = inner else {
                    return Ok(None);
                };
                break (call, Some((op, group_by)));
            }
            _ => return Ok(None),
        }
    };
    let (call, group) = call;
    ops.reverse();
    let scaled = !ops.is_empty();
    // As the per-series path names the result: `rate` keeps the metric's
    // name, an aggregation or a scalar op drops it.
    let named = !scaled && group.is_none();
    let grid_display = crate::batch_rate::GridDisplay {
        width: crate::display::bucket_width(start, end, step, display.budget),
        band: display.band,
        ops,
    };
    let Some((name, filter, request)) = grid_request(ctx, call, group, Some(&grid_display)) else {
        return Ok(None);
    };
    let Some(crate::batch_rate::GridRates::Display(results)) =
        scan_rates(ctx, call, name, &filter, request)
    else {
        return Ok(None);
    };
    let series: Vec<crate::DisplaySeries> = results
        .into_iter()
        .filter(|(_, r)| !r.is_empty())
        .map(|(labels, r)| {
            let mut metric: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            if named {
                metric.insert("__name__".to_string(), name.to_string());
            }
            for (k, v) in labels.inner {
                metric.insert(k, v);
            }
            r.finish(metric, step, display)
        })
        .collect();
    if series.is_empty() && !scaled {
        held_somewhere(ctx.source, name)?;
    }
    #[cfg(test)]
    BATCH_DISPLAYS.with(|n| n.set(n.get() + 1));
    Ok(Some(crate::DisplayResult::Series {
        result: series,
        budget: display.budget as u32,
        notices: Vec::new(),
    }))
}

/// `MetricNotFound` for a name the source holds as no kind at all. A
/// source whose read of a name it does not hold returns an empty set rather
/// than `None` reaches here with an empty result.
fn held_somewhere(source: &dyn DataSource, name: &str) -> Result<(), QueryError> {
    let held = source.counter_names().iter().any(|n| n == name)
        || source.gauge_names().iter().any(|n| n == name)
        || source.histogram_names().iter().any(|n| n == name)
        || source.gauge_histogram_names().iter().any(|n| n == name);
    if held {
        Ok(())
    } else {
        Err(QueryError::MetricNotFound(name.to_string()))
    }
}

/// One step of recursion.
///
/// * `Series` — lazy iterator chain plus `__name__` plumbing.
/// * `Scalar` — the AST `NumberLiteral` representation; usable on
///   either side of a binary op.
/// * `Materialized` — pre-collected `MatrixSample`s for shapes whose
///   streaming output doesn't fit `SeriesSet` cleanly (currently
///   only `histogram_quantile`, whose pipeline goes through the
///   hand-rolled per-tick loop in `streaming::histogram::quantiles`, and
///   the instant-vector functions and `label_join` over it). Its points are
///   at the histogram's row times, not on the query's grid.
enum Built<'a> {
    Series {
        series: SeriesSet<'a>,
        metric_name: Option<&'a str>,
        metric_name_for_error: Option<String>,
    },
    Scalar(f64),
    /// A scalar with a value of its own at each evaluation time (`scalar(v)`,
    /// `time()`), in time order, without timing points. In grid mode it has
    /// a point at every evaluation time ([`eval_times`]); in raw mode,
    /// `scalar()`'s points are at the times of the points it was computed
    /// from, and `time()`'s at the evaluation times.
    ScalarAt(Vec<Point>),
    Materialized {
        result: Vec<MatrixSample>,
        name: String,
    },
}

/// A materialized result's samples (`histogram_quantile`) as series: each
/// sample's points keep their times, values, bands and interpolated flags,
/// and its labels (the `quantile` label included) minus `__name__`. The
/// points are at the sample's own times (a histogram's row times), not on
/// the query's grid.
fn materialized_to_series<'a>(result: Vec<MatrixSample>) -> SeriesSet<'a> {
    result
        .into_iter()
        .map(|m| {
            let labels = crate::labels::Labels {
                inner: m
                    .metric
                    .into_iter()
                    .filter(|(k, _)| k != "__name__")
                    .collect(),
            };
            let points: Vec<Point> = m
                .values
                .iter()
                .enumerate()
                .map(|(i, &(t, v))| {
                    let mut p = Point::at(crate::time::nanos(t), v);
                    p.bounds = match &m.bands {
                        Some(bands) => bands.get(i).copied().flatten(),
                        None => m.intervals.as_ref().and_then(|iv| iv.get(i)).copied(),
                    };
                    p.interpolated = m
                        .interpolated
                        .as_ref()
                        .is_some_and(|f| f.get(i) == Some(&true));
                    p
                })
                .collect();
            LabeledSeries::new(labels, points.into_iter())
        })
        .collect()
}

/// `build`, with a materialized result converted by
/// [`materialized_to_series`]. The second value is the materialized result's
/// metric name: the caller applies its function to the series and passes the
/// output and that name to [`rematerialize`], whose [`Built::Materialized`]
/// keeps the off-grid points out of joins and aggregations and carries the
/// name the top level reports as not found when no source holds it.
fn build_as_series<'a, 'expr>(
    ctx: &Ctx<'a>,
    expr: &'expr Expr,
) -> Result<(Built<'a>, Option<String>), QueryError>
where
    'expr: 'a,
{
    Ok(match build(ctx, expr)? {
        Built::Materialized { result, name } => (
            Built::Series {
                series: materialized_to_series(result),
                metric_name: None,
                metric_name_for_error: Some(name.clone()),
            },
            Some(name),
        ),
        other => (other, None),
    })
}

/// `built` collected back into a [`Built::Materialized`] named `name`, when
/// [`build_as_series`] converted the argument it was computed from;
/// otherwise unchanged. The output has no `__name__`. A binary operator or an
/// aggregation over it is then refused, as over `histogram_quantile` itself.
/// An operator against a number, or arithmetic on numbers, still applies;
/// one against `time()` or `scalar(...)` is refused.
fn rematerialize(built: Built<'_>, name: Option<String>) -> Built<'_> {
    match (built, name) {
        (Built::Series { series, .. }, Some(name)) => Built::Materialized {
            result: collect_to_matrix(series, None),
            name,
        },
        (built, _) => built,
    }
}

fn build<'a, 'expr>(ctx: &Ctx<'a>, expr: &'expr Expr) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    match expr {
        Expr::Paren(p) => build(ctx, &p.expr),
        Expr::Aggregate(agg) => build_aggregate(ctx, agg),
        Expr::Call(call) => match range_arg(call) {
            Some(Expr::MatrixSelector(sel)) if Shift::of(&sel.vs).is_some() => {
                build_shifted(ctx, Leaf::Call(call), &sel.vs)
            }
            _ => build_call(ctx, call),
        },
        Expr::VectorSelector(sel) if Shift::of(sel).is_some() => {
            build_shifted(ctx, Leaf::Selector(sel), sel)
        }
        Expr::VectorSelector(sel) => build_vector_selector(ctx, sel),
        Expr::Binary(bin) => build_binary(ctx, bin),
        Expr::NumberLiteral(num) => Ok(Built::Scalar(num.val)),
        Expr::MatrixSelector(_) => Err(QueryError::Unsupported(
            "bare matrix selector cannot be evaluated; wrap in rate/irate/etc.".to_string(),
        )),
        Expr::Unary(u) => build_negate(ctx, &u.expr),
        other => Err(QueryError::Unsupported(format!(
            "expression shape not supported: {other:?}"
        ))),
    }
}

/// `-expr`: every value times -1, which flips a band exactly. As for the
/// arithmetic operators, a series loses its metric name; a
/// `histogram_quantile` result keeps it, as it does under `* -1`.
fn build_negate<'a, 'expr>(ctx: &Ctx<'a>, expr: &'expr Expr) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let raw = matches!(ctx.rate_mode, RateMode::Raw);
    let op = BinOp::Mul;
    Ok(match build(ctx, expr)? {
        Built::Scalar(v) => Built::Scalar(-v),
        Built::ScalarAt(points) => {
            Built::ScalarAt(points.into_iter().map(|p| Point::at(p.t, -p.v)).collect())
        }
        Built::Series { series, .. } => Built::Series {
            series: matrix_scalar_op(series, op, -1.0, false, raw),
            metric_name: None,
            metric_name_for_error: None,
        },
        Built::Materialized { result, name } => Built::Materialized {
            result: scalar_op_matrix(result, op, -1.0, false),
            name,
        },
    })
}

fn build_aggregate<'a, 'expr>(
    ctx: &Ctx<'a>,
    agg: &'expr parser::AggregateExpr,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let group_by: GroupBy<'_> = match &agg.modifier {
        None => GroupBy::Include(&[]),
        Some(parser::LabelModifier::Include(ls)) => GroupBy::Include(ls.labels.as_slice()),
        Some(parser::LabelModifier::Exclude(ls)) => GroupBy::Exclude(ls.labels.as_slice()),
    };

    let op_name = agg.op.to_string();
    let pick = match op_name.as_str() {
        "topk" => Some(Pick::Top),
        "bottomk" => Some(Pick::Bottom),
        _ => None,
    };
    if let Some(pick) = pick {
        return build_select_k(ctx, agg, &op_name, pick, group_by);
    }

    let op: Reducer = match op_name.as_str() {
        "sum" => AggOp::Sum.into(),
        "avg" => AggOp::Avg.into(),
        "min" => AggOp::Min.into(),
        "max" => AggOp::Max.into(),
        "count" => AggOp::Count.into(),
        "group" => Reducer::Group,
        "stddev" => Reducer::StdDev,
        "stdvar" => Reducer::StdVar,
        "quantile" => {
            Reducer::Quantile(number_param(ctx, agg.param.as_deref()).ok_or_else(|| {
                QueryError::Unsupported(
                    "quantile's φ must be a number, or arithmetic on numbers, as in \
                     quantile(0.5, ...)"
                        .to_string(),
                )
            })?)
        }
        "count_values" => return build_count_values(ctx, agg, group_by),
        other => {
            return Err(QueryError::Unsupported(format!(
                "aggregation operator not supported: {other}"
            )))
        }
    };

    let mut inner: &Expr = &agg.expr;
    while let Expr::Paren(p) = inner {
        inner = &p.expr;
    }
    // Over process groups the scan combines each group's members (S9)
    // before the aggregation (`scan_rates`).
    // The batch path computes sum, avg, min, max and count only.
    let batched = match (inner, op) {
        (Expr::Call(call), Reducer::Agg(op)) => batch_rates(ctx, call, Some((op, group_by))),
        _ => None,
    };
    if let Some((series, name)) = batched {
        return Ok(Built::Series {
            series,
            metric_name: None,
            metric_name_for_error: Some(name),
        });
    }

    let Built::Series {
        series: inner_series,
        metric_name_for_error,
        ..
    } = build(ctx, &agg.expr)?
    else {
        return Err(QueryError::Unsupported(
            "aggregation requires a series-typed inner expression".to_string(),
        ));
    };
    let series = aggregate(
        inner_series,
        op,
        group_by,
        Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
    );
    Ok(Built::Series {
        series,
        metric_name: None,
        metric_name_for_error,
    })
}

/// `count_values("label", v)`: the number of series holding each value, per
/// group and step ([`count_values`]).
fn build_count_values<'a, 'expr>(
    ctx: &Ctx<'a>,
    agg: &'expr parser::AggregateExpr,
    group_by: GroupBy<'_>,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let mut param = agg.param.as_deref();
    while let Some(Expr::Paren(p)) = param {
        param = Some(&p.expr);
    }
    let Some(Expr::StringLiteral(label)) = param else {
        return Err(QueryError::Unsupported(
            "count_values takes a string literal as its label name, as in \
             count_values(\"value\", ...)"
                .to_string(),
        ));
    };
    let label = label.val.as_str();
    let valid = label
        .chars()
        .enumerate()
        .all(|(i, c)| c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()));
    if label.is_empty() || !valid {
        return Err(QueryError::Unsupported(format!(
            "count_values: invalid label name {label:?}"
        )));
    }
    let Built::Series {
        series,
        metric_name_for_error,
        ..
    } = build(ctx, &agg.expr)?
    else {
        return Err(QueryError::Unsupported(
            "aggregation requires a series-typed inner expression".to_string(),
        ));
    };
    Ok(Built::Series {
        series: count_values(
            series,
            label,
            group_by,
            Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
        ),
        metric_name: None,
        metric_name_for_error,
    })
}

/// `topk(k, v)` or `bottomk(k, v)`: the `k` series of each group with the
/// largest or smallest value, chosen at each step ([`select_k`]). The output
/// series keep their labels and the inner expression's `__name__`.
fn build_select_k<'a, 'expr>(
    ctx: &Ctx<'a>,
    agg: &'expr parser::AggregateExpr,
    op_name: &str,
    pick: Pick,
    group_by: GroupBy<'_>,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let k = number_param(ctx, agg.param.as_deref()).ok_or_else(|| {
        QueryError::Unsupported(format!(
            "{op_name}'s k must be a number, or arithmetic on numbers, as in \
             {op_name}(5, ...)"
        ))
    })?;
    if k.is_nan() {
        return Err(QueryError::Unsupported(format!("{op_name}'s k is NaN")));
    }
    // As Prometheus converts it: truncated toward zero, and below 1 selects
    // nothing. The cast saturates, so a k past `usize::MAX` keeps every
    // series.
    let k = if k < 1.0 { 0 } else { k as usize };
    match build(ctx, &agg.expr)? {
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        } => Ok(Built::Series {
            series: select_k(
                series,
                k,
                pick,
                group_by,
                Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
            ),
            metric_name,
            metric_name_for_error,
        }),
        _ => Err(QueryError::Unsupported(format!(
            "{op_name} over this expression is not supported; its argument must be a \
             series-valued expression other than histogram_quantile"
        ))),
    }
}

/// The value of an aggregation's parameter when it is a number literal or
/// arithmetic on number literals (`5`, `-1`, `2 * 3`); `None` for any other
/// expression, such as `scalar(v)`.
fn number_param(ctx: &Ctx<'_>, param: Option<&Expr>) -> Option<f64> {
    fn literal(expr: &Expr) -> Option<f64> {
        match expr {
            Expr::NumberLiteral(n) => Some(n.val),
            Expr::Paren(p) => literal(&p.expr),
            Expr::Unary(u) => literal(&u.expr).map(|v| -v),
            _ => None,
        }
    }
    fn only_literals(expr: &Expr) -> bool {
        match expr {
            Expr::NumberLiteral(_) => true,
            Expr::Paren(p) => only_literals(&p.expr),
            Expr::Unary(u) => only_literals(&u.expr),
            Expr::Binary(b) => only_literals(&b.lhs) && only_literals(&b.rhs),
            _ => false,
        }
    }
    let param = param?;
    if let Some(v) = literal(param) {
        return Some(v);
    }
    if !only_literals(param) {
        return None;
    }
    match build(ctx, param) {
        Ok(Built::Scalar(v)) => Some(v),
        _ => None,
    }
}

/// `and`, `or` and `unless` between two series sets; see [`matrix_set_op`].
/// The result carries the left side's metric name, except under `or` when
/// the two sides' names differ (one may be none), where it carries none.
/// Under `or` a left and a right series with the same labels are one series.
fn build_set_op<'a, 'expr>(
    ctx: &Ctx<'a>,
    bin: &'expr parser::BinaryExpr,
    op: SetOp,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let spec = match bin.modifier.as_ref().and_then(|m| m.matching.as_ref()) {
        None => MatchSpec::Default,
        Some(parser::LabelModifier::Include(ls)) => MatchSpec::Include(ls.labels.as_slice()),
        Some(parser::LabelModifier::Exclude(ls)) => MatchSpec::Exclude(ls.labels.as_slice()),
    };
    let lhs = build(ctx, &bin.lhs)?;
    let rhs = build(ctx, &bin.rhs)?;
    match (lhs, rhs) {
        (
            Built::Series {
                series: left,
                metric_name: left_name,
                ..
            },
            Built::Series {
                series: right,
                metric_name: right_name,
                ..
            },
        ) => Ok(Built::Series {
            series: matrix_set_op(
                left,
                right,
                op,
                spec,
                Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
            ),
            metric_name: match op {
                SetOp::Or if left_name != right_name => None,
                _ => left_name,
            },
            metric_name_for_error: None,
        }),
        (Built::Scalar(_) | Built::ScalarAt(_), _) | (_, Built::Scalar(_) | Built::ScalarAt(_)) => {
            Err(QueryError::Unsupported(
                "set operator not allowed in binary scalar expression".to_string(),
            ))
        }
        _ => Err(QueryError::Unsupported(
            "set operator against a histogram_quantile result not supported".to_string(),
        )),
    }
}

fn build_binary<'a, 'expr>(
    ctx: &Ctx<'a>,
    bin: &'expr parser::BinaryExpr,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    if let Some(set_op) = SetOp::from_token(&bin.op) {
        return build_set_op(ctx, bin, set_op);
    }
    let return_bool = bin.modifier.as_ref().is_some_and(|m| m.return_bool);
    let Some(op) = BinOp::from_token(&bin.op, return_bool) else {
        return Err(QueryError::Unsupported(format!(
            "binary operator not supported: {}",
            bin.op
        )));
    };

    let grouped = match bin.modifier.as_ref().map(|m| &m.card) {
        None | Some(parser::VectorMatchCardinality::OneToOne) => None,
        Some(parser::VectorMatchCardinality::ManyToOne(include)) => {
            Some((OneSide::Right, include.labels.as_slice()))
        }
        Some(parser::VectorMatchCardinality::OneToMany(include)) => {
            Some((OneSide::Left, include.labels.as_slice()))
        }
        // The parser gives this only to `and`, `or` and `unless`, which
        // `build_set_op` took above.
        Some(parser::VectorMatchCardinality::ManyToMany) => {
            return Err(QueryError::Unsupported(
                "many-to-many matching (and, or, unless) not supported".to_string(),
            ));
        }
    };

    let spec = match bin.modifier.as_ref().and_then(|m| m.matching.as_ref()) {
        None => MatchSpec::Default,
        Some(parser::LabelModifier::Include(ls)) => MatchSpec::Include(ls.labels.as_slice()),
        Some(parser::LabelModifier::Exclude(ls)) => MatchSpec::Exclude(ls.labels.as_slice()),
    };

    let lhs = build(ctx, &bin.lhs)?;
    let rhs = build(ctx, &bin.rhs)?;

    // A comparison without `bool` passes the vector operand's points on
    // unchanged, so they keep its metric name (Prometheus keeps the name
    // through a comparison too); every other operator gives a value of its
    // own, without one. Between vectors the name is the many side's under
    // `group_right`, as the labels are, and the left side's otherwise.
    let keep_name = |name: Option<&'a str>| if op.is_filter() { name } else { None };
    let raw = matches!(ctx.rate_mode, RateMode::Raw);
    match (lhs, rhs) {
        (
            Built::Series {
                series,
                metric_name,
                ..
            },
            Built::Scalar(s),
        ) => Ok(Built::Series {
            series: matrix_scalar_op(series, op, s, false, raw),
            metric_name: keep_name(metric_name),
            metric_name_for_error: None,
        }),
        (
            Built::Scalar(s),
            Built::Series {
                series,
                metric_name,
                ..
            },
        ) => Ok(Built::Series {
            series: matrix_scalar_op(series, op, s, true, raw),
            metric_name: keep_name(metric_name),
            metric_name_for_error: None,
        }),
        (
            Built::Series {
                series: left_series,
                metric_name: left_name,
                ..
            },
            Built::Series {
                series: right_series,
                metric_name: right_name,
                ..
            },
        ) => Ok(Built::Series {
            series: match grouped {
                None => matrix_matrix_op(
                    left_series,
                    right_series,
                    op,
                    spec,
                    &ctx.recording_keys,
                    Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
                    ctx.start_ns,
                )?,
                Some((one_side, include)) => matrix_grouped_op(
                    left_series,
                    right_series,
                    op,
                    spec,
                    one_side,
                    include,
                    Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
                    ctx.start_ns,
                )?,
            },
            metric_name: keep_name(match grouped {
                Some((OneSide::Left, _)) => right_name,
                _ => left_name,
            }),
            metric_name_for_error: None,
        }),
        (Built::Scalar(a), Built::Scalar(b)) => Ok(Built::Scalar(scalar_apply(op, a, b))),
        (
            Built::Series {
                series,
                metric_name,
                ..
            },
            Built::ScalarAt(s),
        ) => Ok(Built::Series {
            series: series_scalar_at_op(ctx, series, op, s, false),
            metric_name: keep_name(metric_name),
            metric_name_for_error: None,
        }),
        (
            Built::ScalarAt(s),
            Built::Series {
                series,
                metric_name,
                ..
            },
        ) => Ok(Built::Series {
            series: series_scalar_at_op(ctx, series, op, s, true),
            metric_name: keep_name(metric_name),
            metric_name_for_error: None,
        }),
        (Built::ScalarAt(a), Built::Scalar(b)) => Ok(Built::ScalarAt(
            a.into_iter()
                .map(|p| Point::at(p.t, scalar_apply(op, p.v, b)))
                .collect(),
        )),
        (Built::Scalar(a), Built::ScalarAt(b)) => Ok(Built::ScalarAt(
            b.into_iter()
                .map(|p| Point::at(p.t, scalar_apply(op, a, p.v)))
                .collect(),
        )),
        // At the times either has, where both have a value.
        (Built::ScalarAt(a), Built::ScalarAt(b)) => {
            let mut times: Vec<u64> = a.iter().chain(&b).map(|p| p.t).collect();
            times.sort_unstable();
            times.dedup();
            let at = |points: &[Point], t| scalar_at(points, t, ctx.rate_mode, ctx.raw_hold_ns);
            Ok(Built::ScalarAt(
                times
                    .into_iter()
                    .filter_map(|t| Some(Point::at(t, scalar_apply(op, at(&a, t)?, at(&b, t)?))))
                    .collect(),
            ))
        }
        // A materialized histogram result (e.g. histogram_quantile) against a
        // scalar — the ns→s unit conversion the latency panels use. Scale the
        // values AND the bucket bands so the band survives. (Previously outright
        // unsupported, forcing an eager fallback with no bands.)
        (Built::Materialized { result, name }, Built::Scalar(s)) => Ok(Built::Materialized {
            result: scalar_op_matrix(result, op, s, false),
            name,
        }),
        (Built::Scalar(s), Built::Materialized { result, name }) => Ok(Built::Materialized {
            result: scalar_op_matrix(result, op, s, true),
            name,
        }),
        _ => Err(QueryError::Unsupported(
            "binary op against a histogram_quantile result not supported".to_string(),
        )),
    }
}

/// Apply a scalar op to each materialized `MatrixSample`'s values and their
/// uncertainty bands, keeping `values`, `intervals`, `bands` and
/// `interpolated` aligned point for point. An arithmetic op takes a band
/// through interval arithmetic against the scalar as exact `[scalar,
/// scalar]`, so a spanning-zero denominator under `scalar / value` gives no
/// band instead of a bogus narrow one, and drops a point on division by
/// zero. A comparison keeps or drops each point, or gives 1 or 0 with
/// `bool` (see [`binary`](super::binary)). A series left without points is
/// dropped.
fn scalar_op_matrix(
    mut result: Vec<crate::promql::MatrixSample>,
    op: BinOp,
    scalar: f64,
    scalar_first: bool,
) -> Vec<crate::promql::MatrixSample> {
    let sb = (scalar, scalar);
    let ordered = |x: super::Band| if scalar_first { (sb, x) } else { (x, sb) };
    for sample in &mut result {
        let n = sample.values.len();
        let band_at = |i: usize| -> Option<super::Band> {
            match &sample.bands {
                Some(bands) => bands.get(i).copied().flatten(),
                None => sample.intervals.as_ref().and_then(|iv| iv.get(i)).copied(),
            }
        };
        let interpolated_at = |i: usize| {
            sample
                .interpolated
                .as_ref()
                .is_some_and(|f| f.get(i) == Some(&true))
        };
        let mut values = Vec::with_capacity(n);
        let mut bands: Vec<Option<super::Band>> = Vec::with_capacity(n);
        let mut interpolated = Vec::with_capacity(n);
        for (i, &(t, v)) in sample.values.iter().enumerate() {
            let (l, r) = if scalar_first {
                (scalar, v)
            } else {
                (v, scalar)
            };
            let band = band_at(i);
            let out = match op {
                BinOp::Cmp { cmp, bool: false } => cmp.holds(l, r).then_some((v, band)),
                BinOp::Cmp { cmp, bool: true } => {
                    let holds = cmp.holds(l, r);
                    let band = band.map(|b| {
                        let (lb, rb) = ordered(b);
                        super::binary::compare_band(cmp, lb, rb, holds)
                    });
                    Some((f64::from(u8::from(holds)), band))
                }
                _ => op.apply(l, r).map(|nv| {
                    let band = band.and_then(|b| {
                        let (lb, rb) = ordered(b);
                        interval_binop(op, lb, rb)
                    });
                    (nv, band)
                }),
            };
            let Some((nv, band)) = out else { continue };
            values.push((t, nv));
            bands.push(band);
            interpolated.push(interpolated_at(i));
        }
        let any_band = bands.iter().any(Option::is_some);
        sample.intervals = (any_band && bands.iter().all(Option::is_some))
            .then(|| bands.iter().map(|b| b.unwrap()).collect());
        sample.bands = any_band.then_some(bands);
        sample.interpolated = interpolated.iter().any(|f| *f).then_some(interpolated);
        sample.values = values;
    }
    // A series the op left without points is not in the result, as a
    // streamed series without points is not.
    result.retain(|s| !s.values.is_empty());
    result
}

/// `label_replace(v, dst, replacement, src, regex)`: each series of `v`
/// whose `src` value (`""` where it has none) matches `regex`, anchored at
/// both ends, gets `dst` set to `replacement` with `$1` and `${name}`
/// expanded from the match, or removed where that expands to `""`. Other
/// series pass unchanged, and values and bands are untouched. Two series
/// left with one label set and points anywhere in the range are an error,
/// where Prometheus checks each step. The regex and the expansion are the
/// `regex` crate's: `.` does not match a newline, `\d` and `\w` are
/// Unicode classes, and `$01` is group 1. `dst` or `src` naming `__name__`
/// is not supported.
fn build_label_replace<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let args = &call.args.args;
    let string = |i: usize| match args.get(i).map(|a| &**a) {
        Some(Expr::StringLiteral(s)) => Ok(s.val.as_str()),
        _ => Err(QueryError::ParseError(format!(
            "label_replace takes a vector and four strings; argument {} is not a string",
            i + 1
        ))),
    };
    if args.len() != 5 {
        return Err(QueryError::ParseError(format!(
            "label_replace takes 5 arguments, not {}",
            args.len()
        )));
    }
    let (dst, replacement, src, pattern) = (string(1)?, string(2)?, string(3)?, string(4)?);
    let valid_name = |name: &str| {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if !valid_name(dst) {
        return Err(QueryError::ParseError(format!(
            "label_replace: invalid destination label name {dst:?}"
        )));
    }
    if dst == "__name__" || src == "__name__" {
        return Err(QueryError::Unsupported(
            "label_replace reading or writing __name__ is not supported".to_string(),
        ));
    }
    let regex = regex::Regex::new(&format!("^(?:{pattern})$")).map_err(|e| {
        QueryError::ParseError(format!(
            "label_replace: invalid regular expression {pattern:?}: {e}"
        ))
    })?;
    let Built::Series {
        series,
        metric_name,
        metric_name_for_error,
    } = build(ctx, &args[0])?
    else {
        return Err(QueryError::Unsupported(
            "label_replace requires a series-typed first argument".to_string(),
        ));
    };
    let series = series
        .into_iter()
        .map(|mut ls| {
            let value = ls.labels.inner.get(src).map_or("", String::as_str);
            if let Some(captures) = regex.captures(value) {
                let mut expanded = String::new();
                captures.expand(replacement, &mut expanded);
                if expanded.is_empty() {
                    ls.labels.inner.remove(dst);
                } else {
                    ls.labels.inner.insert(dst.to_string(), expanded);
                }
            }
            ls
        })
        .collect();
    let hold = match Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns) {
        Join::Latest(hold) => hold,
        Join::Exact => 0,
    };
    let series = distinct_label_sets(series, ctx.start_ns, hold).map_err(|labels| {
        QueryError::EvaluationError(format!(
            "label_replace: vector cannot contain metrics with the same labelset {}",
            braces(&labels.inner)
        ))
    })?;
    Ok(Built::Series {
        series,
        metric_name,
        metric_name_for_error,
    })
}

/// A function of one instant vector, applied to the value of each point.
#[derive(Clone, Copy, Debug)]
enum InstantFn {
    Abs,
    Ceil,
    Floor,
    Sqrt,
    Exp,
    Ln,
    Log2,
    Log10,
    Sgn,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Sinh,
    Cosh,
    Tanh,
    Asinh,
    Acosh,
    Atanh,
    /// `deg(v)`: radians to degrees.
    Deg,
    /// `rad(v)`: degrees to radians.
    Rad,
    /// `round(v, to_nearest)`; `to_nearest` is 1 when omitted.
    Round(f64),
    /// `clamp(v, min, max)`, also `clamp_min` (max infinite) and
    /// `clamp_max` (min negative infinite).
    Clamp(f64, f64),
    /// `timestamp(v)`.
    Timestamp,
    /// `day_of_week(v)` and the other date functions.
    Date(DateField),
    /// `sort(v)` (`true` descending for `sort_desc`).
    Sort {
        descending: bool,
    },
}

impl InstantFn {
    /// The function named `name`, with `round`'s and `clamp`'s scalar
    /// arguments at defaults that [`build_instant_fn`] replaces.
    fn of(name: &str) -> Option<Self> {
        Some(match name {
            "abs" => Self::Abs,
            "ceil" => Self::Ceil,
            "floor" => Self::Floor,
            "sqrt" => Self::Sqrt,
            "exp" => Self::Exp,
            "ln" => Self::Ln,
            "log2" => Self::Log2,
            "log10" => Self::Log10,
            "sgn" => Self::Sgn,
            "sin" => Self::Sin,
            "cos" => Self::Cos,
            "tan" => Self::Tan,
            "asin" => Self::Asin,
            "acos" => Self::Acos,
            "atan" => Self::Atan,
            "sinh" => Self::Sinh,
            "cosh" => Self::Cosh,
            "tanh" => Self::Tanh,
            "asinh" => Self::Asinh,
            "acosh" => Self::Acosh,
            "atanh" => Self::Atanh,
            "deg" => Self::Deg,
            "rad" => Self::Rad,
            "round" => Self::Round(1.0),
            "clamp" | "clamp_min" | "clamp_max" => Self::Clamp(f64::NEG_INFINITY, f64::INFINITY),
            "timestamp" => Self::Timestamp,
            "day_of_week" => Self::Date(DateField::DayOfWeek),
            "day_of_month" => Self::Date(DateField::DayOfMonth),
            "days_in_month" => Self::Date(DateField::DaysInMonth),
            "day_of_year" => Self::Date(DateField::DayOfYear),
            "hour" => Self::Date(DateField::Hour),
            "minute" => Self::Date(DateField::Minute),
            "month" => Self::Date(DateField::Month),
            "year" => Self::Date(DateField::Year),
            "sort" => Self::Sort { descending: false },
            "sort_desc" => Self::Sort { descending: true },
            _ => return None,
        })
    }

    /// The function of `v`. As Prometheus does: `round` is
    /// `floor(v * (1 / n) + 0.5) / (1 / n)` and `sgn` of NaN is NaN. `clamp`
    /// is NaN when `v`, `min` or `max` is NaN (Go's `math.Min` and
    /// `math.Max` return NaN, where Rust's `f64::min` and `max` return the
    /// other operand), else `v` limited to `[min, max]`.
    fn apply(self, v: f64) -> f64 {
        match self {
            Self::Abs => v.abs(),
            Self::Ceil => v.ceil(),
            Self::Floor => v.floor(),
            Self::Sqrt => v.sqrt(),
            Self::Exp => v.exp(),
            Self::Ln => v.ln(),
            Self::Log2 => v.log2(),
            Self::Log10 => v.log10(),
            Self::Sin => v.sin(),
            Self::Cos => v.cos(),
            Self::Tan => v.tan(),
            Self::Asin => v.asin(),
            Self::Acos => v.acos(),
            Self::Atan => v.atan(),
            Self::Sinh => v.sinh(),
            Self::Cosh => v.cosh(),
            Self::Tanh => v.tanh(),
            Self::Asinh => v.asinh(),
            Self::Acosh => v.acosh(),
            Self::Atanh => v.atanh(),
            Self::Deg => v * 180.0 / std::f64::consts::PI,
            Self::Rad => v * std::f64::consts::PI / 180.0,
            Self::Sgn => {
                if v < 0.0 {
                    -1.0
                } else if v > 0.0 {
                    1.0
                } else {
                    v
                }
            }
            Self::Round(to_nearest) => {
                let inverse = 1.0 / to_nearest;
                (v * inverse + 0.5).floor() / inverse
            }
            Self::Clamp(min, max) => {
                if v.is_nan() || min.is_nan() || max.is_nan() {
                    f64::NAN
                } else {
                    v.min(max).max(min)
                }
            }
            Self::Date(field) => field.of(v),
            Self::Timestamp | Self::Sort { .. } => v,
        }
    }
}

/// The UTC calendar field a date function (`hour`, `year`, ...) returns.
#[derive(Clone, Copy, Debug)]
enum DateField {
    DayOfWeek,
    DayOfMonth,
    DaysInMonth,
    DayOfYear,
    Hour,
    Minute,
    Month,
    Year,
}

impl DateField {
    /// The field of the Unix time `v`, in seconds. As Prometheus's
    /// `dateWrapper` does: `v` is floored to a whole second (so -0.5 is
    /// 1969-12-31 23:59:59) and converted to an integer. Go leaves that
    /// conversion of NaN and infinities to the platform; here NaN is 0
    /// (1970-01-01 00:00:00) and the infinities are clamped to ±2^55 seconds.
    fn of(self, v: f64) -> f64 {
        // `as` saturates and maps NaN to 0. Bound the day count so the
        // arithmetic below cannot overflow.
        let secs = (v.floor() as i64).clamp(-(1 << 55), 1 << 55);
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let dim = match month {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        let r = match self {
            Self::DayOfWeek => (days + 4).rem_euclid(7),
            Self::DayOfMonth => day,
            Self::DaysInMonth => dim,
            Self::DayOfYear => {
                const CUM: [i64; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
                CUM[month as usize - 1] + day + i64::from(leap && month > 2)
            }
            Self::Hour => rem / 3600,
            Self::Minute => rem % 3600 / 60,
            Self::Month => month,
            Self::Year => year,
        };
        r as f64
    }
}

/// A function of one instant vector ([`InstantFn`]): the function of each
/// point's value, from a vector `v` of any shape (a selector, an
/// aggregation, `rate(..)`). The math and date functions and `timestamp` drop
/// the name, as Prometheus does, and do not keep bands or rate edges: a bound on
/// the argument is not one on the result. A point of a series that is
/// interpolated stays so; a timing point passes unchanged.
///
/// `round`'s `to_nearest`, and `clamp`'s bounds, are numbers or arithmetic
/// on numbers; `clamp` with `min > max` has no series, as in Prometheus.
///
/// `timestamp(v)` is the time of the sample behind each point, in seconds.
/// Over a bare selector in grid mode that is the sample's time, which can
/// precede the step; otherwise it is the point's own time, which is the
/// step's (the time of a sample, in raw mode). A selector read per process
/// group ([`SourceGroups`]) gives its samples' times as well. Over
/// `histogram_quantile` it is the time of the histogram row the quantile
/// came from (1008.0 for an instant query at 1008.5 over rows on whole
/// seconds).
///
/// Over `histogram_quantile` the result has no name and its points stay at
/// the histogram's row times; it is returned as a materialized value
/// ([`rematerialize`]), so a binary operator against a vector or an
/// aggregation over it is refused, as over `histogram_quantile` itself.
///
/// `sort` and `sort_desc` order the series of an instant query
/// ([`QueryOptions::instant`]) by their last value, ascending or
/// descending, NaN last (as is a series with no point), and equal values in
/// the order the argument gave them. The result keeps that order.
/// Prometheus ignores both in a range query, where each step would order
/// differently, and so does this: the argument is returned unchanged, with
/// its name, except over `histogram_quantile`, whose result has no name.
fn build_instant_fn<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
    mut f: InstantFn,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let name = call.func.name;
    let args = &call.args.args;
    let number = |i: usize| {
        number_param(ctx, args.get(i).map(|a| &**a)).ok_or_else(|| {
            QueryError::Unsupported(format!(
                "{name} takes a number, or arithmetic on numbers, as argument {}",
                i + 1
            ))
        })
    };
    match name {
        "round" if args.len() == 2 => f = InstantFn::Round(number(1)?),
        "clamp" => f = InstantFn::Clamp(number(1)?, number(2)?),
        "clamp_min" => f = InstantFn::Clamp(number(1)?, f64::INFINITY),
        "clamp_max" => f = InstantFn::Clamp(f64::NEG_INFINITY, number(1)?),
        _ => {}
    }
    let arg: &Expr = {
        let mut a: &Expr = &args[0];
        while let Expr::Paren(p) = a {
            a = &p.expr;
        }
        a
    };
    let (built, materialized) = match (f, arg) {
        (InstantFn::Timestamp, Expr::VectorSelector(sel)) if Shift::of(sel).is_some() => {
            (build_shifted(ctx, Leaf::SampleTimes(sel), sel)?, None)
        }
        (InstantFn::Timestamp, Expr::VectorSelector(sel)) => {
            (build_vector_selector_with(ctx, sel, true)?, None)
        }
        _ => build_as_series(ctx, arg)?,
    };
    let Built::Series {
        series,
        metric_name,
        metric_name_for_error,
    } = built
    else {
        return Err(QueryError::Unsupported(format!(
            "{name} requires a series-typed vector argument"
        )));
    };
    Ok(rematerialize(
        apply_instant_fn(ctx, f, arg, series, metric_name, metric_name_for_error),
        materialized,
    ))
}

/// [`build_instant_fn`]'s function `f` applied to the series of its
/// argument `arg`.
fn apply_instant_fn<'a>(
    ctx: &Ctx<'a>,
    f: InstantFn,
    arg: &Expr,
    series: SeriesSet<'a>,
    metric_name: Option<&'a str>,
    metric_name_for_error: Option<String>,
) -> Built<'a> {
    if let InstantFn::Sort { descending } = f {
        if !ctx.instant {
            return Built::Series {
                series,
                metric_name,
                metric_name_for_error,
            };
        }
        let mut keyed: Vec<(f64, LabeledSeries<'a>)> = series
            .into_iter()
            .map(|ls| {
                let points: Vec<Point> = ls.iter.collect();
                let value = points
                    .iter()
                    .rev()
                    .find(|p| !p.timing)
                    .map_or(f64::NAN, |p| p.v);
                (value, LabeledSeries::new(ls.labels, points.into_iter()))
            })
            .collect();
        keyed.sort_by(|(a, _), (b, _)| match (a.is_nan(), b.is_nan()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) if descending => b.partial_cmp(a).unwrap(),
            (false, false) => a.partial_cmp(b).unwrap(),
        });
        return Built::Series {
            series: keyed.into_iter().map(|(_, ls)| ls).collect(),
            metric_name,
            metric_name_for_error,
        };
    }
    if matches!(f, InstantFn::Clamp(min, max) if min > max) {
        return Built::Series {
            series: Vec::new(),
            metric_name: None,
            metric_name_for_error,
        };
    }
    // Over a selector, on one source or a group, the values are already the
    // samples' times; elsewhere the point's own time is the answer.
    let by_selector = matches!(arg, Expr::VectorSelector(_));
    let series = series
        .into_iter()
        .map(|ls| {
            let iter = ls.iter.map(move |mut p| {
                if p.timing {
                    return p;
                }
                p.v = match f {
                    InstantFn::Timestamp if by_selector => p.v,
                    InstantFn::Timestamp => crate::time::secs(p.t),
                    f => f.apply(p.v),
                };
                p.bounds = None;
                p.edges = None;
                p
            });
            LabeledSeries::new(ls.labels, iter)
        })
        .collect();
    Built::Series {
        series,
        metric_name: None,
        metric_name_for_error,
    }
}

/// `label_join(v, dst, separator, src...)`: each series of `v` gets `dst`
/// set to the values of the `src` labels (`""` for one it lacks) joined by
/// `separator`, or removed where that is `""`. With no `src` that is `""`.
/// Values, bands and the metric name are untouched, except over
/// `histogram_quantile`, whose result loses `__name__` and stays a
/// materialized value ([`rematerialize`]). Two series left with
/// one label set are an error, as for [`build_label_replace`], and `dst` or
/// a `src` naming `__name__` is not supported.
fn build_label_join<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let args = &call.args.args;
    if args.len() < 3 {
        return Err(QueryError::ParseError(format!(
            "label_join takes a vector, two strings and any label names; got {} arguments",
            args.len()
        )));
    }
    let strings: Vec<&str> = args[1..]
        .iter()
        .enumerate()
        .map(|(i, a)| match &**a {
            Expr::StringLiteral(s) => Ok(s.val.as_str()),
            _ => Err(QueryError::ParseError(format!(
                "label_join takes strings after the vector; argument {} is not a string",
                i + 2
            ))),
        })
        .collect::<Result<_, _>>()?;
    let (dst, separator, sources) = (strings[0], strings[1], &strings[2..]);
    let valid_name = |name: &str| {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    for name in sources.iter().chain([&dst]) {
        if !valid_name(name) {
            return Err(QueryError::ParseError(format!(
                "label_join: invalid label name {name:?}"
            )));
        }
    }
    if dst == "__name__" || sources.contains(&"__name__") {
        return Err(QueryError::Unsupported(
            "label_join reading or writing __name__ is not supported".to_string(),
        ));
    }
    let (
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        },
        materialized,
    ) = build_as_series(ctx, &args[0])?
    else {
        return Err(QueryError::Unsupported(
            "label_join requires a series-typed first argument".to_string(),
        ));
    };
    let series = series
        .into_iter()
        .map(|mut ls| {
            let joined = sources
                .iter()
                .map(|src| ls.labels.inner.get(*src).map_or("", String::as_str))
                .collect::<Vec<_>>()
                .join(separator);
            if joined.is_empty() {
                ls.labels.inner.remove(dst);
            } else {
                ls.labels.inner.insert(dst.to_string(), joined);
            }
            ls
        })
        .collect();
    let hold = match Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns) {
        Join::Latest(hold) => hold,
        Join::Exact => 0,
    };
    let series = distinct_label_sets(series, ctx.start_ns, hold).map_err(|labels| {
        QueryError::EvaluationError(format!(
            "label_join: vector cannot contain metrics with the same labelset {}",
            braces(&labels.inner)
        ))
    })?;
    Ok(rematerialize(
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        },
        materialized,
    ))
}

/// The most inner points one series of a subquery may have.
const MAX_SUBQUERY_POINTS: u64 = 100_000;

/// A function of a subquery `expr[range:step]`: `expr` evaluated on the
/// grid at the multiples of `step` from the first after the range's start
/// less `range` to the last at or before its end (for `rate` and
/// `increase`, from the last at or before a step before the first to the
/// first at or after the last), then the function applied at each of the
/// query's points to the inner points as its samples, as Prometheus
/// evaluates one. Without `step` it is the query's step (for an instant,
/// the source's interval, at least a second; Prometheus uses its
/// evaluation interval). Inside the subquery a bare selector of a counter
/// reads its values ([`build_counter_values`]): held past each sample
/// under a `*_over_time`, and under the other four with no point past its
/// last sample or in a gap ([`CounterValues::Unheld`]); with `offset` or
/// `@` it is refused. A `histogram_quantile`'s points, one per row, are
/// taken onto the inner grid ([`on_grid`]), read from a lookback before
/// it; the other histogram functions are refused inside a subquery.
///
/// For `rate`, `increase`, `irate` and `deriv`, a series' data ends at an
/// inner point with no next inner point within the range, rounded up to
/// whole steps, after it: a function gives a point for less than a step
/// past it and none after, until the next inner point, from which the
/// values resume as for a series starting there. So across a gap in the
/// inner points longer than that, unlike the selector's `rate`, which
/// interpolates across any gap, there is no value. Each series' first
/// inner point past the grid's end is looked for over that span past it
/// ([`lookahead`]), so a shorter gap spanning the query's end is not the
/// end of the data: `rate` and `increase` interpolate across it to that
/// point, as in a longer query. Each evaluation of the inner expression
/// runs a step past its last point, or the longest interval of a counter it
/// names when that is longer, and drops the points there
/// ([`InnerOver::beyond`]), so its last point is what it is in a longer
/// one. So a point's value does not depend on where the query ends, apart
/// from where the inner expression's own value does (a selector `rate`
/// whose instant differs from a range).
///
/// - A `*_over_time` aggregates the inner points in `(t − range, t]`.
/// - `rate` and `increase` take the inner points as a counter's samples and
///   are what they are over a selector ([`CounterGridRate`]): a decrease
///   between two points is a reset, the later point the increase, and the
///   reset-adjusted values are interpolated to `t − range` and `t`, with no
///   extrapolation; a window starts at the first point after `t − range`
///   where there is none a step before it. For less than a step past the
///   last inner point of data that ends, a point holds the value at that
///   inner point. So an instant query at a counter's newest sample has a
///   value when an inner point is within a step before it, and a point's
///   value does not depend on where the query starts or ends (as above).
///   At the multiples of `step`, over a counter with a sample at each, when
///   `range` is a multiple of `step`, they equal the selector's
///   `rate(c[range])`. Where the rows of a source feeding the series start
///   or stop ([`epoch_starts`], [`series_epochs`]), the inner points on
///   either side are a counter of their own ([`epoch_runs`]), and
///   `increase` sums each one's increase within the window.
/// - `irate` is the rate between the last two inner points in
///   `(t − range, t]`, a decrease a reset ([`ValuesIrate`]).
/// - `deriv` is the least-squares slope of the inner points in
///   `(t − range, t]` ([`GaugeDeriv`]), with no reset handling.
///
/// The points carry no band and no metric name (Prometheus keeps the name
/// for `last_over_time` of a subquery whose points carry one); one whose
/// value reads an interpolated inner point is interpolated (for `rate` and
/// `increase`, that includes the points the window's edges interpolate
/// between; see [`subquery_rate`]). In raw mode
/// the points are on the grid too. A subquery with `offset` or `@`, of a
/// scalar, or of more than [`MAX_SUBQUERY_POINTS`] inner points per series
/// is refused.
fn build_subquery<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
    sq: &'expr parser::SubqueryExpr,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    if sq.offset.is_some() || sq.at.is_some() {
        return Err(QueryError::Unsupported(
            "a subquery with offset or @ is not supported".to_string(),
        ));
    }
    let agg = if is_over_time(call.func.name) {
        Some(over_time_agg(call)?)
    } else {
        None
    };
    let range_ns = sq.range.as_nanos() as u64;
    let step_ns = sq
        .step
        .map(|d| d.as_nanos() as u64)
        .filter(|s| *s > 0)
        .unwrap_or(if ctx.step_ns > 0 {
            ctx.step_ns
        } else {
            1_000_000_000
        });
    // The first multiple of the step after the first window's start; for
    // `rate` and `increase`, the last at or before a step before it: a
    // window's left edge interpolates from the last inner point at or
    // before it, and a value held past the last inner point is over the
    // window ending at that point, up to a step before the query's start.
    let counter_rate = matches!(call.func.name, "rate" | "increase");
    let first_window = ctx.start_ns.saturating_sub(range_ns);
    let inner_start = if counter_rate {
        first_window.saturating_sub(step_ns) / step_ns
    } else {
        first_window / step_ns + 1
    }
    .saturating_mul(step_ns);
    // The last multiple of the step at or before the query's end; for
    // `rate` and `increase`, the first at or after it, which a window's
    // right edge between two multiples interpolates to, so a point's value
    // does not depend on where the query ends.
    let inner_end = if counter_rate {
        ctx.end_ns.div_ceil(step_ns).saturating_mul(step_ns)
    } else {
        ctx.end_ns
    };
    let per_series = inner_end.saturating_sub(inner_start) / step_ns + 1;
    if per_series > MAX_SUBQUERY_POINTS {
        return Err(QueryError::Unsupported(format!(
            "this subquery evaluates {per_series} points per series, more than \
             {MAX_SUBQUERY_POINTS}; use a larger subquery step or a shorter range"
        )));
    }
    if let Some(name) = histogram_call_besides_quantile(&sq.expr) {
        return Err(QueryError::Unsupported(format!(
            "{name} is not evaluated inside a subquery; histogram_quantile is"
        )));
    }
    // The inner expression is read from a lookback before the grid's first
    // point (the range, at least a step, and at least the row interval of a
    // histogram it reads, in whole steps), so a histogram's row before it is
    // there to take onto the grid; the points before the grid are dropped.
    let histogram_ns = metric_names(&sq.expr)
        .iter()
        .map(|n| (ctx.source.histogram_interval(n).max(0.0) * 1e9) as u64)
        .max()
        .unwrap_or(0);
    let lookback = range_ns
        .max(step_ns)
        .max(histogram_ns)
        .div_ceil(step_ns)
        .saturating_mul(step_ns);
    let counter_values = if agg.is_some() {
        CounterValues::Held
    } else {
        CounterValues::Unheld
    };
    let names = metric_names(&sq.expr);
    let beyond = counter_hold(&[ctx.source], &names, step_ns)
        .div_ceil(step_ns)
        .saturating_mul(step_ns);
    let over = InnerOver {
        expr: &sq.expr,
        lookback,
        step_ns,
        counter_values,
        beyond,
    };
    // The inner expression's points from `from` to `to`, read from the
    // lookback before `from`.
    let evaluate = |from: u64, to: u64| -> Result<Vec<InnerSeries>, QueryError> {
        over.evaluate(ctx, (ctx.source, ctx.next_source, ctx.groups), (from, to))
    };
    let series = evaluate(inner_start, inner_end)?;
    // The longest gap between two inner points of a series that is not the
    // end of its data: the range, rounded up to whole steps. A series whose
    // next inner point is further on ends at the point before it.
    let gap_ns = range_ns.max(1).div_ceil(step_ns).saturating_mul(step_ns);
    // For the four functions that take the inner points as samples, each
    // series' first inner point after the grid's end, within `gap_ns` of
    // it, which tells a gap spanning the query's end from the end of the
    // data: `rate` and `increase` interpolate a window's right edge across
    // the gap to it, as a longer query does.
    let next = if agg.is_none() && !series.is_empty() {
        lookahead(ctx, &series, inner_end, step_ns, gap_ns, evaluate)
    } else {
        vec![None; series.len()]
    };
    // `(t − range, t]`: a window of `range` less a nanosecond, both ends
    // included.
    let open_range = range_ns.saturating_sub(1);
    // The first inner point of any series, and the last (its first past
    // the grid's end, where there is one): an edge outside them splits
    // nothing.
    let first_point = series
        .iter()
        .filter_map(|(_, ts, ..)| ts.first().copied())
        .min();
    let last_point = series
        .iter()
        .zip(&next)
        .filter_map(|((_, ts, ..), n)| n.map(|n| n.0).or(ts.last().copied()))
        .max();
    // Where each source's rows start and stop, for the functions that read
    // a restart as the selector does: no increase across it.
    let epochs = match (agg, call.func.name, first_point.zip(last_point)) {
        (None, "rate" | "increase" | "irate", Some(reach)) => epoch_starts(
            ctx,
            &over,
            (
                inner_start.saturating_sub(lookback),
                inner_end.saturating_add(gap_ns).saturating_add(step_ns),
            ),
            gap_ns,
            reach,
        ),
        _ => Vec::new(),
    };
    // Whether the explicit evaluation timestamps are in order, which lets a
    // part of a series be evaluated over its own span ([`query_span`]).
    let sorted = ctx
        .eval_timestamps
        .as_ref()
        .is_some_and(|p| p.windows(2).all(|w| w[0] < w[1]));
    let out: SeriesSet<'a> = series
        .into_iter()
        .zip(next)
        .map(|((labels, timestamps, values, interpolated), next)| {
            // A next inner point further than `gap_ns` past the last is
            // after the end of the data.
            let next = next.filter(|n| {
                timestamps
                    .last()
                    .is_none_or(|last| n.0.saturating_sub(*last) <= gap_ns)
            });
            // Where the rows of the sources this series reads start or stop,
            // and the next inner point when it is in a later part than the
            // last: neither `rate` nor `irate` reads across it.
            let epochs = series_epochs(&epochs, &labels);
            let next_epoch = next.filter(|n| {
                timestamps.last().is_some_and(|l| {
                    let k = epochs.partition_point(|e| e <= l);
                    epochs.get(k).is_some_and(|e| *e <= n.0)
                })
            });
            let next_same = next.filter(|_| next_epoch.is_none());
            let producer: Box<dyn Iterator<Item = Point> + 'a> = match (agg, call.func.name) {
                (Some(agg), _) => Box::new(ctx.place(GaugeOverTime::new(
                    timestamps,
                    values,
                    interpolated,
                    ctx.start_ns,
                    ctx.end_ns,
                    ctx.step_ns,
                    open_range,
                    false,
                    agg,
                ))),
                (None, "irate" | "deriv") => {
                    // The stretches with no point: from a step past each
                    // inner point that ends its data to the next inner point.
                    // A next inner point in a later epoch does not carry the
                    // data on.
                    let dead = dead_stretches(&timestamps, next_same.is_some(), step_ns, gap_ns);
                    let producer: Box<dyn Iterator<Item = Point> + 'a> = if call.func.name
                        == "irate"
                    {
                        // Each producer epoch's points apart: the run
                        // before a restart answers for less than a step
                        // past its last point, and the run after it from
                        // its second point. Each is evaluated over its own
                        // span.
                        let parts = epoch_runs(&timestamps, (0, timestamps.len()), &epochs);
                        let next_t = next_same.map(|n| n.0);
                        let switches: Vec<u64> = parts
                            .iter()
                            .map(|&part| epoch_switch(&timestamps, part, next_t, step_ns))
                            .collect();
                        let mut out: Vec<Box<dyn Iterator<Item = Point> + 'a>> = Vec::new();
                        for (m, &(a, b)) in parts.iter().enumerate() {
                            let from = if m == 0 { 0 } else { switches[m] };
                            let last = timestamps[b - 1];
                            let until = match switches.get(m + 1) {
                                Some(&switch) => {
                                    switch.min(last.saturating_add(step_ns)).max(last + 1)
                                }
                                None => u64::MAX,
                            };
                            if from >= until {
                                continue;
                            }
                            let (start_ns, end_ns, points) =
                                query_span(ctx, (from, until - 1), sorted);
                            let irate = ValuesIrate::new(
                                timestamps[a..b].to_vec(),
                                values[a..b].to_vec(),
                                interpolated[a..b].to_vec(),
                                start_ns,
                                end_ns,
                                ctx.step_ns,
                                open_range,
                            );
                            let irate = match points {
                                Some(points) => irate.at_points(points),
                                None => irate,
                            };
                            out.push(Box::new(irate.filter(move |p| p.t >= from && p.t < until)));
                        }
                        Box::new(out.into_iter().flatten())
                    } else {
                        Box::new(
                            ctx.place(
                                GaugeDeriv::new(
                                    timestamps,
                                    values,
                                    ctx.start_ns,
                                    ctx.end_ns,
                                    ctx.step_ns,
                                    open_range,
                                    false,
                                )
                                .with_interpolated(interpolated),
                            ),
                        )
                    };
                    Box::new(producer.filter(move |p| !in_stretches(&dead, p.t)))
                }
                // `rate` and `increase`: each run of inner points between
                // two ends of the data, and each producer epoch's part of
                // it, is a counter of its own. A part holds its last value
                // for less than a step past its last point, the part after
                // a restart answers from its second point
                // ([`epoch_switch`]), and the last run's right edge
                // interpolates to the next inner point, unless that is in a
                // later epoch. `increase` after a restart adds to the
                // part's own increase each earlier part's within the window,
                // as the selector sums each epoch's.
                (None, name) => {
                    let increase = name == "increase";
                    let runs = runs(&timestamps, gap_ns);
                    let count = runs.len();
                    let mut out: Vec<Box<dyn Iterator<Item = Point> + 'a>> = Vec::new();
                    for (k, run) in runs.into_iter().enumerate() {
                        let is_last = k + 1 == count;
                        let parts = epoch_runs(&timestamps, run, &epochs);
                        let next_t = next_same.filter(|_| is_last).map(|n| n.0);
                        let switches: Vec<u64> = parts
                            .iter()
                            .map(|&part| epoch_switch(&timestamps, part, next_t, step_ns))
                            .collect();
                        let earlier: Vec<std::sync::Arc<PartIncrease>> = if increase {
                            parts
                                .iter()
                                .map(|&(i, j)| {
                                    std::sync::Arc::new(PartIncrease::new(
                                        &timestamps[i..j],
                                        &values[i..j],
                                        &interpolated[i..j],
                                    ))
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        for (m, &(i, j)) in parts.iter().enumerate() {
                            let mut ts = timestamps[i..j].to_vec();
                            let mut vs = values[i..j].to_vec();
                            let mut fs = interpolated[i..j].to_vec();
                            let last_part = m + 1 == parts.len();
                            let last = timestamps[j - 1];
                            // The end (exclusive) of the hold past the
                            // part's last point, a step past it at most;
                            // none when its right edge reads the next inner
                            // point.
                            let hold_end = match (switches.get(m + 1), is_last && last_part) {
                                (Some(&switch), _) => Some(
                                    switch
                                        .min(last.saturating_add(step_ns))
                                        .max(last.saturating_add(1)),
                                ),
                                (None, true) => match next_same {
                                    Some((t, v, f)) => {
                                        ts.push(t);
                                        vs.push(v);
                                        fs.push(f);
                                        None
                                    }
                                    None => Some(last.saturating_add(step_ns)),
                                },
                                (None, false) => Some(last.saturating_add(step_ns)),
                            };
                            // A run after the first starts at its first
                            // point; an epoch's part after the first where
                            // it takes over.
                            let from = match (m, k) {
                                (0, 0) => 0,
                                (0, _) => timestamps[i],
                                _ => switches[m],
                            };
                            let to = hold_end.map_or(u64::MAX, |h| h - 1);
                            if from > to {
                                continue;
                            }
                            let rate = subquery_rate(
                                ctx,
                                (ts, vs, fs),
                                (from, to),
                                (range_ns, step_ns),
                                (increase, sorted),
                                hold_end,
                            );
                            // The earlier parts whose increase a window
                            // from this part's start can reach.
                            let before: Vec<std::sync::Arc<PartIncrease>> = earlier
                                [..m.min(earlier.len())]
                                .iter()
                                .filter(|q| q.last().saturating_add(range_ns) > from)
                                .cloned()
                                .collect();
                            if before.is_empty() {
                                out.push(Box::new(rate));
                            } else {
                                let held = hold_end.is_some();
                                out.push(Box::new(rate.map(move |mut p| {
                                    // A held point is the value at the
                                    // part's last point.
                                    let t = if held { p.t.min(last) } else { p.t };
                                    let at = t.saturating_sub(range_ns);
                                    for q in &before {
                                        let (v, flagged) = q.since(at, step_ns);
                                        p.v += v;
                                        p.interpolated |= flagged;
                                    }
                                    p
                                })));
                            }
                        }
                    }
                    Box::new(out.into_iter().flatten())
                }
            };
            LabeledSeries::new(labels, producer)
        })
        .collect();
    // A function of a subquery has no metric name; the plain functions
    // keep theirs, as `rate` does here.
    Ok(Built::Series {
        series: out,
        metric_name: None,
        metric_name_for_error: None,
    })
}

/// What a subquery's inner expression is evaluated with: the expression,
/// the lookback read before its first point, its step, and how a bare
/// counter in it is read.
struct InnerOver<'e> {
    expr: &'e Expr,
    lookback: u64,
    step_ns: u64,
    counter_values: CounterValues,
    /// How far past its last point the inner expression is evaluated, its
    /// points there dropped: a step, or the longest interval of a counter
    /// it names when that is longer, in whole steps. So an evaluation's
    /// last point is what it is in a longer one.
    beyond: u64,
}

/// What [`InnerOver::evaluate`] reads: the source, where each series' first
/// sample past the end is read and within what span, and the process
/// groups.
type InnerSources<'s> = (
    &'s dyn DataSource,
    Option<(&'s dyn DataSource, (u64, u64))>,
    Option<&'s SourceGroups>,
);

impl InnerOver<'_> {
    /// The inner expression's points from `from` to `to`, read from the
    /// lookback before `from`, over `source` and `groups` (with `next`
    /// where each series' first sample past the end is read).
    fn evaluate(
        &self,
        ctx: &Ctx<'_>,
        (source, next, groups): InnerSources<'_>,
        (from, to): (u64, u64),
    ) -> Result<Vec<InnerSeries>, QueryError> {
        let (lookback, step_ns, counter_values) =
            (self.lookback, self.step_ns, self.counter_values);
        if from > to {
            return Ok(Vec::new());
        }
        let beyond = to.saturating_add(self.beyond);
        let inner = Ctx {
            source,
            next_source: next,
            groups,
            recordings: groups.or(ctx.recordings),
            start_ns: from.saturating_sub(lookback),
            end_ns: beyond,
            step_ns,
            rate_mode: RateMode::Grid,
            eval_timestamps: None,
            per_series_rates: ctx.per_series_rates,
            recording_keys: ctx.recording_keys.clone(),
            raw_hold_ns: 0,
            raw_depth: ctx.raw_depth,
            instant: false,
            counter_values,
            query_bounds_ns: ctx.query_bounds_ns,
            hold_intervals: ctx.hold_intervals.clone(),
        };
        let built = build(&inner, self.expr)?;
        let points = match built {
            Built::Series { series, .. } => series
                .into_iter()
                .filter_map(|ls| {
                    let (mut ts, mut vs, mut fs) = (Vec::new(), Vec::new(), Vec::new());
                    let mut past = false;
                    for p in ls.iter.filter(|p| !p.timing && p.t >= from) {
                        if p.t > to {
                            past = true;
                            continue;
                        }
                        ts.push(p.t);
                        vs.push(p.v);
                        fs.push(p.interpolated);
                    }
                    // A series with points only past `to` is not one of
                    // this evaluation's.
                    (!past || !ts.is_empty()).then_some((ls.labels, ts, vs, fs))
                })
                .collect(),
            Built::Materialized { result, name } => materialized_to_series(result)
                .into_iter()
                .map(|ls| {
                    let labels = ls.labels;
                    let rows: Vec<(u64, f64)> = ls.iter.map(|p| (p.t, p.v)).collect();
                    let lone = (source
                        .histogram_interval(&name)
                        .max(source.interval())
                        .max(0.0)
                        * 1e9) as u64;
                    let first = from.div_ceil(step_ns).saturating_mul(step_ns);
                    let (ts, vs) = on_grid(&rows, first, to, step_ns, lone);
                    let fs = vec![false; ts.len()];
                    (labels, ts, vs, fs)
                })
                .collect(),
            Built::Scalar(_) | Built::ScalarAt(_) => {
                return Err(QueryError::Unsupported(
                    "a subquery of a scalar is not supported".to_string(),
                ))
            }
        };
        Ok(points)
    }
}

/// One inner point: its time, value and interpolated flag.
type InnerPoint = (u64, f64, bool);

/// One inner series of a subquery: its labels, and its points' times,
/// values and interpolated flags.
type InnerSeries = (crate::labels::Labels, Vec<u64>, Vec<f64>, Vec<bool>);

/// Each of `series`' first inner point after `after_ns` and within
/// `span_ns` of the last multiple of `step_ns` at or before it, found by
/// evaluating the inner expression (`evaluate(from, to)`, its points from
/// `from` to `to`) once over that span, as far as the selector's `rate`
/// reads a series' next sample ([`next_bounds`]), and matched to `series`
/// by labels. A series with none has `None`, as has every series when the
/// evaluation fails: a later point can only be further on, past the gap a
/// series' data may have before it ends.
///
/// Its cost is one evaluation of the inner expression over at most
/// `span_ns` (less than the range and a step) and, as any evaluation of it,
/// the lookback before that (the range, at least a step and at least a
/// histogram's row interval), every series from there, whatever the length
/// of the recording after it. A subquery nested inside reads on past that
/// by its own lookahead.
fn lookahead(
    ctx: &Ctx<'_>,
    series: &[InnerSeries],
    after_ns: u64,
    step_ns: u64,
    span_ns: u64,
    evaluate: impl FnOnce(u64, u64) -> Result<Vec<InnerSeries>, QueryError>,
) -> Vec<Option<InnerPoint>> {
    let mut found: Vec<Option<InnerPoint>> = vec![None; series.len()];
    let (source, span) = ctx.next_from();
    let Some((_, until)) = next_bounds(source, span, after_ns) else {
        return found;
    };
    let (from, to) = lookahead_window(after_ns, step_ns, span_ns, until);
    if from > to {
        return found;
    }
    let Ok(ahead) = evaluate(from, to) else {
        return found;
    };
    let mut ahead: std::collections::HashMap<_, _> = ahead
        .into_iter()
        .filter_map(|(labels, ts, vs, fs)| {
            Some((labels, (*ts.first()?, *vs.first()?, *fs.first()?)))
        })
        .collect();
    for (slot, (labels, ..)) in found.iter_mut().zip(series) {
        *slot = ahead.remove(labels);
    }
    found
}

/// The inner points [`lookahead`] evaluates, from the first multiple of
/// `step_ns` after `after_ns` to `span_ns` past the last at or before it,
/// or to `until`, the last row it may read, if that is earlier.
fn lookahead_window(after_ns: u64, step_ns: u64, span_ns: u64, until: u64) -> (u64, u64) {
    let last_step = after_ns / step_ns * step_ns;
    let from = last_step.saturating_add(step_ns);
    let to = last_step.saturating_add(span_ns).min(until);
    (from, to)
}

/// The runs of `timestamps` (start and end indices, the end exclusive)
/// between gaps longer than `gap_ns`, each the data of a counter that ends
/// at its last point.
fn runs(timestamps: &[u64], gap_ns: u64) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    for i in 1..timestamps.len() {
        if timestamps[i] - timestamps[i - 1] > gap_ns {
            out.push((start, i));
            start = i;
        }
    }
    if start < timestamps.len() {
        out.push((start, timestamps.len()));
    }
    out
}

/// Where a source's rows of a counter an inner expression names start or
/// stop ([`epoch_starts`]).
enum Edge {
    /// A producer epoch's first rows: each series of the counters the epoch
    /// holds, and its first row in the epoch.
    Start(Vec<(crate::labels::Labels, u64)>),
    /// An epoch's last row of the counters, after which the source has no
    /// row of them within the hold.
    Stop(u64),
}

/// One place where a source's rows start or stop, and the inner series it
/// splits ([`epoch_starts`]).
struct Restart {
    edge: Edge,
    /// The labels of the inner series the source feeds around the edge's
    /// first inner point (see [`epoch_starts`]), each with, for a stop, the
    /// series' first inner point that no longer reads the epoch. `None` when
    /// an evaluation failed: the source then feeds every series, a stop from
    /// just after its last row.
    fed: Option<std::collections::HashMap<crate::labels::Labels, u64>>,
}

/// One producer epoch of one process, as [`epoch_starts`] reads it: the
/// sources holding its rows (copies of one process share an epoch), each
/// with the span of its rows in the epoch, and the span of them all.
struct EpochRows<'s> {
    sources: Vec<(&'s dyn DataSource, u64, u64)>,
    lo: u64,
    hi: u64,
}

/// Whether `expr` adds the values its selectors hold, each of which every
/// series it gives reads: selectors, a `sum_over_time`, `avg_over_time`,
/// `max_over_time`, `min_over_time` or `last_over_time` of one series'
/// values over a subquery, `sum`, `avg` and `count` with no parameter, and
/// `+`, `-`, `*` and `/` between them or with a number. No such series
/// picks one source's value over another's (as `max` or a comparison does)
/// or reads a rate, which can be 0, so with a source left out a series'
/// value is another unless that source's values add nothing (a counter
/// held at 0) or match by chance ([`epoch_starts`]).
fn adds_held_values(expr: &Expr) -> bool {
    match expr {
        Expr::VectorSelector(_) | Expr::NumberLiteral(_) => true,
        Expr::Paren(p) => adds_held_values(&p.expr),
        Expr::Subquery(sq) => adds_held_values(&sq.expr),
        Expr::Call(call) => {
            matches!(
                call.func.name,
                "sum_over_time"
                    | "avg_over_time"
                    | "max_over_time"
                    | "min_over_time"
                    | "last_over_time"
            ) && matches!(call.args.args.as_slice(), [arg] if matches!(&**arg, Expr::Subquery(_)))
                && call.args.args.iter().all(|a| adds_held_values(a))
        }
        Expr::Aggregate(a) => {
            matches!(a.op.to_string().as_str(), "sum" | "avg" | "count")
                && a.param.is_none()
                && adds_held_values(&a.expr)
        }
        Expr::Binary(b) => {
            matches!(b.op.to_string().as_str(), "+" | "-" | "*" | "/")
                && adds_held_values(&b.lhs)
                && adds_held_values(&b.rhs)
        }
        Expr::MatrixSelector(_) | Expr::Unary(_) | Expr::StringLiteral(_) | Expr::Extension(_) => {
            false
        }
    }
}

/// Whether the inner expression `expr` gives each series from the rows of
/// one process alone: only selectors, subqueries and functions of one
/// vector argument (range functions, instant functions, `label_replace`,
/// `label_join`), with no aggregation, no binary operator and no function
/// that makes a series of its own (`absent`, `vector`, `scalar`, `time`,
/// the histogram functions). [`epoch_starts`] then evaluates it over one
/// process group alone to find what a source feeds.
fn one_process_shape(expr: &Expr) -> bool {
    match expr {
        Expr::VectorSelector(_) | Expr::MatrixSelector(_) => true,
        Expr::Paren(p) => one_process_shape(&p.expr),
        Expr::Subquery(s) => one_process_shape(&s.expr),
        Expr::Call(call) => {
            let name = call.func.name;
            if name.starts_with("absent")
                || name.starts_with("histogram_")
                || matches!(name, "vector" | "scalar" | "time" | "pi")
            {
                return false;
            }
            let mut vectors = call
                .args
                .args
                .iter()
                .filter(|a| !matches!(&***a, Expr::NumberLiteral(_) | Expr::StringLiteral(_)));
            vectors
                .next()
                .is_some_and(|v| vectors.next().is_none() && one_process_shape(v))
        }
        Expr::Aggregate(_)
        | Expr::Binary(_)
        | Expr::Unary(_)
        | Expr::NumberLiteral(_)
        | Expr::StringLiteral(_)
        | Expr::Extension(_) => false,
    }
}

/// Where each source's rows of the counters the inner expression names
/// start and stop within `(from, to]`, and the inner series each one
/// splits. `rate`, `irate` and `increase` of a subquery read the inner
/// points of a series on either side of such an edge of a source feeding it
/// apart ([`series_epochs`], [`epoch_runs`]), as the selector reads each
/// producer epoch as a member of its own: so a restart, a source joining
/// and a source leaving add no increase.
///
/// A source's rows start at each producer epoch's first row of the
/// counters: after a restart, and where a source's first epoch begins
/// inside the query (a source that joins). Each series of the counters the
/// epoch holds starts at its own first row, read forward within the epoch
/// in widening spans up to the last inner point: a series with no row by
/// then has no start edge, which past the last inner point splits nothing,
/// so the read does not grow with the epoch. An epoch with a row at or
/// before `from` is left out: its first row precedes every inner point.
/// Whether it has one is read from the epoch's start in widening spans, so
/// an epoch that started long before the query is not read to its end.
///
/// A source's rows stop at an epoch's last row of the counters when the
/// source has no row of them within the hold after it (a step, or the
/// counter's interval when that is longer): before a restart with downtime
/// longer than that, and where a source leaves. Within the hold the next
/// epoch's first row starts the inner points, which read the epoch before
/// up to it. An epoch holding no row of the counters has no edge of its
/// own; the epoch before it stops. Whether a row is the epoch's last is
/// read forward from it in widening spans. Copies of one process are read
/// as one: a copy that ends before the others is no stop.
///
/// A source feeds an inner series at an edge when the series' points
/// within `gap_ns` either side of the edge's first inner point change, or
/// the series is gone, with the source's process group (every source of
/// the producer process, copies included) left out. Two values are one
/// within 1024 units in the last place ([`same_value`]), so a sum added in
/// another order is no change. The parts read alone hold a bare counter's
/// rows as long as the query does, the whole source's longest interval
/// ([`Ctx::hold_intervals`]). A start splits each series it feeds there. A stop
/// splits a series it feeds at the series' first inner point at or after
/// the edge's where the two evaluations agree, the first that no longer
/// reads the stopped epoch, and none that they do not agree on anywhere up
/// to the window's end: there no other source's values go on into the
/// series. So a series of `c` is fed by its own source, one of `sum(c)` or of `sum(c{k="a"}) +
/// sum(c{k="b"})` by every source it sums, one of `c and on() d` by the
/// source of its `c`, one of `x or y` by the sources of the side it is
/// taken from, and one of `label_replace(c, ...)` by its source whatever
/// the labels. A series whose points the source leaves as they are (`max(c)`
/// where another source's is larger) is not split. When an evaluation
/// fails, every series is taken as fed.
///
/// An edge with no inner point of any series on its far side (`reach`, the
/// first inner point and the last, the first past the grid's end included)
/// splits nothing and is left out: a start where every series of the
/// counters the source holds has a row by the first inner point (its other
/// first rows are not read), and a stop after the last. An inner
/// expression of selectors, subqueries and functions of one vector
/// argument ([`one_process_shape`]) gives each series from one process's
/// rows, so a stop splits none of them (the series ends, or its own
/// expression holds the last values) and is left out too. So is a stop at
/// or after every source's last row when the inner expression adds the
/// values its selectors hold ([`adds_held_values`]) and every selector
/// reads each source back equally far ([`selector_reaches`]): an inner
/// point after it reads only rows held from before it, the stopped
/// source's as long as any, so no point of a series agrees without the
/// source unless the source's values add nothing there (a counter held at
/// 0), where the series is not split. So the end of every source's rows
/// together (a query over a whole recording) costs no evaluation for such
/// an expression. Any other (one that reads a source back further than
/// another, picks one source's value over another's as `max` does, or
/// reads a rate) is evaluated there.
///
/// The inner expression is evaluated again only around the edges: over
/// `gap_ns` either side of each edge's first inner point (after a stop,
/// [`held_reach`] further, so the window reaches where the stopped epoch's
/// values drop out), windows of one process group that come within a
/// lookback of each other read as one, each from the lookback before it
/// (the members read without recording rows for the query's conflicts). An
/// inner expression of [`one_process_shape`] is evaluated over each process
/// group with an edge alone, once per window: a series is fed when that
/// evaluation has points for it near the edge. Any other is evaluated over
/// every source and over every source but the group, both over each of the
/// group's windows, so the two compare over one span. For an aggregation or
/// a binary operator, the work is then about `G × (2S − 1)` source-windows,
/// `G` the process groups with an edge in the query and `S` the sources,
/// each window `2 × gap_ns` (and a stop's [`held_reach`] more) and a
/// lookback per edge; there is no bound on it. A `rate`, `irate` or
/// `increase` of a subquery nested in the inner expression does the same
/// within each of these evaluations.
fn epoch_starts(
    ctx: &Ctx<'_>,
    over: &InnerOver<'_>,
    (from, to): (u64, u64),
    gap_ns: u64,
    reach: (u64, u64),
) -> Vec<Restart> {
    let (first_point, last_point) = reach;
    let Some(groups) = ctx.recordings else {
        return Vec::new();
    };
    let names = metric_names(over.expr);
    let filter = crate::labels::Labels::default();
    let step_ns = over.step_ns;
    // Each series' rows of `names` in `source` within `[lo, hi]`, with
    // its counter's name.
    type Rows<'n> = Vec<(&'n str, crate::labels::Labels, Vec<u64>)>;
    let rows = |source: &dyn DataSource, lo: u64, hi: u64| -> Rows<'_> {
        if lo > hi {
            return Vec::new();
        }
        names
            .iter()
            .filter_map(|name| Some((name.as_str(), source.counters(name, &filter, lo, hi)?)))
            .flat_map(|(name, c)| c.series.into_iter().map(move |c| (name, c)))
            .map(|(name, c)| {
                let ts: Vec<u64> = c
                    .timestamps
                    .into_iter()
                    .filter(|t| (lo..=hi).contains(t))
                    .collect();
                (name, c.labels, ts)
            })
            .filter(|(.., ts)| !ts.is_empty())
            .collect()
    };
    let strip = |l: &std::collections::BTreeMap<String, String>| {
        let mut l = l.clone();
        l.remove("__name__");
        l
    };
    // The earliest and latest row of `epoch` in `[lo, hi]`.
    let bounds = |epoch: &EpochRows<'_>, lo: u64, hi: u64| -> Option<(u64, u64)> {
        epoch
            .sources
            .iter()
            .flat_map(|&(source, a, b)| rows(source, lo.max(a), hi.min(b)))
            .flat_map(|(.., ts)| [ts[0], ts[ts.len() - 1]])
            .fold(None, |acc: Option<(u64, u64)>, t| {
                Some(acc.map_or((t, t), |(a, b)| (a.min(t), b.max(t))))
            })
    };
    // The earliest row of `epoch` in `[lo, hi]`, read from `lo` forward in
    // spans of a step (at least a second) at first, four times wider each
    // time.
    let first_forward = |epoch: &EpochRows<'_>, lo: u64, hi: u64| -> Option<u64> {
        let mut span = step_ns.max(1_000_000_000);
        let mut a = lo;
        while a <= hi {
            let b = a.saturating_add(span).min(hi);
            if let Some((first, _)) = bounds(epoch, a, b) {
                return Some(first);
            }
            if b == hi {
                break;
            }
            a = b + 1;
            span = span.saturating_mul(4);
        }
        None
    };
    // The latest row of `epoch` in `[lo, hi]`, read from `hi` back in
    // widening spans.
    let last_back = |epoch: &EpochRows<'_>, lo: u64, hi: u64| -> Option<u64> {
        let mut span = step_ns.max(1_000_000_000);
        let mut b = hi;
        while lo <= b {
            let a = b.saturating_sub(span).max(lo);
            if let Some((_, last)) = bounds(epoch, a, b) {
                return Some(last);
            }
            if a == lo {
                break;
            }
            b = a - 1;
            span = span.saturating_mul(4);
        }
        None
    };
    // Each series' first row of `epoch` in `[lo, hi]`, read forward in
    // widening spans (as [`first_forward`]) until every series of the
    // counters the epoch's sources hold has one, or `hi` or the epoch's
    // rows end; each series of the counters with no row by then is listed
    // at `u64::MAX`, which is no edge.
    let firsts_forward =
        |epoch: &EpochRows<'_>, lo: u64, hi: u64| -> Vec<(crate::labels::Labels, u64)> {
            type Key<'n> = (&'n str, std::collections::BTreeMap<String, String>);
            let wanted: std::collections::HashSet<Key<'_>> = epoch
                .sources
                .iter()
                .flat_map(|&(source, ..)| {
                    names.iter().flat_map(move |n| {
                        source
                            .counter_labels(n)
                            .into_iter()
                            .map(move |l| (n.as_str(), strip(&l)))
                    })
                })
                .collect();
            let mut seen: std::collections::HashSet<Key<'_>> = Default::default();
            let mut firsts: std::collections::HashMap<crate::labels::Labels, u64> =
                Default::default();
            let mut span = step_ns.max(1_000_000_000);
            let hi = hi.min(epoch.hi);
            let mut a = lo;
            while a <= hi {
                let b = a.saturating_add(span).min(hi);
                for &(source, sa, sb) in &epoch.sources {
                    for (name, labels, ts) in rows(source, a.max(sa), b.min(sb)) {
                        seen.insert((name, strip(&labels.inner)));
                        let first = firsts.entry(labels).or_insert(ts[0]);
                        *first = (*first).min(ts[0]);
                    }
                }
                if b == hi || wanted.is_subset(&seen) {
                    break;
                }
                a = b + 1;
                span = span.saturating_mul(4);
            }
            let unseen = wanted.difference(&seen).map(|(_, inner)| {
                (
                    crate::labels::Labels {
                        inner: inner.clone(),
                    },
                    u64::MAX,
                )
            });
            firsts.into_iter().chain(unseen).collect()
        };
    // `[lo, hi]` within `source`'s rows; `None` where it holds none there.
    let clip = |source: &dyn DataSource, lo: u64, hi: u64| -> Option<(u64, u64)> {
        let (first, last) = source.time_range()?;
        let (lo, hi) = (lo.max(first), hi.min(last));
        (lo <= hi).then_some((lo, hi))
    };
    // Whether each series comes from one process's rows alone.
    let group_only = one_process_shape(over.expr);
    // How long after a source's last row an inner point may still read it.
    let hold_of_all = counter_hold(&[ctx.source], &names, step_ns);
    let held_for = held_reach(over.expr, step_ns, hold_of_all);
    // Each edge: its process group's index among the parts, the edge, its
    // first inner point, and the window its evaluations cover.
    let mut found: Vec<(usize, Edge, u64, (u64, u64))> = Vec::new();
    // Each part's latest row of the counters, `u64::MAX` when it has one
    // past `to`.
    let mut latests: Vec<u64> = Vec::new();
    for (index, part) in groups.parts.iter().enumerate() {
        let holds = |source: &dyn DataSource| {
            let held = source.counter_names();
            names.iter().any(|n| held.iter().any(|h| h == n))
        };
        // The part's epochs, in order, each with the sources holding it.
        let mut epochs: Vec<EpochRows<'_>> = Vec::new();
        let hold = match part {
            per_source::Part::Single(source) => {
                if !holds(source.as_ref()) {
                    continue;
                }
                let Some((lo, hi)) = clip(source.as_ref(), 0, u64::MAX) else {
                    continue;
                };
                epochs.push(EpochRows {
                    sources: vec![(source.as_ref(), lo, hi)],
                    lo,
                    hi,
                });
                counter_hold(&[source.as_ref()], &names, step_ns)
            }
            per_source::Part::Group(members) => {
                // Each member holding the counters, with the span of its
                // rows.
                let holding: Vec<(&per_source::Member, u64, u64)> = members
                    .iter()
                    .filter(|m| holds(m.raw.as_ref()))
                    .filter_map(|m| clip(m.raw.as_ref(), m.lo, m.hi).map(|(lo, hi)| (m, lo, hi)))
                    .collect();
                if holding.is_empty() {
                    continue;
                }
                let mut keys: Vec<(u64, Option<&str>)> = Vec::new();
                for &(m, lo, _) in &holding {
                    let key = m.epoch.as_deref();
                    match keys.iter_mut().find(|(_, k)| *k == key) {
                        Some(entry) => entry.0 = entry.0.min(lo),
                        None => keys.push((lo, key)),
                    }
                }
                keys.sort_unstable();
                for (_, key) in keys {
                    let of: Vec<(&per_source::Member, u64, u64)> = holding
                        .iter()
                        .copied()
                        .filter(|(m, ..)| m.epoch.as_deref() == key)
                        .collect();
                    epochs.push(EpochRows {
                        sources: of
                            .iter()
                            .map(|&(m, lo, hi)| (m.raw.as_ref(), lo, hi))
                            .collect(),
                        lo: of.iter().map(|&(_, lo, _)| lo).min().expect("one member"),
                        hi: of.iter().map(|&(.., hi)| hi).max().expect("one member"),
                    });
                }
                let sources: Vec<&dyn DataSource> =
                    holding.iter().map(|(m, ..)| m.raw.as_ref()).collect();
                counter_hold(&sources, &names, step_ns)
            }
        };
        let mut latest = 0;
        for (k, epoch) in epochs.iter().enumerate() {
            if epoch.hi < from {
                continue;
            }
            if epoch.lo > to {
                latest = u64::MAX;
                continue;
            }
            // Its first rows, unless it has one at or before `from`, or each
            // series has one by every series' first inner point. Each
            // series' first row is read forward within the epoch, wherever
            // it is, so it does not depend on the query's end.
            let before =
                epoch.lo <= from && first_forward(epoch, epoch.lo, from.min(epoch.hi)).is_some();
            let read_from = epoch.lo.max(from);
            let first = match before {
                true => None,
                false => first_forward(epoch, read_from, epoch.hi.min(to)),
            };
            // Every series of the counters the epoch's sources hold, when each
            // has a row by the first inner point: then each splits at or
            // before every series' first inner point, which is nothing.
            let by_first_point = |first: u64| {
                if first > first_point {
                    return false;
                }
                let seen: std::collections::HashSet<_> = epoch
                    .sources
                    .iter()
                    .flat_map(|&(source, a, b)| rows(source, read_from.max(a), b.min(first_point)))
                    .map(|(_, labels, _)| strip(&labels.inner))
                    .collect();
                epoch.sources.iter().all(|&(source, ..)| {
                    names
                        .iter()
                        .flat_map(|n| source.counter_labels(n))
                        .all(|l| seen.contains(&strip(&l)))
                })
            };
            if let Some(first) = first {
                let at = first.div_ceil(step_ns).saturating_mul(step_ns);
                if !by_first_point(first) {
                    let firsts = firsts_forward(epoch, read_from, last_point);
                    let window = (at.saturating_sub(gap_ns), at.saturating_add(gap_ns));
                    found.push((index, Edge::Start(firsts), at, window));
                }
            }
            // Its last row, when no row of the source follows within the
            // hold.
            let last = last_back(epoch, read_from, epoch.hi.min(to));
            let after = last.unwrap_or(to).saturating_add(1);
            if after <= epoch.hi && first_forward(epoch, after, epoch.hi).is_some() {
                latest = u64::MAX;
                continue;
            }
            let Some(last) = last else {
                continue;
            };
            latest = latest.max(last);
            let until = last.saturating_add(hold);
            if epochs[k + 1..]
                .iter()
                .any(|next| bounds(next, after, until).is_some())
            {
                continue;
            }
            // A series of one source alone ends, or is held by its own
            // expression, where its source stops: nothing else reads on into
            // it, so there is nothing to split.
            let at = (last / step_ns).saturating_add(1).saturating_mul(step_ns);
            if last_point >= at && !group_only {
                let window = (
                    at.saturating_sub(gap_ns),
                    at.saturating_add(gap_ns).saturating_add(held_for),
                );
                found.push((index, Edge::Stop(last), at, window));
            }
        }
        latests.push(latest);
    }
    // A stop at or after every source's last row splits nothing when the
    // inner expression adds the values its selectors hold
    // ([`adds_held_values`]) and every selector reads each source back
    // equally far ([`selector_reaches`]): each inner point after it reads
    // rows held from before it, the stopped source's as long as any
    // other's, so the evaluation without the source agrees at none of a
    // series' points unless the source's values add nothing there.
    let latest = latests.into_iter().max().unwrap_or(0);
    let mut reaches = Vec::new();
    selector_reaches(over.expr, step_ns, (0, hold_of_all), &mut reaches);
    let alike = reaches.windows(2).all(|w| w[0] == w[1]);
    if adds_held_values(over.expr) && alike {
        found.retain(|(_, edge, ..)| !matches!(edge, Edge::Stop(last) if *last >= latest));
    }
    if found.is_empty() {
        return Vec::new();
    }
    let merge = |spans: Vec<(u64, u64)>| merge_windows(spans, over.lookback);
    // Each group's windows.
    let mut indices: Vec<usize> = found.iter().map(|(i, ..)| *i).collect();
    indices.sort_unstable();
    indices.dedup();
    let windows: Vec<(usize, Vec<(u64, u64)>)> = indices
        .iter()
        .map(|&i| {
            let spans = found
                .iter()
                .filter(|(j, ..)| *j == i)
                .map(|(.., window)| *window)
                .collect();
            (i, merge(spans))
        })
        .collect();
    // The parts `keep` keeps, their members read without recording their
    // rows for the conflicts the query reports.
    let read = |keep: &dyn Fn(usize) -> bool| SourceGroups {
        parts: groups
            .parts
            .iter()
            .enumerate()
            .filter(|(k, _)| keep(*k))
            .map(|(_, part)| match part {
                per_source::Part::Single(source) => {
                    per_source::Part::Single(std::sync::Arc::clone(source))
                }
                per_source::Part::Group(members) => per_source::Part::Group(
                    members
                        .iter()
                        .map(|o| per_source::Member {
                            source: o.raw.clone(),
                            ..o.clone()
                        })
                        .collect(),
                ),
            })
            .collect(),
        conflicts: Default::default(),
        wholes: groups
            .wholes
            .iter()
            .enumerate()
            .filter(|(k, _)| keep(*k))
            .map(|(_, w)| std::sync::Arc::clone(w))
            .collect(),
        partial: true,
    };
    // Each series' points over `span`, by labels.
    type Points = std::collections::HashMap<crate::labels::Labels, Vec<(u64, u64)>>;
    // A part read alone holds a bare counter's rows as the main evaluation
    // does, which reads it from every source as one.
    let held_as = Ctx {
        hold_intervals: Some(ctx.hold_intervals.clone().unwrap_or_else(|| {
            names
                .iter()
                .map(|name| (name.clone(), ctx.source.counter_interval(name)))
                .collect()
        })),
        ..ctx.clone()
    };
    let points = |groups: &SourceGroups, span: (u64, u64)| -> Option<Points> {
        let series = over
            .evaluate(&held_as, (ctx.source, None, Some(groups)), span)
            .ok()?;
        Some(
            series
                .into_iter()
                .map(|(labels, ts, vs, _)| {
                    let pts = ts
                        .into_iter()
                        .zip(vs)
                        .map(|(t, v)| (t, if v.is_nan() { f64::NAN } else { v }.to_bits()))
                        .collect();
                    (labels, pts)
                })
                .collect(),
        )
    };
    // The points of `pts` within `gap_ns` either side of `at`.
    let around = |pts: &[(u64, u64)], at: u64| -> std::ops::Range<usize> {
        let a = pts.partition_point(|(t, _)| *t < at.saturating_sub(gap_ns));
        let b = pts.partition_point(|(t, _)| *t <= at.saturating_add(gap_ns));
        a..b.max(a)
    };
    let list_of = |index: usize| -> &[(u64, u64)] {
        &windows
            .iter()
            .find(|(i, _)| *i == index)
            .expect("every edge's group has windows")
            .1
    };
    type Evaluated = std::collections::HashMap<(usize, (u64, u64)), Option<Points>>;
    let mut out = Vec::with_capacity(found.len());
    if group_only {
        // Each group's own series, over each of its windows.
        let mut alone: Evaluated = Default::default();
        for (index, edge, at, _) in found {
            let window = window_at(list_of(index), at);
            let only = alone
                .entry((index, window))
                .or_insert_with(|| points(&read(&|k| k == index), window));
            let fed = only.as_ref().map(|only| {
                only.iter()
                    .filter(|(_, pts)| !around(pts, at).is_empty())
                    .map(|(labels, _)| (labels.clone(), at))
                    .collect()
            });
            out.push(Restart { edge, fed });
        }
        return out;
    }
    // Every source, and every source but the group, over each of the
    // group's windows: two evaluations over one span, so a series the group
    // does not feed compares equal.
    let everything = read(&|_| true);
    let mut all: std::collections::HashMap<(u64, u64), Option<Points>> = Default::default();
    let mut rest: Evaluated = Default::default();
    for (index, edge, at, _) in found {
        let window = window_at(list_of(index), at);
        let all = all
            .entry(window)
            .or_insert_with(|| points(&everything, window));
        let rest = rest
            .entry((index, window))
            .or_insert_with(|| points(&read(&|k| k != index), window));
        let stop = matches!(edge, Edge::Stop(_));
        let fed = match (all.as_ref(), rest.as_ref()) {
            (Some(all), Some(rest)) => Some(
                all.iter()
                    .filter_map(|(labels, pts)| {
                        let near = &pts[around(pts, at)];
                        let other = rest.get(labels).map(Vec::as_slice);
                        let changed = !near.is_empty()
                            && other.is_none_or(|o| !same_points(&o[around(o, at)], near));
                        if !changed {
                            return None;
                        }
                        if !stop {
                            return Some((labels.clone(), at));
                        }
                        // A stop: the series' first inner point at or after
                        // the edge's that no longer reads the epoch, where
                        // the two evaluations agree. With none, the epoch's
                        // part runs on to the series' end.
                        let other = other?;
                        pts[pts.partition_point(|(t, _)| *t < at)..]
                            .iter()
                            .find(|(t, v)| {
                                other
                                    .binary_search_by_key(t, |(u, _)| *u)
                                    .is_ok_and(|k| same_value(other[k].1, *v))
                            })
                            .map(|(t, _)| (labels.clone(), *t))
                    })
                    .collect(),
            ),
            _ => None,
        };
        out.push(Restart { edge, fed });
    }
    out
}

/// Whether two inner values, as bits, are one value: the same bits, or
/// within 1024 units in the last place of the larger, so a sum whose terms
/// a query adds in another order (its parts listed in another order) is
/// the same value. A term that small is no contribution.
fn same_value(a: u64, b: u64) -> bool {
    let (x, y) = (f64::from_bits(a), f64::from_bits(b));
    a == b || (x - y).abs() <= 1024.0 * f64::EPSILON * x.abs().max(y.abs())
}

/// Whether two runs of inner points (time and value as bits) are the same
/// point by point ([`same_value`]).
fn same_points(a: &[(u64, u64)], b: &[(u64, u64)]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((s, x), (t, y))| s == t && same_value(*x, *y))
}

/// `windows` in order, those within `lookback` of each other merged into
/// one.
fn merge_windows(mut windows: Vec<(u64, u64)>, lookback: u64) -> Vec<(u64, u64)> {
    windows.sort_unstable();
    let mut list: Vec<(u64, u64)> = Vec::new();
    for window in windows {
        match list.last_mut() {
            Some(last) if window.0 <= last.1.saturating_add(lookback) => {
                last.1 = last.1.max(window.1)
            }
            _ => list.push(window),
        }
    }
    list
}

/// How long after a row an inner point of `expr`, on a grid of `step_ns`,
/// may still read it: the ranges of the matrix selectors and subqueries
/// on the way to it (with a matrix selector's `offset`) and, at a bare
/// selector, its staleness, `hold` or the subquery's step.
fn held_reach(expr: &Expr, step_ns: u64, hold: u64) -> u64 {
    match expr {
        Expr::VectorSelector(_) => hold.max(step_ns),
        Expr::MatrixSelector(m) => {
            let offset = match &m.vs.offset {
                Some(parser::Offset::Pos(d)) => d.as_nanos() as u64,
                _ => 0,
            };
            (m.range.as_nanos() as u64).saturating_add(offset)
        }
        Expr::Subquery(sq) => {
            let step = sq.step.map_or(step_ns, |s| s.as_nanos() as u64).max(1);
            (sq.range.as_nanos() as u64).saturating_add(held_reach(&sq.expr, step, hold))
        }
        Expr::Call(call) => call
            .args
            .args
            .iter()
            .map(|a| held_reach(a, step_ns, hold))
            .max()
            .unwrap_or(0),
        Expr::Aggregate(a) => held_reach(&a.expr, step_ns, hold),
        Expr::Unary(u) => held_reach(&u.expr, step_ns, hold),
        Expr::Binary(b) => held_reach(&b.lhs, step_ns, hold).max(held_reach(&b.rhs, step_ns, hold)),
        Expr::Paren(p) => held_reach(&p.expr, step_ns, hold),
        Expr::NumberLiteral(_) | Expr::StringLiteral(_) | Expr::Extension(_) => 0,
    }
}

/// How long after a row each selector of `expr` may still read it, in the
/// order of the selectors, added to `out`: [`held_reach`] along the path to
/// that selector alone, `reach` the part of it above `expr`, and `hold` a
/// bare counter's hold.
fn selector_reaches(expr: &Expr, step_ns: u64, (reach, hold): (u64, u64), out: &mut Vec<u64>) {
    match expr {
        Expr::VectorSelector(_) | Expr::MatrixSelector(_) => {
            out.push(reach.saturating_add(held_reach(expr, step_ns, hold)))
        }
        Expr::Subquery(sq) => {
            let step = sq.step.map_or(step_ns, |s| s.as_nanos() as u64).max(1);
            let reach = reach.saturating_add(sq.range.as_nanos() as u64);
            selector_reaches(&sq.expr, step, (reach, hold), out)
        }
        Expr::Call(call) => {
            for a in &call.args.args {
                selector_reaches(a, step_ns, (reach, hold), out);
            }
        }
        Expr::Aggregate(a) => selector_reaches(&a.expr, step_ns, (reach, hold), out),
        Expr::Unary(u) => selector_reaches(&u.expr, step_ns, (reach, hold), out),
        Expr::Binary(b) => {
            selector_reaches(&b.lhs, step_ns, (reach, hold), out);
            selector_reaches(&b.rhs, step_ns, (reach, hold), out);
        }
        Expr::Paren(p) => selector_reaches(&p.expr, step_ns, (reach, hold), out),
        Expr::NumberLiteral(_) | Expr::StringLiteral(_) | Expr::Extension(_) => {}
    }
}

/// The window of `windows` ([`merge_windows`] of a list holding `at`) that
/// holds `at`.
fn window_at(windows: &[(u64, u64)], at: u64) -> (u64, u64) {
    windows[windows.partition_point(|(_, b)| *b < at)]
}

/// The hold of a bare counter of `names` inside a subquery of step
/// `step_ns` read from `sources` ([`build_counter_values`]): the step, or the
/// longest of the counters' intervals when that is longer.
fn counter_hold(sources: &[&dyn DataSource], names: &[String], step_ns: u64) -> u64 {
    sources
        .iter()
        .flat_map(|s| names.iter().map(move |n| s.counter_interval(n)))
        .map(|i| (i.max(0.0) * 1e9) as u64)
        .fold(step_ns, u64::max)
}

/// Where the edges of [`epoch_starts`] of the sources feeding an inner
/// series labelled `labels` take effect, in order: for each start, the first
/// row in the epoch of the counter series that agree with `labels` on every
/// label both carry, or of every one when none does (a label
/// `label_replace` rewrote, or a series an aggregation or a binary
/// operation takes from several), none when those have no row by the last
/// inner point; for each stop, the series' first inner point that no
/// longer reads the epoch ([`Restart::fed`]), or just after the epoch's
/// last row when the evaluation failed, which is then taken as feeding
/// every series.
fn series_epochs(restarts: &[Restart], labels: &crate::labels::Labels) -> Vec<u64> {
    let agrees = |held: &crate::labels::Labels| {
        labels
            .inner
            .iter()
            .all(|(k, v)| k == "__name__" || held.inner.get(k).is_none_or(|h| h == v))
    };
    let mut out: Vec<u64> = restarts
        .iter()
        .filter(|r| r.fed.as_ref().is_none_or(|fed| fed.contains_key(labels)))
        .filter_map(|r| match &r.edge {
            Edge::Start(rows) => rows
                .iter()
                .filter(|(held, _)| agrees(held))
                .map(|(_, first)| *first)
                .min()
                .or_else(|| rows.iter().map(|(_, first)| *first).min())
                .filter(|first| *first < u64::MAX),
            Edge::Stop(last) => Some(match &r.fed {
                Some(fed) => fed[labels],
                None => last.saturating_add(1),
            }),
        })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// The run `[i, j)` of `timestamps` split at each of `epochs` (in order)
/// inside it, each where a source's rows start or stop
/// ([`series_epochs`]): a part starts at the first point at or after one
/// that is after the run's first point. An inner point before an epoch's
/// first row reads the epoch before, even after the epoch's `from_ts`,
/// unless that epoch's rows stopped before it.
fn epoch_runs(timestamps: &[u64], (i, j): (usize, usize), epochs: &[u64]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = i;
    if i < j {
        let lo = epochs.partition_point(|e| *e <= timestamps[i]);
        for &e in &epochs[lo..] {
            let k = i + timestamps[i..j].partition_point(|t| *t < e);
            if k >= j {
                break;
            }
            if k > start {
                out.push((start, k));
                start = k;
            }
        }
    }
    if start < j {
        out.push((start, j));
    }
    out
}

/// Where the epoch run `[a, b)` of `timestamps` takes over from the run
/// before it: at its second point, the first at which it has a value of
/// its own, or a step past its first when it has one (`next`, the series'
/// first inner point past the grid, standing in for a run that ends the
/// series). The run before answers the query's points before it, for less
/// than a step past its last point.
fn epoch_switch(
    timestamps: &[u64],
    (a, b): (usize, usize),
    next: Option<u64>,
    step_ns: u64,
) -> u64 {
    match (b - a >= 2, next) {
        (true, _) => timestamps[a + 1],
        (false, Some(n)) if b == timestamps.len() => n,
        _ => timestamps[a].saturating_add(step_ns),
    }
}

/// The stretches of time (from, to, both included) where a function of a
/// subquery gives no point: from a step past each inner point that ends
/// its series' data (one followed by a gap longer than `gap_ns`, or the
/// last, unless `next` says the data goes on) to before the next.
fn dead_stretches(timestamps: &[u64], next: bool, step_ns: u64, gap_ns: u64) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = timestamps
        .windows(2)
        .filter(|w| w[1] - w[0] > gap_ns)
        .map(|w| (w[0].saturating_add(step_ns), w[1] - 1))
        .collect();
    if let (false, Some(last)) = (next, timestamps.last()) {
        out.push((last.saturating_add(step_ns), u64::MAX));
    }
    out
}

/// Whether `t` is in one of `stretches`, which are in order.
fn in_stretches(stretches: &[(u64, u64)], t: u64) -> bool {
    let k = stretches.partition_point(|s| s.1 < t);
    stretches.get(k).is_some_and(|s| s.0 <= t)
}

/// The query's points from `from` to `to` (both included), so a part of a
/// series is not evaluated over the whole query: the grid's first point at
/// or after `from` and its end or `to`, whichever is first (a start past the
/// end where there is none), and explicit timestamps those from `from` to
/// `to` when they are in order (`sorted`), else all of them, for the caller
/// to filter.
fn query_span(
    ctx: &Ctx<'_>,
    (from, to): (u64, u64),
    sorted: bool,
) -> (u64, u64, Option<std::sync::Arc<[u64]>>) {
    let step = ctx.step_ns;
    let (start_ns, end_ns) = match &ctx.eval_timestamps {
        None if step > 0 && from > ctx.start_ns => {
            let k = (from - ctx.start_ns).div_ceil(step);
            let start = ctx.start_ns.saturating_add(k.saturating_mul(step));
            (start, ctx.end_ns.min(to))
        }
        None => (ctx.start_ns, ctx.end_ns.min(to)),
        Some(_) => (ctx.start_ns, ctx.end_ns),
    };
    let points = ctx.eval_timestamps.as_ref().map(|points| {
        if sorted {
            let lo = points.partition_point(|t| *t < from);
            let hi = points.partition_point(|t| *t <= to);
            std::sync::Arc::from(&points[lo..hi.max(lo)])
        } else {
            points.clone()
        }
    });
    (start_ns, end_ns, points)
}

/// One producer epoch's part of a run of a subquery's inner points, for
/// `increase` after a restart: the reset-adjusted increase from its first
/// point to each, and which points are interpolated.
struct PartIncrease {
    timestamps: Vec<u64>,
    cumulative: Vec<f64>,
    interpolated: Vec<bool>,
}

impl PartIncrease {
    fn new(timestamps: &[u64], values: &[f64], interpolated: &[bool]) -> Self {
        let mut cumulative = Vec::with_capacity(values.len());
        let mut sum = 0.0;
        for (k, v) in values.iter().enumerate() {
            if k > 0 {
                sum += super::rate::counter_increase(
                    crate::types::CounterValue::Float(values[k - 1]),
                    crate::types::CounterValue::Float(*v),
                );
            }
            cumulative.push(sum);
        }
        Self {
            timestamps: timestamps.to_vec(),
            cumulative,
            interpolated: interpolated.to_vec(),
        }
    }

    fn last(&self) -> u64 {
        self.timestamps.last().copied().unwrap_or(0)
    }

    /// The part's increase from `from` to its last point, as a window
    /// `[from, …]` reads it ([`range_start`]): interpolated at `from` from
    /// a point no more than `reach_ns` before it, else from the first point
    /// after it; nothing when that is the last point or there is none. And
    /// whether a point that reads is interpolated.
    ///
    /// [`range_start`]: super::rate::range_start
    fn since(&self, from: u64, reach_ns: u64) -> (f64, bool) {
        let ts = &self.timestamps;
        let Some(&last) = ts.last() else {
            return (0.0, false);
        };
        if from >= last {
            return (0.0, false);
        }
        let i = ts.partition_point(|t| *t <= from);
        let (start, lo) = match i.checked_sub(1) {
            Some(k) if from - ts[k] <= reach_ns => {
                let frac = (from - ts[k]) as f64 / (ts[k + 1] - ts[k]) as f64;
                let c = self.cumulative[k];
                (c + (self.cumulative[k + 1] - c) * frac, k)
            }
            _ => (self.cumulative[i], i),
        };
        let end = self.cumulative[ts.len() - 1];
        (end - start, self.interpolated[lo..].iter().any(|f| *f))
    }
}

/// `rate` (or `increase`) of a subquery's inner points of one series
/// (times, values, interpolated flags) over `range_ns`, the points
/// `step_ns` apart: the selector's producer ([`CounterGridRate`]) over the
/// points as a float counter's samples with no acquisition windows, so no
/// band, each window starting where [`range_start`] says with a reach of
/// one step.
///
/// Only the query's points from `from` to `to` (both included) are given.
///
/// With `hold_end` (the series' data ends at its last inner point, or a
/// source's rows start or stop after it), a point after the last inner point and
/// before `hold_end` holds the value at it, the rate over
/// `[last − range, last]`; from `hold_end` there is none. That is a step
/// past the last inner point, or where the part after the edge takes over
/// ([`epoch_switch`]) if that is sooner.
/// Without `hold_end`, the last point is the series' first inner point past the
/// grid's end; the right edge reads it and no query point is after it. This
/// only skips computing the held value. The selector's producer's own hold
/// past the last sample depends on the query's end, so it is not used.
///
/// A point is interpolated where an inner point its value reads is: one in
/// `[t − range, t]`, the last before `t − range` when it is within a step
/// (the left edge interpolates from it), and the first after `t` (the right
/// edge interpolates to it). A held point is interpolated where the point
/// at the last inner point is.
///
/// [`range_start`]: super::range_start
fn subquery_rate<'a>(
    ctx: &Ctx<'a>,
    (timestamps, values, interpolated): (Vec<u64>, Vec<f64>, Vec<bool>),
    (from, to): (u64, u64),
    (range_ns, step_ns): (u64, u64),
    (increase, sorted): (bool, bool),
    hold_end: Option<u64>,
) -> impl Iterator<Item = Point> + 'a {
    // The times of the interpolated inner points.
    let flagged: Vec<u64> = timestamps
        .iter()
        .zip(&interpolated)
        .filter(|(_, f)| **f)
        .map(|(t, _)| *t)
        .collect();
    let times = timestamps.clone();
    // Whether the value at `t` reads an interpolated inner point.
    let reads_flagged = move |t: u64| -> bool {
        let from = t.saturating_sub(range_ns);
        let i = times.partition_point(|s| *s <= from);
        let lo = match i.checked_sub(1).map(|k| times[k]) {
            Some(s) if from - s <= step_ns => s,
            _ => from,
        };
        let hi = times
            .get(times.partition_point(|s| *s < t))
            .copied()
            .unwrap_or(t);
        let k = flagged.partition_point(|f| *f < lo);
        flagged.get(k).is_some_and(|f| *f <= hi)
    };
    let last = timestamps.last().copied().unwrap_or(0);
    let producer = |timestamps: Vec<u64>, values: Vec<f64>, start_ns, end_ns, step| {
        let samples: super::rate::Samples<'a> =
            Box::new(timestamps.into_iter().zip(values).map(|(ts, v)| {
                crate::types::CounterSample {
                    ts,
                    value: crate::types::CounterValue::Float(v),
                    window: None,
                }
            }));
        let rate = CounterGridRate::from_stream(samples, false, start_ns, end_ns, step, range_ns)
            .over_range(step_ns);
        if increase {
            rate.over_increase()
        } else {
            rate
        }
    };
    // The value at the last inner point, held until `hold_end`.
    let held = hold_end
        .and_then(|_| {
            producer(timestamps.clone(), values.clone(), last, last, 1)
                .at_points(std::sync::Arc::from([last]))
                .next()
        })
        .map(|mut p| {
            p.interpolated |= reads_flagged(last);
            p
        });
    let hold_end = hold_end.unwrap_or(last);
    let in_hold = move |t: u64| t > last && t < hold_end;
    let query_step = ctx.step_ns;
    let (start_ns, end_ns, points) = query_span(ctx, (from, to), sorted);
    // The query's points in the hold, in the order the producer gives them.
    let hold_points: Vec<u64> = match (&held, &points) {
        (None, _) => Vec::new(),
        (Some(_), Some(points)) => {
            let mut out: Vec<u64> = Vec::new();
            for &t in points.iter() {
                if t >= start_ns && t <= end_ns && in_hold(t) && out.last().is_none_or(|p| *p < t) {
                    out.push(t);
                }
            }
            out
        }
        (Some(_), None) => {
            let mut out = Vec::new();
            let mut t = start_ns;
            while t <= end_ns && t < hold_end {
                if in_hold(t) {
                    out.push(t);
                }
                match t.checked_add(query_step) {
                    Some(next) if query_step > 0 => t = next,
                    _ => break,
                }
            }
            out
        }
    };
    let rate = producer(timestamps, values, start_ns, end_ns, query_step);
    let rate = match points {
        Some(points) => rate.at_points(points),
        None => rate,
    };
    let held = hold_points.into_iter().filter_map(move |t| {
        held.map(|mut p| {
            p.t = t;
            p
        })
    });
    rate.take_while(move |p| p.t <= last)
        .map(move |mut p| {
            p.interpolated |= reads_flagged(p.t);
            p
        })
        .chain(held)
        .filter(move |p| p.t >= from && p.t <= to)
}

/// `rows` (time, value), one per histogram row, taken onto the multiples of
/// `step_ns` from `start_ns` to `end_ns`: at each, the latest row at or
/// before it. The last row is held for less than its spacing from the row
/// before it, and a lone row for less than `lone_ns` (the histogram's row
/// interval).
fn on_grid(
    rows: &[(u64, f64)],
    start_ns: u64,
    end_ns: u64,
    step_ns: u64,
    lone_ns: u64,
) -> (Vec<u64>, Vec<f64>) {
    let (mut ts, mut vs) = (Vec::new(), Vec::new());
    if rows.is_empty() {
        return (ts, vs);
    }
    let mut g = start_ns;
    while g <= end_ns {
        let i = rows.partition_point(|r| r.0 <= g);
        if let Some(k) = i.checked_sub(1) {
            let spacing = match (rows.get(k + 1), k.checked_sub(1).map(|j| rows[j])) {
                (Some(next), _) => next.0 - rows[k].0,
                (None, Some(prev)) => rows[k].0 - prev.0,
                (None, None) => lone_ns,
            };
            if g - rows[k].0 < spacing.max(1) {
                ts.push(g);
                vs.push(rows[k].1);
            }
        }
        match g.checked_add(step_ns) {
            Some(next) => g = next,
            None => break,
        }
    }
    (ts, vs)
}

/// Whether `name` is a `*_over_time` function this engine evaluates.
fn is_over_time(name: &str) -> bool {
    name == "quantile_over_time" || OverTime::of(name).is_some()
}

/// The argument of `call` holding its range: the second of
/// `quantile_over_time`, whose first is the quantile, and the first of
/// every other function.
fn range_arg(call: &parser::Call) -> Option<&Expr> {
    let at = usize::from(call.func.name == "quantile_over_time");
    call.args.args.get(at).map(|a| &**a)
}

/// The aggregation of the `*_over_time` call `call`. A
/// `quantile_over_time`'s quantile must be a number.
fn over_time_agg(call: &parser::Call) -> Result<OverTime, QueryError> {
    if let Some(agg) = OverTime::of(call.func.name) {
        return Ok(agg);
    }
    let mut q = call.args.args.first().map(|a| &**a);
    while let Some(Expr::Paren(p)) = q {
        q = Some(&p.expr);
    }
    match q {
        Some(Expr::NumberLiteral(n)) => Ok(OverTime::Quantile(n.val)),
        _ => Err(QueryError::Unsupported(
            "quantile_over_time takes a number as its quantile".to_string(),
        )),
    }
}

fn build_call<'a, 'expr>(ctx: &Ctx<'a>, call: &'expr parser::Call) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    match call.func.name {
        "histogram_quantile" => return build_histogram_quantile(ctx, call),
        "scalar" => return build_scalar(ctx, call),
        "vector" => return build_vector(ctx, call),
        "absent" => return build_absent(ctx, call),
        "absent_over_time" => return build_absent_over_time(ctx, call),
        "pi" => {
            return Ok(Built::ScalarAt(
                eval_times(ctx)
                    .into_iter()
                    .map(|t| Point::at(t, std::f64::consts::PI))
                    .collect(),
            ))
        }
        "time" => {
            return Ok(Built::ScalarAt(
                eval_times(ctx)
                    .into_iter()
                    .map(|t| Point::at(t, crate::time::secs(t)))
                    .collect(),
            ))
        }
        _ => {}
    }
    if call.func.name == "label_replace" {
        return build_label_replace(ctx, call);
    }
    if call.func.name == "label_join" {
        return build_label_join(ctx, call);
    }
    if let (Some(InstantFn::Date(field)), true) =
        (InstantFn::of(call.func.name), call.args.args.is_empty())
    {
        // No argument is `f(vector(time()))`: one series, no labels, and the
        // field of the time each point is reported at.
        let points: Vec<Point> = eval_times(ctx)
            .into_iter()
            .map(|t| Point::at(t, field.of(crate::time::secs(t))))
            .collect();
        return Ok(Built::Series {
            series: vec![LabeledSeries::new(
                crate::labels::Labels::default(),
                points.into_iter(),
            )],
            metric_name: None,
            metric_name_for_error: None,
        });
    }
    if let Some(f) = InstantFn::of(call.func.name) {
        return build_instant_fn(ctx, call, f);
    }
    if let Some(Expr::Subquery(sq)) = range_arg(call) {
        if is_over_time(call.func.name)
            || matches!(call.func.name, "rate" | "irate" | "increase" | "deriv")
        {
            return build_subquery(ctx, call, sq);
        }
        return Err(QueryError::Unsupported(format!(
            "function {} does not take a subquery; rate, irate, increase, deriv \
             and the *_over_time functions do",
            call.func.name
        )));
    }
    if let Some(groups) = ctx.groups {
        if matches!(
            call.func.name,
            "rate" | "irate" | "increase" | "idelta" | "deriv"
        ) || is_over_time(call.func.name)
            || is_range_fn(call.func.name)
        {
            return build_per_source(ctx, groups, Leaf::Call(call));
        }
    }
    if is_range_fn(call.func.name) {
        return build_range_fn(ctx, call, range_fn(call)?);
    }

    let Some(first) = range_arg(call) else {
        return Err(QueryError::Unsupported(format!(
            "function {} requires arguments",
            call.func.name
        )));
    };
    let Expr::MatrixSelector(sel) = first else {
        return Err(QueryError::Unsupported(format!(
            "function {} requires a matrix-selector argument",
            call.func.name
        )));
    };
    let metric_name = sel
        .vs
        .name
        .as_deref()
        .ok_or_else(|| QueryError::ParseError("Matrix selector missing name".to_string()))?;
    let selection = Selection::new(Some(metric_name), &sel.vs.matchers);
    let filter = &selection.filter;
    let range_ns = sel.range.as_nanos() as u64;
    // A windowed function's point at `t` reads `[t - range, t]`. Raw reads
    // as `raw_read_back` says.
    let data_start = match ctx.rate_mode {
        RateMode::Grid => ctx.start_ns.saturating_sub(range_ns),
        RateMode::Raw => ctx.start_ns.saturating_sub(raw_read_back(ctx, range_ns)),
    };

    match call.func.name {
        // `rate` is the rate over its `[range]` before each point and
        // `increase` the increase across it; `irate` ignores the `[range]`
        // and is the rate over one step, or between consecutive samples in
        // raw mode (see `RateMode`).
        "rate" | "irate" | "increase" => {
            let range = matches!(call.func.name, "rate" | "increase");
            let increase = call.func.name == "increase";
            if let Some((series, _)) = batch_rates(ctx, call, None) {
                return Ok(Built::Series {
                    series,
                    metric_name: Some(metric_name),
                    metric_name_for_error: Some(metric_name.to_string()),
                });
            }
            // A `rate` reads back its window (`rate_lookback`). An `irate`
            // on the grid reads back its step and two reaches, to bracket
            // the first interval's left edge (`irate_lookback`). Raw reads
            // as `raw_read_back` says: a raw `rate` over its window, a raw
            // `irate` over the pair, no further apart than four of its
            // interval (`max_gap`).
            let lookback = match (ctx.rate_mode, range) {
                (RateMode::Grid, true) => rate_lookback(ctx, metric_name, range_ns),
                (RateMode::Grid, false) => irate_lookback(ctx, metric_name, range_ns),
                (RateMode::Raw, true) => {
                    raw_read_back(ctx, rate_lookback(ctx, metric_name, range_ns))
                }
                (RateMode::Raw, false) => {
                    raw_read_back(ctx, rate_reach(ctx, metric_name).saturating_mul(2))
                }
            };
            let data_start = ctx.start_ns.saturating_sub(lookback);
            let Some(mut streams) =
                ctx.source
                    .counter_streams(metric_name, filter, data_start, ctx.end_ns)
            else {
                nothing_read(ctx.source, metric_name, MetricKind::Counter)?;
                return Ok(Built::Series {
                    series: Vec::new(),
                    metric_name: Some(metric_name),
                    metric_name_for_error: None,
                });
            };
            selection.retain(&mut streams, |s| &s.labels);
            // On the grid each series' stream ends with its first sample
            // after the range (`next_samples`); raw points are at samples, so
            // a raw read ends at the range's end.
            if ctx.rate_mode == RateMode::Grid {
                let (from, span) = ctx.next_from();
                let want = streams.iter().map(|s| &s.labels).collect();
                let mut next = next_samples(from, metric_name, filter, span, ctx.end_ns, &want);
                for stream in &mut streams {
                    if let Some(after) = next.remove(&stream.labels) {
                        let samples =
                            std::mem::replace(&mut stream.samples, Box::new(std::iter::empty()));
                        stream.samples = Box::new(samples.chain(std::iter::once(after)));
                    }
                }
            }
            // Each series is its producer over its own sample stream, pulled
            // by whatever consumes it: an aggregate holds one buffered point
            // per series and each producer one interval's worth of samples,
            // not every series' every sample. Collecting here used to be
            // most of a query's memory on a wide table.
            let default_reach = rate_reach(ctx, metric_name);
            let series: SeriesSet<'a> = streams
                .into_iter()
                .map(|stream| {
                    (
                        stream
                            .interval
                            .map_or(default_reach, crate::batch_rate::interval_reach),
                        stream,
                    )
                })
                .map(|(reach, stream)| match ctx.rate_mode {
                    RateMode::Grid => {
                        let rate = CounterGridRate::from_stream(
                            stream.samples,
                            stream.windowed,
                            ctx.start_ns,
                            ctx.end_ns,
                            ctx.step_ns,
                            if range { range_ns } else { ctx.step_ns },
                        );
                        let rate = if range { rate.over_range(reach) } else { rate };
                        let rate = if increase { rate.over_increase() } else { rate };
                        // Explicit timestamps replace the grid, so a value
                        // lands on a slow source's real reading instead of
                        // being interpolated to a grid point that source
                        // never observed. An `irate`'s window is then the gap
                        // from the preceding timestamp.
                        match &ctx.eval_timestamps {
                            Some(points) => {
                                LabeledSeries::new(stream.labels, rate.at_points(points.clone()))
                            }
                            None => LabeledSeries::new(stream.labels, rate),
                        }
                    }
                    // A point at every sample read, from before the range;
                    // the result is cut at `start` (`clip_raw`).
                    RateMode::Raw if range => {
                        let rate = CounterGridRate::from_stream(
                            stream.samples,
                            stream.windowed,
                            ctx.start_ns,
                            ctx.end_ns,
                            ctx.step_ns,
                            range_ns,
                        )
                        .over_range(reach)
                        .at_samples();
                        let rate = if increase { rate.over_increase() } else { rate };
                        LabeledSeries::new(stream.labels, rate)
                    }
                    RateMode::Raw => LabeledSeries::new(
                        stream.labels,
                        // A pair spans up to four of the series' interval
                        // (two reaches): a missed tick or two with jitter.
                        CounterPairwiseRate::from_stream(stream.samples, ctx.end_ns)
                            .max_gap(reach.saturating_mul(2)),
                    ),
                })
                .collect();
            Ok(Built::Series {
                series,
                metric_name: Some(metric_name),
                metric_name_for_error: Some(metric_name.to_string()),
            })
        }
        name if is_over_time(name) => {
            let agg = over_time_agg(call)?;
            let Some(mut gauges) = ctx
                .source
                .gauges(metric_name, filter, data_start, ctx.end_ns)
            else {
                nothing_read(ctx.source, metric_name, MetricKind::Gauge)?;
                return Ok(Built::Series {
                    series: Vec::new(),
                    metric_name: Some(metric_name),
                    metric_name_for_error: None,
                });
            };
            selection.retain(&mut gauges.series, |g| &g.labels);
            let series: SeriesSet<'a> = gauges
                .series
                .into_iter()
                .map(|g| {
                    let values = GaugeOverTime::gauge_values(&g.values);
                    let producer = ctx.place(GaugeOverTime::new(
                        g.timestamps,
                        values,
                        Vec::new(),
                        ctx.start_ns,
                        ctx.end_ns,
                        ctx.step_ns,
                        range_ns,
                        matches!(ctx.rate_mode, RateMode::Raw),
                        agg,
                    ));
                    LabeledSeries::new(g.labels, producer)
                })
                .collect();
            Ok(Built::Series {
                series,
                metric_name: Some(metric_name),
                metric_name_for_error: Some(metric_name.to_string()),
            })
        }
        "idelta" => {
            let Some(mut gauges) = ctx
                .source
                .gauges(metric_name, filter, data_start, ctx.end_ns)
            else {
                nothing_read(ctx.source, metric_name, MetricKind::Gauge)?;
                return Ok(Built::Series {
                    series: Vec::new(),
                    metric_name: Some(metric_name),
                    metric_name_for_error: None,
                });
            };
            selection.retain(&mut gauges.series, |g| &g.labels);
            let series: SeriesSet<'a> = gauges
                .series
                .into_iter()
                .map(|g| {
                    let producer = ctx.place(GaugeIdelta::new(
                        g.timestamps,
                        g.values,
                        ctx.start_ns,
                        ctx.end_ns,
                        ctx.step_ns,
                        range_ns,
                        matches!(ctx.rate_mode, RateMode::Raw),
                    ));
                    LabeledSeries::new(g.labels, producer)
                })
                .collect();
            Ok(Built::Series {
                series,
                metric_name: Some(metric_name),
                metric_name_for_error: Some(metric_name.to_string()),
            })
        }
        "deriv" => {
            // The slope of the values in `[t - range, t]`: a gauge's, or a
            // counter's as read (no reset handling), as in PromQL.
            let Some(values) = gauge_or_counter_values(ctx, metric_name, &selection, data_start)?
            else {
                return Ok(Built::Series {
                    series: Vec::new(),
                    metric_name: Some(metric_name),
                    metric_name_for_error: None,
                });
            };
            let series: SeriesSet<'a> = values
                .into_iter()
                .map(|(labels, timestamps, values)| {
                    let producer = ctx.place(GaugeDeriv::new(
                        timestamps,
                        values,
                        ctx.start_ns,
                        ctx.end_ns,
                        ctx.step_ns,
                        range_ns,
                        matches!(ctx.rate_mode, RateMode::Raw),
                    ));
                    LabeledSeries::new(labels, producer)
                })
                .collect();
            Ok(Built::Series {
                series,
                metric_name: Some("deriv"),
                metric_name_for_error: Some(metric_name.to_string()),
            })
        }
        other => Err(QueryError::Unsupported(format!(
            "function not supported: {other}"
        ))),
    }
}

/// Each series of `metric_name` that `selection` selects, read from
/// `data_start` to the range's end as a gauge, or as a counter where the
/// source holds no gauge of that name: its labels, timestamps and values as
/// read (no reset handling). `None` where nothing matched and the source
/// holds the name as a gauge or a counter; an error where it holds neither.
#[allow(clippy::type_complexity)]
fn gauge_or_counter_values(
    ctx: &Ctx<'_>,
    metric_name: &str,
    selection: &Selection,
    data_start: u64,
) -> Result<Option<Vec<(crate::labels::Labels, Vec<u64>, Vec<f64>)>>, QueryError> {
    let filter = &selection.filter;
    let mut values: Vec<(crate::labels::Labels, Vec<u64>, Vec<f64>)> = if let Some(gauges) = ctx
        .source
        .gauges(metric_name, filter, data_start, ctx.end_ns)
    {
        gauges
            .series
            .into_iter()
            .map(|g| (g.labels, g.timestamps, g.values.to_f64()))
            .collect()
    } else if let Some(counters) = ctx
        .source
        .counters(metric_name, filter, data_start, ctx.end_ns)
    {
        counters
            .series
            .into_iter()
            .map(|c| (c.labels, c.timestamps, c.values.to_f64()))
            .collect()
    } else {
        // Nothing matched: empty, unless the source holds the name as
        // neither a gauge nor a counter.
        let kind = if ctx.source.counter_names().iter().any(|n| n == metric_name) {
            MetricKind::Counter
        } else {
            MetricKind::Gauge
        };
        nothing_read(ctx.source, metric_name, kind)?;
        return Ok(None);
    };
    selection.retain(&mut values, |(labels, _, _)| labels);
    Ok(Some(values))
}

/// Whether `name` is a range function that reads a source's rows across
/// its producer epochs ([`per_source::join_epochs`]): one that reads a
/// window's values as they are, so a restart's drop is in the windows that
/// span it, as it is in Prometheus. Not `rate`, `irate` or `increase`, for
/// which a restart is a counter reset.
fn joins_epochs(name: &str) -> bool {
    matches!(name, "deriv" | "idelta") || is_over_time(name) || is_range_fn(name)
}

/// Whether `name` is a function [`build_range_fn`] evaluates.
fn is_range_fn(name: &str) -> bool {
    name == "predict_linear" || RangeFn::of(name).is_some()
}

/// The [`RangeFn`] of `call`, one [`is_range_fn`] names. A
/// `predict_linear`'s offset must be a constant ([`constant`]).
fn range_fn(call: &parser::Call) -> Result<RangeFn, QueryError> {
    if let Some(f) = RangeFn::of(call.func.name) {
        return Ok(f);
    }
    match call.args.args.get(1).and_then(|a| constant(a)) {
        Some(secs) => Ok(RangeFn::PredictLinear(secs)),
        None => Err(QueryError::Unsupported(
            "predict_linear takes a constant number of seconds as its second argument: \
             numbers combined with + - * / ^ %, in parentheses or negated, as in \
             predict_linear(x[5m], 600) or predict_linear(x[6h], 4*3600)"
                .to_string(),
        )),
    }
}

/// The value of `e` where it is a constant: numbers combined with `+`,
/// `-`, `*`, `/`, `^` and `%`, in parentheses or negated, with IEEE float
/// arithmetic as PromQL's scalar operators have (`1/0` is `+Inf`). `None`
/// for anything else, a scalar that varies with time (`time()`,
/// `scalar(..)`) included.
fn constant(e: &Expr) -> Option<f64> {
    match e {
        Expr::NumberLiteral(n) => Some(n.val),
        Expr::Paren(p) => constant(&p.expr),
        Expr::Unary(u) => constant(&u.expr).map(|v| -v),
        Expr::Binary(b) => {
            let (l, r) = (constant(&b.lhs)?, constant(&b.rhs)?);
            match b.op.to_string().as_str() {
                "+" => Some(l + r),
                "-" => Some(l - r),
                "*" => Some(l * r),
                "/" => Some(l / r),
                "^" => Some(l.powf(r)),
                "%" => Some(l % r),
                _ => None,
            }
        }
        _ => None,
    }
}

/// `f(name[range])` ([`RangeFn`]) over a gauge, or a counter as read, at
/// each evaluation time (each sample in raw mode), without `__name__`.
fn build_range_fn<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
    f: RangeFn,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let Some(first) = range_arg(call) else {
        return Err(QueryError::Unsupported(format!(
            "function {} requires arguments",
            call.func.name
        )));
    };
    let Expr::MatrixSelector(sel) = first else {
        return Err(QueryError::Unsupported(format!(
            "function {} requires a matrix-selector argument",
            call.func.name
        )));
    };
    let metric_name = sel
        .vs
        .name
        .as_deref()
        .ok_or_else(|| QueryError::ParseError("Matrix selector missing name".to_string()))?;
    let selection = Selection::new(Some(metric_name), &sel.vs.matchers);
    let range_ns = sel.range.as_nanos() as u64;
    // A point at `t` reads `[t - range, t]`; raw reads as `raw_read_back`
    // says.
    let data_start = match ctx.rate_mode {
        RateMode::Grid => ctx.start_ns.saturating_sub(range_ns),
        RateMode::Raw => ctx.start_ns.saturating_sub(raw_read_back(ctx, range_ns)),
    };
    let values = gauge_or_counter_values(ctx, metric_name, &selection, data_start)?;
    let series: SeriesSet<'a> = values
        .unwrap_or_default()
        .into_iter()
        .map(|(labels, timestamps, values)| {
            let producer = ctx.place(GaugeRangeFn::new(
                timestamps,
                values,
                ctx.start_ns,
                ctx.end_ns,
                ctx.step_ns,
                range_ns,
                matches!(ctx.rate_mode, RateMode::Raw),
                f,
            ));
            LabeledSeries::new(labels, producer)
        })
        .collect();
    Ok(Built::Series {
        series,
        metric_name: None,
        metric_name_for_error: Some(metric_name.to_string()),
    })
}

/// `absent_over_time(sel[range])`: 1 at each evaluation time where no
/// series `sel` selects has a sample in `[t - range, t]`, as one series
/// with the labels [`absent_labels`] derives from `sel`'s matchers, as
/// `absent(sel)` has. Over process groups every source of every group is
/// read alone and their samples pooled: a sample of any copy is a sample,
/// where a value's member choice ([`build_per_source`]) would leave a
/// window with samples empty once it is an interval past a member's rows
/// (S5). A metric the source does not hold has no samples, so the result
/// is 1 at every evaluation time; a name the source holds as a histogram
/// (or a gauge histogram) is a `QueryError::Unsupported` error, as the
/// range functions give for it, since the samples read are a gauge's or a
/// counter's.
fn build_absent_over_time<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let Some(Expr::MatrixSelector(sel)) = only_arg(call) else {
        return Err(QueryError::Unsupported(
            "absent_over_time takes one matrix selector, as in absent_over_time(x[5m])".to_string(),
        ));
    };
    let range_ns = sel.range.as_nanos() as u64;
    let sources: Vec<&dyn DataSource> = match ctx.groups {
        None => vec![ctx.source],
        Some(groups) => groups
            .parts
            .iter()
            .flat_map(|part| match part {
                per_source::Part::Single(s) => vec![s.as_ref()],
                per_source::Part::Group(members) => {
                    members.iter().map(|m| m.raw.as_ref()).collect()
                }
            })
            .collect(),
    };
    // The times of each window's sample count ([`RangeFn::Count`]).
    let mut times: Vec<u64> = Vec::new();
    for source in sources {
        let one = ctx.over(source);
        match build_range_fn(&one, call, RangeFn::Count) {
            Ok(Built::Series { series, .. }) => times.extend(
                series
                    .into_iter()
                    .flat_map(|ls| ls.iter.filter(|p| !p.timing).map(|p| p.t)),
            ),
            Ok(_) | Err(QueryError::MetricNotFound(_)) => {}
            Err(e) => return Err(e),
        };
    }
    // A count point is where its window holds a sample: on the grid, the
    // point at `t` is the window ending at `t`; in raw mode each sample
    // has one, so a window holds a sample where a point is in it.
    let raw = matches!(ctx.rate_mode, RateMode::Raw);
    times.sort_unstable();
    times.dedup();
    let points: Vec<Point> = eval_times(ctx)
        .into_iter()
        .filter(|&t| {
            let from = if raw { t.saturating_sub(range_ns) } else { t };
            let i = times.partition_point(|&x| x < from);
            !times.get(i).is_some_and(|&x| x <= t)
        })
        .map(|t| Point::at(t, 1.0))
        .collect();
    let labels = if sel.vs.matchers.or_matchers.is_empty() {
        absent_labels(&sel.vs.matchers.matchers)
    } else {
        crate::labels::Labels::default()
    };
    let series = match points.is_empty() {
        true => Vec::new(),
        false => vec![LabeledSeries::new(labels, points.into_iter())],
    };
    Ok(Built::Series {
        series,
        metric_name: None,
        metric_name_for_error: None,
    })
}

/// The evaluation times of the range: the explicit evaluation timestamps in
/// it when there are any, else `start + k·step`. Empty for a step of 0, as
/// a producer's grid is ([`super::gauge::Placement`]).
fn eval_times(ctx: &Ctx<'_>) -> Vec<u64> {
    if let Some(points) = &ctx.eval_timestamps {
        return points
            .iter()
            .copied()
            .filter(|t| (ctx.start_ns..=ctx.end_ns).contains(t))
            .collect();
    }
    if ctx.step_ns == 0 || ctx.start_ns > ctx.end_ns {
        return Vec::new();
    }
    let mut times = Vec::new();
    let mut t = ctx.start_ns;
    while t <= ctx.end_ns {
        times.push(t);
        let Some(next) = t.checked_add(ctx.step_ns) else {
            break;
        };
        t = next;
    }
    times
}

/// The point of `points` (in time order) that is the series' value at `t`:
/// in grid mode the point at `t`; in raw mode the latest point at or before
/// `t` while `t` is no further past it than the gap from the point before
/// it, and at most `hold_ns` (a series' first point is held `hold_ns`), as a
/// join holds it ([`super::Held`]). A timing point is never the value.
fn held_at(points: &[Point], t: u64, rate_mode: RateMode, hold_ns: u64) -> Option<Point> {
    let i = points.partition_point(|p| p.t <= t).checked_sub(1)?;
    let p = points[i];
    let found = match rate_mode {
        RateMode::Grid => p.t == t,
        RateMode::Raw => {
            let hold = match i.checked_sub(1) {
                Some(j) => (p.t - points[j].t).min(hold_ns),
                None => hold_ns,
            };
            t - p.t <= hold
        }
    };
    (found && !p.timing).then_some(p)
}

/// The value at `t` of a [`Built::ScalarAt`]'s `points` ([`held_at`]).
fn scalar_at(points: &[Point], t: u64, rate_mode: RateMode, hold_ns: u64) -> Option<f64> {
    held_at(points, t, rate_mode, hold_ns).map(|p| p.v)
}

/// `op` between two scalars, as Prometheus computes it: a division by zero
/// is ±Inf or NaN, and a comparison (always with `bool`) is 1 or 0.
fn scalar_apply(op: BinOp, a: f64, b: f64) -> f64 {
    match op {
        BinOp::Div => a / b,
        _ => op.apply(a, b).unwrap_or(f64::NAN),
    }
}

/// The one argument of `call`, unwrapped of parentheses.
fn only_arg(call: &parser::Call) -> Option<&Expr> {
    let [arg] = call.args.args.as_slice() else {
        return None;
    };
    let mut arg: &Expr = arg;
    while let Expr::Paren(p) = arg {
        arg = &p.expr;
    }
    Some(arg)
}

/// `scalar(v)`: at each evaluation time, the value of `v`'s series when it
/// has exactly one with a point there, and NaN otherwise (no series, or more
/// than one). In raw mode the series are joined as an aggregation joins
/// them ([`Join::Latest`]): it has a point at each of the joined result's
/// times, NaN at its timing points, and a lookup between them takes the
/// value before as the join's hold does ([`held_at`]). In grid mode it is
/// NaN at each evaluation time where the result has no point; raw mode adds
/// no point there, since a NaN point at an evaluation time would end the
/// hold of the value before it early.
fn build_scalar<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let unsupported = || {
        QueryError::Unsupported(
            "scalar takes one series-valued argument other than histogram_quantile, as in \
             scalar(sum(x))"
                .to_string(),
        )
    };
    let arg = only_arg(call).ok_or_else(unsupported)?;
    let Built::Series { series, .. } = build(ctx, arg)? else {
        return Err(unsupported());
    };
    // Read once and joined twice: the count says where there is one series,
    // the sum is its value there.
    let read: Vec<(crate::labels::Labels, Vec<Point>)> = series
        .into_iter()
        .map(|ls| (ls.labels, ls.iter.collect()))
        .collect();
    let join = Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns);
    let joined = |op: AggOp| -> Vec<Point> {
        let copy: SeriesSet<'_> = read
            .iter()
            .map(|(labels, points)| LabeledSeries::new(labels.clone(), points.clone().into_iter()))
            .collect();
        aggregate(copy, Reducer::Agg(op), GroupBy::Include(&[]), join)
            .into_iter()
            .flat_map(|ls| ls.iter.collect::<Vec<_>>())
            .collect()
    };
    let counts: std::collections::HashMap<u64, f64> = joined(AggOp::Count)
        .into_iter()
        .filter(|p| !p.timing)
        .map(|p| (p.t, p.v))
        .collect();
    // With its timing points, which a raw hold is measured from.
    let sums = joined(AggOp::Sum);
    let mut out: std::collections::BTreeMap<u64, Point> = sums
        .iter()
        .filter(|p| !p.timing)
        .map(|p| match counts.get(&p.t) {
            Some(n) if *n == 1.0 => (p.t, *p),
            _ => (p.t, Point::at(p.t, f64::NAN)),
        })
        .collect();
    // Where the joined result has only a timing point (raw mode), it has no
    // value: NaN there, so a lookup after it does not hold the point before.
    for p in sums.iter().filter(|p| p.timing) {
        out.entry(p.t).or_insert(Point::at(p.t, f64::NAN));
    }
    if matches!(ctx.rate_mode, RateMode::Grid) {
        for t in eval_times(ctx) {
            if held_at(&sums, t, ctx.rate_mode, ctx.raw_hold_ns).is_none() {
                out.insert(t, Point::at(t, f64::NAN));
            }
        }
    }
    Ok(Built::ScalarAt(out.into_values().collect()))
}

/// `vector(s)`: one series without labels holding `s` at each evaluation
/// time.
fn build_vector<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let points = match only_arg(call).map(|arg| build(ctx, arg)).transpose()? {
        Some(Built::Scalar(v)) => eval_times(ctx)
            .into_iter()
            .map(|t| Point::at(t, v))
            .collect(),
        Some(Built::ScalarAt(points)) => points,
        _ => {
            return Err(QueryError::Unsupported(
                "vector takes one scalar argument, as in vector(1) or vector(time())".to_string(),
            ))
        }
    };
    Ok(Built::Series {
        series: vec![LabeledSeries::new(
            crate::labels::Labels::default(),
            points.into_iter(),
        )],
        metric_name: None,
        metric_name_for_error: None,
    })
}

/// `absent(v)`: 1 at each evaluation time where `v` has no point (in raw
/// mode, where no series of `v` has a held value, [`held_at`]), as one
/// series. Its labels are those [`absent_labels`] derives from the matchers
/// of `v` when `v` is a selector; otherwise it has none. A metric the
/// source does not hold, anywhere in `v`, leaves `v` with no series, so
/// `absent(nosuch)` and `absent(sum(nosuch))` are 1 at every evaluation
/// time, as in Prometheus; outside `absent` such a metric is an error.
/// Combined with a series, that 1 is an ordinary operand:
/// `x * on() group_left absent(nosuch)` is `x`'s points with `x`'s labels
/// (less `__name__`).
fn build_absent<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let unsupported = || {
        QueryError::Unsupported(
            "absent takes one series-valued argument other than histogram_quantile, as in \
             absent(x{id=\"0\"})"
                .to_string(),
        )
    };
    let arg = only_arg(call).ok_or_else(unsupported)?;
    // A metric the source does not hold, anywhere in `v`, leaves `v` with
    // no series. Other errors (a counter read without rate(), a metric of
    // another kind) are kept.
    let series = match build(ctx, arg) {
        Ok(Built::Series { series, .. }) => series,
        Ok(_) => return Err(unsupported()),
        Err(QueryError::MetricNotFound(_)) => Vec::new(),
        Err(e) => return Err(e),
    };
    // Each series with its timing points, which a raw hold is measured from.
    let read: Vec<Vec<Point>> = series.into_iter().map(|ls| ls.iter.collect()).collect();
    let points: Vec<Point> = eval_times(ctx)
        .into_iter()
        .filter(|&t| {
            !read
                .iter()
                .any(|points| held_at(points, t, ctx.rate_mode, ctx.raw_hold_ns).is_some())
        })
        .map(|t| Point::at(t, 1.0))
        .collect();
    let labels = match arg {
        Expr::VectorSelector(sel) if sel.matchers.or_matchers.is_empty() => {
            absent_labels(&sel.matchers.matchers)
        }
        _ => crate::labels::Labels::default(),
    };
    let series = match points.is_empty() {
        true => Vec::new(),
        false => vec![LabeledSeries::new(labels, points.into_iter())],
    };
    Ok(Built::Series {
        series,
        metric_name: None,
        metric_name_for_error: None,
    })
}

/// The labels of `absent(sel)` for the matchers of `sel`, as Prometheus
/// derives them: in order, the first `=` matcher of a label sets it, and a
/// second `=` matcher or any other matcher of it removes it; a label set to
/// `""` is not kept, and `__name__` is skipped.
fn absent_labels(matchers: &[promql_parser::label::Matcher]) -> crate::labels::Labels {
    let mut labels = crate::labels::Labels::default();
    let mut set: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for m in matchers {
        if m.name == "__name__" {
            continue;
        }
        if m.op == promql_parser::label::MatchOp::Equal && set.insert(&m.name) {
            labels.inner.insert(m.name.clone(), m.value.clone());
        } else {
            labels.inner.remove(&m.name);
        }
    }
    labels.inner.retain(|_, v| !v.is_empty());
    labels
}

/// `series OP scalar` (or `scalar OP series` if `scalar_first`) for a scalar
/// with a value at each time ([`Built::ScalarAt`]): each point against the
/// scalar's value at its time ([`scalar_at`]). A point with no scalar value
/// at its time is dropped, and in raw mode, as a point the op drops, leaves
/// a timing point.
fn series_scalar_at_op<'a>(
    ctx: &Ctx<'_>,
    series: SeriesSet<'a>,
    op: BinOp,
    scalar: Vec<Point>,
    scalar_first: bool,
) -> SeriesSet<'a> {
    let scalar: std::sync::Arc<[Point]> = scalar.into();
    let (rate_mode, hold_ns) = (ctx.rate_mode, ctx.raw_hold_ns);
    let raw = matches!(rate_mode, RateMode::Raw);
    series
        .into_iter()
        .map(|ls| {
            let scalar = scalar.clone();
            let iter = ls.iter.filter_map(move |p| {
                if p.timing {
                    return Some(p);
                }
                let out = scalar_at(&scalar, p.t, rate_mode, hold_ns)
                    .and_then(|s| super::binary::scalar_point(p, op, s, scalar_first));
                match out {
                    Some(q) => Some(q),
                    None if raw => Some(Point::timing_at(p.t)),
                    None => None,
                }
            });
            LabeledSeries::new(ls.labels, iter)
        })
        .collect()
}

/// The grouping `histogram_quantile`'s second argument sums a histogram's
/// series by: its labels and whether they are kept (`by`) or dropped
/// (`without`).
struct QuantileGrouping {
    labels: Vec<String>,
    without: bool,
}

impl QuantileGrouping {
    fn group_by(&self) -> GroupBy<'_> {
        if self.without {
            GroupBy::Exclude(&self.labels)
        } else {
            GroupBy::Include(&self.labels)
        }
    }
}

/// An error for `histogram_quantile`'s selector with an `offset` or `@`,
/// which the quantile's read does not apply.
fn refuse_modifiers(sel: &parser::VectorSelector) -> Result<(), QueryError> {
    let modifier = if sel.offset.is_some() {
        "offset"
    } else if sel.at.is_some() {
        "@"
    } else {
        return Ok(());
    };
    Err(QueryError::Unsupported(format!(
        "histogram_quantile does not support `{modifier}` on its selector"
    )))
}

/// An error when a series in `series` keeps a label `quantile` in its
/// group under `group_by`: `histogram_quantile` labels each result with
/// `quantile`, and the group's label would replace it. `sum without (...)`
/// keeps every label it does not name.
fn refuse_quantile_group<'l>(
    series: impl IntoIterator<Item = &'l crate::Labels>,
    group_by: GroupBy<'_>,
) -> Result<(), QueryError> {
    if series.into_iter().any(|l| {
        aggregate::derive_group_labels(l, group_by)
            .inner
            .contains_key("quantile")
    }) {
        return Err(QueryError::Unsupported(
            "histogram_quantile labels each result with `quantile`, so its `sum without (...)` \
             must drop the series label `quantile`, as in `sum without (quantile) (h)`"
                .to_string(),
        ));
    }
    Ok(())
}

/// `histogram_quantile`'s second argument: a histogram selector, or `sum`
/// of one with an optional `by`/`without` clause, parenthesized or not. The
/// selector and the grouping of its series; a bare selector and `sum` with
/// no clause both sum every series into one group.
///
/// The histograms are native: a series holds every bucket, and no series
/// carries an `le` label. Grouping by a label a series lacks puts it in the
/// group without that label, so the classic form `sum by (le) (h)` is
/// `sum(h)`, and `sum by (le, cpu) (h)` is `sum by (cpu) (h)`.
fn quantile_operand(
    expr: &Expr,
) -> Result<(&parser::VectorSelector, QuantileGrouping), QueryError> {
    fn unparen(mut e: &Expr) -> &Expr {
        while let Expr::Paren(p) = e {
            e = &p.expr;
        }
        e
    }
    let all = || QuantileGrouping {
        labels: Vec::new(),
        without: false,
    };
    match unparen(expr) {
        Expr::VectorSelector(sel) => {
            refuse_modifiers(sel)?;
            Ok((sel, all()))
        }
        Expr::Aggregate(agg) => {
            let op = agg.op.to_string();
            if op != "sum" {
                return Err(QueryError::Unsupported(format!(
                    "histogram_quantile takes `sum` of a histogram, which adds the series' \
                     buckets, as in histogram_quantile(0.99, sum by (cpu) (h)); `{op}` of a \
                     histogram is not defined"
                )));
            }
            let Expr::VectorSelector(sel) = unparen(&agg.expr) else {
                return Err(QueryError::ParseError(
                    "histogram_quantile's `sum` takes a histogram metric name, as in \
                     histogram_quantile(0.99, sum by (cpu) (h))"
                        .to_string(),
                ));
            };
            refuse_modifiers(sel)?;
            let grouping = match &agg.modifier {
                None => all(),
                Some(parser::LabelModifier::Include(ls)) => {
                    if ls.labels.iter().any(|l| l == "quantile") {
                        return Err(QueryError::Unsupported(
                            "histogram_quantile labels each result with `quantile`, so its `sum` \
                             cannot group by a series label `quantile`, as in `sum by (quantile)`"
                                .to_string(),
                        ));
                    }
                    QuantileGrouping {
                        labels: ls.labels.clone(),
                        without: false,
                    }
                }
                Some(parser::LabelModifier::Exclude(ls)) => QuantileGrouping {
                    labels: ls.labels.clone(),
                    without: true,
                },
            };
            Ok((sel, grouping))
        }
        _ => Err(QueryError::ParseError(
            "histogram_quantile second argument must be a metric name, or `sum` of one, as in \
             histogram_quantile(0.99, sum by (cpu) (h))"
                .to_string(),
        )),
    }
}

/// `histogram_quantile(q, h)`, `histogram_quantile(q, sum(h))` and
/// `histogram_quantile(q, sum by|without (...) (h))`: the quantile of the
/// summed buckets of each group of `h`'s selected series
/// ([`quantile_operand`]), one result per group, labelled with the group's
/// labels, `__name__` and `quantile`. Every series is summed into one group
/// when there is no clause. Series of different bucket layouts are read
/// rebucketed to the coarsest layout among them (the counting form when its
/// streams merge, the gauge form in `gauge_histogram`), and a group whose
/// rows are stored at two scales is refused ([`Scales::group_scales`]). A
/// metric held both as a counting and a gauge histogram is refused
/// (`reads_gauge_histogram`).
///
/// [`Scales::group_scales`]: crate::promql::scale::Scales::group_scales
fn build_histogram_quantile<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    if call.args.args.len() < 2 {
        return Err(QueryError::ParseError(
            "histogram_quantile requires 2 arguments".to_string(),
        ));
    }
    let Expr::NumberLiteral(num) = &*call.args.args[0] else {
        return Err(QueryError::ParseError(
            "histogram_quantile first argument must be a number".to_string(),
        ));
    };
    let quantile = num.val;
    if !(0.0..=1.0).contains(&quantile) {
        return Err(QueryError::ParseError(format!(
            "histogram_quantile quantile must be between 0.0 and 1.0, got {quantile}"
        )));
    }
    let (sel, grouping) = quantile_operand(&call.args.args[1])?;
    let group_by = grouping.group_by();
    let metric_name = sel
        .name
        .as_deref()
        .ok_or_else(|| QueryError::ParseError("Vector selector missing name".to_string()))?;
    let selection = Selection::new(Some(metric_name), &sel.matchers);
    if crate::promql::reads_gauge_histogram(ctx.source, metric_name)? {
        let read = crate::promql::read_gauge_histogram(
            ctx.source,
            metric_name,
            &selection,
            (ctx.start_ns, ctx.end_ns, ctx.step_ns),
            ctx.eval_timestamps.as_deref(),
        );
        let result = match read {
            Some((parts, times)) => {
                refuse_quantile_group(parts.iter().flat_map(|(s, _)| &s.meta.series), group_by)?;
                super::gauge_histogram::quantiles(parts, &[quantile], group_by, &times, metric_name)
            }
            None => {
                nothing_read(ctx.source, metric_name, MetricKind::GaugeHistogram)?;
                Vec::new()
            }
        };
        return Ok(Built::Materialized {
            result,
            name: metric_name.to_string(),
        });
    }
    let Some(stream) = crate::promql::read_histogram(
        ctx.source,
        metric_name,
        &selection,
        crate::promql::histogram_read_start(ctx.source, metric_name, ctx.start_ns),
        ctx.end_ns,
    ) else {
        nothing_read(ctx.source, metric_name, MetricKind::Histogram)?;
        return Ok(Built::Materialized {
            result: Vec::new(),
            name: metric_name.to_string(),
        });
    };
    refuse_quantile_group(&stream.meta.series, group_by)?;
    let (stream, scales) = crate::promql::scale::Scales::watch(stream);
    let mut result =
        stream.quantiles_by(&[quantile], group_by, ctx.start_ns, ctx.end_ns, metric_name);
    let scales = scales.group_scales("histogram_quantile", metric_name, group_by)?;
    crate::promql::scale::unscale_quantile_groups(&mut result, &scales);
    Ok(Built::Materialized {
        result,
        name: metric_name.to_string(),
    })
}

fn build_vector_selector<'a, 'expr>(
    ctx: &Ctx<'a>,
    sel: &'expr parser::VectorSelector,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    build_vector_selector_with(ctx, sel, false)
}

/// [`build_vector_selector`], with each point's value the time in seconds
/// of the sample behind it when `sample_times` (for `timestamp`). Over a
/// process group, `sample_times` reads each member as [`Leaf::SampleTimes`].
fn build_vector_selector_with<'a, 'expr>(
    ctx: &Ctx<'a>,
    sel: &'expr parser::VectorSelector,
    sample_times: bool,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    if let Some(groups) = ctx.groups {
        let leaf = match sample_times {
            true => Leaf::SampleTimes(sel),
            false => Leaf::Selector(sel),
        };
        return build_per_source(ctx, groups, leaf);
    }
    let metric_name = sel
        .name
        .as_deref()
        .ok_or_else(|| QueryError::ParseError("Vector selector missing name".to_string()))?;
    let selection = Selection::new(Some(metric_name), &sel.matchers);

    // A gauge is held a step, or its sampling interval when that is longer,
    // past each sample. The interval is the series' own: a source joining
    // recordings of different intervals hands each recording's series over
    // with its interval (`gauge_parts`), so a 10 s recording's gauge is not
    // dropped between its rows beside a 1 s recording's.
    // In raw mode the read starts as `raw_read_back` says.
    let read_start = match ctx.rate_mode {
        RateMode::Grid => ctx.start_ns,
        RateMode::Raw => ctx.start_ns.saturating_sub(raw_read_back(ctx, 0)),
    };
    let Some(mut parts) = ctx.source.gauge_parts(
        metric_name,
        &selection.filter,
        read_start,
        ctx.end_ns,
        ctx.step_ns,
    ) else {
        if ctx.counter_values != CounterValues::Refused
            && ctx.source.counter_names().iter().any(|n| n == metric_name)
        {
            return build_counter_values(
                ctx,
                sel,
                metric_name,
                &selection,
                read_start,
                sample_times,
            );
        }
        // A bare selector reads gauges. A counter is read through rate() or
        // irate(), and saying so beats reporting a metric the source holds as
        // missing. Asked only on this path, so a found gauge costs nothing.
        nothing_read(ctx.source, metric_name, MetricKind::Gauge)?;
        return Ok(Built::Series {
            series: Vec::new(),
            metric_name: Some(metric_name),
            metric_name_for_error: None,
        });
    };
    for (gauges, _) in &mut parts {
        selection.retain(&mut gauges.series, |g| &g.labels);
    }

    let series: SeriesSet<'a> = parts
        .into_iter()
        .flat_map(|(gauges, interval_s)| {
            let staleness_ns = ctx.step_ns.max((interval_s * 1e9) as u64);
            gauges.series.into_iter().map(move |g| {
                let grid = GaugeStepGrid::new(
                    g.timestamps,
                    g.values,
                    ctx.start_ns,
                    ctx.end_ns,
                    ctx.step_ns,
                    staleness_ns,
                    matches!(ctx.rate_mode, RateMode::Raw),
                );
                let producer = ctx.place(if sample_times {
                    grid.with_sample_times()
                } else {
                    grid
                });
                LabeledSeries::new(g.labels, producer)
            })
        })
        .collect();
    Ok(Built::Series {
        series,
        metric_name: Some(metric_name),
        metric_name_for_error: Some(metric_name.to_string()),
    })
}

/// A bare selector of counter `name` inside a subquery
/// ([`Ctx::counter_values`]): each series' values as read, with no reset
/// handling, placed as a gauge's are ([`GaugeStepGrid`]) and held a step, or
/// the counter's interval when that is longer, past each sample. Unheld
/// ([`CounterValues::Unheld`]), a point is kept only where a sample is at it
/// or the samples either side of it are no further apart than that hold:
/// none past the last sample, and none in a gap. An integer value above
/// 2^53 is rounded. A selector with `offset` or `@` is refused: this read
/// does not apply them.
fn build_counter_values<'a, 'expr>(
    ctx: &Ctx<'a>,
    sel: &parser::VectorSelector,
    metric_name: &'expr str,
    selection: &Selection,
    read_start: u64,
    sample_times: bool,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    if sel.offset.is_some() || sel.at.is_some() {
        let modifier = if sel.offset.is_some() { "offset" } else { "@" };
        return Err(QueryError::Unsupported(format!(
            "a counter selector inside a subquery does not support `{modifier}`"
        )));
    }
    let unheld = ctx.counter_values == CounterValues::Unheld;
    let interval_s = ctx
        .hold_intervals
        .as_deref()
        .and_then(|held| held.iter().find(|(name, _)| name == metric_name))
        .map_or_else(|| ctx.source.counter_interval(metric_name), |(_, i)| *i)
        .max(0.0);
    let staleness_ns = ctx.step_ns.max((interval_s * 1e9) as u64);
    let mut counters = ctx
        .source
        .counters(
            metric_name,
            &selection.filter,
            read_start.saturating_sub(staleness_ns),
            // Unheld, a point needs the sample after it, which may be past
            // the end.
            if unheld {
                ctx.end_ns.saturating_add(staleness_ns)
            } else {
                ctx.end_ns
            },
        )
        .map(|c| c.series)
        .unwrap_or_default();
    selection.retain(&mut counters, |c| &c.labels);
    let series: SeriesSet<'a> = counters
        .into_iter()
        .map(|c| {
            let timestamps = c.timestamps;
            let grid = GaugeStepGrid::new(
                timestamps.clone(),
                crate::types::GaugeValues::Float(c.values.to_f64()),
                ctx.start_ns,
                ctx.end_ns,
                ctx.step_ns,
                staleness_ns,
                matches!(ctx.rate_mode, RateMode::Raw),
            );
            let grid = ctx.place(if sample_times {
                grid.with_sample_times()
            } else {
                grid
            });
            let producer: Box<dyn Iterator<Item = Point> + 'a> = if unheld {
                Box::new(grid.filter(move |p| {
                    let i = timestamps.partition_point(|t| *t <= p.t);
                    match (i.checked_sub(1).map(|k| timestamps[k]), timestamps.get(i)) {
                        (Some(before), _) if before == p.t => true,
                        (Some(before), Some(after)) => after - before <= staleness_ns,
                        _ => false,
                    }
                }))
            } else {
                Box::new(grid)
            };
            LabeledSeries::new(c.labels, producer)
        })
        .collect();
    Ok(Built::Series {
        series,
        metric_name: Some(metric_name),
        metric_name_for_error: Some(metric_name.to_string()),
    })
}

/// A selector's `offset` and `@`: a leaf with them is evaluated, at each
/// evaluation time `t`, at `t - offset`, or at the `@` time less the
/// offset, and stamped `t` ([`build_shifted`]).
struct Shift {
    /// The offset in nanoseconds, positive looking back.
    offset_ns: i128,
    at: Option<parser::AtModifier>,
}

impl Shift {
    /// `sel`'s modifiers; `None` when it has neither.
    fn of(sel: &parser::VectorSelector) -> Option<Shift> {
        if sel.offset.is_none() && sel.at.is_none() {
            return None;
        }
        let ns = |d: &std::time::Duration| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX);
        let offset_ns = match &sel.offset {
            None => 0,
            Some(parser::Offset::Pos(d)) => ns(d),
            Some(parser::Offset::Neg(d)) => -ns(d),
        };
        Some(Shift {
            offset_ns,
            at: sel.at.clone(),
        })
    }

    /// The `@` time in nanoseconds since the epoch: `start()` and `end()`
    /// are the query's ([`Ctx::query_bounds_ns`]), inside a subquery too.
    fn at_ns(&self, ctx: &Ctx<'_>) -> Option<i128> {
        let (start, end) = ctx.query_bounds_ns;
        Some(match self.at.as_ref()? {
            parser::AtModifier::Start => i128::from(start),
            parser::AtModifier::End => i128::from(end),
            parser::AtModifier::At(t) => match t.duration_since(std::time::UNIX_EPOCH) {
                Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
                Err(e) => -i128::try_from(e.duration().as_nanos()).unwrap_or(i128::MAX),
            },
        })
    }
}

/// `p`, read at `p.t`, stamped at `t`: its acquisition edges move with it,
/// so they sit relative to `t` as the read sat relative to `p.t`, and a
/// binary op against an unshifted operand keeps its band.
fn restamp(p: Point, t: u64) -> Point {
    let by = t as f64 - p.t as f64;
    Point {
        t,
        edges: p.edges.map(|e| super::RateEdges {
            left: (e.left.0 + by, e.left.1 + by),
            right: (e.right.0 + by, e.right.1 + by),
        }),
        ..p
    }
}

/// `leaf`, whose selector `sel` has an `offset` or an `@` ([`Shift`]), read
/// in a context moved to the times it reads, its points stamped at the
/// query's times ([`restamp`]). With `offset` alone, the range moves back
/// by the offset and each point forward by it, as it streams. With `@`, the
/// leaf is read as an instant query at the `@` time less the offset, and
/// each series' value there is its value at every evaluation time: the
/// instant read is collected, one point or a few per series, and the
/// evaluation times are shared among the series.
fn build_shifted<'a, 'e>(
    ctx: &Ctx<'a>,
    leaf: Leaf<'e>,
    sel: &parser::VectorSelector,
) -> Result<Built<'a>, QueryError>
where
    'e: 'a,
{
    let shift = Shift::of(sel).expect("build_shifted takes a selector with offset or @");
    let at = shift.at_ns(ctx);
    let ns = |t: i128| u64::try_from(t).ok();
    let mut moved = ctx.clone();
    match at {
        Some(at) => {
            let Some(t) = ns(at - shift.offset_ns) else {
                return Ok(shifted_empty(leaf));
            };
            moved.start_ns = t;
            moved.end_ns = t;
            moved.eval_timestamps = None;
            moved.instant = true;
        }
        None => {
            let back = |t: u64| ns(i128::from(t) - shift.offset_ns);
            let Some(end) = back(ctx.end_ns) else {
                return Ok(shifted_empty(leaf));
            };
            moved.start_ns = back(ctx.start_ns).unwrap_or(0);
            moved.end_ns = end;
            moved.eval_timestamps = ctx
                .eval_timestamps
                .as_ref()
                .map(|points| points.iter().filter_map(|&t| back(t)).collect());
        }
    }
    let built = match leaf {
        Leaf::Call(call) => build_call(&moved, call)?,
        Leaf::Selector(sel) => build_vector_selector_with(&moved, sel, false)?,
        Leaf::SampleTimes(sel) => build_vector_selector_with(&moved, sel, true)?,
    };
    let offset_ns = shift.offset_ns;
    let read_end = moved.end_ns;
    let times: Option<std::sync::Arc<[u64]>> = at.map(|_| eval_times(ctx).into());
    // Each series' points stamped at the query's times: under `@`, its last
    // value at every evaluation time, and none when it has no value there;
    // otherwise each point `offset` later.
    let restamped = |points: Box<dyn Iterator<Item = Point> + 'a>| -> Option<Box<dyn Iterator<Item = Point> + 'a>> {
        match &times {
            Some(times) => {
                let last = points.filter(|p| !p.timing && p.t <= read_end).last()?;
                let times = times.clone();
                Some(Box::new(
                    (0..times.len()).map(move |i| restamp(last, times[i])),
                ))
            }
            None => Some(Box::new(points.filter_map(move |p| {
                let t = u64::try_from(i128::from(p.t) + offset_ns).ok()?;
                Some(restamp(p, t))
            }))),
        }
    };
    Ok(match built {
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        } => Built::Series {
            series: series
                .into_iter()
                .filter_map(|ls| {
                    restamped(ls.iter).map(|iter| LabeledSeries {
                        labels: ls.labels,
                        iter,
                    })
                })
                .collect(),
            metric_name,
            metric_name_for_error,
        },
        Built::Scalar(v) => Built::Scalar(v),
        Built::ScalarAt(points) => Built::ScalarAt(
            restamped(Box::new(points.into_iter()))
                .map(Iterator::collect)
                .unwrap_or_default(),
        ),
        Built::Materialized { result, name } => Built::Materialized { result, name },
    })
}

/// [`build_shifted`]'s result where the moved range is before the epoch:
/// no series.
fn shifted_empty<'a>(leaf: Leaf<'a>) -> Built<'a> {
    Built::Series {
        series: Vec::new(),
        metric_name: leaf.metric(),
        metric_name_for_error: None,
    }
}

/// A leaf a process group's members are read for one by one.
#[derive(Clone, Copy)]
enum Leaf<'e> {
    Call(&'e parser::Call),
    Selector(&'e parser::VectorSelector),
    /// A selector whose points' values are their samples' times, for
    /// `timestamp` ([`build_vector_selector_with`]'s `sample_times`).
    SampleTimes(&'e parser::VectorSelector),
}

impl<'e> Leaf<'e> {
    /// The metric the leaf reads.
    fn metric(self) -> Option<&'e str> {
        match self {
            Leaf::Call(call) => match range_arg(call) {
                Some(Expr::MatrixSelector(sel)) => sel.vs.name.as_deref(),
                _ => None,
            },
            Leaf::Selector(sel) | Leaf::SampleTimes(sel) => sel.name.as_deref(),
        }
    }

    /// What a point of the leaf reads (`per_source::Window`).
    fn window(self, mode: RateMode) -> Window {
        let raw = matches!(mode, RateMode::Raw);
        match self {
            Leaf::Call(call) => {
                let range = match range_arg(call) {
                    Some(Expr::MatrixSelector(sel)) => sel.range.as_nanos() as u64,
                    _ => 0,
                };
                match (call.func.name, raw) {
                    ("irate", false) => Window::Step,
                    ("irate", true) => Window::Point,
                    _ => Window::Range(range),
                }
            }
            Leaf::Selector(_) | Leaf::SampleTimes(_) if raw => Window::Point,
            Leaf::Selector(_) | Leaf::SampleTimes(_) => Window::Stale,
        }
    }

    /// Whether the leaf reads `name` as a counter in `source`.
    fn reads_counter(self, source: &dyn DataSource, name: &str) -> bool {
        match self {
            Leaf::Call(call) => match call.func.name {
                "rate" | "irate" | "increase" => true,
                "deriv" => source.counter_names().iter().any(|n| n == name),
                // `gauge_or_counter_values` reads a gauge where there is one.
                f if is_range_fn(f) => !source.gauge_names().iter().any(|n| n == name),
                _ => false,
            },
            Leaf::Selector(_) | Leaf::SampleTimes(_) => false,
        }
    }

    /// Whether `source` holds `name` as the kind the leaf reads, so reading
    /// it can give series rather than "not found" or "wrong kind".
    fn held_by(self, source: &dyn DataSource, name: &str) -> bool {
        let counter = || source.counter_names().iter().any(|n| n == name);
        let gauge = || source.gauge_names().iter().any(|n| n == name);
        match self {
            Leaf::Call(call) => match call.func.name {
                "rate" | "irate" | "increase" => counter(),
                "deriv" => counter() || gauge(),
                f if is_range_fn(f) => counter() || gauge(),
                _ => gauge(),
            },
            Leaf::Selector(_) | Leaf::SampleTimes(_) => gauge(),
        }
    }

    fn build<'a>(self, ctx: &Ctx<'a>) -> Result<Built<'a>, QueryError>
    where
        'e: 'a,
    {
        match self {
            Leaf::Call(call) => build_call(ctx, call),
            Leaf::Selector(sel) => build_vector_selector(ctx, sel),
            Leaf::SampleTimes(sel) => build_vector_selector_with(ctx, sel, true),
        }
    }
}

/// `leaf`'s series over sources some of which form process groups: the
/// recordings of one member as one evaluation, and each group's members one
/// by one, combined per series (S9, [`per_source`]).
fn build_per_source<'a, 'e>(
    ctx: &Ctx<'a>,
    groups: &'a SourceGroups,
    leaf: Leaf<'e>,
) -> Result<Built<'a>, QueryError>
where
    'e: 'a,
{
    if let Leaf::Call(call) = leaf {
        if let Some((series, _)) = batch_rates(ctx, call, None) {
            return Ok(Built::Series {
                series,
                metric_name: leaf.metric(),
                metric_name_for_error: leaf.metric().map(str::to_string),
            });
        }
    }
    let Some(name) = leaf.metric() else {
        // The errors the single-source path gives these shapes.
        return Err(match leaf {
            Leaf::Call(call) => match range_arg(call) {
                None => QueryError::Unsupported(format!(
                    "function {} requires arguments",
                    call.func.name
                )),
                Some(Expr::MatrixSelector(_)) => {
                    QueryError::ParseError("Matrix selector missing name".to_string())
                }
                Some(_) => QueryError::Unsupported(format!(
                    "function {} requires a matrix-selector argument",
                    call.func.name
                )),
            },
            Leaf::Selector(_) | Leaf::SampleTimes(_) => {
                QueryError::ParseError("Vector selector missing name".to_string())
            }
        });
    };
    let collect = |built: Built<'_>| -> Vec<(crate::labels::Labels, Vec<super::Point>)> {
        match built {
            Built::Series { series, .. } => series
                .into_iter()
                .map(|ls| (ls.labels, ls.iter.collect()))
                .collect(),
            Built::Scalar(_) | Built::ScalarAt(_) | Built::Materialized { .. } => Vec::new(),
        }
    };
    let mut out: Vec<(crate::labels::Labels, Vec<super::Point>)> = Vec::new();
    // A recording that does not hold the leaf's metric as the kind it reads
    // adds no series and is not read: read alone, it would answer "not
    // found" for a name other recordings hold. When none holds it, the
    // whole source answers, with the error a single source would give.
    let held = |source: &dyn DataSource| leaf.held_by(source, name);
    let any = groups.parts.iter().any(|p| match p {
        per_source::Part::Single(s) => held(s.as_ref()),
        per_source::Part::Group(members) => members.iter().any(|m| held(m.source.as_ref())),
    });
    if !any {
        // Each part read whole, those that hold the metric: with a process
        // group left out, a metric only it holds gives no series.
        if groups.partial {
            for whole in &groups.wholes {
                if held_somewhere(whole.as_ref(), name).is_ok() {
                    out.extend(collect(leaf.build(&ctx.over(whole.as_ref()))?));
                }
            }
            return Ok(Built::Series {
                series: out
                    .into_iter()
                    .map(|(labels, points)| LabeledSeries::new(labels, points.into_iter()))
                    .collect(),
                metric_name: leaf.metric(),
                metric_name_for_error: None,
            });
        }
        out.extend(collect(leaf.build(&ctx.over(ctx.source))?));
    }
    let window = leaf.window(ctx.rate_mode);
    let step_ns = ctx.step_ns;
    let eval = ctx.eval_timestamps.clone();
    let window_ns = move |t: u64, interval_ns: u64| -> u64 {
        match window {
            Window::Range(r) => r,
            Window::Step => match &eval {
                Some(points) => {
                    let i = points.partition_point(|&p| p < t);
                    i.checked_sub(1).map_or(step_ns, |j| t - points[j])
                }
                None => step_ns,
            },
            Window::Stale => step_ns.max(interval_ns),
            Window::Point => 0,
        }
    };
    for part in groups.parts.iter().filter(|_| any) {
        let members: Vec<&per_source::Member> = match part {
            per_source::Part::Single(source) => {
                if held(source.as_ref()) {
                    out.extend(collect(leaf.build(&ctx.over(source.as_ref()))?));
                }
                continue;
            }
            per_source::Part::Group(members) => {
                members.iter().filter(|m| held(m.source.as_ref())).collect()
            }
        };
        // A range function that reads a window's values as they are
        // (`resets`, `changes`, `delta`, `predict_linear`, `deriv`, `idelta`
        // and the `*_over_time` functions) reads each source's epochs as one
        // member, so a window spanning a restart holds the rows on both
        // sides of it, as Prometheus reads them. `rate`, `irate` and
        // `increase` keep each epoch apart: a restart is a counter reset.
        // Different sources are still members apart, one answering each
        // point.
        let joined: Vec<per_source::Member>;
        let members: Vec<&per_source::Member> = match leaf {
            Leaf::Call(call) if joins_epochs(call.func.name) => {
                joined = per_source::join_epochs(&members);
                joined.iter().collect()
            }
            _ => members,
        };
        if members.is_empty() {
            continue;
        }
        let interval_ns = |m: &per_source::Member| -> u64 {
            let s = if leaf.reads_counter(m.source.as_ref(), name) {
                m.source.counter_interval(name)
            } else {
                m.source.gauge_interval(name)
            };
            (s * 1e9) as u64
        };
        // S3's rank: finest first, then the tie rule (`Member::cmp_ties`).
        let mut ranked: Vec<(u64, &per_source::Member)> =
            members.iter().map(|m| (interval_ns(m), *m)).collect();
        ranked.sort_by(|(ia, a), (ib, b)| {
            ia.cmp(ib).then_with(|| a.cmp_ties(b)).then(a.lo.cmp(&b.lo))
        });
        if let Some(range_ns) = group_increase_range(ctx, leaf).filter(|_| ranked.len() > 1) {
            let selection = match leaf {
                Leaf::Call(call) => match call.args.args.first().map(|a| &**a) {
                    Some(Expr::MatrixSelector(sel)) => Selection::new(Some(name), &sel.vs.matchers),
                    _ => unreachable!("group_increase_range takes a matrix selector"),
                },
                Leaf::Selector(_) | Leaf::SampleTimes(_) => {
                    unreachable!("group_increase_range takes a call")
                }
            };
            let times: Vec<u64> = match &ctx.eval_timestamps {
                Some(points) => points
                    .iter()
                    .copied()
                    .filter(|t| (ctx.start_ns..=ctx.end_ns).contains(t))
                    .collect(),
                None if ctx.step_ns == 0 => vec![ctx.start_ns],
                None => (ctx.start_ns..=ctx.end_ns)
                    .step_by(usize::try_from(ctx.step_ns).unwrap_or(usize::MAX))
                    .collect(),
            };
            let (Some(&first), Some(&last)) = (times.first(), times.last()) else {
                continue;
            };
            let rows = ranked
                .iter()
                .map(|&(interval_ns, m)| {
                    group_increase_rows(m, name, &selection, (first, last), range_ns, interval_ns)
                })
                .collect();
            out.extend(super::group_increase::increase(rows, &times, range_ns));
            continue;
        }
        // Every member is read over the whole range: a grid point
        // interpolates between rows on either side of its window's edges,
        // however far apart they are, so a narrower read can change a point.
        let mut evaluated = Vec::with_capacity(ranked.len());
        for (interval_ns, m) in ranked {
            let tap = Tap::new(m.source.clone(), m.lo, m.hi).with_context(m.raw.clone());
            // Each series' first row after the end is read from the member's
            // source within its span, not through `tap`: S3 bounds the rows
            // past a read that decide coverage, and the tap would take it as
            // one of them.
            let member = Ctx {
                next_source: Some((m.source.as_ref(), (m.lo, m.hi))),
                ..ctx.over(&tap)
            };
            let series = collect(leaf.build(&member)?);
            evaluated.push(MemberSeries::new(series, tap.take_rows(), interval_ns));
        }
        out.extend(per_source::combine(
            evaluated,
            &window_ns,
            matches!(ctx.rate_mode, RateMode::Raw),
            matches!(leaf, Leaf::Selector(_) | Leaf::SampleTimes(_)),
        ));
    }
    let metric_name = match leaf {
        Leaf::Call(call) if call.func.name == "deriv" => Some("deriv"),
        Leaf::Call(call) if is_range_fn(call.func.name) => None,
        _ => Some(name),
    };
    Ok(Built::Series {
        series: out
            .into_iter()
            .map(|(labels, points)| LabeledSeries::new(labels, points.into_iter()))
            .collect(),
        metric_name,
        metric_name_for_error: Some(name.to_string()),
    })
}

/// The `[range]` of `leaf` when it is a grid `increase` of a matrix
/// selector, which over a group of several members is evaluated by
/// [`super::group_increase`]. An `offset` or `@` is applied around it
/// ([`build_shifted`]).
fn group_increase_range(ctx: &Ctx<'_>, leaf: Leaf<'_>) -> Option<u64> {
    let Leaf::Call(call) = leaf else {
        return None;
    };
    if call.func.name != "increase" || !matches!(ctx.rate_mode, RateMode::Grid) {
        return None;
    }
    match call.args.args.first().map(|a| &**a) {
        Some(Expr::MatrixSelector(sel)) => Some(sel.range.as_nanos() as u64),
        _ => None,
    }
}

/// Member `m`'s samples of counter `name` for a group `increase` over
/// `[range]` evaluated from `start_ns` to `end_ns`: its rows within its
/// span from the start less the `[range]` and two reaches to the end, and
/// each series' first row after the end (`next_samples`).
fn group_increase_rows(
    m: &per_source::Member,
    name: &str,
    selection: &Selection,
    (start_ns, end_ns): (u64, u64),
    range_ns: u64,
    interval_ns: u64,
) -> super::group_increase::MemberRows {
    let reach = crate::batch_rate::interval_reach(interval_ns as f64 / 1e9);
    let from = start_ns
        .saturating_sub(range_ns.saturating_add(reach.saturating_mul(2)))
        .max(m.lo);
    let to = end_ns.min(m.hi);
    let mut series: Vec<(crate::labels::Labels, Vec<crate::types::CounterSample>)> = match (from
        <= to)
        .then(|| m.source.counter_streams(name, &selection.filter, from, to))
        .flatten()
    {
        Some(streams) => streams
            .into_iter()
            .filter(|s| selection.selects(&s.labels))
            .map(|s| {
                let samples = s
                    .samples
                    .filter(|x| (m.lo..=m.hi).contains(&x.ts))
                    .collect();
                (s.labels, samples)
            })
            .collect(),
        None => Vec::new(),
    };
    let labels: Vec<crate::labels::Labels> = series.iter().map(|(l, _)| l.clone()).collect();
    let want: std::collections::HashSet<&crate::labels::Labels> = labels.iter().collect();
    let mut next = next_samples(
        m.source.as_ref(),
        name,
        &selection.filter,
        (m.lo, m.hi),
        end_ns,
        &want,
    );
    for (labels, samples) in series.iter_mut() {
        if let Some(s) = next.remove(labels) {
            samples.push(s);
        }
    }
    super::group_increase::MemberRows {
        epoch: m.epoch.clone(),
        interval_ns,
        series,
    }
}

#[cfg(test)]
mod depth_tests {
    use super::join_depth;

    /// Aggregations and operators between two series sets count; a scalar
    /// operand and a function do not.
    #[test]
    fn join_depth_counts_nested_joins() {
        for (query, depth) in [
            ("rate(x[1m])", 0),
            ("x * 2", 0),
            ("sum(x)", 1),
            ("a + b", 1),
            ("2 * (a + b)", 1),
            ("(a + b) + c", 2),
            ("sum(a + b) + c", 3),
            ("sum(irate(x[1m])) / sum(irate(y[1m]))", 2),
        ] {
            let expr = promql_parser::parser::parse(query).unwrap();
            assert_eq!(join_depth(&expr), depth, "{query}");
        }
    }
}

#[cfg(test)]
mod window_tests {
    use super::{merge_windows, window_at};

    /// Edges whose windows come within a lookback of each other are read
    /// as one window, and others apart; each edge reads the window holding
    /// it.
    #[test]
    fn windows_within_a_lookback_merge() {
        let windows = merge_windows(
            [500, 100, 260, 1000]
                .into_iter()
                .map(|at| (at - 60, at + 60))
                .collect(),
            40,
        );
        assert_eq!(windows, vec![(40, 320), (440, 560), (940, 1060)]);
        assert_eq!(window_at(&windows, 100), (40, 320));
        assert_eq!(window_at(&windows, 260), (40, 320));
        assert_eq!(window_at(&windows, 500), (440, 560));
        assert_eq!(window_at(&windows, 1000), (940, 1060));
    }
}
