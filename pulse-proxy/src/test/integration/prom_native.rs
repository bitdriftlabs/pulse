// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

use crate::test::integration::{
  FakeHttpUpstream,
  Helper,
  HelperBindResolver,
  OtlpClient,
  PromClient,
};
use bd_otlp_metrics::protos::common::any_value::Value;
use bd_otlp_metrics::protos::common::{AnyValue, KeyValue};
use bd_otlp_metrics::protos::metrics::exponential_histogram_data_point::Buckets;
use bd_otlp_metrics::protos::metrics::metric::Data;
use bd_otlp_metrics::protos::metrics::{
  AggregationTemporality,
  ExponentialHistogram,
  ExponentialHistogramDataPoint,
  Metric as OtlpMetric,
  ResourceMetrics,
  ScopeMetrics,
};
use bd_otlp_metrics::protos::metrics_service::ExportMetricsServiceRequest;
use bd_proto::protos::prometheus::prompb::remote::WriteRequest;
use bd_proto::protos::prometheus::prompb::types::histogram::{Count, ResetHint, Zero_count};
use bd_proto::protos::prometheus::prompb::types::metric_metadata::MetricType as PromType;
use bd_proto::protos::prometheus::prompb::types::{
  BucketSpan,
  Exemplar,
  Histogram,
  Label,
  MetricMetadata,
  Sample,
  TimeSeries,
};
use pretty_assertions::assert_eq;
use protobuf::Message;
use pulse_metrics::clients::http::HttpRemoteWriteClient;
use reusable_fmt::{fmt, fmt_reuse};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::timeout;

fmt_reuse! {
NATIVE_REMOTE_WRITE = r#"
  pipeline:
    advanced:
      max_cached_metrics: {max_cached_metrics}
    inflows:
      prom:
        routes: ["{route}"]
        prom_remote_write:
          bind: "inflow:prom"
      otlp:
        routes: ["{route}"]
        otlp:
          bind: "inflow:otlp"
    processors:
      populate_cache:
        routes: ["outflow:prom"]
        populate_cache: {{}}
    outflows:
      prom:
        prom_remote_write:
          send_to: "http://{upstream}/api/v1/remote_write"
          native_histogram_limits:
            max_populated_buckets: 8
            max_encoded_sample_bytes: 44
  "#;
}

async fn native_wire_pipeline(
  populate_cache: bool,
  max_cached_metrics: u64,
) -> (
  Helper,
  FakeHttpUpstream,
  mpsc::Receiver<WriteRequest>,
  PromClient,
  OtlpClient,
) {
  let resolver = HelperBindResolver::new(&["upstream", "inflow:prom", "inflow:otlp"], &[]).await;
  let (tx, rx) = mpsc::channel(8);
  let fake = FakeHttpUpstream::new("upstream", resolver.clone(), move |headers, body| {
    assert_eq!(headers["content-type"], "application/x-protobuf");
    assert_eq!(headers["content-encoding"], "snappy");
    assert_eq!(headers["x-prometheus-remote-write-version"], "0.1.0");
    let decoded = snap::raw::Decoder::new().decompress_vec(&body).unwrap();
    tx.try_send(WriteRequest::parse_from_bytes(&decoded).unwrap())
      .unwrap();
    vec![]
  })
  .await;
  let helper = Helper::new(
    &fmt!(
      NATIVE_REMOTE_WRITE,
      upstream = resolver.local_tcp_addr("upstream"),
      route = if populate_cache {
        "processor:populate_cache"
      } else {
        "outflow:prom"
      },
      max_cached_metrics = max_cached_metrics
    ),
    resolver.clone(),
  )
  .await;
  let prom = PromClient::new(resolver.local_tcp_addr("inflow:prom")).await;
  let otlp = OtlpClient::new(resolver.local_tcp_addr("inflow:otlp")).await;
  (helper, fake, rx, prom, otlp)
}

async fn read_wire_request(rx: &mut mpsc::Receiver<WriteRequest>) -> WriteRequest {
  timeout(Duration::from_secs(5), rx.recv())
    .await
    .unwrap()
    .unwrap()
}

fn label(name: &str, value: &str) -> Label {
  Label {
    name: name.to_owned().into(),
    value: value.to_owned().into(),
    ..Default::default()
  }
}

fn span(offset: i32, length: u32) -> BucketSpan {
  BucketSpan {
    offset,
    length,
    ..Default::default()
  }
}

