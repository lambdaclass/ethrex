//! Where the time goes, by sampling the stacks of the process.

/// Runs something while sampling, and adds the stacks to a file as `a;b;c <count>`, the form
/// that flame graph tools read.
#[cfg(feature = "cpu_profiling")]
pub fn sampled<T>(file: &str, run: impl FnOnce() -> T) -> eyre::Result<T> {
    use std::io::Write;

    let guard = pprof::ProfilerGuardBuilder::default()
        .frequency(4_999)
        .build()?;
    let value = run();
    let report = guard.report().build()?;
    drop(guard);
    let mut to = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?;
    for (frames, count) in &report.data {
        let names = frames.frames.iter().rev().flat_map(|frame| {
            let inlined = frame.iter().rev();
            inlined.map(|symbol| symbol.name().replace([';', ' '], "_"))
        });
        writeln!(to, "{} {count}", names.collect::<Vec<_>>().join(";"))?;
    }
    Ok(value)
}

#[cfg(not(feature = "cpu_profiling"))]
pub fn sampled<T>(_: &str, run: impl FnOnce() -> T) -> eyre::Result<T> {
    Ok(run())
}
