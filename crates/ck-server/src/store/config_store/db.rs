// Source: prep-cook/cooker 546ca49d crates/ck-server/src/store/config_store/db.rs. (`impl
// ConfigStore`, :49-135; the schema and the free functions are ck-utils' `config_db::schema`).
use super::*;
use ck_utils::config_db::initialize;

impl ConfigStore {
    /// Opens or creates the database at `path`, readable by this user only.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        Self::open_mode(path, true)
    }

    /// Opens an existing database for offline reads and dry runs; never creates one.
    pub fn open_existing(path: &Path) -> anyhow::Result<Self> {
        Self::open_mode(path, false)
    }

    /// A read-only in-memory view of the published single-file snapshot, for reads
    /// while another process owns it. The owner only replaces that path atomically, so
    /// the open file is one complete image; no ownership, workspace or companion file is
    /// used, and nothing is written back.
    pub fn open_published(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::init(conn, None, false)
    }

    fn open_mode(path: &Path, create: bool) -> anyhow::Result<Self> {
        super::published::open(path, create)
    }

    /// Fixtures choose a private namespace; production always uses OS tmp.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn open_in(path: &Path, create: bool, root: PathBuf) -> anyhow::Result<Self> {
        super::published::open_in(path, create, root)
    }

    /// A private in-memory store (tests, and the CLI's dry runs).
    pub fn memory() -> Self {
        Self::init(Connection::open_in_memory().expect("in-memory SQLite"), None, true).expect("in-memory schema")
    }

    /// An in-memory store holding the config file `text` (tests).
    pub fn memory_with(text: &str) -> Self {
        let store = Self::memory();
        store.import_yaml(text, "import", "").expect("config imports");
        store
    }

    pub(super) fn init(mut conn: Connection, path: Option<PathBuf>, create: bool) -> anyhow::Result<Self> {
        initialize(&mut conn, path.is_some(), create)?;
        let state = State::decode(&conn)?;
        Ok(Self {
            state: RwLock::new(Arc::new(state)),
            writer: Mutex::new(None),
            grant_sources: RwLock::default(),
            held_logins: Mutex::default(),
            held_login_sources: RwLock::default(),
            rejected_login_sources: RwLock::default(),
            admission_pins: Mutex::default(),
            subscriptions: Arc::default(),
            conn: Some(Mutex::new(conn)),
            path,
            disk: None,
        })
    }

    /// Encodes one accepted complete snapshot into a new standalone SQLite file;
    /// never reads the working database or replaces an existing destination.
    pub fn backup(&self, destination: &Path) -> anyhow::Result<()> {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(destination)?;
        let result = self.current().encode(destination).and_then(|()| {
            file.sync_all()?;
            Ok(())
        });
        drop(file);
        if result.is_err() {
            let _ = std::fs::remove_file(destination);
        }
        result?;
        Ok(())
    }
}
