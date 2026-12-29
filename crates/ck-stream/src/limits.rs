use std::{ffi::CString, io, os::unix::ffi::OsStrExt, path::PathBuf, time::Duration};

use crate::{
    FRAME_BYTES,
    publication::{Frame, Index},
};

pub const MAX_POOL_BYTES: usize = 4 * 1024 * 1024 * 1024;
/// 256 MiB per exchange (Settled 41).
pub const MAX_STREAM_FRAMES: u32 = 16_384;
const DEFAULT_EVENT_BYTES: usize = 16 << 20;
const MIN_EXCHANGE_METADATA: usize = 8 * 1024 * 1024;
// Reserve an eighth when the exchange minimum fits. A 15,000-item continuation fits in the
// remaining 168 MiB of a 1 GiB container.
const RESERVED_FRACTION: usize = 8;
const MAX_EXCHANGE_METADATA: usize = 256 * 1024 * 1024;
const HEAP_HEADROOM: usize = 64 * 1024 * 1024;

/// Deploy-only settings. `None` selects the capped default, not an unlimited pool.
#[derive(Clone, Debug)]
pub struct Config {
    pub directory: PathBuf,
    pub pool_bytes: Option<usize>,
    /// Persistent warm backing, rounded up to frames. None or zero disables the reserve.
    pub startup_reserve_bytes: Option<usize>,
    pub max_frames: Option<u32>,
    pub max_event_bytes: usize,
    /// A nonzero value replaces the default exchange ceiling. Without a cgroup limit,
    /// the shared budget grows to accommodate it.
    pub max_metadata_bytes: usize,
    pub cache_ttl: Duration,
    /// Streams live at once. Not a cache limit: creating a stream with none free evicts the
    /// least recently read idle exchange.
    pub header_slots: u32,
    pub workers: usize,
}

