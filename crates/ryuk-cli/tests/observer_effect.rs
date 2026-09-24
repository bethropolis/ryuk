use std::fs;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone)]
struct Fixture {
    name: &'static str,
    program: &'static str,
    args: Vec<String>,
}

#[derive(Clone, Copy, Default)]
struct ProcMetrics {
    cpu_ticks: u64,
    rss_bytes: u64,
    voluntary_switches: u64,
    nonvoluntary_switches: u64,
    read_bytes: u64,
    write_bytes: u64,
}

#[derive(Default)]
struct Delta {
    cpu_ticks: u64,
    peak_rss_bytes: u64,
    context_switches: u64,
    read_bytes: u64,
    write_bytes: u64,
}

struct RunResult {
    target: Delta,
    profiler: Option<Delta>,
}

fn fixture(name: &str) -> Option<Fixture> {
    let fixture = match name {
        "sleepy" => Fixture {
            name: "sleepy",
            program: "sleep",
            args: vec!["2".to_string()],
        },
        "cpu" => Fixture {
            name: "cpu",
            program: "yes",
            args: Vec::new(),
        },
        "io" => Fixture {
            name: "io",
            program: "dd",
            args: vec![
                "if=/dev/zero".to_string(),
                "of=/dev/null".to_string(),
                "bs=64K".to_string(),
            ],
        },
        "memory" => Fixture {
            name: "memory",
            program: "python3",
            args: vec![
                "-c".to_string(),
                "import time\nblocks=[]\nfor _ in range(64):\n    blocks.append(bytearray(1024*1024))\n    time.sleep(0.01)\nwhile True:\n    time.sleep(1)\n".to_string(),
            ],
        },
        "threads" => Fixture {
            name: "threads",
            program: "python3",
            args: vec![
                "-c".to_string(),
                "import threading,time\ndef spin():\n    while True:\n        time.sleep(0.001)\nfor _ in range(32):\n    threading.Thread(target=spin,daemon=True).start()\nwhile True:\n    time.sleep(1)\n".to_string(),
            ],
        },
        "wakeups" => Fixture {
            name: "wakeups",
            program: "python3",
            args: vec![
                "-c".to_string(),
                "import time\nwhile True:\n    time.sleep(0.01)\n".to_string(),
            ],
        },
        "fork" => Fixture {
            name: "fork",
            program: "sh",
            args: vec![
                "-c".to_string(),
                "while :; do /bin/true; done".to_string(),
            ],
        },
        _ => return None,
    };
    Some(fixture)
}

fn read_proc_metrics(pid: u32) -> Option<ProcMetrics> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let mut metrics = ProcMetrics {
        cpu_ticks: utime + stime,
        ..ProcMetrics::default()
    };
    for line in status.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            "VmRSS" => {
                if let Some(kib) = value.strip_suffix(" kB") {
                    metrics.rss_bytes = kib.parse::<u64>().ok()?.saturating_mul(1024);
                }
            }
            "voluntary_ctxt_switches" => {
                metrics.voluntary_switches = value.parse().ok()?;
            }
            "nonvoluntary_ctxt_switches" => {
                metrics.nonvoluntary_switches = value.parse().ok()?;
            }
            _ => {}
        }
    }
    if let Ok(io) = fs::read_to_string(format!("/proc/{pid}/io")) {
        for line in io.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim().parse().ok();
            match key {
                "read_bytes" => metrics.read_bytes = value.unwrap_or(0),
                "write_bytes" => metrics.write_bytes = value.unwrap_or(0),
                _ => {}
            }
        }
    }
    Some(metrics)
}

