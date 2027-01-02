// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

#[cfg(test)]
#[path = "./prom_native_test.rs"]
mod tests;

use super::metric::{CounterType, ExponentialBucket, ExponentialHistogramData, HistogramResetHint};
use super::prom::{make_label, prom_stale_marker};
use bd_otlp_metrics::exponential::MAX_EXPONENTIAL_BUCKETS;
use bd_otlp_metrics::protos::common::any_value::Value;
use bd_otlp_metrics::protos::common::{AnyValue, KeyValue};
use bd_otlp_metrics::protos::metrics::{Exemplar as OtlpExemplar, exemplar};
use bd_proto::protos::prometheus::prompb::types::histogram::{Count, ResetHint, Zero_count};
use bd_proto::protos::prometheus::prompb::types::{BucketSpan, Exemplar, Histogram};
use bytes::Bytes;
use protobuf::Message;
use std::fmt::Write as _;

// Standard base-2 schemas used by this Remote Write encoder and the OTLP compatibility mapping.
// These are not cost knobs. Schema -53 is a different (custom-bucket) format, not a coarser scale.
// https://prometheus.io/docs/specs/native_histograms/#schema
const MIN_SCHEMA: i32 = -4;
const MAX_SCHEMA: i32 = 8;

//
// HistogramLimits
//

#[derive(Clone, Copy)]
pub struct HistogramLimits {
  schema: i32,
  populated_buckets: Option<usize>,
  encoded_sample_bytes: Option<u64>,
}

impl HistogramLimits {
  pub(crate) fn new(
    max_schema: Option<i32>,
    max_populated_buckets: Option<u32>,
    max_encoded_sample_bytes: Option<u32>,
  ) -> anyhow::Result<Self> {
    let max_schema = max_schema.unwrap_or(MAX_SCHEMA);
    anyhow::ensure!(
      (MIN_SCHEMA ..= MAX_SCHEMA).contains(&max_schema),
      "native histogram max_schema must be between -4 and 8"
    );
    anyhow::ensure!(
      max_populated_buckets != Some(0) && max_encoded_sample_bytes != Some(0),
      "native histogram budgets must be positive when configured"
    );
    Ok(Self {
      schema: max_schema,
      populated_buckets: max_populated_buckets.map(|count| count as usize),
      encoded_sample_bytes: max_encoded_sample_bytes.map(u64::from),
    })
  }

  pub(crate) const fn adaptive(self) -> bool {
    self.populated_buckets.is_some() || self.encoded_sample_bytes.is_some()
  }

  pub(crate) fn encode(
    self,
    source: &ExponentialHistogramData,
    previous_schema: Option<i32>,
    reset_hint: HistogramResetHint,
  ) -> Result<Histogram, &'static str> {
    prepare(
      source,
      Self {
        schema: previous_schema.map_or(self.schema, |schema| schema.min(self.schema)),
        ..self
      },
      reset_hint,
    )
  }
}

impl Default for HistogramLimits {
  fn default() -> Self {
    Self {
      schema: MAX_SCHEMA,
      populated_buckets: None,
      encoded_sample_bytes: None,
    }
  }
}

