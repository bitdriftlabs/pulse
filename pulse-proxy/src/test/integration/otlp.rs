// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

use crate::test::integration::{FakeHttpUpstream, Helper, HelperBindResolver, OtlpClient};
use bd_otlp_metrics::protos::common::any_value::Value;
use bd_otlp_metrics::protos::common::{AnyValue, InstrumentationScope, KeyValue};
use bd_otlp_metrics::protos::metrics::exponential_histogram_data_point::Buckets;
use bd_otlp_metrics::protos::metrics::metric::Data;
use bd_otlp_metrics::protos::metrics::{
  AggregationTemporality,
  ExponentialHistogram,
  ExponentialHistogramDataPoint,
  Gauge,
  Metric,
  NumberDataPoint,
  ResourceMetrics,
  ScopeMetrics,
  Sum,
  number_data_point,
};
use bd_otlp_metrics::protos::metrics_service::ExportMetricsServiceRequest;
use bd_otlp_metrics::protos::resource::Resource;
use pretty_assertions::assert_eq;
use protobuf::Message;
use pulse_metrics::clients::http::HttpRemoteWriteClient;
use pulse_metrics::pipeline::inflow::otlp::decode_otlp_request;
use pulse_metrics::protos::metric::{
  DownstreamId,
  HistogramBucket,
  HistogramData,
  MetricSource,
  MetricType,
  MetricValue,
  SummaryBucket,
  SummaryData,
};
use pulse_metrics::test::{make_abs_counter, make_gauge, make_metric, make_metric_ex};
use reusable_fmt::{fmt, fmt_reuse};

fmt_reuse! {
OTLP_INFLOW = r#"
  pipeline:
    inflows:
      otlp:
        routes: ["outflow:otlp"]
        otlp:
          bind: "inflow:otlp"

    outflows:
      otlp:
        otlp:
          send_to: "http://{fake_upstream}/v1/metrics"
          convert_names_to_prometheus: true
  "#;
}

fn make_kv(key: &str, value: &str) -> KeyValue {
  KeyValue {
    key: key.to_string().into(),
    value: Some(AnyValue {
      value: Some(Value::StringValue(value.to_string().into())),
      ..Default::default()
    })
    .into(),
    ..Default::default()
  }
}

