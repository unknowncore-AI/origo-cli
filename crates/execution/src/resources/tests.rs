use super::*;
use crate::LocalExecutor;
use aros_protocol::{ExecutionLimits, ExecutionStatus};

const GIB: u64 = 1024 * 1024 * 1024;

fn config() -> LocalResourcePoolConfig {
    LocalResourcePoolConfig {
        max_processes: 8,
        cpu_millis: Some(8000),
        memory_bytes: Some(32 * GIB),
        default_cpu_millis: 4000,
        default_memory_bytes: 16 * GIB,
        user_environment: Some(UserEnvironmentResources {
            cpu_millis: 4000,
            memory_bytes: 16 * GIB,
            container_slice_prefix: "research-users".into(),
        }),
        ..Default::default()
    }
}

fn backend() -> BackendConfig {
    BackendConfig::Container {
        network: None,
        backend_id: "research".into(),
        engine: "docker".into(),
        endpoint: "unix:///var/run/docker.sock".into(),
        image: "research".into(),
        max_concurrent: 8,
    }
}

#[test]
fn explicit_resources_keep_their_reservation_under_larger_policy_limits() {
    let temp = tempfile::tempdir().unwrap();
    let pool = Arc::new(LocalResourcePool::open(temp.path().join("pool"), config()).unwrap());
    let executor = LocalExecutor::open(temp.path().join("workspace"), temp.path().join("state")).unwrap();
    executor.bind_local_resources(pool.clone(), "user").unwrap();
    let policy = crate::ExecutionPolicy {
        limits: ExecutionLimits { cpu_cores: Some(4.0), memory_bytes: Some(16 * GIB), ..Default::default() },
        ..Default::default()
    };
    let original = ExecutionRequest {
        resources: Some(ExecutionResources { cpu_millis: Some(250), memory_bytes: Some(300_000_000), ..Default::default() }),
        ..Default::default()
    };
    let mut request = policy.apply(&original, &backend());
    let need = pool.normalize(&request).unwrap();
    let mut receipt = crate::process::new_receipt(&request);
    receipt.resources = scheduler::allocate(&pool.settings, &need, &[], "user");
    let binding = receipt.resources.as_ref().unwrap();
    assert_eq!((binding.cpu_millis, binding.memory_bytes), (250, 300_000_000));
    executor.apply_resource_environment(&backend(), &mut request, &receipt);
    assert_eq!(request.limits.cpu_cores, Some(0.25));
    assert_eq!(request.limits.memory_bytes, Some(300_000_000));
    assert_eq!(request.env["AROS_RESOURCE_CPU_MILLIS"], "250");
    assert_eq!(request.env["AROS_RESOURCE_MEMORY_BYTES"], "300000000");
    assert!(original.limits.cpu_cores.is_none());
    assert!(original.limits.memory_bytes.is_none());

    let mut smaller_limit = policy.apply(&original, &backend());
    smaller_limit.limits.cpu_cores = Some(0.0005);
    smaller_limit.limits.memory_bytes = Some(100_000_000);
    executor.apply_resource_environment(&backend(), &mut smaller_limit, &receipt);
    assert_eq!(smaller_limit.limits.cpu_cores, Some(0.0005));
    assert_eq!(smaller_limit.limits.memory_bytes, Some(100_000_000));

    let mut local = original.clone();
    executor.apply_resource_environment(&BackendConfig::Local { max_concurrent: 1 }, &mut local, &receipt);
    assert!(local.limits.cpu_cores.is_none());
    assert!(local.limits.memory_bytes.is_none());
}