pub(super) fn decode(histogram: &Histogram) -> Result<ExponentialHistogramData, &'static str> {
  let time_unix_nano = u64::try_from(histogram.timestamp)
    .ok()
    .and_then(|time| time.checked_mul(1_000_000))
    .ok_or("invalid timestamp")?;
  // Staleness uses a particular NaN payload, not every NaN. All other fields are ignored:
  // https://prometheus.io/docs/specs/native_histograms/#staleness-markers
  let stale = histogram.sum.to_bits() == prom_stale_marker().to_bits();
  if stale {
    return Ok(ExponentialHistogramData {
      scale: 0,
      positive: Vec::new(),
      negative: Vec::new(),
      count: 0,
      zero_count: 0,
      zero_threshold: 0.0,
      sum: None,
      min: None,
      max: None,
      time_unix_nano,
      start_time_unix_nano: None,
      temporality: CounterType::Absolute,
      stale: true,
      reset_hint: HistogramResetHint::Unknown,
      exemplars: Vec::new(),
    });
  }
  if !(MIN_SCHEMA ..= MAX_SCHEMA).contains(&histogram.schema) || !histogram.custom_values.is_empty()
  {
    return Err("unsupported schema");
  }
  if !histogram.positive_counts.is_empty() || !histogram.negative_counts.is_empty() {
    return Err("unsupported float histogram");
  }
  let Some(Count::CountInt(count)) = histogram.count else {
    return Err("expected integer observation count");
  };
  let zero_count = match histogram.zero_count {
    Some(Zero_count::ZeroCountInt(count)) => count,
    None => 0,
    Some(Zero_count::ZeroCountFloat(_)) => return Err("unsupported float zero count"),
  };
  let reset_hint = match histogram.reset_hint.enum_value() {
    Ok(ResetHint::UNKNOWN) => HistogramResetHint::Unknown,
    Ok(ResetHint::YES) => HistogramResetHint::Reset,
    Ok(ResetHint::NO) => HistogramResetHint::NoReset,
    Ok(ResetHint::GAUGE) | Err(_) => return Err("unsupported reset hint"),
  };
  if histogram.positive_deltas.len() + histogram.negative_deltas.len() > MAX_EXPONENTIAL_BUCKETS {
    return Err("too many encoded buckets");
  }
  let data = ExponentialHistogramData {
    scale: histogram.schema,
    positive: decode_side(
      &histogram.positive_spans,
      &histogram.positive_deltas,
      histogram.schema,
    )?,
    negative: decode_side(
      &histogram.negative_spans,
      &histogram.negative_deltas,
      histogram.schema,
    )?,
    count,
    zero_count,
    zero_threshold: histogram.zero_threshold,
    sum: Some(histogram.sum),
    min: None,
    max: None,
    // v1 Histogram carries milliseconds but no start timestamp.
    time_unix_nano,
    start_time_unix_nano: None,
    temporality: CounterType::Absolute,
    stale: false,
    reset_hint,
    exemplars: Vec::new(),
  };
  data
    .validate()
    .map_err(|_| "invalid histogram population")?;
  Ok(data)
}

fn decode_side(
  spans: &[BucketSpan],
  mut deltas: &[i64],
  schema: i32,
) -> Result<Vec<ExponentialBucket>, &'static str> {
  if spans.len() > MAX_EXPONENTIAL_BUCKETS {
    return Err("too many bucket spans");
  }
  let mut result = Vec::with_capacity(deltas.len());
  let mut next = 0_i64;
  let mut count = 0_i64;
  // The first span's offset is absolute; later spans encode the gap from the previous end.
  // Delta decoding does not restart at a span boundary, nor does it sum counts across time.
  // https://prometheus.io/docs/specs/native_histograms/#buckets
  for (i, span) in spans.iter().enumerate() {
    if i > 0 && span.offset < 0 {
      return Err("overlapping bucket spans");
    }
    next += i64::from(span.offset);
    let len = span.length as usize;
    let (values, rest) = deltas
      .split_at_checked(len)
      .ok_or("truncated bucket span")?;
    deltas = rest;
    for delta in values {
      count = count
        .checked_add(*delta)
        .filter(|count| *count >= 0)
        .ok_or("invalid bucket delta")?;
      let index = i32::try_from(next - 1).map_err(|_| "invalid bucket index")?;
      if index > overflow_index(schema) {
        return Err("bucket index beyond the infinity bucket");
      }
      if count != 0 {
        result.push(ExponentialBucket {
          index,
          count: count.unsigned_abs(),
        });
      }
      next += 1;
    }
  }
  if !deltas.is_empty() {
    return Err("bucket deltas not covered by spans");
  }
  Ok(result)
}

pub(super) fn encode(source: &ExponentialHistogramData) -> Result<Histogram, &'static str> {
  // Standalone clients still need the protocol schema cap even without outflow-specific budgets.
  HistogramLimits::default().encode(source, None, source.reset_hint)
}

