// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

// TODO(mattklein123): Write a fuzzer for this file.

#[cfg(test)]
#[path = "./prom_test.rs"]
mod prom_test;

use super::metric::{
  CounterType,
  HistogramBucket,
  HistogramData,
  Metric,
  MetricId,
  MetricSource,
  MetricType,
  MetricValue,
  ParseError,
  ParsedMetric,
  SummaryBucket,
  SummaryData,
  TagValue,
  unwrap_timestamp,
};
use super::prom_native;
use bd_log_util::warn_every;
use bd_proto::protos::prometheus::prompb;
use bd_server_stats::stats::{Collector, Scope};
use bytes::{BufMut, Bytes, BytesMut};
use config::inflow::v1::prom_remote_write::prom_remote_write_server_config::ParseConfig;
use itertools::Itertools;
use parking_lot::Mutex;
use prometheus::{IntCounter, IntCounterVec};
use prompb::remote::WriteRequest;
use prompb::types::metric_metadata::MetricType as PromMetricType;
use prompb::types::{Exemplar, Histogram, Label, MetricMetadata, Sample, TimeSeries};
use protobuf::{Chars, EnumOrUnknown};
use pulse_protobuf::protos::pulse::config;
use std::collections::BTreeMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::Instant;
use time::ext::NumericalDuration;

type HashMap<Key, Value> = std::collections::HashMap<Key, Value, ahash::RandomState>;

// https://docs.google.com/document/d/1LPhVRSFkGNSuU1fBd81ulhsCPR4hkSZyyBj1SZ8fWOM/edit#heading=h.hfqkr2527w2g
const STALE_MARKER_BITS: u64 = 0x7ff0_0000_0000_0002;

pub fn prom_name(
  input: &Bytes,
  translate_dot_colon_to: u8,
  convert_name: bool,
  source: &MetricSource,
) -> Bytes {
  if convert_name {
    match source {
      MetricSource::Carbon(_)
      | MetricSource::Statsd(_)
      | MetricSource::Aggregation { prom_source: false }
      | MetricSource::Otlp => {
        let mut b = BytesMut::with_capacity(input.len());
        for c in input {
          let new_c: u8 = match *c {
            // Statsd to prom separator.
            b'.' | b':' => translate_dot_colon_to,
            // "[^a-zA-Z0-9:_]" are valid.
            b'_' => b'_',
            c if c.is_ascii_digit() => c,
            c if c.is_ascii_lowercase() => c,
            c if c.is_ascii_uppercase() => c,
            // All invalid convert to underscore.
            _ => b'_',
          };
          b.put_u8(new_c);
        }
        b.freeze()
      },
      MetricSource::PromRemoteWrite | MetricSource::Aggregation { prom_source: true } => {
        input.clone()
      },
    }
  } else {
    input.clone()
  }
}

// Convert stale marker bits to an f64. Note, this produces NaN which will never compare equal in
// Rust.
#[must_use]
pub const fn prom_stale_marker() -> f64 {
  f64::from_bits(STALE_MARKER_BITS)
}

// Because NaN never compares equal in Rust, in order to write tests we have to implement our own
// equality where it matters and consider two values that each contain the stale marker to be
// equal.
#[must_use]
pub fn f64_or_stale_marker_eq(lhs: f64, rhs: f64) -> bool {
  lhs == rhs || (lhs.to_bits() == STALE_MARKER_BITS && rhs.to_bits() == STALE_MARKER_BITS)
}

#[must_use]
pub fn make_label(name: Chars, value: Chars) -> Label {
  Label {
    name,
    value,
    ..Default::default()
  }
}

#[must_use]
pub fn make_timeseries(
  name: Chars,
  mut labels: Vec<Label>,
  value: f64,
  timestamp: i64,
  extra_labels: Vec<Label>,
) -> TimeSeries {
  labels.push(make_label("__name__".into(), name));
  labels.extend(extra_labels);
  labels.sort_unstable_by(|a, b| a.name.cmp(&b.name));
  TimeSeries {
    labels,
    samples: vec![Sample {
      value,
      timestamp,
      ..Default::default()
    }],
    ..Default::default()
  }
}

// Convert from prom metric type to internal metric type.
pub fn prom_metric_type_to_internal_metric_type(
  prom_metric_type: EnumOrUnknown<PromMetricType>,
  parse_config: &ParseConfig,
) -> Result<MetricType, ParseError> {
  match prom_metric_type
    .enum_value()
    .map_err(|_| ParseError::InvalidType)?
  {
    PromMetricType::COUNTER => {
      if parse_config.counter_as_delta {
        Ok(MetricType::Counter(CounterType::Delta))
      } else {
        Ok(MetricType::Counter(CounterType::Absolute))
      }
    },
    PromMetricType::DIRECTCOUNTER => Ok(MetricType::Counter(CounterType::Delta)),
    PromMetricType::DELTAGAUGE => Ok(MetricType::DeltaGauge),
    PromMetricType::DIRECTGAUGE => Ok(MetricType::DirectGauge),
    PromMetricType::GAUGE => Ok(MetricType::Gauge),
    PromMetricType::SUMMARY => {
      if parse_config.summary_as_timer {
        Ok(MetricType::Timer)
      } else {
        Ok(MetricType::Summary)
      }
    },
    PromMetricType::TIMER => Ok(MetricType::Timer),
    PromMetricType::BULKTIMER => Ok(MetricType::BulkTimer),
    PromMetricType::HISTOGRAM => Ok(MetricType::Histogram),
    _ => Err(ParseError::InvalidType),
  }
}

