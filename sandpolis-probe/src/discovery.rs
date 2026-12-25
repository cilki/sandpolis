//! Device discovery on the networks of local stratum (LS) servers.
//!
//! Every server sweeps the network it is on (see [`crate::scan`]), but only the
//! global stratum (GS) server reads realm configs, which is where the scan
//! settings come from and where discovered devices are kept. Both halves of
//! that cross the strata as ordinary replicated data:
//!
//! - The GS writes each realm's settings to [`ScanSettingsData`]. It is
//!   estate-wide, so it reaches an LS down its standing subscription. An LS
//!   doesn't sweep anything until it has them.
//! - An LS writes what its latest sweep found to [`DiscoveryData`]. It is the
//!   LS's own data, so the GS already pulls it. The GS registers what it
//!   doesn't have yet, with the LS as the device's gateway.
//!
//! Neither side waits on the other: an LS keeps sweeping on the settings it has
//! while the GS is away, and the GS catches up once the link is back.
//!
//! [`DiscoveryData`] is also how the GS learns which LS goes by which address, so
//! an LS writes it even if it never sweeps. The devices themselves go to the LS
//! over the management stream (see [`crate::management`]).

use crate::ProbeType;
use crate::config::{DeviceConfig, ScanConfig};
use native_db::*;
use native_model::Model;
use sandpolis_macros::data;
use sandpolis_server::ServerUrl;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// A realm's scan settings, for the servers that can't read its config.
#[data]
#[derive(Default)]
pub struct ScanSettingsData {
    pub scan: ScanConfig,
}

inventory::submit! {
    sandpolis_instance::database::sync::SyncRegistration(
        |r| r.register::<ScanSettingsData>())
}

/// What one local stratum server's latest sweep found, if it has done any.
#[data(instance)]
pub struct DiscoveryData {
    /// Where the server is reached. Devices are kept in the realm config under
    /// this address, which is how they find their gateway again after the
    /// global stratum server restarts.
    pub server: ServerUrl,

    pub devices: Vec<DiscoveredDevice>,
}

inventory::submit! {
    sandpolis_instance::database::sync::SyncRegistration(
        |r| r.register_scoped::<DiscoveryData>(|d| d._instance_id))
}

/// A host that answered a sweep, and what it speaks.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub ip: IpAddr,
    pub protocols: Vec<ProbeType>,
}

impl DiscoveredDevice {
    /// The credential-less device to register for this host, reached by the
    /// server at `server`.
    pub fn to_config(&self, server: Option<ServerUrl>) -> DeviceConfig {
        let mut device = DeviceConfig {
            ip: self.ip,
            server,
            ..Default::default()
        };
        for protocol in &self.protocols {
            device.add_detected(*protocol);
        }
        device
    }
}

#[cfg(feature = "server")]
mod server {
    use super::*;
    use crate::scan::ScanService;
    use anyhow::Result;
    use sandpolis_instance::InstanceId;
    use sandpolis_instance::database::{RealmDatabase, Resident, ResidentVec};
    use sandpolis_instance::notification::{self, Notification};
    use sandpolis_instance::realm::RealmName;
    use sandpolis_instance::service::ServiceRunner;
    use std::collections::HashSet;
    use std::sync::Arc;
    use tokio::sync::Notify;
    use tracing::{debug, info, warn};

    /// Offer a realm's scan settings to its local stratum servers (global
    /// stratum only).
    pub fn publish_settings(realm: &RealmDatabase, scan: &ScanConfig) -> Result<()> {
        let settings: Resident<ScanSettingsData> =
            realm.resident_with((), || ScanSettingsData {
                scan: scan.clone(),
                ..Default::default()
            })?;
        settings.update(|settings| {
            settings.scan = scan.clone();
            Ok(())
        })
    }

    /// The scan settings a local stratum server received, or `None` until it
    /// has any. The newest row wins: a global stratum server that lost its
    /// database publishes a new one next to the replica of the old.
    fn received(settings: &ResidentVec<ScanSettingsData>) -> Option<ScanConfig> {
        settings
            .iter()
            .map(|row| row.read().clone())
            .max_by_key(|row| row._creation)
            .map(|row| row.scan)
    }

