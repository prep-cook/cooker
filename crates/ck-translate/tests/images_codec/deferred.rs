//! xAI deferred image jobs: create, poll and exactly-once usage charging.

use super::*;
use ck_provider::codec::images::Deferred::{Accepted, Pending, Polled};

/// The job table a deferred answer settles against: the jobs it accepted and whether the job is
/// charged.
#[derive(Clone, Default)]
struct Book(std::sync::Arc<std::sync::Mutex<(Vec<String>, bool)>>);

impl ck_provider::codec::video::Ledger for Book {
    fn accepted(&mut self, job: &str) {
        self.0.lock().unwrap().0.push(job.to_owned());
    }

    fn charge(
        &mut self,
        _: &str,
        publish: &mut dyn FnMut() -> ck_provider::codec::Result<()>,
    ) -> ck_provider::codec::Result<bool> {
        let mut book = self.0.lock().unwrap();
        if book.1 {
            return Ok(false);
        }
        publish()?;
        book.1 = true;
        Ok(true)
    }
}

// (case, phase, polled job, upstream body (null: none), already charged, client status, client body,
// job usage records, jobs accepted, charged after)
type Case = (
    &'static str,
    ck_provider::codec::images::Deferred,
    Option<&'static str>,
    Value,
    bool,
    u16,
    Option<Value>,
    usize,
    Vec<&'static str>,
    bool,
);

/// A deferred xAI image job (X16): the create's answer names the job, a poll answered 202 or with
/// an `error` body reaches the client as xAI wrote it, and a finished poll is the Images response
/// whose usage is the job's charge, claimed once.
#[test]
fn deferred_image_jobs_reach_the_client_as_xai_answers_and_charge_once() {
    let mut cases = accepted_and_pending_jobs();
    cases.extend(finished_jobs());
    cases.extend(failed_jobs());
    for case in cases {
        assert_deferred_job(case);
    }
}

fn accepted_and_pending_jobs() -> Vec<Case> {
    vec![
        (
            "a create names its job",
            Accepted,
            None,
            json!({"request_id":"img_1"}),
            false,
            200,
            Some(json!({"request_id":"img_1"})),
            0,
            vec!["img_1"],
            false,
        ),
        (
            "a create naming no job fails",
            Accepted,
            None,
            json!({"id":"img_1"}),
            false,
            0,
            None,
            0,
            vec![],
            false,
        ),
        (
            "a pending poll is 202 with xAI's body",
            Pending,
            Some("img_1"),
            json!({"status":"pending"}),
            false,
            202,
            Some(json!({"status":"pending"})),
            0,
            vec![],
            false,
        ),
        (
            "a pending poll without a body is the polled job, running",
            Pending,
            Some("img_1"),
            Value::Null,
            false,
            202,
            Some(json!({})),
            0,
            vec![],
            false,
        ),
    ]
}

fn finished_jobs() -> Vec<Case> {
    let done = json!({"data":[{"url":"https://x/1.png","mime_type":"image/png"}],
        "usage":{"cost_in_usd_ticks":7,"input_tokens":1,"output_tokens":2,"total_tokens":3}});
    vec![
        (
            "a finished poll is the Images response and the job's charge",
            Polled,
            Some("img_1"),
            done.clone(),
            false,
            200,
            Some(
                json!({"created":0,"usage":done["usage"].clone(),"data":[{"url":"https://x/1.png","mime_type":"image/png"}]}),
            ),
            1,
            vec![],
            true,
        ),
        (
            "a finished poll of a charged job charges nothing",
            Polled,
            Some("img_1"),
            done.clone(),
            true,
            200,
            Some(json!({"created":0,"data":[{"url":"https://x/1.png","mime_type":"image/png"}]})),
            0,
            vec![],
            true,
        ),
        (
            "an empty usage is no charge",
            Polled,
            Some("img_1"),
            json!({"data":[{"url":"https://x/1.png"}],"usage":{}}),
            false,
            200,
            Some(json!({"created":0,"data":[{"url":"https://x/1.png"}]})),
            0,
            vec![],
            false,
        ),
    ]
}

fn failed_jobs() -> Vec<Case> {
    let error = json!({"error":{"code":"internal_error","message":"failed"}});
    let billed = json!({"error":error["error"].clone(),"usage":{"cost_in_usd_ticks":7,"total_tokens":3}});
    vec![
        (
            "a failed job is 200 with xAI's error body",
            Polled,
            Some("img_1"),
            error.clone(),
            false,
            200,
            Some(error),
            0,
            vec![],
            false,
        ),
        (
            "a failed job that reports usage is charged for it",
            Polled,
            Some("img_1"),
            billed.clone(),
            false,
            200,
            Some(billed.clone()),
            1,
            vec![],
            true,
        ),
        (
            "a failed job is charged once",
            Polled,
            Some("img_1"),
            billed.clone(),
            true,
            200,
            Some(billed),
            0,
            vec![],
            true,
        ),
    ]
}

fn assert_deferred_job(row: Case) {
    let (case, phase, job, body, charged, status, client, usages, accepted, charged_after) = row;
    let raw = if body.is_null() {
        Vec::new()
    } else {
        serde_json::to_vec(&body).unwrap()
    };
    let book = Book::default();
    book.0.lock().unwrap().1 = charged;
    let mut mapped = Mapped::new();
    let ingress = Ingress::deferred(
        &mut mapped.writer,
        identity(Direction::Response),
        phase,
        job,
        raw.len() as u64 + 4096,
        Box::new(book.clone()),
    )
    .unwrap();
    let started = ck_provider::codec::unix_now();
    let mut run = run_ingress(mapped, ingress, &raw, raw.len().max(1), Format::Json, Delivery::Base64);
    run.client = timeless(&run.client, started);
    let jobs = records(&run.canonical)
        .into_iter()
        .filter(|(name, data)| name == "x_ck.usage" && data["scope"] == "job:img_1")
        .count();
    assert_eq!(jobs, usages, "{case}");
    match client {
        Some(client) => {
            run.ingress.as_ref().unwrap_or_else(|e| panic!("{case}: {e:?}"));
            run.egress.as_ref().unwrap_or_else(|e| panic!("{case}: {e:?}"));
            assert_eq!(client_json(&run), client, "{case}");
            assert_eq!(run.status, status, "{case}");
        }
        None => assert!(run.ingress.is_err(), "{case}"),
    }
    let (seen, now) = book.0.lock().unwrap().clone();
    assert_eq!(seen, accepted, "{case}");
    assert_eq!(now, charged_after, "{case}");
}
