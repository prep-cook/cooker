//! The local Responses index. An entry owns references to its retained streams, not a body.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

mod learned;
pub use learned::{Confirmation, Learned};

/// The ID of a single published turn, unrelated to a provider's response ID.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResponseId([u8; 16]);

impl ResponseId {
    pub fn random() -> Self {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).expect("system randomness");
        Self(bytes)
    }

    pub fn text(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut text = String::with_capacity(37);
        text.push_str("resp_");
        for byte in self.0 {
            text.push(char::from(HEX[usize::from(byte >> 4)]));
            text.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        text
    }

    pub fn parse(text: &str) -> Option<Self> {
        let text = text.strip_prefix("resp_")?.as_bytes();
        if text.len() != 32 {
            return None;
        }
        let mut bytes = [0; 16];
        let nybble = |c| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        };
        for (out, pair) in bytes.iter_mut().zip(text.as_chunks::<2>().0) {
            *out = nybble(pair[0])? << 4 | nybble(pair[1])?;
        }
        Some(Self(bytes))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum HistoryScope {
    Open,
    /// A client key, by the SHA-256 of its value: the id of a removed key is given to another,
    /// which must never read this history.
    Key([u8; 32]),
}

/// Connection-owned pin for the last completed unstored Responses turn.
#[derive(Default)]
pub struct SocketKey(Mutex<Pin>);

#[derive(Default)]
enum Pin {
    #[default]
    Empty,
    Current(ResponseId),
    Closed,
}

/// The actual upstream target and the compatible shaped request envelope.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NativeBindingKey {
    pub target: [u8; 32],
    pub envelope: [u8; 32],
}

/// A private reference owned by one retained turn.
pub struct NativeBinding {
    pub key: NativeBindingKey,
    pub reference: Arc<str>,
}

impl NativeBinding {
    pub const MAX_REFERENCE_BYTES: usize = 1024;
}

const MAX_NATIVE_TARGETS: usize = 8;

pub trait Retained: Clone {
    fn gone(&self) -> bool;
}

pub struct Index<H, C> {
    slots: Mutex<Slots<H, C>>,
}
struct Slots<H, C> {
    entries: HashMap<ResponseId, Slot<H, C>>,
    capacity: usize,
    sweep_at: usize,
}
enum Slot<H, C> {
    Reserved,
    Background(Box<Background<C>>),
    Published(Box<Entry<H>>),
}
struct Background<C> {
    owner: HistoryScope,
    info: Pending,
    cancel: Option<C>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Running,
    Failed,
    Cancelled,
}
#[derive(Clone)]
pub struct Pending {
    pub model: Box<str>,
    pub created_at: u64,
    pub state: Phase,
}
struct Entry<H> {
    owner: HistoryScope,
    retained: H,
    background: bool,
    socket_only: bool,
    bindings: Vec<Arc<NativeBinding>>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Get,
    Delete,
    Cancel,
}
pub enum Resource<H, C> {
    Pending(Pending, Option<C>),
    Stored(H),
    Deleted(Option<C>),
    NotBackground,
}

impl<H: Retained, C> Index<H, C> {
    /// An index of at most `capacity` turns, which takes no memory until the first one.
    pub fn new(capacity: usize) -> Self {
        Self {
            slots: Mutex::new(Slots {
                entries: HashMap::new(),
                capacity,
                sweep_at: 64,
            }),
        }
    }

