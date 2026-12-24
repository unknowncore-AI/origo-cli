//! Product-owned detached execution supervisor. No shell, IPC domain state,
//! credential output, or implicit replay is introduced here.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some(std::ffi::OsStr::new("--filesystem-access-probe")) {
        aros_execution::run_filesystem_access_probe(&args.collect::<Vec<_>>())?;
        return Ok(());
    }
    #[cfg(windows)]
    if first.as_deref() == Some(std::ffi::OsStr::new("--psec-write-scope")) {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Policy {
            read_roots: Vec<std::path::PathBuf>,
            write_roots: Vec<std::path::PathBuf>,
            #[serde(default)]
            denied_roots: Vec<std::path::PathBuf>,
            #[serde(default)]
            terminal: bool,
        }
        let policy = args.next().ok_or("missing PSEC policy")?.into_string().map_err(|_| "PSEC policy must be UTF-8 JSON")?;
        let policy: Policy = serde_json::from_str(&policy)?;
        if args.next().as_deref() != Some(std::ffi::OsStr::new("--")) { return Err("expected -- before PSEC scoped command".into()); }
        std::process::exit(aros_execution::run_psec_write_scope_launcher(&policy.read_roots, &policy.write_roots, &policy.denied_roots, &args.collect::<Vec<_>>(), policy.terminal)?);
    }
    #[cfg(windows)]
    if first.as_deref() == Some(std::ffi::OsStr::new("--write-scope")) {
        let roots = args.next().ok_or("missing write scope")?.into_string().map_err(|_| "write scope must be UTF-8 JSON")?;
        let roots: Vec<std::path::PathBuf> = serde_json::from_str(&roots)?;
        if args.next().as_deref() != Some(std::ffi::OsStr::new("--")) { return Err("expected -- before scoped command".into()); }
        let command: Vec<_> = args.collect();
        std::process::exit(aros_execution::run_write_scope_launcher(&roots, &command)?);
    }
    #[cfg(windows)]
    if first.as_deref() == Some(std::ffi::OsStr::new("--terminal-child")) {
        let event = args.next().ok_or("missing terminal launch event")?;
        if args.next().as_deref() != Some(std::ffi::OsStr::new("--")) {
            return Err("expected -- before terminal command".into());
        }
        std::process::exit(aros_execution::run_terminal_child(
            &event,
            &args.collect::<Vec<_>>(),
        )?);
    }
    if matches!(
        first.as_ref().and_then(|arg| arg.to_str()),
        Some("--help" | "-h")
    ) {
        println!("aros-execution-supervisor {}\n\nOwn one previously reserved background execution or container terminal until its durable receipt is complete.\n\nUsage: aros-execution-supervisor --state-root PATH --execution-id ID\n\nOptions:\n  --state-root PATH  Private execution state directory\n  --execution-id ID  Existing immutable execution identity\n  -h, --help         Show help\n  --version          Show version\n\nNormally launched by Host; it never registers or replays an unknown execution.",env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if first.as_deref() == Some(std::ffi::OsStr::new("--version")) {
        println!("aros-execution-supervisor {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let stdio = first.as_deref() == Some(std::ffi::OsStr::new("--stdio"));
    let take_over = first.as_deref() == Some(std::ffi::OsStr::new("--take-over-queued"));
    let state_flag = if stdio || take_over { args.next() } else { first };
    if state_flag.as_deref() != Some(std::ffi::OsStr::new("--state-root")) {
        return Err("expected --state-root PATH --execution-id ID".into());
    }
    let state = std::path::PathBuf::from(args.next().ok_or("missing state root")?);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--execution-id")) {
        return Err("expected --execution-id ID".into());
    }
    let id = args
        .next()
        .ok_or("missing execution id")?
        .into_string()
        .map_err(|_| "execution id must be UTF-8")?;
    if args.next().is_some() {
        return Err("unexpected argument".into());
    }
    aros_execution::protect_control_process()?;
    #[cfg(target_os = "linux")]
    if let Some(reaper) = aros_execution::LocalExecutionReaper::prepare(&state, &id)? {
        match unsafe { libc::fork() } {
            -1 => return Err(std::io::Error::last_os_error().into()),
            0 => (),
            owner => {
                if stdio {
                    unsafe {
                        libc::close(libc::STDIN_FILENO);
                        libc::close(libc::STDOUT_FILENO);
                    }
                }
                std::process::exit(reaper.wait(owner)?);
            }
        }
    }
    if stdio {
        std::process::exit(aros_execution::run_stdio_supervisor(&state, &id)?);
    }
    if take_over {
        aros_execution::take_over_queued_execution(&state, &id)?;
    } else {
        aros_execution::run_background_supervisor(&state, &id)?;
    }
    Ok(())
}
