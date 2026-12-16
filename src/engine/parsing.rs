//! Accumulate overlapping virtual views without exposing internal identities in projections.
use super::{DCond, Driver, Engine, ParseView, Pointer, TargetInfo, app_wait};
use crate::steps::{Action, Expect, Step};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

#[derive(Default)]
struct Batch {
    data: Value,
    seen: HashSet<(String, String)>,
}

impl Batch {
    fn append(&mut self, view: ParseView, query: &str) -> bool {
        let start = self.seen.len();
        match view.data {
            Value::Array(rows) => {
                if self.data.is_null() { self.data = Value::Array(Vec::new()); }
                let tables = query == "tables" || query.starts_with("tables:");
                let links = query == "links" || query.starts_with("links:");
                let group = if tables { "tables" } else if links { "links" } else { "records" };
                collect(&mut self.seen, &mut self.data, group, rows, &view.keys);
            }
            Value::Object(fields) => {
                if self.data.is_null() { self.data = Value::Object(Default::default()); }
                for (name, value) in fields {
                    if let Value::Array(rows) = value {
                        let keys = if name == "items" { view.keys.as_slice() } else { &[] };
                        collect(&mut self.seen, &mut self.data[&name], &name, rows, keys);
                    } else if self.data[&name].is_null() {
                        self.data[&name] = value;
                    }
                }
            }
            _ => {}
        }
        self.seen.len() != start
    }
}

fn collect(seen: &mut HashSet<(String, String)>, dest: &mut Value, group: &str, rows: Vec<Value>, keys: &[String]) {
    if dest.is_null() { *dest = Value::Array(Vec::new()); }
    let Some(out) = dest.as_array_mut() else { return };
    for (i, mut row) in rows.into_iter().enumerate() {
        if group == "tables" && row["rows"].is_array() {
            let values = row["rows"].take();
            if out.len() <= i { out.push(row); }
            if let Value::Array(values) = values {
                collect(seen, &mut out[i]["rows"], &format!("table{i}"), values, &[]);
            }
            continue;
        }
        let identity = keys.get(i).cloned().unwrap_or_else(|| {
            if group == "links" { return row["href"].to_string(); }
            if group == "records" {
                for name in ["data-mid", "data-id", "id"] {
                    if !row[name].is_null() && row[name] != "" { return row[name].to_string(); }
                }
                if let Some(text) = row["text"].as_str() {
                    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    return format!("{} {normalized}", row["href"]);
                }
            }
            row.to_string()
        });
        if seen.insert((group.to_owned(), identity)) { out.push(row); }
    }
}

enum Baseline {
    State,
    Dom(String),
    Pixels(Option<crate::vision::Region>, u64),
}

impl Engine {
    pub(super) fn parse_batch(&self, id: &str, info: &TargetInfo, d: &dyn Driver, step: &Step, at: Option<Pointer>) -> Result<Value, String> {
        let Action::Parse { query, up, .. } = &step.action else { unreachable!() };
        let query = query.trim();
        let h = &info.handle;
        let repeat = step.repeat.unwrap_or(1);
        let timeout = Duration::from_millis(step.timeout_ms.unwrap_or(350));
        let baseline = |cond: Option<&Expect>| -> Result<_, String> {
            Ok(match cond {
                Some(Expect::Changed) => Baseline::Dom(d.fingerprint(h)?),
                Some(Expect::PixelChanged(r)) => Baseline::Pixels(*r, d.region_hash(h, *r)?),
                _ => Baseline::State,
            })
        };
        let check = |cond: &Expect, before: Baseline, wait| {
            match before {
                Baseline::Dom(fp) => d.wait(h, &DCond::Changed(fp), Duration::from_millis(wait)),
                Baseline::Pixels(r, hash) => Self::wait_pixel_changed(d, h, r, hash, Duration::from_millis(wait)),
                Baseline::State => self.check_until(id, info, d, cond, wait),
            }
        };
        let expected = baseline(step.expect.as_ref())?;
        let mut batch = Batch::default();
        let mut view = d.parse(h, query)?;
        let mut auto = view.scroller.take().map(Pointer::Key);
        if repeat == 1 {
            batch.data = view.data;
        } else {
            batch.append(view, query);
            for _ in 1..repeat {
                if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
                let before = baseline(step.until.as_ref())?;
                if let Some(cond) = &step.until && matches!(before, Baseline::State) && check(cond, Baseline::State, 0)? { break; }
                let moved = d.parse_scroll(h, at.as_ref().or(auto.as_ref()), *up)?;
                if !timeout.is_zero() { app_wait(|| d.settle(h, timeout)); }
                if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
                let mut next = d.parse(h, query)?;
                auto = next.scroller.take().map(Pointer::Key);
                let added = batch.append(next, query);
                if !moved && !added { break; }
                if let Some(cond) = &step.until && !matches!(before, Baseline::State) && check(cond, before, 0)? { break; }
            }
        }
        if let Some(cond) = &step.expect && !check(cond, expected, step.timeout_ms.unwrap_or(super::DEFAULT_EXPECT_MS))? {
            return Err("parse expect not met".into());
        }
        Ok(batch.data)
    }
}
