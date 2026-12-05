//! One provider-wide journal; subscribers filter it without polling task files.
use super::wire::*;
use std::collections::{BTreeMap, VecDeque};

pub const HISTORY: usize = 4096;

#[derive(Clone)]
pub enum Change {
    Upsert { before: Option<Row>, row: Row },
    Remove(Row),
    Status(Status),
}

#[derive(Clone)]
pub struct Event {
    pub sequence: u64,
    pub change: Change,
}

pub struct State {
    pub epoch: String,
    pub sequence: u64,
    pub rows: BTreeMap<String, Row>,
    pub status: Status,
    pub events: VecDeque<Event>,
}

impl State {
    pub fn new(epoch: String) -> Self {
        Self {
            epoch,
            sequence: 0,
            rows: BTreeMap::new(),
            status: Status {
                aft: Aft {
                    version: env!("CARGO_PKG_VERSION").into(),
                    card: "building".into(),
                },
                roots: vec![],
            },
            events: VecDeque::new(),
        }
    }

    pub fn push(&mut self, change: Change) {
        self.sequence += 1;
        self.events.push_back(Event {
            sequence: self.sequence,
            change,
        });
        while self.events.len() > HISTORY {
            self.events.pop_front();
        }
    }

    pub fn replace(&mut self, rows: Vec<Row>, status: Status) {
        let mut incoming: BTreeMap<_, _> = rows
            .into_iter()
            .map(|row| (row.task_id.clone(), row))
            .collect();
        let old_ids: Vec<_> = self.rows.keys().cloned().collect();
        for id in old_ids {
            if !incoming.contains_key(&id) {
                let row = self.rows.remove(&id).unwrap();
                self.push(Change::Remove(row));
            }
        }
        for (id, row) in std::mem::take(&mut incoming) {
            if self.rows.get(&id) != Some(&row) {
                let before = self.rows.insert(id, row.clone());
                self.push(Change::Upsert { before, row });
            }
        }
        self.update_status(status);
    }

    pub(super) fn update_status(&mut self, status: Status) {
        if self.status != status {
            self.status = status.clone();
            self.push(Change::Status(status));
        }
    }

    pub fn expire(&mut self, now_ms: u64) {
        let expired: Vec<_> = self
            .rows
            .iter()
            .filter(|(_, row)| !retained(row, now_ms))
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            let row = self.rows.remove(&id).unwrap();
            self.push(Change::Remove(row));
        }
    }

    fn filter_key(filter: &Filter, status: bool) -> String {
        let mut filter = filter.clone();
        filter.cursor = None;
        blake3::hash(&serde_json::to_vec(&(filter, status)).unwrap()).to_hex()[..16].to_owned()
    }

    pub fn cursor(&self, filter: &Filter, status: bool, sequence: u64) -> String {
        format!(
            "{}:{}:{sequence}",
            self.epoch,
            Self::filter_key(filter, status)
        )
    }

    pub fn position(&self, filter: &Filter, status: bool, cursor: &str) -> Option<u64> {
        let prefix = format!("{}:{}:", self.epoch, Self::filter_key(filter, status));
        let position: u64 = cursor.strip_prefix(&prefix)?.parse().ok()?;
        if position > self.sequence
            || self
                .events
                .front()
                .is_some_and(|event| position + 1 < event.sequence)
        {
            return None;
        }
        Some(position)
    }

    pub fn resync(&self, filter: &Filter, status: bool, reason: &str) -> Vec<WatchFrame> {
        let rows = matching_rows(self.rows.values(), filter, None);
        let count = rows.len().div_ceil(PAGE_SIZE).max(1);
        (0..count)
            .map(|part| {
                let final_part = part + 1 == count;
                let start = part * PAGE_SIZE;
                let end = (start + PAGE_SIZE).min(rows.len());
                WatchFrame::Resync {
                    reason: reason.into(),
                    part: part as u64,
                    final_part,
                    rows: rows[start..end].to_vec(),
                    status: (status && final_part)
                        .then(|| filtered_status(&self.status, filter.agent_ids.as_deref())),
                    cursor: final_part.then(|| self.cursor(filter, status, self.sequence)),
                }
            })
            .collect()
    }

    pub fn replay(&self, filter: &Filter, status: bool, position: u64) -> Option<Vec<WatchFrame>> {
        if self
            .events
            .front()
            .is_some_and(|event| position + 1 < event.sequence)
        {
            return None;
        }
        Some(
            self.events
                .iter()
                .filter(|event| event.sequence > position)
                .filter_map(|event| {
                    let cursor = self.cursor(filter, status, event.sequence);
                    match &event.change {
                        Change::Upsert { row, .. } if matches(row, filter) => {
                            Some(WatchFrame::Upsert {
                                row: row.clone(),
                                cursor,
                            })
                        }
                        Change::Upsert {
                            before: Some(before),
                            row,
                        } if matches(before, filter) && !matches(row, filter) => {
                            Some(WatchFrame::Remove {
                                task_id: row.task_id.clone(),
                                cursor,
                            })
                        }
                        Change::Remove(row) if matches(row, filter) => Some(WatchFrame::Remove {
                            task_id: row.task_id.clone(),
                            cursor,
                        }),
                        Change::Status(snapshot) if status => Some(WatchFrame::Status {
                            status: filtered_status(snapshot, filter.agent_ids.as_deref()),
                            cursor,
                        }),
                        _ => None,
                    }
                })
                .collect(),
        )
    }
}

pub fn retained(row: &Row, now_ms: u64) -> bool {
    row.ended_at_ms
        .is_none_or(|ended| now_ms.saturating_sub(ended) < RETENTION_MS)
}

pub fn matches(row: &Row, filter: &Filter) -> bool {
    let Some(agents) = filter.agent_ids.as_ref() else {
        return true;
    };
    row.holder
        .agent_id
        .as_ref()
        .is_some_and(|id| agents.contains(id))
        && (row.holder.kind != "worker" || filter.include_workers.unwrap_or(false))
}

pub fn matching_rows<'a>(
    rows: impl Iterator<Item = &'a Row>,
    filter: &Filter,
    states: Option<&[String]>,
) -> Vec<Row> {
    let mut rows: Vec<_> = rows
        .filter(|row| {
            matches(row, filter) && states.is_none_or(|states| states.contains(&row.state))
        })
        .cloned()
        .collect();
    rows.sort_by(|a, b| {
        (b.state == "running")
            .cmp(&(a.state == "running"))
            .then(b.started_at_ms.cmp(&a.started_at_ms))
            .then(a.task_id.cmp(&b.task_id))
    });
    rows
}

pub fn filtered_status(status: &Status, agents: Option<&[String]>) -> Status {
    let mut status = status.clone();
    if let Some(agents) = agents {
        status.roots.retain(|root| {
            root.agent_ids_truncated == Some(true)
                || root.agent_ids.iter().any(|id| agents.contains(id))
        });
    }
    status
}
