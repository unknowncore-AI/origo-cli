//! Operator-published software. A catalog entry describes an existing command;
//! it does not register a runner or replace an environment or backend.
use crate::{backends::invalid, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::Path,
};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Catalog {
    pub entries: Vec<Entry>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) description: String,
    domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) components: Option<Vec<String>>,
    pub(super) commands: BTreeMap<String, Vec<String>>,
}

fn file_component(value: &str) -> bool {
    value.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && value.bytes().all(|c| c.is_ascii_alphanumeric() || b"_.-+".contains(&c))
}

impl Entry {
    pub(super) fn category(&self) -> &str {
        self.domains.first().filter(|domain| file_component(domain))
            .map_or("general", String::as_str)
    }
}

impl Catalog {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let catalog: Self = serde_json::from_reader(File::open(path)?)?;
        let mut ids = BTreeSet::new();
        for entry in &catalog.entries {
            if !file_component(&entry.id) || !ids.insert(entry.id.to_lowercase()) {
                return Err(invalid("Published software IDs must be unique file names"));
            }
            if entry.commands.is_empty()
                || entry.commands.iter().any(|(name, argv)| {
                    !file_component(name)
                        || argv.first().is_none_or(|program| !Path::new(program).is_absolute())
                })
            {
                return Err(invalid(format!(
                    "Published software {} needs command file names and absolute argv",
                    entry.id
                )));
            }
        }
        Ok(catalog)
    }

    pub fn domains(&self) -> BTreeSet<&str> {
        self.entries
            .iter()
            .flat_map(|entry| entry.domains.iter().map(String::as_str))
            .collect()
    }

    pub fn lookup(&self, query: &str, limit: usize, local: bool) -> (Vec<Value>, usize) {
        let mut matched = self
            .entries
            .iter()
            .filter_map(|entry| {
                let exact_id = entry.id.eq_ignore_ascii_case(query);
                let exact_program = entry
                    .commands
                    .keys()
                    .any(|name| name.eq_ignore_ascii_case(query));
                let text = format!(
                    "{} {} {} {} {}",
                    entry.id,
                    entry.label,
                    entry.description,
                    entry.domains.join(" "),
                    entry.commands.keys().cloned().collect::<Vec<_>>().join(" ")
                );
                let text = text.to_lowercase();
                let rank = if exact_id {
                    0
                } else if exact_program {
                    1
                } else if entry.domains.iter().any(|domain| domain.eq_ignore_ascii_case(query)) {
                    2
                } else if query.split_whitespace().all(|word| text.contains(word)) {
                    3
                } else {
                    return None;
                };
                Some((rank, entry))
            })
            .collect::<Vec<_>>();
        matched.sort_by(|(a, first), (b, second)| a.cmp(b).then_with(|| first.id.cmp(&second.id)));
        if let Some(rank @ (0 | 1 | 2)) = matched.first().map(|(rank, _)| *rank) {
            matched.retain(|(candidate, _)| *candidate == rank);
        }
        let total = matched.len();
        let view = matched.into_iter().take(limit).map(|(rank, entry)| {
            let mut item = json!({"id":entry.id,"label":entry.label,"description":entry.description,
                "domains":entry.domains});
            if rank < 2 {
                let mut commands = BTreeMap::new();
                let mut missing = Vec::new();
                for (name, argv) in &entry.commands {
                    if rank == 1 && !name.eq_ignore_ascii_case(query) { continue; }
                    if !local || super::discovery::executable(Path::new(&argv[0]), cfg!(windows)) {
                        commands.insert(name, argv);
                    } else {
                        missing.push(name);
                    }
                }
                item["commands"] = json!(commands);
                if !local { item["availability"] = json!("not_probed"); }
                if !missing.is_empty() { item["missing_programs"] = json!(missing); }
            } else {
                item["programs"] = json!(entry.commands.keys().collect::<Vec<_>>());
            }
            item
        }).collect();
        (view, total)
    }
}