// Convert from internal metric type to prom metric type.
fn internal_metric_type_to_prom_metric_type(t: MetricType) -> PromMetricType {
  #[allow(clippy::match_same_arms)]
  match t {
    MetricType::Counter(CounterType::Absolute) => PromMetricType::COUNTER,
    MetricType::Counter(CounterType::Delta) => PromMetricType::DIRECTCOUNTER,
    MetricType::DeltaGauge => PromMetricType::DELTAGAUGE,
    MetricType::DirectGauge => PromMetricType::DIRECTGAUGE,
    MetricType::Gauge => PromMetricType::GAUGE,
    MetricType::Histogram | MetricType::ExponentialHistogram => PromMetricType::HISTOGRAM,
    MetricType::Timer => PromMetricType::TIMER,
    MetricType::Summary => PromMetricType::SUMMARY,
    MetricType::BulkTimer => PromMetricType::BULKTIMER,
  }
}

fn make_remote_write_error(family_name: &[u8], message: &str) -> ParseError {
  ParseError::PromRemoteWrite(format!(
    "{}: {}",
    String::from_utf8_lossy(family_name),
    message
  ))
}

//
// InProgressHistogramData
//

// A histogram that is currently being built from incoming data.
#[derive(Default, Debug)]
struct InProgressHistogramData {
  buckets: Vec<HistogramBucket>,
  sample_count: Option<f64>,
  sample_sum: Option<f64>,
  saw_inf: bool,
  saw_count: bool,
}

//
// HistogramDataType
//

// For incoming histogram data being parsed, whether it refers to bucket info, total count, or
// total sum
#[derive(Clone, Copy)]
enum HistogramDataType {
  Bucket,
  Count,
  Sum,
}

//
// InProgressHistogram
//

// Tracks a complete histogram being parsed, including common tags, as well as data for every
// incoming timestamp.
#[derive(Default, Debug)]
struct InProgressHistogram {
  histograms: HashMap<
    Vec<TagValue>,
    // BTreeMap is used here so that timestamps are sorted, regardless of input order.
    // TODO(mattklein123): Technically the "spec" says they should be in timestamp order so we
    // could probably just fail if out of order but we do this for now.
    BTreeMap<i64, InProgressHistogramData>,
  >,
}

//
// SummaryDataType
//

// For incoming summary data being parsed, whether it refers to quantile info, total count, or total
// sum.
#[derive(Clone, Copy)]
enum SummaryDataType {
  Quantile,
  Count,
  Sum,
}

//
// InProgressSummaryData
//

// A summary that is currently being built from incoming data.
#[derive(Default)]
struct InProgressSummaryData {
  quantiles: Vec<SummaryBucket>,
  sample_count: Option<f64>,
  sample_sum: Option<f64>,
}

//
// InProgressSummary
//

// Tracks a complete summary being parsed, including common tags, as well as data for every
// incoming timestamp.
#[derive(Default)]
struct InProgressSummary {
  summaries: HashMap<
    Vec<TagValue>,
    // BTreeMap is used here so that timestamps are sorted, regardless of input order.
    // TODO(mattklein123): Technically the "spec" says they should be in timestamp order so we
    // could probably just fail if out of order but we do this for now.
    BTreeMap<i64, InProgressSummaryData>,
  >,
}

//
// InProgressMetric
//

// A metric family currently being parsed. "Simple" metrics only need the type, however histograms
// are parsed across multiple time series so we have to maintain state during ingestion.
enum InProgressMetric {
  Simple(Option<MetricType>),
  Histogram(InProgressHistogram),
  Summary(InProgressSummary),
}

//
// ChangedTypeTracker
//

#[allow(clippy::zero_sized_map_values)] // entry API
pub struct ChangedTypeTracker {
  changed_type: IntCounterVec,
  native_histogram_dropped: IntCounterVec,
  native_histogram_downscaled: IntCounter,
  family_names: Mutex<HashMap<Chars, ()>>,
}

impl ChangedTypeTracker {
  #[must_use]
  pub fn new(scope: &Scope) -> Self {
    Self {
      changed_type: scope.counter_vec("changed_type", &["family_name"]),
      native_histogram_dropped: scope.counter_vec("native_histogram_dropped", &["reason"]),
      native_histogram_downscaled: scope.counter("native_histogram_downscaled"),
      family_names: Mutex::default(),
    }
  }

  #[must_use]
  pub fn new_for_test() -> Self {
    Self::new(&Collector::default().scope("test"))
  }

  pub(crate) fn native_downscaled(&self) {
    self.native_histogram_downscaled.inc();
  }

  pub(crate) fn native_dropped(&self, reason: &'static str) {
    self
      .native_histogram_dropped
      .with_label_values(&[reason])
      .inc();
    warn_every!(
      1.minutes(),
      "cannot export native histogram to Prometheus: {reason}"
    );
  }

  fn changed_type_warning(&self, family_name: &Chars, old: PromMetricType, new: PromMetricType) {
    // In order to prevent unbounded label growth we limit to 100 labels. This is not optimal in
    // the sense that these labels will live for the process lifetime. It would be better to
    // implement a custom collector gather plugin which expires old labels, but this is good
    // enough for now. Using a Cuckoo filter vs. a set would also be better but also good enough
    // for now.
    {
      let mut family_names = self.family_names.lock();
      let len = family_names.len();
      let label = match family_names.entry(family_name.clone()) {
        Entry::Occupied(occupied) => occupied.key().clone(),
        Entry::Vacant(vacant) => {
          if len < 100 {
            vacant.insert_entry(()).key().clone()
          } else {
            "other".into()
          }
        },
      };
      self.changed_type.with_label_values(&[&label]).inc();
    }

    warn_every!(
      15.seconds(),
      "mismatched metric types for {family_name}: {old:?} != {new:?}"
    );
  }
}

