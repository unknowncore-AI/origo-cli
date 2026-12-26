use super::config::Settings;
use super::{Need, Record};
use aros_protocol::{ExecutionGpuAllocation, ExecutionResourceBinding};
use std::collections::HashMap;

/// A slow native slot probe must not monopolize the scheduler's first choice.
/// Plan later candidates against the resources of all earlier choices. These
/// allocations are temporary calculations, never additional durable owners.
/// Commit still compares the original pool revision before allocating anything.
pub(super) fn for_request(
    settings: &Settings,
    mut rows: Vec<Record>,
    mut fairness: HashMap<String, i64>,
    now_ms: i64,
    id: &str,
) -> Option<ExecutionResourceBinding> {
    let mut sequence = fairness.values().copied().max().unwrap_or(0);
    loop {
        let (chosen, binding) = choose(settings, &rows, &fairness, now_ms)?;
        if chosen == id {
            return Some(binding);
        }
        sequence += 1;
        fairness.insert(binding.user_id.clone(), sequence);
        rows.iter_mut().find(|r| r.id == chosen)?.allocation = Some(binding);
    }
}

/// Select one feasible request. Current dominant resource share and last grant
/// sequence order users; each user's earliest feasible request is preferred.
/// Backend slots and compute resources are considered together. An aged head
/// reserves what it needs while unrelated spare capacity remains usable.
pub(super) fn choose(
    settings: &Settings,
    rows: &[Record],
    fairness: &HashMap<String, i64>,
    now_ms: i64,
) -> Option<(String, ExecutionResourceBinding)> {
    let active: Vec<_> = rows.iter().filter_map(|r| r.allocation.as_ref()).collect();
    let mut users: HashMap<&str, Vec<&ExecutionResourceBinding>> = HashMap::new();
    for binding in &active {
        users.entry(&binding.user_id).or_default().push(binding);
    }
    let shares: HashMap<_, _> = users
        .iter()
        .map(|(user, bindings)| (*user, share(settings, bindings)))
        .collect();
    let mut backend_usage = HashMap::new();
    for record in rows.iter().filter(|r| r.allocation.is_some()) {
        *backend_usage.entry(backend_key(record)).or_insert(0usize) += 1;
    }
    let mut pending: Vec<_> = rows
        .iter()
        .filter(|r| {
            r.ready
                && r.allocation.is_none()
                && backend_usage.get(&backend_key(r)).copied().unwrap_or(0)
                    < r.backend.max_concurrent()
        })
        .collect();
    pending.sort_by(|a, b| {
        let aged_a = now_ms.saturating_sub(a.created_ms) as u64 >= settings.starvation_guard_ms;
        let aged_b = now_ms.saturating_sub(b.created_ms) as u64 >= settings.starvation_guard_ms;
        aged_b.cmp(&aged_a).then_with(|| {
            if aged_a {
                return a.seq.cmp(&b.seq);
            }
            if a.user_id == b.user_id {
                return a.seq.cmp(&b.seq);
            }
            shares
                .get(a.user_id.as_str())
                .unwrap_or(&0.0)
                .total_cmp(shares.get(b.user_id.as_str()).unwrap_or(&0.0))
            .then_with(|| {
                fairness
                    .get(&a.user_id)
                    .unwrap_or(&0)
                    .cmp(fairness.get(&b.user_id).unwrap_or(&0))
            })
            .then_with(|| a.seq.cmp(&b.seq))
        })
    });
    let head = *pending.first()?;
    let aged = now_ms.saturating_sub(head.created_ms) as u64 >= settings.starvation_guard_ms;
    for record in &pending {
        if let Some(mut binding) = allocate(settings, &record.need, &active, &record.user_id) {
            if aged
                && record.id != head.id
                && !preserves_head(settings, &head.need, &head.user_id, &active, &binding)
            {
                continue;
            }
            binding.lease_id = record.id.clone();
            binding.user_id = record.user_id.clone();
            return Some((record.id.clone(), binding));
        }
    }
    None
}

fn backend_key(record: &Record) -> (&std::path::Path, &str) {
    (
        record.directory.parent().unwrap_or(&record.directory),
        record.backend.id(),
    )
}

