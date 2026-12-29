use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;
use sysinfo::System;

#[derive(Clone)]
pub struct SysSnapshot {
    pub cpu_count: usize,
    pub total_ram: f64,
    pub used_ram: f64,
    pub cpu_load: f32,
}

impl SysSnapshot {
    /// Placeholder snapshot used before the monitor thread produces its first
    /// real sample.
    pub fn empty() -> Self {
        SysSnapshot {
            cpu_count: 0,
            total_ram: 0.0,
            used_ram: 0.0,
            cpu_load: 0.0,
        }
    }
}

pub fn take_snapshot(sys: &System) -> SysSnapshot {
    let cpu_load = if sys.cpus().is_empty() {
        0.0
    } else {
        sys.cpus().iter().map(|c| c.cpu_usage()).sum::<f32>() / sys.cpus().len() as f32
    };
    SysSnapshot {
        cpu_count: sys.cpus().len(),
        total_ram: sys.total_memory() as f64 / 1_073_741_824.0,
        used_ram: sys.used_memory() as f64 / 1_073_741_824.0,
        cpu_load,
    }
}

pub fn current_cpu_load(sys: &System) -> f32 {
    if sys.cpus().is_empty() {
        0.0
    } else {
        sys.cpus().iter().map(|c| c.cpu_usage()).sum::<f32>() / sys.cpus().len() as f32
    }
}

/// Shared system state produced by [`spawn_system_monitor`] and consumed by any
/// frontend. Holds the latest snapshot plus a rolling CPU-load history.
#[derive(Clone)]
pub struct SysState {
    pub snapshot: SysSnapshot,
    pub cpu_history: Vec<f32>,
}

impl SysState {
    pub fn empty() -> Self {
        SysState {
            snapshot: SysSnapshot::empty(),
            cpu_history: Vec::new(),
        }
    }
}

