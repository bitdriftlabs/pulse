// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

use super::*;
use bd_otlp_metrics::protos::metrics::{DataPointFlags, ExponentialHistogramDataPoint};

#[test]
fn native_histogram_otlp_compatibility() {
  // OTLP bins are indexed by the lower bound, and missing sums are not interpreted as zero.
  let mut data = ExponentialHistogramData::from_otlp(
    ExponentialHistogramDataPoint {
      count: 1,
      zero_count: 1,
      time_unix_nano: 1_999_999_999,
      ..Default::default()
    },
    CounterType::Absolute,
  )
  .unwrap();
  assert_eq!(encode(&data), Err("missing sum"));
  data.sum = Some(0.0);
  let wire = encode(&data).unwrap();
  assert_eq!(wire.timestamp, 1999);
  assert_eq!(wire.zero_count_int(), 1);
  data.temporality = CounterType::Delta;
  assert_eq!(encode(&data), Err("delta temporality"));

  // Stale NaN and normal NaN are distinct. Prometheus's Count can include observations in the
  // infinity bucket and NaNs that had no bucket. Neither contributes to OTLP's bucket population.
  let point = decode(&Histogram {
    sum: f64::NAN,
    schema: 0,
    timestamp: 3000,
    count: Some(Count::CountInt(9)),
    positive_spans: vec![BucketSpan {
      offset: 1024,
      length: 2,
      ..Default::default()
    }],
    positive_deltas: vec![4, -2],
    ..Default::default()
  })
  .unwrap()
  .to_otlp()
  .unwrap();
  assert_eq!(point.count, 4);
  assert_eq!(point.positive.offset, 1023);
  assert_eq!(point.positive.bucket_counts, [4]);
  assert!(point.sum.unwrap().is_nan());
  assert_eq!(point.flags, 0);

  let stale = decode(&Histogram {
    sum: prom_stale_marker(),
    timestamp: 3001,
    ..Default::default()
  })
  .unwrap();
  assert_eq!(
    stale.to_otlp().unwrap().flags,
    DataPointFlags::DATA_POINT_FLAGS_NO_RECORDED_VALUE_MASK as u32
  );
  assert_eq!(
    encode(&stale).unwrap().sum.to_bits(),
    prom_stale_marker().to_bits()
  );
}

#[test]
fn maximum_schema_merges_bins_without_changing_the_population() {
  let source = decode(&Histogram {
    schema: 2,
    count: Some(Count::CountInt(18)),
    zero_count: Some(Zero_count::ZeroCountInt(1)),
    zero_threshold: 0.5,
    sum: -5.0,
    negative_spans: vec![BucketSpan {
      offset: -1,
      length: 4,
      ..Default::default()
    }],
    negative_deltas: vec![3, 2, 2, -5],
    ..Default::default()
  })
  .unwrap();
  let wire = HistogramLimits::new(Some(1), None, None)
    .unwrap()
    .encode(&source, None, source.reset_hint)
    .unwrap();
  let data = decode(&wire).unwrap();
  assert_eq!(data.scale, 1);
  assert_eq!(
    data.negative,
    [
      ExponentialBucket {
        index: -1,
        count: 8
      },
      ExponentialBucket { index: 0, count: 9 }
    ]
  );
  assert_eq!(data.count, 18);
  assert_eq!(data.sum, Some(-5.0));
  assert_eq!(data.zero_count, 1);
  assert!((data.zero_threshold - 0.5).abs() < f64::EPSILON);
}
