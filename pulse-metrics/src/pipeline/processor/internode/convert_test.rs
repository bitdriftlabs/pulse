// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

use super::*;
use crate::protos::metric::{ArbitraryMetric, HistogramData, SummaryData};
use crate::test::make_tag;
use bytes::Bytes;
use quickcheck_macros::quickcheck;
use std::time::Instant;

#[test]
fn test_convert() {
  let m = ParsedMetric::new(
    Metric::new(
      MetricId::new(
        Bytes::from_static(b"hello"),
        Some(MetricType::BulkTimer),
        vec![make_tag("yummy", "cheese")],
        false,
      )
      .unwrap(),
      Some(0.2_f64),
      1234,
      MetricValue::BulkTimer(vec![1.5_f64]),
    ),
    MetricSource::Carbon(Bytes::from_static(b"original line")),
    Instant::now(),
    DownstreamId::LocalOrigin,
  );

  let m_proto = ProtoMetric::from(&m);
  let m2 = proto_metric_to_parsed_metric(m_proto).unwrap();
  assert_eq!(m, m2);

  let m = ParsedMetric::new(
    Metric::new(
      MetricId::new(
        Bytes::from_static(b"hello"),
        Some(MetricType::DeltaGauge),
        vec![make_tag("yummy", "cheese")],
        false,
      )
      .unwrap(),
      Some(0.2_f64),
      1234,
      MetricValue::Simple(1.5_f64),
    ),
    MetricSource::Carbon(Bytes::from_static(b"original line")),
    Instant::now(),
    DownstreamId::LocalOrigin,
  );

  let m_proto = ProtoMetric::from(&m);
  let m2 = proto_metric_to_parsed_metric(m_proto).unwrap();
  assert_eq!(m, m2);

  let m = ParsedMetric::new(
    Metric::new(
      MetricId::new(
        Bytes::from_static(b"hello"),
        Some(MetricType::Counter(CounterType::Absolute)),
        vec![],
        false,
      )
      .unwrap(),
      None,
      1234,
      MetricValue::Simple(1.5_f64),
    ),
    MetricSource::Carbon(Bytes::from_static(b"original line")),
    Instant::now(),
    DownstreamId::InflowProvided("hello".into()),
  );

  let m_proto = ProtoMetric::from(&m);
  let m2 = proto_metric_to_parsed_metric(m_proto).unwrap();
  assert_eq!(m, m2);

  let m = ParsedMetric::new(
    Metric::new(
      MetricId::new(
        "histogram".into(),
        Some(MetricType::Histogram),
        vec![make_tag("hello", "world")],
        false,
      )
      .unwrap(),
      None,
      0,
      MetricValue::Histogram(HistogramData {
        buckets: vec![
          HistogramBucket {
            count: 25.0,
            le: 0.5,
          },
          HistogramBucket {
            count: 30.0,
            le: 1.0,
          },
        ],
        sample_count: 50.0,
        sample_sum: 100.0,
      }),
    ),
    MetricSource::PromRemoteWrite,
    Instant::now(),
    DownstreamId::UnixDomainSocket("hello".to_string().into()),
  );

  let m_proto = ProtoMetric::from(&m);
  let m2 = proto_metric_to_parsed_metric(m_proto).unwrap();
  assert_eq!(m, m2);

  let m = ParsedMetric::new(
    Metric::new(
      MetricId::new(
        "summary".into(),
        Some(MetricType::Summary),
        vec![make_tag("hello", "world")],
        false,
      )
      .unwrap(),
      None,
      0,
      MetricValue::Summary(SummaryData {
        quantiles: vec![
          SummaryBucket {
            quantile: 0.5,
            value: 30.0,
          },
          SummaryBucket {
            quantile: 0.9,
            value: 40.0,
          },
        ],
        sample_count: 50.0,
        sample_sum: 100.0,
      }),
    ),
    MetricSource::PromRemoteWrite,
    Instant::now(),
    DownstreamId::IpAddress("127.0.0.1".parse().unwrap()),
  );

  let m_proto = ProtoMetric::from(&m);
  let m2 = proto_metric_to_parsed_metric(m_proto).unwrap();
  assert_eq!(m, m2);
}

#[quickcheck]
fn parsed_metric_roundtrip_metric(metric: ArbitraryMetric) -> anyhow::Result<()> {
  let m = ParsedMetric::new(
    metric.0,
    MetricSource::PromRemoteWrite,
    Instant::now(),
    DownstreamId::IpAddress("::1".parse().unwrap()),
  );
  let m_proto = ProtoMetric::from(&m);
  let m2 = proto_metric_to_parsed_metric(m_proto)?;
  if m.eq(&m2) {
    Ok(())
  } else {
    Err(anyhow::anyhow!("m = {m:?}, m2 = {m2:?}"))
  }
}

#[test]
fn native_histogram_keeps_precision_and_identity() {
  let time = 1_234_567_890;
  let data = ExponentialHistogramData {
    scale: 5,
    positive: vec![ExponentialBucket {
      index: -1,
      count: (1 << 53) + 1,
    }],
    negative: vec![],
    count: (1 << 53) + 1,
    zero_count: 0,
    zero_threshold: 0.0,
    sum: None,
    min: Some(0.99),
    max: Some(1.0),
    time_unix_nano: time,
    start_time_unix_nano: Some(1_000_000_000),
    temporality: CounterType::Delta,
    stale: false,
    reset_hint: HistogramResetHint::NoReset,
    exemplars: vec![],
  };
  let id = MetricId::new(
    "latency".into(),
    Some(MetricType::ExponentialHistogram),
    vec![],
    false,
  )
  .unwrap();
  let classic =
    MetricId::new("latency".into(), Some(MetricType::Histogram), vec![], false).unwrap();
  assert_ne!(id, classic);
  let original = ParsedMetric::new(
    Metric::new(
      id,
      None,
      1,
      MetricValue::ExponentialHistogram(Box::new(data)),
    ),
    MetricSource::Otlp,
    Instant::now(),
    DownstreamId::InflowProvided("publisher".into()),
  );
  let wire = ProtoMetric::from(&original);
  let decoded = proto_metric_to_parsed_metric(
    ProtoMetric::parse_from_bytes(&wire.write_to_bytes().unwrap()).unwrap(),
  )
  .unwrap();
  assert_eq!(decoded, original);
  assert_eq!(
    decoded
      .metric()
      .to_datetime()
      .unwrap()
      .unix_timestamp_nanos(),
    i128::from(time)
  );
  let mut bad = wire;
  let Some(Value_type::ExponentialHistogram(histogram)) = &mut bad.value_type else {
    panic!()
  };
  histogram.positive[0].count = 1;
  assert!(matches!(
    proto_metric_to_parsed_metric(bad),
    Err(ParseError::InvalidExponentialHistogram)
  ));
}