    fn slots(&self) -> MutexGuard<'_, Slots<H, C>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn reserve(&self, id: ResponseId, pending: bool) -> bool {
        let mut slots = self.slots();
        if pending {
            return matches!(slots.entries.get(&id), Some(Slot::Background(bg)) if bg.info.state == Phase::Running);
        }
        slots.insert(id, Slot::Reserved)
    }

    pub fn start(&self, id: ResponseId, owner: HistoryScope, info: Pending, cancel: C) -> bool {
        self.slots().insert(
            id,
            Slot::Background(Box::new(Background {
                owner,
                info,
                cancel: Some(cancel),
            })),
        )
    }

    pub fn fill(
        &self,
        id: ResponseId,
        owner: HistoryScope,
        retained: H,
        background: bool,
        socket: Option<&SocketKey>,
        binding: Option<NativeBinding>,
    ) {
        let mut pin = socket.map(|socket| socket.0.lock().unwrap_or_else(PoisonError::into_inner));
        let mut slots = self.slots();
        match slots.entries.get(&id) {
            Some(Slot::Reserved) => {}
            Some(Slot::Background(bg)) if bg.info.state == Phase::Running && bg.owner == owner => {}
            _ => return,
        }
        if let Some(pin) = pin.as_deref_mut() {
            match *pin {
                Pin::Closed => {
                    slots.entries.remove(&id);
                    return;
                }
                Pin::Current(previous) => {
                    slots.entries.remove(&previous);
                }
                Pin::Empty => {}
            }
            *pin = Pin::Current(id);
        }
        let binding = binding.map(|binding| (owner.clone(), binding));
        slots.entries.insert(
            id,
            Slot::Published(Box::new(Entry {
                owner,
                retained,
                background,
                socket_only: socket.is_some(),
                bindings: Vec::new(),
            })),
        );
        if let Some((owner, binding)) = binding {
            slots.bind_native(&owner, id, binding);
        }
    }

    pub fn native_binding(
        &self,
        owner: &HistoryScope,
        id: ResponseId,
        key: NativeBindingKey,
    ) -> Option<Arc<NativeBinding>> {
        self.slots()
            .native_entry(owner, id)?
            .bindings
            .iter()
            .find(|binding| binding.key == key)
            .cloned()
    }

    pub fn invalidate_native(&self, owner: &HistoryScope, id: ResponseId, observed: &Arc<NativeBinding>) {
        if let Some(entry) = self.slots().native_entry(owner, id) {
            entry.bindings.retain(|binding| !Arc::ptr_eq(binding, observed));
        }
    }

    pub fn unpin(&self, socket: &SocketKey) {
        let mut pin = socket.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Pin::Current(id) = std::mem::replace(&mut *pin, Pin::Closed) {
            self.slots().entries.remove(&id);
        }
    }

    /// Gives up the place of a turn, which is then never published. `false` if it already is.
    pub fn release(&self, id: ResponseId) -> bool {
        let mut slots = self.slots();
        match slots.entries.get_mut(&id) {
            Some(Slot::Reserved) => {
                slots.entries.remove(&id);
            }
            Some(Slot::Background(bg)) if bg.info.state == Phase::Running => {
                bg.info.state = Phase::Failed;
                bg.cancel = None;
            }
            Some(Slot::Published(_)) => return false,
            _ => {}
        }
        true
    }

    pub fn resource(&self, owner: &HistoryScope, id: ResponseId, action: Action) -> Option<Resource<H, C>> {
        let mut slots = self.slots();
        let resource = match slots.entries.get_mut(&id)? {
            Slot::Reserved => return None,
            Slot::Background(bg) => {
                if bg.owner != *owner {
                    return None;
                }
                let cancel = if action != Action::Get && bg.info.state == Phase::Running {
                    bg.info.state = Phase::Cancelled;
                    bg.cancel.take()
                } else {
                    None
                };
                if action == Action::Delete {
                    Resource::Deleted(cancel)
                } else {
                    Resource::Pending(bg.info.clone(), cancel)
                }
            }
            Slot::Published(entry) => {
                if entry.socket_only || entry.owner != *owner {
                    return None;
                }
                if entry.retained.gone() {
                    slots.entries.remove(&id);
                    return None;
                }
                match action {
                    Action::Cancel if !entry.background => return Some(Resource::NotBackground),
                    Action::Delete => Resource::Deleted(None),
                    _ => Resource::Stored(entry.retained.clone()),
                }
            }
        };
        if action == Action::Delete {
            slots.entries.remove(&id);
        }
        Some(resource)
    }

    pub fn lookup(&self, owner: &HistoryScope, id: ResponseId, socket: Option<&SocketKey>) -> Option<H> {
        if let Some(socket) = socket {
            let pin = socket.0.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(*pin, Pin::Current(current) if current == id) {
                let entries = &mut self.slots().entries;
                if let Some(Slot::Published(entry)) = entries.get(&id)
                    && entry.socket_only
                    && entry.owner == *owner
                {
                    if entry.retained.gone() {
                        entries.remove(&id);
                    } else {
                        return Some(entry.retained.clone());
                    }
                }
                return None;
            }
        }
        self.resource(owner, id, Action::Get)
            .and_then(|resource| match resource {
                Resource::Stored(entry) => Some(entry),
                _ => None,
            })
    }
}

