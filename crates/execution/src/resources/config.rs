use super::invalid;
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::PathBuf};

/// Deployment-owned admission, with optional shared container user environments.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalResourcePoolConfig {
    /// Set the same absolute directory for server processes sharing one host.
    pub state_root: Option<PathBuf>,
    pub pool_id: String,
    /// Zero selects capacity from the pool's CPU reservation and job defaults.
    pub max_processes: u32,
    /// None preserves an explicit reservation or detects CPUs on idle startup.
    pub cpu_millis: Option<u64>,
    /// None preserves an explicit reservation or detects RAM on idle startup.
    pub memory_bytes: Option<u64>,
    pub default_cpu_millis: u64,
    pub default_memory_bytes: u64,
    pub user_environment: Option<UserEnvironmentResources>,
    /// Explicit deployment inventory. Empty means no GPU admission.
    pub gpus: Vec<LocalGpuCapacity>,
    /// After this age, capacity drains for the oldest waiting request.
    pub starvation_guard_ms: u64,
}
impl Default for LocalResourcePoolConfig {
    fn default() -> Self {
        Self {
            state_root: None,
            pool_id: "host".into(),
            max_processes: 0,
            cpu_millis: None,
            memory_bytes: None,
            default_cpu_millis: 1000,
            default_memory_bytes: 256 * 1024 * 1024,
            user_environment: None,
            gpus: Vec::new(),
            starvation_guard_ms: 30_000,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserEnvironmentResources {
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub container_slice_prefix: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalGpuCapacity {
    /// Stable CUDA GPU/MIG UUID; ordinal device numbers are not pool identity.
    pub device_id: String,
    pub memory_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalResourceCapacity {
    pub max_processes: u32,
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub gpus: Vec<LocalGpuCapacity>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Settings {
    pub pool_id: String,
    pub capacity: LocalResourceCapacity,
    // Older pools do not record the origin. Preserve their reservations.
    #[serde(default)]
    pub automatic_cpu: bool,
    #[serde(default)]
    pub automatic_memory: bool,
    pub default_cpu_millis: u64,
    pub default_memory_bytes: u64,
    pub starvation_guard_ms: u64,
    #[serde(default)]
    pub user_environment: Option<UserEnvironmentResources>,
}
impl LocalResourcePoolConfig {
    pub(super) fn resolve(&self, previous: Option<&Settings>, idle: bool) -> Result<Settings> {
        if self.pool_id.is_empty()
            || self.pool_id.len() > 128
            || !self
                .pool_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
        {
            return Err(invalid("resource pool_id must be an ASCII identifier"));
        }
        let automatic_cpu = self.cpu_millis.is_none() && previous.is_none_or(|p| p.automatic_cpu);
        let automatic_memory = self.memory_bytes.is_none() && previous.is_none_or(|p| p.automatic_memory);
        let cpu_millis = match self
            .cpu_millis
            .or_else(|| previous.filter(|_| !(idle && automatic_cpu)).map(|p| p.capacity.cpu_millis))
        {
            Some(value) => value,
            None => std::thread::available_parallelism()?.get() as u64 * 1000,
        };
        let memory_bytes = match self
            .memory_bytes
            .or_else(|| previous.filter(|_| !(idle && automatic_memory)).map(|p| p.capacity.memory_bytes))
        {
            Some(value) => value,
            None => total_memory()?.saturating_mul(3) / 4,
        };
        if self.max_processes > 65536
            || cpu_millis == 0
            || memory_bytes == 0
            || self.default_cpu_millis == 0
            || self.default_cpu_millis > cpu_millis
            || self.default_memory_bytes == 0
            || self.default_memory_bytes > memory_bytes
            || self.starvation_guard_ms == 0
        {
            return Err(invalid("resource capacity/default reservation must be positive; defaults must fit capacity"));
        }
        let max_processes = if self.max_processes == 0 {
            (cpu_millis / self.default_cpu_millis).clamp(1, 65536) as u32
        } else {
            self.max_processes
        };
        if let Some(user) = &self.user_environment {
            if user.cpu_millis == 0 || user.cpu_millis > cpu_millis
                || user.memory_bytes == 0 || user.memory_bytes > memory_bytes
                || self.default_cpu_millis > user.cpu_millis
                || self.default_memory_bytes > user.memory_bytes
                || user.container_slice_prefix.is_empty()
                || user.container_slice_prefix.len() > 96
                || !user.container_slice_prefix.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                || user.container_slice_prefix.starts_with('-')
                || user.container_slice_prefix.ends_with('-')
            {
                return Err(invalid("user environment must fit the pool and contain default requests; container_slice_prefix must be a unit name prefix"));
            }
        }
        let mut ids = HashSet::new();
        for gpu in &self.gpus {
            if gpu.memory_bytes == 0
                || gpu.device_id.len() > 128
                || !(gpu.device_id.starts_with("GPU-") || gpu.device_id.starts_with("MIG-"))
                || !gpu
                    .device_id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_/".contains(&c))
                || !ids.insert(&gpu.device_id)
            {
                return Err(invalid(
                    "GPU capacity requires distinct GPU/MIG UUIDs and positive memory_bytes",
                ));
            }
        }
        Ok(Settings {
            automatic_cpu,
            automatic_memory,
            pool_id: self.pool_id.clone(),
            capacity: LocalResourceCapacity {
                max_processes,
                cpu_millis,
                memory_bytes,
                gpus: self.gpus.clone(),
            },
            default_cpu_millis: self.default_cpu_millis,
            default_memory_bytes: self.default_memory_bytes,
            starvation_guard_ms: self.starvation_guard_ms,
            user_environment: self.user_environment.clone(),
        })
    }
}

#[cfg(target_os = "linux")]
fn total_memory() -> Result<u64> {
    let data = std::fs::read_to_string("/proc/meminfo")?;
    let mut bytes = data
        .lines()
        .find_map(|line| {
            line.strip_prefix("MemTotal:")
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        })
        .and_then(|v| v.checked_mul(1024))
        .ok_or_else(|| invalid("host RAM unavailable; set resource memory_bytes"))?;
    // A service may itself run inside a cgroup; do not use the full host's RAM
    // as an automatic capacity when a visible cgroup has a smaller hard cap.
    for path in [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ] {
        if let Ok(limit) = std::fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .parse::<u64>()
        {
            if limit > 0 {
                bytes = bytes.min(limit);
            }
        }
    }
    Ok(bytes)
}

#[cfg(target_os = "macos")]
fn total_memory() -> Result<u64> {
    let mut value = 0_u64;
    let mut length = std::mem::size_of::<u64>();
    let result = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut value as *mut u64).cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(value)
}

#[cfg(windows)]
fn total_memory() -> Result<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(status.ullTotalPhys)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn total_memory() -> Result<u64> {
    Err(invalid(
        "automatic memory capacity unavailable on this OS; set resource memory_bytes",
    ))
}