// Given the tags and samples for an incoming timeseries that is part of a summary, collect the
// samples into the in progress state.
fn process_in_progress_summary(
  family_name: &[u8],
  summary: &mut InProgressSummary,
  data_type: SummaryDataType,
  mut tags: Vec<TagValue>,
  samples: Vec<Sample>,
) -> Result<(), ParseError> {
  let maybe_quantile = if matches!(data_type, SummaryDataType::Quantile) {
    let (quantile_tag_index, quantile_tag_value) = tags
      .iter()
      .find_position(|t| t.tag.as_ref() == b"quantile")
      .unwrap();
    let quantile: f64 = std::str::from_utf8(&quantile_tag_value.value)
      .map_err(|_| make_remote_write_error(family_name, "invalid quantile tag"))?
      .parse::<f64>()
      .map_err(|_| make_remote_write_error(family_name, "invalid quantile tag"))?;
    if !quantile.is_finite() {
      return Err(make_remote_write_error(family_name, "invalid quantile tag"));
    }
    tags.swap_remove(quantile_tag_index);
    Some(quantile)
  } else {
    None
  };

  // At this point, the "quantile" tag has been removed if applicable. Now sort the remaining tags
  // so we have a stable hash key.
  tags.sort_unstable();
  let timeseries = summary.summaries.entry(tags).or_default();

  // Push the samples into the relevant entry for the given timestamp.
  for sample in samples {
    let data = timeseries.entry(sample.timestamp).or_default();
    match data_type {
      SummaryDataType::Quantile => data.quantiles.push(SummaryBucket {
        quantile: maybe_quantile.unwrap(),
        value: sample.value,
      }),
      SummaryDataType::Count => {
        if data.sample_count.is_some() {
          return Err(make_remote_write_error(
            family_name,
            "duplicate summary count",
          ));
        }
        data.sample_count = Some(sample.value);
      },
      SummaryDataType::Sum => {
        if data.sample_sum.is_some() {
          return Err(make_remote_write_error(
            family_name,
            "duplicate summary sum",
          ));
        }
        data.sample_sum = Some(sample.value);
      },
    }
  }

  Ok(())
}

// Given the tags and samples for an incoming timeseries that is part of a histogram, collect the
// samples into the in progress state.
fn process_in_progress_histogram(
  family_name: &[u8],
  histogram: &mut InProgressHistogram,
  data_type: HistogramDataType,
  mut tags: Vec<TagValue>,
  samples: Vec<Sample>,
) -> Result<(), ParseError> {
  let (new_data_type, maybe_le) = match data_type {
    HistogramDataType::Bucket => {
      // Find the "le" tag, and fail if it does not exist.
      let (le_tag_index, le_tag) = tags
        .iter()
        .enumerate()
        .find(|(_, tag)| tag.tag == "le")
        .ok_or_else(|| make_remote_write_error(family_name, "missing le tag"))?;

      // Special case the +Inf bucket.
      if le_tag.value.as_ref() == b"+Inf" {
        tags.swap_remove(le_tag_index);
        (HistogramDataType::Count, None)
      } else {
        let le = std::str::from_utf8(&le_tag.value)
          .map_err(|_| make_remote_write_error(family_name, "invalid le tag"))?
          .parse::<f64>()
          .map_err(|_| make_remote_write_error(family_name, "invalid le tag"))?;
        if !le.is_finite() {
          return Err(make_remote_write_error(family_name, "invalid le tag"));
        }
        tags.swap_remove(le_tag_index);
        (HistogramDataType::Bucket, Some(le))
      }
    },
    HistogramDataType::Count | HistogramDataType::Sum => (data_type, None),
  };

  // At this point, the "le" tag has been removed if applicable. Now sort the remaining tags so we
  // have a stable hash key.
  tags.sort_unstable();
  let timeseries = histogram.histograms.entry(tags).or_default();

  // Push the samples into the relevant entry for the given timestamp.
  for sample in samples {
    let data = timeseries.entry(sample.timestamp).or_default();
    match new_data_type {
      HistogramDataType::Bucket => {
        data.buckets.push(HistogramBucket {
          le: maybe_le.unwrap(),
          count: sample.value,
        });
      },
      HistogramDataType::Count => {
        if matches!(data_type, HistogramDataType::Bucket) {
          if data.saw_inf {
            return Err(make_remote_write_error(family_name, "duplicate +Inf"));
          }
          data.saw_inf = true;
        } else {
          if data.saw_count {
            return Err(make_remote_write_error(family_name, "duplicate _count"));
          }
          data.saw_count = true;
        }

        if data.sample_count.is_some_and(|current_sample_count| {
          (current_sample_count - sample.value).abs() > f64::EPSILON
        }) {
          return Err(make_remote_write_error(
            family_name,
            "mismatch +Inf and _count",
          ));
        }

        data.sample_count = Some(sample.value);
      },
      HistogramDataType::Sum => {
        if data.sample_sum.is_some() {
          return Err(make_remote_write_error(family_name, "duplicate _sum"));
        }
        data.sample_sum = Some(sample.value);
      },
    }
  }

  Ok(())
}