impl<H: Retained, C> Slots<H, C> {
    fn native_entry(&mut self, owner: &HistoryScope, id: ResponseId) -> Option<&mut Entry<H>> {
        let std::collections::hash_map::Entry::Occupied(slot) = self.entries.entry(id) else {
            return None;
        };
        let Slot::Published(entry) = slot.get() else {
            return None;
        };
        if entry.socket_only || entry.owner != *owner {
            return None;
        }
        if entry.retained.gone() {
            slot.remove();
            return None;
        }
        match slot.into_mut() {
            Slot::Published(entry) => Some(entry),
            _ => unreachable!(),
        }
    }

    fn bind_native(&mut self, owner: &HistoryScope, id: ResponseId, binding: NativeBinding) -> bool {
        let Some(entry) = self.native_entry(owner, id) else {
            return false;
        };
        if binding.reference.len() > NativeBinding::MAX_REFERENCE_BYTES || binding.reference.trim().is_empty() {
            return false;
        }
        if let Some(current) = entry
            .bindings
            .iter_mut()
            .find(|current| current.key.target == binding.key.target)
        {
            *current = Arc::new(binding);
        } else if entry.bindings.len() < MAX_NATIVE_TARGETS {
            entry.bindings.push(Arc::new(binding));
        } else {
            return false;
        }
        true
    }