#[tokio::test]
async fn otlp() {
  let bind_resolver = HelperBindResolver::new(&["fake_upstream", "inflow:otlp"], &[]).await;
  let mut upstream = FakeHttpUpstream::new_otlp("fake_upstream", bind_resolver.clone()).await;
  let helper = Helper::new(
    &fmt!(
      OTLP_INFLOW,
      fake_upstream = bind_resolver.local_tcp_addr("fake_upstream"),
    ),
    bind_resolver.clone(),
  )
  .await;
  let client = OtlpClient::new(bind_resolver.local_tcp_addr("inflow:otlp")).await;

  client
    .send(vec![
      make_metric("foo", &[], 1),
      make_gauge("bar", &[("hello", "world")], 2, 1.3),
      make_abs_counter("baz.something", &[("hello1.blah", "world1")], 3, 4.5),
    ])
    .await;
  assert_eq!(
    vec![
      make_gauge("bar", &[("hello", "world")], 2, 1.3),
      make_abs_counter("baz:something", &[("hello1_blah", "world1")], 3, 4.5),
      make_gauge("foo", &[], 1, 0.0),
    ],
    upstream.wait_for_metrics().await.1
  );

  let histogram = make_metric_ex(
    "foo",
    &[],
    1,
    Some(MetricType::Histogram),
    None,
    MetricValue::Histogram(HistogramData {
      buckets: vec![
        HistogramBucket {
          le: 10.0,
          count: 100.0,
        },
        HistogramBucket {
          le: 20.0,
          count: 200.0,
        },
      ],
      sample_count: 300.0,
      sample_sum: 400.0,
    }),
    MetricSource::Otlp,
    DownstreamId::LocalOrigin,
    None,
  );
  client.send(vec![histogram.clone()]).await;
  assert_eq!(vec![histogram], upstream.wait_for_metrics().await.1);

  let summary = make_metric_ex(
    "foo",
    &[],
    1,
    Some(MetricType::Summary),
    None,
    MetricValue::Summary(SummaryData {
      quantiles: vec![
        SummaryBucket {
          quantile: 0.5,
          value: 1.0,
        },
        SummaryBucket {
          quantile: 0.9,
          value: 10.0,
        },
      ],
      sample_count: 300.0,
      sample_sum: 400.0,
    }),
    MetricSource::Otlp,
    DownstreamId::LocalOrigin,
    None,
  );
  client.send(vec![summary.clone()]).await;
  assert_eq!(vec![summary], upstream.wait_for_metrics().await.1);

  // Test resource/scope merging.
  client
    .client
    .send_write_request(
      ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
          resource: Some(Resource {
            attributes: vec![make_kv("hello", "world"), make_kv("resource", "foo")],
            ..Default::default()
          })
          .into(),
          scope_metrics: vec![ScopeMetrics {
            scope: Some(InstrumentationScope {
              attributes: vec![make_kv("hello", "world2"), make_kv("scope", "bar")],
              ..Default::default()
            })
            .into(),
            metrics: vec![Metric {
              name: "baz".into(),
              data: Some(Data::Sum(Sum {
                data_points: vec![NumberDataPoint {
                  attributes: vec![make_kv("hello", "world3"), make_kv("data", "baz")],
                  time_unix_nano: 3_000_000_000,
                  value: Some(number_data_point::Value::AsDouble(4.5)),
                  ..Default::default()
                }],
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
      }
      .write_to_bytes()
      .unwrap()
      .into(),
      None,
    )
    .await
    .unwrap();
  assert_eq!(
    vec![make_abs_counter(
      "baz",
      &[
        ("data", "baz"),
        ("hello", "world3"),
        ("resource", "foo"),
        ("scope", "bar")
      ],
      3,
      4.5
    ),],
    upstream.wait_for_metrics().await.1
  );

  helper.shutdown().await;
}

#[tokio::test]
async fn otlp_native_histograms_keep_temporality_and_optional_fields() {
  let resolver = HelperBindResolver::new(&["fake_upstream", "inflow:otlp"], &[]).await;
  let mut upstream = FakeHttpUpstream::new("fake_upstream", resolver.clone(), |headers, body| {
    let decoded = decode_otlp_request(headers, body).unwrap();
    let scopes = &decoded.resource_metrics[0].scope_metrics;
    assert_eq!(
      scopes
        .iter()
        .map(|scope| scope.scope.name.as_str())
        .collect::<Vec<_>>(),
      [
        "",
        "pulse.exponential.cumulative",
        "pulse.exponential.delta"
      ],
      "native identities must not depend on other samples in the batch"
    );
    let mut histograms = scopes
      .iter()
      .flat_map(|scope| &scope.metrics)
      .filter_map(|metric| {
        if let Some(Data::ExponentialHistogram(histogram)) = &metric.data {
          Some(histogram)
        } else {
          None
        }
      })
      .collect::<Vec<_>>();
    histograms.sort_by_key(|histogram| histogram.aggregation_temporality.value());
    assert_eq!(histograms.len(), 2);
    let delta = histograms[0];
    let cumulative = histograms[1];
    assert_eq!(
      delta.aggregation_temporality,
      AggregationTemporality::AGGREGATION_TEMPORALITY_DELTA.into()
    );
    assert_eq!(
      cumulative.aggregation_temporality,
      AggregationTemporality::AGGREGATION_TEMPORALITY_CUMULATIVE.into()
    );
    assert_eq!(
      delta.data_points.len(),
      1,
      "malformed neighbor was dropped, not the whole family"
    );
    let point = &delta.data_points[0];
    assert_eq!(point.start_time_unix_nano, 1_001_000_000);
    assert_eq!(point.time_unix_nano, 1_901_234_567);
    assert_eq!(point.negative.offset, -3);
    assert_eq!(point.negative.bucket_counts, [2, 0, 3]);
    assert_eq!(point.count, 5);
    assert_eq!(point.sum, None);
    assert_eq!(point.min, Some(-1.0));
    assert_eq!(point.max, Some(-0.5));
    assert_eq!(point.attributes, [make_kv("source", "example")]);
    assert_eq!(cumulative.data_points[0].time_unix_nano, 1_950_000_005);
    assert!(
      scopes
        .iter()
        .flat_map(|scope| &scope.metrics)
        .any(|metric| matches!(metric.data, Some(Data::Gauge(_))))
    );
    vec![]
  })
  .await;
  let helper = Helper::new(
    &fmt!(
      OTLP_INFLOW,
      fake_upstream = resolver.local_tcp_addr("fake_upstream")
    ),
    resolver.clone(),
  )
  .await;
  let client = OtlpClient::new(resolver.local_tcp_addr("inflow:otlp")).await;
  let sample = ExponentialHistogramDataPoint {
    attributes: vec![make_kv("source", "example")],
    start_time_unix_nano: 1_001_000_000,
    time_unix_nano: 1_901_234_567,
    count: 5,
    scale: 2,
    min: Some(-1.0),
    max: Some(-0.5),
    negative: Some(Buckets {
      offset: -3,
      bucket_counts: vec![2, 0, 3],
      ..Default::default()
    })
    .into(),
    ..Default::default()
  };
  let native = |temporality: AggregationTemporality, data_points| Metric {
    name: "latency".into(),
    data: Some(Data::ExponentialHistogram(ExponentialHistogram {
      aggregation_temporality: temporality.into(),
      data_points,
      ..Default::default()
    })),
    ..Default::default()
  };
  let request = ExportMetricsServiceRequest {
    resource_metrics: vec![ResourceMetrics {
      scope_metrics: vec![ScopeMetrics {
        metrics: vec![
          native(
            AggregationTemporality::AGGREGATION_TEMPORALITY_DELTA,
            vec![
              ExponentialHistogramDataPoint {
                count: 7,
                ..sample.clone()
              },
              sample.clone(),
            ],
          ),
          native(
            AggregationTemporality::AGGREGATION_TEMPORALITY_CUMULATIVE,
            vec![ExponentialHistogramDataPoint {
              time_unix_nano: 1_950_000_005,
              ..sample
            }],
          ),
          Metric {
            name: "legacy".into(),
            data: Some(Data::Gauge(Gauge {
              data_points: vec![NumberDataPoint {
                time_unix_nano: 1_000_000_000,
                value: Some(number_data_point::Value::AsDouble(1.0)),
                ..Default::default()
              }],
              ..Default::default()
            })),
            ..Default::default()
          },
        ],
        ..Default::default()
      }],
      ..Default::default()
    }],
    ..Default::default()
  };
  client
    .client
    .send_write_request(request.write_to_bytes().unwrap().into(), None)
    .await
    .unwrap();
  upstream.wait_for_metrics().await;
  helper.shutdown().await;
}