fn preserves_head(
    settings: &Settings,
    need: &Need,
    user_id: &str,
    active: &[&ExecutionResourceBinding],
    candidate: &ExecutionResourceBinding,
) -> bool {
    if need.gpu_count > 0 && !candidate.gpus.is_empty() {
        return false;
    }
    let reserve = Need {
        gpu_count: 0,
        gpu_memory_bytes: None,
        ..need.clone()
    };
    let mut after = active.to_vec();
    after.push(candidate);
    if after.len() < settings.capacity.max_processes as usize
        && cpu_memory_usage(settings, &after) == cpu_memory_usage(settings, active)
    {
        return true;
    }
    allocate(settings, &reserve, &after, user_id).is_some()
}

fn share(settings: &Settings, bindings: &[&ExecutionResourceBinding]) -> f64 {
    let c = &settings.capacity;
    let (cpu, memory) = cpu_memory_usage(settings, bindings);
    let mut value = (bindings.len() as f64 / c.max_processes as f64)
        .max(cpu as f64 / c.cpu_millis as f64)
        .max(memory as f64 / c.memory_bytes as f64);
    for gpu in &c.gpus {
        let used: u64 = bindings
            .iter()
            .flat_map(|b| &b.gpus)
            .filter(|b| b.device_id == gpu.device_id)
            .map(|b| b.memory_bytes)
            .sum();
        value = value.max(used as f64 / gpu.memory_bytes as f64);
    }
    value
}

pub(super) fn cpu_memory_usage(settings: &Settings, active: &[&ExecutionResourceBinding]) -> (u64, u64) {
    let mut users = HashMap::<&str, (u64, u64)>::new();
    let (mut cpu, mut memory) = (0u64, 0u64);
    for binding in active {
        if let Some(environment) = &settings.user_environment {
            if binding.enforcement == "container_user_cgroup" {
                let used = users.entry(&binding.user_id).or_default();
                used.0 = used.0.saturating_add(binding.cpu_millis).min(environment.cpu_millis);
                used.1 = used.1.saturating_add(binding.memory_bytes).min(environment.memory_bytes);
                continue;
            }
        }
        cpu = cpu.saturating_add(binding.cpu_millis);
        memory = memory.saturating_add(binding.memory_bytes);
    }
    for (user_cpu, user_memory) in users.into_values() {
        cpu = cpu.saturating_add(user_cpu);
        memory = memory.saturating_add(user_memory);
    }
    (cpu, memory)
}

