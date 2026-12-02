#[cfg(target_os = "linux")]
# [tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    sovereign_runtime_broker::server::run_from_args().await
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("sovereign-runtime-broker currently requires Linux");
    std::process::exit(2);
}
