//! Video jobs.

use super::*;
use crate::xai_media::JobKind;

/// The video job table: a job's charge is claimed once whatever order its admitted
/// polls settle in; a job id is found only by the caller that created it; a record expires three
/// hours after its last create or poll, though an admitted poll keeps it; and the table holds at
/// most its capacity of jobs and pending creates, refusing the next create until one frees. Image
/// and video jobs share the table and its capacity, and a poll of one kind never finds the other.
#[test]
fn video_job_table_scopes_bounds_and_charges_once() {
    for (name, capacity, steps) in charge_rows().into_iter().chain(lookup_rows()).chain(capacity_rows()) {
        run_row(name, capacity, steps);
    }
}

/// One operation on the job table and what it must answer.
enum Step {
    Clock(u64),
    /// A create by caller `who` answered with the job.
    Create(usize, &'static str),
    /// (slot, caller, job, admitted)
    Admit(usize, usize, &'static str, bool),
    /// (slot, charged)
    Settle(usize, bool),
    /// Poll `a` fails to publish its charge while poll `b` settles the same job: (a, b).
    FailWhileSettling(usize, usize),
    Release(usize),
    /// A create reserves its place before sending: (pending, caller, reserved).
    Reserve(usize, usize, bool),
    /// The pending create's response names the job.
    Named(usize, &'static str),
    /// The pending create failed.
    Failed(usize),
    /// A create of an image job by caller `who` answered with the job.
    CreateImage(usize, &'static str),
    /// (slot, caller, kind, job, admitted)
    AdmitAs(usize, usize, JobKind, &'static str, bool),
    /// An image create reserves its place: (pending, caller, reserved).
    ReserveImage(usize, usize, bool),
}

/// (what the row shows, table capacity, steps)
type Row = (&'static str, usize, Vec<Step>);

/// A job is charged once.
fn charge_rows() -> Vec<Row> {
    use Step::*;
    const H: u64 = 3 * 3600;
    vec![
        (
            "two polls admitted uncharged; one charges, a poll past expiry is refused, the other settles",
            2,
            vec![
                Create(0, "a"),
                Admit(0, 0, "a", true),
                Admit(1, 0, "a", true),
                Clock(1),
                Settle(0, true),
                Release(0),
                Clock(H + 2),
                Admit(2, 0, "a", false),
                Settle(1, false),
                Release(1),
                Admit(2, 0, "a", false),
            ],
        ),
        (
            "a job admitted before expiry: no new poll after it, its first settlement charges",
            2,
            vec![
                Create(0, "b"),
                Admit(0, 0, "b", true),
                Clock(H + 1),
                Admit(1, 0, "b", false),
                Settle(0, true),
                Release(0),
                Admit(1, 0, "b", false),
            ],
        ),
        (
            "a charge whose publication fails while another poll settles is that poll's",
            2,
            vec![
                Create(0, "z"),
                Admit(0, 0, "z", true),
                Admit(1, 0, "z", true),
                FailWhileSettling(0, 1),
                Settle(0, false),
            ],
        ),
        (
            "two first settlements: one charges",
            2,
            vec![
                Create(0, "c"),
                Admit(0, 0, "c", true),
                Admit(1, 0, "c", true),
                Settle(1, true),
                Settle(0, false),
            ],
        ),
    ]
}

/// Who finds a job, and until when.
fn lookup_rows() -> Vec<Row> {
    use Step::*;
    const H: u64 = 3 * 3600;
    vec![
        ("a job never created", 2, vec![Admit(0, 0, "d", false)]),
        (
            "another caller's job is not found, and its own caller's still is",
            2,
            vec![Create(0, "e"), Admit(0, 1, "e", false), Admit(1, 0, "e", true)],
        ),
        (
            "a poll restarts expiry: three hours after creation a polled job is live, three after its poll it is gone",
            2,
            vec![
                Create(0, "f"),
                Clock(H - 1),
                Admit(0, 0, "f", true),
                Release(0),
                Clock(H + 1),
                Admit(0, 0, "f", true),
                Release(0),
                Clock(2 * H + 1),
                Admit(0, 0, "f", false),
            ],
        ),
    ]
}

/// The bounded table and the two job kinds in it.
fn capacity_rows() -> Vec<Row> {
    use Step::*;
    const H: u64 = 3 * 3600;
    vec![
        (
            "a full table refuses a create; a failed create frees its place",
            2,
            vec![
                Reserve(0, 0, true),
                Reserve(1, 1, true),
                Reserve(2, 0, false),
                Failed(0),
                Reserve(2, 0, true),
                Named(1, "g"),
                Reserve(0, 1, false),
            ],
        ),
        (
            "an expired job frees its place for the next create; an admitted one does not",
            2,
            vec![
                Create(0, "h"),
                Create(1, "i"),
                Admit(0, 0, "h", true),
                Clock(H),
                Reserve(0, 0, true),
                Reserve(1, 1, false),
            ],
        ),
        (
            "an image job is not found on a video poll, nor a video job on an image poll",
            2,
            vec![
                CreateImage(0, "j"),
                AdmitAs(0, 0, JobKind::Video, "j", false),
                AdmitAs(0, 0, JobKind::Image, "j", true),
                Create(0, "k"),
                AdmitAs(1, 0, JobKind::Image, "k", false),
                AdmitAs(1, 0, JobKind::Video, "k", true),
            ],
        ),
        (
            "image and video jobs share one capacity",
            2,
            vec![
                CreateImage(0, "l"),
                Reserve(0, 1, true),
                ReserveImage(1, 0, false),
                Reserve(2, 1, false),
                Failed(0),
                ReserveImage(1, 0, true),
            ],
        ),
    ]
}

/// Runs one row's steps on a fresh table.
fn run_row(name: &str, capacity: usize, steps: Vec<Step>) {
    use crate::xai_media::{JobBinding, Slot, VideoJobs};
    use Step::*;
    let callers: [crate::exec::Caller; 2] = std::array::from_fn(|i| crate::exec::Caller {
        principal: format!("client-key-{i}"),
        source: "authorization",
        provider: "config-inline".into(),
    });
    let time: Arc<Mutex<Duration>> = Arc::default();
    let base = std::time::Instant::now();
    let now = time.clone();
    let jobs = VideoJobs::with_clock(Arc::new(move || base + *now.lock().unwrap()), capacity);
    let mut held: [Option<crate::xai_media::Admission>; 3] = [None, None, None];
    let mut pending: [Option<Slot>; 3] = [None, None, None];
    let binding = || JobBinding {
        credential: "xai-1".into(),
        model: "grok-imagine-video".into(),
        openai: false,
    };
    for (i, step) in steps.into_iter().enumerate() {
        match step {
            Clock(seconds) => *time.lock().unwrap() = Duration::from_secs(seconds),
            Create(who, job) => drop(
                jobs.reserve(&callers[who], JobKind::Video, binding())
                    .unwrap()
                    .created(job),
            ),
            CreateImage(who, job) => drop(
                jobs.reserve(&callers[who], JobKind::Image, binding())
                    .unwrap()
                    .created(job),
            ),
            Admit(slot, who, job, admitted) => {
                held[slot] = jobs.admit(&callers[who], JobKind::Video, job);
                assert_eq!(held[slot].is_some(), admitted, "{name}: step {i}");
                assert_eq!(
                    jobs.binding(&callers[who], JobKind::Video, job).is_some(),
                    admitted,
                    "{name}: step {i}, binding"
                );
            }
            AdmitAs(slot, who, kind, job, admitted) => {
                held[slot] = jobs.admit(&callers[who], kind, job);
                assert_eq!(held[slot].is_some(), admitted, "{name}: step {i}");
                assert_eq!(
                    jobs.binding(&callers[who], kind, job).is_some(),
                    admitted,
                    "{name}: step {i}, binding"
                );
            }
            Settle(slot, charged) => {
                let admission = held[slot].as_ref().expect("an admitted poll");
                assert_eq!(admission.settle(), charged, "{name}: step {i}");
            }
            FailWhileSettling(a, b) => fail_while_settling(&mut held, a, b, &format!("{name}: step {i}")),
            Release(slot) => held[slot] = None,
            Reserve(slot, who, reserved) => {
                pending[slot] = jobs.reserve(&callers[who], JobKind::Video, binding());
                assert_eq!(pending[slot].is_some(), reserved, "{name}: step {i}");
            }
            ReserveImage(slot, who, reserved) => {
                pending[slot] = jobs.reserve(&callers[who], JobKind::Image, binding());
                assert_eq!(pending[slot].is_some(), reserved, "{name}: step {i}");
            }
            Named(slot, job) => drop(pending[slot].take().unwrap().created(job)),
            Failed(slot) => pending[slot] = None,
        }
    }
}

/// Poll `a` fails to publish its charge while poll `b` settles the same job.
fn fail_while_settling(held: &mut [Option<crate::xai_media::Admission>; 3], a: usize, b: usize, at: &str) {
    let other = held[b].take().expect("an admitted poll");
    let mut racer = None;
    let failed = held[a].as_ref().expect("an admitted poll").settle_with(|| {
        let settling = std::thread::spawn(move || other.settle());
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!settling.is_finished(), "{at}, the other poll waits");
        racer = Some(settling);
        Err(())
    });
    assert_eq!(failed, Err(()), "{at}");
    let charged = racer.unwrap().join().unwrap();
    assert!(charged, "{at}, the waiting poll charges the job");
}
