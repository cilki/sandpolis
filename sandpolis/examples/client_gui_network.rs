/// Network example demonstrating:
/// - Network topology edges between nodes
/// - Edge labels showing latency and throughput
/// - Network activity lines showing traffic flow
/// - Server/agent icon differentiation in node panels
use anyhow::Result;
use sandpolis::{InstanceState, MODELS, RuntimeOptions};
use sandpolis_instance::database::{DatabaseManager, WriteAuthority, config::DatabaseConfig};
use sandpolis_instance::realm::RealmManager;
use sandpolis_server::ServerStratum;

#[tokio::main]
async fn main() -> Result<()> {
    // Create minimal configuration for testing
    let options = RuntimeOptions::embedded();

    // Create in-memory database for testing
    let db_config = DatabaseConfig {
        storage: None,
        key: Default::default(),
    };
    let database = DatabaseManager::new(db_config, &*MODELS, WriteAuthority::Full)?;

    // Create instance state
    let realms = RealmManager::for_endpoint(Vec::new(), database.clone())?;
    let state = InstanceState::new(&options, database, realms, ServerStratum::Global).await?;

    // TODO: Populate test data with:
    // - Network topology (server connected to multiple agents)
    // - Latency and throughput stats for each connection

    // Run the GUI (expand a node's panel and pick the Network tab)
    sandpolis::client::gui::main(options, state).await
}
