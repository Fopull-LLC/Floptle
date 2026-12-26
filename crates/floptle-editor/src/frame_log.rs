//! `FLOPTLE_FRAME_LOG=<file>`: one line per presented frame of a build, with
//! where its time went, for finding a hitch that comes and goes.
//!
//! A diagnostic, like `FLOPTLE_FRAME_DUMP`. The profiler's own history keeps
//! a few hundred frames and a game may switch it off; a hitch that repeats
//! once a second over a whole session needs every frame of minutes of play,
//! split by phase, to say which phase repeats. So while the variable is set
//! the profiler is held on and each frame's record is appended to the file as
//! tab-separated columns: the seconds since the log began, the frame's wall
//! time, the main thread's CPU time over it, every bucket, the fixed ticks
//! run, the render scale, and the frame's named parts over a millisecond.
//!
//! Desktop only: a browser has no file to write to.

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use floptle_core::profile::Bucket;
    use std::cell::RefCell;
    use std::io::Write;

    struct Log {
        out: std::io::BufWriter<std::fs::File>,
        start: std::time::Instant,
        last_frame: u64,
    }

    thread_local! {
        static LOG: RefCell<Option<Option<Log>>> = const { RefCell::new(None) };
    }

    fn open() -> Option<Log> {
        let path = std::env::var_os("FLOPTLE_FRAME_LOG")?;
        let file = std::fs::File::create(&path).ok()?;
        let mut out = std::io::BufWriter::new(file);
        let mut head = String::from("t\tms\tcpu\t");
        for b in Bucket::ALL {
            head.push_str(b.name());
            head.push('\t');
        }
        head.push_str("ticks\tscale\tparts\n");
        out.write_all(head.as_bytes()).ok()?;
        Some(Log { out, start: std::time::Instant::now(), last_frame: u64::MAX })
    }

    impl crate::Editor {
        /// Hold the profiler on while a frame log is being written. Before
        /// the frame, so the frame is measured.
        pub(crate) fn frame_log_begin(&mut self) {
            let on = LOG.with(|l| l.borrow_mut().get_or_insert_with(open).is_some());
            if on && !self.script_host.profile().borrow().enabled() {
                self.script_host.profile().borrow_mut().enable(true);
            }
        }

        /// Append the frame just folded into the profiler.
        pub(crate) fn frame_log_end(&mut self) {
            LOG.with(|l| {
                let mut l = l.borrow_mut();
                let Some(Some(log)) = l.as_mut() else { return };
                let p = self.script_host.profile().borrow();
                let Some(f) = p.recent_frames(1).next() else { return };
                if f.frame == log.last_frame {
                    return;
                }
                log.last_frame = f.frame;
                let mut line = format!(
                    "{:.4}\t{:.3}\t{:.3}\t",
                    log.start.elapsed().as_secs_f64(),
                    f.ms,
                    f.main_cpu_ms.unwrap_or(-1.0)
                );
                for b in Bucket::ALL {
                    line.push_str(&format!("{:.3}\t", f.bucket(b)));
                }
                line.push_str(&format!("{}\t{:.2}\t", f.ticks, self.project.render_scale));
                for (name, ms) in &f.parts {
                    if *ms >= 1.0 {
                        line.push_str(&format!("{name}={ms:.2};"));
                    }
                }
                line.push('\n');
                let _ = log.out.write_all(line.as_bytes());
                if f.frame.is_multiple_of(120) {
                    let _ = log.out.flush();
                }
            });
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl crate::Editor {
    pub(crate) fn frame_log_begin(&mut self) {}
    pub(crate) fn frame_log_end(&mut self) {}
}
