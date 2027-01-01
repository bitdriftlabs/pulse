// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

use super::{InflowFactoryContext, PipelineInflow, PromRemoteWriteInflow};
use crate::pipeline::MockPipelineDispatch;
use crate::pipeline::inflow::http_inflow::DownstreamIdProviderImpl;
use crate::pipeline::inflow::prom_remote_write::PromRemoteWriteServerConfig;
use crate::protos::metric::{DownstreamId, DownstreamIdProvider, MetricId, MetricValue};
use crate::protos::prom::{make_label, prom_stale_marker};
use crate::test::make_metric_id;
use axum::extract::Request;
use bd_proto::protos::prometheus::prompb::remote::WriteRequest;
use bd_proto::protos::prometheus::prompb::types::histogram::{Count, ResetHint};
use bd_proto::protos::prometheus::prompb::types::{BucketSpan, Histogram, TimeSeries};
use bd_server_stats::stats::Collector;
use bd_shutdown::ComponentShutdownTrigger;
use inflow_common::DownstreamIdSource;
use inflow_common::downstream_id_source::Source_type;
use protobuf::Message;
use pulse_common::bind_resolver::{MockBindResolver, make_reuse_port_tcp_socket};
use pulse_protobuf::protos::pulse::config::bootstrap::v1::bootstrap::KubernetesBootstrapConfig;
use pulse_protobuf::protos::pulse::config::inflow::v1::inflow_common;
use std::sync::Arc;

#[test]
fn downstream_id_source() {
  {
    assert_eq!(
      DownstreamId::InflowProvided("127.0.0.1".into()),
      DownstreamIdProviderImpl::new(
        DownstreamIdSource::default_instance(),
        "127.0.0.1".parse().unwrap(),
        &Request::new(().into())
      )
      .downstream_id(&MetricId::new("".into(), None, vec![], true).unwrap())
    );
  }

  {
    assert_eq!(
      DownstreamId::InflowProvided("127.0.0.1".into()),
      DownstreamIdProviderImpl::new(
        &DownstreamIdSource {
          source_type: Some(Source_type::RequestHeader("foo".into())),
          ..Default::default()
        },
        "127.0.0.1".parse().unwrap(),
        &Request::new(().into())
      )
      .downstream_id(&MetricId::new("".into(), None, vec![], true).unwrap())
    );
  }

  {
    assert_eq!(
      DownstreamId::InflowProvided("bar".into()),
      DownstreamIdProviderImpl::new(
        &DownstreamIdSource {
          source_type: Some(Source_type::RequestHeader("foo".into())),
          ..Default::default()
        },
        "127.0.0.1".parse().unwrap(),
        &Request::builder()
          .header("foo", "bar")
          .body(().into())
          .unwrap()
      )
      .downstream_id(&make_metric_id("blah", None, &[("foo", "bar")]))
    );
  }

  {
    assert_eq!(
      DownstreamId::InflowProvided("bar:foo=bar".into()),
      DownstreamIdProviderImpl::new(
        &DownstreamIdSource {
          source_type: Some(Source_type::RequestHeader("foo".into())),
          append_tags_to_downstream_id: true,
          ..Default::default()
        },
        "127.0.0.1".parse().unwrap(),
        &Request::builder()
          .header("foo", "bar")
          .body(().into())
          .unwrap()
      )
      .downstream_id(&make_metric_id("blah", None, &[("foo", "bar")]))
    );
  }
}

#[tokio::test]
async fn native_remote_write_inflow_dispatches_valid_neighbors() {
  let socket = make_reuse_port_tcp_socket("127.0.0.1:0").await.unwrap();
  let address = socket.local_addr();
  let mut resolver = MockBindResolver::new();
  resolver
    .expect_resolve_tcp()
    .return_once(move |_| Ok(socket));
  let (tx, mut rx) = tokio::sync::mpsc::channel(1);
  let mut dispatcher = MockPipelineDispatch::new();
  dispatcher
    .expect_send()
    .times(1)
    .returning(move |samples| tx.try_send(samples).unwrap());
  let shutdown = ComponentShutdownTrigger::default();
  let inflow = Arc::new(
    PromRemoteWriteInflow::new(
      PromRemoteWriteServerConfig {
        bind: "prom".into(),
        ..Default::default()
      },
      InflowFactoryContext {
        name: "prom".to_string(),
        scope: Collector::default().scope("prom"),
        dispatcher: Arc::new(dispatcher),
        shutdown_trigger_handle: shutdown.make_handle(),
        bind_resolver: Arc::new(resolver),
        k8s_config: KubernetesBootstrapConfig::default(),
        k8s_watch_factory: Arc::new(|| unreachable!()),
        singleton_manager: Arc::default(),
      },
    )
    .await
    .unwrap(),
  );
  inflow.clone().start().await;

  // Wire fixture uses upper-bound indices and explicitly supplies deltas spanning a gap.
  let request = WriteRequest {
    timeseries: vec![TimeSeries {
      labels: vec![make_label("__name__".into(), "latency".into())],
      histograms: vec![
        Histogram {
          count: Some(Count::CountInt(0)),
          timestamp: 1000,
          ..Default::default()
        },
        Histogram {
          sum: prom_stale_marker(),
          timestamp: 1100,
          ..Default::default()
        },
        Histogram {
          count: Some(Count::CountInt(1)),
          positive_deltas: vec![1],
          timestamp: 1200,
          ..Default::default()
        },
        Histogram {
          count: Some(Count::CountInt(10)),
          sum: -9.0,
          negative_spans: vec![
            BucketSpan {
              offset: -1,
              length: 1,
              ..Default::default()
            },
            BucketSpan {
              offset: 2,
              length: 1,
              ..Default::default()
            },
          ],
          negative_deltas: vec![6, -2],
          reset_hint: ResetHint::YES.into(),
          timestamp: 1300,
          ..Default::default()
        },
      ],
      ..Default::default()
    }],
    ..Default::default()
  };
  let bytes = snap::raw::Encoder::new()
    .compress_vec(&request.write_to_bytes().unwrap())
    .unwrap();
  let response = reqwest::Client::new()
    .post(format!("http://{address}/api/v1/prom/write"))
    .body(bytes)
    .send()
    .await
    .unwrap();
  assert_eq!(response.status(), http::StatusCode::BAD_REQUEST);
  let dispatched = rx.recv().await.unwrap();
  let points: Vec<_> = dispatched
    .iter()
    .map(|sample| {
      let MetricValue::ExponentialHistogram(point) = &sample.metric().value else {
        panic!()
      };
      point
    })
    .collect();
  assert_eq!(points.len(), 3);
  assert!(!points[0].stale);
  assert!(points[1].stale);
  assert_eq!(points[2].time_unix_nano, 1_300_000_000);
  assert_eq!(
    points[2]
      .negative
      .iter()
      .map(|b| (b.index, b.count))
      .collect::<Vec<_>>(),
    vec![(-2, 6), (1, 4)]
  );
  assert_eq!(
    points[2].reset_hint,
    crate::protos::metric::HistogramResetHint::Reset
  );
  drop(inflow);
  shutdown.shutdown().await;
}