    /// A local stratum server's side of discovery.
    pub struct LocalDiscovery {
        realm: RealmDatabase,
        instance: InstanceId,
        server: ServerUrl,
        settings: ResidentVec<ScanSettingsData>,
    }

    impl LocalDiscovery {
        /// Discovery for the local stratum server `instance`, which is reached
        /// at `server`.
        pub fn new(realm: RealmDatabase, instance: InstanceId, server: ServerUrl) -> Result<Self> {
            Ok(Self {
                settings: realm.resident_vec(())?,
                realm,
                instance,
                server,
            })
        }

        /// The settings to sweep on, or `None` while the realm has scanning
        /// switched off or hasn't said.
        pub(crate) fn settings(&self) -> Option<ScanConfig> {
            received(&self.settings).filter(|scan| scan.enabled)
        }

        /// This server's report, saying where the server is reached now. Until
        /// the first sweep it lists no devices.
        pub(crate) fn announce(&self) -> Result<Resident<DiscoveryData>> {
            let reports: ResidentVec<DiscoveryData> = self.realm.resident_vec(())?;
            let existing = reports
                .iter()
                .find(|row| row.read()._instance_id == self.instance);

            let Some(report) = existing else {
                return reports.push(DiscoveryData {
                    server: self.server.clone(),
                    devices: Vec::new(),
                    _id: Default::default(),
                    _revision: Default::default(),
                    _creation: Default::default(),
                    _instance_id: self.instance,
                });
            };
            if report.read().server != self.server {
                report.update(|row| {
                    row.server = self.server.clone();
                    Ok(())
                })?;
            }
            Ok(report)
        }

        /// Replace what the last sweep found, returning how many of `devices`
        /// it hadn't.
        pub(crate) fn report(&self, devices: Vec<DiscoveredDevice>) -> Result<usize> {
            let report = self.announce()?;
            let known: HashSet<IpAddr> = report.read().devices.iter().map(|d| d.ip).collect();
            report.update(|row| {
                row.devices = devices.clone();
                Ok(())
            })?;
            Ok(devices.iter().filter(|d| !known.contains(&d.ip)).count())
        }

        /// Run the scanner on the settings the global stratum server sends,
        /// for as long as the server runs.
        ///
        /// The service only appears once the realm turns out to have scanning
        /// enabled. From then on it follows the settings, and a pass sweeps
        /// nothing while they have it switched off.
        pub async fn run(self) -> Result<()> {
            // The realm config may give this server devices whether or not it
            // ever sweeps.
            self.announce()?;

            let changed = Arc::new(Notify::new());
            {
                let changed = changed.clone();
                self.settings.listen(move |_| changed.notify_one());
            }

            while self.settings().is_none() {
                debug!("Not scanning for devices: the realm hasn't enabled it");
                changed.notified().await;
            }

            let mut runner = ServiceRunner::new(self.realm.clone(), self.instance);
            runner.register(ScanService::local(self));
            let key = runner.keys().remove(0);
            let services = runner.start()?;

            loop {
                changed.notified().await;
                // Fails when an operator disabled the service, which then reads
                // the settings when it is enabled again.
                if let Err(e) = services.run_now(&key) {
                    debug!(error = %e, "Not scanning on the changed settings");
                }
            }
        }
    }

    /// Register what the local stratum servers of `realm` discover, now and for
    /// as long as this server runs (global stratum only).
    ///
    /// The reports already in the database are handled before this returns, so
    /// devices loaded from the realm config have their gateways by the time
    /// anything can ask for them. `own` is every address this server goes by.
    pub fn adopt_discoveries(
        database: &RealmDatabase,
        realm: RealmName,
        own: Vec<ServerUrl>,
    ) -> Result<()> {
        let reports: ResidentVec<DiscoveryData> = database.resident_vec(())?;
        let changed = Arc::new(Notify::new());
        {
            let changed = changed.clone();
            reports.listen(move |_| changed.notify_one());
        }

        adopt(&reports, &realm, &own);
        tokio::spawn(async move {
            loop {
                changed.notified().await;
                adopt(&reports, &realm, &own);
            }
        });
        Ok(())
    }