pub(super) fn allocate(
    settings: &Settings,
    need: &Need,
    active: &[&ExecutionResourceBinding],
    user_id: &str,
) -> Option<ExecutionResourceBinding> {
    let capacity = &settings.capacity;
    let (used_cpu, used_memory) = cpu_memory_usage(settings, active);
    if let Some(user) = &settings.user_environment {
        let own: Vec<_> = active.iter().copied().filter(|binding| binding.user_id == user_id).collect();
        let (own_cpu, own_memory) = cpu_memory_usage(settings, &own);
        if need.cpu_millis > user.cpu_millis.saturating_sub(own_cpu)
            || need.memory_bytes > user.memory_bytes.saturating_sub(own_memory)
        {
            return None;
        }
    }
    if active.len() >= capacity.max_processes as usize
        || need.cpu_millis > capacity.cpu_millis.saturating_sub(used_cpu)
        || need.memory_bytes > capacity.memory_bytes.saturating_sub(used_memory)
    {
        return None;
    }
    let mut devices = Vec::new();
    for gpu in &capacity.gpus {
        let allocations: Vec<_> = active
            .iter()
            .flat_map(|b| &b.gpus)
            .filter(|b| b.device_id == gpu.device_id)
            .collect();
        let used: u64 = allocations.iter().map(|b| b.memory_bytes).sum();
        if allocations.iter().any(|b| b.exclusive) {
            continue;
        }
        let amount = match need.gpu_memory_bytes {
            None if !allocations.is_empty() => continue,
            None => gpu.memory_bytes,
            Some(amount) => amount,
        };
        if amount <= gpu.memory_bytes.saturating_sub(used) {
            devices.push((
                gpu.memory_bytes - used - amount,
                ExecutionGpuAllocation {
                    device_id: gpu.device_id.clone(),
                    memory_bytes: amount,
                    exclusive: need.gpu_memory_bytes.is_none(),
                },
            ));
        }
    }
    // Best fit leaves larger cards available for later large-memory requests.
    devices.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.device_id.cmp(&b.1.device_id))
    });
    if devices.len() < need.gpu_count as usize {
        return None;
    }
    Some(ExecutionResourceBinding {
        pool_id: settings.pool_id.clone(),
        lease_id: String::new(),
        user_id: user_id.into(),
        cpu_millis: need.cpu_millis,
        memory_bytes: need.memory_bytes,
        gpus: devices
            .into_iter()
            .take(need.gpu_count as usize)
            .map(|(_, b)| b)
            .collect(),
        enforcement: if settings.user_environment.is_some() {
            "container_user_cgroup"
        } else {
            "reservations_only"
        }.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::{LocalGpuCapacity, LocalResourcePoolConfig, UserEnvironmentResources};
    use crate::BackendConfig;

    fn settings() -> Settings {
        LocalResourcePoolConfig {
            max_processes: 8,
            cpu_millis: Some(8000),
            memory_bytes: Some(32 * 1024 * 1024 * 1024),
            user_environment: Some(UserEnvironmentResources {
                cpu_millis: 4000,
                memory_bytes: 16 * 1024 * 1024 * 1024,
                container_slice_prefix: "research-users".into(),
            }),
            ..Default::default()
        }
        .resolve(None, true)
        .unwrap()
    }

    fn request(id: &str, user: &str, seq: i64) -> Record {
        Record {
            seq,
            id: id.into(),
            user_id: user.into(),
            directory: std::path::PathBuf::from(user).join(id),
            backend: BackendConfig::Container {
                network: None,
                backend_id: "container".into(),
                engine: "docker".into(),
                endpoint: "unix:///var/run/docker.sock".into(),
                image: "existing".into(),
                max_concurrent: 8,
            },
            need: Need {
                accounting_version: 1,
                cpu_millis: 4000,
                memory_bytes: 16 * 1024 * 1024 * 1024,
                gpu_count: 0,
                gpu_memory_bytes: None,
            },
            created_ms: seq,
            ready: true,
            allocation: None,
            uncertain: false,
        }
    }

    fn full_pool(settings: &Settings) -> Vec<Record> {
        let mut first = request("first-running", "first", 1);
        first.allocation = allocate(settings, &first.need, &[], &first.user_id);
        let mut second = request("second-running", "second", 2);
        second.allocation = allocate(
            settings,
            &second.need,
            &[first.allocation.as_ref().unwrap()],
            &second.user_id,
        );
        assert!(second.allocation.is_some());
        let mut shared = request("existing-user-work", "first", 4);
        shared.need.cpu_millis = 0;
        shared.need.memory_bytes = 0;
        vec![
            first,
            second,
            request("aged-new-user", "third", 3),
            shared,
        ]
    }

    #[test]
    fn aged_new_user_allows_shared_capacity_work_then_receives_released_capacity() {
        let mut settings = settings();
        let mut rows = full_pool(&settings);
        let now = settings.starvation_guard_ms as i64 + 10;
        let fairness = HashMap::new();
        assert_eq!(
            choose(&settings, &rows, &fairness, now).unwrap().0,
            "existing-user-work"
        );
        assert!(for_request(
            &settings,
            full_pool(&settings),
            HashMap::new(),
            now,
            "existing-user-work",
        )
        .is_some());

        rows[3].user_id = "fourth".into();
        assert_eq!(choose(&settings, &rows, &fairness, now).unwrap().0, "existing-user-work");
        rows[3].user_id = "first".into();
        if let BackendConfig::Container { max_concurrent, .. } = &mut rows[3].backend {
            *max_concurrent = 1;
        }
        assert!(choose(&settings, &rows, &fairness, now).is_none());
        if let BackendConfig::Container { max_concurrent, .. } = &mut rows[3].backend {
            *max_concurrent = 8;
        }
        settings.capacity.max_processes = 3;
        assert!(choose(&settings, &rows, &fairness, now).is_none());
        settings.capacity.max_processes = 8;
        rows.remove(1);
        assert_eq!(
            choose(&settings, &rows, &fairness, now).unwrap().0,
            "aged-new-user"
        );
    }

    #[test]
    fn shared_capacity_work_preserves_an_aged_heads_gpu_reservation() {
        let mut settings = settings();
        settings.capacity.gpus.push(LocalGpuCapacity {
            device_id: "GPU-one".into(),
            memory_bytes: 32 * 1024 * 1024 * 1024,
        });
        let mut rows = full_pool(&settings);
        rows[2].need.gpu_count = 1;
        rows[3].need.gpu_count = 1;
        let now = settings.starvation_guard_ms as i64 + 10;
        assert!(choose(&settings, &rows, &HashMap::new(), now).is_none());
        rows[3].need.gpu_count = 0;
        assert_eq!(
            choose(&settings, &rows, &HashMap::new(), now).unwrap().0,
            "existing-user-work"
        );
    }
}
