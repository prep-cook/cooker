use super::*;
use crate::observability::capture::{dispatcher::Dispatcher, projection::*};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("obs1-members-{}", Uuid::new_v4()));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        DirBuilder::new().mode(0o700).create(path.join("observations")).unwrap();
        Self(path)
    }
    fn owner(&self) -> Owner {
        Owner::fixture(&self.0).unwrap()
    }
    fn dispatcher(&self) -> Arc<Dispatcher> {
        let cfg = ck_config::Config::parse("observability: {logs: {request-log: true}}\n").unwrap();
        Dispatcher::with_owner(Owner::fixture(&self.0), &cfg)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn key(n: u64) -> Key {
    let request = Uuid::parse_str(&format!("00000000-0000-7000-8000-{n:04x}aabbccdd")).unwrap();
    Key {
        ordinal: n,
        request,
        capture: Uuid::new_v4(),
    }
}
fn insert(owner: &Owner, key: Key, envelope: Uuid) {
    let n = 1.try_into().unwrap();
    let header = Fact::Head {
        headers: Default::default(),
        framing: Framing::Json,
        length: LengthBucket::Unknown,
        status: None,
    };
    let rows = [
        (View::ClientRequest, header),
        (View::ClientRequest, Fact::ChatRequest { stream: false }),
        (
            View::UpstreamRequest { attempt: n },
            Fact::GatewayAttempt {
                config_generation: 0,
                store_generation: 0,
                public_model: Some(0),
                selected_target: 0,
                selected_model: SelectedModel::Catalogue { ordinal: 0 },
                physical_sends: PhysicalSends::Unknown,
                outbound_model: OutboundModel::Unavailable,
            },
        ),
        (
            View::UpstreamResponse { attempt: n },
            Fact::AttemptResult {
                outcome: Outcome::Completed,
                failure: None,
                reported_total: None,
                charged: None,
                live_revision: 0,
                saved_revision: 0,
            },
        ),
        (View::ClientResponse, header),
        (
            View::ClientResponse,
            Fact::Delivery {
                terminal: Delivery::Eof,
            },
        ),
    ];
    let mut file = fd::create(&owner.committed, &key.name()).unwrap();
    assert!(
        super::super::object::write(
            &mut file,
            envelope,
            Route::ChatCompletions,
            rows.into_iter().map(|(view, fact)| Record { view, fact })
        )
        .unwrap()
    );
    file.sync_all().unwrap();
    owner.committed.sync_all().unwrap();
}
#[test]
fn duplicate_identities_mismatch_incomplete_and_unexpected_members_make_the_whole_store_unavailable() {
    for case in [
        "ordinal",
        "capture",
        "full",
        "mismatch",
        "incomplete",
        "malformed",
        "unknown-root",
        "unknown-stage",
    ] {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        let a = key(1);
        let mut b = key(2);
        insert(&owner, a, a.capture);
        match case {
            "ordinal" => {
                b.ordinal = a.ordinal;
                insert(&owner, b, b.capture);
            }
            "capture" => {
                b.capture = a.capture;
                insert(&owner, b, b.capture);
            }
            "full" => {
                b.request = a.request;
                insert(&owner, b, b.capture);
            }
            "mismatch" => insert(&owner, b, a.capture),
            "incomplete" => {
                fd::create(&owner.committed, &b.name()).unwrap();
            }
            "malformed" => {
                fd::create(&owner.committed, "noncanonical").unwrap();
            }
            "unknown-root" => {
                fd::create(&owner.root, "unexpected").unwrap();
            }
            "unknown-stage" => {
                fd::create(&owner.stage, "unexpected").unwrap();
            }
            _ => unreachable!(),
        }
        drop(owner);
        let d = fixture.dispatcher();
        assert!(d.snapshot().is_none(), "{case}");
        assert!(d.read(&a.request.to_string()).is_err(), "{case}");
        d.join();
    }
}
#[test]
fn recovery_restores_newest_suffix_exact_ids_and_discards_only_the_stage() {
    let fixture = Fixture::new();
    let owner = fixture.owner();
    let a = key(1);
    let b = key(2);
    let c = key(3);
    insert(&owner, b, b.capture);
    insert(&owner, a, a.capture);
    fd::create(&owner.stage, &c.name()).unwrap();
    assert!(Owner::fixture(&fixture.0).is_err());
    drop(owner);
    let d = fixture.dispatcher();
    let older = d.read(&a.request.to_string()).unwrap().unwrap();
    let newer = d.read(&b.request.to_string()).unwrap().unwrap();
    let latest = d.read("aabbccdd").unwrap().unwrap();
    assert!(older.1 != newer.1 && latest == newer);
    assert_eq!(newer.0, b.export());
    assert!(d.read(&c.request.to_string()).unwrap().is_none());
    d.join();
    let owner = fixture.owner();
    assert!(fd::names(&owner.stage, 1).unwrap().is_empty());
    assert_eq!(fd::names(&owner.committed, 2).unwrap().len(), 2);
}
#[test]
fn interrupted_eviction_rebuilds_bounded_members_oldest_first() {
    let fixture = Fixture::new();
    let owner = fixture.owner();
    let first = key(1);
    insert(&owner, first, first.capture);
    for n in 2..=(MAX_MEMBERS + 1) as u64 {
        let k = key(n);
        insert(&owner, k, k.capture);
    }
    let members = owner.recover(32 << 20).unwrap();
    assert_eq!(members.len(), MAX_MEMBERS);
    assert_eq!(members.front().unwrap().key.ordinal, 2);
    let limit = members.back().unwrap().bytes;
    let members = owner.recover(limit).unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].key.ordinal, 257);
    assert_eq!(fd::names(&owner.committed, 1).unwrap().len(), 1);
}
#[test]
fn a_store_that_is_not_private_is_refused_untouched() {
    let fixture = Fixture::new();
    let observations = fixture.0.join("observations");
    for mode in [0o500, 0o770] {
        fs::set_permissions(&observations, fs::Permissions::from_mode(mode)).unwrap();
        assert!(Owner::fixture(&fixture.0).is_err(), "{mode:o}");
        assert!(fs::read_dir(&observations).unwrap().next().is_none(), "{mode:o}");
    }
    fs::set_permissions(&observations, fs::Permissions::from_mode(0o700)).unwrap();
}