    fn adopt(reports: &ResidentVec<DiscoveryData>, realm: &RealmName, own: &[ServerUrl]) {
        for (server, report) in current(
            reports.iter().map(|row| row.read().clone()).collect(),
            realm,
        ) {
            // The address is all the realm config records, so after a restart
            // these devices would pass for this server's own.
            if own.contains(&server) {
                warn!(
                    instance = %report._instance_id,
                    %server,
                    "Ignoring the devices a local stratum server discovered, because it \
                     goes by this server's address. Start it with a --server-name of its own"
                );
                continue;
            }

            crate::management::set_gateway(server.clone(), report._instance_id);
            let added = crate::management::add_discovered(
                report._instance_id,
                report
                    .devices
                    .iter()
                    .map(|device| device.to_config(Some(server.clone())))
                    .collect(),
            );
            if added > 0 {
                info!(%server, added, "Registered devices discovered by a local stratum server");
                notification::notify(
                    Notification::warn(
                        "Probe",
                        format!(
                            "Discovered {added} new device(s) on the network of {}",
                            server.host
                        ),
                    )
                    .body("Fill in credentials by editing the devices in the realm config")
                    .about(report._instance_id),
                );
            }
        }
    }

    /// The reports that count, with the address of the server behind each.
    ///
    /// One address is one server. When several reports carry the same one, the
    /// server was set up again with an empty data directory, which made it a new
    /// instance, so the newest is the one still being written.
    ///
    /// The realm is the one whose database the report came through, whatever
    /// the server says: it decides which realm config the devices end up in.
    pub(super) fn current(
        mut reports: Vec<DiscoveryData>,
        realm: &RealmName,
    ) -> Vec<(ServerUrl, DiscoveryData)> {
        reports.sort_by_key(|report| std::cmp::Reverse(report._creation));

        let mut out: Vec<(ServerUrl, DiscoveryData)> = Vec::new();
        for report in reports {
            let server = ServerUrl {
                realm: realm.clone(),
                ..report.server.clone()
            };
            if !out.iter().any(|(existing, _)| *existing == server) {
                out.push((server, report));
            }
        }
        out
    }
}

#[cfg(feature = "server")]
pub use server::{LocalDiscovery, adopt_discoveries, publish_settings};

#[cfg(all(test, feature = "server"))]
mod tests {
    use super::*;
    use anyhow::Result;
    use sandpolis_instance::database::sync::{SyncFilter, SyncRegistry};
    use sandpolis_instance::database::{
        DataCreation, DatabaseManager, RealmDatabase, ResidentVec, ScopeTable,
    };
    use sandpolis_instance::realm::RealmName;
    use sandpolis_instance::{InstanceId, InstanceType, test_db, test_scoped_db};
    use std::sync::Arc;

    fn url(host: &str) -> ServerUrl {
        format!("{host}:8768/default").parse().unwrap()
    }

    fn found(ip: &str, protocols: &[ProbeType]) -> DiscoveredDevice {
        DiscoveredDevice {
            ip: ip.parse().unwrap(),
            protocols: protocols.to_vec(),
        }
    }

    /// A local stratum server's realm database, which it may only write its own
    /// data in.
    fn local(instance: InstanceId) -> Result<RealmDatabase> {
        let table = Arc::new(ScopeTable::default());
        table.set_self(instance);
        let db: DatabaseManager = test_scoped_db!(table, ScanSettingsData, DiscoveryData);
        db.realm(RealmName::default())
    }

    fn global() -> Result<RealmDatabase> {
        let db: DatabaseManager = test_db!(ScanSettingsData, DiscoveryData);
        db.realm(RealmName::default())
    }

    fn replicate(from: &RealmDatabase, to: &RealmDatabase, filter: SyncFilter) -> Result<()> {
        let mut sync = SyncRegistry::new();
        sync.register::<ScanSettingsData>();
        sync.register_scoped::<DiscoveryData>(|d| d._instance_id);
        for record in sync.snapshot(from, &filter)? {
            sync.apply(to, &record)?;
        }
        Ok(())
    }