fn named_series<'a>(request: &'a WriteRequest, name: &str) -> &'a TimeSeries {
  request
    .timeseries
    .iter()
    .find(|series| {
      series
        .labels
        .iter()
        .any(|label| label.name.as_str() == "__name__" && label.value.as_str() == name)
    })
    .unwrap()
}

#[tokio::test]
async fn native_remote_write_round_trip_enforces_byte_budget_and_preserves_classic() {
  let (helper, _fake, mut rx, prom, _) = native_wire_pipeline(false, 1024).await;
  // Eight populated buckets already meet the bucket cap. Alternating populations create large
  // signed varints, so only the byte cap forces the merge. This fixture uses Prometheus indices.
  let source = Histogram {
    schema: 8,
    count: Some(Count::CountInt(4 * 65_537)),
    sum: 400.0,
    timestamp: 1000,
    positive_spans: vec![span(1, 8)],
    positive_deltas: vec![
      65_536, -65_535, 65_535, -65_535, 65_535, -65_535, 65_535, -65_535,
    ],
    ..Default::default()
  };
  assert!(source.compute_size() > 44);
  let exemplar = |timestamp| Exemplar {
    timestamp,
    value: 1.0,
    labels: vec![label("trace_id", "0123456789abcdef0123456789abcdef")],
    ..Default::default()
  };
  let classic = |name, value, extra: Option<Label>| TimeSeries {
    labels: std::iter::once(label("__name__", name))
      .chain(extra)
      .collect(),
    samples: vec![Sample {
      timestamp: 1000,
      value,
      ..Default::default()
    }],
    ..Default::default()
  };
  let request = WriteRequest {
    timeseries: vec![
      TimeSeries {
        labels: vec![label("__name__", "latency")],
        histograms: vec![source],
        exemplars: vec![exemplar(900), exemplar(800), exemplar(900)],
        ..Default::default()
      },
      TimeSeries {
        labels: vec![label("__name__", "signed")],
        histograms: vec![Histogram {
          timestamp: 1000,
          count: Some(Count::CountInt(11)),
          zero_count: Some(Zero_count::ZeroCountInt(1)),
          sum: -9.0,
          negative_spans: vec![span(-1, 1), span(2, 1)],
          negative_deltas: vec![6, -2],
          ..Default::default()
        }],
        ..Default::default()
      },
      classic("latency_bucket", 2.0, Some(label("le", "1"))),
      classic("latency_bucket", 3.0, Some(label("le", "+Inf"))),
      classic("latency_count", 3.0, None),
      classic("latency_sum", 4.0, None),
    ],
    metadata: vec![MetricMetadata {
      metric_family_name: "latency".into(),
      type_: PromType::HISTOGRAM.into(),
      ..Default::default()
    }],
    ..Default::default()
  };
  let compressed = snap::raw::Encoder::new()
    .compress_vec(&request.write_to_bytes().unwrap())
    .unwrap();
  prom
    .client
    .send_write_request(compressed.into(), None)
    .await
    .unwrap();
  let output = read_wire_request(&mut rx).await;
  let native = named_series(&output, "latency");
  assert_eq!(native.samples, []);
  assert_eq!(native.histograms.len(), 1);
  let wire = &native.histograms[0];
  assert_eq!(
    (wire.schema, wire.timestamp, wire.count_int(), wire.sum),
    (7, 1000, 4 * 65_537, 400.0)
  );
  assert_eq!(wire.positive_spans, [span(1, 4)]);
  assert_eq!(wire.positive_deltas, [65_537, 0, 0, 0]);
  assert!(wire.compute_size() <= 44);
  assert_eq!(native.exemplars, [exemplar(800), exemplar(900)]);
  let signed = &named_series(&output, "signed").histograms[0];
  assert_eq!(signed.negative_spans, [span(-1, 1), span(2, 1)]);
  assert_eq!(signed.negative_deltas, [6, -2]);
  assert_eq!(signed.zero_count_int(), 1);
  assert_eq!(signed.count_int(), 11);
  for (bound, count) in [("1", 2.0_f64), ("+Inf", 3.0_f64)] {
    let bucket = output
      .timeseries
      .iter()
      .find(|series| {
        series.labels.contains(&label("__name__", "latency_bucket"))
          && series.labels.contains(&label("le", bound))
      })
      .unwrap();
    assert_eq!(bucket.samples[0].value.to_bits(), count.to_bits());
  }
  assert_eq!(
    named_series(&output, "latency_count").samples[0]
      .value
      .to_bits(),
    3.0_f64.to_bits()
  );
  assert_eq!(
    named_series(&output, "latency_sum").samples[0]
      .value
      .to_bits(),
    4.0_f64.to_bits()
  );
  helper.shutdown().await;
}

