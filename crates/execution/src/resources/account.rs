use super::{now_ms, sql, LocalResourcePool};
use crate::{LocalExecutor, Result};
use aros_protocol::{AccountComputeResources, AccountResourceJobs, AccountResources};
#[cfg(target_os = "linux")]
use std::{path::Path, time::Instant};

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) struct CpuSample {
    at: Instant,
    usage_usec: u64,
    inode: u64,
}

#[cfg(target_os = "linux")]
impl CpuSample {
    fn usage_since(&self, previous: &Self) -> Option<(f64, u64)> {
        let elapsed = self.at.duration_since(previous.at);
        if self.inode != previous.inode || elapsed.as_millis() < 100 || elapsed.as_secs() > 30 { return None; }
        let used = self.usage_usec.checked_sub(previous.usage_usec)?;
        Some((used as f64 / (elapsed.as_secs_f64() * 1000.0), elapsed.as_millis().min(u64::MAX as u128) as u64))
    }
}

impl LocalExecutor {
    pub fn account_resources(&self) -> Result<AccountResources> {
        let mut result = AccountResources {
            as_of: now_ms() as u64,
            compute: AccountComputeResources {
                enforcement: "unconfigured".into(),
                ..Default::default()
            },
            jobs: None,
            model_requests_active: None,
        };
        let Some(binding) = self.local_resources.get() else { return Ok(result) };
        result.jobs = Some(binding.pool.account_jobs(&binding.user_id)?);
        result.compute.enforcement = "reservations_only".into();
        if let Some(environment) = &binding.pool.settings.user_environment {
            result.compute.cpu_limit_millis = Some(environment.cpu_millis);
            result.compute.memory_limit_bytes = Some(environment.memory_bytes);
            result.compute.enforcement = "container_user_cgroup".into();
            if let Some(slice) = self.user_container_slice() {
                binding.pool.sample_account(&binding.user_id, &slice, &mut result.compute);
            }
        }
        Ok(result)
    }
}

impl LocalResourcePool {
    fn account_jobs(&self, user: &str) -> Result<AccountResourceJobs> {
        self.reconcile()?;
        self.db.lock().unwrap().query_row(
            "SELECT COALESCE(SUM(CASE WHEN allocation IS NOT NULL AND uncertain=0 THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN allocation IS NULL AND uncertain=0 THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN uncertain!=0 THEN 1 ELSE 0 END),0)
             FROM leases WHERE user_id=?1",
            [user],
            |row| Ok(AccountResourceJobs { running: row.get(0)?, queued: row.get(1)?, uncertain: row.get(2)? }),
        ).map_err(sql)
    }

