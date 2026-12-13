//! A log of how long each frame took, and the frame rates it shows.
//!
//! Set `JUSTONMAC_FRAMES=<file>` and the game's swap chain writes one line
//! a frame to that file. `just-on-mac --frames <file>` then prints the
//! average frame rate and the 1% low.
//!
//! The file is text, one frame a line, after a header line:
//!
//! ```text
//! seconds,frame_ms,present_ms,draws,wait_ms,encoders,gpu_ms,idle_ms,behind_ms
//! ```
//!
//! - `seconds`: when the game presented it, since the first frame.
//! - `frame_ms`: the time since the frame before it.
//! - `present_ms`: how long Present took, mostly waiting for the GPU.
//! - `draws`: draw and dispatch calls in the frame.
//! - `wait_ms`: how long the frame waited for shaders and pipelines to
//!   compile.
//! - `encoders`: Metal render, compute and blit passes in the frame. Each
//!   costs the CPU and the GPU much more than a draw.
//! - `gpu_ms`: how long the GPU was busy with command buffers that
//!   finished since the frame before. Near `frame_ms`, the GPU holds the
//!   frame rate back.
//! - `idle_ms`: how long the thread that encodes Metal commands had
//!   nothing to do since the frame before. Near 0, it holds the frame
//!   rate back.
//! - `behind_ms`: how long the game's Present waited for that thread to
//!   finish the frame before.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{Duration, Instant};

pub const HEADER: &str =
    "seconds,frame_ms,present_ms,draws,wait_ms,encoders,gpu_ms,idle_ms,behind_ms";

/// One frame's line in the log.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Frame {
    pub seconds: f64,
    pub frame_ms: f64,
    pub present_ms: f64,
    pub draws: u32,
    pub wait_ms: f64,
    pub encoders: u32,
    pub gpu_ms: f64,
    pub idle_ms: f64,
    pub behind_ms: f64,
}

impl Frame {
    pub fn line(&self) -> String {
        format!(
            "{:.4},{:.3},{:.3},{},{:.3},{},{:.3},{:.3},{:.3}",
            self.seconds,
            self.frame_ms,
            self.present_ms,
            self.draws,
            self.wait_ms,
            self.encoders,
            self.gpu_ms,
            self.idle_ms,
            self.behind_ms
        )
    }

    pub fn parse(line: &str) -> Option<Frame> {
        let mut parts = line.trim().split(',');
        let mut number = || parts.next()?.trim().parse::<f64>().ok();
        Some(Frame {
            seconds: number()?,
            frame_ms: number()?,
            present_ms: number().unwrap_or(0.0),
            draws: number().unwrap_or(0.0) as u32,
            wait_ms: number().unwrap_or(0.0),
            encoders: number().unwrap_or(0.0) as u32,
            gpu_ms: number().unwrap_or(0.0),
            idle_ms: number().unwrap_or(0.0),
            behind_ms: number().unwrap_or(0.0),
        })
    }
}

/// Writes frames to a log file.
pub struct FrameLog {
    out: BufWriter<File>,
    start: Option<Instant>,
    last: Option<Instant>,
    /// When the file was last flushed.
    flushed: Option<Instant>,
}

impl FrameLog {
    pub fn create(path: &Path) -> std::io::Result<FrameLog> {
        let mut out = BufWriter::with_capacity(1 << 16, File::create(path)?);
        writeln!(out, "{HEADER}")?;
        Ok(FrameLog {
            out,
            start: None,
            last: None,
            flushed: None,
        })
    }

    /// Logs a frame presented at `now`, from its counts in `counts`. The
    /// first one only starts the clock.
    pub fn present(&mut self, now: Instant, counts: Frame) {
        let start = *self.start.get_or_insert(now);
        let Some(last) = self.last.replace(now) else {
            return;
        };
        let frame = Frame {
            seconds: now.saturating_duration_since(start).as_secs_f64(),
            frame_ms: now.saturating_duration_since(last).as_secs_f64() * 1000.0,
            ..counts
        };
        let _ = writeln!(self.out, "{}", frame.line());
        // Flush often, so what reads it while it runs, such as tools/fps.sh,
        // is up to date, and little is lost if the game is killed.
        let flushed = *self.flushed.get_or_insert(now);
        if now.saturating_duration_since(flushed) >= Duration::from_millis(100) {
            let _ = self.out.flush();
            self.flushed = Some(now);
        }
    }
}

impl Drop for FrameLog {
    fn drop(&mut self) {
        let _ = self.out.flush();
    }
}

/// Reads a log's frames, skipping lines that aren't frames.
pub fn read(text: &str) -> Vec<Frame> {
    text.lines().filter_map(Frame::parse).collect()
}

