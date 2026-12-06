//! Level B of `vision`: the ONNX detector, which Windows runs in a helper process. With your model
//! (<data dir>\models\ui-detector.onnx) it measures the detector on a drawn window; without one it
//! runs the stand-in model of the unit tests: the helper, the GPU and the unload after idle are
//! real then, the speed is not a UI detector's.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cua_mcp::client::Elicit;
use cua_mcp::vision::detect::{Device, device_now, model_path};
use serde_json::json;

use super::{Report, TestInstance, first_token, gpumem, kill_pid, stats, status};

/// The stand-in's settings: plain 0..1 input, a find only on a red picture.
const STAND_IN_SPEC: &str = r#"{"mean": [0, 0, 0], "std": [1, 1, 1], "threshold": 0.5}"#;
const IDLE_SECS: u64 = 10;

fn stand_in() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("tiny-detr.onnx")
}

/// The master's detector helpers: cua-mcp.exe processes it started.
fn helpers_of(master: u32) -> Vec<u32> {
    cua_mcp::win::processes_with_parents()
        .into_iter()
        .filter(|(_, parent)| *parent == master)
        .map(|(p, _)| p)
        .filter(|p| cua_mcp::win::exe_name(&cua_mcp::win::process_path(*p)).eq_ignore_ascii_case("cua-mcp.exe"))
        .collect()
}

fn place_model(dir: &std::path::Path, yours: Option<&std::path::Path>) -> std::io::Result<()> {
    let models = dir.join("models");
    std::fs::create_dir_all(&models)?;
    match yours {
        Some(m) => {
            std::fs::copy(m, models.join("ui-detector.onnx"))?;
            if m.with_extension("json").exists() {
                std::fs::copy(m.with_extension("json"), models.join("ui-detector.json"))?;
            }
        }
        None => {
            std::fs::copy(stand_in(), models.join("ui-detector.onnx"))?;
            std::fs::write(models.join("ui-detector.json"), STAND_IN_SPEC)?;
        }
    }
    Ok(())
}

pub fn detect() -> i32 {
    let mut r = Report::new();
    let mut ti = TestInstance::new("det");
    ti.envs.push(("CUA_DETECT_IDLE", IDLE_SECS.to_string()));
    let yours = model_path();
    let real = yours.exists();
    if let Err(e) = place_model(&ti.dir, real.then_some(yours.as_path())) {
        r.check("the model is in place", false, e.to_string());
        return r.finish();
    }
    println!("--- model: {}", if real { yours.display().to_string() } else { "the stand-in (tests/fixtures/tiny-detr.onnx): no UI detector is installed".into() });
    let c = ti.client(Elicit::Accept).expect("client");
    let (e, t) = c.call("target", json!({"action": "launch", "app": "fx-canvas", "isolate": "none"})).unwrap_or_else(|e| (true, e));
    let id = first_token(&t);
    r.check("fx-canvas launched", !e, t.lines().next().unwrap_or(""));

    let t0 = Instant::now();
    let (e, t) = c.call("vision", json!({"target_id": id, "mode": "detect"})).unwrap_or_else(|e| (true, e));
    let first = t0.elapsed();
    println!("--- first detect ({} ms) ->\n{}", first.as_millis(), t.lines().take(8).collect::<Vec<_>>().join("\n"));
    r.check("detect: the model loads and answers", !e && t.contains(" detect in "), t.lines().next().unwrap_or(""));
    let gpu = cua_mcp::win::on_desktop("Default", || device_now(&cua_mcp::config::Config::default().games))
        .unwrap_or_else(|_| device_now(&cua_mcp::config::Config::default().games))
        == Device::Gpu;
    let want = if gpu { "on the GPU" } else { "on the CPU" };
    r.check(&format!("detect runs {want} (the GPU unless a game or a full-screen app is in front)"), t.contains(want), t.lines().next().unwrap_or(""));
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    let helpers = helpers_of(master);
    if gpu {
        let vram = helpers.first().and_then(|p| gpumem::usage(*p, "Dedicated Usage"));
        r.check(
            "the helper holds the model in VRAM, the master holds none",
            vram.is_some_and(|v| v > 0) && gpumem::usage(master, "Dedicated Usage") == Some(0),
            format!("helpers {helpers:?}, helper VRAM {vram:?} B, master VRAM {:?} B", gpumem::usage(master, "Dedicated Usage")),
        );
    }
    println!("    device: {}", device_of(helpers.first().copied(), &t));
    println!("    first call (helper start, model load, first inference): {} ms, model {:?} ms", first.as_millis(), model_ms(&t));

    let cached = series(&c, &id, master, 30, false);
    let fresh = series(&c, &id, master, 30, true);
    r.check(
        &format!("detect p95 measured uncached, {want} ({})", if real { "your model" } else { "the stand-in model" }),
        fresh.p95 < 5_000.0 && fresh.cached == 0 && fresh.model.len() == 30,
        format!("{}; cached: {}", fresh.line(), cached.line()),
    );
    r.check("detect: at most 2 working threads in each cua-mcp process", fresh.busy.over == 0, format!("{:?}", fresh.busy));

    // Idle: the helper leaves and takes its VRAM along.
    let deadline = Instant::now() + Duration::from_secs(IDLE_SECS + 15);
    while !helpers_of(master).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
    }
    let left = helpers_of(master);
    r.check(&format!("idle: the detector helper exits {IDLE_SECS} s after the last request"), left.is_empty(), format!("left {left:?}"));
    let idle = gpumem::usage(master, "Dedicated Usage");
    r.check("idle: 0 dedicated VRAM in the master", idle == Some(0), format!("{idle:?} B"));
    let t0 = Instant::now();
    let (e, t) = c.call("vision", json!({"target_id": id, "mode": "detect", "region": "40,0,9999,9999"})).unwrap_or_else(|e| (true, e));
    r.check(
        "after the unload a request loads the model again",
        !e && t.contains(" detect in ") && model_ms(&t).is_some(),
        format!("{} ms; {}", t0.elapsed().as_millis(), t.lines().next().unwrap_or("")),
    );

    let _ = c.call("target", json!({"action": "close", "target_id": id}));
    c.close();
    kill_pid(master);

    // While a game runs the model stays on the CPU, on two threads: a master that takes
    // explorer.exe for a game shows it.
    let mut tg = TestInstance::new("detcpu");
    tg.envs.push(("CUA_GAMES", "explorer.exe".into()));
    tg.envs.push(("CUA_DETECT_IDLE", IDLE_SECS.to_string()));
    if let Err(e) = place_model(&tg.dir, real.then_some(yours.as_path())) {
        r.check("the model is in place for the CPU run", false, e.to_string());
        return r.finish();
    }
    let c = tg.client(Elicit::Accept).expect("client");
    let (_, t) = c.call("target", json!({"action": "launch", "app": "fx-canvas", "isolate": "none"})).unwrap_or_else(|e| (true, e));
    let id = first_token(&t);
    let t0 = Instant::now();
    let (e, t) = c.call("vision", json!({"target_id": id, "mode": "detect"})).unwrap_or_else(|e| (true, e));
    r.check("with a game running, detect runs on the CPU", !e && t.contains("on the CPU"), format!("{} ms; {}", t0.elapsed().as_millis(), t.lines().next().unwrap_or("")));
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    let fresh = series(&c, &id, master, 10, true);
    r.check("on the CPU: at most 2 working threads in each cua-mcp process", fresh.busy.over == 0, format!("uncached {}; {:?}", fresh.line(), fresh.busy));
    let _ = c.call("target", json!({"action": "close", "target_id": id}));
    c.close();
    kill_pid(master);
    r.finish()
}

