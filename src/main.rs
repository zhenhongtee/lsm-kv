use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use lsm_kv::store::Store;

fn usage() -> ! {
    eprintln!("usage: lsm-kv --dir <path> <put|get|delete|scan|demo> [args]");
    eprintln!("  put <key> <value>     set key (keys/values are raw bytes of the arg)");
    eprintln!("  get <key>             print value, exit 1 if absent");
    eprintln!("  delete <key>          remove key");
    eprintln!("  scan [start] [end]    print live key/value pairs in order");
    eprintln!("  demo [ops]            run scripted workload, verify vs model");
    std::process::exit(2);
}

/// xorshift64* — deterministic, no deps, so demo runs are reproducible.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

fn run_demo(dir: PathBuf, ops: usize) -> ExitCode {
    let keyspace = 500usize;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut model: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
    let (mut n_put, mut n_del) = (0usize, 0usize);

    println!("== lsm-kv demo ==");
    println!("data dir: {}", dir.display());
    println!("ops: {ops} (keyspace {keyspace}, ~25% deletes)\n");

    println!("PHASE 1 — writes (memtable + WAL, flush threshold 8 KiB)");
    {
        let mut store = Store::open_with_threshold(&dir, 8192).expect("open store");
        for i in 0..ops {
            let key = format!("key{:04}", rng.next() % keyspace as u64).into_bytes();
            if rng.next() % 4 == 0 {
                store.delete(&key).expect("delete");
                model.insert(key, None);
                n_del += 1;
            } else {
                let value = format!("val-{i}-{}", rng.next() % 1000).into_bytes();
                store.put(&key, &value).expect("put");
                model.insert(key, Some(value));
                n_put += 1;
            }
        }
        println!("  applied: {n_put} puts, {n_del} deletes");
        println!("  memtable entries: {}", store.memtable_len());
        println!("  SSTables flushed: {}", store.sstable_count());
        println!("  compactions run: {}", store.compaction_count());
    }

    let wal_size = std::fs::metadata(dir.join("wal.log"))
        .map(|m| m.len())
        .unwrap_or(0);
    println!("  wal.log size: {wal_size} bytes\n");

    println!("PHASE 2 — reopen (load SSTables + WAL replay)");
    let mut store = Store::open_with_threshold(&dir, 8192).expect("reopen store");
    println!("  memtable entries after replay: {}", store.memtable_len());
    println!("  SSTables loaded: {}", store.sstable_count());

    println!("PHASE 3 — verify against model");
    let mut checked = 0usize;
    let mut mismatches = 0usize;
    for (key, expected) in &model {
        let got = store.get(key).expect("get");
        checked += 1;
        if got.as_deref() != expected.as_deref() {
            mismatches += 1;
            eprintln!(
                "  MISMATCH {:?}: got {:?}, want {:?}",
                String::from_utf8_lossy(key),
                got.as_deref().map(String::from_utf8_lossy),
                expected.as_ref().map(|v| String::from_utf8_lossy(v))
            );
        }
    }
    // Spot-check keys never written.
    for i in 0..20 {
        let key = format!("absent{:03}", i).into_bytes();
        checked += 1;
        if store.get(&key).expect("get").is_some() {
            mismatches += 1;
        }
    }
    // Full ordered scan must equal live model entries.
    let scanned = store.scan(b"", None).expect("scan");
    let expected_live: Vec<(Vec<u8>, Vec<u8>)> = model
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|v| (k.clone(), v.clone())))
        .collect();
    checked += 1;
    if scanned != expected_live {
        mismatches += 1;
        eprintln!(
            "  SCAN MISMATCH: {} scanned vs {} expected",
            scanned.len(),
            expected_live.len()
        );
    }

    println!("  checked {checked} assertions");
    if mismatches == 0 {
        println!(
            "\nRESULT: PASS — store matches model across {} SSTables + WAL replay",
            store.sstable_count()
        );
        ExitCode::SUCCESS
    } else {
        println!("\nRESULT: FAIL — {mismatches} mismatches");
        ExitCode::FAILURE
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut dir = PathBuf::from(".");
    let mut cmd_args: Vec<String> = Vec::new();

    while let Some(a) = args.next() {
        if a == "--dir" {
            match args.next() {
                Some(d) => dir = PathBuf::from(d),
                None => usage(),
            }
        } else {
            cmd_args.push(a);
        }
    }
    if cmd_args.is_empty() {
        usage();
    }

    if cmd_args[0] == "demo" {
        let ops = cmd_args
            .get(1)
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1000);
        let dir = if dir.as_os_str() == "." {
            std::env::temp_dir().join(format!("lsm-kv-demo-{}", std::process::id()))
        } else {
            dir
        };
        let _ = std::fs::remove_dir_all(&dir);
        return run_demo(dir, ops);
    }

    let mut store = match Store::open(&dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("open {}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
    };

    let result = match cmd_args[0].as_str() {
        "put" if cmd_args.len() == 3 => store
            .put(cmd_args[1].as_bytes(), cmd_args[2].as_bytes())
            .map(|_| println!("ok")),
        "get" if cmd_args.len() == 2 => match store.get(cmd_args[1].as_bytes()) {
            Ok(Some(v)) => {
                println!("{}", String::from_utf8_lossy(&v));
                Ok(())
            }
            Ok(None) => {
                eprintln!("not found");
                std::process::exit(1);
            }
            Err(e) => Err(e),
        },
        "delete" if cmd_args.len() == 2 => {
            store.delete(cmd_args[1].as_bytes()).map(|_| println!("ok"))
        }
        "scan" if cmd_args.len() <= 3 => {
            let start = cmd_args.get(1).map(|s| s.as_bytes()).unwrap_or(b"");
            let end = cmd_args.get(2).map(|s| s.as_bytes());
            match store.scan(start, end) {
                Ok(rows) => {
                    for (k, v) in rows {
                        println!(
                            "{}\t{}",
                            String::from_utf8_lossy(&k),
                            String::from_utf8_lossy(&v)
                        );
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        _ => usage(),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
