//! Arzeno: an autonomous coding agent that reads, edits, runs and verifies your code.
//! Port of the TypeScript Arzeno server to Rust.

mod agent;
mod config;
mod controller;
mod identity;
mod provider;
mod secrets;
mod server;
mod settings;
mod storage;

use anyhow::Result;
use config::read_server_config;

fn main() -> Result<()> {
    tracing_subscriber::fmt().with_target(false).init();
    let config = read_server_config();
    // As root in a container, what the agent starts runs as PUID:PGID and cannot read the server's own data.
    if let Some((uid, gid)) = identity::init(config.agent_uid, config.agent_gid) {
        tracing::info!("the agent's processes run as {uid}:{gid}");
    }
    // Ensure data dir exists.
    std::fs::create_dir_all(&config.data_dir)?;
    std::fs::create_dir_all(config.data_dir.join("logs"))?;
    // Start the server.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(server::start(config))?;
    Ok(())
}