// Given in progress summary data, attempt to finalize and fail if not possible.
fn in_progress_summary_data_to_summary_data(
  family_name: &[u8],
  mut in_progress: InProgressSummaryData,
) -> Result<SummaryData, ParseError> {
  in_progress
    .quantiles
    .sort_unstable_by(|a, b| a.quantile.partial_cmp(&b.quantile).unwrap());
  for i in 0 .. in_progress.quantiles.len() {
    if i == 0 {
      continue;
    }
    let current = &in_progress.quantiles[i];
    let previous = &in_progress.quantiles[i - 1];
    // Make sure that quantile is > previous quantile (checks for duplicates after the sort).
    if current.quantile <= previous.quantile {
      return Err(make_remote_write_error(
        family_name,
        "duplicate quantile value",
      ));
    }
  }

  let Some(sample_count) = in_progress.sample_count else {
    return Err(make_remote_write_error(
      family_name,
      "sample count not provided",
    ));
  };
  let Some(sample_sum) = in_progress.sample_sum else {
    return Err(make_remote_write_error(
      family_name,
      "sample sum not provided",
    ));
  };

  Ok(SummaryData {
    quantiles: in_progress.quantiles,
    sample_count,
    sample_sum,
  })
}

// Given in progress histogram data, attempt to finalize and fail if not possible.
fn in_progress_histogram_data_to_histogram_data(
  family_name: &[u8],
  mut in_progress: InProgressHistogramData,
) -> Result<HistogramData, ParseError> {
  if !in_progress.saw_count || !in_progress.saw_inf {
    return Err(make_remote_write_error(
      family_name,
      "_count or +Inf not provided",
    ));
  }

  if in_progress.buckets.is_empty() {
    return Err(make_remote_write_error(family_name, "empty buckets"));
  }

  // The buckets might have come in different orders. Sort them by le.
  in_progress
    .buckets
    .sort_unstable_by(|a, b| a.le.partial_cmp(&b.le).unwrap());
  for i in 0 .. in_progress.buckets.len() {
    if i == 0 {
      continue;
    }
    let current = &in_progress.buckets[i];
    let previous = &in_progress.buckets[i - 1];
    // Make sure that le is > previous le (checks for duplicates after the sort).
    if current.le <= previous.le {
      return Err(make_remote_write_error(family_name, "duplicate le value"));
    }
    // Make sure count >= previous count.
    if current.count < previous.count {
      return Err(make_remote_write_error(family_name, "counts not ascending"));
    }
  }

  let sample_count = in_progress.sample_count.unwrap();
  if sample_count < in_progress.buckets[in_progress.buckets.len() - 1].count {
    return Err(make_remote_write_error(
      family_name,
      "sample count < final bucket",
    ));
  }

  Ok(HistogramData {
    buckets: in_progress.buckets,
    sample_count: in_progress.sample_count.unwrap(),
    sample_sum: in_progress
      .sample_sum
      .ok_or_else(|| make_remote_write_error(family_name, "sample sum not provided"))?,
  })
}

// Convert a timeseries to internal metrics.
fn timeseries_to_metrics(
  time_series: TimeSeries,
  metric_type_map: &mut HashMap<Bytes, InProgressMetric>,
  parse_config: &ParseConfig,
  native_metrics: &mut Vec<Metric>,
  errors: &mut Vec<ParseError>,
) -> Result<Vec<Metric>, ParseError> {
  let mut name = Bytes::default();
  let mut tags = Vec::<TagValue>::with_capacity(time_series.labels.len().saturating_sub(1));
  for label in time_series.labels {
    if &*label.name == "__name__" {
      name = label.value.into_bytes();
    } else {
      tags.push(TagValue {
        tag: label.name.into_bytes(),
        value: label.value.into_bytes(),
      });
    }
  }

  if !time_series.histograms.is_empty() {
    if name.is_empty() {
      return Err(make_remote_write_error(
        &name,
        "native histogram has no metric name",
      ));
    }
    // Native histograms are self-describing (field 4 of TimeSeries), even without metadata.
    // Decode them independently: a bad histogram must not hide valid neighbors.
    let id = MetricId::new(
      name.clone(),
      Some(MetricType::ExponentialHistogram),
      tags.clone(),
      false,
    )?;
    let mut histograms = Vec::new();
    for histogram in time_series.histograms {
      match prom_native::decode(&histogram) {
        Ok(histogram) => histograms.push(histogram),
        Err(reason) => errors.push(make_remote_write_error(&name, reason)),
      }
    }
    if time_series.samples.is_empty() && !time_series.exemplars.is_empty() {
      histograms.sort_by_key(|histogram| histogram.time_unix_nano);
      for exemplar in time_series
        .exemplars
        .into_iter()
        .filter_map(prom_native::decode_exemplar)
      {
        let index =
          histograms.partition_point(|point| point.time_unix_nano < exemplar.time_unix_nano);
        if let Some(point) = histograms
          .get_mut(index)
          .filter(|point| !point.stale && point.exemplars.len() < 128)
        {
          point.exemplars.push(exemplar);
        }
      }
    }
    native_metrics.extend(histograms.into_iter().map(|histogram| {
      Metric::new(
        id.clone(),
        None,
        histogram.time_unix_nano / 1_000_000_000,
        MetricValue::ExponentialHistogram(Box::new(histogram)),
      )
    }));
    if time_series.samples.is_empty() {
      return Ok(Vec::new());
    }
  }

  let mut ends_in_count = false;
  let mut ends_in_sum = false;
  let maybe_histogram = if name.ends_with(b"_bucket") {
    Some((
      &name[0 .. name.len() - "_bucket".len()],
      HistogramDataType::Bucket,
    ))
  } else if name.ends_with(b"_count") {
    ends_in_count = true;
    Some((
      &name[0 .. name.len() - "_count".len()],
      HistogramDataType::Count,
    ))
  } else if name.ends_with(b"_sum") {
    ends_in_sum = true;
    Some((
      &name[0 .. name.len() - "_sum".len()],
      HistogramDataType::Sum,
    ))
  } else {
    None
  };

  let mut override_metric_type = if let Some((family_name, data_type)) = maybe_histogram
    && let Some(InProgressMetric::Histogram(histogram)) = metric_type_map.get_mut(family_name)
  {
    if parse_config.flatten_histogram_and_summary {
      Some(None)
    } else {
      process_in_progress_histogram(family_name, histogram, data_type, tags, time_series.samples)?;
      return Ok(vec![]);
    }
  } else {
    None
  };

  let maybe_summary = if tags.iter().any(|t| t.tag.as_ref() == b"quantile") {
    Some((&name[..], SummaryDataType::Quantile))
  } else if ends_in_count {
    Some((
      &name[0 .. name.len() - "_count".len()],
      SummaryDataType::Count,
    ))
  } else if ends_in_sum {
    Some((&name[0 .. name.len() - "_sum".len()], SummaryDataType::Sum))
  } else {
    None
  };

  override_metric_type = if let Some((family_name, data_type)) = maybe_summary
    && let Some(InProgressMetric::Summary(summary)) = metric_type_map.get_mut(family_name)
  {
    if parse_config.flatten_histogram_and_summary {
      Some(None)
    } else {
      process_in_progress_summary(family_name, summary, data_type, tags, time_series.samples)?;
      return Ok(vec![]);
    }
  } else {
    override_metric_type
  };

  let mtype = if let Some(override_metric_type) = override_metric_type {
    override_metric_type
  } else {
    match metric_type_map.get(&name) {
      None => {
        log::trace!(
          "prom metric name '{}' not found in metadata, defaulting type to None",
          String::from_utf8_lossy(&name)
        );
        None
      },
      Some(InProgressMetric::Simple(mtype)) => *mtype,
      Some(InProgressMetric::Histogram(_) | InProgressMetric::Summary(_)) => {
        return Err(make_remote_write_error(
          &name,
          "invalid histogram or summary timeseries",
        ));
      },
    }
  };

  let id = MetricId::new(name, mtype, tags, false)?;
  let res: Vec<Metric> = time_series
    .samples
    .into_iter()
    .filter_map(|s| {
      let metric_value = if Some(MetricType::BulkTimer) == id.mtype() {
        if s.bulk_values.is_empty() {
          warn_every!(
            15.seconds(),
            "ignoring prom sample with empty bulk values: {id}"
          );
          return None;
        }

        MetricValue::BulkTimer(s.bulk_values)
      } else {
        MetricValue::Simple(s.value)
      };

      Some(Metric::new(
        id.clone(),
        if s.sample_rate == 0. {
          None
        } else {
          Some(s.sample_rate)
        },
        unwrap_prom_timestamp(s.timestamp).ok()?,
        metric_value,
      ))
    })
    .collect();
  Ok(res)
}