fn prepare(
  source: &ExponentialHistogramData,
  limits: HistogramLimits,
  reset_hint: HistogramResetHint,
) -> Result<Histogram, &'static str> {
  source
    .validate()
    .map_err(|_| "invalid histogram population")?;
  if source.temporality != CounterType::Absolute {
    return Err("delta temporality");
  }
  let mut schema = source.scale.min(limits.schema);
  if schema < MIN_SCHEMA && !source.stale {
    return Err("unsupported schema");
  }
  let mut wire = Histogram {
    timestamp: i64::try_from(source.time_unix_nano / 1_000_000).map_err(|_| "invalid timestamp")?,
    ..Default::default()
  };
  if source.stale {
    wire.sum = prom_stale_marker();
    wire.count = Some(Count::CountInt(0));
    return Ok(wire);
  }
  // The compatibility table requires a sum with each recorded histogram. A missing sum is not
  // zero, including when the OTLP sender legitimately omitted it for signed observations.
  // https://opentelemetry.io/docs/specs/otel/compatibility/prometheus_and_openmetrics/#exponential-histograms
  let sum = source.sum.ok_or("missing sum")?;
  // A recorded OTLP NaN must not accidentally turn into Prometheus's reserved stale marker.
  wire.sum = if sum.to_bits() == prom_stale_marker().to_bits() {
    f64::NAN
  } else {
    sum
  };
  wire.count = Some(Count::CountInt(source.count));
  wire.zero_count = Some(Zero_count::ZeroCountInt(source.zero_count));
  wire.zero_threshold = source.zero_threshold;
  wire.reset_hint = match reset_hint {
    HistogramResetHint::Unknown => ResetHint::UNKNOWN,
    HistogramResetHint::Reset => ResetHint::YES,
    HistogramResetHint::NoReset => ResetHint::NO,
  }
  .into();

  // The boundaries line up at lower schemas, so every input bucket maps to one whole output
  // bucket. Try the finest allowed schema first; neither budget truncates observations or
  // changes the zero threshold, Count, or Sum. Positive and negative magnitudes stay separate.
  let mut positive_buffer = Vec::new();
  let mut negative_buffer = Vec::new();
  loop {
    wire.schema = schema;
    let positive = reduced_side(&source.positive, source.scale, schema, &mut positive_buffer)?;
    let negative = reduced_side(&source.negative, source.scale, schema, &mut negative_buffer)?;
    let populated_buckets = positive.len() + negative.len() + usize::from(source.zero_count != 0);
    if limits
      .populated_buckets
      .is_none_or(|limit| populated_buckets <= limit)
    {
      encode_side(
        positive,
        &mut wire.positive_spans,
        &mut wire.positive_deltas,
      )?;
      encode_side(
        negative,
        &mut wire.negative_spans,
        &mut wire.negative_deltas,
      )?;
      // Measure the actual Histogram protobuf including spans and varint-encoded deltas.
      // This is not the compressed request size or a promise about backend accounting.
      if limits
        .encoded_sample_bytes
        .is_none_or(|limit| wire.compute_size() <= limit)
      {
        return Ok(wire);
      }
      if schema == MIN_SCHEMA {
        return Err("encoded histogram bytes limit");
      }
    } else if schema == MIN_SCHEMA {
      return Err("populated histogram buckets limit");
    }
    schema -= 1;
  }
}

// A finite upper boundary at 2^1024 is represented by MaxFloat64 in Prometheus. The NEXT
// bucket is reserved for infinity. Preserve that distinction when reducing resolution.
// https://github.com/prometheus/prometheus/blob/v3.11.0/model/histogram/generic.go#L558
fn overflow_index(schema: i32) -> i32 {
  if schema < 0 {
    1024 >> -schema
  } else {
    1024 << schema
  }
}

fn reduced_side<'a>(
  buckets: &'a [ExponentialBucket],
  from: i32,
  to: i32,
  result: &'a mut Vec<ExponentialBucket>,
) -> Result<&'a [ExponentialBucket], &'static str> {
  if from == to {
    if buckets
      .last()
      .is_some_and(|bucket| bucket.index > overflow_index(to))
    {
      return Err("invalid bucket index");
    }
    return Ok(buckets);
  }
  let shift = (i64::from(from) - i64::from(to)).min(31);
  result.clear();
  for bucket in buckets {
    let index =
      if (MIN_SCHEMA ..= MAX_SCHEMA).contains(&from) && bucket.index == overflow_index(from) {
        overflow_index(to)
      } else {
        // In lower-bound OTLP indices downscaling is arithmetic shift, including negatives.
        // https://opentelemetry.io/docs/specs/otel/metrics/data-model/#exponentialhistogram
        bucket.index >> shift
      };
    if index > overflow_index(to) {
      return Err("invalid bucket index");
    }
    if let Some(last) = result.last_mut().filter(|last| last.index == index) {
      last.count = last
        .count
        .checked_add(bucket.count)
        .ok_or("bucket count overflow")?;
    } else {
      result.push(ExponentialBucket {
        index,
        count: bucket.count,
      });
    }
  }
  Ok(result)
}