fn delta(start: ProcMetrics, end: ProcMetrics, peak_rss_bytes: u64) -> Delta {
    Delta {
        cpu_ticks: end.cpu_ticks.saturating_sub(start.cpu_ticks),
        peak_rss_bytes,
        context_switches: end
            .voluntary_switches
            .saturating_sub(start.voluntary_switches)
            .saturating_add(
                end.nonvoluntary_switches
                    .saturating_sub(start.nonvoluntary_switches),
            ),
        read_bytes: end.read_bytes.saturating_sub(start.read_bytes),
        write_bytes: end.write_bytes.saturating_sub(start.write_bytes),
    }
}

fn spawn_fixture(fixture: &Fixture) -> Option<Child> {
    Command::new(fixture.program)
        .args(&fixture.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

fn stop_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn run_once(fixture: &Fixture, watched: bool) -> Option<RunResult> {
    let mut target = spawn_fixture(fixture)?;
    thread::sleep(Duration::from_millis(50));
    let target_start = read_proc_metrics(target.id())?;
    let mut target_end = target_start;
    let mut target_peak = target_start.rss_bytes;
    let mut profiler = if watched {
        let child = Command::new(env!("CARGO_BIN_EXE_ryuk"))
            .args(["watch", &target.id().to_string(), "--duration", "800ms"])
            .env("RYUK_INTERVAL_MS", "100")
            .env("RYUK_WATCHERS", "cpu,memory,context-switches")
            .env_remove("RYUK_STORE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        Some(child)
    } else {
        None
    };
    let profiler_start = profiler
        .as_ref()
        .and_then(|child| read_proc_metrics(child.id()));
    let mut profiler_end = profiler_start;
    let mut profiler_peak = profiler_start.map_or(0, |metrics| metrics.rss_bytes);
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(800) {
        thread::sleep(Duration::from_millis(25));
        if let Some(metrics) = read_proc_metrics(target.id()) {
            target_end = metrics;
            target_peak = target_peak.max(metrics.rss_bytes);
        }
        if let Some(child) = profiler.as_mut()
            && let Some(metrics) = read_proc_metrics(child.id())
        {
            profiler_end = Some(metrics);
            profiler_peak = profiler_peak.max(metrics.rss_bytes);
        }
        if let Some(child) = profiler.as_mut()
            && child.try_wait().ok().flatten().is_some()
        {
            break;
        }
    }
    stop_child(&mut target);
    let mut profiler_delta = None;
    if let Some(mut child) = profiler {
        let _ = child.wait();
        if let (Some(start), Some(end)) = (profiler_start, profiler_end) {
            profiler_delta = Some(delta(start, end, profiler_peak));
        }
    }
    Some(RunResult {
        target: delta(target_start, target_end, target_peak),
        profiler: profiler_delta,
    })
}

fn print_delta(label: &str, delta: &Delta) {
    println!(
        "{label:>8} cpu_ticks={} peak_rss={} context_switch_proxy={} read_bytes={} write_bytes={}",
        delta.cpu_ticks,
        delta.peak_rss_bytes,
        delta.context_switches,
        delta.read_bytes,
        delta.write_bytes
    );
}

#[test]
#[ignore = "long-running observer-effect measurement"]
fn observer_effect_matrix() {
    let selected = std::env::var("RYUK_OBSERVER_FIXTURE")
        .unwrap_or_else(|_| "sleepy,cpu,io,memory,threads,wakeups,fork".to_string());
    for name in selected
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let Some(fixture) = fixture(name) else {
            eprintln!("unknown observer fixture: {name}");
            continue;
        };
        println!("fixture {} baseline", fixture.name);
        let Some(baseline) = run_once(&fixture, false) else {
            eprintln!("fixture {} unavailable", fixture.name);
            continue;
        };
        print_delta("target", &baseline.target);
        println!("fixture {} observed", fixture.name);
        let Some(observed) = run_once(&fixture, true) else {
            eprintln!("fixture {} observed run unavailable", fixture.name);
            continue;
        };
        print_delta("target", &observed.target);
        if let Some(profiler) = observed.profiler.as_ref() {
            print_delta("ryuk", profiler);
        }
    }
}