// Finalize an in progress histogram.
fn finalize_histogram(
  name: &Bytes,
  tags: &[TagValue],
  timestamp: i64,
  data: InProgressHistogramData,
) -> Result<Metric, ParseError> {
  Ok(Metric::new(
    MetricId::new(
      name.clone(),
      Some(MetricType::Histogram),
      tags.to_vec(),
      true,
    )?,
    None,
    unwrap_prom_timestamp(timestamp)?,
    MetricValue::Histogram(in_progress_histogram_data_to_histogram_data(name, data)?),
  ))
}

// Finalize an in progress summary.
fn finalize_summary(
  name: &Bytes,
  tags: &[TagValue],
  timestamp: i64,
  data: InProgressSummaryData,
) -> Result<Metric, ParseError> {
  Ok(Metric::new(
    MetricId::new(name.clone(), Some(MetricType::Summary), tags.to_vec(), true)?,
    None,
    unwrap_prom_timestamp(timestamp)?,
    MetricValue::Summary(in_progress_summary_data_to_summary_data(name, data)?),
  ))
}

// Convert an incoming write request to a vector of internal metrics. Order of individual metrics
// is not currently preserved, however order of samples is preserved for a given metric.
pub fn from_write_request(
  write_request: WriteRequest,
  parse_config: &ParseConfig,
) -> (Vec<Metric>, Vec<ParseError>) {
  let mut errors = Vec::new();
  log::trace!(
    "received write request with {} metadata and {} timeseries",
    write_request.metadata.len(),
    write_request.timeseries.len()
  );
  let mut metric_type_map = write_request.metadata.into_iter().fold(
    HashMap::<Bytes, InProgressMetric>::default(),
    |mut map, m| {
      let metric_type: Option<MetricType> =
        prom_metric_type_to_internal_metric_type(m.type_, parse_config)
          .inspect_err(|_| {
            log::trace!(
              "family {} has invalid metric type: {:?}",
              m.metric_family_name,
              m.type_
            );
          })
          .ok();
      log::trace!(
        "found metric family: {}, type: {:?}",
        m.metric_family_name,
        metric_type
      );
      match map.entry(m.metric_family_name.into_bytes()) {
        Entry::Occupied(o) => {
          if !parse_config.ignore_duplicate_metadata {
            errors.push(make_remote_write_error(
              o.key(),
              "duplicate metric family name in metadata",
            ));
          }
        },
        Entry::Vacant(v) => {
          v.insert(match metric_type {
            Some(MetricType::Histogram) => {
              InProgressMetric::Histogram(InProgressHistogram::default())
            },
            Some(MetricType::Summary) => InProgressMetric::Summary(InProgressSummary::default()),
            _ => InProgressMetric::Simple(metric_type),
          });
        },
      }

      map
    },
  );

  let mut metrics = Vec::new();
  for time_series in write_request.timeseries {
    match timeseries_to_metrics(
      time_series,
      &mut metric_type_map,
      parse_config,
      &mut metrics,
      &mut errors,
    ) {
      Ok(parsed) => metrics.extend(parsed),
      Err(error) => errors.push(error),
    }
  }

  // Now we have to finalize any histograms that have been built.
  for (name, in_progress) in metric_type_map {
    match in_progress {
      InProgressMetric::Histogram(histogram) => {
        for (tags, samples) in histogram.histograms {
          for (timestamp, data) in samples {
            match finalize_histogram(&name, &tags, timestamp, data) {
              Ok(metric) => metrics.push(metric),
              Err(e) => errors.push(e),
            }
          }
        }
      },
      InProgressMetric::Summary(summary) => {
        for (tags, samples) in summary.summaries {
          for (timestamp, data) in samples {
            match finalize_summary(&name, &tags, timestamp, data) {
              Ok(metric) => metrics.push(metric),
              Err(e) => errors.push(e),
            }
          }
        }
      },
      InProgressMetric::Simple(_) => {},
    }
  }

  (metrics, errors)
}