#[test]
fn retained_user_allocations_share_the_native_ceiling_without_rewriting_jobs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("pool");
    let pool = Arc::new(LocalResourcePool::open(&root, config()).unwrap());
    let mut leases = Vec::new();
    let mut owners = Vec::new();
    let mut receipts = Vec::new();
    for index in 0..5 {
        let directory = temp.path().join(format!("running-{index}"));
        fs::create_dir(&directory).unwrap();
        let owner = open_lock(&directory.join("owner.lock")).unwrap();
        owner.lock_exclusive().unwrap();
        owners.push(owner);
        let request = ExecutionRequest {
            execution_id: format!("original-{index}"),
            resources: Some(ExecutionResources { cpu_millis: Some(4000), ..Default::default() }),
            ..Default::default()
        };
        storage::write_json(&directory.join("request.json"), &request).unwrap();
        let lease = pool.enqueue("original-user", &request, &directory, &backend()).unwrap();
        let need = pool.normalize(&request).unwrap();
        let mut allocation = scheduler::allocate(&pool.settings, &need, &[], "original-user").unwrap();
        allocation.lease_id = lease.id.clone();
        pool.db.lock().unwrap().execute("UPDATE leases SET allocation=?2,ready=1 WHERE id=?1",
            params![lease.id, serde_json::to_string(&allocation).unwrap()]).unwrap();
        let mut receipt = crate::process::new_receipt(&request);
        receipt.status = ExecutionStatus::Running;
        receipt.backend_execution_id = Some(format!("native-{index}"));
        receipt.resources = Some(allocation);
        storage::write_json(&directory.join("receipt.json"), &receipt).unwrap();
        receipts.push(fs::read(directory.join("receipt.json")).unwrap());
        leases.push(lease);
    }
    let before = rows(&pool.db.lock().unwrap()).unwrap();
    let reopened = LocalResourcePool::reopen(&root).unwrap();
    let usage = reopened.snapshot().unwrap().used;
    assert_eq!((usage.processes, usage.cpu_millis, usage.memory_bytes), (5, 4000, 16 * GIB));
    let after = rows(&reopened.db.lock().unwrap()).unwrap();
    for (index, (old, new)) in before.iter().zip(&after).enumerate() {
        assert_eq!((&old.id, old.seq, old.created_ms, old.ready), (&new.id, new.seq, new.created_ms, new.ready));
        assert_eq!(serde_json::to_value(&old.allocation).unwrap(), serde_json::to_value(&new.allocation).unwrap());
        assert_eq!(serde_json::to_value(&old.need).unwrap(), serde_json::to_value(&new.need).unwrap());
        assert_eq!(fs::read(new.directory.join("receipt.json")).unwrap(), receipts[index]);
    }
    let active: Vec<_> = after.iter().filter_map(|record| record.allocation.as_ref()).collect();
    let small = reopened.normalize(&ExecutionRequest {
        resources: Some(ExecutionResources { cpu_millis: Some(250), memory_bytes: Some(300_000_000), ..Default::default() }),
        ..Default::default()
    }).unwrap();
    assert!(scheduler::allocate(&reopened.settings, &small, &active, "other-user").is_some());
    assert!(scheduler::allocate(&reopened.settings, &small, &active, "original-user").is_none());
    let mut ungrouped = active[0].clone();
    ungrouped.enforcement = "reservations_only".into();
    let mut mixed = active.clone();
    mixed.push(&ungrouped);
    assert_eq!(scheduler::cpu_memory_usage(&reopened.settings, &mixed), (8000, 32 * GIB));
    let mut personal = reopened.settings.clone();
    personal.user_environment = None;
    assert_eq!(scheduler::cpu_memory_usage(&personal, &active), (20000, 80 * GIB));
}

