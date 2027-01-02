// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

use super::*;
use crate::protos::metric::{CounterType, ExponentialBucket};

fn histogram(time_ms: u64, high: u64, low: u64) -> ExponentialHistogramData {
  ExponentialHistogramData {
    scale: 8,
    positive: (0 .. 8)
      .map(|index| ExponentialBucket {
        index,
        count: if index % 2 == 0 { high } else { low },
      })
      .collect(),
    negative: vec![],
    count: 4 * (high + low),
    zero_count: 0,
    zero_threshold: 0.0,
    sum: Some(400.0),
    min: None,
    max: None,
    time_unix_nano: time_ms * 1_000_000,
    start_time_unix_nano: None,
    temporality: CounterType::Absolute,
    stale: false,
    reset_hint: HistogramResetHint::Unknown,
    exemplars: vec![],
  }
}

#[test]
fn native_histogram_byte_budget_keeps_schema_until_reset() {
  let limits = HistogramLimits::new(None, None, Some(44)).unwrap();
  let mut history = SchemaHistory::default();

  // Bucket populations only grow in the second point. The wire bytes shrink because the
  // differences between bucket counts become zero. A per-point budget alone would raise schema.
  let first = histogram(1000, 65_536, 1);
  let second = histogram(2000, 65_536, 65_536);
  assert_eq!(
    limits
      .encode(&second, None, second.reset_hint)
      .unwrap()
      .schema,
    8
  );
  let first = history.encode(&first, limits).unwrap();
  assert_eq!(first.schema, 7);
  let second = history.encode(&second, limits).unwrap();
  assert_eq!(second.schema, first.schema);
  assert_eq!(second.count_int(), 8 * 65_536);
  assert_eq!(second.positive_deltas, [2 * 65_536, 0, 0, 0]);

  let reset = histogram(3000, 1, 1);
  let wire = history.encode(&reset, limits).unwrap();
  assert_eq!(wire.schema, 8);
  assert_eq!(wire.reset_hint.value(), 1);
  assert_eq!(history.0.as_ref().unwrap().schema, 8);

  let impossible = HistogramLimits::new(None, None, Some(1)).unwrap();
  assert_eq!(
    impossible.encode(&reset, None, reset.reset_hint),
    Err("encoded histogram bytes limit")
  );
}

#[test]
fn late_point_cannot_introduce_first_schema_reduction() {
  let limits = HistogramLimits::new(None, None, Some(44)).unwrap();
  let mut history = SchemaHistory::default();
  let newer = histogram(2000, 65_536, 65_536);
  let older = histogram(1000, 65_536, 1);
  assert_eq!(history.encode(&newer, limits).unwrap().schema, 8);
  assert_eq!(
    history.encode(&older, limits),
    Err("late histogram requires coarser schema")
  );
  assert_eq!(history.0.as_ref().unwrap().schema, 8);
}

#[test]
fn late_points_cannot_inherit_the_schema_of_a_newer_segment() {
  let limits = HistogramLimits::new(None, Some(8), None).unwrap();
  let mut history = SchemaHistory::default();
  let fine = histogram(2000, 10, 10);
  let coarse = ExponentialHistogramData {
    scale: 7,
    time_unix_nano: 4_000_000_000,
    ..fine.clone()
  };
  assert_eq!(history.encode(&fine, limits).unwrap().schema, 8);
  assert_eq!(history.encode(&coarse, limits).unwrap().schema, 7);

  let late = histogram(1000, 10, 10);
  assert_eq!(
    history.encode(&late, limits),
    Err("late histogram precedes schema change or reset")
  );
  let reset = histogram(6000, 1, 1);
  assert_eq!(history.encode(&reset, limits).unwrap().schema, 8);
  let previous_epoch = histogram(5000, 10, 10);
  assert_eq!(
    history.encode(&previous_epoch, limits),
    Err("late histogram precedes schema change or reset")
  );
}