    #[cfg(target_os = "linux")]
    fn sample_account(&self, user: &str, slice: &str, compute: &mut AccountComputeResources) {
        let mut samples = self.account_samples.lock().unwrap();
        let sample = read_cgroup(Path::new("/sys/fs/cgroup"), slice, compute);
        match sample {
            Some(current) => {
                if let Some(previous) = samples.get(user) {
                    if let Some((used, elapsed)) = current.usage_since(previous) {
                        compute.cpu_used_millis = Some(used);
                        compute.cpu_sample_ms = Some(elapsed);
                    } else if current.inode == previous.inode && current.usage_usec >= previous.usage_usec
                        && current.at.duration_since(previous.at).as_millis() < 100 {
                        return;
                    }
                }
                samples.insert(user.into(), current);
            }
            None => { samples.remove(user); }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn sample_account(&self, _: &str, _: &str, _: &mut AccountComputeResources) {}
}

#[cfg(target_os = "linux")]
fn read_cgroup(root: &Path, slice: &str, compute: &mut AccountComputeResources) -> Option<CpuSample> {
    use std::os::unix::fs::MetadataExt;
    let name = slice.strip_suffix(".slice")?;
    let mut path = root.to_path_buf();
    for (index, _) in name.match_indices('-') {
        path.push(format!("{}.slice", &name[..index]));
    }
    path.push(slice);
    let metadata = std::fs::metadata(&path).ok()?;
    for parent in path.ancestors().take_while(|parent| parent.starts_with(root)) {
        if let Some(limit) = std::fs::read_to_string(parent.join("memory.max")).ok()
            .and_then(|value| value.trim().parse::<u64>().ok()) {
            compute.memory_limit_bytes = Some(compute.memory_limit_bytes.map_or(limit, |configured| configured.min(limit)));
        }
        if let Some(limit) = std::fs::read_to_string(parent.join("cpu.max")).ok().and_then(|value| cpu_limit(&value)) {
            compute.cpu_limit_millis = Some(compute.cpu_limit_millis.map_or(limit, |configured| configured.min(limit)));
        }
    }
    compute.memory_used_bytes = std::fs::read_to_string(path.join("memory.current")).ok()
        .and_then(|value| value.trim().parse().ok());
    let usage_usec = std::fs::read_to_string(path.join("cpu.stat")).ok().and_then(|value| {
        value.lines().find_map(|line| {
            let (key, value) = line.split_once(' ')?;
            (key == "usage_usec").then(|| value.trim().parse::<u64>().ok()).flatten()
        })
    });
    if compute.memory_used_bytes.is_some() || usage_usec.is_some() {
        compute.measured_at = Some(now_ms() as u64);
    }
    usage_usec.map(|usage_usec| CpuSample { at: Instant::now(), usage_usec, inode: metadata.ino() })
}

#[cfg(target_os = "linux")]
fn cpu_limit(value: &str) -> Option<u64> {
    let mut fields = value.split_whitespace();
    let quota = fields.next()?.parse::<u64>().ok()?;
    let period = fields.next()?.parse::<u64>().ok()?;
    quota.checked_mul(1000)?.checked_div(period)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{fs, time::Duration};

    #[test]
    fn account_cgroup_usage_respects_parent_limits_and_missing_meters() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("research.slice/research-users.slice");
        let own = parent.join("research-users-one.slice");
        fs::create_dir_all(&own).unwrap();
        fs::write(parent.join("cpu.max"), "200000 100000\n").unwrap();
        fs::write(parent.join("memory.max"), "1024\n").unwrap();
        fs::write(own.join("cpu.max"), "400000 100000\n").unwrap();
        fs::write(own.join("memory.max"), "4096\n").unwrap();
        fs::write(own.join("cpu.stat"), "usage_usec 8000000\nuser_usec 6000000\n").unwrap();
        fs::write(own.join("memory.current"), "384\n").unwrap();
        let mut compute = AccountComputeResources {
            cpu_limit_millis: Some(4000), memory_limit_bytes: Some(4096), ..Default::default()
        };
        let sample = read_cgroup(root.path(), "research-users-one.slice", &mut compute).unwrap();
        assert_eq!(sample.usage_usec, 8_000_000);
        assert_eq!(compute.cpu_limit_millis, Some(2000));
        assert_eq!(compute.memory_limit_bytes, Some(1024));
        assert_eq!(compute.memory_used_bytes, Some(384));
        assert!(compute.cpu_used_millis.is_none());
        assert!(compute.measured_at.is_some());
        let mut other = AccountComputeResources::default();
        assert!(read_cgroup(root.path(), "research-users-two.slice", &mut other).is_none());
        assert!(other.memory_used_bytes.is_none());
        fs::write(own.join("memory.current"), "unavailable").unwrap();
        fs::remove_file(own.join("cpu.stat")).unwrap();
        let mut unreadable = AccountComputeResources::default();
        assert!(read_cgroup(root.path(), "research-users-one.slice", &mut unreadable).is_none());
        assert!(unreadable.memory_used_bytes.is_none());
        assert!(unreadable.measured_at.is_none());
    }

    #[test]
    fn cpu_usage_tracks_time_and_does_not_join_recreated_cgroups() {
        let first = CpuSample { at: Instant::now(), usage_usec: 1_000_000, inode: 1 };
        let mut next = CpuSample { at: first.at + Duration::from_secs(2), usage_usec: 5_000_000, inode: 1 };
        assert_eq!(next.usage_since(&first), Some((2000.0, 2000)));
        next.inode = 2;
        assert_eq!(next.usage_since(&first), None);
        next.inode = 1;
        next.at = first.at + Duration::from_secs(3600);
        assert_eq!(next.usage_since(&first), None);
        next.at = first.at + Duration::from_secs(2);
        next.usage_usec = 100;
        assert_eq!(next.usage_since(&first), None);
    }
}