    fn insert(&mut self, id: ResponseId, slot: Slot<H, C>) -> bool {
        let full = self.entries.len() >= self.capacity;
        if full || self.entries.len() >= self.sweep_at {
            self.entries.retain(|_, slot| match slot {
                Slot::Published(entry) => !entry.retained.gone(),
                Slot::Background(bg) => !full || bg.info.state == Phase::Running,
                Slot::Reserved => true,
            });
            self.sweep_at = (2 * self.entries.len()).max(64);
        }
        if self.entries.len() >= self.capacity {
            return false;
        }
        if let std::collections::hash_map::Entry::Vacant(entry) = self.entries.entry(id) {
            entry.insert(slot);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
#[path = "continuation/native_binding_tests.rs"]
mod native_binding_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct Turn;

    impl Retained for Turn {
        fn gone(&self) -> bool {
            false
        }
    }

    #[test]
    fn evicted_turns_leave_the_index_before_capacity() {
        #[derive(Clone)]
        struct Evicted;
        impl Retained for Evicted {
            fn gone(&self) -> bool {
                true
            }
        }
        let index: Index<Evicted, ()> = Index::new(131_072);
        let running = ResponseId::random();
        assert!(index.reserve(running, false));
        for _ in 0..256 {
            let id = ResponseId::random();
            assert!(index.reserve(id, false));
            index.fill(id, HistoryScope::Open, Evicted, false, None, None);
        }
        assert!(index.slots().entries.len() <= 64);
        assert!(index.release(running));
    }

    #[test]
    fn a_confirmed_target_is_shared_until_an_answer_lacks_its_reference() {
        let learned = Learned::default();
        let target = [1; 32];
        assert!(learned.may_store(target));
        let first = learned.confirm(target).unwrap();
        assert!(!learned.may_store(target) && learned.confirm(target).is_none());
        // A probe that ends without an answer leaves the question open.
        drop(first);
        learned.confirm(target).unwrap().confirmed();
        let [ignored, late, dropped] = [(); 3].map(|()| learned.confirm(target).expect("turns overlap"));
        drop(dropped);
        assert!(learned.may_store(target));
        ignored.ignored();
        late.confirmed();
        assert!(!learned.may_store(target) && learned.confirm(target).is_none());
        assert!(learned.may_store([2; 32]), "each target answers for itself");
    }

    #[test]
    fn socket_keeps_only_its_latest_turn_and_drops_late_publication_after_close() {
        let index: Index<Turn, ()> = Index::new(4);
        let owner = HistoryScope::Key([1; 32]);
        let other = HistoryScope::Key([2; 32]);
        let pin = SocketKey::default();
        let foreign = SocketKey::default();
        let [first, latest, late] = [(); 3].map(|()| ResponseId::random());
        for id in [first, latest] {
            assert!(index.reserve(id, false));
            index.fill(id, owner.clone(), Turn, false, Some(&pin), None);
            assert!(index.lookup(&owner, id, Some(&pin)).is_some());
            assert!(index.lookup(&other, id, Some(&pin)).is_none());
            assert!(index.lookup(&owner, id, Some(&foreign)).is_none());
            assert!(index.lookup(&owner, id, None).is_none());
            for action in [Action::Get, Action::Cancel, Action::Delete] {
                assert!(index.resource(&owner, id, action).is_none());
            }
        }
        assert!(index.lookup(&owner, first, Some(&pin)).is_none());
        assert!(index.reserve(late, false));
        index.unpin(&pin);
        index.fill(late, owner.clone(), Turn, false, Some(&pin), None);
        assert!(index.lookup(&owner, latest, Some(&pin)).is_none());
        assert!(index.lookup(&owner, late, Some(&pin)).is_none());
        assert!(index.slots().entries.is_empty());
    }

    #[test]
    fn a_released_turn_keeps_the_one_before_it_and_a_published_turn_stays() {
        let index: Index<Turn, ()> = Index::new(4);
        let owner = HistoryScope::Open;
        let pin = SocketKey::default();
        let [first, released, published] = [(); 3].map(|()| ResponseId::random());
        let publish = |id| index.fill(id, owner.clone(), Turn, false, Some(&pin), None);
        let kept = |id| index.lookup(&owner, id, Some(&pin)).is_some();
        for id in [first, released] {
            assert!(index.reserve(id, false));
        }
        publish(first);
        assert!(index.release(released));
        publish(released);
        assert!(kept(first) && !kept(released));
        assert!(index.reserve(published, false));
        publish(published);
        assert!(!index.release(published));
        assert!(kept(published) && !kept(first));
    }

    #[test]
    fn cancelling_or_deleting_during_publication_never_revives_a_turn() {
        for action in [Action::Cancel, Action::Delete] {
            let index = Index::new(1);
            let owner = HistoryScope::Key([1; 32]);
            let id = ResponseId::random();
            assert!(index.start(
                id,
                owner.clone(),
                Pending {
                    model: "fast".into(),
                    created_at: 0,
                    state: Phase::Running,
                },
                7
            ));
            assert!(index.reserve(id, true));
            let outcome = index.resource(&owner, id, action);
            if action == Action::Cancel {
                assert!(matches!(
                    outcome,
                    Some(Resource::Pending(
                        Pending {
                            state: Phase::Cancelled,
                            ..
                        },
                        Some(7)
                    ))
                ));
            } else {
                assert!(matches!(outcome, Some(Resource::Deleted(Some(7)))));
            }
            // The committed producer raced with the action; its late finalizer still
            // settles usage but cannot make the deleted/cancelled payload readable.
            index.fill(id, owner.clone(), Turn, true, None, None);
            index.release(id);
            assert!(index.lookup(&owner, id, None).is_none());
            let get = index.resource(&owner, id, Action::Get);
            if action == Action::Cancel {
                assert!(matches!(
                    get,
                    Some(Resource::Pending(
                        Pending {
                            state: Phase::Cancelled,
                            ..
                        },
                        None
                    ))
                ));
            } else {
                assert!(get.is_none());
            }
        }
    }
}