/// Frame rates over some frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stats {
    pub frames: usize,
    pub seconds: f64,
    /// Frames divided by the time they took.
    pub average_fps: f64,
    /// The frame rate of the slowest 1% of frames, averaged.
    pub low_1_fps: f64,
    /// The same for the slowest 0.1%.
    pub low_01_fps: f64,
    /// The frame time that 99% of frames beat, as a frame rate.
    pub p99_fps: f64,
    pub worst_ms: f64,
    /// Frames slower than 10 ms, which is 100 frames a second.
    pub over_10ms: usize,
    pub average_present_ms: f64,
    pub average_draws: f64,
    pub average_encoders: f64,
    pub wait_ms: f64,
    pub average_gpu_ms: f64,
    pub average_idle_ms: f64,
    pub average_behind_ms: f64,
    /// The slowest 1% of frames' average draws, GPU time and encoding
    /// thread idle time.
    pub slow_draws: f64,
    pub slow_gpu_ms: f64,
    pub slow_idle_ms: f64,
}

/// The stats of frames from `skip` seconds in, for `length` seconds.
pub fn stats(frames: &[Frame], skip: f64, length: Option<f64>) -> Option<Stats> {
    let end = length.map_or(f64::INFINITY, |length| skip + length);
    let frames: Vec<&Frame> = frames
        .iter()
        .filter(|f| f.seconds >= skip && f.seconds < end && f.frame_ms > 0.0)
        .collect();
    if frames.is_empty() {
        return None;
    }
    let count = frames.len();
    let total_ms: f64 = frames.iter().map(|f| f.frame_ms).sum();
    let mut times: Vec<f64> = frames.iter().map(|f| f.frame_ms).collect();
    times.sort_by(|a, b| b.total_cmp(a));
    let mut by_time = frames.clone();
    by_time.sort_by(|a, b| b.frame_ms.total_cmp(&a.frame_ms));
    let slow = &by_time[..((count as f64 * 0.01).ceil() as usize).clamp(1, count)];
    let mean = |frames: &[&Frame], value: fn(&Frame) -> f64| {
        frames.iter().map(|f| value(f)).sum::<f64>() / frames.len() as f64
    };
    let slowest = |fraction: f64| {
        let n = ((count as f64 * fraction).ceil() as usize).clamp(1, count);
        let ms = times[..n].iter().sum::<f64>() / n as f64;
        1000.0 / ms
    };
    let p99 = times[((count as f64 * 0.01).floor() as usize).min(count - 1)];
    Some(Stats {
        frames: count,
        seconds: total_ms / 1000.0,
        average_fps: count as f64 * 1000.0 / total_ms,
        low_1_fps: slowest(0.01),
        low_01_fps: slowest(0.001),
        p99_fps: 1000.0 / p99,
        worst_ms: times[0],
        over_10ms: times.iter().filter(|&&ms| ms > 10.0).count(),
        average_present_ms: frames.iter().map(|f| f.present_ms).sum::<f64>() / count as f64,
        average_draws: frames.iter().map(|f| f.draws as f64).sum::<f64>() / count as f64,
        average_encoders: frames.iter().map(|f| f.encoders as f64).sum::<f64>() / count as f64,
        wait_ms: frames.iter().map(|f| f.wait_ms).sum(),
        average_gpu_ms: mean(&frames, |f| f.gpu_ms),
        average_idle_ms: mean(&frames, |f| f.idle_ms),
        average_behind_ms: mean(&frames, |f| f.behind_ms),
        slow_draws: mean(slow, |f| f.draws as f64),
        slow_gpu_ms: mean(slow, |f| f.gpu_ms),
        slow_idle_ms: mean(slow, |f| f.idle_ms),
    })
}

impl std::fmt::Display for Stats {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        writeln!(
            f,
            "frames:          {} in {:.1} s",
            self.frames, self.seconds
        )?;
        writeln!(f, "average:         {:.1} fps", self.average_fps)?;
        writeln!(f, "1% low:          {:.1} fps", self.low_1_fps)?;
        writeln!(f, "0.1% low:        {:.1} fps", self.low_01_fps)?;
        writeln!(f, "99th percentile: {:.1} fps", self.p99_fps)?;
        writeln!(f, "worst frame:     {:.1} ms", self.worst_ms)?;
        writeln!(f, "frames > 10 ms:  {}", self.over_10ms)?;
        writeln!(f, "average Present: {:.2} ms", self.average_present_ms)?;
        writeln!(f, "draws a frame:   {:.0}", self.average_draws)?;
        writeln!(f, "passes a frame:  {:.0}", self.average_encoders)?;
        writeln!(f, "GPU busy:        {:.2} ms a frame", self.average_gpu_ms)?;
        writeln!(f, "encoder idle:    {:.2} ms a frame", self.average_idle_ms)?;
        writeln!(
            f,
            "Present behind:  {:.2} ms a frame",
            self.average_behind_ms
        )?;
        writeln!(
            f,
            "slowest 1%:      {:.0} draws, GPU busy {:.2} ms, encoder idle {:.2} ms",
            self.slow_draws, self.slow_gpu_ms, self.slow_idle_ms
        )?;
        write!(f, "compile waits:   {:.1} ms", self.wait_ms)
    }
}