fn encode_side(
  buckets: &[ExponentialBucket],
  spans: &mut Vec<BucketSpan>,
  deltas: &mut Vec<i64>,
) -> Result<(), &'static str> {
  spans.clear();
  deltas.clear();
  deltas.reserve(buckets.len());
  let mut previous_count = 0_i64;
  let mut next_index = 0_i64;
  for bucket in buckets {
    let index = i64::from(bucket.index) + 1; // Prometheus upper-bound index.
    let count =
      i64::try_from(bucket.count).map_err(|_| "bucket count exceeds signed wire range")?;
    if let Some(span) = spans.last_mut().filter(|_| index == next_index) {
      span.length += 1;
    } else {
      spans.push(BucketSpan {
        offset: i32::try_from(index - next_index).map_err(|_| "bucket gap exceeds wire range")?,
        length: 1,
        ..Default::default()
      });
    }
    deltas.push(count - previous_count);
    previous_count = count;
    next_index = index + 1;
  }
  Ok(())
}

// Remote write exemplars are attached to a series, unlike OTLP exemplars on a data point.
// The caller associates each exemplar with the first point that ends at or after its timestamp.
// https://opentelemetry.io/docs/specs/otel/compatibility/prometheus_and_openmetrics/#exemplars
pub(super) fn decode_exemplar(source: Exemplar) -> Option<OtlpExemplar> {
  let time_unix_nano = u64::try_from(source.timestamp)
    .ok()?
    .checked_mul(1_000_000)?;
  let mut result = OtlpExemplar {
    time_unix_nano,
    value: Some(exemplar::Value::AsDouble(source.value)),
    ..Default::default()
  };
  for label in source.labels {
    match &*label.name {
      "trace_id" if label.value.len() == 32 => {
        if let Some(bytes) = parse_hex(&label.value) {
          result.trace_id = bytes;
          continue;
        }
      },
      "span_id" if label.value.len() == 16 => {
        if let Some(bytes) = parse_hex(&label.value) {
          result.span_id = bytes;
          continue;
        }
      },
      _ => {},
    }
    result.filtered_attributes.push(KeyValue {
      key: label.name,
      value: Some(AnyValue {
        value: Some(Value::StringValue(label.value)),
        ..Default::default()
      })
      .into(),
      ..Default::default()
    });
  }
  Some(result)
}

pub fn encode_exemplars(source: &ExponentialHistogramData) -> Vec<Exemplar> {
  if source.stale {
    return Vec::new();
  }
  source
    .exemplars
    .iter()
    .filter_map(encode_exemplar)
    .collect()
}

fn encode_exemplar(source: &OtlpExemplar) -> Option<Exemplar> {
  let mut labels: Vec<_> = source
    .filtered_attributes
    .iter()
    .filter_map(|attribute| {
      let Value::StringValue(value) = attribute.value.as_ref()?.value.as_ref()? else {
        return None;
      };
      if (&*attribute.key == "trace_id" && source.trace_id.len() == 16)
        || (&*attribute.key == "span_id" && source.span_id.len() == 8)
      {
        return None;
      }
      Some(make_label(attribute.key.clone(), value.clone()))
    })
    .collect();
  for (name, bytes, expected) in [
    ("trace_id", &source.trace_id, 16),
    ("span_id", &source.span_id, 8),
  ] {
    if bytes.len() == expected {
      let mut hex = String::with_capacity(expected * 2);
      for byte in bytes {
        write!(hex, "{byte:02x}").unwrap();
      }
      labels.push(make_label(name.into(), hex.into()));
    }
  }
  labels.sort_unstable_by(|a, b| a.name.cmp(&b.name));
  Some(Exemplar {
    labels,
    timestamp: i64::try_from(source.time_unix_nano / 1_000_000).ok()?,
    value: match source.value.as_ref()? {
      exemplar::Value::AsDouble(value) => *value,
      exemplar::Value::AsInt(value) => pulse_common::LossyIntToFloat::lossy_to_f64(*value),
    },
    ..Default::default()
  })
}

fn parse_hex(hex: &str) -> Option<Bytes> {
  hex
    .as_bytes()
    .as_chunks::<2>()
    .0
    .iter()
    .map(|pair| {
      let high = char::from(pair[0]).to_digit(16)?;
      let low = char::from(pair[1]).to_digit(16)?;
      u8::try_from(high * 16 + low).ok()
    })
    .collect::<Option<Vec<_>>>()
    .map(Bytes::from)
}