    /// The settings reach a local stratum server with the estate-wide data, and
    /// until they do it has nothing to sweep on: the defaults have scanning
    /// enabled, which may not be what the realm says.
    #[tokio::test]
    async fn a_local_server_sweeps_on_the_realms_settings() -> Result<()> {
        let instance = InstanceId::random(InstanceType::Server);
        let (gs, ls) = (global()?, local(instance)?);
        let settings = || -> Result<Option<ScanConfig>> {
            Ok(LocalDiscovery::new(ls.clone(), instance, url("ls"))?.settings())
        };
        assert_eq!(settings()?, None);

        let mut scan = ScanConfig {
            interval: 120,
            ..Default::default()
        };
        publish_settings(&gs, &scan)?;
        replicate(&gs, &ls, SyncFilter::global())?;
        assert_eq!(settings()?, Some(scan.clone()));

        // Publishing again, as every start does, changes the one row.
        scan.enabled = false;
        publish_settings(&gs, &scan)?;
        replicate(&gs, &ls, SyncFilter::global())?;
        assert_eq!(settings()?, None);
        Ok(())
    }

    /// Each sweep replaces the last one's report, in the server's own scope,
    /// which is what the global stratum server pulls.
    #[tokio::test]
    async fn a_sweep_replaces_the_last_ones_report() -> Result<()> {
        let instance = InstanceId::random(InstanceType::Server);
        let (gs, ls) = (global()?, local(instance)?);
        let discovery = LocalDiscovery::new(ls.clone(), instance, url("ls"))?;

        let ssh = found("10.0.0.5", &[ProbeType::Ssh]);
        let web = found("10.0.0.6", &[ProbeType::Http]);
        assert_eq!(discovery.report(vec![ssh.clone()])?, 1);
        assert_eq!(discovery.report(vec![ssh.clone(), web.clone()])?, 1);
        assert_eq!(discovery.report(vec![web.clone()])?, 0);

        replicate(&ls, &gs, SyncFilter::instance(instance))?;
        let reports: ResidentVec<DiscoveryData> = gs.resident_vec(())?;
        let reports: Vec<_> = reports.iter().map(|row| row.read().clone()).collect();
        let [report] = reports.as_slice() else {
            panic!("one server has one report: {reports:?}");
        };
        assert_eq!(report.devices, [web]);
        assert_eq!(report.server, url("ls"));
        Ok(())
    }

    /// A server that never sweeps still says where it is reached, and starting
    /// it under another address keeps what it found.
    #[tokio::test]
    async fn a_server_announces_its_address_without_sweeping() -> Result<()> {
        let instance = InstanceId::random(InstanceType::Server);
        let ls = local(instance)?;

        let discovery = LocalDiscovery::new(ls.clone(), instance, url("ls"))?;
        let report = discovery.announce()?.read().clone();
        assert_eq!((report.server, report.devices), (url("ls"), vec![]));

        let ssh = found("10.0.0.5", &[ProbeType::Ssh]);
        discovery.report(vec![ssh.clone()])?;
        let moved = LocalDiscovery::new(ls.clone(), instance, url("ls2"))?;
        let report = moved.announce()?.read().clone();
        assert_eq!((report.server, report.devices), (url("ls2"), vec![ssh]));

        let reports: ResidentVec<DiscoveryData> = ls.resident_vec(())?;
        assert_eq!(reports.len(), 1);
        Ok(())
    }

    /// A server set up again under the same address replaces its old self, and
    /// the realm is the one the report came through.
    #[test]
    fn the_newest_report_from_an_address_counts() {
        let report = |host: &str, created: i64| DiscoveryData {
            server: url(host),
            devices: Vec::new(),
            _id: Default::default(),
            _revision: Default::default(),
            _creation: DataCreation::at(
                chrono::DateTime::from_timestamp(created, 0).expect("valid"),
            ),
            _instance_id: InstanceId::random(InstanceType::Server),
        };
        let (old, new, other) = (report("ls1", 1), report("ls1", 3), report("ls2", 2));

        let realm: RealmName = "branch".parse().unwrap();
        let current = super::server::current(vec![old, new.clone(), other.clone()], &realm);
        let instances: Vec<_> = current.iter().map(|(_, r)| r._instance_id).collect();
        assert_eq!(instances, [new._instance_id, other._instance_id]);
        assert!(current.iter().all(|(server, _)| server.realm == realm));
    }
}
