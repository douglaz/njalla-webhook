use super::{changes, types::*};
use crate::{
    config::Config,
    dns::{
        affixed_apex, managed, quote_txt, record_key, relative_name, stored_name, valid_hostname,
    },
    error::{Error, Result},
    njalla::Client,
};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};
use tokio::sync::{oneshot, Mutex};

const MAX_RECORDS_BYTES: usize = 8 * 1024 * 1024;

pub struct WebhookHandler {
    pub(super) client: Client,
    pub(super) config: Config,
    // A reader must not observe a half-applied batch. Mutations hold this lock
    // across snapshot, planning, and application within this process.
    reconciliation: Arc<Mutex<()>>,
}

impl WebhookHandler {
    pub fn new(client: Client, config: Config) -> Self {
        Self {
            client,
            config,
            reconciliation: Arc::new(Mutex::new(())),
        }
    }

    pub async fn get_records(&self, query: GetRecordsQuery) -> Result<Vec<Endpoint>> {
        let fetch = self.fetch_records(query.zone_name);
        match self.config.get_records_timeout {
            Some(deadline) => tokio::time::timeout(deadline, fetch)
                .await
                .map_err(|_| Error::GatewayTimeout)?,
            None => fetch.await,
        }
    }

    async fn fetch_records(&self, zone: Option<String>) -> Result<Vec<Endpoint>> {
        let _guard = self.reconciliation.lock().await;
        let zone = zone
            .map(|zone| {
                let zone = Config::normalize_domain(&zone);
                valid_hostname(&zone)
                    .then_some(zone)
                    .ok_or(Error::InvalidRequest)
            })
            .transpose()?;
        let managed_zones = self.zones().await?;
        let single_zone = zone.is_some();
        let zones = match &zone {
            Some(zone) if managed_zones.contains(zone) => std::slice::from_ref(zone),
            Some(_) => return Err(Error::DomainNotAllowed),
            None => &managed_zones,
        };

        let mut bytes = 0;
        let mut endpoints = Vec::new();
        for zone in zones {
            let records = self.client.list_records(zone).await.map_err(|error| {
                if single_zone {
                    error
                } else {
                    tracing::warn!(%error, "Could not complete record inventory");
                    Error::ServiceUnavailable
                }
            })?;
            let mut sets = BTreeMap::<_, Endpoint>::new();
            for record in records {
                let kind = record.record_type.to_ascii_uppercase();
                if !managed(&kind) {
                    continue;
                }
                let relative =
                    stored_name(&record.name, zone, &kind).ok_or(Error::UpstreamResponse)?;
                let name = if relative.is_empty() {
                    zone.clone()
                } else if kind == "TXT" && affixed_apex(&relative, zone) {
                    relative
                } else {
                    format!("{relative}.{zone}")
                };
                if select_zone(&name, &kind, &managed_zones) != Some(zone) {
                    continue;
                }
                let key = record_key(&record, zone).ok_or(Error::UpstreamResponse)?;
                let target = match (key.priority, key.weight, key.port) {
                    (Some(priority), Some(weight), Some(port)) => {
                        format!("{priority} {weight} {port} {}", key.content)
                    }
                    (Some(priority), None, None) => format!("{priority} {}", key.content),
                    _ if kind == "TXT" => quote_txt(&key.content),
                    _ => key.content,
                };
                // The TXT registry inspects only the first target of each endpoint.
                let track_txt = (kind == "TXT").then(|| target.clone());
                let endpoint = sets
                    .entry((name.clone(), kind.clone(), track_txt))
                    .or_insert_with(|| Endpoint::new(name, kind, Vec::new()));
                let ttl = record.ttl.map(i64::from);
                endpoint.record_ttl = match (endpoint.record_ttl, ttl) {
                    (Some(left), Some(right)) => Some(left.min(right)),
                    (left, right) => left.or(right),
                };
                // Count string storage and per-record serialization overhead before accumulating zones.
                bytes += endpoint.dns_name.len() + target.len() + 256;
                if bytes > MAX_RECORDS_BYTES {
                    return Err(Error::UpstreamTooLarge);
                }
                endpoint.targets.push(target);
            }
            endpoints.extend(sets.into_values().map(|mut endpoint| {
                endpoint.targets.sort_unstable();
                endpoint.targets.dedup();
                endpoint
            }));
        }
        Ok(endpoints)
    }

    pub async fn apply_changes(&self, changes: Changes) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }

        // Validate shape and endpoints before contacting the upstream.
        let batch = changes::Batch::new(changes)?;
        let guard = Arc::clone(&self.reconciliation).lock_owned().await;
        let zones = self.zones().await?;
        let plan = batch.resolve(&zones)?.plan(&self.client).await?;
        if self.config.dry_run {
            tracing::info!("Validated DNS change batch in dry-run mode");
            return Ok(());
        }
        let client = self.client.clone();
        let (reply, result) = oneshot::channel();
        tokio::spawn(async move {
            let _guard = guard;
            let outcome = plan.execute(&client, || reply.is_closed()).await;
            if let Err(Err(error)) = reply.send(outcome) {
                tracing::warn!(%error, "Write failed after the webhook request ended");
            }
        });
        result.await.map_err(|_| Error::ServiceUnavailable)?
    }

    /// Wait for an in-flight reconciliation after the HTTP listeners have drained.
    pub async fn wait_for_reconciliation(&self) {
        let _guard = self.reconciliation.lock().await;
    }

    async fn zones(&self) -> Result<Vec<String>> {
        if let Some(filter) = &self.config.domain_filter {
            return Ok(filter.clone());
        }
        let mut seen = HashSet::new();
        Ok(self
            .client
            .list_domains()
            .await?
            .into_iter()
            .map(|domain| domain.name)
            .filter(|name| seen.insert(name.clone()))
            .collect())
    }
}

pub(super) fn select_zone<'a>(name: &str, kind: &str, zones: &'a [String]) -> Option<&'a str> {
    zones
        .iter()
        .map(String::as_str)
        .filter(|zone| {
            relative_name(name, zone).is_some() || kind == "TXT" && affixed_apex(name, zone)
        })
        .max_by_key(|zone| (name == *zone, zone.len()))
}