/// Spawn a background thread that samples CPU/memory every `cpu_sample_secs`,
/// maintaining a rolling history of `cpu_history_len` load samples. Sending on
/// the paired refresh channel forces an immediate resample.
pub fn spawn_system_monitor(
    shared: Arc<Mutex<SysState>>,
    refresh_rx: mpsc::Receiver<()>,
    cpu_history_len: usize,
    cpu_sample_secs: u64,
) {
    thread::spawn(move || {
        let mut sys = System::new_all();
        sys.refresh_cpu_usage();
        sys.refresh_memory();

        // sysinfo needs a minimum interval between CPU refreshes to produce a
        // meaningful first reading.
        thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);

        let mut history: VecDeque<f32> = VecDeque::with_capacity(cpu_history_len);

        loop {
            sys.refresh_cpu_usage();
            sys.refresh_memory();

            let snap = take_snapshot(&sys);
            if cpu_history_len > 0 {
                if history.len() >= cpu_history_len {
                    history.pop_front();
                }
                history.push_back(snap.cpu_load);
            }

            if let Ok(mut s) = shared.lock() {
                s.snapshot = snap;
                s.cpu_history = history.iter().copied().collect();
            }

            match refresh_rx.recv_timeout(Duration::from_secs(cpu_sample_secs)) {
                Ok(()) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });
}

/// Default smoothing factor for the CPU-history exponential moving average
/// (0 = very smooth, 1 = raw).
pub const WAVE_EMA_ALPHA: f32 = 0.4;

/// Default Catmull-Rom subdivisions per sample gap (higher = smoother curve).
pub const WAVE_SUBDIVISIONS: usize = 8;

/// Exponential moving average, softening spikes before plotting.
pub fn ema(data: &[f32], alpha: f32) -> Vec<f32> {
    let mut out = Vec::with_capacity(data.len());
    let mut prev = data.first().copied().unwrap_or(0.0);
    for &v in data {
        prev = alpha * v + (1.0 - alpha) * prev;
        out.push(prev);
    }
    out
}

/// Catmull-Rom spline through equally-spaced sample values.
///
/// Returns `(x_fraction, value)` points, where `x_fraction` spans `0.0..=1.0`
/// across the samples, subdividing each gap for a smooth curve.
pub fn catmull_rom(values: &[f32], subdivisions: usize) -> Vec<(f32, f32)> {
    let n = values.len();
    if n < 2 {
        return values.iter().map(|&v| (0.0, v)).collect();
    }
    let denom = (n - 1) as f32;
    let at = |i: isize| values[i.clamp(0, n as isize - 1) as usize];

    let mut out = Vec::with_capacity((n - 1) * subdivisions + 1);
    for i in 0..(n - 1) {
        let (p0, p1, p2, p3) = (
            at(i as isize - 1),
            at(i as isize),
            at(i as isize + 1),
            at(i as isize + 2),
        );
        for s in 0..subdivisions {
            let t = s as f32 / subdivisions as f32;
            let t2 = t * t;
            let t3 = t2 * t;
            let v = 0.5
                * (2.0 * p1
                    + (-p0 + p2) * t
                    + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
                    + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3);
            out.push(((i as f32 + t) / denom, v));
        }
    }
    out.push((1.0, values[n - 1]));
    out
}

/// Smooth `history` with [`WAVE_EMA_ALPHA`] and interpolate a Catmull-Rom curve
/// with [`WAVE_SUBDIVISIONS`] subdivisions per sample gap.
pub fn cpu_wave_curve(history: &[f32]) -> Vec<(f32, f32)> {
    let smoothed = ema(history, WAVE_EMA_ALPHA);
    catmull_rom(&smoothed, WAVE_SUBDIVISIONS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_cpu_count_matches_sysinfo() {
        let mut sys = System::new_all();
        sys.refresh_cpu_usage();
        let snap = take_snapshot(&sys);
        assert_eq!(snap.cpu_count, sys.cpus().len());
    }

    #[test]
    fn snapshot_total_ram_positive() {
        let mut sys = System::new_all();
        sys.refresh_memory();
        let snap = take_snapshot(&sys);
        assert!(snap.total_ram > 0.0);
    }

    #[test]
    fn snapshot_used_ram_lte_total() {
        let mut sys = System::new_all();
        sys.refresh_memory();
        let snap = take_snapshot(&sys);
        assert!(snap.used_ram <= snap.total_ram);
    }

    #[test]
    fn current_cpu_load_in_range() {
        let mut sys = System::new_all();
        sys.refresh_cpu_usage();
        let load = current_cpu_load(&sys);
        assert!((0.0..=100.0).contains(&load));
    }

    #[test]
    fn sys_state_empty_has_no_history() {
        let s = SysState::empty();
        assert!(s.cpu_history.is_empty());
        assert_eq!(s.snapshot.cpu_count, 0);
    }

    // --- ema ---

    #[test]
    fn ema_empty_returns_empty() {
        assert!(ema(&[], WAVE_EMA_ALPHA).is_empty());
    }

    #[test]
    fn ema_single_value_unchanged() {
        let out = ema(&[42.0], WAVE_EMA_ALPHA);
        assert_eq!(out.len(), 1);
        assert!((out[0] - 42.0).abs() < 1e-6);
    }

    #[test]
    fn ema_constant_series_preserved() {
        let out = ema(&[25.0, 25.0, 25.0, 25.0], WAVE_EMA_ALPHA);
        for v in out {
            assert!((v - 25.0).abs() < 1e-6);
        }
    }

    #[test]
    fn ema_step_response_matches_formula() {
        let out = ema(&[0.0, 100.0, 100.0], 0.4);
        assert_eq!(out.len(), 3);
        assert!((out[0] - 0.0).abs() < 1e-6);
        assert!((out[1] - 40.0).abs() < 1e-5);
        assert!((out[2] - 64.0).abs() < 1e-5);
    }

    // --- catmull_rom / cpu_wave_curve ---

    #[test]
    fn catmull_rom_empty_and_single() {
        assert!(catmull_rom(&[], WAVE_SUBDIVISIONS).is_empty());
        let single = catmull_rom(&[42.0], WAVE_SUBDIVISIONS);
        assert_eq!(single, vec![(0.0, 42.0)]);
    }

    #[test]
    fn catmull_rom_length_and_endpoints() {
        let values = [10.0, 30.0, 20.0, 50.0];
        let curve = catmull_rom(&values, WAVE_SUBDIVISIONS);
        assert_eq!(curve.len(), (values.len() - 1) * WAVE_SUBDIVISIONS + 1);
        assert!((curve.first().unwrap().0 - 0.0).abs() < 1e-6);
        assert!((curve.first().unwrap().1 - 10.0).abs() < 1e-5);
        assert!((curve.last().unwrap().0 - 1.0).abs() < 1e-6);
        assert!((curve.last().unwrap().1 - 50.0).abs() < 1e-5);
    }

    #[test]
    fn cpu_wave_curve_preserves_constant_series() {
        let history = [50.0, 50.0, 50.0, 50.0];
        let curve = cpu_wave_curve(&history);
        assert_eq!(curve.len(), (history.len() - 1) * WAVE_SUBDIVISIONS + 1);
        assert!((curve.first().unwrap().0 - 0.0).abs() < 1e-6);
        assert!((curve.last().unwrap().0 - 1.0).abs() < 1e-6);
        for &(_, v) in &curve {
            assert!((v - 50.0).abs() < 1e-5);
        }
    }
}
