use super::{
    handlers::select_zone,
    types::{Changes, Endpoint},
};
use crate::{
    config::{valid_dns_name, Config},
    dns::{canonical_target, managed, record_key, relative_name, stored_name, RecordKey},
    error::{Error, Result},
    njalla::{AddRecordRequest, Client, RemoveRecordRequest},
};
use std::collections::{BTreeMap, BTreeSet};

const MAX_BATCH_TARGETS: usize = 10_000;

struct Entry {
    key: RecordKey,
    ttl: Option<u32>,
}

fn entries(endpoint: Endpoint, write: bool) -> Result<Vec<Entry>> {
    let invalid = || Error::InvalidRequest;
    let name = Config::normalize_domain(&endpoint.dns_name);
    let kind = endpoint.record_type.to_ascii_uppercase();
    if !valid_dns_name(&name, true)
        || !managed(&kind)
        || endpoint.targets.is_empty()
        || endpoint.set_identifier.is_some_and(|id| !id.is_empty())
    {
        return Err(invalid());
    }
    let ttl = endpoint
        .record_ttl
        .filter(|ttl| *ttl != 0)
        .map(|ttl| {
            u32::try_from(ttl)
                .ok()
                .filter(|ttl| *ttl <= i32::MAX as u32)
                .ok_or_else(invalid)
        })
        .transpose()?;
    let mut priority = None;
    let mut weight = None;
    let mut port = None;
    for property in endpoint.provider_specific {
        let field = match property.name.as_str() {
            "priority" if matches!(kind.as_str(), "MX" | "SRV") => &mut priority,
            "weight" if kind == "SRV" => &mut weight,
            "port" if kind == "SRV" => &mut port,
            _ => return Err(invalid()),
        };
        if field.is_some() {
            return Err(invalid());
        }
        *field = Some(property.value.parse::<u16>().map_err(|_| invalid())?);
    }
    endpoint
        .targets
        .into_iter()
        .map(|value| {
            let mut priority = priority;
            let mut weight = weight;
            let mut port = port;
            let mut target = value.as_str();
            if (kind == "MX" || kind == "SRV")
                && priority.is_none()
                && weight.is_none()
                && port.is_none()
            {
                let mut fields = value.split_ascii_whitespace();
                let mut number = || fields.next().and_then(|field| field.parse::<u16>().ok());
                priority = number();
                if kind == "SRV" {
                    weight = number();
                    port = number();
                }
                target = fields.next().ok_or_else(invalid)?;
                if fields.next().is_some() {
                    return Err(invalid());
                }
            }
            if kind == "MX" && (priority.is_none() || write && priority == Some(0))
                || kind == "SRV" && (priority.is_none() || weight.is_none() || port.is_none())
            {
                return Err(invalid());
            }
            let content = canonical_target(&kind, target).ok_or_else(invalid)?;
            if write
                && kind == "TXT"
                && (content.is_empty()
                    || content.contains('"')
                    || content.chars().any(char::is_control))
            {
                return Err(invalid());
            }
            Ok(Entry {
                ttl,
                key: RecordKey {
                    name: name.clone(),
                    kind: kind.clone(),
                    content,
                    priority,
                    weight,
                    port,
                },
            })
        })
        .collect()
}

pub(super) struct Batch {
    desired: Vec<Entry>,
    obsolete: Vec<Entry>,
}

impl Batch {
    pub(super) fn new(changes: Changes) -> Result<Self> {
        let target_count: usize = changes
            .create
            .iter()
            .chain(&changes.update_old)
            .chain(&changes.update_new)
            .chain(&changes.delete)
            .map(|endpoint| endpoint.targets.len())
            .sum();
        if target_count > MAX_BATCH_TARGETS {
            return Err(Error::InvalidRequest);
        }
        fn sets(endpoints: &[Endpoint]) -> BTreeSet<(String, String)> {
            endpoints
                .iter()
                .map(|endpoint| {
                    (
                        Config::normalize_domain(&endpoint.dns_name),
                        endpoint.record_type.to_ascii_uppercase(),
                    )
                })
                .collect()
        }
        // External-dns identifies updates by name and type. The two arrays
        // can contain multiple priorities for one set and need no positional pairing.
        if sets(&changes.update_old) != sets(&changes.update_new) {
            return Err(Error::InvalidRequest);
        }
        fn flatten(endpoints: impl Iterator<Item = Endpoint>, write: bool) -> Result<Vec<Entry>> {
            let mut all = Vec::new();
            for endpoint in endpoints {
                all.extend(entries(endpoint, write)?);
            }
            Ok(all)
        }
        Ok(Self {
            desired: flatten(changes.create.into_iter().chain(changes.update_new), true)?,
            obsolete: flatten(changes.delete.into_iter().chain(changes.update_old), false)?,
        })
    }

    pub(super) fn resolve(self, zones: &[String]) -> Result<ResolvedBatch> {
        let mut batch = ResolvedBatch::default();
        for mut entry in self.obsolete {
            let zone = resolve(&mut entry.key, zones)?;
            batch.0.entry(zone).or_default().obsolete.insert(entry.key);
        }
        for mut entry in self.desired {
            let zone = resolve(&mut entry.key, zones)?;
            let changes = batch.0.entry(zone).or_default();
            if let Some(previous) = changes.desired.insert(entry.key, entry.ttl) {
                if previous != entry.ttl {
                    return Err(Error::InvalidRequest);
                }
            }
        }
        Ok(batch)
    }
}