/// A run of detect calls: the master's p50/p95 for the call, the model's own times (answers
/// computed, not cached), how many came from the frame cache, the working threads.
struct Series {
    p50: f64,
    p95: f64,
    model: Vec<f64>,
    cached: usize,
    busy: super::audit::Busy,
}

impl Series {
    fn line(&self) -> String {
        let mut m = self.model.clone();
        m.sort_by(f64::total_cmp);
        let pct = |p: f64| m[((m.len() as f64 - 1.0) * p).round() as usize];
        let model = if m.is_empty() { "no model run".to_string() } else { format!("model p50 {} ms, p95 {} ms", pct(0.5), pct(0.95)) };
        format!("call p50 {} ms, p95 {} ms; {model} (n={}, {} cached)", self.p50, self.p95, self.model.len() + self.cached, self.cached)
    }
}

/// `n` detect calls; `moving` shifts the region 1 px right each call, so each is computed anew.
fn series(c: &cua_mcp::client::Client, id: &str, master: u32, n: u32, moving: bool) -> Series {
    let mut pids = vec![master];
    pids.extend(helpers_of(master));
    let pids = Mutex::new(pids);
    let stop = AtomicBool::new(false);
    let (mut model, mut cached) = (Vec::new(), 0);
    let _ = stats(c, true);
    let busy = std::thread::scope(|s| {
        let sampler = s.spawn(|| super::audit::sample_busy(&pids, &stop));
        for i in 0..n {
            let region = format!("{},0,9999,9999", if moving { 1 + i } else { 0 });
            let (_, t) = c.call("vision", json!({"target_id": id, "mode": "detect", "region": region})).unwrap_or_default();
            cached += usize::from(t.contains(", cached)"));
            model.extend(model_ms(&t));
        }
        stop.store(true, Ordering::SeqCst);
        sampler.join().unwrap_or_default()
    });
    let s = stats(c, true);
    let ms = |f: &str| s["vision.detect"][f].as_f64().unwrap_or(f64::MAX);
    Series { p50: ms("p50_ms"), p95: ms("p95_ms"), model, cached, busy }
}

/// The model's own time in a computed detect answer: "(3 found, 41 ms, model 12 ms on the GPU)".
fn model_ms(t: &str) -> Option<f64> {
    t.split_once(", model ")?.1.split_once(" ms on the ")?.0.parse().ok()
}

/// Where the helper ran the model: the device the answer names and the adapter its VRAM is on.
fn device_of(helper: Option<u32>, answer: &str) -> String {
    let named = answer.split_once(" ms on the ").map_or("?", |(_, d)| d.split(')').next().unwrap_or("?"));
    let adapters = helper.and_then(|p| gpumem::by_adapter(p, "Dedicated Usage")).unwrap_or_default();
    let on: Vec<String> = adapters
        .iter()
        .filter(|(_, b)| *b > 0)
        .map(|(luid, b)| format!("{} ({luid}): {} MB VRAM", gpumem::adapter_name(luid).unwrap_or_else(|| "unknown adapter".into()), b >> 20))
        .collect();
    format!("{named}; helper {helper:?} holds {}", if on.is_empty() { "no VRAM on any adapter".to_string() } else { on.join(", ") })
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_model_time_is_read_only_from_computed_answers() {
        let computed = "w1 rev 3 detect in 1,0 599x400 of 600x400 (2 found, 41 ms, model 12 ms on the GPU). Each: ...";
        assert_eq!(super::model_ms(computed), Some(12.0));
        assert_eq!(super::model_ms("w1 rev 3 detect in 0,0 600x400 of 600x400 (2 found, 0 ms, cached). Each: ..."), None);
    }
}
