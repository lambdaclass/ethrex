use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};
#[derive(Default)]
struct Trace {
    pages: HashSet<u64>,
    written: HashSet<u64>,
    seen: HashSet<u64>,
    chunks: HashSet<u64>,
    large: HashSet<u64>,
}
static TRACE: LazyLock<Mutex<Trace>> = LazyLock::new(Default::default);
pub fn read(ids: &[u64]) {
    let mut t = TRACE.lock().unwrap();
    for id in ids {
        if !t.written.contains(id) {
            t.pages.insert(*id);
        }
    }
}
pub fn write(pages: &[crate::WritePage<'_>]) {
    TRACE
        .lock()
        .unwrap()
        .written
        .extend(pages.iter().map(|p| p.id));
}
pub fn report(n: u64) {
    let mut t = TRACE.lock().unwrap();
    let pages = std::mem::take(&mut t.pages);
    if n == 0 {
        println!("PAGES,0,{}", pages.len());
        return;
    }
    let all = pages.len();
    let mut fresh = [0usize; 3];
    let mut per = HashSet::new();
    for id in pages {
        per.insert(id / 16);
        fresh[0] += t.seen.insert(id) as usize;
        fresh[1] += t.chunks.insert(id / 16) as usize;
        fresh[2] += t.large.insert(id / 32) as usize;
    }
    println!(
        "PAGES,{n},{all},{},{},{},{},{},{}",
        per.len(),
        fresh[0],
        fresh[0] * 4096,
        fresh[1] * 65536,
        fresh[2] * 131072,
        per.len() * 65536
    );
}
