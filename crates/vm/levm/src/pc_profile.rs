//! Diagnostic only: counts how often each instruction of each contract runs, so that opcode
//! sequences worth a dedicated handler can be chosen from live blocks. Every thread counts for
//! itself and adds its counts to the process totals now and then; the totals are written to the
//! file named by `LEVM_PC_PROFILE`. Init code is left out, because it has no hash.
use ethrex_common::H256;
use std::{
    cell::RefCell,
    collections::HashMap,
    fmt::Write as _,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const FLUSH_OPS: u64 = 1 << 22;
const WRITE_EVERY: Duration = Duration::from_secs(120);

struct Counts {
    code: Vec<u8>,
    hits: Vec<u64>,
}

#[derive(Default)]
struct Local {
    last: H256,
    slot: usize,
    codes: Vec<(H256, Counts)>,
    index: HashMap<H256, usize>,
    ops: u64,
}

struct Totals {
    codes: HashMap<(String, H256), Counts>,
    written: Option<Instant>,
}

static TOTALS: LazyLock<Mutex<Totals>> = LazyLock::new(|| {
    Mutex::new(Totals {
        codes: HashMap::new(),
        written: None,
    })
});

thread_local!(static LOCAL: RefCell<Local> = RefCell::default());

pub fn count(hash: H256, code: &[u8], pc: usize) {
    if hash.is_zero() {
        return;
    }
    LOCAL.with_borrow_mut(|local| {
        if local.last != hash {
            local.slot = *local.index.entry(hash).or_insert_with(|| {
                local.codes.push((
                    hash,
                    Counts {
                        code: code.to_vec(),
                        hits: vec![0; code.len()],
                    },
                ));
                local.codes.len().saturating_sub(1)
            });
            local.last = hash;
        }
        if let Some(hits) = local
            .codes
            .get_mut(local.slot)
            .and_then(|(_, counts)| counts.hits.get_mut(pc))
        {
            *hits = hits.saturating_add(1);
        }
        local.ops = local.ops.saturating_add(1);
        if local.ops >= FLUSH_OPS {
            flush(std::mem::take(local));
        }
    });
}

fn flush(local: Local) {
    let thread = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .replace(' ', "_");
    let mut totals = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
    for (hash, counts) in local.codes {
        let total = totals
            .codes
            .entry((thread.clone(), hash))
            .or_insert_with(|| Counts {
                hits: vec![0; counts.code.len()],
                code: counts.code,
            });
        for (sum, hits) in total.hits.iter_mut().zip(counts.hits) {
            *sum = sum.saturating_add(hits);
        }
    }
    if totals.written.is_none_or(|at| at.elapsed() >= WRITE_EVERY) {
        totals.written = Some(Instant::now());
        if let Ok(path) = std::env::var("LEVM_PC_PROFILE") {
            write(&totals.codes, &path);
        }
    }
}

/// One line per thread name and contract: name, code hash, code, and `pc:count` of what ran.
fn write(codes: &HashMap<(String, H256), Counts>, path: &str) {
    let mut out = String::new();
    for ((thread, hash), counts) in codes {
        let _ = write!(out, "{thread} {hash:x} ");
        for byte in &counts.code {
            let _ = write!(out, "{byte:02x}");
        }
        let mut separator = ' ';
        for (pc, hits) in counts
            .hits
            .iter()
            .enumerate()
            .filter(|(_, hits)| **hits > 0)
        {
            let _ = write!(out, "{separator}{pc}:{hits}");
            separator = ',';
        }
        out.push('\n');
    }
    let partial = format!("{path}.partial");
    if std::fs::write(&partial, out).is_ok() {
        let _ = std::fs::rename(partial, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_reach_the_file() {
        let code = [0x5b, 0x60, 0x00, 0x56];
        let hash = H256::repeat_byte(7);
        for op in 0..FLUSH_OPS {
            count(hash, &code, [0, 1, 3][usize::try_from(op % 3).unwrap()]);
        }
        let path = std::env::temp_dir().join(format!("pc-profile-{}", std::process::id()));
        write(&TOTALS.lock().unwrap().codes, path.to_str().unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let third = FLUSH_OPS / 3;
        let want = format!("{hash:x} 5b600056 0:{},1:{third},3:{third}\n", third + 1);
        assert!(text.ends_with(&want), "{text}");
    }
}
