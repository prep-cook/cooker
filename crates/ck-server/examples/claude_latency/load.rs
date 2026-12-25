//! One run: the same requests at one concurrency against one target, and its summary.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::mock::Mock;
use crate::stages::{COLLECTING, MARKS, STAGE_KEYS, STAGES};
use crate::{KEY, MODEL};

struct Sample {
    id: u64,
    start: Instant,
    client_first: Duration,
}

pub struct Target {
    pub client: wreq::Client,
    pub url: String,
}

async fn one(target: &Target, template: &str, id: u64) -> Sample {
    let body = Bytes::from(template.replace("{ID}", &id.to_string()));
    let start = Instant::now();
    let response = target
        .client
        .post(&target.url)
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "interleaved-thinking-2025-05-14")
        .header("x-api-key", KEY)
        .body(body)
        .send()
        .await
        .expect("request");
    let status = response.status();
    let mut stream = response.bytes_stream();
    let first = stream.next().await;
    let client_first = start.elapsed();
    let mut data = first.map(|c| c.unwrap().to_vec()).unwrap_or_default();
    while let Some(chunk) = stream.next().await {
        data.extend_from_slice(&chunk.unwrap());
    }
    let text = String::from_utf8_lossy(&data);
    assert!(
        status == 200 && text.contains("message_stop"),
        "bad response {status}: {}",
        &text[..text.len().min(400)]
    );
    Sample {
        id,
        start,
        client_first,
    }
}

pub fn pct(values: &mut [f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    let v = values[((values.len() - 1) as f64 * p).round() as usize];
    (v * 1000.0).round() / 1000.0
}

pub fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

pub struct Run {
    samples: Vec<Sample>,
    marks: Vec<Vec<(&'static str, Instant)>>,
    stream_gaps_ms: Vec<f64>,
}

/// With UNRELATED_STREAM=1, a stream the mock ticks every 10 ms, read beside the load until
/// `stop` is set; returns the gaps between its chunks.
async fn unrelated_stream(target: &Target, stop: Arc<AtomicBool>) -> Option<tokio::task::JoinHandle<Vec<f64>>> {
    if std::env::var("UNRELATED_STREAM").as_deref() != Ok("1") {
        return None;
    }
    let response = target.client.post(&target.url).header("x-api-key", KEY)
        .body(format!(r#"{{"model":"{MODEL}","max_tokens":16,"stream":true,"messages":[{{"role":"user","content":"lat-req-0"}}]}}"#))
        .send().await.unwrap();
    assert_eq!(response.status(), 200);
    let mut chunks = response.bytes_stream();
    assert!(
        !chunks.next().await.unwrap().unwrap().is_empty(),
        "stream is active before the load"
    );
    Some(tokio::spawn(async move {
        let mut last = Instant::now();
        let mut gaps = Vec::new();
        while let Some(chunk) = chunks.next().await {
            assert!(!chunk.unwrap().is_empty());
            gaps.push(ms(last.elapsed()));
            last = Instant::now();
            if stop.load(Ordering::Relaxed) {
                break;
            }
        }
        gaps
    }))
}

pub async fn run(target: Arc<Target>, template: Arc<String>, n: usize, conc: usize, next_id: Arc<AtomicUsize>) -> Run {
    let stop = Arc::new(AtomicBool::new(false));
    let unrelated = unrelated_stream(&target, stop.clone()).await;
    let collect_marks = conc == 1;
    COLLECTING.store(collect_marks, Ordering::Relaxed);
    let mut tasks = Vec::new();
    let per = n.div_ceil(conc);
    for _ in 0..conc {
        let (target, template, next_id) = (target.clone(), template.clone(), next_id.clone());
        tasks.push(tokio::spawn(async move {
            let mut out = Vec::new();
            for _ in 0..per {
                let id = next_id.fetch_add(1, Ordering::Relaxed) as u64;
                if collect_marks {
                    MARKS.lock().unwrap().clear();
                }
                let sample = one(&target, &template, id).await;
                let marks = if collect_marks {
                    std::mem::take(&mut *MARKS.lock().unwrap())
                } else {
                    Vec::new()
                };
                out.push((sample, marks));
            }
            out
        }));
    }
    let mut samples = Vec::new();
    let mut marks = Vec::new();
    for task in tasks {
        for (sample, mark) in task.await.unwrap() {
            samples.push(sample);
            marks.push(mark);
        }
    }
    stop.store(true, Ordering::Relaxed);
    let stream_gaps_ms = if let Some(task) = unrelated {
        task.await.unwrap()
    } else {
        Vec::new()
    };
    Run {
        samples,
        marks,
        stream_gaps_ms,
    }
}

pub fn summarize(run: &Run, mock: &Mock) -> Value {
    let seen = mock.seen.lock().unwrap();
    let (mut up_first, mut up_done, mut client_first) = (Vec::new(), Vec::new(), Vec::new());
    let mut stages: [Vec<f64>; STAGE_KEYS.len()] = Default::default();
    for (i, s) in run.samples.iter().enumerate() {
        let m = seen.get(&s.id).copied().expect("the mock saw the request");
        up_first.push(ms(m.head - s.start));
        up_done.push(ms(m.done - s.start));
        client_first.push(ms(s.client_first));
        let marks = &run.marks[i];
        if marks.is_empty() {
            continue;
        }
        let at = |name: &str| marks.iter().find(|(n, _)| *n == name).map(|(_, t)| *t);
        let mut points = vec![Some(s.start)];
        points.extend(STAGES.iter().map(|n| at(n)));
        points.extend([Some(m.head), Some(m.done), Some(s.start + s.client_first)]);
        for (i, pair) in points.windows(2).enumerate() {
            if let (Some(a), Some(b)) = (pair[0], pair[1]) {
                stages[i].push(ms(b.saturating_duration_since(a)));
            }
        }
    }
    let mut stage_json = serde_json::Map::new();
    for (key, values) in STAGE_KEYS.iter().zip(&mut stages) {
        if !values.is_empty() {
            stage_json.insert(
                (*key).to_owned(),
                json!({"p50": pct(values, 0.5), "p99": pct(values, 0.99)}),
            );
        }
    }
    json!({
        "up_first_ms": {"p50": pct(&mut up_first, 0.5), "p99": pct(&mut up_first, 0.99)},
        "up_done_ms": {"p50": pct(&mut up_done, 0.5), "p99": pct(&mut up_done, 0.99)},
        "client_first_ms": {"p50": pct(&mut client_first, 0.5), "p99": pct(&mut client_first, 0.99)},
        "unrelated_stream_max_gap_ms": run.stream_gaps_ms.iter().copied().fold(0.0, f64::max),
        "unrelated_stream_chunks": run.stream_gaps_ms.len(),
        "completed_requests": run.samples.len(),
        "errors": 0,
        "stages_ms": stage_json,
    })
}