#[test]
fn unrequested_services_leave_shared_capacity_for_other_accounts_and_explicit_work() {
    let temp = tempfile::tempdir().unwrap();
    let pool = LocalResourcePool::open(temp.path(), config()).unwrap();
    let shared = pool.normalize(&ExecutionRequest::default()).unwrap();
    let explicit = pool.normalize(&ExecutionRequest {
        resources: Some(ExecutionResources::default()),
        ..Default::default()
    }).unwrap();
    let mut active = Vec::new();
    for user in ["first", "second", "third", "fourth", "fifth"] {
        let refs: Vec<_> = active.iter().collect();
        active.push(scheduler::allocate(&pool.settings, &shared, &refs, user).unwrap());
    }
    assert_eq!(scheduler::cpu_memory_usage(&pool.settings, &active.iter().collect::<Vec<_>>()), (0, 0));
    for user in ["first", "second"] {
        let refs: Vec<_> = active.iter().collect();
        active.push(scheduler::allocate(&pool.settings, &explicit, &refs, user).unwrap());
    }
    let refs: Vec<_> = active.iter().collect();
    assert_eq!(scheduler::cpu_memory_usage(&pool.settings, &refs), (8000, 32 * GIB));
    assert!(scheduler::allocate(&pool.settings, &explicit, &refs, "third").is_none());
    assert!(scheduler::allocate(&pool.settings, &explicit, &refs, "first").is_none());
    active.push(scheduler::allocate(&pool.settings, &shared, &refs, "sixth").unwrap());
    assert!(scheduler::allocate(&pool.settings, &shared, &active.iter().collect::<Vec<_>>(), "seventh").is_none());
    let smaller = pool.normalize(&ExecutionRequest {
        resources: Some(ExecutionResources { cpu_millis: Some(1000), memory_bytes: Some(GIB), ..Default::default() }),
        ..Default::default()
    }).unwrap();
    assert!(scheduler::allocate(&pool.settings, &smaller, &[&active[5]], "first").is_none());
    assert!(scheduler::allocate(&pool.settings, &smaller, &[&active[5]], "another").is_some());
}

#[test]
fn legacy_accounting_keeps_queue_identity_order_pause_and_native_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let pool_root = temp.path().join("pool");
    let pool = Arc::new(LocalResourcePool::open(&pool_root, config()).unwrap());
    let mut leases = Vec::new();
    let mut owners = Vec::new();
    let mut receipts = Vec::new();
    for (index, explicit) in [false, true, false].into_iter().enumerate() {
        let directory = temp.path().join(format!("execution-{index}"));
        fs::create_dir(&directory).unwrap();
        let owner = open_lock(&directory.join("owner.lock")).unwrap();
        owner.lock_exclusive().unwrap();
        owners.push(owner);
        let request = ExecutionRequest {
            execution_id: format!("original-{index}"),
            resources: explicit.then(ExecutionResources::default),
            ..Default::default()
        };
        storage::write_json(&directory.join("request.json"), &request).unwrap();
        let mut receipt = crate::process::new_receipt(&request);
        if index == 2 {
            receipt.status = ExecutionStatus::Paused;
            storage::write_json(&directory.join("job-control.json"), &serde_json::json!({"sequence":19,"action":"pause"})).unwrap();
        }
        storage::write_json(&directory.join("receipt.json"), &receipt).unwrap();
        receipts.push(fs::read(directory.join("receipt.json")).unwrap());
        let lease = pool.enqueue(&format!("user-{index}"), &request, &directory, &backend()).unwrap();
        let old_need = serde_json::json!({"cpu_millis":4000,"memory_bytes":16*GIB,"gpu_count":0,"gpu_memory_bytes":null});
        let allocation = if index < 2 {
            let mut binding = scheduler::allocate(&pool.settings, &Need::for_request(&pool.settings, &ExecutionRequest {
                resources: Some(ExecutionResources::default()), ..Default::default()
            }).unwrap(), &[], &format!("user-{index}")).unwrap();
            binding.lease_id = lease.id.clone();
            Some(serde_json::to_string(&binding).unwrap())
        } else { None };
        pool.db.lock().unwrap().execute("UPDATE leases SET need=?2,allocation=?3,ready=?4 WHERE id=?1", params![lease.id, old_need.to_string(), allocation, index != 2]).unwrap();
        leases.push(lease);
    }
    let before = rows(&pool.db.lock().unwrap()).unwrap();
    let reopened = LocalResourcePool::reopen(&pool_root).unwrap();
    let after = rows(&reopened.db.lock().unwrap()).unwrap();
    for (old, new) in before.iter().zip(&after) {
        assert_eq!((&old.id, old.seq, old.created_ms, old.ready, &old.user_id, &old.directory),
            (&new.id, new.seq, new.created_ms, new.ready, &new.user_id, &new.directory));
        assert_eq!(new.need.accounting_version, 1);
    }
    assert_eq!(after[0].allocation.as_ref().unwrap().memory_bytes, 0);
    assert_eq!(after[1].allocation.as_ref().unwrap().memory_bytes, 16 * GIB);
    assert_eq!(after[2].need.memory_bytes, 0);
    assert!(after[2].allocation.is_none() && !after[2].ready);
    let usage = reopened.snapshot().unwrap();
    assert_eq!((usage.used.processes, usage.used.cpu_millis, usage.used.memory_bytes, usage.queued), (2, 4000, 16 * GIB, 1));
    for (index, record) in after.iter().enumerate() {
        assert_eq!(fs::read(record.directory.join("receipt.json")).unwrap(), receipts[index]);
    }
    assert!(crate::job_control::pause_requested(&after[2].directory).unwrap());
    let again = LocalResourcePool::reopen(&pool_root).unwrap();
    assert_eq!(again.snapshot().unwrap().used.memory_bytes, 16 * GIB);
}