#[tokio::test]
async fn otlp_native_remote_write_keeps_schema_across_batches_until_reset() {
  assert_otlp_schema_evolution(true, 1024, 7, ResetHint::YES).await;
}

#[tokio::test]
async fn otlp_native_remote_write_without_cache_applies_limits_per_point() {
  assert_otlp_schema_evolution(false, 1024, 8, ResetHint::UNKNOWN).await;
}

#[tokio::test]
async fn otlp_native_remote_write_with_cache_overflow_applies_limits_per_point() {
  // The first raw ID fills the cache, so even its canonical ID cannot be admitted. The next
  // input's raw ID also overflows. Neither should prevent exporting a point that meets the limits.
  assert_otlp_schema_evolution(true, 1, 8, ResetHint::UNKNOWN).await;
}

async fn assert_otlp_schema_evolution(
  populate_cache: bool,
  max_cached_metrics: u64,
  second_schema: i32,
  reset_hint: ResetHint,
) {
  let (helper, _fake, mut rx, _, otlp) =
    Box::pin(native_wire_pipeline(populate_cache, max_cached_metrics)).await;
  for (end, start, low, name, key, expected_schema, expected_hint) in [
    (
      1_123_456_789,
      1,
      1,
      "request.duration",
      "rpc.method",
      7,
      ResetHint::UNKNOWN,
    ),
    // This is a different internal ID but the same wire series as the first point.
    (
      2_456_789_012,
      1,
      65_536,
      "request:duration",
      "rpc_method",
      second_schema,
      ResetHint::UNKNOWN,
    ),
    // A new start at the previous end signals a reset even if the count has caught up.
    (
      3_789_012_345,
      2_456_789_012,
      65_536,
      "request.duration",
      "rpc.method",
      8,
      reset_hint,
    ),
  ] {
    let high = 65_536;
    let point = ExponentialHistogramDataPoint {
      attributes: vec![KeyValue {
        key: key.into(),
        value: Some(AnyValue {
          value: Some(Value::StringValue("Get".into())),
          ..Default::default()
        })
        .into(),
        ..Default::default()
      }],
      scale: 8,
      time_unix_nano: end,
      start_time_unix_nano: start,
      count: 4 * (low + high),
      sum: Some(400.0),
      positive: Some(Buckets {
        offset: 0,
        bucket_counts: [high, low].repeat(4),
        ..Default::default()
      })
      .into(),
      ..Default::default()
    };
    let input = ExportMetricsServiceRequest {
      resource_metrics: vec![ResourceMetrics {
        scope_metrics: vec![ScopeMetrics {
          metrics: vec![OtlpMetric {
            name: name.into(),
            data: Some(Data::ExponentialHistogram(ExponentialHistogram {
              data_points: vec![point],
              aggregation_temporality: AggregationTemporality::AGGREGATION_TEMPORALITY_CUMULATIVE
                .into(),
              ..Default::default()
            })),
            ..Default::default()
          }],
          ..Default::default()
        }],
        ..Default::default()
      }],
      ..Default::default()
    };
    otlp
      .client
      .send_write_request(input.write_to_bytes().unwrap().into(), None)
      .await
      .unwrap();
    // Wait for the wire request before sending again, so the schema history must survive batching.
    let output = read_wire_request(&mut rx).await;
    let series = named_series(&output, "request:duration");
    assert_eq!(
      series.labels,
      [
        label("__name__", "request:duration"),
        label("rpc_method", "Get")
      ]
    );
    let wire = &series.histograms[0];
    assert!(wire.compute_size() <= 44);
    assert!(wire.positive_deltas.len() <= 8);
    assert_eq!(wire.timestamp, i64::try_from(end / 1_000_000).unwrap());
    assert_eq!(wire.schema, expected_schema);
    assert_eq!(wire.reset_hint, expected_hint.into());
    assert_eq!(wire.count_int(), 4 * (low + high));
    assert_eq!(
      wire.positive_spans,
      [span(1, if expected_schema == 7 { 4 } else { 8 })]
    );
    assert_eq!(
      wire.positive_deltas[0],
      i64::try_from(
        if expected_schema == 7 {
          low + high
        } else {
          high
        }
      )
      .unwrap()
    );
    assert!(wire.positive_deltas[1 ..].iter().all(|delta| *delta == 0));
  }
  helper.shutdown().await;
}