// Normalize an incoming Prom timestamp.
fn unwrap_prom_timestamp(timestamp: i64) -> Result<u64, ParseError> {
  Ok(unwrap_timestamp(
    if timestamp == 0 {
      None
    } else {
      Some(u64::try_from(timestamp / 1000).map_err(|_| ParseError::InvalidTimestamp)?)
    },
  ))
}

// Given an internal metric, create the prom metric family name.
fn make_family_name(metric: &ParsedMetric, options: &ToWriteRequestOptions) -> Chars {
  let metric_name_to_use = prom_name(
    metric.metric().get_id().name(),
    b':',
    options.convert_name,
    metric.source(),
  );
  Chars::from_bytes(metric_name_to_use).unwrap_or_default()
}

enum WriteSampleValue {
  Simple(f64),
  Bulk(Vec<f64>),
}

fn timeseries_from_tags(tags: &[TagValue]) -> TimeSeries {
  TimeSeries {
    labels: tags
      .iter()
      .map(|tag| {
        make_label(
          Chars::from_bytes(tag.tag.clone()).unwrap_or_default(),
          Chars::from_bytes(tag.value.clone()).unwrap_or_default(),
        )
      })
      .collect(),
    ..Default::default()
  }
}

// Common timeseries creation for both simple metrics and histograms.
fn timeseries_common(
  timeseries_map: &mut HashMap<Vec<TagValue>, TimeSeries>,
  tags: Vec<TagValue>,
  value: WriteSampleValue,
  timestamp: u64,
  sample_rate: f64,
  options: &ToWriteRequestOptions,
) {
  let timeseries = timeseries_map
    .entry(tags)
    .or_insert_with_key(|tags| timeseries_from_tags(tags));

  if !matches!(options.metadata, MetadataType::Only) {
    let (value, bulk_values) = match value {
      WriteSampleValue::Simple(value) => (value, vec![]),
      WriteSampleValue::Bulk(bulk_values) => (0., bulk_values),
    };

    timeseries.samples.push(Sample {
      value,
      timestamp: i64::try_from(timestamp * 1000).unwrap(),
      sample_rate,
      bulk_values,
      ..Default::default()
    });
  }
}

// Expand a given summary into multiple component timeseries.
fn timeseries_for_summary_metric(
  metric: &ParsedMetric,
  timeseries_map: &mut HashMap<Vec<TagValue>, TimeSeries>,
  metadata_map: &mut HashMap<Chars, PromMetricType>,
  options: &ToWriteRequestOptions,
  changed_type_tracker: &ChangedTypeTracker,
) {
  let family_name = make_family_name(metric, options);
  update_metadata_map(metadata_map, &family_name, metric, changed_type_tracker);
  let summary = metric.metric().value.to_summary();
  for bucket in &summary.quantiles {
    timeseries_common(
      timeseries_map,
      final_tags_for_timeseries(
        metric.metric().get_id().tags().to_vec(),
        family_name.clone(),
        Some(TagValue {
          tag: "quantile".into(),
          value: bucket.quantile.to_string().into(),
        }),
        metric.source(),
        options,
      ),
      WriteSampleValue::Simple(bucket.value),
      metric.metric().timestamp,
      metric.metric().sample_rate.unwrap_or_default(),
      options,
    );
  }
  timeseries_common(
    timeseries_map,
    final_tags_for_timeseries(
      metric.metric().get_id().tags().to_vec(),
      format!("{family_name}_count").into(),
      None,
      metric.source(),
      options,
    ),
    WriteSampleValue::Simple(summary.sample_count),
    metric.metric().timestamp,
    metric.metric().sample_rate.unwrap_or_default(),
    options,
  );
  timeseries_common(
    timeseries_map,
    final_tags_for_timeseries(
      metric.metric().get_id().tags().to_vec(),
      format!("{family_name}_sum").into(),
      None,
      metric.source(),
      options,
    ),
    WriteSampleValue::Simple(summary.sample_sum),
    metric.metric().timestamp,
    metric.metric().sample_rate.unwrap_or_default(),
    options,
  );
}

