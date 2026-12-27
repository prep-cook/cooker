// The schema and its free functions are ck-utils' `config_db::schema`.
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
        let mut conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::init(&mut conn, None, false)
    }

    fn open_mode(path: &Path, create: bool) -> anyhow::Result<Self> {
        super::published::open(path, create)
    }

    /// Fixtures choose a private namespace; production uses one beside the database.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn open_in(path: &Path, create: bool, root: PathBuf) -> anyhow::Result<Self> {
        super::published::open_in(path, create, root)
    }

    /// A private in-memory store (tests, and the CLI's dry runs).
    pub fn memory() -> Self {
        let mut conn = Connection::open_in_memory().expect("in-memory SQLite");
        Self::init(&mut conn, None, true).expect("in-memory schema")
    }

    /// An in-memory store holding the config file `text` (tests).
    pub fn memory_with(text: &str) -> Self {
        let store = Self::memory();
        store.import_yaml(text, "import", "").expect("config imports");
        store
    }

    /// Loads the whole state from `conn`; the store serves it from memory.
    pub(super) fn init(conn: &mut Connection, path: Option<PathBuf>, create: bool) -> anyhow::Result<Self> {
        initialize(conn, path.is_some(), create)?;
        let state = State::decode(conn)?;
        Ok(Self {
            state: RwLock::new(Arc::new(state)),
            writer: Mutex::new(None),
            grant_sources: RwLock::default(),
            held_logins: Mutex::default(),
            held_login_sources: RwLock::default(),
            rejected_login_sources: RwLock::default(),
            admission_pins: Mutex::default(),
            subscriptions: Arc::default(),
            path,
            disk: None,
        })
    }

    /// Encodes one accepted complete snapshot into a new standalone SQLite file;
    /// never reads the working database or replaces an existing destination. The file is
    /// built under a private name beside it, so `destination` only ever names a complete
    /// image, also when the process is killed on the way.
    pub fn backup(&self, destination: &Path) -> anyhow::Result<()> {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt as _;
        // Opened first, so a directory that cannot be synced fails before anything is published.
        #[cfg(unix)]
        let directory = {
            // A bare file name has the empty path as its parent.
            let parent = destination.parent().filter(|p| !p.as_os_str().is_empty());
            std::fs::File::open(parent.unwrap_or(Path::new(".")))?
        };
        // Not made from the destination's name, which may leave no room for a suffix.
        let temporary = destination.with_file_name(format!(".backup-{}.tmp", uuid::Uuid::new_v4().simple()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(&temporary)?;
        let result = self.current().encode(&temporary).and_then(|()| {
            file.sync_all()?;
            // Unlike a rename, a hard link fails when the destination exists.
            std::fs::hard_link(&temporary, destination)?;
            Ok(())
        });
        drop(file);
        let _ = std::fs::remove_file(&temporary);
        result?;
        #[cfg(unix)]
        directory.sync_all()?;
        Ok(())
    }
}