fn resolve(key: &mut RecordKey, zones: &[String]) -> Result<String> {
    let zone = select_zone(&key.name, &key.kind, zones).ok_or(Error::DomainNotAllowed)?;
    if let Some(relative) = relative_name(&key.name, zone) {
        key.name = relative.to_owned();
    }
    Ok(zone.to_owned())
}

#[derive(Default)]
pub(super) struct ResolvedBatch(BTreeMap<String, ZoneChanges>);

#[derive(Default)]
struct ZoneChanges {
    desired: BTreeMap<RecordKey, Option<u32>>,
    obsolete: BTreeSet<RecordKey>,
}

#[derive(Default)]
struct Operations {
    writes: Vec<(AddRecordRequest, Option<String>)>,
    deletes: Vec<RemoveRecordRequest>,
}

impl ResolvedBatch {
    pub(super) async fn apply(self, client: &Client) -> Result<()> {
        let mut ops = Operations::default();
        // Plan every affected zone before sending any mutation.
        for (zone, changes) in self.0 {
            changes.plan(&zone, client, &mut ops).await?;
            if ops.writes.len() + ops.deletes.len() > MAX_BATCH_TARGETS {
                return Err(Error::ServiceUnavailable);
            }
        }
        for (request, edit_id) in ops.writes {
            if let Some(id) = edit_id {
                client.edit_record(request, &id).await?;
            } else {
                client.add_record(request).await?;
            }
        }
        for request in ops.deletes {
            client.remove_record(request).await?;
        }
        Ok(())
    }
}

impl ZoneChanges {
    async fn plan(self, zone: &str, client: &Client, ops: &mut Operations) -> Result<()> {
        let mut current = BTreeMap::<RecordKey, Vec<_>>::new();
        let mut kinds_by_name = BTreeMap::<_, BTreeSet<_>>::new();
        let mut cnames = BTreeMap::<_, Vec<_>>::new();
        for record in client.list_records(zone).await? {
            let kind = record.record_type.to_ascii_uppercase();
            let name = stored_name(&record.name, zone, &kind).ok_or(Error::UpstreamResponse)?;
            kinds_by_name.entry(name).or_default().insert(kind.clone());
            if managed(&kind) {
                let key = record_key(&record, zone).ok_or(Error::UpstreamResponse)?;
                if kind == "CNAME" {
                    cnames
                        .entry(key.name.clone())
                        .or_default()
                        .push((key.clone(), record.id.clone()));
                }
                current
                    .entry(key)
                    .or_default()
                    .push((record.id, record.ttl));
            }
        }

        let mut consumed = BTreeSet::new();
        let mut desired_kinds = BTreeMap::<_, BTreeSet<_>>::new();
        let mut desired_cnames = BTreeSet::new();
        for key in self.desired.keys() {
            desired_kinds
                .entry(&key.name)
                .or_default()
                .insert(key.kind.as_str());
            if key.kind == "CNAME" && !desired_cnames.insert(&key.name) {
                return Err(Error::InvalidRequest);
            }
        }

        for (key, ttl) in &self.desired {
            if key.kind == "CNAME"
                && (desired_kinds
                    .get(&key.name)
                    .is_some_and(|kinds| kinds.len() > 1)
                    || kinds_by_name
                        .get(&key.name)
                        .is_some_and(|kinds| kinds.iter().any(|kind| kind != "CNAME")))
                || key.kind != "CNAME" && cnames.contains_key(&key.name)
            {
                return Err(Error::InvalidRequest);
            }

            let request = |ttl| AddRecordRequest {
                domain: zone.to_owned(),
                name: if key.name.is_empty() {
                    "@".to_owned()
                } else {
                    key.name.clone()
                },
                record_type: key.kind.clone(),
                content: key.content.clone(),
                ttl,
                priority: key.priority,
                weight: key.weight,
                port: key.port,
            };
            if let Some(existing) = current.get(key) {
                for (id, old_ttl) in existing {
                    if let Some(ttl) = ttl.filter(|ttl| Some(*ttl) != *old_ttl) {
                        ops.writes.push((request(ttl), Some(id.clone())));
                    }
                }
            } else if key.kind == "CNAME" && cnames.contains_key(&key.name) {
                let Some([(previous, id)]) = cnames.get(&key.name).map(Vec::as_slice) else {
                    return Err(Error::InvalidRequest);
                };
                if !self.obsolete.contains(previous) {
                    return Err(Error::InvalidRequest);
                }
                consumed.insert(id.clone());
                let old_ttl = current
                    .get(previous)
                    .and_then(|records| records.first())
                    .and_then(|(_, ttl)| *ttl);
                ops.writes
                    .push((request(ttl.or(old_ttl).unwrap_or(3600)), Some(id.clone())));
            } else {
                ops.writes.push((request(ttl.unwrap_or(3600)), None));
            }
        }

        for key in self.obsolete {
            if self.desired.contains_key(&key) {
                continue;
            }
            if let Some(records) = current.remove(&key) {
                for (id, _) in records {
                    if !consumed.contains(&id) {
                        ops.deletes.push(RemoveRecordRequest {
                            domain: zone.to_owned(),
                            id,
                        });
                    }
                }
            }
        }
        Ok(())
    }
}