#[test]
fn unreserved_work_keeps_effective_native_limits_and_user_thread_settings() {
    let temp = tempfile::tempdir().unwrap();
    let pool = Arc::new(LocalResourcePool::open(temp.path().join("pool"), config()).unwrap());
    let executor = LocalExecutor::open(temp.path().join("workspace"), temp.path().join("state")).unwrap();
    executor.bind_local_resources(pool.clone(), "user").unwrap();
    let mut request = ExecutionRequest {
        limits: ExecutionLimits { cpu_cores: Some(1.0), memory_bytes: Some(2 * GIB), ..Default::default() },
        ..Default::default()
    };
    request.env.insert("MKL_NUM_THREADS".into(), "2".into());
    let mut receipt = crate::process::new_receipt(&request);
    receipt.resources = scheduler::allocate(&pool.settings, &pool.normalize(&request).unwrap(), &[], "user");
    executor.apply_resource_environment(&backend(), &mut request, &receipt);
    assert_eq!(receipt.resources.as_ref().unwrap().cpu_millis, 0);
    assert_eq!(request.env["AROS_RESOURCE_CPU_MILLIS"], "1000");
    assert_eq!(request.env["AROS_RESOURCE_MEMORY_BYTES"], (2 * GIB).to_string());
    assert_eq!(request.env["OPENBLAS_NUM_THREADS"], "1");
    assert_eq!(request.env["MKL_NUM_THREADS"], "2");
    assert_eq!(request.limits.cpu_cores, Some(1.0));
    assert_eq!(request.limits.memory_bytes, Some(2 * GIB));
}

#[test]
fn only_idle_automatic_reservations_follow_the_host() {
    let config = LocalResourcePoolConfig::default();
    let current = config.resolve(None, true).unwrap();
    let mut earlier = current.clone();
    earlier.capacity.cpu_millis += config.default_cpu_millis;
    earlier.capacity.max_processes += 1;
    earlier.capacity.memory_bytes += GIB;

    assert_eq!(config.resolve(Some(&earlier), false).unwrap(), earlier);
    assert_eq!(config.resolve(Some(&earlier), true).unwrap(), current);

    let pinned = LocalResourcePoolConfig {
        cpu_millis: Some(earlier.capacity.cpu_millis),
        ..Default::default()
    }.resolve(Some(&earlier), true).unwrap();
    assert_eq!(pinned.capacity.memory_bytes, current.capacity.memory_bytes);
    assert_eq!(config.resolve(Some(&pinned), true).unwrap(), pinned);

    let mut legacy = serde_json::to_value(&earlier).unwrap();
    for field in ["automatic_cpu", "automatic_memory"] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    let legacy: Settings = serde_json::from_value(legacy).unwrap();
    assert_eq!(config.resolve(Some(&legacy), true).unwrap(), legacy);
}
