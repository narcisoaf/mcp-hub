//! The activity record's format, as the other programs that read and write it have it.
//!
//! `tests/fixtures/activity-examples.json` is a copy of ARC's shared examples
//! (`internal/activity/testdata/examples.json` in the ARC repository, which its Go package and
//! HUD's zod schema both parse). The types below follow ARC's Go types field for field; every
//! file the hub writes must parse into them and have exactly the fields the examples have.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    pub done: i64,
    pub total: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub started: Option<String>,
    pub progress: Option<Progress>,
    pub by: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Next {
    pub title: String,
    pub at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Queue {
    pub count: i64,
    pub next: Vec<Next>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Last {
    pub id: String,
    pub ended: Option<String>,
    pub outcome: String,
    pub summary: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Problem {
    pub key: String,
    pub since: Option<String>,
    pub text: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Now {
    pub v: i64,
    pub writer: String,
    pub updated: Option<String>,
    pub state: String,
    pub since: Option<String>,
    pub detail: String,
    pub current: Vec<Item>,
    pub queue: Queue,
    pub last: Option<Last>,
    pub problems: Vec<Problem>,
    pub controls: Vec<String>,
    pub extra: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    pub v: i64,
    pub t: Option<String>,
    pub kind: String,
    pub id: String,
    pub started: Option<String>,
    pub ended: Option<String>,
    pub outcome: String,
    pub by: String,
    pub counts: BTreeMap<String, i64>,
    pub error: Option<String>,
    pub parent: Option<String>,
    pub extra: Option<serde_json::Map<String, Value>>,
}

pub fn examples() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/activity-examples.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

/// The keys every one of `examples` has, and those any of them has.
fn key_sets<'a>(examples: impl Iterator<Item = &'a Value>) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut all, mut any): (Option<BTreeSet<String>>, BTreeSet<String>) = (None, BTreeSet::new());
    for e in examples {
        let k = keys(e);
        any.extend(k.iter().cloned());
        all = Some(match all {
            Some(all) => all.intersection(&k).cloned().collect(),
            None => k,
        });
    }
    (all.unwrap_or_default(), any)
}

/// `v` has the keys every example has, and none that no example has.
fn fits<'a>(what: &str, v: &Value, examples: impl Iterator<Item = &'a Value>) {
    let (required, allowed) = key_sets(examples);
    let k = keys(v);
    assert!(
        required.is_subset(&k),
        "{what}: missing {:?} in {v}",
        required.difference(&k)
    );
    assert!(
        k.is_subset(&allowed),
        "{what}: unknown {:?} in {v}",
        k.difference(&allowed)
    );
}

/// "2026-12-11T14:02:07Z": UTC, RFC 3339, to the second.
pub fn is_time(v: &Value) -> bool {
    let Some(s) = v.as_str() else { return false };
    let b = s.as_bytes();
    b.len() == 20
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            19 => *c == b'Z',
            _ => c.is_ascii_digit(),
        })
}

fn time_or_null(what: &str, v: &Value) {
    assert!(v.is_null() || is_time(v), "{what}: not a time: {v}");
}

/// `now` is a `now.json` as the format has it: parses, the examples' fields, times as times.
pub fn check_now(now: &Value) -> Now {
    let ex = examples();
    let ex = ex["now"].as_array().unwrap();
    fits("now", now, ex.iter());
    fits("queue", &now["queue"], ex.iter().map(|e| &e["queue"]));
    let items: Vec<_> = ex
        .iter()
        .flat_map(|e| e["current"].as_array().unwrap())
        .collect();
    let (_, allowed) = key_sets(items.iter().copied());
    for item in now["current"].as_array().unwrap() {
        // `progress` and `by` may be left out (Go's omitempty).
        let k = keys(item);
        assert!(
            k.is_subset(&allowed),
            "current: unknown {:?}",
            k.difference(&allowed)
        );
        for key in ["id", "kind", "title", "started"] {
            assert!(k.contains(key), "current: no {key} in {item}");
        }
        time_or_null("current.started", &item["started"]);
    }
    let problems: Vec<_> = ex
        .iter()
        .flat_map(|e| e["problems"].as_array().unwrap())
        .collect();
    for p in now["problems"].as_array().unwrap() {
        fits("problem", p, problems.iter().copied());
        time_or_null("problem.since", &p["since"]);
    }
    if !now["last"].is_null() {
        let lasts = ex.iter().map(|e| &e["last"]).filter(|l| !l.is_null());
        fits("last", &now["last"], lasts);
        time_or_null("last.ended", &now["last"]["ended"]);
    }
    assert!(is_time(&now["updated"]) && is_time(&now["since"]), "{now}");
    assert_eq!(now["v"], 1);
    assert!(now["extra"].is_object());
    serde_json::from_value(now.clone()).unwrap()
}

/// `line` is a line of `history.jsonl` as the format has it.
pub fn check_history(line: &Value) -> History {
    let ex = examples();
    fits("history", line, ex["history"].as_array().unwrap().iter());
    assert!(is_time(&line["t"]), "{line}");
    time_or_null("started", &line["started"]);
    time_or_null("ended", &line["ended"]);
    assert_eq!(line["v"], 1);
    serde_json::from_value(line.clone()).unwrap()
}

/// Every line of `history.jsonl` in `dir`, checked.
pub fn history(dir: &std::path::Path) -> Vec<Value> {
    let text = std::fs::read_to_string(dir.join("history.jsonl")).unwrap_or_default();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    for line in &lines {
        check_history(line);
    }
    lines
}