// Expand a given histogram into multiple component timeseries.
fn timeseries_for_histogram_metric(
  metric: &ParsedMetric,
  timeseries_map: &mut HashMap<Vec<TagValue>, TimeSeries>,
  metadata_map: &mut HashMap<Chars, PromMetricType>,
  options: &ToWriteRequestOptions,
  changed_type_tracker: &ChangedTypeTracker,
) {
  let family_name = make_family_name(metric, options);
  update_metadata_map(metadata_map, &family_name, metric, changed_type_tracker);
  let histogram = metric.metric().value.to_histogram();
  for bucket in &histogram.buckets {
    timeseries_common(
      timeseries_map,
      final_tags_for_timeseries(
        metric.metric().get_id().tags().to_vec(),
        format!("{family_name}_bucket").into(),
        Some(TagValue {
          tag: "le".into(),
          value: bucket.le.to_string().into(),
        }),
        metric.source(),
        options,
      ),
      WriteSampleValue::Simple(bucket.count),
      metric.metric().timestamp,
      metric.metric().sample_rate.unwrap_or_default(),
      options,
    );
  }
  timeseries_common(
    timeseries_map,
    final_tags_for_timeseries(
      metric.metric().get_id().tags().to_vec(),
      format!("{family_name}_bucket").into(),
      Some(TagValue {
        tag: "le".into(),
        value: "+Inf".into(),
      }),
      metric.source(),
      options,
    ),
    WriteSampleValue::Simple(histogram.sample_count),
    metric.metric().timestamp,
    metric.metric().sample_rate.unwrap_or_default(),
    options,
  );
  timeseries_common(
    timeseries_map,
    final_tags_for_timeseries(
      metric.metric().get_id().tags().to_vec(),
      format!("{family_name}_count").into(),
      None,
      metric.source(),
      options,
    ),
    WriteSampleValue::Simple(histogram.sample_count),
    metric.metric().timestamp,
    metric.metric().sample_rate.unwrap_or_default(),
    options,
  );
  timeseries_common(
    timeseries_map,
    final_tags_for_timeseries(
      metric.metric().get_id().tags().to_vec(),
      format!("{family_name}_sum").into(),
      None,
      metric.source(),
      options,
    ),
    WriteSampleValue::Simple(histogram.sample_sum),
    metric.metric().timestamp,
    metric.metric().sample_rate.unwrap_or_default(),
    options,
  );
}

// Create the final tags for an outgoing timeseries.
fn final_tags_for_timeseries(
  mut tags: Vec<TagValue>,
  name: Chars,
  extra_tag: Option<TagValue>,
  source: &MetricSource,
  options: &ToWriteRequestOptions,
) -> Vec<TagValue> {
  for tag in &mut tags {
    tag.tag = prom_name(&tag.tag, b'_', options.convert_name, source);
  }

  tags.push(TagValue {
    tag: "__name__".into(),
    value: name.into_bytes(),
  });
  if let Some(extra_tag) = extra_tag {
    tags.push(extra_tag);
  }
  tags.sort_unstable();
  tags
}

fn update_metadata_map(
  metadata_map: &mut HashMap<Chars, PromMetricType>,
  family_name: &Chars,
  metric: &ParsedMetric,
  changed_type_tracker: &ChangedTypeTracker,
) {
  let prom_type = metric.metric().get_id().mtype().map_or(
    PromMetricType::UNKNOWN,
    internal_metric_type_to_prom_metric_type,
  );
  record_metadata(metadata_map, family_name, prom_type, changed_type_tracker);
}

fn record_metadata(
  metadata_map: &mut HashMap<Chars, PromMetricType>,
  family_name: &Chars,
  prom_type: PromMetricType,
  changed_type_tracker: &ChangedTypeTracker,
) {
  if let Some(old) = metadata_map.insert(family_name.clone(), prom_type) {
    if old != prom_type {
      changed_type_tracker.changed_type_warning(family_name, old, prom_type);
    }
  } else {
    log::trace!("added metadata for family {family_name}, type={prom_type:?}");
  }
}

// Create the timeseries for a "simple" (non-histogram/summary) metric.
fn timeseries_for_simple_metric(
  metric: ParsedMetric,
  timeseries_map: &mut HashMap<Vec<TagValue>, TimeSeries>,
  metadata_map: &mut HashMap<Chars, PromMetricType>,
  options: &ToWriteRequestOptions,
  changed_type_tracker: &ChangedTypeTracker,
) {
  let family_name = make_family_name(&metric, options);
  update_metadata_map(metadata_map, &family_name, &metric, changed_type_tracker);

  let (metric, source) = metric.into_metric();
  let (id, sample_rate, timestamp, value) = metric.into_parts();
  let (_, mtype, tags) = id.into_parts();
  timeseries_common(
    timeseries_map,
    final_tags_for_timeseries(tags, family_name, None, &source, options),
    // TODO(mattklein123): Should we make writing bulk timers vs. converting configurable?
    if Some(MetricType::BulkTimer) == mtype {
      let values = value.into_bulk_timer();
      debug_assert_ne!(values.len(), 0);
      WriteSampleValue::Bulk(values)
    } else {
      WriteSampleValue::Simple(value.to_simple())
    },
    timestamp,
    sample_rate.unwrap_or_default(),
    options,
  );
}

#[derive(Clone)]
pub enum MetadataType {
  Normal,
  Only,
  None,
}

#[derive(Clone)]
pub struct ToWriteRequestOptions {
  pub metadata: MetadataType,
  pub convert_name: bool,
}

pub(crate) fn native_series_tags(
  metric: &ParsedMetric,
  options: &ToWriteRequestOptions,
) -> (Chars, Vec<TagValue>) {
  let family = make_family_name(metric, options);
  let tags = final_tags_for_timeseries(
    metric.metric().get_id().tags().to_vec(),
    family.clone(),
    None,
    metric.source(),
    options,
  );
  (family, tags)
}

// Native samples are prepared before batching so the request-size split path does not repeat
// validation, schema selection, or normalization. Keep the ready sample shared across that split.
#[derive(Clone)]
#[expect(
  clippy::large_enum_variant,
  reason = "keep ordinary samples inline; boxing adds a per-sample allocation"
)]
pub enum RemoteWriteSample {
  Parsed(ParsedMetric),
  Native(Arc<PreparedNativeSample>),
}