impl Config {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            pool_bytes: None,
            startup_reserve_bytes: None,
            max_frames: None,
            max_event_bytes: DEFAULT_EVENT_BYTES,
            max_metadata_bytes: 0,
            cache_ttl: Duration::from_secs(3600),
            // Two headers for each of the 65,536 possible request IDs. Empty streams need
            // a bound too, but the semaphore reserves no storage for unused headers.
            header_slots: 131_072,
            workers: std::thread::available_parallelism().map_or(1, usize::from),
        }
    }

    /// Resolve the default directory without falling back to a public temporary path.
    pub fn from_environment() -> io::Result<Self> {
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| invalid("set XDG_RUNTIME_DIR"))?;
        Ok(Self::new(PathBuf::from(directory).join("cooker")))
    }

    pub(crate) fn resolve(&self) -> io::Result<Limits> {
        let mut path = self.directory.as_path();
        while !path.exists() {
            path = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or_else(|| invalid("pool directory must have an existing parent"))?;
        }
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| invalid("directory contains NUL"))?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: path is NUL terminated and stat points to writable storage of the ABI type.
        if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful statvfs initialized every field.
        let stat = unsafe { stat.assume_init() };
        let fs_cap = (stat.f_blocks as u128 * stat.f_frsize as u128 / 2).min(usize::MAX as u128) as usize;
        self.resolve_caps(fs_cap, cgroup_cap()?)
    }

    fn resolve_caps(&self, fs_cap: usize, cgroup: Option<usize>) -> io::Result<Limits> {
        if self
            .pool_bytes
            .is_some_and(|n| n == 0 || n % FRAME_BYTES != 0 || n > MAX_POOL_BYTES)
        {
            return Err(invalid("pool_bytes must be a nonzero multiple of 16384 at most 4 GiB"));
        }
        // A 1 MiB answer with varying 300-byte records spends about 15% on tables.
        // Budget a quarter of the pool to include readers and scratch.
        let available = cgroup.unwrap_or(usize::MAX).saturating_sub(HEAP_HEADROOM);
        let bytes = self
            .pool_bytes
            .unwrap_or(MAX_POOL_BYTES)
            .min(fs_cap)
            .min(available - available.div_ceil(5));
        let pool_frames = u32::try_from(bytes / FRAME_BYTES).map_err(|_| invalid("pool capacity overflow"))?;
        let capacity_bytes = pool_frames as usize * FRAME_BYTES;
        let ceiling = match self.max_metadata_bytes {
            0 => MAX_EXCHANGE_METADATA,
            limit => limit,
        };
        let total_metadata_bytes = match cgroup {
            Some(_) => available - capacity_bytes,
            None => {
                let minimum = self.max_metadata_bytes.max(MIN_EXCHANGE_METADATA);
                (capacity_bytes / 4).max(minimum.saturating_add(minimum.div_ceil(RESERVED_FRACTION - 1)))
            }
        };
        let share = total_metadata_bytes - total_metadata_bytes.div_ceil(RESERVED_FRACTION);
        let max_metadata_bytes = share.max(MIN_EXCHANGE_METADATA).min(total_metadata_bytes).min(ceiling);
        let reserve_bytes = self.startup_reserve_bytes.unwrap_or_default();
        if reserve_bytes > capacity_bytes {
            return Err(invalid("startup_reserve_bytes exceeds the resolved pool capacity"));
        }
        let startup_reserve_frames = reserve_bytes.div_ceil(FRAME_BYTES) as u32;
        let max_frames = self.max_frames.unwrap_or(MAX_STREAM_FRAMES.min(pool_frames));
        if !(4..=MAX_STREAM_FRAMES).contains(&max_frames) || max_frames > pool_frames {
            return Err(invalid("max_frames must be between 4 and min(16384, pool_frames)"));
        }
        // A small pool can hold less than one full event. Only the default shrinks to fit.
        let frame_bytes = max_frames as usize * FRAME_BYTES;
        let max_event_bytes = match self.max_event_bytes {
            DEFAULT_EVENT_BYTES => DEFAULT_EVENT_BYTES.min(frame_bytes),
            limit => limit,
        };
        if max_event_bytes == 0
            || max_event_bytes > frame_bytes
            || self.cache_ttl.is_zero()
            || self.header_slots == 0
            || self.workers == 0
        {
            return Err(invalid("invalid event size, cache ttl, header slots or worker count"));
        }
        let minimum = (max_frames as usize)
            .checked_mul(std::mem::size_of::<Frame>())
            .and_then(|n| n.checked_add(std::mem::size_of::<Index>()))
            .and_then(|n| n.checked_add(crate::publication::READER_BYTES))
            .ok_or_else(|| invalid("metadata capacity overflow"))?;
        if max_metadata_bytes < minimum {
            return Err(invalid("metadata limit cannot hold the frame table, event and reader"));
        }
        Ok(Limits {
            pool_frames,
            startup_reserve_frames,
            max_frames,
            max_event_bytes,
            max_metadata_bytes,
            total_metadata_bytes,
            cache_ttl: self.cache_ttl,
            header_slots: self.header_slots,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Metadata bytes shared by all exchanges in the store.
    pub total_metadata_bytes: usize,
    pub pool_frames: u32,
    pub startup_reserve_frames: u32,
    pub max_frames: u32,
    pub max_event_bytes: usize,
    pub max_metadata_bytes: usize,
    pub cache_ttl: Duration,
    /// The most streams that can be live together.
    pub header_slots: u32,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn cgroup_cap() -> io::Result<Option<usize>> {
    let membership = std::fs::read_to_string("/proc/self/cgroup")?;
    let Some(relative) = membership.lines().find_map(|line| line.strip_prefix("0::")) else {
        return Ok(None);
    };
    let root = std::path::Path::new("/sys/fs/cgroup");
    let mut path = root.join(relative.trim_start_matches('/'));
    let mut cap = None;
    loop {
        match std::fs::read_to_string(path.join("memory.max")) {
            Ok(value) if value.trim() != "max" => {
                let value: usize = value.trim().parse().map_err(|_| invalid("invalid cgroup memory.max"))?;
                cap = Some(cap.map_or(value, |old: usize| old.min(value)));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if path == root || !path.pop() {
            break;
        }
    }
    Ok(cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    const F: usize = FRAME_BYTES;

    #[test]
    fn pool_and_metadata_share_the_memory_limit() {
        let config = Config::new(PathBuf::from("/unused"));
        for (mib, frames) in [(128, 3276), (512, 22937), (2048, 101580)] {
            let limit = mib << 20;
            let limits = config.resolve_caps(MAX_POOL_BYTES, Some(limit)).unwrap();
            assert_eq!(limits.pool_frames, frames);
            let pool = frames as usize * F;
            assert_eq!(pool + limits.total_metadata_bytes + HEAP_HEADROOM, limit);
        }
        let limits = config.resolve_caps(MAX_POOL_BYTES, None).unwrap();
        assert_eq!(limits.pool_frames, 262_144);
        assert_eq!(limits.total_metadata_bytes, 1 << 30);
        for mib in [1, 32, 33] {
            let tiny = config.resolve_caps(mib << 20, None).unwrap();
            assert_eq!(tiny.max_event_bytes, mib.min(16) << 20);
            assert_eq!(tiny.max_metadata_bytes, 8 << 20);
            assert!(tiny.total_metadata_bytes > tiny.max_metadata_bytes);
        }
        let tight = config.resolve_caps(1 << 20, Some(66 << 20)).unwrap();
        assert_eq!(tight.total_metadata_bytes, 1 << 20);
        assert_eq!(tight.max_metadata_bytes, tight.total_metadata_bytes);
        assert!(config.resolve_caps(MAX_POOL_BYTES, Some(HEAP_HEADROOM)).is_err());
    }

    #[test]
    fn metadata_leaves_room_for_other_exchanges() {
        let config = Config::new(PathBuf::from("/unused"));
        let limits = config.resolve_caps(MAX_POOL_BYTES, Some(1 << 30)).unwrap();
        assert_eq!(limits.total_metadata_bytes, 192 << 20);
        assert_eq!(limits.max_metadata_bytes, 168 << 20);
        for mib in [128, 512, 2048] {
            let limits = config.resolve_caps(MAX_POOL_BYTES, Some(mib << 20)).unwrap();
            assert!(limits.max_metadata_bytes < limits.total_metadata_bytes);
        }
    }

    #[test]
    fn metadata_uses_the_memory_left_by_a_filesystem_limited_pool() {
        let config = Config::new(PathBuf::from("/unused"));
        let limits = config.resolve_caps(32 << 20, Some(2048 << 20)).unwrap();
        assert_eq!(limits.pool_frames, 2048);
        assert_eq!(limits.total_metadata_bytes, 1952 << 20);
    }

    #[test]
    fn metadata_without_a_cgroup_allows_one_large_exchange() {
        let mut config = Config::new(PathBuf::from("/unused"));
        config.max_metadata_bytes = 64 << 20;
        let limits = config.resolve_caps(64 << 20, None).unwrap();
        assert_eq!(limits.max_metadata_bytes, config.max_metadata_bytes);
        assert!(limits.max_metadata_bytes < limits.total_metadata_bytes);
    }

    #[test]
    fn small_pool_derives_quota_and_rejects_explicit_overcommit() {
        let mut config = Config::new(PathBuf::from("/unused"));
        config.max_event_bytes = 11 * F;
        assert!(config.resolve_caps(10 * F, None).is_err());
        config.max_event_bytes = 2 * F;
        let limits = config.resolve_caps(10 * F, None).unwrap();
        assert_eq!(limits.pool_frames, 10);
        assert_eq!(limits.max_frames, 10);
        config.max_frames = Some(11);
        assert!(config.resolve_caps(10 * F, None).is_err());
        config.max_frames = None;
        assert_eq!(
            config
                .resolve_caps(10 * F, Some(HEAP_HEADROOM + 8 * F))
                .unwrap()
                .max_frames,
            6
        );
        assert!(config.resolve_caps(3 * F, None).is_err());
        config.startup_reserve_bytes = Some(10 * F);
        assert_eq!(config.resolve_caps(10 * F, None).unwrap().startup_reserve_frames, 10);
        config.startup_reserve_bytes = Some(10 * F + 1);
        assert!(config.resolve_caps(10 * F, None).is_err());
        config.startup_reserve_bytes = Some(F + 1);
        assert_eq!(config.resolve_caps(10 * F, None).unwrap().startup_reserve_frames, 2);
        config.startup_reserve_bytes = Some(0);
        assert_eq!(config.resolve_caps(10 * F, None).unwrap().startup_reserve_frames, 0);
    }

    #[test]
    fn stream_limits_are_exact_frame_multiples() {
        // (bytes, frames): the per-stream limit and the pool ceiling are whole frames.
        for (bytes, frames) in [(256 << 20, 16_384), (MAX_POOL_BYTES, 262_144)] {
            assert_eq!(bytes % F, 0, "{bytes}");
            assert_eq!(bytes / F, frames);
        }
        assert_eq!(MAX_STREAM_FRAMES as usize, 16_384);
        let config = Config::new(PathBuf::from("/unused"));
        let limits = config.resolve_caps(MAX_POOL_BYTES, None).unwrap();
        assert_eq!((limits.pool_frames, limits.max_frames), (262_144, MAX_STREAM_FRAMES));
        let mut config = config;
        config.max_frames = Some(4);
        config.max_event_bytes = F;
        for (pool_bytes, accepted) in [
            (4 * F, true),
            (4 * F + 1, false),
            (MAX_POOL_BYTES, true),
            (MAX_POOL_BYTES + F, false),
        ] {
            config.pool_bytes = Some(pool_bytes);
            assert_eq!(
                config.resolve_caps(MAX_POOL_BYTES, None).is_ok(),
                accepted,
                "{pool_bytes}"
            );
        }
    }
}
