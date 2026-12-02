#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 5 || args[1] != "--internal-cgroup-fd" || args[3] != "--internal-ipc-fd" {
        eprintln!("sovereign-runtime-agent is a broker-managed process; direct invocation is unsupported");
        std::process::exit(2);
    }
    let cgroup_fd = match args[2].parse::<i32>() {
        Ok(fd) if fd == sovereign_runtime_agent::AGENT_CGROUP_FD => fd,
        _ => { eprintln!("invalid inherited cgroup descriptor"); std::process::exit(2); }
    };
    let ipc_fd = match args[4].parse::<i32>() {
        Ok(fd) if fd == sovereign_runtime_agent::AGENT_IPC_FD => fd,
        _ => { eprintln!("invalid inherited IPC descriptor"); std::process::exit(2); }
    };
    if let Err(error) = sovereign_runtime_agent::run_from_fds(ipc_fd, cgroup_fd) {
        eprintln!("sovereign-runtime-agent: {error}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("sovereign-runtime-agent currently requires Linux");
    std::process::exit(2);
}