impl RemoteWriteSample {
  pub(crate) fn received_at(&self) -> Instant {
    match self {
      Self::Parsed(sample) => sample.received_at(),
      Self::Native(sample) => sample.received_at,
    }
  }

  pub(crate) fn id(&self) -> &MetricId {
    match self {
      Self::Parsed(sample) => sample.metric().get_id(),
      Self::Native(sample) => &sample.id,
    }
  }
}

#[derive(Clone)]
pub struct PreparedNativeSample {
  pub(crate) id: MetricId,
  pub(crate) received_at: Instant,
  pub(crate) family: Chars,
  pub(crate) tags: Vec<TagValue>,
  pub(crate) point: NativePoint,
}

#[derive(Clone)]
pub(crate) struct NativePoint {
  pub(crate) wire: Histogram,
  pub(crate) exemplars: Vec<Exemplar>,
}

#[must_use]
pub fn to_write_request(
  metrics: Vec<ParsedMetric>,
  options: &ToWriteRequestOptions,
  changed_type_tracker: &ChangedTypeTracker,
) -> WriteRequest {
  to_write_request_with_native(
    metrics.into_iter().map(RemoteWriteSample::Parsed),
    options,
    changed_type_tracker,
  )
}

pub(crate) fn to_write_request_with_native(
  metrics: impl IntoIterator<Item = RemoteWriteSample>,
  options: &ToWriteRequestOptions,
  changed_type_tracker: &ChangedTypeTracker,
) -> WriteRequest {
  let mut metadata_map: HashMap<Chars, PromMetricType> = HashMap::default();
  let mut timeseries_map: HashMap<Vec<TagValue>, TimeSeries> = HashMap::default();
  let mut native_timeseries = HashMap::<Vec<TagValue>, Vec<NativePoint>>::default();
  for metric in metrics {
    let metric = match metric {
      RemoteWriteSample::Parsed(metric) => metric,
      RemoteWriteSample::Native(prepared) => {
        let PreparedNativeSample {
          family,
          tags,
          point,
          ..
        } = Arc::unwrap_or_clone(prepared);
        record_metadata(
          &mut metadata_map,
          &family,
          PromMetricType::HISTOGRAM,
          changed_type_tracker,
        );
        native_timeseries.entry(tags).or_default().push(point);
        continue;
      },
    };
    match metric.metric().get_id().mtype() {
      Some(MetricType::ExponentialHistogram) => {
        let (family, tags) = native_series_tags(&metric, options);
        if matches!(options.metadata, MetadataType::Only) {
          update_metadata_map(&mut metadata_map, &family, &metric, changed_type_tracker);
          native_timeseries.entry(tags).or_default();
          continue;
        }
        let MetricValue::ExponentialHistogram(histogram) = &metric.metric().value else {
          changed_type_tracker.native_dropped("type mismatch");
          continue;
        };
        match prom_native::encode(histogram) {
          Ok(wire) => {
            if wire.schema < histogram.scale && !histogram.stale {
              changed_type_tracker.native_downscaled();
            }
            update_metadata_map(&mut metadata_map, &family, &metric, changed_type_tracker);
            native_timeseries
              .entry(tags)
              .or_default()
              .push(NativePoint {
                wire,
                exemplars: prom_native::encode_exemplars(histogram),
              });
          },
          Err(reason) => changed_type_tracker.native_dropped(reason),
        }
      },
      Some(MetricType::Histogram) => {
        timeseries_for_histogram_metric(
          &metric,
          &mut timeseries_map,
          &mut metadata_map,
          options,
          changed_type_tracker,
        );
      },
      Some(MetricType::Summary) => {
        timeseries_for_summary_metric(
          &metric,
          &mut timeseries_map,
          &mut metadata_map,
          options,
          changed_type_tracker,
        );
      },
      _ => timeseries_for_simple_metric(
        metric,
        &mut timeseries_map,
        &mut metadata_map,
        options,
        changed_type_tracker,
      ),
    }
  }

  let metadata: Vec<MetricMetadata> = if matches!(options.metadata, MetadataType::None) {
    vec![]
  } else {
    metadata_map
      .into_iter()
      .map(|(metric_family_name, type_)| MetricMetadata {
        type_: type_.into(),
        metric_family_name,
        ..Default::default()
      })
      .collect()
  };

  WriteRequest {
    timeseries: timeseries_map
      .into_values()
      .chain(native_timeseries.into_iter().map(|(tags, mut points)| {
        // Keep the first point if distinct OTLP timestamps collapse to one millisecond. Keep
        // exemplars with their owning point through deduplication.
        points.sort_by_key(|point| point.wire.timestamp);
        points.dedup_by(|later, earlier| {
          if later.wire.timestamp != earlier.wire.timestamp {
            return false;
          }
          if later.wire != earlier.wire {
            changed_type_tracker
              .native_histogram_dropped
              .with_label_values(&["duplicate timestamp"])
              .inc();
          }
          true
        });

        let mut series = timeseries_from_tags(&tags);
        series.histograms.reserve(points.len());
        for point in points {
          series.histograms.push(point.wire);
          series.exemplars.extend(point.exemplars);
        }
        // Remote Write v1 receivers append exemplars in wire order, independently of points.
        // https://prometheus.io/docs/specs/native_histograms/#exemplars
        series.exemplars.sort_unstable_by(|a, b| {
          a.timestamp
            .cmp(&b.timestamp)
            .then_with(|| a.value.total_cmp(&b.value))
            .then_with(|| {
              a.labels
                .iter()
                .map(|label| (&label.name, &label.value))
                .cmp(b.labels.iter().map(|label| (&label.name, &label.value)))
            })
        });
        series.exemplars.dedup();
        series
      }))
      .collect(),
    metadata,
    ..Default::default()
  }
}
