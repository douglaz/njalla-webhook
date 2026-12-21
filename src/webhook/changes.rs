use super::{
    handlers::select_zone,
    types::{Changes, Endpoint},
};
use crate::{
    config::Config,
    dns::{
        canonical_target, managed, record_key, relative_name, stored_name, valid_owner, RecordKey,
    },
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
    if !valid_owner(&name)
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
            if kind == "MX" && (priority.is_none() || write && target == "." && priority != Some(0))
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

struct Write {
    request: AddRecordRequest,
    edit_id: Option<String>,
    expected_ttl: Option<u32>,
}

impl Write {
    async fn execute(self, client: &Client) -> Result<()> {
        if let Some(id) = self.edit_id {
            client
                .edit_record(self.request, &id, self.expected_ttl)
                .await
        } else {
            client
                .add_record_with_ttl(self.request, self.expected_ttl)
                .await?;
            Ok(())
        }
    }
}

#[derive(Default)]
struct Transition {
    deletes: Vec<RemoveRecordRequest>,
    writes: Vec<Write>,
}

#[derive(Default)]
pub(super) struct Operations {
    writes: Vec<Write>,
    transitions: Vec<Transition>,
    deletes: Vec<RemoveRecordRequest>,
}

impl Operations {
    fn len(&self) -> usize {
        self.writes.len()
            + self.deletes.len()
            + self
                .transitions
                .iter()
                .map(|step| step.deletes.len() + step.writes.len())
                .sum::<usize>()
    }

    pub(super) async fn execute(self, client: &Client, cancelled: impl Fn() -> bool) -> Result<()> {
        // An operation already in flight must finish, including its upstream
        // retries and verification. Leave remaining work for reconciliation.
        for write in self.writes {
            if cancelled() {
                return Ok(());
            }
            write.execute(client).await?;
        }
        for transition in self.transitions {
            for request in transition.deletes {
                if cancelled() {
                    return Ok(());
                }
                client.remove_record(request).await?;
            }
            for write in transition.writes {
                if cancelled() {
                    return Ok(());
                }
                write.execute(client).await?;
            }
        }
        for request in self.deletes {
            if cancelled() {
                return Ok(());
            }
            client.remove_record(request).await?;
        }
        Ok(())
    }
}

impl ResolvedBatch {
    pub(super) async fn plan(self, client: &Client) -> Result<Operations> {
        let mut ops = Operations::default();
        let mut count = 0;
        for (zone, changes) in self.0 {
            let planned = changes.plan(&zone, client).await?;
            count += planned.len();
            if count > MAX_BATCH_TARGETS {
                return Err(Error::ServiceUnavailable);
            }
            ops.writes.extend(planned.writes);
            ops.transitions.extend(planned.transitions);
            ops.deletes.extend(planned.deletes);
        }
        Ok(ops)
    }
}

impl ZoneChanges {
    async fn plan(self, zone: &str, client: &Client) -> Result<Operations> {
        let mut desired_kinds = BTreeMap::<_, BTreeSet<_>>::new();
        let mut desired_cnames = BTreeSet::new();
        for key in self.desired.keys() {
            desired_kinds
                .entry(&key.name)
                .or_default()
                .insert(key.kind.as_str());
            if key.kind == "CNAME" && (key.name.is_empty() || !desired_cnames.insert(&key.name)) {
                return Err(Error::InvalidRequest);
            }
        }
        if desired_cnames
            .iter()
            .any(|name| desired_kinds[*name].len() > 1)
        {
            return Err(Error::InvalidRequest);
        }

        let mut current = BTreeMap::<RecordKey, Vec<_>>::new();
        let mut cnames = BTreeMap::<_, Vec<_>>::new();
        let mut transitions = BTreeMap::<_, Transition>::new();
        let mut consumed = BTreeSet::new();
        for record in client.list_records(zone).await? {
            let kind = record.record_type.to_ascii_uppercase();
            let key = if managed(&kind) {
                Some(record_key(&record, zone).ok_or(Error::UpstreamResponse)?)
            } else {
                None
            };
            let name = match &key {
                Some(key) => key.name.clone(),
                None => stored_name(&record.name, zone, &kind).ok_or(Error::UpstreamResponse)?,
            };
            if let Some(kinds) = desired_kinds.get(&name) {
                let has_cname = kinds.contains("CNAME");
                if has_cname != (kind == "CNAME") {
                    // Only an explicit CNAME/address replacement can remove blockers first.
                    let address_transition = if has_cname {
                        matches!(kind.as_str(), "A" | "AAAA")
                    } else {
                        kinds.iter().all(|kind| matches!(*kind, "A" | "AAAA"))
                    };
                    if !address_transition
                        || !key.as_ref().is_some_and(|key| self.obsolete.contains(key))
                    {
                        return Err(Error::InvalidRequest);
                    }
                    transitions
                        .entry(name)
                        .or_default()
                        .deletes
                        .push(RemoveRecordRequest {
                            domain: zone.to_owned(),
                            id: record.id,
                        });
                    continue;
                }
            }
            if let Some(key) = key {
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

        let mut ops = Operations::default();
        for (key, ttl) in &self.desired {
            let writes = match transitions.get_mut(&key.name) {
                Some(transition) => &mut transition.writes,
                None => &mut ops.writes,
            };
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
                        writes.push(Write {
                            request: request(ttl),
                            edit_id: Some(id.clone()),
                            expected_ttl: Some(ttl),
                        });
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
                writes.push(Write {
                    request: request(ttl.or(old_ttl).unwrap_or(3600)),
                    edit_id: Some(id.clone()),
                    expected_ttl: *ttl,
                });
            } else {
                writes.push(Write {
                    request: request(ttl.unwrap_or(3600)),
                    edit_id: None,
                    expected_ttl: *ttl,
                });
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
        ops.transitions.extend(transitions.into_values());
        Ok(ops)
    }
}
